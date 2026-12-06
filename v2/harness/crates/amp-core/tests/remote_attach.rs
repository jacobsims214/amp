//! #6274 (protocol.md 5.9.5): the link advertises `attach`, assembles a device's chunks into
//! `<state>/uploads/<chat session>/<upload_id>-<safe name>`, acks only the start and the last
//! chunk, refuses an oversize, out-of-order or corrupt upload, and a prompt naming a ready upload
//! reaches the host with the `[attached: …]` line (and `attachment_not_shown` for an image the
//! host couldn't show). The link, the in-process mock relay and a host that records prompts; the
//! test plays the browser.
//!
//! Run with `cargo test -p amp-core --features mock-relay --test remote_attach`.

#![cfg(feature = "mock-relay")]

use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use amp_core::{
    chat_event::PromptOrigin,
    manager_feed::ManagerFeed,
    remote::{
        FixedToken, HostStatus, LinkTuning, LocalEvent, RemoteDeps, RemoteHost, RemoteLink,
        RemoteSetup,
        crypto::{self, KeyPair, KeyStore},
        envelope::{self, ATTACH_CHUNK_BYTES},
        mock_relay::{MockOptions, MockRelay, is_chat},
        pairing,
        redact::Redactor,
        relay::now_ms,
    },
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const WAIT: Duration = Duration::from_secs(20);
const USER: i64 = 1001;

/// The chat: records the prompts it was asked to start (id, model text) and starts them all.
#[derive(Default)]
struct Host {
    prompts: Arc<Mutex<Vec<(String, String)>>>,
    file: Option<PathBuf>,
}

impl RemoteHost for Host {
    fn start_prompt(&self, id: String, text: String, _: PromptOrigin) -> BoxFuture<'static, bool> {
        self.prompts.lock().unwrap().push((id, text));
        Box::pin(async { true })
    }
    fn stop(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    fn status(&self) -> HostStatus {
        HostStatus::default()
    }
    fn session_file(&self) -> Option<PathBuf> {
        self.file.clone()
    }
}

fn tuning() -> LinkTuning {
    LinkTuning {
        batch_every: Duration::from_millis(30),
        silence: Duration::from_secs(5),
        backoff_base: Duration::from_millis(100),
        backoff_max: Duration::from_millis(400),
        status_min: Duration::from_millis(200),
        status_max: Duration::from_secs(60),
        tick: Duration::from_millis(50),
        bye_wait: Duration::from_secs(3),
        refused_every: Duration::ZERO,
        end_retry: Duration::from_millis(200),
        outbox: Default::default(),
    }
}

/// A PNG-looking file of `len` bytes.
fn png(len: usize) -> Vec<u8> {
    let mut v = b"\x89PNG\r\n\x1a\n".to_vec();
    v.extend((0..len - 8).map(|i| (i * 31 % 251) as u8));
    v
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn chunked_uploads_land_intact_are_referenced_and_bad_ones_are_refused() {
    let dir = std::env::temp_dir().join(format!(
        "amp-remote-attach-{}-{}",
        std::process::id(),
        crypto::b64u(&crypto::random_bytes(6))
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let feed = ManagerFeed::new();
    let _flusher = feed.spawn_flusher();
    let host = Arc::new(Host {
        file: Some(dir.join("sessions").join("chat-42.jsonl")),
        ..Host::default()
    });
    let prompts = Arc::clone(&host.prompts);

    let mock = MockRelay::start(MockOptions::default()).await;
    let link = RemoteLink::new(RemoteDeps {
        setup: RemoteSetup {
            api_base: mock.base.clone(),
            web_origin: "https://amp.example.test".into(),
            ca_file: None,
            project_id: Some(2),
            host: "test-host".into(),
            os: "macos".into(),
            version: "0.0.0-test".into(),
        },
        tokens: Arc::new(FixedToken(MockOptions::default().oauth_token, USER)),
        host: Arc::clone(&host) as Arc<dyn RemoteHost>,
        feed: Arc::clone(&feed),
        keys: KeyStore::memory(),
        pins: Some(dir.join("remote-devices.json")),
        action_log: None,
        pending_ends: Some(dir.join("remote-pending-ends.json")),
        redactor: Redactor::new(),
        switches: Arc::new(|| Ok(())),
        tuning: tuning(),
    });
    let mut local = link.take_local_events().unwrap();
    let enabled = link.enable().await.expect("enable");
    let hello = mock
        .wait_event(WAIT, |e| e["op"] == "hello")
        .await
        .expect("hello");
    assert!(
        hello["body"]["ops"]
            .as_array()
            .unwrap()
            .contains(&json!("attach")),
        "attach is advertised: {hello}"
    );
    let sid = mock.session_id().unwrap();
    let hid = hello["harness_id"].as_str().unwrap().to_owned();

    let (secret, _) = pairing::parse_link_fragment(enabled.link.as_deref().unwrap()).unwrap();
    let device = KeyPair::generate();
    let msg = pairing::build_pair_request(&secret, &sid, &hid, &device, "Phone", now_ms());
    assert!(mock.send_pair_request(msg, USER, "x@example.test"));
    match tokio::time::timeout(WAIT, local.recv()).await {
        Ok(Some(LocalEvent::Pairing(p))) => p.answer.send(true).unwrap(),
        other => panic!("expected a pairing prompt, got {other:?}"),
    }
    assert!(
        mock.wait_event(WAIT, |e| e["op"] == "pair_result"
            && e["body"]["result"] == "accepted")
            .await
            .is_some()
    );

    let mut seq = now_ms();
    let mut send = |op: &str, body: Value| {
        seq += 1;
        let cmd = envelope::sign_command(
            &device,
            &sid,
            &hid,
            seq,
            now_ms(),
            &crypto::new_nonce(),
            op,
            body,
        );
        assert!(mock.send_command(&cmd));
        seq
    };
    let reply = |seq: i64| {
        let mock = &mock;
        async move {
            mock.wait_event(WAIT, |e| {
                (e["op"] == "ack" || e["op"] == "refused") && e["body"]["ref"]["seq"] == seq
            })
            .await
            .unwrap_or_else(|| panic!("no reply to {seq}: {:?}", mock.events()))
        }
    };
    let replied = |seq: i64| {
        mock.events()
            .iter()
            .any(|e| (e["op"] == "ack" || e["op"] == "refused") && e["body"]["ref"]["seq"] == seq)
    };
    let refused_with = |e: &Value, op: &str, code: &str| {
        assert_eq!(e["op"], "refused", "{e}");
        assert_eq!(e["body"]["op"], op, "{e}");
        assert_eq!(e["body"]["code"], code, "{e}");
    };
    let start = |id: &str, name: &str, data: &[u8], sha: &[u8]| {
        json!({"phase": "start", "upload_id": id, "name": name, "mime": "image/png",
               "size": data.len(), "sha256": crypto::b64u(sha)})
    };
    let chunk = |id: &str, i: usize, data: &[u8]| {
        let c = &data[i * ATTACH_CHUNK_BYTES..data.len().min((i + 1) * ATTACH_CHUNK_BYTES)];
        json!({"phase": "chunk", "upload_id": id, "index": i, "data": crypto::b64u(c)})
    };

    // 1. A 100 KiB image in three chunks: start acked, middle chunks silent, the last `done`.
    let photo = png(100_000);
    let s = send(
        "attach",
        start("u1", "../../photo.png", &photo, &Sha256::digest(&photo)),
    );
    let ack = reply(s).await;
    assert_eq!(ack["op"], "ack", "{ack}");
    assert_eq!(ack["body"]["result"], "started");
    let mids = [
        send("attach", chunk("u1", 0, &photo)),
        send("attach", chunk("u1", 1, &photo)),
    ];
    let last = send("attach", chunk("u1", 2, &photo));
    let ack = reply(last).await;
    assert_eq!(ack["op"], "ack", "{ack}");
    assert_eq!(ack["body"]["op"], "attach");
    assert_eq!(ack["body"]["result"], "done");
    assert!(
        mids.iter().all(|s| !replied(*s)),
        "middle chunks get no ack"
    );
    let path = dir.join("uploads").join("chat-42").join("u1-photo.png");
    assert_eq!(
        std::fs::read(&path).unwrap(),
        photo,
        "the file landed intact"
    );

    // 2. Oversize: refused at start.
    let s = send(
        "attach",
        json!({"phase": "start", "upload_id": "big", "name": "big.bin", "mime": "application/zip",
               "size": envelope::ATTACH_MAX_SIZE + 1, "sha256": crypto::b64u(&[0u8; 32])}),
    );
    refused_with(&reply(s).await, "attach", "upload_too_large");

    // 3. Corrupt: the hash doesn't match the bytes, so the last chunk is refused and nothing is
    // kept.
    let bad = png(50_000);
    let s = send("attach", start("u2", "bad.png", &bad, &[7u8; 32]));
    assert_eq!(reply(s).await["body"]["result"], "started");
    send("attach", chunk("u2", 0, &bad));
    let s = send("attach", chunk("u2", 1, &bad));
    refused_with(&reply(s).await, "attach", "upload_mismatch");
    assert!(!dir.join("uploads/chat-42/u2-bad.png").exists());
    assert!(!dir.join("uploads/chat-42/u2-bad.png.part").exists());

    // 4. Out of order: a gap is bad_chunk and ends the upload.
    let s = send(
        "attach",
        start("u3", "gap.png", &bad, &Sha256::digest(&bad)),
    );
    assert_eq!(reply(s).await["body"]["result"], "started");
    let s = send("attach", chunk("u3", 1, &bad));
    refused_with(&reply(s).await, "attach", "bad_chunk");
    let s = send("attach", chunk("u3", 0, &bad));
    refused_with(&reply(s).await, "attach", "unknown_upload");

    // 5. A prompt naming an upload that isn't ready is refused whole; the host hears nothing.
    let s = send(
        "prompt",
        json!({"text": "look", "client_msg_id": "m-0", "attachments": ["u1", "u2"]}),
    );
    refused_with(&reply(s).await, "prompt", "unknown_upload");
    assert!(prompts.lock().unwrap().is_empty());

    // 6. The prompt names the photo: the model text carries the path line, and this host shows
    // no images, so every viewer gets attachment_not_shown.
    let s = send(
        "prompt",
        json!({"text": "what is this?", "client_msg_id": "m-1", "attachments": ["u1"]}),
    );
    let ack = reply(s).await;
    assert_eq!(ack["body"]["result"], "started", "{ack}");
    let (_, text) = prompts.lock().unwrap()[0].clone();
    assert_eq!(
        text,
        format!(
            "what is this?\n\n[attached: ../../photo.png (image/png, 100000 bytes) at {}]",
            path.display()
        )
    );
    let notice = mock
        .wait_event(WAIT, |e| {
            is_chat(e, "notice") && e["body"]["code"] == "attachment_not_shown"
        })
        .await
        .expect("attachment_not_shown");
    assert!(
        notice["body"]["text"]
            .as_str()
            .unwrap()
            .starts_with("../../photo.png: "),
        "{notice}"
    );
    // Claimed: it can't be named again.
    let s = send(
        "prompt",
        json!({"text": "again", "client_msg_id": "m-2", "attachments": ["u1"]}),
    );
    refused_with(&reply(s).await, "prompt", "unknown_upload");

    // 7. A ready upload nobody sent is deleted when the session ends; the claimed one stays.
    let small = b"just text".to_vec();
    let s = send(
        "attach",
        json!({"phase": "start", "upload_id": "u4", "name": "n.txt", "mime": "text/plain",
               "size": small.len(), "sha256": crypto::b64u(&Sha256::digest(&small))}),
    );
    assert_eq!(reply(s).await["body"]["result"], "started");
    let s = send("attach", chunk("u4", 0, &small));
    assert_eq!(reply(s).await["body"]["result"], "done");
    let unsent = dir.join("uploads/chat-42/u4-n.txt");
    assert!(unsent.exists());

    link.disable().await;
    assert!(!unsent.exists(), "an unsent upload goes with the session");
    assert!(path.exists(), "a file the model was told about stays");
    let _ = std::fs::remove_dir_all(&dir);
}

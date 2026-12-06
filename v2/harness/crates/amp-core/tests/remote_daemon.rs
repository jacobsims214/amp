//! #6282 (protocol.md 12.6, #6303, #6304, #6305): a daemon keeps its remote session across
//! restarts. Three links in turn on one state directory and one harness key play three processes
//! of the same daemon against the in-process mock relay.
//!
//! Run with `cargo test -p amp-core --features mock-relay --test remote_daemon`.

#![cfg(feature = "mock-relay")]

use std::{sync::Arc, time::Duration};

use amp_core::{
    chat_event::PromptOrigin,
    manager_feed::ManagerFeed,
    remote::{
        FixedToken, HostStatus, LinkTuning, RemoteDeps, RemoteHost, RemoteLink, RemoteSetup,
        crypto::{self, KeyPair, KeyStore},
        daemon::{DaemonStore, SEQ_BLOCK},
        envelope::{self, HarnessMode},
        mock_relay::{MockOptions, MockRelay, is_chat},
        redact::Redactor,
        relay::now_ms,
    },
};
use futures::future::BoxFuture;
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);
const USER: i64 = 1001;

struct Host;

impl RemoteHost for Host {
    fn start_prompt(&self, _: String, _: String, _: PromptOrigin) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }
    fn stop(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    fn status(&self) -> HostStatus {
        HostStatus::default()
    }
    fn session_file(&self) -> Option<std::path::PathBuf> {
        Some("/state/sessions/manager/chat.jsonl".into())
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

/// One process of the daemon: a link on `dir` with the harness key in `keys`.
fn daemon(mock: &MockRelay, dir: &std::path::Path, keys: &KeyStore) -> RemoteLink {
    let feed = ManagerFeed::new();
    let _flusher = feed.spawn_flusher();
    let link = RemoteLink::new(RemoteDeps {
        setup: RemoteSetup {
            api_base: mock.base.clone(),
            web_origin: "https://amp.example.test".into(),
            ca_file: None,
            project_id: Some(2),
            host: "agent-container".into(),
            os: "linux".into(),
            version: "0.0.0-test".into(),
        },
        tokens: Arc::new(FixedToken(MockOptions::default().oauth_token, USER)),
        host: Arc::new(Host),
        feed,
        keys: keys.clone(),
        pins: Some(dir.join("remote-devices.json")),
        action_log: None,
        pending_ends: Some(dir.join("remote-pending-ends.json")),
        redactor: Redactor::new(),
        switches: Arc::new(|| Ok(())),
        tuning: tuning(),
    });
    link.set_mode(HarnessMode::Daemon);
    link.set_daemon_store(DaemonStore::new(dir));
    link
}

fn count(mock: &MockRelay, kind: &str) -> usize {
    mock.requests().iter().filter(|r| *r == kind).count()
}

/// The newest `harness_restarted` notice's seq, once there is one after `after`.
async fn restarted_after(mock: &MockRelay, after: i64) -> Value {
    mock.wait_event(WAIT, |e| {
        is_chat(e, "notice")
            && e["body"]["code"] == "harness_restarted"
            && e["seq"].as_i64().unwrap_or(0) > after
    })
    .await
    .unwrap_or_else(|| panic!("no harness_restarted after {after}: {:?}", mock.events()))
}

fn last_seq(mock: &MockRelay) -> i64 {
    mock.events()
        .last()
        .and_then(|e| e["seq"].as_i64())
        .unwrap_or(0)
}

/// The seq of the first event accepted after `after` (a status may precede the hello).
fn first_after(mock: &MockRelay, after: i64) -> i64 {
    mock.events()
        .iter()
        .filter_map(|e| e["seq"].as_i64())
        .find(|s| *s > after)
        .unwrap_or(0)
}

fn command(device: &KeyPair, sid: &str, hid: &str, seq: i64) -> String {
    envelope::sign_command(
        device,
        sid,
        hid,
        seq,
        now_ms(),
        &crypto::new_nonce(),
        "stop",
        json!({}),
    )
}

/// The answer (`ack` or `refused`) to the command with `seq`.
async fn answer(mock: &MockRelay, seq: i64) -> Value {
    mock.wait_event(WAIT, |e| {
        (e["op"] == "ack" || e["op"] == "refused") && e["body"]["ref"]["seq"] == seq
    })
    .await
    .unwrap_or_else(|| panic!("no answer to {seq}: {:?}", mock.events()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restarted_daemon_resumes_its_session_and_its_command_state() {
    let dir = std::env::temp_dir().join(format!(
        "amp-remote-daemon-{}-{}",
        std::process::id(),
        crypto::b64u(&crypto::random_bytes(6))
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = DaemonStore::new(&dir);
    let keys = KeyStore::memory();
    let mock = MockRelay::start(MockOptions::default()).await;

    // Process 1 registers a daemon session and records it.
    let one = daemon(&mock, &dir, &keys);
    let on = one.enable().await.expect("enable");
    let sid = on.session_id.clone();
    assert_eq!(mock.session_mode(&sid).as_deref(), Some("daemon"));
    let hello = mock.wait_event(WAIT, |e| e["op"] == "hello").await.unwrap();
    let hid = hello["harness_id"].as_str().unwrap().to_owned();
    let rec = store.load().expect("the record");
    assert_eq!(rec.session_id, sid);
    assert_eq!(rec.harness_id, hid);
    assert_eq!(rec.project_id, 2);
    assert_eq!(rec.origin, mock.base);
    assert_eq!(
        rec.chat_session.as_deref(),
        Some("/state/sessions/manager/chat.jsonl")
    );
    assert!(
        rec.seq_ceiling.unwrap() >= SEQ_BLOCK - 1,
        "the first event reserved a block: {rec:?}"
    );

    // A device approved in AMP sends a command: its seq is on disk before it is acted on.
    let device = KeyPair::generate();
    assert!(
        mock.wait_until(WAIT, |m| m.harness_record(&hid).is_some())
            .await
    );
    let rid = mock.add_device_request(
        &envelope::sign_device_request(
            &device,
            &crypto::new_nonce(),
            &sid,
            &hid,
            "Safari on iPhone",
            now_ms(),
            &crypto::new_nonce(),
        ),
        USER,
        "jsims@example.test",
    );
    mock.decide_device_request(&rid, true).unwrap();
    assert!(
        mock.wait_until(WAIT, |m| m
            .device_request(&rid)
            .is_some_and(|r| r["state"] == "pinned"))
            .await
    );
    let seq1 = now_ms();
    let old = command(&device, &sid, &hid, seq1);
    assert!(mock.send_command(&old));
    assert_eq!(answer(&mock, seq1).await["op"], "ack");
    let seqs = std::fs::read_to_string(store.seq_path()).unwrap();
    let seqs: Value = serde_json::from_str(&seqs).unwrap();
    assert_eq!(seqs["session_id"], sid);
    assert_eq!(seqs["last_seq"][device.id()], seq1);

    // It stops for a restart: no bye, no DELETE, the session stays live.
    one.suspend().await;
    assert_eq!(mock.ended_of(&sid), None);
    assert_eq!(count(&mock, "delete"), 0);
    assert!(!mock.events().iter().any(|e| e["op"] == "bye"));
    assert!(store.load().is_some(), "the record stays");
    let before = last_seq(&mock);

    // Process 2: the same session, its seqs contiguous after the relay's accepted_through.
    let two = daemon(&mock, &dir, &keys);
    let on = two.enable().await.expect("resume");
    assert_eq!(on.session_id, sid, "the same session id");
    assert_eq!(count(&mock, "register"), 1, "no new registration");
    let notice = restarted_after(&mock, before).await;
    let hello2 = mock
        .wait_event(WAIT, |e| {
            e["op"] == "hello" && e["seq"].as_i64().unwrap_or(0) > before
        })
        .await
        .unwrap();
    assert_eq!(
        first_after(&mock, before),
        before + 1,
        "continues at accepted_through + 1"
    );
    assert!(
        notice["seq"].as_i64() > hello2["seq"].as_i64(),
        "after hello"
    );
    assert_eq!(notice["body"]["level"], "info");
    assert_eq!(notice["body"]["text"], "The agent restarted.");
    // A command the old process accepted, replayed into the new one: seq_not_increasing.
    assert!(mock.send_command(&old));
    let refused = mock
        .wait_event(WAIT, |e| {
            e["op"] == "refused" && e["seq"].as_i64().unwrap_or(0) > before
        })
        .await
        .unwrap();
    assert_eq!(refused["body"]["code"], "seq_not_increasing", "{refused}");
    assert_eq!(refused["body"]["last_seq"], seq1);
    // The device's next command passes.
    let seq2 = seq1 + 1;
    assert!(mock.send_command(&command(&device, &sid, &hid, seq2)));
    assert_eq!(answer(&mock, seq2).await["op"], "ack");
    two.suspend().await;

    // Process 3, after a relay restart: accepted_through is null, so the seqs jump past the
    // stored ceiling (above anything a browser applied).
    mock.forget_accepted();
    let ceiling = store.load().unwrap().seq_ceiling.unwrap();
    let before = last_seq(&mock);
    assert!(ceiling >= before);
    let three = daemon(&mock, &dir, &keys);
    assert_eq!(three.enable().await.expect("resume").session_id, sid);
    mock.wait_event(WAIT, |e| {
        e["op"] == "hello" && e["seq"].as_i64().unwrap_or(0) > before
    })
    .await
    .unwrap();
    assert_eq!(first_after(&mock, before), ceiling + 1, "seq_ceiling + 1");
    restarted_after(&mock, ceiling).await;
    assert!(
        mock.wait_until(WAIT, |_| store
            .load()
            .is_some_and(|r| r.seq_ceiling.unwrap() >= ceiling + SEQ_BLOCK - 1))
            .await,
        "a new block was reserved before signing past the old ceiling"
    );

    // A real end drops the record: the next start registers a new daemon session.
    three.disable().await;
    assert!(mock.ended_of(&sid).is_some());
    assert!(store.load().is_none());
    assert!(!store.seq_path().exists());
    let four = daemon(&mock, &dir, &keys);
    let on = four.enable().await.expect("register");
    assert_ne!(on.session_id, sid);
    assert_eq!(count(&mock, "register"), 2);
    assert_eq!(mock.session_mode(&on.session_id).as_deref(), Some("daemon"));
    assert_eq!(store.load().unwrap().session_id, on.session_id);
    four.disable().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// A session the relay ended while the daemon was down (superseded, revoked) is not resumed:
/// the record is dropped and a new session registered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_ended_while_down_is_replaced() {
    let dir = std::env::temp_dir().join(format!(
        "amp-remote-daemon-gone-{}-{}",
        std::process::id(),
        crypto::b64u(&crypto::random_bytes(6))
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let store = DaemonStore::new(&dir);
    let keys = KeyStore::memory();
    let mock = MockRelay::start(MockOptions::default()).await;
    let one = daemon(&mock, &dir, &keys);
    let sid = one.enable().await.unwrap().session_id;
    mock.wait_event(WAIT, |e| e["op"] == "hello").await.unwrap();
    one.suspend().await;
    mock.end_session("superseded");
    let two = daemon(&mock, &dir, &keys);
    let new = two.enable().await.unwrap().session_id;
    assert_ne!(new, sid);
    assert_eq!(store.load().unwrap().session_id, new);
    assert!(
        !mock
            .events()
            .iter()
            .any(|e| is_chat(e, "notice") && e["body"]["code"] == "harness_restarted"),
        "a new session is no restart"
    );
    two.disable().await;
    let _ = std::fs::remove_dir_all(&dir);
}

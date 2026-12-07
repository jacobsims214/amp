//! #6332 (protocol.md 5.9.5: "The harness MUST let the agent's file tools read this directory"):
//! the directory a remote upload lands in is always the tool policy's own uploads directory, so
//! the model's `read` of a claimed attachment's path is allowed:
//!
//! - a `/sessions` resume while remote control is on (an upload made before it and one made
//!   after it, both claimed after it);
//! - `/remote` turned on with a fence still on another session's directory (the link's directory
//!   wins, as the host is told it);
//! - no session file at all (`serve --no-session`, a memory chat): the remote session's id.
//!
//! The link, the in-process mock relay, and a host that forwards `uploads_dir` to a
//! [`ToolPolicy`] the way amp-harness's `WithSessionFile` does.
//!
//! Run with `cargo test -p amp-core --features mock-relay --test remote_uploads_fence`.

#![cfg(feature = "mock-relay")]

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use amp_core::{
    chat_event::PromptOrigin,
    manager_feed::ManagerFeed,
    policy::{DenialReason, Policy, ToolPolicy},
    remote::{
        FixedToken, HostStatus, LinkTuning, LocalEvent, RemoteDeps, RemoteHost, RemoteLink,
        RemoteSetup,
        crypto::{self, KeyPair, KeyStore},
        envelope,
        mock_relay::{MockOptions, MockRelay},
        pairing,
        redact::Redactor,
        relay::now_ms,
        uploads::{UPLOADS_DIR, session_uploads_dir},
    },
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const WAIT: Duration = Duration::from_secs(20);
const USER: i64 = 1001;

/// The chat: records the model text of the prompts it starts, writes the session file in `file`
/// (a `/sessions` resume replaces it), and fences `policy` where the link says it keeps uploads.
struct Host {
    prompts: Arc<Mutex<Vec<String>>>,
    file: Mutex<Option<PathBuf>>,
    policy: Arc<ToolPolicy>,
}

impl RemoteHost for Host {
    fn start_prompt(&self, _: String, text: String, _: PromptOrigin) -> BoxFuture<'static, bool> {
        self.prompts.lock().unwrap().push(text);
        Box::pin(async { true })
    }
    fn stop(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    fn status(&self) -> HostStatus {
        HostStatus::default()
    }
    fn session_file(&self) -> Option<PathBuf> {
        self.file.lock().unwrap().clone()
    }
    fn uploads_dir(&self, root: &Path, own: &Path) {
        self.policy.set_uploads(root, Some(own.to_path_buf()));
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

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "amp-uploads-fence-{tag}-{}-{}",
        std::process::id(),
        crypto::b64u(&crypto::random_bytes(6))
    ));
    std::fs::create_dir_all(dir.join("wt/docs")).unwrap();
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    // Canonical, so the paths the link reports and the ones asserted here compare equal.
    dir.canonicalize().unwrap()
}

/// The chat's policy, its reads confined to the worktree's docs (outside the fence, a path in
/// the state dir is denied by the rules), with the fence `Runtime::build` gives it: `own` for
/// the session file it was built with, none without one.
fn chat_policy(dir: &Path, built_with: Option<&Path>) -> Arc<ToolPolicy> {
    let p = Policy::parse(Some(&json!({"read": {"*": "deny", "docs/**": "allow"}}))).unwrap();
    let policy = Arc::new(ToolPolicy::new("amp-manager", false, p, dir.join("wt")));
    policy.set_uploads(
        dir.join(UPLOADS_DIR),
        built_with.and_then(|f| session_uploads_dir(dir, f)),
    );
    policy
}

fn read(policy: &ToolPolicy, path: &Path) -> Result<(), DenialReason> {
    policy
        .check("read", &json!({"path": path.display().to_string()}))
        .map_err(|d| d.reason)
}

/// A paired phone on a link enabled for `host`, which signs commands and waits for their replies.
struct Phone {
    mock: MockRelay,
    link: RemoteLink,
    device: KeyPair,
    sid: String,
    hid: String,
    seq: i64,
}

impl Phone {
    async fn pair(dir: &Path, host: Arc<Host>) -> Self {
        let feed = ManagerFeed::new();
        let _flusher = feed.spawn_flusher();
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
            host: host as Arc<dyn RemoteHost>,
            feed,
            keys: KeyStore::memory(),
            // `<state>` is the pin file's directory: `dir`, as the policy's state dir.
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
        Self {
            mock,
            link,
            device,
            sid,
            hid,
            seq: now_ms(),
        }
    }

    /// Sends `op` and returns its ack (a refusal fails the test).
    async fn send(&mut self, op: &str, body: Value) -> Value {
        self.seq += 1;
        let seq = self.seq;
        let cmd = envelope::sign_command(
            &self.device,
            &self.sid,
            &self.hid,
            seq,
            now_ms(),
            &crypto::new_nonce(),
            op,
            body,
        );
        assert!(self.mock.send_command(&cmd));
        let reply = self
            .mock
            .wait_event(WAIT, |e| {
                (e["op"] == "ack" || e["op"] == "refused") && e["body"]["ref"]["seq"] == seq
            })
            .await
            .unwrap_or_else(|| panic!("no reply to {op} {seq}"));
        assert_eq!(reply["op"], "ack", "{reply}");
        reply
    }

    /// Uploads `data` as `name` in one chunk: ready when this returns.
    async fn upload(&mut self, id: &str, name: &str, data: &[u8]) {
        let start = json!({"phase": "start", "upload_id": id, "name": name,
            "mime": "text/plain", "size": data.len(),
            "sha256": crypto::b64u(&Sha256::digest(data))});
        assert_eq!(
            self.send("attach", start).await["body"]["result"],
            "started"
        );
        let chunk = json!({"phase": "chunk", "upload_id": id, "index": 0,
            "data": crypto::b64u(data)});
        assert_eq!(self.send("attach", chunk).await["body"]["result"], "done");
    }

    /// A prompt naming `ids`; started at once (the host is idle).
    async fn prompt(&mut self, text: &str, ids: &[&str]) {
        let body = json!({"text": text, "client_msg_id": format!("m-{}", self.seq),
            "attachments": ids});
        assert_eq!(self.send("prompt", body).await["body"]["result"], "started");
    }
}

/// The path of each `[attached: … at <path>]` line in a prompt's model text.
fn attached_paths(text: &str) -> Vec<PathBuf> {
    text.lines()
        .filter_map(|l| l.strip_prefix("[attached: "))
        .filter_map(|l| l.rsplit_once(" at "))
        .map(|(_, p)| PathBuf::from(p.trim_end_matches(']')))
        .collect()
}

/// The last prompt's attachment paths, each checked readable by the chat's policy (the area
/// is its own) with the bytes uploaded.
fn assert_readable(host: &Host, want: &[(&Path, &[u8])]) {
    let text = host
        .prompts
        .lock()
        .unwrap()
        .last()
        .cloned()
        .expect("a prompt");
    let paths = attached_paths(&text);
    assert_eq!(paths.len(), want.len(), "{text}");
    for (path, (dir, bytes)) in paths.iter().zip(want) {
        assert_eq!(path.parent(), Some(*dir), "{text}");
        assert_eq!(std::fs::read(path).unwrap(), *bytes, "{}", path.display());
        assert_eq!(
            read(&host.policy, path),
            Ok(()),
            "the model may read {}",
            path.display()
        );
    }
}

/// A `/sessions` resume while remote control is on: the fence moves to the resumed file (what
/// `ChatSessions::switch` does), an upload made before it is moved there when a prompt claims
/// it, and one made after lands there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_resume_while_remote_is_on_keeps_uploads_readable() {
    let dir = scratch("resume");
    let (a, b) = (
        dir.join("sessions/chat-a.jsonl"),
        dir.join("sessions/chat-b.jsonl"),
    );
    let host = Arc::new(Host {
        prompts: Default::default(),
        file: Mutex::new(Some(a.clone())),
        policy: chat_policy(&dir, Some(&a)),
    });
    let mut phone = Phone::pair(&dir, Arc::clone(&host)).await;
    let (dir_a, dir_b) = (
        session_uploads_dir(&dir, &a).unwrap(),
        session_uploads_dir(&dir, &b).unwrap(),
    );

    phone.upload("u1", "before.txt", b"before").await;
    assert!(dir_a.join("u1-before.txt").exists());

    // The resume: the chat writes chat-b now, and the switch points the fence at its directory.
    *host.file.lock().unwrap() = Some(b.clone());
    host.policy
        .set_uploads(dir.join(UPLOADS_DIR), session_uploads_dir(&dir, &b));
    assert_eq!(
        read(&host.policy, &dir_a.join("u1-before.txt")),
        Err(DenialReason::OtherUploads),
        "the old directory is another session's now"
    );

    phone.upload("u2", "after.txt", b"after").await;
    assert!(
        dir_b.join("u2-after.txt").exists(),
        "lands in the resumed dir"
    );

    // One prompt (the host never ends its run, so a second would queue) names both.
    phone.prompt("both", &["u1", "u2"]).await;
    assert_readable(&host, &[(&dir_b, b"before"), (&dir_b, b"after")]);
    assert!(!dir_a.join("u1-before.txt").exists(), "moved, not copied");

    phone.link.disable().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// `/remote` after a resume, with the fence still on the file the chat was built with: the link
/// keeps uploads in the resumed file's directory and the host fences that one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_after_a_resume_fences_the_directory_it_writes() {
    let dir = scratch("after");
    let (a, b) = (
        dir.join("sessions/chat-a.jsonl"),
        dir.join("sessions/chat-b.jsonl"),
    );
    let host = Arc::new(Host {
        prompts: Default::default(),
        file: Mutex::new(Some(b.clone())),
        policy: chat_policy(&dir, Some(&a)),
    });
    let mut phone = Phone::pair(&dir, Arc::clone(&host)).await;
    phone.upload("u1", "notes.txt", b"notes").await;
    phone.prompt("read it", &["u1"]).await;
    assert_readable(
        &host,
        &[(&session_uploads_dir(&dir, &b).unwrap(), b"notes")],
    );
    phone.link.disable().await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// No session file (`serve --no-session`, a memory chat): `Runtime::build` gave no own directory;
/// the link keeps uploads under the remote session's id and that becomes the chat's own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_session_file_the_remote_sessions_dir_is_the_chats_own() {
    let dir = scratch("nosession");
    let host = Arc::new(Host {
        prompts: Default::default(),
        file: Mutex::new(None),
        policy: chat_policy(&dir, None),
    });
    let mut phone = Phone::pair(&dir, Arc::clone(&host)).await;
    let own = dir
        .join(UPLOADS_DIR)
        .join(amp_core::remote::uploads::session_dir_name(&phone.sid));
    phone.upload("u1", "a.txt", b"alpha").await;
    phone.upload("u2", "b.txt", b"beta").await;
    phone.prompt("both", &["u1", "u2"]).await;
    assert_readable(&host, &[(&own, b"alpha"), (&own, b"beta")]);
    phone.link.disable().await;
    let _ = std::fs::remove_dir_all(&dir);
}

//! #6276 (protocol.md 7.8, 8.5, 12.6, 13.1): device approval through AMP, the harness side. The
//! link, the in-process mock relay with amp-api's `/harness/v1/` next to it, and a host that does
//! nothing; the test plays the browser (a signed device request) and the owner in the AMP UI
//! (approve / deny), and answers the keyboard question as the TUI would.
//!
//! Run with `cargo test -p amp-core --features mock-relay --test remote_device_approval`.

#![cfg(feature = "mock-relay")]

use std::{sync::Arc, time::Duration};

use amp_core::{
    chat_event::{ChatEvent, NoticeLevel, PromptOrigin},
    manager_feed::ManagerFeed,
    remote::{
        FixedToken, HostStatus, LinkTuning, LocalEvent, PairingPrompt, RemoteDeps, RemoteHost,
        RemoteLink, RemoteSetup,
        crypto::{self, KeyPair, KeyStore},
        envelope::{self, HarnessMode, PairVia},
        mock_relay::{MockOptions, MockRelay, is_chat},
        redact::Redactor,
        relay::now_ms,
    },
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedReceiver;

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

struct Rig {
    mock: MockRelay,
    link: RemoteLink,
    local: UnboundedReceiver<LocalEvent>,
    /// The manager feed the link forwards to the viewers.
    feed: Arc<ManagerFeed>,
    dir: std::path::PathBuf,
    sid: String,
    hid: String,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// A link on the mock, turned on (`mode` set first), with its identity published.
async fn rig(tag: &str, mode: HarnessMode, harness_v1: bool) -> Rig {
    rig_with(tag, mode, harness_v1, |_| {}).await
}

/// [`rig`], with `setup` run on the link before it is turned on.
async fn rig_with(
    tag: &str,
    mode: HarnessMode,
    harness_v1: bool,
    setup: impl FnOnce(&RemoteLink),
) -> Rig {
    let dir = std::env::temp_dir().join(format!(
        "amp-remote-devreq-{tag}-{}-{}",
        std::process::id(),
        crypto::b64u(&crypto::random_bytes(6))
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let feed = ManagerFeed::new();
    let _flusher = feed.spawn_flusher();
    let mock = MockRelay::start(MockOptions::default()).await;
    mock.set_harness_v1_gone(!harness_v1);
    let link = RemoteLink::new(RemoteDeps {
        setup: RemoteSetup {
            api_base: mock.base.clone(),
            web_origin: "https://amp.example.test".into(),
            ca_file: None,
            project_id: Some(2),
            host: "test-host".into(),
            os: "linux".into(),
            version: "0.0.0-test".into(),
        },
        tokens: Arc::new(FixedToken(MockOptions::default().oauth_token, USER)),
        host: Arc::new(Host),
        feed: Arc::clone(&feed),
        keys: KeyStore::memory(),
        pins: Some(dir.join("remote-devices.json")),
        action_log: None,
        pending_ends: Some(dir.join("remote-pending-ends.json")),
        redactor: Redactor::new(),
        switches: Arc::new(|| Ok(())),
        tuning: tuning(),
    });
    link.set_mode(mode);
    setup(&link);
    let local = link.take_local_events().unwrap();
    link.enable().await.expect("enable");
    let hello = mock
        .wait_event(WAIT, |e| e["op"] == "hello")
        .await
        .expect("hello");
    let sid = mock.session_id().unwrap();
    let hid = hello["harness_id"].as_str().unwrap().to_owned();
    if harness_v1 {
        assert!(
            mock.wait_until(WAIT, |m| m.harness_record(&hid).is_some())
                .await,
            "the identity is published"
        );
        // The first read of the requests, after the publish.
        assert!(
            mock.wait_until(WAIT, |m| m
                .requests()
                .iter()
                .any(|r| r == "device_requests"))
                .await
        );
    }
    Rig {
        mock,
        link,
        local,
        feed,
        dir,
        sid,
        hid,
    }
}

impl Rig {
    /// A device's signed request for this session (7.8.2), stored in "amp-api" and hinted.
    fn request(&self, device: &KeyPair, name: &str) -> String {
        let rid = crypto::new_nonce();
        let signed = envelope::sign_device_request(
            device,
            &rid,
            &self.sid,
            &self.hid,
            name,
            now_ms(),
            &crypto::new_nonce(),
        );
        self.mock
            .add_device_request(&signed, USER, "jsims@example.test")
    }

    async fn prompt(&mut self) -> PairingPrompt {
        loop {
            match tokio::time::timeout(WAIT, self.local.recv()).await {
                Ok(Some(LocalEvent::Pairing(p))) => return p,
                Ok(Some(LocalEvent::Notice { .. })) => continue,
                other => panic!("expected a keyboard question, got {other:?}"),
            }
        }
    }

    async fn pair_result(&self, rid: &str) -> Value {
        self.mock
            .wait_event(WAIT, |e| {
                e["op"] == "pair_result" && e["body"]["pairing_id"] == rid
            })
            .await
            .unwrap_or_else(|| panic!("no pair_result for {rid}: {:?}", self.mock.events()))
    }

    async fn state(&self, rid: &str, want: &str) -> Value {
        let mut last = Value::Null;
        self.mock
            .wait_until(WAIT, |m| {
                last = m.device_request(rid).unwrap_or_default();
                last["state"] == want
            })
            .await;
        assert_eq!(last["state"], want, "{last}");
        last
    }

    fn notices(&mut self) -> Vec<(NoticeLevel, String)> {
        let mut out = Vec::new();
        while let Ok(e) = self.local.try_recv() {
            if let LocalEvent::Notice { level, text, .. } = e {
                out.push((level, text));
            }
        }
        out
    }

    fn pinned(&self, device: &KeyPair) -> Option<amp_core::remote::pairing::StoredPin> {
        self.link
            .devices()
            .unwrap()
            .into_iter()
            .find(|p| p.device_id == device.id())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approved_in_amp_pins_the_device_and_announces_it() {
    let mut r = rig("approve", HarnessMode::Interactive, true).await;
    let proof = r.mock.harness_record(&r.hid).unwrap();
    assert_eq!(proof["mode"], "interactive");
    assert_eq!(proof["host"], "test-host");

    let device = KeyPair::generate();
    let rid = r.request(&device, "Safari on iPhone");
    // The TUI is asked too (7.8.4), with the device's display fingerprint.
    let prompt = r.prompt().await;
    assert_eq!(prompt.via, PairVia::Amp);
    let fp = crypto::fingerprint_display(device.public_raw());
    assert_eq!(
        prompt.question(),
        format!(
            "Allow \"Safari on iPhone\" (jsims@example.test) to control this session? device \
             {fp} [y/N] (or approve in AMP)"
        )
    );
    assert!(
        r.pinned(&device).is_none(),
        "nothing is pinned while pending"
    );

    // The owner approves in AMP: first decision wins, the keyboard question closes.
    r.mock.decide_device_request(&rid, true).unwrap();
    let res = r.pair_result(&rid).await;
    assert_eq!(res["device_id"], device.id());
    assert_eq!(res["body"]["result"], "accepted", "{res}");
    assert_eq!(res["body"]["via"], "amp");
    assert_eq!(res["body"]["tries_left"], Value::Null);
    let until = res["body"]["pinned_until_ms"].as_i64().unwrap();
    let row = r.state(&rid, "pinned").await;
    assert_eq!(row["pinned_until_ms"], until);
    let pin = r.pinned(&device).expect("pinned");
    assert_eq!(pin.via, Some(PairVia::Amp));
    assert_eq!(pin.name, "Safari on iPhone");
    assert!(
        r.mock.wait_until(WAIT, |_| prompt.answer.is_closed()).await,
        "the keyboard question is let go"
    );
    // device_added: to every viewer, and to the TUI.
    let added = r
        .mock
        .wait_event(WAIT, |e| {
            is_chat(e, "notice") && e["body"]["code"] == "device_added"
        })
        .await
        .expect("device_added");
    assert_eq!(added["body"]["level"], "warn");
    let text = added["body"]["text"].as_str().unwrap();
    assert!(text.contains("\"Safari on iPhone\""), "{text}");
    assert!(text.contains(&fp), "{text}");
    assert!(
        r.notices()
            .iter()
            .any(|(l, t)| *l == NoticeLevel::Warn && t == text),
        "the TUI shows the same line"
    );

    // The pinned device's commands are accepted now.
    let stop = envelope::sign_command(
        &device,
        &r.sid,
        &r.hid,
        now_ms(),
        now_ms(),
        &crypto::new_nonce(),
        "stop",
        json!({}),
    );
    assert!(r.mock.send_command(&stop));
    let ack = r
        .mock
        .wait_event(WAIT, |e| e["op"] == "ack" || e["op"] == "refused")
        .await
        .unwrap();
    assert_eq!(ack["op"], "ack", "{ack}");

    // A second hint for the same request does nothing more (handled, 7.8.5 step 7).
    let results = |m: &MockRelay| {
        m.events()
            .iter()
            .filter(|e| e["op"] == "pair_result")
            .count()
    };
    r.mock
        .push("device_request", &json!({"request_id": rid}).to_string());
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(results(&r.mock), 1);

    // AMP revokes this one device (8.3): only it is unpinned.
    let other = KeyPair::generate();
    let rid2 = r.request(&other, "Chrome on macOS");
    let _ = r.prompt().await;
    r.mock.decide_device_request(&rid2, true).unwrap();
    r.state(&rid2, "pinned").await;
    assert!(r.pinned(&other).is_some());
    r.mock.push(
        "device_revoked",
        &json!({"device_id": device.id()}).to_string(),
    );
    assert!(
        r.mock
            .wait_until(WAIT, |_| r.pinned(&device).is_none())
            .await,
        "the revoked device is unpinned"
    );
    assert!(r.pinned(&other).is_some(), "the other device stays");
    r.link.disable().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn denied_in_amp_rejects_the_device() {
    let mut r = rig("deny", HarnessMode::Interactive, true).await;
    let device = KeyPair::generate();
    let rid = r.request(&device, "Safari on iPhone");
    let prompt = r.prompt().await;
    r.mock.decide_device_request(&rid, false).unwrap();
    let res = r.pair_result(&rid).await;
    assert_eq!(res["body"]["result"], "rejected", "{res}");
    assert_eq!(res["body"]["code"], "rejected");
    assert_eq!(res["body"]["via"], "amp");
    assert!(r.pinned(&device).is_none());
    assert_eq!(r.mock.device_request(&rid).unwrap()["state"], "denied");
    assert!(
        r.mock.wait_until(WAIT, |_| prompt.answer.is_closed()).await,
        "the keyboard question is let go"
    );
    // A `y` now is too late: AMP's answer stands.
    assert!(prompt.answer.send(true).is_err());
    assert!(
        r.notices()
            .iter()
            .any(|(_, t)| t.contains("was denied in AMP")),
    );
    assert!(
        !r.mock
            .events()
            .iter()
            .any(|e| is_chat(e, "notice") && e["body"]["code"] == "device_added")
    );
    r.link.disable().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_y_at_the_keyboard_signs_the_decision_and_pins_without_a_notice() {
    let mut r = rig("keyboard", HarnessMode::Interactive, true).await;
    let device = KeyPair::generate();
    let rid = r.request(&device, "Safari on iPhone");
    let prompt = r.prompt().await;
    prompt.answer.send(true).unwrap();
    // amp-api took the signed proof (8.5.3) as the keyboard's.
    let row = r.state(&rid, "pinned").await;
    assert_eq!(row["decided_via"], "keyboard");
    let res = r.pair_result(&rid).await;
    assert_eq!(res["body"]["result"], "accepted", "{res}");
    assert_eq!(res["body"]["via"], "amp");
    assert_eq!(r.pinned(&device).unwrap().via, Some(PairVia::Amp));
    // A person was at the keyboard: no device_added.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !r.mock
            .events()
            .iter()
            .any(|e| is_chat(e, "notice") && e["body"]["code"] == "device_added"),
        "{:?}",
        r.mock.events()
    );

    // N at the keyboard denies, signed the same way.
    let other = KeyPair::generate();
    let rid2 = r.request(&other, "Chrome on macOS");
    let prompt = r.prompt().await;
    prompt.answer.send(false).unwrap();
    let row = r.state(&rid2, "denied").await;
    assert_eq!(row["decided_via"], "keyboard");
    let res = r.pair_result(&rid2).await;
    assert_eq!(res["body"]["result"], "rejected", "{res}");
    assert!(r.pinned(&other).is_none());
    r.link.disable().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemon_never_asks_and_never_decides() {
    let mut r = rig("daemon", HarnessMode::Daemon, true).await;
    assert_eq!(r.mock.harness_record(&r.hid).unwrap()["mode"], "daemon");
    let device = KeyPair::generate();
    let rid = r.request(&device, "Safari on iPhone");
    // Read, but no keyboard question.
    let reads = |m: &MockRelay| {
        m.requests()
            .iter()
            .filter(|x| *x == "device_requests")
            .count()
    };
    let before = reads(&r.mock);
    assert!(r.mock.wait_until(WAIT, |m| reads(m) > before).await);
    tokio::time::sleep(Duration::from_millis(300)).await;
    while let Ok(e) = r.local.try_recv() {
        assert!(
            !matches!(e, LocalEvent::Pairing(_)),
            "a daemon asks nobody: {e:?}"
        );
    }
    assert!(
        !r.mock.requests().iter().any(|x| x == "decision"),
        "a daemon never signs a decision"
    );
    assert_eq!(r.mock.device_request(&rid).unwrap()["state"], "pending");
    // AMP is the only path.
    r.mock.decide_device_request(&rid, true).unwrap();
    r.state(&rid, "pinned").await;
    assert!(r.pinned(&device).is_some());
    assert!(
        r.mock
            .wait_event(WAIT, |e| is_chat(e, "notice")
                && e["body"]["code"] == "device_added")
            .await
            .is_some()
    );
    r.link.disable().await;
}

/// #6346: `amp-harness serve`'s shell puts every link notice in the manager feed (as the view's
/// `feed_notice` does, with no code), and the link forwards the feed to the viewers. An AMP
/// approval reaches a daemon's viewers once, as the coded device_added notice.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_daemons_viewers_get_device_added_once() {
    let mut r = rig("daemon-once", HarnessMode::Daemon, true).await;
    let device = KeyPair::generate();
    let rid = r.request(&device, "Chrome on macOS");
    r.mock.decide_device_request(&rid, true).unwrap();
    r.state(&rid, "pinned").await;
    let added = r
        .mock
        .wait_event(WAIT, |e| {
            is_chat(e, "notice") && e["body"]["code"] == "device_added"
        })
        .await
        .expect("device_added");
    let text = added["body"]["text"].as_str().unwrap().to_owned();
    assert!(text.contains("\"Chrome on macOS\""), "{text}");
    // Play the serve shell: whatever the link told its transcript goes to the feed.
    for (level, line) in r.notices() {
        r.feed.push(ChatEvent::notice(level, None, &line));
    }
    // A marker after them: once it is out, everything pushed before it is too.
    r.feed.push(ChatEvent::notice(
        NoticeLevel::Info,
        Some("marker"),
        "marker",
    ));
    assert!(
        r.mock
            .wait_event(WAIT, |e| is_chat(e, "notice")
                && e["body"]["code"] == "marker")
            .await
            .is_some(),
        "the feed reaches the viewers"
    );
    let copies: Vec<Value> = r
        .mock
        .events()
        .into_iter()
        .filter(|e| is_chat(e, "notice") && e["body"]["text"] == text.as_str())
        .collect();
    assert_eq!(
        copies.len(),
        1,
        "one device_added for the viewers: {copies:?}"
    );
    assert_eq!(copies[0]["body"]["code"], "device_added");
    r.link.disable().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_request_that_fails_the_check_is_reported_failed() {
    let mut r = rig("bad", HarnessMode::Interactive, true).await;
    let device = KeyPair::generate();
    // Signed by another key than the one it names: bad_signature (7.8.5 step 6).
    let rid = crypto::new_nonce();
    let mut signed = envelope::sign_device_request(
        &device,
        &rid,
        &r.sid,
        &r.hid,
        "Mallory",
        now_ms(),
        &crypto::new_nonce(),
    );
    let forger = KeyPair::generate();
    signed["sig"] = json!(
        envelope::sign_device_request(
            &forger,
            &rid,
            &r.sid,
            &r.hid,
            "Mallory",
            now_ms(),
            &crypto::new_nonce(),
        )["sig"]
    );
    r.mock
        .add_device_request(&signed, USER, "jsims@example.test");
    let row = r.state(&rid, "failed").await;
    assert_eq!(row["result_code"], "bad_signature");
    let res = r.pair_result(&rid).await;
    assert_eq!(res["body"]["result"], "failed");
    assert_eq!(res["body"]["code"], "bad_signature");
    // Another user's request (row user_id): wrong_user, never asked at the keyboard.
    let rid2 = crypto::new_nonce();
    let signed = envelope::sign_device_request(
        &device,
        &rid2,
        &r.sid,
        &r.hid,
        "Phone",
        now_ms(),
        &crypto::new_nonce(),
    );
    r.mock
        .add_device_request(&signed, USER + 1, "eve@example.test");
    assert_eq!(r.state(&rid2, "failed").await["result_code"], "wrong_user");
    assert!(
        !std::iter::from_fn(|| r.local.try_recv().ok())
            .any(|e| matches!(e, LocalEvent::Pairing(_))),
        "a failed request is never asked"
    );
    assert!(r.pinned(&device).is_none());
    r.link.disable().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_amp_without_harness_v1_is_said_once_and_remote_still_works() {
    let mut r = rig("old", HarnessMode::Interactive, false).await;
    let too_old = |n: &[(NoticeLevel, String)]| {
        n.iter()
            .filter(|(_, t)| t.contains("is too old for agent tokens / device approval"))
            .count()
    };
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + WAIT;
    while too_old(&seen) == 0 && tokio::time::Instant::now() < deadline {
        seen.extend(r.notices());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(too_old(&seen), 1, "{seen:?}");
    let line = seen.iter().find(|(_, t)| t.contains("too old")).unwrap();
    assert!(line.1.contains(&r.mock.base), "{}", line.1);
    assert!(
        line.1
            .ends_with("AMP approval of new devices is off; paired devices still work"),
        "{}",
        line.1
    );
    // A hint is ignored (nothing to read from), and the session keeps going.
    r.mock
        .push("device_request", &json!({"request_id": "x"}).to_string());
    r.mock.drop_stream();
    assert!(
        r.mock.wait_until(WAIT, |m| m.streams_opened() >= 2).await,
        "it reconnects as usual"
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    seen.extend(r.notices());
    assert_eq!(too_old(&seen), 1, "said once: {seen:?}");
    assert!(
        !r.mock
            .requests()
            .iter()
            .any(|x| x == "harness_gone:device_requests"),
        "no read without /harness/v1"
    );
    assert!(r.link.is_on());
    r.link.disable().await;
}

/// #6324 (12.6): `hello.harness` carries the harness's `mode` and `label`, as the identity
/// publish does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hello_carries_mode_and_label() {
    let r = rig_with("hello-daemon", HarnessMode::Daemon, true, |l| {
        l.set_label("  homelab  ")
    })
    .await;
    let hello = r
        .mock
        .wait_event(WAIT, |e| e["op"] == "hello")
        .await
        .unwrap();
    assert_eq!(hello["body"]["harness"]["mode"], "daemon", "{hello}");
    assert_eq!(hello["body"]["harness"]["label"], "homelab", "{hello}");
    let proof = r.mock.harness_record(&r.hid).unwrap();
    assert_eq!(proof["label"], "homelab");
    r.link.disable().await;

    // Interactive, with no label set: `""`, never left out. A label is cut to 64 chars.
    let r = rig_with("hello-tui", HarnessMode::Interactive, true, |l| {
        l.set_label("")
    })
    .await;
    let hello = r
        .mock
        .wait_event(WAIT, |e| e["op"] == "hello")
        .await
        .unwrap();
    assert_eq!(hello["body"]["harness"]["mode"], "interactive", "{hello}");
    assert_eq!(hello["body"]["harness"]["label"], "", "{hello}");
    r.link.set_label(&"x".repeat(80));
    assert_eq!(r.link.label().len(), 64);
    r.link.disable().await;
}

/// #6324 (7.8.4): with `[remote] device_approval = "keyboard"` a sound AMP request is never
/// asked about or pinned, even once approved in AMP: it is closed as `failed`
/// `amp_approval_disabled`, with the signed result (#6322) and a `pair_result`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyboard_only_closes_amp_requests_as_failed() {
    use amp_core::remote::device_approval::DeviceApproval;
    let mut r = rig_with("kbd-only", HarnessMode::Interactive, true, |l| {
        l.set_device_approval(DeviceApproval::Keyboard)
    })
    .await;
    let device = KeyPair::generate();
    let rid = r.request(&device, "Safari on iPhone");
    let row = r.state(&rid, "failed").await;
    assert_eq!(row["result_code"], "amp_approval_disabled", "{row}");
    let res = r.pair_result(&rid).await;
    assert_eq!(res["body"]["result"], "failed", "{res}");
    assert_eq!(res["body"]["code"], "amp_approval_disabled");
    assert_eq!(res["body"]["via"], "amp");
    assert!(r.pinned(&device).is_none());
    assert!(
        !std::iter::from_fn(|| r.local.try_recv().ok())
            .any(|e| matches!(e, LocalEvent::Pairing(_))),
        "nobody is asked at the keyboard"
    );
    assert!(
        !r.mock.requests().iter().any(|x| x == "decision"),
        "no decision is signed"
    );

    // A request AMP already approved (raced in before the harness read it) isn't pinned either.
    let other = KeyPair::generate();
    let rid2 = crypto::new_nonce();
    let signed = envelope::sign_device_request(
        &other,
        &rid2,
        &r.sid,
        &r.hid,
        "Chrome on macOS",
        now_ms(),
        &crypto::new_nonce(),
    );
    r.mock
        .add_device_request(&signed, USER, "jsims@example.test");
    // The mock's compare-and-set: approve while it is still pending, if the harness hasn't
    // closed it yet; either way it must end failed and unpinned.
    let _ = r.mock.decide_device_request(&rid2, true);
    let row = r.state(&rid2, "failed").await;
    assert_eq!(row["result_code"], "amp_approval_disabled", "{row}");
    assert!(r.pinned(&other).is_none());
    assert!(
        !r.mock
            .events()
            .iter()
            .any(|e| is_chat(e, "notice") && e["body"]["code"] == "device_added")
    );
    r.link.disable().await;
}

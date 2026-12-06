//! #6258 (protocol.md 6.6.4): a viewer attaching mid-session gets the chat so far, then the
//! live events, with nothing twice. #6262 (6.6.5): "load earlier" pages back from the latest
//! page's cursor to the first message, within the limits, and a cursor this session didn't issue
//! is refused. The link, the manager feed and the in-process mock relay;
//! the test plays the laptop's chat (it pushes chat events and writes the session file as the
//! chat would) and the browser (it pairs a device and sends a signed `history`).
//!
//! Run with `cargo test -p amp-core --features mock-relay --test remote_history`.

#![cfg(feature = "mock-relay")]

use std::{
    collections::{HashMap, HashSet},
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use amp_core::{
    chat_event::{ChatEvent, ChatUsage, PromptOrigin, RunOutcome},
    manager_feed::ManagerFeed,
    remote::{
        FixedToken, HostStatus, LinkTuning, LocalEvent, RemoteDeps, RemoteHost, RemoteLink,
        RemoteSetup,
        crypto::{self, KeyPair, KeyStore},
        envelope,
        mock_relay::{MockOptions, MockRelay, is_chat},
        pairing,
        redact::Redactor,
        relay::now_ms,
    },
};
use futures::future::BoxFuture;
use serde_json::{Value, json};

const WAIT: Duration = Duration::from_secs(20);
const USER: i64 = 1001;

/// The chat as the link sees it: no prompts started from here (the test drives the feed), and
/// the session file the test writes.
struct Host(PathBuf);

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
    fn session_file(&self) -> Option<PathBuf> {
        Some(self.0.clone())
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

fn append(path: &Path, line: Value) {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(f, "{line}").unwrap();
}

fn user_line(text: &str, ts: i64) -> Value {
    json!({"kind": "entry", "type": "message", "timestamp": ts,
        "message": {"kind": "user", "role": "user", "content": text, "timestamp": ts}})
}

fn assistant_line(content: Value, ts: i64) -> Value {
    json!({"kind": "entry", "type": "message", "timestamp": ts,
        "message": {"kind": "assistant", "role": "assistant", "content": content,
            "api": "openai-completions", "provider": "faux", "model": "m",
            "usage": {"input": 1, "output": 1, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 2,
                "cost": {"input": 0.0, "output": 0.0, "cacheRead": 0.0, "cacheWrite": 0.0, "total": 0.0}},
            "stopReason": "stop", "timestamp": ts}})
}

fn tool_line(id: &str, text: &str, ts: i64) -> Value {
    json!({"kind": "entry", "type": "message", "timestamp": ts,
        "message": {"kind": "tool_result", "role": "toolResult", "toolCallId": id, "toolName": "bash",
            "content": [{"type": "text", "text": text}], "details": null, "isError": false, "timestamp": ts}})
}

fn start(id: &str) -> ChatEvent {
    ChatEvent::MessageStart {
        message_id: id.into(),
        model: "m".into(),
        provider: "faux".into(),
    }
}

fn delta(id: &str, t: &str) -> ChatEvent {
    ChatEvent::TextDelta {
        message_id: id.into(),
        delta: t.into(),
    }
}

fn end(id: &str) -> ChatEvent {
    ChatEvent::MessageEnd {
        message_id: id.into(),
        stop_reason: "stop".into(),
        error: None,
        model: "m".into(),
        provider: "faux".into(),
        usage: ChatUsage::default(),
        error_summary: None,
    }
}

fn tool_start(msg: &str, id: &str) -> ChatEvent {
    ChatEvent::ToolStart {
        message_id: msg.into(),
        tool_call_id: id.into(),
        name: "bash".into(),
        arguments_json: "{}".into(),
        truncated: false,
    }
}

fn tool_end(id: &str, text: &str) -> ChatEvent {
    ChatEvent::ToolEnd {
        tool_call_id: id.into(),
        name: "bash".into(),
        is_error: false,
        text: text.into(),
        truncated: false,
        full_bytes: text.len() as u64,
        refused_line: None,
    }
}

/// What a browser shows after applying `events` in order: user turns, assistant messages'
/// text, tool calls. Panics on anything applied twice or referring to nothing.
#[derive(Debug, Default)]
struct Transcript {
    prompts: Vec<(String, Value)>,
    messages: Vec<String>,
    text: HashMap<String, String>,
    ended: HashSet<String>,
    tools: Vec<String>,
    tool_ends: HashSet<String>,
}

impl Transcript {
    fn apply(&mut self, e: &Value) {
        let s = |k: &str| e[k].as_str().unwrap_or_default().to_owned();
        match e["type"].as_str().unwrap() {
            "user_message" => {
                let id = s("prompt_id");
                assert!(
                    !self.prompts.iter().any(|(p, _)| *p == id),
                    "prompt {id} twice"
                );
                self.prompts.push((id, e.clone()));
            }
            "message_start" => {
                let id = s("message_id");
                assert!(!self.messages.contains(&id), "message {id} started twice");
                self.messages.push(id.clone());
                self.text.insert(id, String::new());
            }
            "text_delta" => {
                let id = s("message_id");
                let t = self
                    .text
                    .get_mut(&id)
                    .unwrap_or_else(|| panic!("delta for unknown {id}"));
                assert!(!self.ended.contains(&id), "delta after {id} ended");
                t.push_str(&s("delta"));
            }
            "message_end" => {
                let id = s("message_id");
                assert!(self.text.contains_key(&id), "end of unknown {id}");
                assert!(self.ended.insert(id.clone()), "{id} ended twice");
            }
            "tool_start" => {
                let id = s("tool_call_id");
                assert!(self.text.contains_key(&s("message_id")), "{e}");
                assert!(!self.tools.contains(&id), "tool {id} started twice");
                self.tools.push(id);
            }
            "tool_end" => {
                let id = s("tool_call_id");
                assert!(self.tools.contains(&id), "end of unknown tool {id}");
                assert!(self.tool_ends.insert(id.clone()), "tool {id} ended twice");
            }
            _ => {}
        }
    }
}

/// Sends a signed `history` and waits for the event that answers it (a page or a refusal).
async fn ask(
    mock: &MockRelay,
    device: &KeyPair,
    (sid, hid): (&str, &str),
    seq: i64,
    before: Option<&str>,
    limit: u32,
) -> Value {
    let cmd = envelope::sign_command(
        device,
        sid,
        hid,
        seq,
        now_ms(),
        &crypto::new_nonce(),
        "history",
        json!({"before": before, "limit": limit}),
    );
    assert!(mock.send_command(&cmd));
    mock.wait_event(WAIT, |e| {
        (e["op"] == "history_page" || e["op"] == "refused") && e["body"]["ref"]["seq"] == seq
    })
    .await
    .unwrap_or_else(|| panic!("no answer to history {before:?}: {:?}", mock.events()))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_viewer_attaching_mid_session_gets_the_chat_then_live_events_once() {
    let dir = std::env::temp_dir().join(format!(
        "amp-remote-history-{}-{}",
        std::process::id(),
        crypto::b64u(&crypto::random_bytes(6))
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("session.jsonl");
    let feed = ManagerFeed::new();
    let _flusher = feed.spawn_flusher();

    // The chat before `/remote`: two turns, in the file, and their live events in the feed.
    let t0 = now_ms() - 60_000;
    append(&file, json!({"kind": "session", "version": 1}));
    append(&file, user_line("first question", t0));
    append(
        &file,
        assistant_line(json!([{"type": "text", "text": "first answer"}]), t0 + 1),
    );
    append(&file, user_line("[remote: Old Phone] second?", t0 + 2));
    append(
        &file,
        assistant_line(
            json!([{"type": "toolCall", "id": "c1", "name": "bash", "arguments": {}}]),
            t0 + 3,
        ),
    );
    append(&file, tool_line("c1", "ok", t0 + 4));
    for e in [
        ChatEvent::user_message("p_1", "first question", &PromptOrigin::Local),
        ChatEvent::RunStart {
            run_id: "run_1".into(),
            prompt_id: "p_1".into(),
        },
        start("msg_1"),
        delta("msg_1", "first answer"),
        end("msg_1"),
        ChatEvent::RunEnd {
            run_id: "run_1".into(),
            outcome: RunOutcome::Completed,
            error: None,
        },
    ] {
        feed.push(e);
    }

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
        host: Arc::new(Host(file.clone())),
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
            .contains(&json!("history")),
        "history is advertised: {hello}"
    );
    let sid = mock.session_id().unwrap();
    let hid = hello["harness_id"].as_str().unwrap().to_owned();

    // Pair a device (answered y at the laptop).
    let (secret, _) = pairing::parse_link_fragment(enabled.link.as_deref().unwrap()).unwrap();
    let device = KeyPair::generate();
    let msg = pairing::build_pair_request(&secret, &sid, &hid, &device, "Phone", now_ms());
    assert!(mock.send_pair_request(msg, USER, "x@example.test"));
    match tokio::time::timeout(WAIT, local.recv()).await {
        Ok(Some(LocalEvent::Pairing(p))) => p.answer.send(true).unwrap(),
        other => panic!("expected a pairing prompt, got {other:?}"),
    }
    let dev = device.id().to_owned();
    assert!(
        mock.wait_event(WAIT, |e| e["op"] == "pair_result"
            && e["body"]["result"] == "accepted")
            .await
            .is_some()
    );

    // A run in progress: its prompt saved, one message done with a call still running, the
    // next message streaming.
    feed.push(ChatEvent::user_message(
        "p_2",
        "third",
        &PromptOrigin::Local,
    ));
    feed.push(ChatEvent::RunStart {
        run_id: "run_2".into(),
        prompt_id: "p_2".into(),
    });
    tokio::time::sleep(Duration::from_millis(5)).await;
    append(&file, user_line("third", now_ms()));
    feed.push(start("msg_9"));
    feed.push(delta("msg_9", "checking "));
    feed.push(end("msg_9"));
    feed.push(tool_start("msg_9", "c2"));
    append(
        &file,
        assistant_line(
            json!([{"type": "text", "text": "checking "},
                {"type": "toolCall", "id": "c2", "name": "bash", "arguments": {}}]),
            now_ms(),
        ),
    );
    feed.push(start("msg_10"));
    feed.push(delta("msg_10", "partial "));
    feed.flush();
    assert!(
        mock.wait_event(WAIT, |e| is_chat(e, "text_delta")
            && e["body"]["message_id"] == "msg_10")
            .await
            .is_some()
    );

    // The browser attaches and asks for the snapshot.
    let cmd_seq = now_ms();
    let cmd = envelope::sign_command(
        &device,
        &sid,
        &hid,
        cmd_seq,
        now_ms(),
        &crypto::new_nonce(),
        "history",
        json!({"before": null, "limit": 200}),
    );
    assert!(mock.send_command(&cmd));
    let page = mock
        .wait_event(WAIT, |e| e["op"] == "history_page")
        .await
        .unwrap_or_else(|| panic!("no history_page: {:?}", mock.events()));

    // The run goes on.
    feed.push(tool_end("c2", "done"));
    append(&file, tool_line("c2", "done", now_ms()));
    feed.push(delta("msg_10", "rest"));
    feed.push(end("msg_10"));
    feed.push(ChatEvent::RunEnd {
        run_id: "run_2".into(),
        outcome: RunOutcome::Completed,
        error: None,
    });
    feed.flush();
    assert!(
        mock.wait_event(WAIT, |e| is_chat(e, "run_end")
            && e["body"]["run_id"] == "run_2")
            .await
            .is_some()
    );

    // The page: for this device, at its place in the stream, the whole chat.
    let seq = page["seq"].as_i64().unwrap();
    let body = &page["body"];
    assert_eq!(page["device_id"], dev.as_str());
    assert_eq!(body["ref"], json!({"device_id": dev, "seq": cmd_seq}));
    assert_eq!(body["through_seq"], seq - 1, "{body}");
    assert_eq!(body["before"], Value::Null);
    assert_eq!(body["cursor"], Value::Null);
    assert_eq!(body["start_reached"], true);
    assert_eq!(body["entries"], 5, "the pre-run entries: {body}");
    assert_eq!(body["truncated"], false);

    // Applying the page, then every chat event after it, gives each thing once.
    let mut t = Transcript::default();
    for e in body["events"].as_array().unwrap() {
        t.apply(e);
    }
    for e in mock.events() {
        if e["op"] == "chat_event" && e["seq"].as_i64().unwrap() > seq {
            t.apply(&e["body"]);
        }
    }
    let prompts: Vec<(&str, &str)> = t
        .prompts
        .iter()
        .map(|(id, v)| (id.as_str(), v["text"].as_str().unwrap()))
        .collect();
    assert_eq!(
        prompts,
        [
            ("hp_0", "first question"),
            ("hp_2", "second?"),
            ("p_2", "third")
        ]
    );
    let remote = &t.prompts[1].1;
    assert_eq!(remote["origin"], "remote");
    assert_eq!(remote["device_name"], "Old Phone");
    assert_eq!(remote["device_id"], Value::Null);
    assert_eq!(t.messages, ["hm_1", "hm_3", "msg_9", "msg_10"]);
    assert_eq!(t.text["hm_1"], "first answer");
    assert_eq!(t.text["msg_9"], "checking ");
    assert_eq!(t.text["msg_10"], "partial rest");
    assert_eq!(t.tools, ["c1", "c2"]);
    assert_eq!(t.tool_ends.len(), 2);
    assert!(t.ended.contains("msg_10"));

    // Before the page, the live stream had the run too: the page supersedes it, so a browser
    // that saw both still shows it once (the live events up to through_seq are replaced).
    assert!(
        mock.events()
            .iter()
            .any(|e| is_chat(e, "user_message") && e["seq"].as_i64().unwrap() < seq)
    );

    // "Load earlier" (6.6.5). The run is over, so the file is the whole chat: entries 0-4 from
    // before /remote, 5-7 of the run. A cursor this session never issued is refused.
    let ids = (sid.as_str(), hid.as_str());
    let mut next = cmd_seq;
    let mut seq_no = || {
        next += 1;
        next
    };
    let refused = ask(&mock, &device, ids, seq_no(), Some("e_3"), 4).await;
    assert_eq!(refused["op"], "refused", "{refused}");
    assert_eq!(refused["body"]["code"], "bad_cursor");
    assert_eq!(refused["body"]["op"], "history");

    // A small latest page, then older pages one at a time back to the start.
    let latest = ask(&mock, &device, ids, seq_no(), None, 4).await;
    assert_eq!(latest["op"], "history_page", "{latest}");
    let mut pages = vec![latest["body"].clone()];
    let mut cursor = latest["body"]["cursor"].as_str().map(str::to_owned);
    assert!(
        cursor.is_some(),
        "the latest page doesn't reach the start: {latest}"
    );
    while let Some(c) = cursor {
        let page = ask(&mock, &device, ids, seq_no(), Some(&c), 4).await;
        assert_eq!(page["op"], "history_page", "{page}");
        assert_eq!(page["device_id"], dev.as_str());
        let body = page["body"].clone();
        assert_eq!(body["before"], c.as_str());
        assert_eq!(body["through_seq"], Value::Null, "older pages are static");
        assert!(body["events"].as_array().unwrap().len() <= 4, "{body}");
        assert!(body["entries"].as_u64().unwrap() >= 1, "{body}");
        assert_eq!(body["truncated"], false);
        assert_eq!(body["start_reached"], body["cursor"].is_null());
        assert!(serde_json::to_string(&page).unwrap().len() <= envelope::MAX_HISTORY_PAGE_BYTES);
        cursor = body["cursor"].as_str().map(str::to_owned);
        pages.push(body);
        assert!(pages.len() <= 8, "paging makes no progress: {pages:?}");
    }
    let covered: u64 = pages.iter().map(|p| p["entries"].as_u64().unwrap()).sum();
    assert_eq!(covered, 8, "every entry once: {pages:?}");
    assert_eq!(pages.last().unwrap()["start_reached"], true);

    // Prepended above each other, the pages are the whole file, first message first.
    let mut t = Transcript::default();
    for page in pages.iter().rev() {
        for e in page["events"].as_array().unwrap() {
            t.apply(e);
        }
    }
    let prompts: Vec<&str> = t.prompts.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(prompts, ["hp_0", "hp_2", "hp_5"]);
    assert_eq!(t.messages, ["hm_1", "hm_3", "hm_6"]);
    assert_eq!(t.text["hm_1"], "first answer");
    assert_eq!(t.text["hm_6"], "checking ");
    assert_eq!(t.tools, ["c1", "c2"]);
    assert_eq!(t.tool_ends.len(), 2);

    // The first older cursor stays valid for the session: asking again gives the same page.
    let again = ask(
        &mock,
        &device,
        ids,
        seq_no(),
        pages[1]["before"].as_str(),
        4,
    )
    .await;
    assert_eq!(again["body"]["events"], pages[1]["events"]);

    link.disable().await;
    let _ = std::fs::remove_dir_all(&dir);
}

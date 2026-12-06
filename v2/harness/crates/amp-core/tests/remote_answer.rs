//! #6272 (protocol.md 5.9.4): the link advertises `answer`, publishes what is open in the
//! `questions` chat event, answers an open ticket question in AMP through the host, and keeps a
//! self-management confirm at the laptop (`local_only`). The link, the in-process mock relay and a
//! host that plays the chat (its open questions, and AMP's side of `amp_answer_question`); the
//! test plays the browser (it pairs a device and sends signed `answer`s).
//!
//! Run with `cargo test -p amp-core --features mock-relay --test remote_answer`.

#![cfg(feature = "mock-relay")]

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use amp_core::{
    approval::{ConfirmRequest, REMOTE_CONFIRM_QUESTION_ID},
    chat_event::PromptOrigin,
    manager_feed::ManagerFeed,
    remote::{
        FixedToken, HostStatus, LinkTuning, LocalEvent, RemoteDeps, RemoteHost, RemoteLink,
        RemoteSetup,
        crypto::{self, KeyPair, KeyStore},
        envelope::{self, QuestionItem, QuestionOption},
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

/// The chat: its open questions, and the answers AMP took (`task_id`, answer, device). AMP
/// refuses answers to ticket 2.
#[derive(Default)]
struct Host {
    questions: Mutex<Vec<QuestionItem>>,
    answers: Arc<Mutex<Vec<(i64, String, String)>>>,
}

impl RemoteHost for Host {
    fn start_prompt(&self, _: String, _: String, _: PromptOrigin) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }
    fn stop(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    fn status(&self) -> HostStatus {
        HostStatus {
            questions: self.questions.lock().unwrap().clone(),
            ..HostStatus::default()
        }
    }
    fn answer(
        &self,
        task_id: i64,
        answer: String,
        device_name: String,
    ) -> BoxFuture<'static, Result<(), String>> {
        let answers = Arc::clone(&self.answers);
        Box::pin(async move {
            if task_id == 2 {
                return Err("task 2 is not blocked".into());
            }
            answers.lock().unwrap().push((task_id, answer, device_name));
            Ok(())
        })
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

fn ticket(id: i64, options: &[&str]) -> QuestionItem {
    QuestionItem::ticket(
        format!("tq_{id}"),
        id,
        &format!("Ticket {id}"),
        "Avalara or Stripe Tax?",
        options
            .iter()
            .map(|l| QuestionOption {
                label: (*l).into(),
                consequence: None,
            })
            .collect(),
        Some(0),
        Some(1_000),
    )
}

/// The ids of a `questions` event's items.
fn ids(e: &Value) -> Vec<String> {
    e["body"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["question_id"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_remote_answer_resolves_a_ticket_question_and_a_local_confirm_is_refused() {
    let dir = std::env::temp_dir().join(format!(
        "amp-remote-answer-{}-{}",
        std::process::id(),
        crypto::b64u(&crypto::random_bytes(6))
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let feed = ManagerFeed::new();
    let _flusher = feed.spawn_flusher();

    // Open: two ticket questions and a self-management confirm waiting at the laptop, whose
    // detail must never leave it.
    let confirm = ConfirmRequest::self_management(
        "amp_add_mcp_server",
        "/home/ada/.config/amp-harness/mcp.toml",
        "user",
        "add MCP server secret-svc",
    )
    .detail("env TOKEN=hunter2");
    let host = Arc::new(Host::default());
    *host.questions.lock().unwrap() = vec![
        confirm.remote_question(None),
        ticket(1, &["Avalara", "Stripe"]),
        ticket(2, &[]),
    ];
    let answers = Arc::clone(&host.answers);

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
            .contains(&json!("answer")),
        "answer is advertised: {hello}"
    );
    let sid = mock.session_id().unwrap();
    let hid = hello["harness_id"].as_str().unwrap().to_owned();

    // The questions event: the confirm as "waiting at the laptop", nothing of its detail.
    let first = mock
        .wait_event(WAIT, |e| is_chat(e, "questions"))
        .await
        .expect("questions");
    assert_eq!(ids(&first), [REMOTE_CONFIRM_QUESTION_ID, "tq_1", "tq_2"]);
    let lc = &first["body"]["items"][0];
    assert_eq!(lc["kind"], "local_confirm");
    assert_eq!(lc["answerable"], false);
    assert_eq!(lc["options"], json!([]));
    assert_eq!(lc["text"], envelope::LOCAL_CONFIRM_TEXT);
    for secret in ["hunter2", "secret-svc", "mcp.toml"] {
        assert!(!first.to_string().contains(secret), "{secret}: {first}");
    }
    let tq = &first["body"]["items"][1];
    assert_eq!(tq["kind"], "ticket_question");
    assert_eq!(tq["answerable"], true);
    assert_eq!(tq["task_id"], 1);
    assert_eq!(tq["options"][1]["label"], "Stripe");

    // Pair a device (answered y at the laptop).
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
    let mut send = |body: Value| {
        seq += 1;
        let cmd = envelope::sign_command(
            &device,
            &sid,
            &hid,
            seq,
            now_ms(),
            &crypto::new_nonce(),
            "answer",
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
            .unwrap_or_else(|| panic!("no reply to answer {seq}: {:?}", mock.events()))
        }
    };
    let refused_with = |e: &Value, code: &str| {
        assert_eq!(e["op"], "refused", "{e}");
        assert_eq!(e["body"]["op"], "answer", "{e}");
        assert_eq!(e["body"]["code"], code, "{e}");
    };

    // The confirm stays at the laptop, even with a "yes" option or text.
    let s = send(json!({"question_id": REMOTE_CONFIRM_QUESTION_ID, "option": null, "text": "y"}));
    refused_with(&reply(s).await, "local_only");
    // No such question.
    let s = send(json!({"question_id": "tq_99", "option": 0, "text": null}));
    refused_with(&reply(s).await, "unknown_question");
    // An option the question doesn't have.
    let s = send(json!({"question_id": "tq_1", "option": 2, "text": null}));
    refused_with(&reply(s).await, "invalid_body");
    // AMP refuses: the message says why, never the answer.
    let s = send(json!({"question_id": "tq_2", "option": null, "text": "my secret plan"}));
    let failed = reply(s).await;
    refused_with(&failed, "answer_failed");
    let message = failed["body"]["message"].as_str().unwrap();
    assert!(message.contains("not blocked"), "{message}");
    assert!(!failed.to_string().contains("my secret plan"), "{failed}");
    assert!(
        answers.lock().unwrap().is_empty(),
        "nothing was answered yet"
    );

    // A ticket question: answered in AMP, the label first, then acked done.
    let s = send(json!({"question_id": "tq_1", "option": 1, "text": "cheaper for us"}));
    let ack = reply(s).await;
    assert_eq!(ack["op"], "ack", "{ack}");
    assert_eq!(ack["body"]["op"], "answer");
    assert_eq!(ack["body"]["result"], "done");
    assert_eq!(
        *answers.lock().unwrap(),
        [(
            1,
            "Chose: Stripe\n\ncheaper for us".to_owned(),
            "Phone".to_owned()
        )]
    );
    // The next questions event drops it for every viewer, though the host's board poll hasn't
    // caught up yet.
    let ack_seq = ack["seq"].as_i64().unwrap();
    let next = mock
        .wait_event(WAIT, |e| {
            is_chat(e, "questions") && e["seq"].as_i64().unwrap() > ack_seq
        })
        .await
        .expect("questions after the answer");
    assert_eq!(ids(&next), [REMOTE_CONFIRM_QUESTION_ID, "tq_2"]);
    // A second answer finds it gone.
    let s = send(json!({"question_id": "tq_1", "option": 0, "text": null}));
    refused_with(&reply(s).await, "unknown_question");

    // The board catches up and the confirm is answered at the laptop: an empty snapshot.
    *host.questions.lock().unwrap() = Vec::new();
    assert!(
        mock.wait_event(WAIT, |e| is_chat(e, "questions")
            && e["body"]["items"] == json!([]))
            .await
            .is_some(),
        "an empty questions event: {:?}",
        mock.events()
    );
    assert_eq!(answers.lock().unwrap().len(), 1);

    link.disable().await;
    let _ = std::fs::remove_dir_all(&dir);
}

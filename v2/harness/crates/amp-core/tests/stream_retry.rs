//! #6420: a model stream cut mid-response (the gateway closes the connection while the SSE body
//! is streaming: "error reading sse body ... unexpected-eof") is sent again instead of ending the
//! turn, up to three times, and the chat never shows the cut attempt's text twice.
//!
//! The real OpenAI-compatible provider (rpi's) runs inside the shipped `openrouter`
//! [`ConfiguredProvider`] against a raw HTTP/1.1 mock that can stop a chunked body halfway and
//! drop the connection, and rpi-agent's loop drives it the way the harness does.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use amp_core::{
    chat_event::{ChatEvent, ChatMapper, STREAM_CUT},
    models::{ModelsConfig, ModelsFile},
    providers::{ConfiguredProvider, STREAM_RETRIES, is_stream_cut},
};
use rpi_agent::{AgentContext, AgentEvent, AgentMessage};
use rpi_ai::{
    Model, Provider,
    event_stream::create_assistant_message_event_stream,
    providers::openai_completions::OpenAiCompletionsProvider,
    types::{AssistantMessage, Content, Message, StopReason, UserContent, UserMessage},
};
use serde_json::json;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};
use tokio_util::sync::CancellationToken;

/// What the mock does with one request.
#[derive(Clone, Debug)]
enum Reply {
    /// Stream `text` as one delta, then drop the connection before the body's end.
    Cut(&'static str),
    /// Stream `text` and finish normally.
    Full(&'static str),
    /// Answer with this status and a JSON error.
    Status(u16),
}

#[derive(Clone, Default)]
struct Mock {
    replies: Arc<Mutex<VecDeque<Reply>>>,
    requests: Arc<Mutex<u32>>,
}

fn data(delta: serde_json::Value, finish: Option<&str>) -> String {
    let chunk = json!({
        "id": "gen-mock",
        "object": "chat.completion.chunk",
        "created": 1_792_700_000,
        "model": "mock",
        "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]
    });
    format!("data: {chunk}\n\n")
}

/// One HTTP/1.1 chunk.
fn chunk(body: &str) -> String {
    format!("{:x}\r\n{body}\r\n", body.len())
}

/// Read one request (headers and its Content-Length body).
async fn read_request(sock: &mut TcpStream) -> bool {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        let n = match sock.read(&mut tmp).await {
            Ok(0) | Err(_) => return false,
            Ok(n) => n,
        };
        buf.extend_from_slice(&tmp[..n]);
        let text = String::from_utf8_lossy(&buf);
        if let Some(end) = text.find("\r\n\r\n") {
            let len = text[..end]
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            if buf.len() >= end + 4 + len {
                return true;
            }
        }
    }
}

async fn serve(mut sock: TcpStream, mock: Mock) {
    // One request per connection: every reply closes it.
    if !read_request(&mut sock).await {
        return;
    }
    *mock.requests.lock().unwrap() += 1;
    let reply = mock
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or(Reply::Full("(mock: no reply scripted)"));
    let head = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n";
    match reply {
        Reply::Status(code) => {
            let body = json!({"error": {"message": "bad request", "code": code}}).to_string();
            let msg = format!(
                "HTTP/1.1 {code} Bad Request\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = sock.write_all(msg.as_bytes()).await;
        }
        Reply::Cut(text) => {
            let _ = sock.write_all(head.as_bytes()).await;
            let sse = data(json!({"role": "assistant", "content": text}), None);
            let _ = sock.write_all(chunk(&sse).as_bytes()).await;
            let _ = sock.flush().await;
            // Let the client read the delta, then close without the body's last chunk.
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Reply::Full(text) => {
            let mut sse = data(json!({"role": "assistant", "content": text}), None);
            sse.push_str(&data(
                json!({"role": "assistant", "content": ""}),
                Some("stop"),
            ));
            sse.push_str("data: [DONE]\n\n");
            let out = format!("{head}{}0\r\n\r\n", chunk(&sse));
            let _ = sock.write_all(out.as_bytes()).await;
            let _ = sock.flush().await;
        }
    }
}

async fn mock(replies: Vec<Reply>) -> (String, Mock) {
    let state = Mock {
        replies: Arc::new(Mutex::new(replies.into())),
        ..Mock::default()
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let m = state.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            tokio::spawn(serve(sock, m.clone()));
        }
    });
    (format!("http://{addr}/api/v1"), state)
}

/// The shipped `openrouter` provider pointed at `url`, with millisecond retry backoff.
fn openrouter(url: &str) -> (Arc<dyn Provider>, Model) {
    let models = ModelsConfig::from_files(ModelsFile::defaults(), None, "test", &|_| None).unwrap();
    let cfg = &models.providers["openrouter"];
    let mut model = cfg.models.values().next().unwrap().clone();
    model.base_url = url.to_owned();
    let http = rpi_ai::http::client_builder_for(url, None, None)
        .unwrap()
        .build()
        .unwrap();
    let inner = OpenAiCompletionsProvider::with_models_without_env_api_key(
        cfg.id.clone(),
        Some("sk-or-mock".into()),
        http,
        vec![model.clone()],
    );
    let provider = ConfiguredProvider::new(cfg, Arc::new(inner))
        .with_stream_retry_base(Duration::from_millis(5));
    (Arc::new(provider), model)
}

fn loop_config(model: Model) -> rpi_agent::AgentLoopConfig {
    rpi_agent::AgentLoopConfig {
        model,
        convert_to_llm: Arc::new(|messages: Vec<AgentMessage>| {
            let out: Vec<Message> = messages
                .into_iter()
                .filter_map(|m| match m {
                    AgentMessage::User(u) => Some(Message::User(u)),
                    AgentMessage::Assistant(a) => Some(Message::Assistant(a)),
                    AgentMessage::ToolResult(t) => Some(Message::ToolResult(t)),
                    AgentMessage::Custom(_) => None,
                })
                .collect();
            Box::pin(async move { out })
        }),
        transform_context: None,
        get_api_key: None,
        should_stop_after_turn: None,
        prepare_next_turn: None,
        after_tool_results: None,
        get_steering_messages: None,
        get_follow_up_messages: None,
        before_tool_call: None,
        after_tool_call: None,
        tool_execution: rpi_agent::ToolExecutionMode::Sequential,
        thinking_level: rpi_ai::types::ThinkingLevel::Off,
        api_key: None,
        timeout: None,
        // rpi's own (pre-header) retries off: every request the mock counts is ours.
        max_retries: Some(0),
        max_retry_delay: None,
        cache_retention: rpi_ai::provider::CacheRetention::default(),
        session_id: None,
        signal: CancellationToken::new(),
    }
}

/// One prompt through rpi-agent's loop: the new messages and every event it emitted.
async fn prompt(replies: Vec<Reply>) -> (Vec<AgentMessage>, Vec<AgentEvent>, u32) {
    let (url, state) = mock(replies).await;
    let (provider, model) = openrouter(&url);
    let stream_fn = rpi_agent::stream_fn(move |model, ctx, opts| {
        let (mut producer, stream) = create_assistant_message_event_stream();
        let (p, model, ctx, opts) = (
            Arc::clone(&provider),
            model.clone(),
            ctx.clone(),
            opts.clone(),
        );
        tokio::spawn(async move {
            let mut s = p.stream_simple(&model, &ctx, &opts).await;
            while let Some(event) = s.next().await {
                producer.push(event);
            }
        });
        stream
    });
    let context = AgentContext {
        system_prompt: String::new(),
        messages: Vec::new(),
        tools: Vec::new(),
    };
    let user = AgentMessage::User(UserMessage::new(UserContent::Text("hi".into()), 0));
    let (collector, events) = rpi_agent::CollectorEmitter::new();
    let new = tokio::time::timeout(
        Duration::from_secs(30),
        rpi_agent::run_agent_loop(
            vec![user],
            context,
            loop_config(model),
            Arc::new(collector),
            stream_fn,
        ),
    )
    .await
    .expect("the loop finished")
    .unwrap();
    let events = events.lock().unwrap().clone();
    let requests = *state.requests.lock().unwrap();
    (new, events, requests)
}

fn text_of(a: &AssistantMessage) -> String {
    a.content
        .iter()
        .filter_map(|c| match c {
            Content::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect()
}

fn assistants(messages: &[AgentMessage]) -> Vec<&AssistantMessage> {
    messages
        .iter()
        .filter_map(|m| match m {
            AgentMessage::Assistant(a) => Some(a.as_ref()),
            _ => None,
        })
        .collect()
}

/// The remote chat's view: each message id's streamed text and its end's error.
fn chat(events: &[AgentEvent]) -> Vec<(String, String, Option<String>)> {
    let mut mapper = ChatMapper::live();
    let mut out: Vec<(String, String, Option<String>)> = Vec::new();
    for e in events {
        for c in mapper.map(e) {
            match c {
                ChatEvent::MessageStart { message_id, .. } => {
                    out.push((message_id, String::new(), None));
                }
                ChatEvent::TextDelta { message_id, delta } => {
                    let m = out.iter_mut().find(|m| m.0 == message_id).unwrap();
                    m.1.push_str(&delta);
                }
                ChatEvent::MessageEnd {
                    message_id, error, ..
                } => {
                    let m = out.iter_mut().find(|m| m.0 == message_id).unwrap();
                    m.2 = Some(error.unwrap_or_default());
                }
                _ => {}
            }
        }
    }
    out
}

#[tokio::test]
async fn one_cut_mid_stream_is_retried_and_the_turn_completes_without_duplicate_text() {
    let (new, events, requests) =
        prompt(vec![Reply::Cut("Hello wor"), Reply::Full("Hello world")]).await;
    assert_eq!(requests, 2, "the cut request was sent once more");

    // The session holds one assistant message: the retry's, finished normally.
    let replies = assistants(&new);
    assert_eq!(replies.len(), 1, "{replies:?}");
    assert_eq!(replies[0].stop_reason, StopReason::Stop, "{replies:?}");
    assert_eq!(text_of(replies[0]), "Hello world");

    // One message start for the turn (rpi-agent keeps one slot), one end.
    let starts = events
        .iter()
        .filter(|e| {
            matches!(
                e,
                AgentEvent::MessageStart {
                    message: AgentMessage::Assistant(_)
                }
            )
        })
        .count();
    assert_eq!(starts, 1);

    // The snapshot the TUI renders was cleared before the retry streamed.
    let snapshots: Vec<String> = events
        .iter()
        .filter_map(|e| match e {
            AgentEvent::MessageUpdate { message, .. } => Some(text_of(message)),
            _ => None,
        })
        .collect();
    assert!(snapshots.contains(&"Hello wor".to_owned()), "{snapshots:?}");
    let reset = snapshots
        .iter()
        .position(|t| t == "Hello wor")
        .and_then(|i| snapshots[i..].iter().position(String::is_empty));
    assert!(reset.is_some(), "{snapshots:?}");
    assert!(!snapshots.iter().any(|t| t.contains("Hello worHello")));

    // The remote chat: the cut message ends as cut, the retry's text is its own message, and no
    // message has the text twice.
    let chat = chat(&events);
    assert_eq!(chat.len(), 2, "{chat:?}");
    assert_eq!(chat[0].1, "Hello wor");
    assert_eq!(chat[0].2.as_deref(), Some(STREAM_CUT));
    assert_eq!(chat[1].1, "Hello world");
    assert_eq!(chat[1].2.as_deref(), Some(""));
}

#[tokio::test]
async fn four_cuts_fail_after_three_retries() {
    let (new, _events, requests) = prompt(vec![
        Reply::Cut("a"),
        Reply::Cut("b"),
        Reply::Cut("c"),
        Reply::Cut("d"),
        Reply::Full("never sent"),
    ])
    .await;
    assert_eq!(requests, 1 + STREAM_RETRIES);
    let replies = assistants(&new);
    assert_eq!(replies.len(), 1, "{replies:?}");
    let last = replies[0];
    assert_eq!(last.stop_reason, StopReason::Error);
    let error = last.error_message.as_deref().unwrap_or_default();
    assert!(error.contains("error reading sse body"), "{error}");
    assert_eq!(text_of(last), "d", "the last attempt's partial, as before");
}

#[tokio::test]
async fn a_4xx_is_not_retried() {
    let (new, _events, requests) = prompt(vec![Reply::Status(400), Reply::Full("never")]).await;
    assert_eq!(requests, 1);
    let replies = assistants(&new);
    let error = replies[0].error_message.as_deref().unwrap_or_default();
    assert_eq!(replies[0].stop_reason, StopReason::Error);
    assert!(error.starts_with("http error 400"), "{error}");
}

#[test]
fn which_errors_are_stream_cuts() {
    for cut in [
        "sse error: error reading sse body: error decoding response body (caused by: error reading a body from connection; peer closed connection without sending TLS close_notify: https://docs.rs/rustls/latest/rustls/manual/_03_howto/index.html#unexpected-eof)",
        "sse error: error reading sse body: connection reset by peer",
        "sse error: error reading sse body: http2 error: connection error received: GOAWAY",
        "sse error: error reading sse body: stream error received: RST_STREAM",
        "sse error: Anthropic stream ended before message_stop",
        "provider error [stream]: Stream ended without finish_reason",
        "avware/m: stream stalled, no data for 120s (stream_idle_timeout_secs); request cancelled",
    ] {
        assert!(is_stream_cut(cut), "{cut}");
    }
    for not in [
        "http error 400: bad request",
        "http error 404: model not found",
        "http error 429: rate limited",
        "http error: connection reset by peer",
        "auth error: invalid key",
        "sse error: invalid JSON in SSE data: expected value at line 1",
        "avware/m: no response within 60s (header_timeout_secs); request cancelled",
        "provider error [content_filter]: refused",
    ] {
        assert!(!is_stream_cut(not), "{not}");
    }
}

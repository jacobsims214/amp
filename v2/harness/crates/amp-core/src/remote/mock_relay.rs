//! An in-process mock of the relay's harness leg (protocol.md section 8.2), for the remote
//! link's end-to-end tests (feature `mock-relay`). It follows the spec's checks that matter to
//! the harness: OAuth vs connect-token auth, `amp_` tokens refused, `fp(harness_pub) ==
//! harness_id`, every event envelope verified with the registered key (section 5.7 steps 1-7)
//! and contiguous seqs (`409 seq_gap`), `410 session_ended` after the end. A test plays the
//! browser by pushing frames (`command`, `pair_request`, `viewers`, `device_revoked`, `end`) onto
//! the command stream. It also serves amp-api's `/harness/v1/` (8.5, #6276): the harness
//! identity and device requests, which a test adds and decides as the browser and the AMP UI.

#![allow(
    clippy::result_large_err,
    reason = "axum responses as errors keep the mock short"
)]

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Router,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, post, put},
};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use super::crypto;
use super::envelope;
use super::relay::now_ms;

/// What the mock answers with.
#[derive(Debug, Clone)]
pub struct MockOptions {
    /// The OAuth access token the mock accepts for register and refresh.
    pub oauth_token: String,
    /// `None` (the default, like the relay since #2424): no idle limit, sent as null.
    pub idle_timeout_s: Option<i64>,
    /// `None` (the default): no lifetime, `expires_at_ms` null.
    pub lifetime_ms: Option<i64>,
    pub device_pin_max_days: i64,
    pub connect_token_ttl_ms: i64,
    pub heartbeat_interval_s: i64,
    /// Answer every register with this status and code (a disabled org, an old AMP).
    pub refuse_register: Option<(u16, &'static str)>,
    /// A relay that predates agent tokens (13.1, #6278): register and refresh answer an `aat_`
    /// token `401 unauthenticated`, while `/harness/v1/` (amp-api) still accepts it.
    pub old_relay: bool,
}

impl Default for MockOptions {
    fn default() -> Self {
        Self {
            oauth_token: "oauth-access-token-for-tests".into(),
            idle_timeout_s: None,
            lifetime_ms: None,
            device_pin_max_days: 30,
            connect_token_ttl_ms: 15 * 60 * 1000,
            heartbeat_interval_s: 20,
            refuse_register: None,
            old_relay: false,
        }
    }
}

#[derive(Debug, Default)]
struct Session {
    harness_id: String,
    harness_pub: Vec<u8>,
    tokens: Vec<String>,
    proof_nonces: Vec<String>,
    events: Vec<Value>,
    accepted_through: i64,
    /// The relay knows `accepted_through` (#6304): false after [`MockRelay::forget_accepted`]
    /// (a relay restart): the token refresh answers null and the next batch is a new start.
    seq_known: bool,
    /// The register body's `mode` (12.6), `None` when it had none.
    mode: Option<String>,
    stream: Option<mpsc::UnboundedSender<Bytes>>,
    streams_opened: u32,
    ended: Option<String>,
    pairing: Option<(String, i64)>,
    heartbeats: u32,
    viewers: u32,
}

#[derive(Debug, Default)]
struct Inner {
    sessions: HashMap<String, Session>,
    last: Option<String>,
    requests: Vec<String>,
    /// amp-api's harness records (8.5.1): the key and the last proof.
    harnesses: HashMap<String, (Vec<u8>, Value)>,
    device_requests: Vec<MockDeviceRequest>,
    decision_nonces: Vec<String>,
}

#[derive(Clone)]
struct App {
    opts: MockOptions,
    inner: Arc<Mutex<Inner>>,
    changed: Arc<Notify>,
    /// The relay service is down (#2396): every call gets the proxy's `503`.
    down: Arc<std::sync::atomic::AtomicBool>,
    /// The relay is switched off (#2424): every call gets the web app's HTML page, as
    /// `/relay/` does with `relay.enabled: false`.
    html: Arc<std::sync::atomic::AtomicBool>,
    /// No relay route (#2424): every call gets a bare `404 page not found`, no relay `code`.
    gone: Arc<std::sync::atomic::AtomicBool>,
    /// Added to the mock's clock (a laptop whose clock is off, #2399).
    clock_offset_ms: Arc<std::sync::atomic::AtomicI64>,
    /// amp-api serves no `/harness/v1/` (an AMP before #6251, 13.1).
    harness_gone: Arc<std::sync::atomic::AtomicBool>,
}

/// While the relay is "down", answer as Envoy does with no amp-relay behind it: `503`, a text
/// body, no relay `code`. The request is still noted (`down:<path>`).
async fn proxy(
    State(app): State<App>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if app.gone.load(std::sync::atomic::Ordering::SeqCst) {
        app.note(format!("gone:{} {}", req.method(), req.uri().path()));
        return (
            StatusCode::NOT_FOUND,
            [("content-type", "text/plain")],
            "404 page not found",
        )
            .into_response();
    }
    if app.html.load(std::sync::atomic::Ordering::SeqCst) {
        app.note(format!("html:{} {}", req.method(), req.uri().path()));
        return (
            StatusCode::OK,
            [("content-type", "text/html")],
            "<!doctype html><title>AMP</title>",
        )
            .into_response();
    }
    if app.down.load(std::sync::atomic::Ordering::SeqCst) {
        app.note(format!("down:{} {}", req.method(), req.uri().path()));
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [("content-type", "text/plain")],
            "no healthy upstream",
        )
            .into_response();
    }
    next.run(req).await
}

/// The running mock. Dropping it stops the server.
pub struct MockRelay {
    /// `http://127.0.0.1:<port>` (the "AMP origin").
    pub base: String,
    app: App,
    server: tokio::task::JoinHandle<()>,
}

impl Drop for MockRelay {
    fn drop(&mut self) {
        self.server.abort();
    }
}

fn err(status: u16, code: &str, extra: Value) -> Response {
    let mut body = json!({"error": format!("mock relay: {code}"), "code": code});
    if let (Some(b), Some(e)) = (body.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            b.insert(k.clone(), v.clone());
        }
    }
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST),
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn ok(status: u16, body: Value) -> Response {
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::OK),
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn bearer(h: &HeaderMap) -> String {
    h.get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_owned()
}

fn frame(event: &str, data: &str) -> Bytes {
    Bytes::from(format!("event: {event}\ndata: {data}\n\n"))
}

impl App {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn note(&self, what: String) {
        self.lock().requests.push(what);
        self.changed.notify_waiters();
    }

    /// The session if `token` is one of its connect tokens; else the error response.
    fn with_session<T>(
        &self,
        id: &str,
        token: &str,
        f: impl FnOnce(&mut Session) -> T,
    ) -> Result<T, Response> {
        let mut inner = self.lock();
        let Some(s) = inner.sessions.get_mut(id) else {
            return Err(err(404, "not_found", json!({})));
        };
        if !s.tokens.iter().any(|t| t == token) {
            return Err(err(401, "unauthenticated", json!({})));
        }
        if let Some(reason) = &s.ended {
            return Err(err(410, "session_ended", json!({"reason": reason})));
        }
        Ok(f(s))
    }
}

async fn register(State(app): State<App>, headers: HeaderMap, body: Bytes) -> Response {
    app.note("register".into());
    let token = bearer(&headers);
    if token.starts_with("amp_") {
        return err(403, "token_not_allowed", json!({}));
    }
    if token != app.opts.oauth_token || (app.opts.old_relay && token.starts_with("aat_")) {
        return err(401, "unauthenticated", json!({}));
    }
    if let Some((status, code)) = app.opts.refuse_register {
        return err(status, code, json!({}));
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return err(400, "malformed", json!({}));
    };
    let harness_id = v["harness_id"].as_str().unwrap_or_default().to_owned();
    let Some(harness_pub) = v["harness_pub"].as_str().and_then(crypto::b64u_decode) else {
        return err(400, "malformed", json!({}));
    };
    if crypto::fingerprint(&harness_pub) != harness_id {
        return err(400, "malformed", json!({}));
    }
    let session_id = format!("rs_{}", crypto::b64u(&crypto::random_bytes(16)));
    let connect = format!("rct_{}", crypto::b64u(&crypto::random_bytes(32)));
    let now = now_ms();
    {
        let mut inner = app.lock();
        inner.sessions.insert(
            session_id.clone(),
            Session {
                harness_id,
                harness_pub,
                tokens: vec![connect.clone()],
                seq_known: true,
                mode: v["mode"].as_str().map(str::to_owned),
                ..Session::default()
            },
        );
        inner.last = Some(session_id.clone());
    }
    app.changed.notify_waiters();
    ok(
        201,
        json!({
            "session_id": session_id, "protocol_version": 1,
            "connect_token": connect,
            "connect_token_expires_at_ms": now + app.opts.connect_token_ttl_ms,
            "started_at_ms": now, "expires_at_ms": app.opts.lifetime_ms.map(|l| now + l),
            "idle_timeout_s": app.opts.idle_timeout_s,
            "device_pin_max_days": app.opts.device_pin_max_days,
            "heartbeat_interval_s": app.opts.heartbeat_interval_s,
            "keepalive_interval_s": 20,
            // A different origin on purpose: the harness must build its link from its own.
            "session_url": format!("https://elsewhere.example/sessions/{session_id}"),
            "limits": {"command_bytes": 65536, "event_bytes": 1048576, "batch_bytes": 2097152,
                       "batch_events": 64, "prompts_per_min": 20, "ops_per_min": 120,
                       "viewers": 3, "pairing_tries": 5},
        }),
    )
}

async fn refresh(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    app.note("token".into());
    let token = bearer(&headers);
    if token.starts_with("amp_") {
        return err(403, "token_not_allowed", json!({}));
    }
    if token != app.opts.oauth_token || (app.opts.old_relay && token.starts_with("aat_")) {
        return err(401, "unauthenticated", json!({}));
    }
    let connect = format!("rct_{}", crypto::b64u(&crypto::random_bytes(32)));
    let mut inner = app.lock();
    let Some(s) = inner.sessions.get_mut(&id) else {
        return err(404, "not_found", json!({}));
    };
    if let Some(reason) = &s.ended {
        return err(410, "session_ended", json!({"reason": reason}));
    }
    // The harness key's proof (protocol 8.2, #2390).
    let (harness_id, harness_pub) = (s.harness_id.clone(), s.harness_pub.clone());
    let nonces = &mut s.proof_nonces;
    let relay_now = now_ms()
        + app
            .clock_offset_ms
            .load(std::sync::atomic::Ordering::SeqCst);
    let code = super::token::check(
        &body,
        super::token::ProofReceiver {
            now_ms: relay_now,
            session_id: &id,
            harness_id: &harness_id,
            harness_pub: &harness_pub,
            seen: &mut |n: &str| {
                let hit = nonces.iter().any(|x| x == n);
                nonces.push(n.to_owned());
                hit
            },
        },
    );
    if code != "ok" {
        let status = if code == "bad_signature" { 403 } else { 400 };
        // A stale proof's answer carries the relay's clock, as amp-relay's does.
        let extra = if code == "stale_ts" {
            json!({"now_ms": relay_now})
        } else {
            json!({})
        };
        return err(status, code, extra);
    }
    s.tokens.push(connect.clone());
    // #6304: null when the holder doesn't know it.
    let accepted = s.seq_known.then_some(s.accepted_through);
    ok(
        200,
        json!({"connect_token": connect,
               "connect_token_expires_at_ms": now_ms() + app.opts.connect_token_ttl_ms,
               "accepted_through": accepted}),
    )
}

async fn commands(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let token = bearer(&headers);
    let (tx, rx) = mpsc::unbounded_channel::<Bytes>();
    let r = app.with_session(&id, &token, |s| {
        if let Some(old) = s.stream.take() {
            let _ = old.send(frame("end", r#"{"reason":"replaced"}"#));
        }
        let _ = tx.send(frame("viewers", &json!({"count": s.viewers}).to_string()));
        s.stream = Some(tx);
        s.streams_opened += 1;
    });
    if let Err(resp) = r {
        return resp;
    }
    app.note("commands".into());
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        rx.recv()
            .await
            .map(|b| (Ok::<_, std::convert::Infallible>(b), rx))
    });
    Response::builder()
        .status(200)
        .header("content-type", "text/event-stream")
        .header("cache-control", "no-store")
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| err(500, "internal", json!({})))
}

async fn events(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = bearer(&headers);
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return err(400, "malformed", json!({}));
    };
    let Some(list) = v.get("events").and_then(Value::as_array).cloned() else {
        return err(400, "malformed", json!({}));
    };
    if list.is_empty() || list.len() > 64 || body.len() > 2 * 1024 * 1024 {
        return err(413, "too_large", json!({}));
    }
    let r = app.with_session(&id, &token, |s| {
        for (i, env) in list.iter().enumerate() {
            let text = env.to_string();
            let seq = env.get("seq").and_then(Value::as_i64).unwrap_or(0);
            // #6304: a holder that doesn't know the session's seq takes the first one as a
            // new start (section 11).
            if !s.seq_known {
                s.seq_known = true;
                s.accepted_through = seq - 1;
            }
            if seq <= s.accepted_through {
                continue; // a retry
            }
            if seq != s.accepted_through + 1 {
                return Err(err(
                    409,
                    "seq_gap",
                    json!({"expected_seq": s.accepted_through + 1,
                           "accepted_through": s.accepted_through}),
                ));
            }
            let verdict = envelope::check_event_for_test(
                text.as_bytes(),
                &id,
                &s.harness_id,
                &s.harness_pub,
                s.accepted_through,
            );
            let op = env.get("op").and_then(Value::as_str).unwrap_or_default();
            let device_ok = env.get("device_id").is_some_and(Value::is_null)
                || matches!(op, "ack" | "refused" | "pair_result" | "history_page");
            if verdict != "ok" || !device_ok {
                let code = if verdict == "ok" {
                    "malformed"
                } else {
                    verdict
                };
                return Err(err(
                    400,
                    code,
                    json!({"accepted_through": s.accepted_through, "index": i}),
                ));
            }
            s.events.push(env.clone());
            s.accepted_through = seq;
        }
        Ok(s.accepted_through)
    });
    app.changed.notify_waiters();
    match r {
        Ok(Ok(through)) => ok(200, json!({"accepted_through": through})),
        Ok(Err(resp)) | Err(resp) => resp,
    }
}

async fn heartbeat(State(app): State<App>, Path(id): Path<String>, headers: HeaderMap) -> Response {
    let token = bearer(&headers);
    match app.with_session(&id, &token, |s| {
        s.heartbeats += 1;
        s.viewers
    }) {
        Ok(viewers) => {
            app.changed.notify_waiters();
            ok(200, json!({"viewers": viewers}))
        }
        Err(r) => r,
    }
}

async fn pairings(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = bearer(&headers);
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let pid = v["pairing_id"].as_str().unwrap_or_default().to_owned();
    let exp = v["expires_at_ms"].as_i64().unwrap_or(0);
    if pid.len() != 22 || exp > now_ms() + 300_000 + 5_000 {
        return err(400, "malformed", json!({}));
    }
    match app.with_session(&id, &token, |s| s.pairing = Some((pid, exp))) {
        Ok(()) => {
            app.changed.notify_waiters();
            ok(201, json!({}))
        }
        Err(r) => r,
    }
}

async fn end(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let token = bearer(&headers);
    let v: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let reason = v["reason"].as_str().unwrap_or("harness_ended").to_owned();
    match app.with_session(&id, &token, |s| {
        s.ended = Some(reason);
        s.stream = None;
    }) {
        Ok(()) => {
            app.note("delete".into());
            StatusCode::NO_CONTENT.into_response()
        }
        Err(r) => r,
    }
}

impl MockRelay {
    pub async fn start(opts: MockOptions) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind the mock relay");
        Self::serve(opts, listener, Router::new())
    }

    /// Serves the relay on `listener` with `extra` routes on the same origin (#2376: a stand-in
    /// AMP with its MCP server and OAuth endpoints next to the relay, for driving the chat).
    pub fn serve(opts: MockOptions, listener: tokio::net::TcpListener, extra: Router) -> Self {
        let app = App {
            opts,
            inner: Default::default(),
            changed: Arc::new(Notify::new()),
            down: Default::default(),
            html: Default::default(),
            gone: Default::default(),
            clock_offset_ms: Default::default(),
            harness_gone: Default::default(),
        };
        let router = Router::new()
            .route("/relay/v1/sessions", post(register))
            .route("/relay/v1/sessions/{id}/token", post(refresh))
            .route("/relay/v1/sessions/{id}/commands", get(commands))
            .route("/relay/v1/sessions/{id}/events", post(events))
            .route("/relay/v1/sessions/{id}/heartbeat", post(heartbeat))
            .route("/relay/v1/sessions/{id}/pairings", post(pairings))
            .route("/relay/v1/sessions/{id}", delete(end))
            .route("/harness/v1/harnesses/{id}", put(harness_publish))
            .route(
                "/harness/v1/harnesses/{id}/device-requests",
                get(harness_device_requests),
            )
            .route(
                "/harness/v1/device-requests/{id}/decision",
                post(harness_decision),
            )
            .route(
                "/harness/v1/device-requests/{id}/result",
                post(harness_result),
            )
            .route_layer(axum::middleware::from_fn_with_state(app.clone(), proxy))
            .with_state(app.clone())
            .merge(extra);
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, router).await;
        });
        Self { base, app, server }
    }

    /// The latest registered session id.
    pub fn session_id(&self) -> Option<String> {
        self.app.lock().last.clone()
    }

    fn with_last<T>(&self, f: impl FnOnce(&mut Session) -> T) -> Option<T> {
        let mut inner = self.app.lock();
        let id = inner.last.clone()?;
        inner.sessions.get_mut(&id).map(f)
    }

    /// Pushes one frame onto the live command stream. False when no stream is open.
    pub fn push(&self, event: &str, data: &str) -> bool {
        self.with_last(|s| {
            s.stream
                .as_ref()
                .is_some_and(|tx| tx.send(frame(event, data)).is_ok())
        })
        .unwrap_or(false)
    }

    /// A browser command (compact JSON, as the relay forwards it).
    pub fn send_command(&self, envelope: &str) -> bool {
        let compact: Value = serde_json::from_str(envelope).unwrap_or(Value::Null);
        self.push("command", &compact.to_string())
    }

    /// A pair request, with the relay's verified info added (section 7.4 step 6).
    pub fn send_pair_request(&self, mut message: Value, user_id: i64, email: &str) -> bool {
        message["relay"] =
            json!({"user_id": user_id, "email": email, "user_agent": "Mozilla/5.0 (iPhone)"});
        self.push("pair_request", &message.to_string())
    }

    pub fn set_viewers(&self, n: u32) -> bool {
        self.with_last(|s| s.viewers = n);
        self.push("viewers", &json!({"count": n}).to_string())
    }

    /// Cuts the command stream (a network drop).
    pub fn drop_stream(&self) {
        self.with_last(|s| s.stream = None);
    }

    /// Ends the session from the relay's side (Disconnect, revoke-all, policy off).
    pub fn end_session(&self, reason: &str) {
        self.with_last(|s| {
            if let Some(tx) = s.stream.take() {
                let _ = tx.send(frame("end", &json!({"reason": reason}).to_string()));
            }
            s.ended = Some(reason.to_owned());
        });
    }

    /// Takes the relay service down (`true`) or brings it back (#2396). While down, every
    /// harness call gets `503 no healthy upstream` and the command stream is cut.
    pub fn set_down(&self, down: bool) {
        self.app
            .down
            .store(down, std::sync::atomic::Ordering::SeqCst);
        if down {
            self.drop_stream();
        }
    }

    /// Switches the relay off (`true`) or on again (#2424): every call gets the web app's HTML
    /// (what `/relay/` reaches with `relay.enabled: false`), and the command stream is cut.
    pub fn set_html(&self, on: bool) {
        self.app.html.store(on, std::sync::atomic::Ordering::SeqCst);
        if on {
            self.drop_stream();
        }
    }

    /// Takes the relay's routes away (`true`) or brings them back (#2424): every call gets a bare
    /// `404` with no relay `code`, and the command stream is cut.
    pub fn set_gone(&self, on: bool) {
        self.app.gone.store(on, std::sync::atomic::Ordering::SeqCst);
        if on {
            self.drop_stream();
        }
    }

    /// How the relay ended session `id`, if it did.
    pub fn ended_of(&self, id: &str) -> Option<String> {
        self.app
            .lock()
            .sessions
            .get(id)
            .and_then(|s| s.ended.clone())
    }

    /// Moves the relay's clock `ms` away from the harness's (#2399): with more than 60 s,
    /// every token refresh is refused as `stale_ts`.
    pub fn set_clock_offset(&self, ms: i64) {
        self.app
            .clock_offset_ms
            .store(ms, std::sync::atomic::Ordering::SeqCst);
    }

    /// Forgets the session's connect tokens, as if they lapsed during an outage: only a token
    /// refresh (OAuth plus the harness key's proof) gets a new one.
    pub fn expire_tokens(&self) {
        self.with_last(|s| s.tokens.clear());
    }

    /// Every accepted event envelope, in seq order.
    pub fn events(&self) -> Vec<Value> {
        self.with_last(|s| s.events.clone()).unwrap_or_default()
    }

    pub fn ended(&self) -> Option<String> {
        self.with_last(|s| s.ended.clone()).flatten()
    }

    pub fn streams_opened(&self) -> u32 {
        self.with_last(|s| s.streams_opened).unwrap_or(0)
    }

    pub fn stream_open(&self) -> bool {
        self.with_last(|s| s.stream.is_some()).unwrap_or(false)
    }

    pub fn heartbeats(&self) -> u32 {
        self.with_last(|s| s.heartbeats).unwrap_or(0)
    }

    /// The open pairing window `(pairing_id, expires_at_ms)`.
    pub fn pairing(&self) -> Option<(String, i64)> {
        self.with_last(|s| s.pairing.clone()).flatten()
    }

    /// The relay forgets the last session's `accepted_through`, as after a relay restart or a
    /// failover (#6304): the next token refresh answers `accepted_through: null`.
    pub fn forget_accepted(&self) {
        self.with_last(|s| s.seq_known = false);
    }

    /// The `mode` the session `id` was registered with (12.6).
    pub fn session_mode(&self, id: &str) -> Option<String> {
        self.app
            .lock()
            .sessions
            .get(id)
            .and_then(|s| s.mode.clone())
    }

    /// The requests seen, by kind (`register`, `token`, `commands`, `delete`).
    pub fn requests(&self) -> Vec<String> {
        self.app.lock().requests.clone()
    }

    /// Waits until `pred` holds for the accepted events (or the state), up to `timeout`.
    pub async fn wait_until(
        &self,
        timeout: Duration,
        mut pred: impl FnMut(&MockRelay) -> bool,
    ) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if pred(self) {
                return true;
            }
            let notified = self.app.changed.notified();
            if tokio::time::timeout_at(deadline, async {
                tokio::select! {
                    _ = notified => {}
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            })
            .await
            .is_err()
            {
                return pred(self);
            }
        }
    }

    /// Waits for an accepted event matching `pred`; returns it.
    pub async fn wait_event(
        &self,
        timeout: Duration,
        pred: impl Fn(&Value) -> bool,
    ) -> Option<Value> {
        let mut found = None;
        self.wait_until(timeout, |m| {
            found = m.events().into_iter().find(|e| pred(e));
            found.is_some()
        })
        .await;
        found
    }
}

// ---------------------------------------------------------------------------------------------
// amp-api's `/harness/v1/` (protocol 8.5.1 and 8.5.3, #6276), on the same origin: the harness's
// identity and its device requests. A test plays the browser (`add_device_request`) and the
// owner in the AMP UI (`decide_device_request`).

/// One device request as amp-api holds it (8.5.4).
#[derive(Debug, Clone)]
struct MockDeviceRequest {
    request_id: String,
    harness_id: String,
    state: String,
    user_id: i64,
    email: String,
    request: Value,
    sig: String,
    expires_at_ms: i64,
    decided_via: Option<String>,
    result_code: Option<String>,
    pinned_until_ms: Option<i64>,
}

impl MockDeviceRequest {
    fn row(&self) -> Value {
        json!({
            "request_id": self.request_id, "state": self.state, "user_id": self.user_id,
            "user_email": self.email, "request": self.request, "sig": self.sig,
            "user_agent": "Mozilla/5.0 (iPhone)", "created_at_ms": self.expires_at_ms - 600_000,
            "expires_at_ms": self.expires_at_ms, "decided_via": self.decided_via,
            "decided_at_ms": null,
        })
    }
}

/// `/harness/v1/` isn't served (13.1): the web app's catch-all answers.
fn harness_gone(app: &App, what: &str) -> Option<Response> {
    if !app.harness_gone.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    app.note(format!("harness_gone:{what}"));
    Some(
        (
            StatusCode::NOT_FOUND,
            [("content-type", "text/html")],
            "<!doctype html><title>AMP</title>",
        )
            .into_response(),
    )
}

fn harness_auth(app: &App, headers: &HeaderMap) -> Option<Response> {
    let token = bearer(headers);
    if token.starts_with("amp_") {
        return Some(err(403, "token_not_allowed", json!({})));
    }
    (token != app.opts.oauth_token).then(|| err(401, "unauthenticated", json!({})))
}

async fn harness_publish(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = harness_gone(&app, "publish").or_else(|| harness_auth(&app, &headers)) {
        return r;
    }
    let Ok(v) = serde_json::from_slice::<Value>(&body) else {
        return err(400, "malformed", json!({}));
    };
    let proof = &v["proof"];
    if v.as_object().map(|o| o.len()) != Some(1)
        || proof.as_object().map(|o| o.len()) != Some(11)
        || proof["harness_id"] != id.as_str()
    {
        return err(400, "malformed", json!({}));
    }
    let Some(raw) = proof["harness_pub"].as_str().and_then(crypto::b64u_decode) else {
        return err(400, "malformed", json!({}));
    };
    if crypto::fingerprint(&raw) != id {
        return err(400, "malformed", json!({}));
    }
    let Ok(input) = envelope::prefixed_signing_input(envelope::HARNESS_PROOF_PREFIX, proof) else {
        return err(400, "malformed", json!({}));
    };
    if !crypto::verify(&raw, &input, proof["sig"].as_str().unwrap_or_default()) {
        return err(403, "bad_signature", json!({}));
    }
    if (proof["ts"].as_i64().unwrap_or(0) - now_ms()).abs() > 60_000 {
        return err(400, "stale_ts", json!({"now_ms": now_ms()}));
    }
    {
        let mut inner = app.lock();
        inner.harnesses.insert(id.clone(), (raw, proof.clone()));
        inner.requests.push("harness_publish".into());
    }
    app.changed.notify_waiters();
    let now = now_ms();
    ok(
        200,
        json!({"harness_id": id, "first_seen_at_ms": now, "last_seen_at_ms": now}),
    )
}

async fn harness_device_requests(
    State(app): State<App>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Some(r) = harness_gone(&app, "device_requests").or_else(|| harness_auth(&app, &headers))
    {
        return r;
    }
    let now = now_ms();
    let rows: Vec<Value> = {
        let mut inner = app.lock();
        if !inner.harnesses.contains_key(&id) {
            return err(404, "not_found", json!({}));
        }
        inner.requests.push("device_requests".into());
        for r in inner.device_requests.iter_mut() {
            if matches!(r.state.as_str(), "pending" | "approved") && r.expires_at_ms <= now {
                r.state = "expired".into();
            }
        }
        inner
            .device_requests
            .iter()
            .filter(|r| {
                r.harness_id == id && matches!(r.state.as_str(), "pending" | "approved" | "denied")
            })
            .map(MockDeviceRequest::row)
            .collect()
    };
    app.changed.notify_waiters();
    ok(200, json!({"requests": rows}))
}

async fn harness_decision(
    State(app): State<App>,
    Path(rid): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = harness_gone(&app, "decision").or_else(|| harness_auth(&app, &headers)) {
        return r;
    }
    let verdict = {
        let mut inner = app.lock();
        inner.requests.push("decision".into());
        let Some(req) = inner
            .device_requests
            .iter()
            .find(|r| r.request_id == rid)
            .cloned()
        else {
            return err(404, "not_found", json!({}));
        };
        let Some((harness_pub, _)) = inner.harnesses.get(&req.harness_id).cloned() else {
            return err(404, "not_found", json!({}));
        };
        let nonces = &mut inner.decision_nonces;
        let code = envelope::check_device_decision(
            &body,
            envelope::DecisionReceiver {
                now_ms: now_ms(),
                path_request_id: &rid,
                request_harness_id: &req.harness_id,
                harness_pub: &harness_pub,
                seen: &mut |n: &str| {
                    let hit = nonces.iter().any(|x| x == n);
                    nonces.push(n.to_owned());
                    hit
                },
            },
        );
        if code != "ok" {
            let status = if code == "bad_signature" { 403 } else { 400 };
            return err(status, code, json!({}));
        }
        let decision =
            serde_json::from_slice::<Value>(&body).unwrap_or_default()["proof"]["decision"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
        let Some(r) = inner
            .device_requests
            .iter_mut()
            .find(|r| r.request_id == rid)
        else {
            return err(404, "not_found", json!({}));
        };
        if r.state != "pending" {
            return err(409, "already_decided", json!({"state": r.state}));
        }
        r.state = if decision == "approve" {
            "approved"
        } else {
            "denied"
        }
        .into();
        r.decided_via = Some("keyboard".into());
        r.state.clone()
    };
    app.hint(&rid);
    ok(200, json!({"state": verdict}))
}

async fn harness_result(
    State(app): State<App>,
    Path(rid): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if let Some(r) = harness_gone(&app, "result").or_else(|| harness_auth(&app, &headers)) {
        return r;
    }
    let state = {
        let mut inner = app.lock();
        inner.requests.push("result".into());
        // The harness-key proof (#6322), in the decision's order.
        let Some(req) = inner
            .device_requests
            .iter()
            .find(|r| r.request_id == rid)
            .cloned()
        else {
            return err(404, "not_found", json!({}));
        };
        let Some((harness_pub, _)) = inner.harnesses.get(&req.harness_id).cloned() else {
            return err(404, "not_found", json!({}));
        };
        let nonces = &mut inner.decision_nonces;
        let code = super::device_approval::check_device_result(
            &body,
            envelope::DecisionReceiver {
                now_ms: now_ms(),
                path_request_id: &rid,
                request_harness_id: &req.harness_id,
                harness_pub: &harness_pub,
                seen: &mut |n: &str| {
                    let hit = nonces.iter().any(|x| x == n);
                    nonces.push(n.to_owned());
                    hit
                },
            },
        );
        if code != "ok" {
            let status = if code == "bad_signature" { 403 } else { 400 };
            return err(status, code, json!({}));
        }
        let v = serde_json::from_slice::<Value>(&body).unwrap_or_default()["proof"].clone();
        let Some(r) = inner
            .device_requests
            .iter_mut()
            .find(|r| r.request_id == rid)
        else {
            return err(404, "not_found", json!({}));
        };
        match (v["result"].as_str(), r.state.as_str()) {
            (Some("pinned"), "approved") => {
                r.state = "pinned".into();
                r.pinned_until_ms = v["pinned_until_ms"].as_i64();
            }
            (Some("failed"), "pending" | "approved") => {
                r.state = "failed".into();
                r.result_code = v["code"].as_str().map(str::to_owned);
            }
            _ => return err(409, "already_decided", json!({"state": r.state})),
        }
        r.state.clone()
    };
    app.changed.notify_waiters();
    ok(200, json!({"state": state}))
}

impl App {
    /// `event: device_request {request_id}` on the latest session's command stream (7.8.3).
    fn hint(&self, request_id: &str) {
        let data = json!({"request_id": request_id}).to_string();
        let mut inner = self.lock();
        if let Some(id) = inner.last.clone()
            && let Some(s) = inner.sessions.get_mut(&id)
            && let Some(tx) = &s.stream
        {
            let _ = tx.send(frame("device_request", &data));
        }
        drop(inner);
        self.changed.notify_waiters();
    }
}

impl MockRelay {
    /// A browser's device request (7.8.2, `{request, sig}` from
    /// [`envelope::sign_device_request`]) as amp-api stores it for `user_id`, then the hint.
    /// Returns the request id.
    pub fn add_device_request(&self, signed: &Value, user_id: i64, email: &str) -> String {
        let request = signed["request"].clone();
        let rid = request["request_id"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        self.app.lock().device_requests.push(MockDeviceRequest {
            request_id: rid.clone(),
            harness_id: request["harness_id"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            state: "pending".into(),
            user_id,
            email: email.to_owned(),
            sig: signed["sig"].as_str().unwrap_or_default().to_owned(),
            request,
            expires_at_ms: now_ms() + 600_000,
            decided_via: None,
            result_code: None,
            pinned_until_ms: None,
        });
        self.app.hint(&rid);
        rid
    }

    /// The owner approves (`true`) or denies in the AMP UI (8.5.2): compare-and-set on
    /// `pending`, then the hint. `Err(state)` when it was already decided.
    pub fn decide_device_request(&self, request_id: &str, approve: bool) -> Result<(), String> {
        {
            let mut inner = self.app.lock();
            let r = inner
                .device_requests
                .iter_mut()
                .find(|r| r.request_id == request_id)
                .ok_or_else(|| "not_found".to_owned())?;
            if r.state != "pending" {
                return Err(r.state.clone());
            }
            r.state = if approve { "approved" } else { "denied" }.into();
            r.decided_via = Some("ui".into());
        }
        self.app.hint(request_id);
        Ok(())
    }

    /// A device request as amp-api holds it: `{state, decided_via, result_code,
    /// pinned_until_ms}`.
    pub fn device_request(&self, request_id: &str) -> Option<Value> {
        self.app
            .lock()
            .device_requests
            .iter()
            .find(|r| r.request_id == request_id)
            .map(|r| {
                json!({"state": r.state, "decided_via": r.decided_via,
                       "result_code": r.result_code, "pinned_until_ms": r.pinned_until_ms})
            })
    }

    /// The harness identity amp-api holds for `harness_id` (the last proof published).
    pub fn harness_record(&self, harness_id: &str) -> Option<Value> {
        self.app
            .lock()
            .harnesses
            .get(harness_id)
            .map(|(_, proof)| proof.clone())
    }

    /// Takes `/harness/v1/` away (`true`, an AMP before #6251: the web app's HTML `404`) or
    /// brings it back.
    pub fn set_harness_v1_gone(&self, on: bool) {
        self.app
            .harness_gone
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }
}

/// The body of a `chat_event` envelope whose `type` is `ty`.
pub fn is_chat(env: &Value, ty: &str) -> bool {
    env["op"] == "chat_event" && env["body"]["type"] == ty
}

//! Device approval through AMP, the harness side (protocol.md 7.8, 8.5, 12.6 and 13.1; #6276).
//!
//! The link ([`super::link`]) publishes the harness's identity to amp-api (`PUT
//! /harness/v1/harnesses/:harness_id`, 8.5.1), reads its device requests (`GET
//! …/device-requests`, 8.5.3) when the relay's unsigned `device_request` hint says so, after every
//! connection of the command stream and every 30 s while one isn't final, checks each one with
//! [`super::envelope::check_device_request`] (7.8.5), pins approved devices and reports the
//! result. An interactive TUI also asks at the keyboard, and only an answer typed there is ever
//! signed as a decision proof (`amp-rc/1 device-decision\n`). This module holds the pieces that
//! don't need the link's actor: the HTTP calls, the parsed rows, the timings and the texts.

use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::crypto::{self, KeyPair};
use super::envelope::{self, Code, Decision, HarnessMode};
use super::jcs;
use super::relay::{RelayClient, RelayError, harness_v1_missing};

/// The identity publish's cadence once it worked (8.5.1: "again once a day").
pub const PUBLISH_EVERY: Duration = Duration::from_secs(24 * 3600);
/// The slow retry against an AMP without `/harness/v1/`, or after any failure (13.1).
pub const RETRY_EVERY: Duration = Duration::from_secs(10 * 60);
/// The poll while a request this harness knows of isn't final (7.8.4).
pub const POLL_EVERY: Duration = Duration::from_secs(30);
/// How long a handled `request_id` is remembered (7.8.5 step 7).
pub const HANDLED_FOR_MS: i64 = 24 * 3600 * 1000;

/// `d` with ±20% jitter (13.1).
pub fn jittered(d: Duration) -> Duration {
    let r = crypto::random_bytes(1)[0] as f64 / 255.0;
    d.mul_f64(0.8 + 0.4 * r)
}

/// The line the person (or a daemon's log) gets once when this AMP has no `/harness/v1/` (13.1).
pub fn too_old_text(origin: &str) -> String {
    format!(
        "AMP at {origin} is too old for agent tokens / device approval (no /harness/v1): AMP \
         approval of new devices is off; paired devices still work"
    )
}

/// What to say when the relay answered an agent token's register with `401` (13.1, #6278), from
/// what amp-api said to the same token on the identity publish. `token` is named by its prefix
/// only (8.4.3).
pub fn agent_token_refused_text(origin: &str, token: &str, publish: &ApiOutcome<()>) -> String {
    let label = amp_mcp::agent_token_label(token);
    match publish {
        ApiOutcome::Ok(()) => format!(
            "The relay at {origin} is too old for agent tokens (it needs AMP #6251); AMP accepted \
             the agent token {label}. Try again later."
        ),
        ApiOutcome::Failed(e) if e.status == 401 => format!(
            "AMP refused the agent token {label} (revoked, expired or mistyped): set a new \
             {}",
            amp_mcp::ENV_AGENT_TOKEN
        ),
        ApiOutcome::Missing => format!(
            "AMP at {origin} is too old for agent tokens, or the token {label} was revoked: \
             check it under Agent tokens in AMP"
        ),
        ApiOutcome::Failed(_) => {
            format!("Can't reach AMP to check the agent token {label}; try again later.")
        }
    }
}

/// What to say when the relay refused an agent token on a token refresh (8.4.4: revoked or
/// expired). The token is named by its prefix only.
pub fn agent_token_refresh_refused_text(token: &str) -> String {
    format!(
        "remote control: AMP refused the agent token {} (revoked, expired or mistyped): set a \
         new {}",
        amp_mcp::agent_token_label(token),
        amp_mcp::ENV_AGENT_TOKEN
    )
}

/// What a `/harness/v1/` call came to.
#[derive(Debug, Clone, PartialEq)]
pub enum ApiOutcome<T> {
    Ok(T),
    /// This AMP doesn't serve `/harness/v1/` (13.1).
    Missing,
    /// amp-api's own JSON error, or no answer (status 0).
    Failed(RelayError),
}

impl<T> ApiOutcome<T> {
    fn from(r: Result<Value, RelayError>, ok: impl FnOnce(Value) -> T) -> Self {
        match r {
            Ok(v) => Self::Ok(ok(v)),
            Err(e) if harness_v1_missing(&e) => Self::Missing,
            Err(e) => Self::Failed(e),
        }
    }
}

/// `PUT /harness/v1/harnesses/:harness_id` with the signed identity proof (8.5.1).
pub async fn publish(
    client: &RelayClient,
    bearer: &str,
    harness_id: &str,
    body: Value,
) -> ApiOutcome<()> {
    let r = client
        .harness_call(
            reqwest::Method::PUT,
            &format!("harnesses/{harness_id}"),
            bearer,
            Some(body),
        )
        .await;
    ApiOutcome::from(r, |_| ())
}

/// One row of `GET /harness/v1/harnesses/:harness_id/device-requests` (8.5.3).
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct DeviceRequestRow {
    pub request_id: String,
    /// `pending`, `approved` or `denied`.
    pub state: String,
    pub user_id: i64,
    #[serde(default)]
    pub user_email: String,
    /// The 10 members as the device sent them (checked by the harness, never trusted).
    pub request: Value,
    pub sig: String,
    #[serde(default)]
    pub user_agent: String,
    pub expires_at_ms: i64,
    #[serde(default)]
    pub decided_via: Option<String>,
}

impl DeviceRequestRow {
    /// The request's `device_id`/`device_name`/`device_pub`, read leniently (before the check:
    /// for the `failed` result's `device_id`).
    pub fn member(&self, name: &str) -> Option<&str> {
        self.request.get(name).and_then(Value::as_str)
    }
}

/// The open device requests of this harness. Rows that don't parse are skipped (logged).
pub async fn device_requests(
    client: &RelayClient,
    bearer: &str,
    harness_id: &str,
) -> ApiOutcome<Vec<DeviceRequestRow>> {
    let r = client
        .harness_call(
            reqwest::Method::GET,
            &format!("harnesses/{harness_id}/device-requests"),
            bearer,
            None,
        )
        .await;
    ApiOutcome::from(r, |v| parse_rows(&v))
}

/// The rows of a device-requests answer, skipping any that don't have the 8.5.3 shape.
pub fn parse_rows(v: &Value) -> Vec<DeviceRequestRow> {
    v.get("requests")
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|r| match serde_json::from_value(r.clone()) {
                    Ok(row) => Some(row),
                    Err(e) => {
                        tracing::warn!(error = %e, "remote: a device request row was skipped");
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default()
}

/// What amp-api said to a keyboard decision (8.5.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decided {
    /// `200 {state}`: ours was first.
    Taken(Decision),
    /// `409 already_decided {state}`: AMP (or a request's end) came first; the state it has.
    AlreadyDecided(String),
    /// Anything else (expired, not found, refused proof, unreachable): the code, for the log.
    Refused(String),
}

/// `POST /harness/v1/device-requests/:request_id/decision` with the keyboard's signed proof
/// (built by [`envelope::device_decision_body`]).
pub async fn decide(
    client: &RelayClient,
    bearer: &str,
    request_id: &str,
    decision: Decision,
    proof: Value,
) -> Decided {
    let r = client
        .harness_call(
            reqwest::Method::POST,
            &format!("device-requests/{request_id}/decision"),
            bearer,
            Some(proof),
        )
        .await;
    match r {
        Ok(_) => Decided::Taken(decision),
        Err(e) if e.status == 409 && e.code.as_deref() == Some("already_decided") => {
            Decided::AlreadyDecided(
                e.body
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_owned(),
            )
        }
        Err(e) => Decided::Refused(
            e.code
                .clone()
                .unwrap_or_else(|| format!("status {}", e.status)),
        ),
    }
}

/// `POST /harness/v1/device-requests/:request_id/result` (8.5.3) with a body from
/// [`device_result_body`]: `pinned` with its `pinned_until_ms`, or `failed` with a 9.3 code.
/// Best effort: the outcome is only logged.
pub async fn report(
    client: &RelayClient,
    bearer: &str,
    request_id: &str,
    body: Value,
) -> Result<(), RelayError> {
    client
        .harness_call(
            reqwest::Method::POST,
            &format!("device-requests/{request_id}/result"),
            bearer,
            Some(body),
        )
        .await
        .map(|_| ())
}

/// The signing-input prefix of the device-result proof (3.2, #6322).
pub const DEVICE_RESULT_PREFIX: &[u8] = b"amp-rc/1 device-result\n";

/// What the harness did with a device request (7.8.5), for `…/result`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceResult {
    Pinned { pinned_until_ms: i64 },
    Failed(Code),
}

/// The body of `POST …/result` (#6322): `{"proof": {...}}`, the 10 members signed with the
/// harness key over `"amp-rc/1 device-result\n"`, with a fresh nonce. A daemon signs these too:
/// it is the harness reporting its own check, not a person's decision.
pub fn device_result_body(
    key: &KeyPair,
    request_id: &str,
    result: DeviceResult,
    now_ms: i64,
) -> Value {
    device_result_body_with(key, request_id, result, now_ms, &crypto::new_nonce())
}

/// [`device_result_body`] with a given nonce (the vectors' signer test).
pub fn device_result_body_with(
    key: &KeyPair,
    request_id: &str,
    result: DeviceResult,
    now_ms: i64,
    nonce: &str,
) -> Value {
    let (result, code, until) = match result {
        DeviceResult::Pinned { pinned_until_ms } => ("pinned", None, Some(pinned_until_ms)),
        DeviceResult::Failed(code) => ("failed", Some(code.as_str()), None),
    };
    let mut proof = json!({
        "v": 1, "alg": envelope::ALG, "request_id": request_id, "harness_id": key.id(),
        "result": result, "code": code, "pinned_until_ms": until,
        "ts": now_ms, "nonce": nonce,
    });
    let input = envelope::prefixed_signing_input(DEVICE_RESULT_PREFIX, &proof)
        .expect("a result proof in the profile");
    proof["sig"] = Value::String(key.sign(&input));
    json!({ "proof": proof })
}

const RESULT_FIELDS: [&str; 10] = [
    "v",
    "alg",
    "request_id",
    "harness_id",
    "result",
    "code",
    "pinned_until_ms",
    "ts",
    "nonce",
    "sig",
];

/// amp-api's check of a device-result proof (8.5.3, #6322), in its order up to the state checks:
/// `"ok"` or the first failing code. For the mock and the vectors; amp-api is the real checker.
pub fn check_device_result(body: &[u8], rx: envelope::DecisionReceiver<'_>) -> &'static str {
    let Ok(v) = jcs::parse_strict(body) else {
        return "malformed";
    };
    let Some(outer) = v.as_object() else {
        return "malformed";
    };
    let Some(p) = outer.get("proof").and_then(Value::as_object) else {
        return "malformed";
    };
    if outer.len() != 1
        || p.len() != RESULT_FIELDS.len()
        || !RESULT_FIELDS.iter().all(|f| p.contains_key(*f))
    {
        return "malformed";
    }
    let int = |k: &str| p.get(k).and_then(Value::as_i64);
    let string = |k: &str| p.get(k).and_then(Value::as_str);
    let (
        Some(ver),
        Some(alg),
        Some(rid),
        Some(hid),
        Some(result),
        Some(ts),
        Some(nonce),
        Some(sig),
    ) = (
        int("v"),
        string("alg"),
        string("request_id"),
        string("harness_id"),
        string("result"),
        int("ts"),
        string("nonce"),
        string("sig"),
    )
    else {
        return "malformed";
    };
    let code_ok = |c: &str| {
        (1..=64).contains(&c.len())
            && c.bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    let combo = match (result, &p["code"], &p["pinned_until_ms"]) {
        ("pinned", Value::Null, until) => until.as_i64().is_some_and(|u| u > 0) && until.is_i64(),
        ("failed", Value::String(c), Value::Null) => code_ok(c),
        _ => false,
    };
    let nonce_ok = nonce.len() == 22
        && nonce
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !combo || !nonce_ok {
        return "malformed";
    }
    if ver != 1 {
        return "unsupported_version";
    }
    if alg != envelope::ALG {
        return "unsupported_alg";
    }
    if rid != rx.path_request_id {
        return "malformed";
    }
    if hid != rx.request_harness_id {
        return "wrong_harness";
    }
    let proof = Value::Object(p.clone());
    let Ok(input) = envelope::prefixed_signing_input(DEVICE_RESULT_PREFIX, &proof) else {
        return "malformed";
    };
    if !crypto::verify(rx.harness_pub, &input, sig) {
        return "bad_signature";
    }
    if (ts - rx.now_ms).abs() > envelope::TS_WINDOW_MS {
        return "stale_ts";
    }
    if (rx.seen)(nonce) {
        return "replayed_nonce";
    }
    "ok"
}

/// The person's name for this harness (8.5.1 `label`): `AMP_HARNESS_LABEL`, else `""`.
pub fn label_from_env() -> String {
    std::env::var("AMP_HARNESS_LABEL")
        .map(|l| l.trim().chars().take(64).collect())
        .unwrap_or_default()
}

/// The identity proof for `PUT /harness/v1/harnesses/:id`.
pub fn identity_body(
    key: &KeyPair,
    host: &str,
    os: &str,
    label: &str,
    mode: HarnessMode,
    now_ms: i64,
) -> Value {
    envelope::harness_identity_body(key, host, os, label, mode, now_ms)
}

/// Who may approve a new device for this harness (7.8.4, `[remote] device_approval`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum DeviceApproval {
    /// In the AMP web UI and at the keyboard (the default).
    #[default]
    Amp,
    /// Only link pairing: every AMP device request is closed as `failed` with
    /// `amp_approval_disabled`, and nobody is asked about one.
    Keyboard,
}

impl DeviceApproval {
    /// The stricter of the two: a config can only ever narrow (7.8.1).
    pub fn narrow(self, other: Self) -> Self {
        if self == Self::Keyboard || other == Self::Keyboard {
            Self::Keyboard
        } else {
            Self::Amp
        }
    }

    /// `[remote] device_approval` in a config's TOML text: missing or `"amp"` → `Amp`,
    /// `"keyboard"` → `Keyboard`. Anything else (a typo, the wrong type, a file that doesn't
    /// parse) fails closed to `Keyboard`: a config that meant to turn AMP approval off must not
    /// leave it on.
    pub fn from_toml(text: &str) -> Self {
        let Ok(table) = toml::from_str::<toml::Table>(text) else {
            return Self::Keyboard;
        };
        match table.get("remote").and_then(|r| r.get("device_approval")) {
            None => Self::Amp,
            Some(toml::Value::String(v)) if v.trim() == "amp" => Self::Amp,
            Some(toml::Value::String(v)) if v.trim() == "keyboard" => Self::Keyboard,
            Some(v) => {
                tracing::warn!(value = %v, "remote: [remote] device_approval must be \"amp\" or \"keyboard\"; using \"keyboard\"");
                Self::Keyboard
            }
        }
    }

    /// The setting over the harness's config files (the managed ones and the person's
    /// config.toml): any one saying `"keyboard"` wins. A missing file says nothing.
    pub fn from_files<'a>(paths: impl IntoIterator<Item = &'a std::path::Path>) -> Self {
        paths.into_iter().fold(Self::Amp, |acc, path| {
            match std::fs::read_to_string(path) {
                Ok(text) => acc.narrow(Self::from_toml(&text)),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => acc,
                // Exists but can't be read: fail closed, like a broken managed file (8.1).
                Err(_) => Self::Keyboard,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_approval_reads_the_remote_table_and_fails_closed() {
        use DeviceApproval::{Amp, Keyboard};
        assert_eq!(DeviceApproval::from_toml(""), Amp);
        assert_eq!(DeviceApproval::from_toml("[remote]\nenabled = true\n"), Amp);
        assert_eq!(
            DeviceApproval::from_toml("[remote]\ndevice_approval = \"amp\"\n"),
            Amp
        );
        assert_eq!(
            DeviceApproval::from_toml("[remote]\ndevice_approval = \"keyboard\"\n"),
            Keyboard
        );
        assert_eq!(
            DeviceApproval::from_toml("[remote]\ndevice_approval = \"kbd\"\n"),
            Keyboard
        );
        assert_eq!(
            DeviceApproval::from_toml("[remote]\ndevice_approval = true\n"),
            Keyboard
        );
        assert_eq!(DeviceApproval::from_toml("[remote\n"), Keyboard);
        assert_eq!(Amp.narrow(Amp), Amp);
        assert_eq!(Amp.narrow(Keyboard), Keyboard);
        assert_eq!(Keyboard.narrow(Amp), Keyboard);
    }

    #[test]
    fn device_approval_over_files_any_keyboard_wins() {
        let dir = std::env::temp_dir().join(format!(
            "amp-devapproval-{}-{}",
            std::process::id(),
            crypto::b64u(&crypto::random_bytes(6))
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (amp, kbd, missing) = (
            dir.join("a.toml"),
            dir.join("k.toml"),
            dir.join("none.toml"),
        );
        std::fs::write(&amp, "[remote]\ndevice_approval = \"amp\"\n").unwrap();
        std::fs::write(&kbd, "[remote]\ndevice_approval = \"keyboard\"\n").unwrap();
        let of =
            |ps: &[&std::path::PathBuf]| DeviceApproval::from_files(ps.iter().map(|p| p.as_path()));
        assert_eq!(of(&[]), DeviceApproval::Amp);
        assert_eq!(of(&[&missing, &amp]), DeviceApproval::Amp);
        assert_eq!(of(&[&amp, &kbd]), DeviceApproval::Keyboard);
        assert_eq!(of(&[&kbd, &missing]), DeviceApproval::Keyboard);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn err(status: u16, code: Option<&str>, body: Value) -> RelayError {
        RelayError {
            status,
            code: code.map(str::to_owned),
            message: String::new(),
            body: Box::new(body),
        }
    }

    #[test]
    fn what_reads_as_no_harness_v1() {
        // 404 (JSON or not), a redirect / non-JSON success, a text 401: not there (13.1).
        assert!(harness_v1_missing(&err(
            404,
            Some("not_found"),
            json!({"code": "not_found"})
        )));
        assert!(harness_v1_missing(&err(404, None, Value::Null)));
        assert!(harness_v1_missing(&err(
            302,
            Some(super::super::relay::NOT_RELAY),
            Value::Null
        )));
        assert!(harness_v1_missing(&err(401, None, Value::Null)));
        // amp-api's own JSON error, or no answer: not "too old".
        assert!(!harness_v1_missing(&err(
            401,
            Some("unauthenticated"),
            json!({"code": "unauthenticated"})
        )));
        assert!(!harness_v1_missing(&err(
            429,
            Some("rate_limited"),
            json!({"code": "rate_limited"})
        )));
        assert!(!harness_v1_missing(&err(0, None, Value::Null)));
    }

    #[test]
    fn rows_that_dont_parse_are_skipped() {
        let v = json!({"requests": [
            {"request_id": "r1", "state": "pending", "user_id": 1, "user_email": "a@b",
             "request": {"x": 1}, "sig": "s", "user_agent": "UA", "created_at_ms": 1,
             "expires_at_ms": 2, "decided_via": null, "decided_at_ms": null},
            {"request_id": "r2"}
        ]});
        let rows = parse_rows(&v);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].request_id, "r1");
        assert_eq!(rows[0].user_email, "a@b");
    }

    #[test]
    fn jitter_stays_within_twenty_percent() {
        for _ in 0..50 {
            let d = jittered(RETRY_EVERY).as_secs_f64();
            assert!((480.0..=720.0).contains(&d), "{d}");
        }
    }
}

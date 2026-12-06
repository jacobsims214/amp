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

use super::envelope::{self, Decision, HarnessMode};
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
    let r = super::crypto::random_bytes(1)[0] as f64 / 255.0;
    d.mul_f64(0.8 + 0.4 * r)
}

/// The line the person (or a daemon's log) gets once when this AMP has no `/harness/v1/` (13.1).
pub fn too_old_text(origin: &str) -> String {
    format!(
        "AMP at {origin} is too old for agent tokens / device approval (no /harness/v1): AMP \
         approval of new devices is off; paired devices still work"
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

/// `POST /harness/v1/device-requests/:request_id/result` (8.5.3): `pinned` with its
/// `pinned_until_ms`, or `failed` with a 9.3 code. Best effort: the outcome is only logged.
pub async fn report(
    client: &RelayClient,
    bearer: &str,
    request_id: &str,
    result: &str,
    code: Option<&str>,
    pinned_until_ms: Option<i64>,
) -> Result<(), RelayError> {
    client
        .harness_call(
            reqwest::Method::POST,
            &format!("device-requests/{request_id}/result"),
            bearer,
            Some(json!({"result": result, "code": code, "pinned_until_ms": pinned_until_ms})),
        )
        .await
        .map(|_| ())
}

/// The person's name for this harness (8.5.1 `label`): `AMP_HARNESS_LABEL`, else `""`.
pub fn label_from_env() -> String {
    std::env::var("AMP_HARNESS_LABEL")
        .map(|l| l.trim().chars().take(64).collect())
        .unwrap_or_default()
}

/// The identity proof for `PUT /harness/v1/harnesses/:id`.
pub fn identity_body(
    key: &super::crypto::KeyPair,
    host: &str,
    os: &str,
    mode: HarnessMode,
    now_ms: i64,
) -> Value {
    envelope::harness_identity_body(key, host, os, &label_from_env(), mode, now_ms)
}

#[cfg(test)]
mod tests {
    use super::*;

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

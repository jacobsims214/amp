//! The envelope (protocol.md section 4), signed events, and the harness's command check in the
//! normative order of section 5.6.
//!
//! Also the wire types added within v1: `history` / `history_page` (#6245, 6.6), `commands`,
//! `slash`, `answer`, `attach` and `prompt.attachments` (#6249, 5.9), `ack.output`, the
//! `questions` ChatEvent, and device approval through AMP (#6251, 7.8 and 8.5: the device request,
//! the keyboard device-decision proof, the harness identity proof, `pair_result.via` and the
//! `device_added` notice). The link acts only on the M1 ops until it opts in with
//! [`check_command_with_ops`].

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::crypto::{self, ENVELOPE_PREFIX, KeyPair};
use super::jcs;
use super::pairing::{PairResult, sanitize_for_terminal};

pub const VERSION: i64 = 1;
pub const ALG: &str = "ES256";
/// The command ops an M1 harness accepts (section 5.1, closed).
pub const COMMAND_OPS: [&str; 3] = ["prompt", "stop", "detach"];
/// Every command op this module can parse: M1 plus the ones a harness advertises in
/// `hello.ops` (`history`, 6.6.3; `slash`, `answer`, `attach`, 5.9).
pub const V2_COMMAND_OPS: [&str; 7] = [
    "prompt", "stop", "detach", "history", "slash", "answer", "attach",
];
/// The event ops a browser applies (section 6.2); any other op is `ignored_unknown_op`.
pub const EVENT_OPS: [&str; 9] = [
    "hello",
    "status",
    "chat_event",
    "ack",
    "refused",
    "pair_result",
    "bye",
    "history_page",
    "commands",
];
/// Section 10.
pub const MAX_COMMAND_BYTES: usize = 65_536;
pub const MAX_EVENT_BYTES: usize = 1_048_576;
pub const MAX_PROMPT_TEXT_BYTES: usize = 49_152;
pub const TS_WINDOW_MS: i64 = 60_000;
/// Nonces are kept at least twice the ts window, with room for this many.
pub const NONCE_TTL_MS: i64 = 120_000;
pub const NONCE_CAPACITY: usize = 10_000;

// Section 10, the limits added within v1.
/// `history.limit`: 1..500 ChatEvents; the browser asks for 200 on attach (6.6.4).
pub const HISTORY_LIMIT_MAX: u32 = 500;
pub const HISTORY_LIMIT_ON_ATTACH: u32 = 200;
/// A `history_page` envelope (6.6.6).
pub const MAX_HISTORY_PAGE_BYTES: usize = 524_288;
pub const CURSOR_MAX_LEN: usize = 128;
/// `slash.args`: 4096 bytes for `compact`, else 256 bytes on one line (5.9.2).
pub const SLASH_ARGS_MAX_BYTES: usize = 4_096;
pub const SLASH_ARGS_LINE_MAX_BYTES: usize = 256;
/// `ack.output` (5.9.2).
pub const SLASH_OUTPUT_MAX_BYTES: usize = 16_384;
/// The `commands` event (5.9.1).
pub const COMMANDS_MAX: usize = 64;
pub const COMMAND_USAGE_MAX_CHARS: usize = 80;
pub const COMMAND_SUMMARY_MAX_CHARS: usize = 120;
/// `answer.text` and the `questions` ChatEvent (5.9.4).
pub const ANSWER_TEXT_MAX_BYTES: usize = 4_096;
pub const QUESTION_TITLE_MAX_CHARS: usize = 200;
pub const QUESTION_TEXT_MAX_BYTES: usize = 4_096;
pub const QUESTION_OPTIONS_MAX: usize = 4;
/// Attachments (5.9.5).
pub const ATTACH_MAX_SIZE: u64 = 10_485_760;
pub const ATTACH_CHUNK_BYTES: usize = 40_960;
pub const ATTACH_NAME_MAX_BYTES: usize = 255;
pub const ATTACH_MIME_MAX_CHARS: usize = 100;
pub const PROMPT_ATTACHMENTS_MAX: usize = 4;

const FIELDS: [&str; 11] = [
    "v",
    "alg",
    "session_id",
    "harness_id",
    "device_id",
    "seq",
    "ts",
    "nonce",
    "op",
    "body",
    "sig",
];

/// A refusal code of section 9.2 (commands) or 9.3 (pairing).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Code {
    TooLarge,
    Malformed,
    UnsupportedVersion,
    UnsupportedAlg,
    WrongSession,
    WrongHarness,
    UnknownDevice,
    DeviceExpired,
    BadSignature,
    StaleTs,
    ReplayedNonce,
    SeqNotIncreasing,
    UnknownOp,
    InvalidBody,
    RateLimited,
    QueueFull,
    InternalError,
    // Pairing only (9.3).
    UnknownPairing,
    PairingExpired,
    PairingLocked,
    WrongUser,
    DeviceIdMismatch,
    BadMac,
    Rejected,
    // Command refusals added within v1: `history` (#6245, 6.6.3).
    BadCursor,
    HistoryUnavailable,
    // `slash` (#6249, 5.9.2); `local_only` also for `answer` (5.9.4).
    UnknownCommand,
    LocalOnly,
    InvalidArgs,
    Busy,
    // `answer` (5.9.4).
    UnknownQuestion,
    AnswerFailed,
    // `attach` and `prompt.attachments` (5.9.5).
    UploadTooLarge,
    UploadQuota,
    UnknownUpload,
    BadChunk,
    UploadMismatch,
    // Pairing, for a device approved in AMP (#6251, 7.8.5).
    ReplayedRequest,
    RequestExpired,
    AmpApprovalDisabled,
}

impl Code {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TooLarge => "too_large",
            Self::Malformed => "malformed",
            Self::UnsupportedVersion => "unsupported_version",
            Self::UnsupportedAlg => "unsupported_alg",
            Self::WrongSession => "wrong_session",
            Self::WrongHarness => "wrong_harness",
            Self::UnknownDevice => "unknown_device",
            Self::DeviceExpired => "device_expired",
            Self::BadSignature => "bad_signature",
            Self::StaleTs => "stale_ts",
            Self::ReplayedNonce => "replayed_nonce",
            Self::SeqNotIncreasing => "seq_not_increasing",
            Self::UnknownOp => "unknown_op",
            Self::InvalidBody => "invalid_body",
            Self::RateLimited => "rate_limited",
            Self::QueueFull => "queue_full",
            Self::InternalError => "internal_error",
            Self::UnknownPairing => "unknown_pairing",
            Self::PairingExpired => "pairing_expired",
            Self::PairingLocked => "pairing_locked",
            Self::WrongUser => "wrong_user",
            Self::DeviceIdMismatch => "device_id_mismatch",
            Self::BadMac => "bad_mac",
            Self::Rejected => "rejected",
            Self::BadCursor => "bad_cursor",
            Self::HistoryUnavailable => "history_unavailable",
            Self::UnknownCommand => "unknown_command",
            Self::LocalOnly => "local_only",
            Self::InvalidArgs => "invalid_args",
            Self::Busy => "busy",
            Self::UnknownQuestion => "unknown_question",
            Self::AnswerFailed => "answer_failed",
            Self::UploadTooLarge => "upload_too_large",
            Self::UploadQuota => "upload_quota",
            Self::UnknownUpload => "unknown_upload",
            Self::BadChunk => "bad_chunk",
            Self::UploadMismatch => "upload_mismatch",
            Self::ReplayedRequest => "replayed_request",
            Self::RequestExpired => "request_expired",
            Self::AmpApprovalDisabled => "amp_approval_disabled",
        }
    }

    /// The short sentence of `refused.message` (≤ 200 chars, never command content).
    pub fn message(self) -> &'static str {
        match self {
            Self::TooLarge => "The command is too large.",
            Self::Malformed => "The command is not a valid envelope.",
            Self::UnsupportedVersion => "This laptop speaks another protocol version.",
            Self::UnsupportedAlg => "Only ES256 signatures are accepted.",
            Self::WrongSession => "The command is for another session.",
            Self::WrongHarness => "The command is for another laptop.",
            Self::UnknownDevice => "This device is not paired with the laptop.",
            Self::DeviceExpired => "This device's pairing has expired; pair it again.",
            Self::BadSignature => "The command's signature does not verify.",
            Self::StaleTs => "The command's time is outside the 60 s window.",
            Self::ReplayedNonce => "The command was already received.",
            Self::SeqNotIncreasing => "The command's sequence number is not increasing.",
            Self::UnknownOp => "The laptop does not accept that command remotely.",
            Self::InvalidBody => "The command's body is not valid for its op.",
            Self::RateLimited => "Too many commands; wait a moment.",
            Self::QueueFull => "Five prompts are already queued.",
            Self::InternalError => "The laptop could not handle the command.",
            Self::UnknownPairing => "That pairing link is not current.",
            Self::PairingExpired => "The pairing link expired.",
            Self::PairingLocked => "Too many pairing attempts.",
            Self::WrongUser => "The device belongs to another AMP user.",
            Self::DeviceIdMismatch => "The device id does not match its key.",
            Self::BadMac => "The pairing code check failed.",
            Self::Rejected => "Pairing was declined at the laptop.",
            Self::BadCursor => "That history position is not from this session.",
            Self::HistoryUnavailable => "The laptop could not read the chat history.",
            Self::UnknownCommand => "The laptop does not know that command.",
            Self::LocalOnly => "That works only at the laptop.",
            Self::InvalidArgs => "That command does not take those arguments remotely.",
            Self::Busy => "The agent is busy; try again when the run ends.",
            Self::UnknownQuestion => "That question is no longer open.",
            Self::AnswerFailed => "AMP did not take the answer; send it again.",
            Self::UploadTooLarge => "The file is larger than 10 MiB.",
            Self::UploadQuota => "Too many uploads are waiting on the laptop.",
            Self::UnknownUpload => "That upload is not ready on the laptop.",
            Self::BadChunk => "The upload's chunks arrived out of order.",
            Self::UploadMismatch => "The uploaded file does not match its checksum.",
            Self::ReplayedRequest => "That device request was already handled.",
            Self::RequestExpired => "The device request expired.",
            Self::AmpApprovalDisabled => "Approving devices in AMP is turned off.",
        }
    }
}

impl std::fmt::Display for Code {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One envelope, parsed under the profile.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub v: i64,
    pub alg: String,
    pub session_id: String,
    pub harness_id: String,
    pub device_id: Option<String>,
    pub seq: i64,
    pub ts: i64,
    pub nonce: String,
    pub op: String,
    pub body: Map<String, Value>,
    pub sig: String,
}

/// The signing input of an envelope value (the object with or without `sig`).
pub fn signing_input(envelope: &Value) -> Result<Vec<u8>, jcs::Malformed> {
    let mut v = envelope.clone();
    if let Value::Object(map) = &mut v {
        map.remove("sig");
    }
    let canonical = jcs::canonical_checked(&v)?;
    let mut out = ENVELOPE_PREFIX.to_vec();
    out.extend_from_slice(canonical.as_bytes());
    Ok(out)
}

/// The parsed envelope, if `value` has exactly the 11 members with the right types.
fn shape(value: &Value) -> Option<Envelope> {
    let map = value.as_object()?;
    if map.len() != FIELDS.len() || !FIELDS.iter().all(|f| map.contains_key(*f)) {
        return None;
    }
    let int = |k: &str| map.get(k).and_then(Value::as_i64);
    let string = |k: &str| map.get(k).and_then(Value::as_str).map(str::to_owned);
    let device_id = match map.get("device_id")? {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        _ => return None,
    };
    Some(Envelope {
        v: int("v")?,
        alg: string("alg")?,
        session_id: string("session_id")?,
        harness_id: string("harness_id")?,
        device_id,
        seq: int("seq")?,
        ts: int("ts")?,
        nonce: string("nonce")?,
        op: string("op")?,
        body: map.get("body")?.as_object()?.clone(),
        sig: string("sig")?,
    })
}

/// A pinned device, as the command check needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DevicePin {
    pub device_id: String,
    pub device_pub: Vec<u8>,
    pub name: String,
    pub user_id: i64,
    pub pinned_until_ms: i64,
}

/// What the harness knows when it checks a command.
#[derive(Debug, Clone)]
pub struct CommandContext<'a> {
    pub now_ms: i64,
    pub user_id: i64,
    pub session_id: &'a str,
    pub harness_id: &'a str,
    pub pins: &'a [DevicePin],
}

/// Per-session replay state: the last seq per device and the nonce cache.
#[derive(Debug, Default)]
pub struct ReplayState {
    last_seq: HashMap<String, i64>,
    nonces: HashMap<String, i64>,
    order: VecDeque<(i64, String)>,
}

impl ReplayState {
    pub fn last_seq(&self, device_id: &str) -> i64 {
        self.last_seq.get(device_id).copied().unwrap_or(0)
    }

    /// Every device's last seq: what a daemon writes at step 11 (12.6, #6303).
    pub fn last_seqs(&self) -> &HashMap<String, i64> {
        &self.last_seq
    }

    /// A device's last seq (tests and vectors, and a daemon's state reloaded after a restart).
    pub fn set_last_seq(&mut self, device_id: &str, seq: i64) {
        self.last_seq.insert(device_id.to_owned(), seq);
    }

    /// For tests and vectors: a nonce already seen at `at_ms`.
    pub fn remember_nonce(&mut self, nonce: &str, at_ms: i64) {
        if self.nonces.insert(nonce.to_owned(), at_ms).is_none() {
            self.order.push_back((at_ms, nonce.to_owned()));
        }
    }

    fn seen(&self, nonce: &str) -> bool {
        self.nonces.contains_key(nonce)
    }

    fn evict(&mut self, now_ms: i64) {
        while let Some((at, _)) = self.order.front() {
            let old = now_ms - at > NONCE_TTL_MS;
            if !old && self.order.len() <= NONCE_CAPACITY {
                break;
            }
            // Over capacity, the oldest goes even inside the TTL (a flood can't grow memory).
            if let Some((_, nonce)) = self.order.pop_front() {
                self.nonces.remove(&nonce);
            }
        }
    }
}

/// An accepted command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `attachments` is empty unless the harness advertises `attach` (5.9.5) and the prompt names
    /// ready uploads; then `text` may be empty.
    Prompt {
        text: String,
        client_msg_id: String,
        attachments: Vec<String>,
    },
    Stop,
    Detach,
    /// `before: None` asks for the latest page (6.6.4), a cursor for the older page ending there.
    History {
        before: Option<String>,
        limit: u32,
    },
    /// `name` without the `/`; `args` as sent (null when the command has none).
    Slash {
        name: String,
        args: Option<String>,
    },
    /// At least one of `option` (0-based) and `text` is set.
    Answer {
        question_id: String,
        option: Option<u32>,
        text: Option<String>,
    },
    Attach(Attach),
}

/// One `attach` command, by `phase` (5.9.5).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attach {
    Start {
        upload_id: String,
        name: String,
        mime: String,
        /// At least 1; above [`ATTACH_MAX_SIZE`] it is the op check's `upload_too_large`.
        size: u64,
        sha256: [u8; 32],
    },
    /// `data` decoded. Its length against the upload is the op check's (`bad_chunk`).
    Chunk {
        upload_id: String,
        index: u32,
        data: Vec<u8>,
    },
    Cancel {
        upload_id: String,
    },
}

impl Attach {
    pub fn upload_id(&self) -> &str {
        match self {
            Self::Start { upload_id, .. }
            | Self::Chunk { upload_id, .. }
            | Self::Cancel { upload_id } => upload_id,
        }
    }
}

/// Which rate limit a command counts against (section 10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateClass {
    /// 20/min per session, burst 5.
    Prompt,
    /// `attach` chunks: 300/min per session, burst 20.
    Chunk,
    /// Everything else: 120/min per session (`stop` is never limited below that).
    Other,
}

impl Command {
    pub fn op(&self) -> &'static str {
        match self {
            Self::Prompt { .. } => "prompt",
            Self::Stop => "stop",
            Self::Detach => "detach",
            Self::History { .. } => "history",
            Self::Slash { .. } => "slash",
            Self::Answer { .. } => "answer",
            Self::Attach(_) => "attach",
        }
    }

    pub fn rate_class(&self) -> RateClass {
        match self {
            Self::Prompt { .. } => RateClass::Prompt,
            Self::Attach(Attach::Chunk { .. }) => RateClass::Chunk,
            _ => RateClass::Other,
        }
    }
}

/// A command that passed every check, with who sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedCommand {
    pub device_id: String,
    pub device_name: String,
    pub seq: i64,
    pub command: Command,
}

/// A refused command: the code and what could be parsed for `refused.ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub code: Code,
    pub device_id: Option<String>,
    pub seq: Option<i64>,
    pub op: Option<String>,
    pub last_seq: Option<i64>,
}

impl Refusal {
    fn bare(code: Code) -> Self {
        Self {
            code,
            device_id: None,
            seq: None,
            op: None,
            last_seq: None,
        }
    }
}

/// `body` has exactly these members (section 4: command bodies refuse unknown fields, and a
/// missing member is as invalid as an extra one).
fn exact(body: &Map<String, Value>, members: &[&str]) -> bool {
    body.len() == members.len() && members.iter().all(|m| body.contains_key(*m))
}

/// `^[A-Za-z0-9_-]{1,max}$`: `client_msg_id` (section 2), `upload_id`, `question_id`, cursors.
fn token_ok(s: &str, max: usize) -> bool {
    (1..=max).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn client_msg_id_ok(s: &str) -> bool {
    token_ok(s, 64)
}

/// A history cursor (6.6.2).
pub fn cursor_ok(s: &str) -> bool {
    token_ok(s, CURSOR_MAX_LEN)
}

/// A remote slash command name, without the `/` (5.9.1): `^[a-z][a-z0-9_-]{0,31}$`.
pub fn slash_name_ok(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=32).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-' || *c == b'_')
}

/// An attachment's media type (5.9.5): `^[a-z0-9.+-]+/[a-z0-9.+-]+$`, at most 100 chars.
fn mime_ok(s: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && p.bytes().all(|c| {
                c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'+' | b'-')
            })
    };
    s.len() <= ATTACH_MIME_MAX_CHARS && s.split_once('/').is_some_and(|(a, b)| part(a) && part(b))
}

fn get_str<'a>(body: &'a Map<String, Value>, k: &str) -> Option<&'a str> {
    body.get(k).and_then(Value::as_str)
}

/// A string or null; `Err` for any other type.
fn str_or_null<'a>(body: &'a Map<String, Value>, k: &str) -> Result<Option<&'a str>, ()> {
    match body.get(k) {
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        _ => Err(()),
    }
}

fn parse_prompt(body: &Map<String, Value>, attach: bool) -> Option<Command> {
    let with_list = attach && body.contains_key("attachments");
    let members: &[&str] = if with_list {
        &["text", "client_msg_id", "attachments"]
    } else {
        &["text", "client_msg_id"]
    };
    if !exact(body, members) {
        return None;
    }
    let text = get_str(body, "text")?;
    let client_msg_id = get_str(body, "client_msg_id")?;
    let mut attachments = Vec::new();
    if with_list {
        let list = body.get("attachments")?.as_array()?;
        if list.len() > PROMPT_ATTACHMENTS_MAX {
            return None;
        }
        let mut seen = HashSet::new();
        for id in list {
            let id = id.as_str()?;
            if !token_ok(id, 64) || !seen.insert(id) {
                return None;
            }
            attachments.push(id.to_owned());
        }
    }
    // With an attachment the text may be empty (5.9.5); without one, the rules of 5.1.
    if text.len() > MAX_PROMPT_TEXT_BYTES
        || (attachments.is_empty() && text.trim().is_empty())
        || !client_msg_id_ok(client_msg_id)
    {
        return None;
    }
    Some(Command::Prompt {
        text: text.to_owned(),
        client_msg_id: client_msg_id.to_owned(),
        attachments,
    })
}

fn parse_history(body: &Map<String, Value>) -> Option<Command> {
    if !exact(body, &["before", "limit"]) {
        return None;
    }
    let before = str_or_null(body, "before").ok()?;
    if before.is_some_and(|c| !cursor_ok(c)) {
        return None;
    }
    let limit = body.get("limit")?.as_i64()?;
    if !(1..=i64::from(HISTORY_LIMIT_MAX)).contains(&limit) {
        return None;
    }
    Some(Command::History {
        before: before.map(str::to_owned),
        limit: limit as u32,
    })
}

fn parse_slash(body: &Map<String, Value>) -> Option<Command> {
    if !exact(body, &["name", "args"]) {
        return None;
    }
    let name = get_str(body, "name")?;
    let args = str_or_null(body, "args").ok()?;
    if !slash_name_ok(name) || args.is_some_and(|a| a.len() > SLASH_ARGS_MAX_BYTES) {
        return None;
    }
    Some(Command::Slash {
        name: name.to_owned(),
        args: args.map(str::to_owned),
    })
}

fn parse_answer(body: &Map<String, Value>) -> Option<Command> {
    if !exact(body, &["question_id", "option", "text"]) {
        return None;
    }
    let question_id = get_str(body, "question_id")?;
    let option = match body.get("option")? {
        Value::Null => None,
        v => Some(u32::try_from(v.as_i64()?).ok()?),
    };
    let text = str_or_null(body, "text").ok()?;
    if !token_ok(question_id, 64)
        || text.is_some_and(|t| t.is_empty() || t.len() > ANSWER_TEXT_MAX_BYTES)
        || (option.is_none() && text.is_none())
    {
        return None;
    }
    Some(Command::Answer {
        question_id: question_id.to_owned(),
        option,
        text: text.map(str::to_owned),
    })
}

fn parse_attach(body: &Map<String, Value>) -> Option<Command> {
    let upload_id = get_str(body, "upload_id").filter(|id| token_ok(id, 64))?;
    let attach = match get_str(body, "phase")? {
        "start" => {
            if !exact(
                body,
                &["phase", "upload_id", "name", "mime", "size", "sha256"],
            ) {
                return None;
            }
            let name = get_str(body, "name")?;
            let mime = get_str(body, "mime")?;
            let size = u64::try_from(body.get("size")?.as_i64()?).ok()?;
            let sha = get_str(body, "sha256")?;
            let sha256: [u8; 32] = if sha.len() == 43 {
                crypto::b64u_decode(sha)?.try_into().ok()?
            } else {
                return None;
            };
            if !(1..=ATTACH_NAME_MAX_BYTES).contains(&name.len()) || !mime_ok(mime) || size == 0 {
                return None;
            }
            Attach::Start {
                upload_id: upload_id.to_owned(),
                name: name.to_owned(),
                mime: mime.to_owned(),
                size,
                sha256,
            }
        }
        "chunk" => {
            if !exact(body, &["phase", "upload_id", "index", "data"]) {
                return None;
            }
            let index = u32::try_from(body.get("index")?.as_i64()?).ok()?;
            let data = crypto::b64u_decode(get_str(body, "data")?)?;
            if data.is_empty() {
                return None;
            }
            Attach::Chunk {
                upload_id: upload_id.to_owned(),
                index,
                data,
            }
        }
        "cancel" => {
            if !exact(body, &["phase", "upload_id"]) {
                return None;
            }
            Attach::Cancel {
                upload_id: upload_id.to_owned(),
            }
        }
        _ => return None,
    };
    Some(Command::Attach(attach))
}

/// Step 13: the body against the op's schema. `ops` is what the harness advertises; with
/// `attach` in it, `prompt` also takes `attachments`.
fn parse_body(op: &str, body: &Map<String, Value>, ops: &[&str]) -> Option<Command> {
    match op {
        "prompt" => parse_prompt(body, ops.contains(&"attach")),
        "stop" if body.is_empty() => Some(Command::Stop),
        "detach" if body.is_empty() => Some(Command::Detach),
        "history" => parse_history(body),
        "slash" => parse_slash(body),
        "answer" => parse_answer(body),
        "attach" => parse_attach(body),
        _ => None,
    }
}

/// Section 5.6, steps 1-13, with the M1 allowlist ([`COMMAND_OPS`]): every op added within v1 is
/// `unknown_op` here. See [`check_command_with_ops`].
pub fn check_command(
    text: &[u8],
    ctx: &CommandContext<'_>,
    replay: &mut ReplayState,
) -> Result<VerifiedCommand, Refusal> {
    check_command_with_ops(text, ctx, replay, &COMMAND_OPS)
}

/// Section 5.6, steps 1-13: one refusal code, the first check that fails. `ops` is the allowlist
/// of step 12, the ops this harness advertises in `hello.ops` (a subset of [`V2_COMMAND_OPS`]; an
/// op this module can't parse is refused with `invalid_body`). On success (and on `unknown_op` /
/// `invalid_body`) the nonce and seq are committed to `replay`. Rate limits (step 14) and the
/// op's own state checks (step 15: [`slash_check`], [`attach_size_check`],
/// [`chunk_expected_len`], the caller's uploads, questions and cursors) are the caller's.
pub fn check_command_with_ops(
    text: &[u8],
    ctx: &CommandContext<'_>,
    replay: &mut ReplayState,
    ops: &[&str],
) -> Result<VerifiedCommand, Refusal> {
    if text.len() > MAX_COMMAND_BYTES {
        return Err(Refusal::bare(Code::TooLarge));
    }
    let value = jcs::parse_strict(text).map_err(|_| Refusal::bare(Code::Malformed))?;
    let env = shape(&value).ok_or_else(|| Refusal::bare(Code::Malformed))?;
    let refuse = |code: Code| Refusal {
        code,
        device_id: env.device_id.clone(),
        seq: Some(env.seq),
        op: Some(env.op.clone()),
        last_seq: None,
    };
    if env.v != VERSION {
        return Err(refuse(Code::UnsupportedVersion));
    }
    if env.alg != ALG {
        return Err(refuse(Code::UnsupportedAlg));
    }
    if env.session_id != ctx.session_id {
        return Err(refuse(Code::WrongSession));
    }
    if env.harness_id != ctx.harness_id {
        return Err(refuse(Code::WrongHarness));
    }
    let pin = env
        .device_id
        .as_deref()
        .and_then(|id| ctx.pins.iter().find(|p| p.device_id == id))
        .filter(|p| p.user_id == ctx.user_id)
        .ok_or_else(|| refuse(Code::UnknownDevice))?;
    if pin.pinned_until_ms <= ctx.now_ms {
        return Err(refuse(Code::DeviceExpired));
    }
    let input = signing_input(&value).map_err(|_| refuse(Code::Malformed))?;
    if !crypto::verify(&pin.device_pub, &input, &env.sig) {
        return Err(refuse(Code::BadSignature));
    }
    if (env.ts - ctx.now_ms).abs() > TS_WINDOW_MS {
        return Err(refuse(Code::StaleTs));
    }
    replay.evict(ctx.now_ms);
    if replay.seen(&env.nonce) {
        return Err(refuse(Code::ReplayedNonce));
    }
    let last = replay.last_seq(&pin.device_id);
    if env.seq <= last {
        let mut r = refuse(Code::SeqNotIncreasing);
        r.last_seq = Some(last);
        return Err(r);
    }
    replay.remember_nonce(&env.nonce, ctx.now_ms);
    replay.set_last_seq(&pin.device_id, env.seq);
    if !ops.contains(&env.op.as_str()) {
        return Err(refuse(Code::UnknownOp));
    }
    let command = parse_body(&env.op, &env.body, ops).ok_or_else(|| refuse(Code::InvalidBody))?;
    Ok(VerifiedCommand {
        device_id: pin.device_id.clone(),
        device_name: pin.name.clone(),
        seq: env.seq,
        command,
    })
}

/// Builds and signs envelopes for one session: the harness side of section 6.
#[derive(Debug)]
pub struct EventSigner {
    key: KeyPair,
    session_id: String,
    next_seq: i64,
}

impl EventSigner {
    pub fn new(key: KeyPair, session_id: impl Into<String>) -> Self {
        Self {
            key,
            session_id: session_id.into(),
            next_seq: 1,
        }
    }

    /// A signer whose first event gets `next_seq` (a daemon resuming its session, 12.6).
    pub fn with_next_seq(key: KeyPair, session_id: impl Into<String>, next_seq: i64) -> Self {
        Self {
            key,
            session_id: session_id.into(),
            next_seq: next_seq.max(1),
        }
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn harness_id(&self) -> &str {
        self.key.id()
    }

    /// The seq the next event gets.
    pub fn next_seq(&self) -> i64 {
        self.next_seq
    }

    /// The next event, signed, as compact JSON (the wire form). `body` must be in the profile.
    pub fn sign(
        &mut self,
        op: &str,
        device_id: Option<&str>,
        body: Value,
        now_ms: i64,
    ) -> Result<String, jcs::Malformed> {
        let mut env = json!({
            "v": VERSION,
            "alg": ALG,
            "session_id": self.session_id,
            "harness_id": self.key.id(),
            "device_id": device_id,
            "seq": self.next_seq,
            "ts": now_ms,
            "nonce": crypto::new_nonce(),
            "op": op,
            "body": body,
        });
        let input = signing_input(&env)?;
        let sig = self.key.sign(&input);
        env["sig"] = Value::String(sig);
        self.next_seq += 1;
        Ok(jcs::canonical(&env))
    }

    /// As [`Self::sign`], but an event over `max_bytes` is not returned and takes no seq
    /// (`Ok(None)`), so leaving it out never opens a gap in the seqs (section 6.1).
    pub fn sign_at_most(
        &mut self,
        op: &str,
        device_id: Option<&str>,
        body: Value,
        now_ms: i64,
        max_bytes: usize,
    ) -> Result<Option<String>, jcs::Malformed> {
        let seq = self.next_seq;
        let env = self.sign(op, device_id, body, now_ms)?;
        if env.len() > max_bytes {
            self.next_seq = seq;
            return Ok(None);
        }
        Ok(Some(env))
    }
}

/// `refused.body` (section 6.2).
pub fn refused_body(r: &Refusal) -> Value {
    let reference = match (&r.device_id, r.seq) {
        (Some(d), Some(s)) => json!({"device_id": d, "seq": s}),
        _ => Value::Null,
    };
    json!({
        "ref": reference,
        "op": r.op,
        "code": r.code.as_str(),
        "message": r.code.message(),
        "last_seq": r.last_seq,
    })
}

/// `ack.body` (section 6.2), with `output: null` (only a `slash` ack carries output, 5.9.2).
pub fn ack_body(
    device_id: &str,
    seq: i64,
    op: &str,
    result: &str,
    prompt_id: Option<&str>,
    queue_position: Option<usize>,
) -> Value {
    json!({
        "ref": {"device_id": device_id, "seq": seq},
        "op": op,
        "result": result,
        "prompt_id": prompt_id,
        "queue_position": queue_position,
        "output": Value::Null,
    })
}

/// The `ack` of a `slash` command (5.9.2): `done` with the command's printed text (already
/// redacted; cut here to [`SLASH_OUTPUT_MAX_BYTES`]), or `started` for `compact`.
pub fn slash_ack_body(device_id: &str, seq: i64, result: &str, output: Option<&str>) -> Value {
    let mut body = ack_body(device_id, seq, "slash", result, None, None);
    body["output"] = output.map_or(Value::Null, |o| Value::String(cut_output(o)));
    body
}

/// Cuts `text` to [`SLASH_OUTPUT_MAX_BYTES`] on a UTF-8 boundary, ending in `…` when cut.
pub fn cut_output(text: &str) -> String {
    if text.len() <= SLASH_OUTPUT_MAX_BYTES {
        return text.to_owned();
    }
    let mut end = SLASH_OUTPUT_MAX_BYTES - '…'.len_utf8();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &text[..end])
}

/// The browser's event check (section 5.7), for tests and the vectors: `ok`, `duplicate`,
/// `ignored_unknown_op` or a code.
pub fn check_event_for_test(
    text: &[u8],
    session_id: &str,
    harness_id: &str,
    harness_pub: &[u8],
    last_applied_seq: i64,
) -> &'static str {
    if text.len() > MAX_EVENT_BYTES {
        return "too_large";
    }
    let Ok(value) = jcs::parse_strict(text) else {
        return "malformed";
    };
    let Some(env) = shape(&value) else {
        return "malformed";
    };
    if env.v != VERSION {
        return "unsupported_version";
    }
    if env.alg != ALG {
        return "unsupported_alg";
    }
    if env.session_id != session_id {
        return "wrong_session";
    }
    if env.harness_id != harness_id {
        return "wrong_harness";
    }
    let Ok(input) = signing_input(&value) else {
        return "malformed";
    };
    if !crypto::verify(harness_pub, &input, &env.sig) {
        return "bad_signature";
    }
    if env.seq <= last_applied_seq {
        return "duplicate";
    }
    if !EVENT_OPS.contains(&env.op.as_str()) {
        return "ignored_unknown_op";
    }
    "ok"
}

/// Signs a command as a device would (tests and the mock relay's scripted browser).
#[allow(clippy::too_many_arguments)]
pub fn sign_command(
    device: &KeyPair,
    session_id: &str,
    harness_id: &str,
    seq: i64,
    ts: i64,
    nonce: &str,
    op: &str,
    body: Value,
) -> String {
    let mut env = json!({
        "v": VERSION, "alg": ALG, "session_id": session_id, "harness_id": harness_id,
        "device_id": device.id(), "seq": seq, "ts": ts, "nonce": nonce, "op": op, "body": body,
    });
    let input = signing_input(&env).expect("a command in the profile");
    env["sig"] = Value::String(device.sign(&input));
    jcs::canonical(&env)
}

/// Pins from a JSON list as the vectors write them (`device_pub` base64url).
pub fn pins_from_json(list: &[Value]) -> Vec<DevicePin> {
    list.iter()
        .filter_map(|p| {
            Some(DevicePin {
                device_id: p.get("device_id")?.as_str()?.to_owned(),
                device_pub: crypto::b64u_decode(p.get("device_pub")?.as_str()?)?,
                name: p
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("device")
                    .to_owned(),
                user_id: p.get("user_id")?.as_i64()?,
                pinned_until_ms: p.get("pinned_until_ms")?.as_i64()?,
            })
        })
        .collect()
}

/// For the vectors: replay state from `last_seq` and `seen_nonces`.
pub fn replay_from_json(
    last_seq: &BTreeMap<String, i64>,
    nonces: &[String],
    now_ms: i64,
) -> ReplayState {
    let mut r = ReplayState::default();
    for (d, s) in last_seq {
        r.set_last_seq(d, *s);
    }
    for n in nonces {
        r.remember_nonce(n, now_ms);
    }
    r
}

// ---------------------------------------------------------------------------------------------
// Step 15: the ops' own state checks that need no harness state (5.9.2, 5.9.5).

/// The remote-safe allowlist of 5.9.3. Adding a command to the TUI never makes it remote.
pub const REMOTE_SLASH_COMMANDS: [&str; 13] = [
    "compact",
    "usage",
    "model",
    "ticket",
    "project",
    "workers",
    "questions",
    "plan",
    "amp",
    "mcp",
    "agents",
    "skills",
    "reload",
];

/// The TUI's local-only commands of 5.9.3, for `commands.local_only`. (`?` is local-only too, but
/// it isn't a valid name, 5.9.1, so it is refused as `invalid_body` before it gets here.)
pub const LOCAL_ONLY_SLASH_COMMANDS: [&str; 14] = [
    "connect", "remote", "server", "config", "sessions", "quit", "exit", "q", "open", "worker",
    "close", "help", "abort", "stop",
];

/// The argument forms of 5.9.3 for a `slash` command that passed the body check: `local_only`
/// for a local-only command or form, `unknown_command` for a name off the allowlist,
/// `invalid_args` for a form the table doesn't allow. The caller also refuses a name missing
/// from its own `commands` event (`unknown_command`) and an idle-only command while busy
/// ([`slash_idle_only`], `busy`).
pub fn slash_check(name: &str, args: Option<&str>) -> Result<(), Code> {
    if LOCAL_ONLY_SLASH_COMMANDS.contains(&name) {
        return Err(Code::LocalOnly);
    }
    if !REMOTE_SLASH_COMMANDS.contains(&name) {
        return Err(Code::UnknownCommand);
    }
    let args = args.map(str::trim).filter(|a| !a.is_empty());
    let Some(a) = args else {
        return Ok(());
    };
    if name == "compact" {
        return Ok(());
    }
    if a.len() > SLASH_ARGS_LINE_MAX_BYTES || a.contains(['\n', '\r']) {
        return Err(Code::InvalidArgs);
    }
    let one_word = !a.contains(char::is_whitespace);
    let ok = match name {
        // `model <role> …` writes role models to the config.
        "model" if a == "roles" || (one_word && provider_model(a)) => true,
        "model" => return Err(Code::LocalOnly),
        // Every action form (restart, enable, trust …) is local-only.
        "mcp" => return Err(Code::LocalOnly),
        "ticket" => a == "none" || positive_id(a),
        "project" => positive_id(a),
        "agents" | "skills" => one_word,
        _ => false,
    };
    if ok { Ok(()) } else { Err(Code::InvalidArgs) }
}

fn provider_model(a: &str) -> bool {
    a.split_once('/')
        .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
}

fn positive_id(a: &str) -> bool {
    a.parse::<u64>().is_ok_and(|n| n > 0)
}

/// The commands 5.9.3 marks "idle only": refused with `busy` while a run or a compaction is in
/// progress.
pub fn slash_idle_only(name: &str, args: Option<&str>) -> bool {
    let args = args.map(str::trim).filter(|a| !a.is_empty());
    match name {
        "compact" | "reload" => true,
        "model" => args.is_some_and(|a| a != "roles"),
        _ => false,
    }
}

/// `attach {phase: "start"}`'s size limit, checked at start (5.9.5).
pub fn attach_size_check(size: u64) -> Result<(), Code> {
    if size > ATTACH_MAX_SIZE {
        Err(Code::UploadTooLarge)
    } else {
        Ok(())
    }
}

/// How many bytes chunk `index` of a `size`-byte upload must hold: 40 960, except the last
/// one, which holds the rest. `None` past the last chunk. Anything else is `bad_chunk`.
pub fn chunk_expected_len(size: u64, index: u32) -> Option<usize> {
    let chunk = ATTACH_CHUNK_BYTES as u64;
    let start = u64::from(index).checked_mul(chunk)?;
    if size == 0 || start >= size {
        return None;
    }
    Some((size - start).min(chunk) as usize)
}

// ---------------------------------------------------------------------------------------------
// Event bodies added within v1. Every member is always present (`null` when unset, 6.2); a
// browser ignores members it doesn't know, so the derives don't deny unknown fields.

/// `{device_id, seq}` of the command an event answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRef {
    pub device_id: String,
    pub seq: i64,
}

/// `history_page.body` (6.6.6).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryPage {
    #[serde(rename = "ref")]
    pub reference: CommandRef,
    /// The command's `before`, echoed.
    pub before: Option<String>,
    /// The latest page's own `seq - 1`; `None` on an older page.
    pub through_seq: Option<i64>,
    /// ChatEvent bodies (6.4 shapes), chronological.
    pub events: Vec<Value>,
    /// For the next older page; `None` at the first entry of the file.
    pub cursor: Option<String>,
    pub start_reached: bool,
    pub entries: u64,
    pub truncated: bool,
}

impl HistoryPage {
    /// The body, with `start_reached` set from `cursor` (it is `cursor == null`, sent explicitly).
    pub fn body(&self) -> Value {
        let mut page = self.clone();
        page.start_reached = page.cursor.is_none();
        serde_json::to_value(page).unwrap_or(Value::Null)
    }
}

/// Whether a remote slash command takes an argument (5.9.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlashArgs {
    None,
    Optional,
    Required,
}

/// One row of `commands.commands` (5.9.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommandInfo {
    pub name: String,
    pub usage: String,
    pub summary: String,
    pub args: SlashArgs,
}

/// `commands.body` (5.9.1).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CommandsBody {
    pub commands: Vec<SlashCommandInfo>,
    pub local_only: Vec<String>,
}

impl CommandsBody {
    /// The body within 5.9.1's limits: only names on the remote-safe allowlist in `commands`,
    /// valid names in `local_only`, at most 64 each, `usage` ≤ 80 and `summary` ≤ 120 chars.
    pub fn body(&self) -> Value {
        let cut = |s: &str, n: usize| s.chars().take(n).collect::<String>();
        let commands: Vec<SlashCommandInfo> = self
            .commands
            .iter()
            .filter(|c| REMOTE_SLASH_COMMANDS.contains(&c.name.as_str()))
            .take(COMMANDS_MAX)
            .map(|c| SlashCommandInfo {
                name: c.name.clone(),
                usage: cut(&c.usage, COMMAND_USAGE_MAX_CHARS),
                summary: cut(&c.summary, COMMAND_SUMMARY_MAX_CHARS),
                args: c.args,
            })
            .collect();
        let local_only: Vec<&String> = self
            .local_only
            .iter()
            .filter(|n| slash_name_ok(n))
            .take(COMMANDS_MAX)
            .collect();
        json!({"commands": commands, "local_only": local_only})
    }
}

/// `questions` item kinds (5.9.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionKind {
    TicketQuestion,
    LocalConfirm,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    pub consequence: Option<String>,
}

/// The fixed text of a `local_confirm` item: the detail stays at the laptop (5.9.4).
pub const LOCAL_CONFIRM_TEXT: &str =
    "The agent is asking to change its own setup. Answer at the laptop.";

/// One item of the `questions` ChatEvent (5.9.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionItem {
    pub question_id: String,
    pub kind: QuestionKind,
    pub answerable: bool,
    pub task_id: Option<i64>,
    pub title: Option<String>,
    pub text: String,
    pub options: Vec<QuestionOption>,
    pub recommended: Option<u32>,
    pub asked_at_ms: Option<i64>,
}

impl QuestionItem {
    /// A ticket question from AMP, within the caps: `title` ≤ 200 chars, `text` ≤ 4096 bytes,
    /// ≤ 4 options, `recommended` only when it names one of them.
    pub fn ticket(
        question_id: impl Into<String>,
        task_id: i64,
        title: &str,
        text: &str,
        options: Vec<QuestionOption>,
        recommended: Option<u32>,
        asked_at_ms: Option<i64>,
    ) -> Self {
        let options: Vec<QuestionOption> = options.into_iter().take(QUESTION_OPTIONS_MAX).collect();
        let recommended = recommended.filter(|r| (*r as usize) < options.len());
        Self {
            question_id: question_id.into(),
            kind: QuestionKind::TicketQuestion,
            answerable: true,
            task_id: Some(task_id),
            title: Some(title.chars().take(QUESTION_TITLE_MAX_CHARS).collect()),
            text: cut_bytes(text, QUESTION_TEXT_MAX_BYTES),
            options,
            recommended,
            asked_at_ms,
        }
    }

    /// A self-management confirm waiting at the laptop: not answerable, no detail.
    pub fn local_confirm(question_id: impl Into<String>, asked_at_ms: Option<i64>) -> Self {
        Self {
            question_id: question_id.into(),
            kind: QuestionKind::LocalConfirm,
            answerable: false,
            task_id: None,
            title: None,
            text: LOCAL_CONFIRM_TEXT.into(),
            options: Vec::new(),
            recommended: None,
            asked_at_ms,
        }
    }
}

/// `text` cut to at most `max` bytes on a UTF-8 boundary.
fn cut_bytes(text: &str, max: usize) -> String {
    let mut end = text.len().min(max);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// The `questions` ChatEvent body (5.9.4): a snapshot, `items: []` when nothing is open.
pub fn questions_event(items: &[QuestionItem]) -> Value {
    json!({"type": "questions", "items": items})
}

/// One `user_message.attachments` item (5.9.5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentInfo {
    pub upload_id: String,
    pub name: String,
    pub mime: String,
    pub size: u64,
    pub image: bool,
}

fn notice(level: &str, code: &str, text: String) -> Value {
    json!({"type": "notice", "level": level, "code": code, "text": text})
}

/// `notice {code: "remote_slash"}` (5.9.2): `/<name> <args, first 80 chars> (from <device>)`.
pub fn remote_slash_notice(name: &str, args: Option<&str>, device_name: &str) -> Value {
    let args: String = args.unwrap_or_default().chars().take(80).collect();
    let args = sanitize_for_terminal(&args, 80);
    let shown = if args.trim().is_empty() {
        format!("/{name}")
    } else {
        format!("/{name} {args}")
    };
    let device = sanitize_for_terminal(device_name, 64);
    notice("info", "remote_slash", format!("{shown} (from {device})"))
}

/// `notice {code: "attachment_not_shown"}` (5.9.5).
pub fn attachment_not_shown_notice(name: &str) -> Value {
    let name = sanitize_for_terminal(name, 255);
    notice(
        "info",
        "attachment_not_shown",
        format!("{name}: the model got the file's path, not the image."),
    )
}

/// `notice {level: "warn", code: "device_added"}` (#6308, 7.8.5), emitted after a pin made
/// through AMP approval that this harness's keyboard didn't approve.
pub fn device_added_notice(device_name: &str, device_pub: &[u8]) -> Value {
    let name = sanitize_for_terminal(device_name, 64);
    let fp = crypto::fingerprint_display(device_pub);
    notice(
        "warn",
        "device_added",
        format!(
            "\"{name}\" ({fp}) was approved in AMP. Revoke it in AMP or with /remote devices if \
             this wasn't you."
        ),
    )
}

/// How a device got pinned (`pair_result.via`, #6251).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PairVia {
    Link,
    Amp,
}

/// `pair_result.body` with the additive `via` member (7.8.5). For a device approved in AMP,
/// `pairing_id` is the `request_id` and `tries_left` is null.
pub fn pair_result_body(r: &PairResult, via: PairVia) -> Value {
    let mut body = r.body();
    body["via"] = json!(via);
    body
}

// ---------------------------------------------------------------------------------------------
// Device approval through AMP (#6251, 7.8 and 8.5).

/// Signing-input prefixes of section 3.2.
pub const DEVICE_REQUEST_PREFIX: &[u8] = b"amp-rc/1 device-request\n";
pub const HARNESS_PROOF_PREFIX: &[u8] = b"amp-rc/1 harness\n";
pub const DEVICE_DECISION_PREFIX: &[u8] = b"amp-rc/1 device-decision\n";

/// `prefix` ‖ JCS(`value` without its `sig` member).
pub fn prefixed_signing_input(prefix: &[u8], value: &Value) -> Result<Vec<u8>, jcs::Malformed> {
    let mut v = value.clone();
    if let Value::Object(map) = &mut v {
        map.remove("sig");
    }
    let canonical = jcs::canonical_checked(&v)?;
    let mut out = prefix.to_vec();
    out.extend_from_slice(canonical.as_bytes());
    Ok(out)
}

fn nonce_ok(n: &str) -> bool {
    n.len() == 22 && token_ok(n, 22)
}

/// The device request of 7.8.2: exactly these 10 members.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeviceRequest {
    #[serde(rename = "type")]
    pub kind: String,
    pub v: i64,
    pub request_id: String,
    pub session_id: String,
    pub harness_id: String,
    pub device_id: String,
    pub device_pub: String,
    pub device_name: String,
    pub ts: i64,
    pub nonce: String,
}

const DEVICE_REQUEST_FIELDS: [&str; 10] = [
    "type",
    "v",
    "request_id",
    "session_id",
    "harness_id",
    "device_id",
    "device_pub",
    "device_name",
    "ts",
    "nonce",
];

/// Builds and signs `{request, sig}` as a browser does (tests and the mock relay).
pub fn sign_device_request(
    device: &KeyPair,
    request_id: &str,
    session_id: &str,
    harness_id: &str,
    device_name: &str,
    ts: i64,
    nonce: &str,
) -> Value {
    let request = json!({
        "type": "device_request", "v": 1, "request_id": request_id,
        "session_id": session_id, "harness_id": harness_id,
        "device_id": device.id(), "device_pub": device.public_b64u(),
        "device_name": device_name, "ts": ts, "nonce": nonce,
    });
    let input = prefixed_signing_input(DEVICE_REQUEST_PREFIX, &request)
        .expect("a device request in the profile");
    json!({"request": request, "sig": device.sign(&input)})
}

/// What the harness knows when it checks a device request from amp-api (7.8.5).
#[derive(Debug, Clone)]
pub struct DeviceRequestContext<'a> {
    pub now_ms: i64,
    /// This harness's live remote sessions.
    pub live_session_ids: &'a [&'a str],
    pub harness_id: &'a str,
    /// The harness's own AMP user, and the row's `user_id` from amp-api.
    pub harness_user_id: i64,
    pub row_user_id: i64,
    /// amp-api's `expires_at_ms` for the request.
    pub expires_at_ms: i64,
    /// Whether this harness handled the `request_id` in the last 24 h.
    pub already_handled: bool,
}

/// Section 7.8.5, steps 1-7: the first failing code (a 9.3 code), or the request.
pub fn check_device_request(
    request: &Value,
    sig: &str,
    ctx: &DeviceRequestContext<'_>,
) -> Result<DeviceRequest, Code> {
    let map = request.as_object().ok_or(Code::Malformed)?;
    if jcs::check_profile(request).is_err()
        || map.len() != DEVICE_REQUEST_FIELDS.len()
        || !DEVICE_REQUEST_FIELDS.iter().all(|f| map.contains_key(*f))
    {
        return Err(Code::Malformed);
    }
    let req: DeviceRequest =
        serde_json::from_value(request.clone()).map_err(|_| Code::Malformed)?;
    if req.kind != "device_request" || req.v != 1 {
        return Err(Code::UnsupportedVersion);
    }
    if !ctx.live_session_ids.contains(&req.session_id.as_str()) {
        return Err(Code::WrongSession);
    }
    if req.harness_id != ctx.harness_id {
        return Err(Code::WrongHarness);
    }
    if ctx.row_user_id != ctx.harness_user_id {
        return Err(Code::WrongUser);
    }
    let device_pub = crypto::b64u_decode(&req.device_pub)
        .filter(|raw| crypto::fingerprint(raw) == req.device_id)
        .ok_or(Code::DeviceIdMismatch)?;
    let input =
        prefixed_signing_input(DEVICE_REQUEST_PREFIX, request).map_err(|_| Code::Malformed)?;
    if !crypto::verify(&device_pub, &input, sig) {
        return Err(Code::BadSignature);
    }
    if ctx.already_handled {
        return Err(Code::ReplayedRequest);
    }
    if ctx.expires_at_ms <= ctx.now_ms {
        return Err(Code::RequestExpired);
    }
    Ok(req)
}

/// The keyboard's answer to a device request (8.5.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Approve,
    Deny,
}

const DECISION_FIELDS: [&str; 8] = [
    "v",
    "alg",
    "request_id",
    "harness_id",
    "decision",
    "ts",
    "nonce",
    "sig",
];

/// The body of `POST /harness/v1/device-requests/:id/decision` (#6307): `{"proof": {...}}`
/// signed with the harness key over `"amp-rc/1 device-decision\n"`, with a fresh nonce. Only
/// for an answer typed at the keyboard.
pub fn device_decision_body(
    key: &KeyPair,
    request_id: &str,
    decision: Decision,
    now_ms: i64,
) -> Value {
    let mut proof = json!({
        "v": 1, "alg": ALG, "request_id": request_id, "harness_id": key.id(),
        "decision": decision, "ts": now_ms, "nonce": crypto::new_nonce(),
    });
    let input = prefixed_signing_input(DEVICE_DECISION_PREFIX, &proof)
        .expect("a decision proof in the profile");
    proof["sig"] = Value::String(key.sign(&input));
    json!({ "proof": proof })
}

/// What amp-api knows when it checks a decision proof (for the mock and the tests; amp-api is
/// the real checker).
pub struct DecisionReceiver<'a> {
    pub now_ms: i64,
    /// The path's `:request_id`.
    pub path_request_id: &'a str,
    /// The request's `harness_id`, and that harness's registered key.
    pub request_harness_id: &'a str,
    pub harness_pub: &'a [u8],
    /// Whether the nonce was used for this harness in 120 s (and records it when not).
    pub seen: &'a mut dyn FnMut(&str) -> bool,
}

/// 8.5.3's proof check, in its order up to the state checks: `"ok"` or the first failing code.
/// (`not_found`, the request existing and being the caller's, is the server's.)
pub fn check_device_decision(body: &[u8], rx: DecisionReceiver<'_>) -> &'static str {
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
        || p.len() != DECISION_FIELDS.len()
        || !DECISION_FIELDS.iter().all(|f| p.contains_key(*f))
    {
        return "malformed";
    }
    let int = |k: &str| p.get(k).and_then(Value::as_i64);
    let string = |k: &str| p.get(k).and_then(Value::as_str);
    let (Some(ver), Some(alg), Some(rid), Some(hid), Some(dec), Some(ts), Some(nonce), Some(sig)) = (
        int("v"),
        string("alg"),
        string("request_id"),
        string("harness_id"),
        string("decision"),
        int("ts"),
        string("nonce"),
        string("sig"),
    ) else {
        return "malformed";
    };
    if !nonce_ok(nonce) || !matches!(dec, "approve" | "deny") {
        return "malformed";
    }
    if ver != 1 {
        return "unsupported_version";
    }
    if alg != ALG {
        return "unsupported_alg";
    }
    if rid != rx.path_request_id {
        return "malformed";
    }
    if hid != rx.request_harness_id {
        return "wrong_harness";
    }
    let proof = Value::Object(p.clone());
    let Ok(input) = prefixed_signing_input(DEVICE_DECISION_PREFIX, &proof) else {
        return "malformed";
    };
    if !crypto::verify(rx.harness_pub, &input, sig) {
        return "bad_signature";
    }
    if (ts - rx.now_ms).abs() > TS_WINDOW_MS {
        return "stale_ts";
    }
    if (rx.seen)(nonce) {
        return "replayed_nonce";
    }
    "ok"
}

/// `harness.mode` (12.6, #6251).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HarnessMode {
    Interactive,
    Daemon,
}

/// The body of `PUT /harness/v1/harnesses/:harness_id` (8.5.1): `{"proof": {...}}`, the 11
/// members signed with the harness key over `"amp-rc/1 harness\n"`. `host` and `label` are cut
/// to 64 chars.
pub fn harness_identity_body(
    key: &KeyPair,
    host: &str,
    os: &str,
    label: &str,
    mode: HarnessMode,
    now_ms: i64,
) -> Value {
    let cut = |s: &str| s.chars().take(64).collect::<String>();
    let mut proof = json!({
        "v": 1, "alg": ALG, "harness_id": key.id(), "harness_pub": key.public_b64u(),
        "host": cut(host), "os": os, "label": cut(label), "mode": mode,
        "ts": now_ms, "nonce": crypto::new_nonce(),
    });
    let input = prefixed_signing_input(HARNESS_PROOF_PREFIX, &proof)
        .expect("a harness proof in the profile");
    proof["sig"] = Value::String(key.sign(&input));
    json!({ "proof": proof })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SID: &str = "rs_YIL0d-r7J-AHLPpZ00o2bA";
    const NOW: i64 = 1_792_948_798_500;
    const USER: i64 = 1001;

    struct Rig {
        harness: KeyPair,
        device: KeyPair,
        pins: Vec<DevicePin>,
        replay: ReplayState,
        seq: i64,
    }

    impl Rig {
        fn new() -> Self {
            let device = KeyPair::generate();
            let pins = vec![DevicePin {
                device_id: device.id().to_owned(),
                device_pub: device.public_raw().to_vec(),
                name: "Safari on iPhone".into(),
                user_id: USER,
                pinned_until_ms: NOW + 86_400_000,
            }];
            Self {
                harness: KeyPair::generate(),
                device,
                pins,
                replay: ReplayState::default(),
                seq: 0,
            }
        }

        fn wire(&mut self, op: &str, body: Value) -> String {
            self.seq += 1;
            sign_command(
                &self.device,
                SID,
                self.harness.id(),
                self.seq,
                NOW,
                &crypto::new_nonce(),
                op,
                body,
            )
        }

        fn check(&mut self, op: &str, body: Value, ops: &[&str]) -> Result<Command, Code> {
            let wire = self.wire(op, body);
            self.check_wire(&wire, ops)
        }

        fn check_wire(&mut self, wire: &str, ops: &[&str]) -> Result<Command, Code> {
            let harness_id = self.harness.id().to_owned();
            let ctx = CommandContext {
                now_ms: NOW,
                user_id: USER,
                session_id: SID,
                harness_id: &harness_id,
                pins: &self.pins,
            };
            check_command_with_ops(wire.as_bytes(), &ctx, &mut self.replay, ops)
                .map(|c| c.command)
                .map_err(|r| r.code)
        }

        fn v2(&mut self, op: &str, body: Value) -> Result<Command, Code> {
            self.check(op, body, &V2_COMMAND_OPS)
        }
    }

    fn b64(bytes: &[u8]) -> String {
        crypto::b64u(bytes)
    }

    #[test]
    fn v2_commands_round_trip() {
        let mut r = Rig::new();
        let file = vec![7u8; 100];
        let sha = crypto::sha256(&file);
        let cases: Vec<(&str, Value, Command)> = vec![
            (
                "history",
                json!({"before": null, "limit": 200}),
                Command::History {
                    before: None,
                    limit: 200,
                },
            ),
            (
                "history",
                json!({"before": "e_412", "limit": 500}),
                Command::History {
                    before: Some("e_412".into()),
                    limit: 500,
                },
            ),
            (
                "slash",
                json!({"name": "compact", "args": "keep the API notes\nand the plan"}),
                Command::Slash {
                    name: "compact".into(),
                    args: Some("keep the API notes\nand the plan".into()),
                },
            ),
            (
                "slash",
                json!({"name": "usage", "args": null}),
                Command::Slash {
                    name: "usage".into(),
                    args: None,
                },
            ),
            (
                "answer",
                json!({"question_id": "tq_6249", "option": 1, "text": null}),
                Command::Answer {
                    question_id: "tq_6249".into(),
                    option: Some(1),
                    text: None,
                },
            ),
            (
                "answer",
                json!({"question_id": "tq_6249", "option": null, "text": "use Stripe"}),
                Command::Answer {
                    question_id: "tq_6249".into(),
                    option: None,
                    text: Some("use Stripe".into()),
                },
            ),
            (
                "attach",
                json!({"phase": "start", "upload_id": "u-1", "name": "shot.png",
                       "mime": "image/png", "size": 100, "sha256": b64(&sha)}),
                Command::Attach(Attach::Start {
                    upload_id: "u-1".into(),
                    name: "shot.png".into(),
                    mime: "image/png".into(),
                    size: 100,
                    sha256: sha,
                }),
            ),
            (
                "attach",
                json!({"phase": "chunk", "upload_id": "u-1", "index": 0, "data": b64(&file)}),
                Command::Attach(Attach::Chunk {
                    upload_id: "u-1".into(),
                    index: 0,
                    data: file.clone(),
                }),
            ),
            (
                "attach",
                json!({"phase": "cancel", "upload_id": "u-1"}),
                Command::Attach(Attach::Cancel {
                    upload_id: "u-1".into(),
                }),
            ),
            (
                "prompt",
                json!({"text": "", "client_msg_id": "m-1", "attachments": ["u-1", "u-2"]}),
                Command::Prompt {
                    text: String::new(),
                    client_msg_id: "m-1".into(),
                    attachments: vec!["u-1".into(), "u-2".into()],
                },
            ),
            (
                "prompt",
                json!({"text": "hi", "client_msg_id": "m-2"}),
                Command::Prompt {
                    text: "hi".into(),
                    client_msg_id: "m-2".into(),
                    attachments: vec![],
                },
            ),
        ];
        for (op, body, want) in cases {
            let got = r.v2(op, body.clone());
            assert_eq!(got.as_ref(), Ok(&want), "{op} {body}");
            assert_eq!(want.op(), op);
            // The M1 allowlist (what link.rs uses today) refuses every v1 addition.
            let m1 = r.check(op, body.clone(), &COMMAND_OPS);
            if op == "prompt" && body.get("attachments").is_none() {
                assert!(m1.is_ok());
            } else if op == "prompt" {
                assert_eq!(
                    m1,
                    Err(Code::InvalidBody),
                    "attachments need `attach` advertised"
                );
            } else {
                assert_eq!(m1, Err(Code::UnknownOp), "{op}");
            }
        }
        assert_eq!(
            Command::Attach(Attach::Chunk {
                upload_id: "u".into(),
                index: 0,
                data: vec![1]
            })
            .rate_class(),
            RateClass::Chunk
        );
        assert_eq!(Command::Stop.rate_class(), RateClass::Other);
    }

    #[test]
    fn only_advertised_ops_pass() {
        let mut r = Rig::new();
        let ops = ["prompt", "stop", "detach", "history"];
        assert!(
            r.check("history", json!({"before": null, "limit": 1}), &ops)
                .is_ok()
        );
        assert_eq!(
            r.check("slash", json!({"name": "usage", "args": null}), &ops),
            Err(Code::UnknownOp)
        );
        // Reserved names stay refused (5.1).
        for op in ["stop_worker", "set_model", "cancel_queued", "approve_tool"] {
            assert_eq!(r.v2(op, json!({})), Err(Code::UnknownOp), "{op}");
        }
    }

    #[test]
    fn v2_invalid_bodies() {
        let mut r = Rig::new();
        let sha = b64(&[0u8; 32]);
        let long_cursor = "c".repeat(CURSOR_MAX_LEN + 1);
        let cases: Vec<(&str, Value)> = vec![
            ("history", json!({"limit": 10})),
            ("history", json!({"before": null})),
            ("history", json!({"before": null, "limit": 0})),
            ("history", json!({"before": null, "limit": 501})),
            ("history", json!({"before": "bad cursor", "limit": 1})),
            ("history", json!({"before": long_cursor, "limit": 1})),
            ("history", json!({"before": null, "limit": 1, "x": 1})),
            ("slash", json!({"name": "compact"})),
            ("slash", json!({"name": "/compact", "args": null})),
            ("slash", json!({"name": "Compact", "args": null})),
            ("slash", json!({"name": "?", "args": null})),
            ("slash", json!({"name": "a".repeat(33), "args": null})),
            (
                "slash",
                json!({"name": "compact", "args": "x".repeat(SLASH_ARGS_MAX_BYTES + 1)}),
            ),
            ("slash", json!({"name": "usage", "args": 3})),
            (
                "answer",
                json!({"question_id": "q1", "option": null, "text": null}),
            ),
            (
                "answer",
                json!({"question_id": "q1", "option": -1, "text": null}),
            ),
            (
                "answer",
                json!({"question_id": "q1", "option": null, "text": ""}),
            ),
            (
                "answer",
                json!({"question_id": "q1", "option": null, "text": "x".repeat(ANSWER_TEXT_MAX_BYTES + 1)}),
            ),
            (
                "answer",
                json!({"question_id": "q 1", "option": 0, "text": null}),
            ),
            ("answer", json!({"question_id": "q1", "option": 0})),
            ("attach", json!({"phase": "begin", "upload_id": "u"})),
            ("attach", json!({"phase": "cancel", "upload_id": "u!"})),
            (
                "attach",
                json!({"phase": "cancel", "upload_id": "u", "index": 0}),
            ),
            (
                "attach",
                json!({"phase": "start", "upload_id": "u", "name": "", "mime": "text/plain", "size": 1, "sha256": sha}),
            ),
            (
                "attach",
                json!({"phase": "start", "upload_id": "u", "name": "n".repeat(256), "mime": "text/plain", "size": 1, "sha256": sha}),
            ),
            (
                "attach",
                json!({"phase": "start", "upload_id": "u", "name": "a", "mime": "Text/Plain", "size": 1, "sha256": sha}),
            ),
            (
                "attach",
                json!({"phase": "start", "upload_id": "u", "name": "a", "mime": "textplain", "size": 1, "sha256": sha}),
            ),
            (
                "attach",
                json!({"phase": "start", "upload_id": "u", "name": "a", "mime": "text/plain", "size": 0, "sha256": sha}),
            ),
            (
                "attach",
                json!({"phase": "start", "upload_id": "u", "name": "a", "mime": "text/plain", "size": 1, "sha256": b64(&[0u8; 31])}),
            ),
            (
                "attach",
                json!({"phase": "chunk", "upload_id": "u", "index": -1, "data": "AA"}),
            ),
            (
                "attach",
                json!({"phase": "chunk", "upload_id": "u", "index": 0, "data": ""}),
            ),
            (
                "attach",
                json!({"phase": "chunk", "upload_id": "u", "index": 0, "data": "!!"}),
            ),
            (
                "prompt",
                json!({"text": " ", "client_msg_id": "m", "attachments": []}),
            ),
            (
                "prompt",
                json!({"text": "", "client_msg_id": "m", "attachments": ["a", "b", "c", "d", "e"]}),
            ),
            (
                "prompt",
                json!({"text": "", "client_msg_id": "m", "attachments": ["a", "a"]}),
            ),
            (
                "prompt",
                json!({"text": "", "client_msg_id": "m", "attachments": null}),
            ),
            (
                "prompt",
                json!({"text": "", "client_msg_id": "m", "attachments": ["bad id"]}),
            ),
        ];
        for (op, body) in cases {
            assert_eq!(
                r.v2(op, body.clone()),
                Err(Code::InvalidBody),
                "{op} {body}"
            );
        }
        // Without `attach` advertised, the member itself is unknown.
        let ops = ["prompt", "stop", "detach"];
        assert_eq!(
            r.check(
                "prompt",
                json!({"text": "hi", "client_msg_id": "m", "attachments": []}),
                &ops
            ),
            Err(Code::InvalidBody)
        );
    }

    #[test]
    fn size_limits() {
        let mut r = Rig::new();
        // A full 40 KiB chunk fits the 64 KiB command envelope (5.9.5).
        let data = vec![0xA5u8; ATTACH_CHUNK_BYTES];
        let wire = r.wire(
            "attach",
            json!({"phase": "chunk", "upload_id": "u".repeat(64), "index": 255, "data": b64(&data)}),
        );
        assert!(wire.len() <= MAX_COMMAND_BYTES, "{}", wire.len());
        assert!(matches!(
            r.check_wire(&wire, &V2_COMMAND_OPS),
            Ok(Command::Attach(Attach::Chunk { ref data, .. })) if data.len() == ATTACH_CHUNK_BYTES
        ));
        // Past 64 KiB the envelope is refused before anything else.
        let big = vec![0u8; ATTACH_CHUNK_BYTES * 2];
        let wire = r.wire(
            "attach",
            json!({"phase": "chunk", "upload_id": "u", "index": 0, "data": b64(&big)}),
        );
        assert_eq!(r.check_wire(&wire, &V2_COMMAND_OPS), Err(Code::TooLarge));
        // Bounds that are exactly at the limit pass.
        assert!(
            r.v2(
                "slash",
                json!({"name": "compact", "args": "x".repeat(SLASH_ARGS_MAX_BYTES)})
            )
            .is_ok()
        );
        assert!(r.v2("answer", json!({"question_id": "q".repeat(64), "option": null, "text": "x".repeat(ANSWER_TEXT_MAX_BYTES)})).is_ok());
        assert!(
            r.v2(
                "history",
                json!({"before": "c".repeat(CURSOR_MAX_LEN), "limit": 1})
            )
            .is_ok()
        );
        assert!(r.v2("attach", json!({"phase": "start", "upload_id": "u", "name": "n".repeat(255), "mime": "application/vnd.ms-excel+xml", "size": ATTACH_MAX_SIZE + 1, "sha256": b64(&[1u8; 32])})).is_ok(), "the size limit is step 15's");
        assert!(
            r.v2(
                "prompt",
                json!({"text": "", "client_msg_id": "m", "attachments": ["a", "b", "c", "d"]})
            )
            .is_ok()
        );
    }

    #[test]
    fn step_15_helpers() {
        let ok: [(&str, Option<&str>); 14] = [
            ("compact", None),
            ("compact", Some("keep\nthis")),
            ("usage", Some("  ")),
            ("model", None),
            ("model", Some("roles")),
            ("model", Some("anthropic/claude-opus-5-5")),
            ("ticket", None),
            ("ticket", Some("6249")),
            ("ticket", Some("none")),
            ("project", Some("2")),
            ("agents", Some("amp-worker-backend")),
            ("skills", None),
            ("mcp", None),
            ("reload", None),
        ];
        for (n, a) in ok {
            assert_eq!(slash_check(n, a), Ok(()), "{n} {a:?}");
        }
        let refused: [(&str, Option<&str>, Code); 13] = [
            ("connect", None, Code::LocalOnly),
            ("remote", Some("pair"), Code::LocalOnly),
            ("stop", None, Code::LocalOnly),
            ("help", None, Code::LocalOnly),
            ("mcp", Some("restart github"), Code::LocalOnly),
            ("model", Some("planner anthropic/x"), Code::LocalOnly),
            ("frobnicate", None, Code::UnknownCommand),
            ("usage", Some("now"), Code::InvalidArgs),
            ("ticket", Some("abc"), Code::InvalidArgs),
            ("project", Some("0"), Code::InvalidArgs),
            ("agents", Some("two words"), Code::InvalidArgs),
            ("ticket", Some("1\n2"), Code::InvalidArgs),
            (
                "skills",
                Some(&"s".repeat(SLASH_ARGS_LINE_MAX_BYTES + 1)),
                Code::InvalidArgs,
            ),
        ];
        for (n, a, code) in refused {
            assert_eq!(slash_check(n, a), Err(code), "{n} {a:?}");
        }
        assert!(slash_idle_only("compact", None));
        assert!(slash_idle_only("reload", None));
        assert!(slash_idle_only("model", Some("openai/gpt-5")));
        assert!(!slash_idle_only("model", Some("roles")));
        assert!(!slash_idle_only("model", None));
        assert!(!slash_idle_only("usage", None));

        assert_eq!(attach_size_check(ATTACH_MAX_SIZE), Ok(()));
        assert_eq!(
            attach_size_check(ATTACH_MAX_SIZE + 1),
            Err(Code::UploadTooLarge)
        );
        // 10 MiB is 256 full chunks; a 100 001-byte file is two full chunks and 18 081 bytes.
        assert_eq!(
            chunk_expected_len(ATTACH_MAX_SIZE, 255),
            Some(ATTACH_CHUNK_BYTES)
        );
        assert_eq!(chunk_expected_len(ATTACH_MAX_SIZE, 256), None);
        assert_eq!(chunk_expected_len(100_001, 1), Some(ATTACH_CHUNK_BYTES));
        assert_eq!(chunk_expected_len(100_001, 2), Some(18_081));
        assert_eq!(chunk_expected_len(100_001, 3), None);
        assert_eq!(chunk_expected_len(1, 0), Some(1));
        assert_eq!(chunk_expected_len(0, 0), None);
    }

    #[test]
    fn new_codes_are_named_per_9_2_and_9_3() {
        let codes = [
            (Code::BadCursor, "bad_cursor"),
            (Code::HistoryUnavailable, "history_unavailable"),
            (Code::UnknownCommand, "unknown_command"),
            (Code::LocalOnly, "local_only"),
            (Code::InvalidArgs, "invalid_args"),
            (Code::Busy, "busy"),
            (Code::UnknownQuestion, "unknown_question"),
            (Code::AnswerFailed, "answer_failed"),
            (Code::UploadTooLarge, "upload_too_large"),
            (Code::UploadQuota, "upload_quota"),
            (Code::UnknownUpload, "unknown_upload"),
            (Code::BadChunk, "bad_chunk"),
            (Code::UploadMismatch, "upload_mismatch"),
            (Code::ReplayedRequest, "replayed_request"),
            (Code::RequestExpired, "request_expired"),
            (Code::AmpApprovalDisabled, "amp_approval_disabled"),
        ];
        for (c, s) in codes {
            assert_eq!(c.as_str(), s);
            assert!(!c.message().is_empty() && c.message().len() <= 200);
        }
    }

    #[test]
    fn ack_output() {
        let ack = ack_body("d", 5, "stop", "done", None, None);
        assert_eq!(ack["output"], Value::Null, "every ack carries output (6.2)");
        let ack = slash_ack_body("d", 6, "done", Some("tokens: 12k"));
        assert_eq!(ack["op"], "slash");
        assert_eq!(ack["output"], "tokens: 12k");
        assert_eq!(
            slash_ack_body("d", 7, "started", None)["output"],
            Value::Null
        );
        // Cut on a UTF-8 boundary, ending in an ellipsis, within 16 KiB.
        let long = "é".repeat(SLASH_OUTPUT_MAX_BYTES);
        let cut = cut_output(&long);
        assert!(cut.len() <= SLASH_OUTPUT_MAX_BYTES && cut.ends_with('…'));
        let exact = "a".repeat(SLASH_OUTPUT_MAX_BYTES);
        assert_eq!(cut_output(&exact), exact);
    }

    fn browser_check(h: &KeyPair, wire: &str) -> &'static str {
        check_event_for_test(wire.as_bytes(), SID, h.id(), h.public_raw(), 0)
    }

    #[test]
    fn history_page_round_trip_and_size() {
        let h = KeyPair::generate();
        let page = HistoryPage {
            reference: CommandRef {
                device_id: "dev".into(),
                seq: 9,
            },
            before: None,
            through_seq: Some(41),
            events: vec![
                json!({"type": "notice", "level": "info", "code": "history_truncated",
                                "text": "This message is too long to show here; the full text is on the laptop."}),
            ],
            cursor: Some("e_3".into()),
            start_reached: true, // overridden: start_reached is `cursor == null`
            entries: 3,
            truncated: true,
        };
        let body = page.body();
        assert_eq!(body["start_reached"], false);
        assert_eq!(body["ref"], json!({"device_id": "dev", "seq": 9}));
        assert_eq!(
            body["before"],
            Value::Null,
            "null members are present, never omitted"
        );
        let back: HistoryPage = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(back.cursor.as_deref(), Some("e_3"));
        assert_eq!(back.through_seq, Some(41));

        let mut signer = EventSigner::new(h.clone(), SID);
        let wire = signer
            .sign_at_most(
                "history_page",
                Some("dev"),
                body,
                NOW,
                MAX_HISTORY_PAGE_BYTES,
            )
            .unwrap()
            .expect("a small page fits");
        assert_eq!(
            browser_check(&h, &wire),
            "ok",
            "history_page is a known event op"
        );
        // A page over 512 KiB isn't returned and takes no seq.
        let next = signer.next_seq();
        let mut big = page.clone();
        big.events = vec![
            json!({"type": "text_delta", "message_id": "hm_1", "delta": "x".repeat(MAX_HISTORY_PAGE_BYTES)}),
        ];
        let none = signer
            .sign_at_most(
                "history_page",
                Some("dev"),
                big.body(),
                NOW,
                MAX_HISTORY_PAGE_BYTES,
            )
            .unwrap();
        assert!(none.is_none());
        assert_eq!(signer.next_seq(), next);
    }

    #[test]
    fn commands_event_caps() {
        let row = |name: &str| SlashCommandInfo {
            name: name.into(),
            usage: format!("/{name} {}", "u".repeat(200)),
            summary: "s".repeat(500),
            args: SlashArgs::Optional,
        };
        let mut commands: Vec<SlashCommandInfo> =
            vec![row("compact"), row("connect"), row("usage")];
        commands.extend((0..100).map(|_| row("model")));
        let body = CommandsBody {
            commands,
            local_only: LOCAL_ONLY_SLASH_COMMANDS
                .iter()
                .map(|s| (*s).to_owned())
                .chain(std::iter::once("?".to_owned()))
                .chain((0..100).map(|i| format!("x{i}")))
                .collect(),
        }
        .body();
        let cmds = body["commands"].as_array().unwrap();
        assert_eq!(cmds.len(), COMMANDS_MAX);
        assert_eq!(cmds[0]["name"], "compact");
        assert_eq!(cmds[0]["args"], "optional");
        assert_ne!(
            cmds[1]["name"], "connect",
            "a local-only command is never offered"
        );
        assert_eq!(
            cmds[0]["usage"].as_str().unwrap().chars().count(),
            COMMAND_USAGE_MAX_CHARS
        );
        assert_eq!(
            cmds[0]["summary"].as_str().unwrap().chars().count(),
            COMMAND_SUMMARY_MAX_CHARS
        );
        let local = body["local_only"].as_array().unwrap();
        assert_eq!(local.len(), COMMANDS_MAX);
        assert!(!local.contains(&json!("?")));
        let back: CommandsBody = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(back.commands.len(), COMMANDS_MAX);

        let h = KeyPair::generate();
        let mut signer = EventSigner::new(h.clone(), SID);
        let wire = signer.sign("commands", None, body, NOW).unwrap();
        assert_eq!(browser_check(&h, &wire), "ok");
        assert!(wire.len() < MAX_EVENT_BYTES);
    }

    #[test]
    fn questions_event_and_notices() {
        let opts = (0..6)
            .map(|i| QuestionOption {
                label: format!("o{i}"),
                consequence: None,
            })
            .collect();
        let t = QuestionItem::ticket(
            "tq_6249",
            6249,
            &"t".repeat(300),
            &"é".repeat(3000),
            opts,
            Some(5),
            Some(NOW),
        );
        assert_eq!(t.options.len(), QUESTION_OPTIONS_MAX);
        assert_eq!(
            t.recommended, None,
            "a recommendation must name a kept option"
        );
        assert_eq!(
            t.title.as_ref().unwrap().chars().count(),
            QUESTION_TITLE_MAX_CHARS
        );
        assert!(t.text.len() <= QUESTION_TEXT_MAX_BYTES);
        let c = QuestionItem::local_confirm("lc_1", None);
        assert!(!c.answerable && c.options.is_empty() && c.text == LOCAL_CONFIRM_TEXT);
        let ev = questions_event(&[t.clone(), c]);
        assert_eq!(ev["type"], "questions");
        assert_eq!(ev["items"][0]["kind"], "ticket_question");
        assert_eq!(ev["items"][1]["kind"], "local_confirm");
        assert_eq!(ev["items"][1]["task_id"], Value::Null);
        assert_eq!(ev["items"][0]["options"][0]["consequence"], Value::Null);
        let back: QuestionItem = serde_json::from_value(ev["items"][0].clone()).unwrap();
        assert_eq!(back, t);
        assert_eq!(questions_event(&[])["items"], json!([]));

        let a = AttachmentInfo {
            upload_id: "u".into(),
            name: "a.png".into(),
            mime: "image/png".into(),
            size: 3,
            image: true,
        };
        assert_eq!(serde_json::to_value(&a).unwrap()["image"], true);

        let device = KeyPair::generate();
        let n = device_added_notice("Safari\u{1b}[31m on iPhone", device.public_raw());
        assert_eq!(n["level"], "warn");
        assert_eq!(n["code"], "device_added");
        let text = n["text"].as_str().unwrap();
        assert!(text.contains(&device.display_fingerprint()));
        assert!(text.ends_with(
            "was approved in AMP. Revoke it in AMP or with /remote devices if this wasn't you."
        ));
        assert!(!text.contains('\u{1b}'), "the name is sanitised");
        let s = remote_slash_notice("compact", Some(&"x".repeat(200)), "Pixel");
        assert_eq!(s["code"], "remote_slash");
        assert!(s["text"].as_str().unwrap().ends_with(" (from Pixel)"));
        assert_eq!(
            remote_slash_notice("usage", None, "Pixel")["text"],
            "/usage (from Pixel)"
        );
        assert_eq!(
            attachment_not_shown_notice("a.png")["code"],
            "attachment_not_shown"
        );

        let h = KeyPair::generate();
        let mut signer = EventSigner::new(h.clone(), SID);
        let wire = signer.sign("chat_event", None, n, NOW).unwrap();
        assert_eq!(browser_check(&h, &wire), "ok");
    }

    #[test]
    fn pair_result_via() {
        let r = PairResult {
            pairing_id: "req".into(),
            device_id: Some("d".into()),
            result: "accepted",
            code: None,
            tries_left: None,
            pinned_until_ms: Some(NOW),
        };
        let b = pair_result_body(&r, PairVia::Amp);
        assert_eq!(b["via"], "amp");
        assert_eq!(b["tries_left"], Value::Null);
        assert_eq!(pair_result_body(&r, PairVia::Link)["via"], "link");
    }

    fn device_ctx<'a>(harness_id: &'a str, sessions: &'a [&'a str]) -> DeviceRequestContext<'a> {
        DeviceRequestContext {
            now_ms: NOW,
            live_session_ids: sessions,
            harness_id,
            harness_user_id: USER,
            row_user_id: USER,
            expires_at_ms: NOW + 600_000,
            already_handled: false,
        }
    }

    #[test]
    fn device_request_check_in_order() {
        let h = KeyPair::generate();
        let d = KeyPair::generate();
        let sessions = [SID];
        let signed = sign_device_request(
            &d,
            "req-1",
            SID,
            h.id(),
            "Safari on iPhone",
            NOW,
            "n".repeat(22).as_str(),
        );
        let req = &signed["request"];
        let sig = signed["sig"].as_str().unwrap();
        let ctx = device_ctx(h.id(), &sessions);
        let ok = check_device_request(req, sig, &ctx).unwrap();
        assert_eq!(ok.device_id, d.id());
        // The signing input is the 3.2 prefix and JCS of the request.
        let input = prefixed_signing_input(DEVICE_REQUEST_PREFIX, req).unwrap();
        assert!(input.starts_with(b"amp-rc/1 device-request\n{\"device_id\""));

        let with = |k: &str, v: Value| {
            let mut r = req.clone();
            r[k] = v;
            r
        };
        let mut extra = req.clone();
        extra["x"] = json!(1);
        let mut missing = req.clone();
        missing.as_object_mut().unwrap().remove("nonce");
        let other = KeyPair::generate();
        let cases: Vec<(Value, DeviceRequestContext<'_>, Code)> = vec![
            (extra, ctx.clone(), Code::Malformed),
            (missing, ctx.clone(), Code::Malformed),
            (with("ts", json!("now")), ctx.clone(), Code::Malformed),
            (
                with("type", json!("pair_request")),
                ctx.clone(),
                Code::UnsupportedVersion,
            ),
            (with("v", json!(2)), ctx.clone(), Code::UnsupportedVersion),
            (
                with("session_id", json!("rs_other")),
                ctx.clone(),
                Code::WrongSession,
            ),
            (
                with("harness_id", json!(other.id())),
                ctx.clone(),
                Code::WrongHarness,
            ),
            (
                req.clone(),
                DeviceRequestContext {
                    row_user_id: 7,
                    ..ctx.clone()
                },
                Code::WrongUser,
            ),
            (
                with("device_id", json!(other.id())),
                ctx.clone(),
                Code::DeviceIdMismatch,
            ),
            (
                with("device_name", json!("Evil")),
                ctx.clone(),
                Code::BadSignature,
            ),
            (
                req.clone(),
                DeviceRequestContext {
                    already_handled: true,
                    ..ctx.clone()
                },
                Code::ReplayedRequest,
            ),
            (
                req.clone(),
                DeviceRequestContext {
                    expires_at_ms: NOW,
                    ..ctx.clone()
                },
                Code::RequestExpired,
            ),
        ];
        for (r, c, want) in cases {
            assert_eq!(check_device_request(&r, sig, &c).err(), Some(want), "{r}");
        }
        // A swapped key with a matching id is still caught by the signature.
        let swapped = with("device_pub", json!(other.public_b64u()));
        let swapped = {
            let mut s = swapped;
            s["device_id"] = json!(other.id());
            s
        };
        assert_eq!(
            check_device_request(&swapped, sig, &ctx).err(),
            Some(Code::BadSignature)
        );
    }

    fn decide(
        h: &KeyPair,
        body: &str,
        path: &str,
        used: &mut Vec<String>,
        now: i64,
    ) -> &'static str {
        check_device_decision(
            body.as_bytes(),
            DecisionReceiver {
                now_ms: now,
                path_request_id: path,
                request_harness_id: h.id(),
                harness_pub: h.public_raw(),
                seen: &mut |n: &str| {
                    let hit = used.iter().any(|u| u == n);
                    used.push(n.to_owned());
                    hit
                },
            },
        )
    }

    #[test]
    fn device_decision_proof() {
        let h = KeyPair::generate();
        let mut used = Vec::new();
        for d in [Decision::Approve, Decision::Deny] {
            let body = device_decision_body(&h, "req-1", d, NOW);
            let proof = &body["proof"];
            assert_eq!(proof.as_object().unwrap().len(), 8);
            assert_eq!(proof["decision"], json!(d));
            let input = prefixed_signing_input(DEVICE_DECISION_PREFIX, proof).unwrap();
            assert!(input.starts_with(b"amp-rc/1 device-decision\n{\"alg\":\"ES256\""));
            assert!(crypto::verify(
                h.public_raw(),
                &input,
                proof["sig"].as_str().unwrap()
            ));
            let text = body.to_string();
            assert_eq!(decide(&h, &text, "req-1", &mut used, NOW), "ok");
            assert_eq!(decide(&h, &text, "req-1", &mut used, NOW), "replayed_nonce");
        }
        let body = device_decision_body(&h, "req-1", Decision::Approve, NOW);
        let edit = |k: &str, v: Value| {
            let mut b = body.clone();
            b["proof"][k] = v;
            b.to_string()
        };
        let mut extra = body.clone();
        extra["other"] = json!(1);
        let other = KeyPair::generate();
        let foreign = device_decision_body(&other, "req-1", Decision::Approve, NOW)
            .to_string()
            .replace(other.id(), h.id());
        let cases = [
            (extra.to_string(), "req-1", NOW, "malformed"),
            (edit("decision", json!("maybe")), "req-1", NOW, "malformed"),
            (edit("nonce", json!("short")), "req-1", NOW, "malformed"),
            (edit("v", json!(2)), "req-1", NOW, "unsupported_version"),
            (edit("alg", json!("EdDSA")), "req-1", NOW, "unsupported_alg"),
            (body.to_string(), "req-2", NOW, "malformed"),
            (
                edit("harness_id", json!(other.id())),
                "req-1",
                NOW,
                "wrong_harness",
            ),
            (foreign, "req-1", NOW, "bad_signature"),
            (
                edit("decision", json!("deny")),
                "req-1",
                NOW,
                "bad_signature",
            ),
            (
                body.to_string(),
                "req-1",
                NOW + TS_WINDOW_MS + 1,
                "stale_ts",
            ),
        ];
        for (text, path, now, want) in cases {
            assert_eq!(
                decide(&h, &text, path, &mut Vec::new(), now),
                want,
                "{text}"
            );
        }
    }

    #[test]
    fn harness_identity_proof() {
        let h = KeyPair::generate();
        let body = harness_identity_body(
            &h,
            &"h".repeat(100),
            "linux",
            "homelab",
            HarnessMode::Daemon,
            NOW,
        );
        let proof = &body["proof"];
        assert_eq!(proof.as_object().unwrap().len(), 11);
        assert_eq!(proof["mode"], "daemon");
        assert_eq!(proof["host"].as_str().unwrap().chars().count(), 64);
        assert_eq!(
            crypto::fingerprint(
                &crypto::b64u_decode(proof["harness_pub"].as_str().unwrap()).unwrap()
            ),
            h.id()
        );
        let input = prefixed_signing_input(HARNESS_PROOF_PREFIX, proof).unwrap();
        assert!(input.starts_with(b"amp-rc/1 harness\n"));
        assert!(crypto::verify(
            h.public_raw(),
            &input,
            proof["sig"].as_str().unwrap()
        ));
        // The three new domains never verify as each other or as an envelope.
        let as_decision = prefixed_signing_input(DEVICE_DECISION_PREFIX, proof).unwrap();
        assert!(!crypto::verify(
            h.public_raw(),
            &as_decision,
            proof["sig"].as_str().unwrap()
        ));
    }

    /// The shared vectors (v2/testdata/remote-control, section 16): advertising the v1 additions
    /// changes no verdict of the M1 command vectors, and the event check knows the new ops.
    #[test]
    fn shared_vectors_under_the_v2_allowlist() {
        let file: Value = serde_json::from_str(include_str!(
            "../../../../../testdata/remote-control/commands.json"
        ))
        .unwrap();
        let vectors = file["vectors"].as_array().unwrap();
        assert!(vectors.len() >= 30);
        for v in vectors {
            let rx = &v["receiver"];
            let now = rx["now_ms"].as_i64().unwrap();
            let pins = pins_from_json(rx["pinned_devices"].as_array().unwrap());
            let last: BTreeMap<String, i64> =
                serde_json::from_value(rx["last_seq"].clone()).unwrap();
            let nonces: Vec<String> = serde_json::from_value(rx["seen_nonces"].clone()).unwrap();
            let ctx = CommandContext {
                now_ms: now,
                user_id: rx["user_id"].as_i64().unwrap(),
                session_id: rx["session_id"].as_str().unwrap(),
                harness_id: rx["harness_id"].as_str().unwrap(),
                pins: &pins,
            };
            let wire = v["wire"].as_str().unwrap().as_bytes();
            let verdict = |ops: &[&str]| {
                let mut replay = replay_from_json(&last, &nonces, now);
                match check_command_with_ops(wire, &ctx, &mut replay, ops) {
                    Ok(_) => "ok".to_owned(),
                    Err(r) => r.code.as_str().to_owned(),
                }
            };
            let want = v["expect"].as_str().unwrap();
            assert_eq!(verdict(&COMMAND_OPS), want, "vector {}", v["name"]);
            assert_eq!(
                verdict(&V2_COMMAND_OPS),
                want,
                "vector {} (v2 ops)",
                v["name"]
            );
        }
        let events: Value = serde_json::from_str(include_str!(
            "../../../../../testdata/remote-control/events.json"
        ))
        .unwrap();
        for v in events["vectors"].as_array().unwrap() {
            let rx = &v["receiver"];
            let pinned = &rx["pinned_harness"];
            let got = check_event_for_test(
                v["wire"].as_str().unwrap().as_bytes(),
                rx["session_id"].as_str().unwrap(),
                pinned["harness_id"].as_str().unwrap(),
                &crypto::b64u_decode(pinned["harness_pub"].as_str().unwrap()).unwrap(),
                rx["last_applied_seq"].as_i64().unwrap(),
            );
            assert_eq!(got, v["expect"].as_str().unwrap(), "vector {}", v["name"]);
        }
    }
}

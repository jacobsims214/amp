//! The remote link (protocol.md, harness side): one outbound connection to the AMP relay per
//! remote session.
//!
//! [`RemoteLink`] is the handle the chat (and #2376's `/remote` command) uses:
//! [`RemoteLink::enable`] registers a session, [`RemoteLink::disable`] ends it,
//! [`RemoteLink::state`] drives the `REMOTE ON · n devices` badge, [`RemoteLink::take_local_events`]
//! delivers pairing requests awaiting the local y/N and notices, and the device calls list and
//! unpin devices.
//!
//! Inside, one actor task owns the session: it reads the command stream, checks every command
//! (section 5.6), runs the follow-up queue, builds events (hello, status, chat events from the
//! manager feed, ack, refused, pair_result, bye), redacts secrets in them, keeps the idle and
//! lifetime deadlines when the org set them (#2424: by default there are none, and the session
//! lives until a person ends it), and reconnects with backoff for as long as it takes. Events go
//! into the [`Outbox`] (#2438), which holds at most its limits during an outage and drops the
//! oldest; a poster task numbers and signs them on one seq counter (section 6.1) as it batches
//! them (~100 ms), resends what the relay hasn't accepted, and marks a gap with a notice, after
//! which the actor sends a fresh snapshot. A heartbeat task beats every 20 s.
//!
//! Device approval through AMP (protocol 7.8, #6276, [`super::device_approval`]): the actor
//! publishes the harness identity to amp-api's `/harness/v1/` when it starts (daily after that,
//! every 10 min ±20% against an AMP without it, said once), reads the device requests on the
//! relay's `device_request` hint, after every stream connection and every 30 s while one is open,
//! pins approved devices (`via: amp`, a `device_added` notice unless this keyboard approved them)
//! and reports `pinned`/`failed`. An interactive chat asks at the keyboard too
//! ([`PairingPrompt`] with `via: Amp`); only a typed answer is signed as a decision, and a daemon
//! ([`RemoteLink::set_mode`]) never asks or signs.
//!
//! A daemon with a [`DaemonStore`] ([`RemoteLink::set_daemon_store`], protocol 12.6, #6282) keeps
//! its session across restarts: `enable` resumes the recorded session (a token refresh, its seqs
//! continuing after the relay's `accepted_through`, or past the stored seq ceiling when the relay
//! doesn't know it) instead of registering, and says `harness_restarted` after its `hello`; the
//! outbox reserves seqs under a durable ceiling; each accepted command's `last_seq` is on disk
//! before it is acted on; and [`RemoteLink::suspend`] stops without ending the session.

use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::Duration,
};

use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot, watch};

use super::crypto::{KeyPair, KeyStore};
use super::daemon::{self, DaemonRecord, DaemonSession, DaemonStore};
use super::device_approval::{self as approval, ApiOutcome, Decided, DeviceRequestRow};
use super::envelope::{
    self, Code, Command, CommandContext, Decision, EventSigner, HarnessMode, PairVia, Refusal,
    ReplayState, VerifiedCommand,
};
use super::history::{self, LiveState};
use super::live::{self, LiveEntry, LiveRecord};
use super::outbox::{Outbox, OutboxLimits, OutboxStats};
use super::pairing::{
    self, PairCandidate, PairCheckInput, PairResult, PairingWindow, PinStore, StoredPin,
};
use super::pending::{self as pending_ends, PendingEnd, PendingStore};
use super::redact::{DeltaGuard, Redactor};
use super::relay::{ConnectToken, Frame, RelayClient, RelayError, now_ms};
use super::uploads::{self, ChunkOutcome, PromptAttachment, Uploads};
use crate::chat_event::{ChatEvent, NoticeLevel, PromptOrigin, QueueItem, RunOutcome};
use crate::manager_feed::{FeedEntry, ManagerFeed};

/// At most this many prompts wait in the follow-up queue (section 5.4).
pub const QUEUE_MAX: usize = 5;
/// The ops this harness advertises in `hello.ops` and accepts (section 5.6 step 12): M1's,
/// `history` (6.6: the latest page, #6258; older pages, #6262), `slash` (5.9.2, #6266) and
/// `answer` (5.9.4, #6272) and `attach` (5.9.5, #6274). `attach` (and `prompt.attachments`) only
/// when the link has a state directory to keep uploads in ([`OPS_NO_ATTACH`] otherwise).
pub const OPS: [&str; 7] = [
    "prompt", "stop", "detach", "history", "slash", "answer", "attach",
];
/// [`OPS`] without `attach`: the link keeps no files (no pin file, so no state directory).
pub const OPS_NO_ATTACH: [&str; 6] = ["prompt", "stop", "detach", "history", "slash", "answer"];

/// What the host did with a prompt that names attachments (5.9.5).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AttachedStart {
    /// As [`RemoteHost::start_prompt`]'s `bool`.
    pub started: bool,
    /// The names of image attachments the model got as a path only (the model takes no image
    /// input, or the image is past the provider's limits): the link sends
    /// `notice {code: "attachment_not_shown"}` for each.
    pub images_not_shown: Vec<String>,
}

/// What the host did with a remote `slash` command (5.9.2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlashOutcome {
    /// It ran (or ran and failed, as typed): `ack {result: "done", output}`, with the text it
    /// printed, if any (not yet redacted or cut: the link does both).
    Done(Option<String>),
    /// It started something that reports through events (`compact`): `ack {result: "started"}`.
    Started,
    /// It didn't run: `refused` with this code (`busy`, `unknown_command`, …).
    Refused(Code),
}

/// The `commands` event of a host that runs no slash command: nothing runnable, and the
/// local-only names so the browser can say so (5.9.1).
pub fn no_remote_commands() -> envelope::CommandsBody {
    envelope::CommandsBody {
        commands: Vec::new(),
        local_only: local_only_names(),
    }
}

fn local_only_names() -> Vec<String> {
    envelope::LOCAL_ONLY_SLASH_COMMANDS
        .iter()
        .map(|n| (*n).to_owned())
        .collect()
}

/// The `commands` event of a chat that runs the whole remote-safe allowlist of 5.9.3 through
/// its own command handler (the TUI's shell).
pub fn remote_commands() -> envelope::CommandsBody {
    use envelope::SlashArgs::{None as No, Optional};
    let rows: [(&str, &str, &str, envelope::SlashArgs); 13] = [
        (
            "compact",
            "/compact [instructions]",
            "Summarize older turns to free context",
            Optional,
        ),
        ("usage", "/usage", "Tokens, cost and compaction info", No),
        (
            "model",
            "/model [roles | provider/model]",
            "List models, show role models, or switch this chat's model",
            Optional,
        ),
        (
            "ticket",
            "/ticket [id | none]",
            "Show, switch or clear the current ticket",
            Optional,
        ),
        (
            "project",
            "/project [id]",
            "Show the project, or switch this chat to another",
            Optional,
        ),
        (
            "workers",
            "/workers",
            "The workers and what they are doing",
            No,
        ),
        ("questions", "/questions", "Open ticket questions", No),
        (
            "plan",
            "/plan",
            "Plan approval state, epics and stories",
            No,
        ),
        (
            "amp",
            "/amp",
            "The AMP connection: server, user, MCP health",
            No,
        ),
        ("mcp", "/mcp", "MCP server health", No),
        (
            "agents",
            "/agents [name]",
            "Agents, or one agent's details",
            Optional,
        ),
        (
            "skills",
            "/skills [name]",
            "Skills, or one skill's details",
            Optional,
        ),
        (
            "reload",
            "/reload",
            "Reload agents, skills, models and MCP config from disk",
            No,
        ),
    ];
    envelope::CommandsBody {
        commands: rows
            .into_iter()
            .map(|(name, usage, summary, args)| envelope::SlashCommandInfo {
                name: name.into(),
                usage: usage.into(),
                summary: summary.into(),
                args,
            })
            .collect(),
        local_only: local_only_names(),
    }
}

/// Where the session's chat comes from and where remote input goes: the chat's shell.
pub trait RemoteHost: Send + Sync {
    /// Starts `text` now as a user turn with `prompt_id`, never as a slash command. `false` (and
    /// nothing is sent) while a run is busy.
    fn start_prompt(
        &self,
        prompt_id: String,
        text: String,
        origin: PromptOrigin,
    ) -> BoxFuture<'static, bool>;
    /// Stops the running turn and its workers, as Esc / `/abort` do.
    fn stop(&self) -> BoxFuture<'static, ()>;
    /// What `status` reports.
    fn status(&self) -> HostStatus;
    /// The session file the chat writes now (it changes with a `/sessions` resume), the source
    /// of history (6.6.1). `None`: the chat keeps no file (`--no-session`), so history is the
    /// live tail only.
    fn session_file(&self) -> Option<PathBuf> {
        None
    }
    /// The link keeps this chat's uploads in `own`, under `root` (`<state>/uploads`), and is about
    /// to tell the model a path in it (5.9.5: the agent's file tools MUST read it). The host points
    /// its tool policy's uploads fence there ([`crate::policy::ToolPolicy::set_uploads`]), so
    /// the directory a remote upload lands in is always the one the fence lets the chat read,
    /// whatever session file the chat writes now, or none (#6332). Default: nothing to fence.
    fn uploads_dir(&self, root: &Path, own: &Path) {
        let _ = (root, own);
    }
    /// The slash commands this chat runs for a remote device, for the `commands` event (5.9.1).
    /// Default: none ([`no_remote_commands`]); a host that runs them returns [`remote_commands`].
    fn commands(&self) -> envelope::CommandsBody {
        no_remote_commands()
    }
    /// Runs a remote `slash` command that passed the link's checks (allowlist, argument form,
    /// listed in [`Self::commands`]) as if typed, its output captured (5.9.2). `device_name` is
    /// for the `remote_slash` notice the host shows. Default: `unknown_command`.
    fn run_slash(
        &self,
        name: String,
        args: Option<String>,
        device_name: String,
    ) -> BoxFuture<'static, SlashOutcome> {
        let _ = (name, args, device_name);
        Box::pin(async { SlashOutcome::Refused(Code::UnknownCommand) })
    }
    /// Answers the ticket question of `task_id` in AMP as the session's owner, the call the TUI's
    /// `/questions` makes (`amp_answer_question`), and tells the person at the laptop that
    /// `device_name` answered (5.9.4). Only ticket questions reach it: the link refuses a
    /// `local_confirm` itself. `Err` says why AMP didn't take it, never the answer. Default: no
    /// AMP to answer with.
    fn answer(
        &self,
        task_id: i64,
        answer: String,
        device_name: String,
    ) -> BoxFuture<'static, Result<(), String>> {
        let _ = (task_id, answer, device_name);
        Box::pin(async { Err("this chat has no AMP connection to answer with".into()) })
    }
    /// [`Self::start_prompt`] for a prompt that names uploads (5.9.5). The model's user turn is
    /// the text followed by one `[attached: <name> (<mime>, <size> bytes) at <path>]` line per
    /// attachment ([`uploads::prompt_with_attachments`]), and an image is also given as an image
    /// when the chat's model takes image input. `user_message.text` carries neither the lines
    /// nor the tag; its `attachments` member lists `attachment.info`. Default: the text with the
    /// path lines through [`Self::start_prompt`], no image shown.
    fn start_prompt_with_attachments(
        &self,
        prompt_id: String,
        text: String,
        origin: PromptOrigin,
        attachments: Vec<PromptAttachment>,
    ) -> BoxFuture<'static, AttachedStart> {
        let images_not_shown: Vec<String> = attachments
            .iter()
            .filter(|a| a.info.image)
            .map(|a| a.info.name.clone())
            .collect();
        let start = self.start_prompt(
            prompt_id,
            uploads::prompt_with_attachments(&text, &attachments),
            origin,
        );
        Box::pin(async move {
            let started = start.await;
            AttachedStart {
                started,
                images_not_shown: if started {
                    images_not_shown
                } else {
                    Vec::new()
                },
            }
        })
    }
}

/// The answer a remote `answer` puts in AMP (5.9.4): the chosen option as `Chose: <label>`, the
/// text as typed, or both, the label first. `None` with neither.
pub fn answer_text(label: Option<&str>, text: Option<&str>) -> Option<String> {
    match (label, text) {
        (Some(l), Some(t)) => Some(format!("Chose: {l}\n\n{t}")),
        (Some(l), None) => Some(format!("Chose: {l}")),
        (None, Some(t)) => Some(t.to_owned()),
        (None, None) => None,
    }
}

/// Whether the chat is busy for remote devices: a manager reply is running, by the host's word
/// (`host.busy`) or as this link saw it start (`link_busy`, from `RunStart`/`RunEnd` and the
/// prompts it started). Running workers don't count (#2838): `workers_running` is reported
/// apart, and the queue starts the next prompt as soon as the reply ends.
pub(crate) fn reply_busy(host: &HostStatus, link_busy: bool) -> bool {
    host.busy || link_busy
}

/// The chat's status for `hello` and `status` (section 6.3).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostStatus {
    pub model: String,
    /// A manager reply is running: a prompt's turn, an automatic wake turn (#2891) or an approval
    /// resume. Never workers: launched workers run outside the reply (`workers_running`), and an
    /// idle manager with workers running takes a prompt at once (#2838).
    pub busy: bool,
    pub context_pct: Option<i64>,
    pub cost_usd_micros: i64,
    pub project: Option<(i64, String)>,
    pub ticket_id: Option<i64>,
    pub branch: Option<String>,
    /// Live workers, reported on their own; they never make the chat `busy` (#2838).
    pub workers_running: i64,
    // #2388: the rest of what the TUI's header, footer and status line show (section 6.3).
    /// The current ticket's name, board state (`in_progress`, …), epic and story.
    pub ticket_name: Option<String>,
    pub ticket_state: Option<String>,
    pub epic: Option<String>,
    pub story: Option<String>,
    /// The session's token totals (its cost is `cost_usd_micros`).
    pub usage: Option<SessionTokens>,
    /// The thinking level (`off`, `low`, …) and the agent role (`manager`).
    pub thinking: Option<String>,
    pub role: Option<String>,
    /// The working directory. Only its last component leaves the laptop.
    pub cwd: Option<String>,
    /// The project board's counts, while known.
    pub board: Option<BoardCounts>,
    /// Tickets awaiting plan approval: the person's own, and others'.
    pub plan_approval: Option<(i64, i64)>,
    /// The harness's own AMP connection.
    pub amp_connection: Option<AmpConnection>,
    /// What is open for a person (5.9.4): the project's ticket questions and a self-management
    /// confirm waiting at the laptop ([`crate::approval::ConfirmRequest::remote_question`]). Not
    /// part of `status`: the link sends it as the `questions` chat event when it changes.
    pub questions: Vec<envelope::QuestionItem>,
}

/// The session's token totals (`status.usage`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionTokens {
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub cache_write: i64,
}

/// The board counts the TUI's status line shows (`status.board`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BoardCounts {
    pub in_progress: i64,
    pub ready: i64,
    pub question: i64,
    pub scheduled: i64,
}

/// The harness's connection to AMP (`status.amp_connection`), as the TUI header's dot says it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AmpConnection {
    /// `connecting`, `connected`, `slow`, `degraded`, `login_needed` or `disconnected`.
    pub state: String,
    /// The latency, while `slow`.
    pub latency_ms: Option<i64>,
}

/// The last component of `path` (`/Users/ada/dev/amp` → `amp`); never the whole path.
pub fn cwd_basename(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_end_matches(['/', '\\']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or("").trim();
    (!base.is_empty()).then(|| cap(base, 64))
}

/// The harness's AMP login: a person's OAuth access token, fetched fresh for register and token
/// refresh, or their agent token (`AMP_AGENT_TOKEN`, `aat_…`, 8.4.3; never an `amp_` token), and
/// who that person is.
pub trait TokenSource: Send + Sync {
    fn oauth_token(&self) -> BoxFuture<'static, Result<String, String>>;
    /// The AMP user id of the login (`amp_whoami`); an error for an agent account.
    fn user_id(&self) -> BoxFuture<'static, Result<i64, String>>;
}

/// A fixed token and user (tests).
pub struct FixedToken(pub String, pub i64);

impl TokenSource for FixedToken {
    fn oauth_token(&self) -> BoxFuture<'static, Result<String, String>> {
        let t = self.0.clone();
        Box::pin(async move { Ok(t) })
    }

    fn user_id(&self) -> BoxFuture<'static, Result<i64, String>> {
        let id = self.1;
        Box::pin(async move { Ok(id) })
    }
}

/// Timings; [`LinkTuning::default`] is the protocol's (section 10). Tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct LinkTuning {
    pub batch_every: Duration,
    pub silence: Duration,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    pub status_min: Duration,
    pub status_max: Duration,
    pub tick: Duration,
    /// How long `disable` waits for `bye` to reach the relay.
    pub bye_wait: Duration,
    /// At most one `refused` event per device this often (section 5.6 allows one a second).
    pub refused_every: Duration,
    /// The first wait before sending an end the relay didn't hear again (#2396); it doubles up
    /// to a minute.
    pub end_retry: Duration,
    /// The most events held for the relay during an outage; beyond it the oldest are dropped
    /// and the page resyncs (#2438).
    pub outbox: OutboxLimits,
}

impl Default for LinkTuning {
    fn default() -> Self {
        Self {
            batch_every: Duration::from_millis(100),
            silence: Duration::from_secs(60),
            backoff_base: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
            status_min: Duration::from_secs(1),
            status_max: Duration::from_secs(60),
            tick: Duration::from_millis(250),
            bye_wait: Duration::from_secs(3),
            refused_every: Duration::from_secs(1),
            end_retry: Duration::from_secs(5),
            outbox: OutboxLimits::default(),
        }
    }
}

/// Which AMP, who, and what this harness is.
#[derive(Debug, Clone)]
pub struct RemoteSetup {
    /// The AMP server's origin (the MCP URL's), checked by [`super::policy::check_server`].
    pub api_base: String,
    /// The web UI's origin, for the pairing link (never the relay's `session_url`).
    pub web_origin: String,
    pub ca_file: Option<PathBuf>,
    pub project_id: Option<i64>,
    pub host: String,
    pub os: String,
    pub version: String,
}

/// Everything the link needs.
pub struct RemoteDeps {
    pub setup: RemoteSetup,
    pub tokens: Arc<dyn TokenSource>,
    pub host: Arc<dyn RemoteHost>,
    pub feed: Arc<ManagerFeed>,
    pub keys: KeyStore,
    /// The pin file (`<state>/remote-devices.json`); `None`: memory only.
    pub pins: Option<PathBuf>,
    /// The local log of remote actions (`<state>/remote-actions.log`); `None`: no log.
    pub action_log: Option<PathBuf>,
    /// Session ends the relay hasn't heard yet (`<state>/remote-pending-ends.json`, #2396);
    /// `None`: memory only.
    pub pending_ends: Option<PathBuf>,
    pub redactor: Redactor,
    /// The local off switches, re-read on every enable and reconnect ([`super::policy`]).
    pub switches: Arc<dyn Fn() -> Result<(), String> + Send + Sync>,
    pub tuning: LinkTuning,
}

/// The link's state, for the badge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteState {
    /// Off; `reason` says why it last ended (`None`: never on).
    Off {
        reason: Option<String>,
    },
    /// Registering.
    Starting,
    On(RemoteOn),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteOn {
    pub session_id: String,
    /// The current pairing link, while its secret is open (show it with a QR code).
    pub link: Option<String>,
    pub link_expires_at_ms: Option<i64>,
    /// Live browser event streams (`REMOTE ON · n devices`).
    pub viewers: u32,
    /// Devices pinned for this user.
    pub devices: usize,
    /// The command stream is connected.
    pub online: bool,
    /// When the session's lifetime ends: `None` (the default, #2424) when it has none.
    pub expires_at_ms: Option<i64>,
    /// When it ends without remote activity: `None` when the org set no idle limit.
    pub idle_deadline_ms: Option<i64>,
    pub queue_len: usize,
    /// The harness key's display fingerprint (`29CA-E6B5-00C2-66CB`).
    pub fingerprint: String,
}

/// A pairing request that passed every check: show it and answer `y`/`N` locally. Also a
/// device request from AMP (7.8.4, `via: Amp`) in an interactive chat, which AMP can answer too.
#[derive(Debug)]
pub struct PairingPrompt {
    pub device_id: String,
    /// Sanitized (no control, ESC or bidi characters).
    pub device_name: String,
    pub email: String,
    pub user_agent: String,
    /// Link pairing: `NNNN-NNNN`, which must match the code the browser shows. AMP request: the
    /// device's display fingerprint (`29CA-E6B5-00C2-66CB`), as the AMP prompt shows it.
    pub code: String,
    /// The prompt times out at this time: link pairing answers N; an AMP request stays open for
    /// AMP until amp-api expires it.
    pub expires_at_ms: i64,
    /// Send `true` for y, `false` for N. Link pairing: dropping it answers N. AMP request:
    /// dropping it answers nothing (AMP still can), and the link drops its end when AMP decided
    /// first, so [`oneshot::Sender::is_closed`] says the prompt is over.
    pub answer: oneshot::Sender<bool>,
    /// `Link`: a pairing link's request (7.5). `Amp`: a device request from AMP (7.8.4).
    pub via: PairVia,
}

impl PairingPrompt {
    /// The prompt line of section 7.5, or of 7.8.4 for a device request from AMP.
    pub fn question(&self) -> String {
        let who = if self.email.is_empty() {
            String::new()
        } else {
            format!(" ({})", self.email)
        };
        match self.via {
            PairVia::Link => format!(
                "Allow \"{}\"{who} to control this session? code {} [y/N]",
                self.device_name, self.code
            ),
            PairVia::Amp => format!(
                "Allow \"{}\"{who} to control this session? device {} [y/N] (or approve in AMP)",
                self.device_name, self.code
            ),
        }
    }
}

/// What the link tells the local chat.
#[derive(Debug)]
pub enum LocalEvent {
    Pairing(PairingPrompt),
    /// A line for the local chat. `local_only`: the viewers already got it as a coded
    /// `chat_event` notice, so the chat shows it here only and never puts it in the manager
    /// feed, which the link forwards to the viewers (#6347: `device_added`,
    /// `token_refresh_refused`).
    Notice {
        level: NoticeLevel,
        text: String,
        local_only: bool,
    },
}

/// Why `enable` failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct RemoteError {
    pub message: String,
}

impl RemoteError {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

/// `/remote pair` on a daemon (7.6 step 13, #6347).
pub const DAEMON_PAIRING: &str =
    "This harness has no keyboard to answer a pairing link: new devices are approved in AMP.";

/// What `enable` returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enabled {
    pub session_id: String,
    /// The pairing link, `None` for a daemon: a harness with no keyboard never mints a pairing
    /// secret or opens a pairing window (7.6 step 13, #6347); its devices are approved in AMP.
    pub link: Option<String>,
    pub link_expires_at_ms: Option<i64>,
    /// `None`: no lifetime (#2424).
    pub expires_at_ms: Option<i64>,
    pub fingerprint: String,
}

enum Control {
    Disable {
        reason: String,
        done: oneshot::Sender<()>,
    },
    NewPairing {
        reply: oneshot::Sender<Result<(String, i64), String>>,
    },
    DevicesChanged,
    /// A daemon stops for a restart (12.6): the events go out, the session stays live.
    Suspend {
        done: oneshot::Sender<()>,
    },
    /// Tests only: stop as a killed process would (no `bye`, no `DELETE`, the record left).
    #[cfg(feature = "mock-relay")]
    Abandon {
        done: oneshot::Sender<()>,
    },
}

struct Shared {
    deps: RemoteDeps,
    state: watch::Sender<RemoteState>,
    local_tx: mpsc::UnboundedSender<LocalEvent>,
    local_rx: Mutex<Option<mpsc::UnboundedReceiver<LocalEvent>>>,
    control: Mutex<Option<mpsc::UnboundedSender<Control>>>,
    pins: Mutex<Option<PinStore>>,
    key: Mutex<Option<KeyPair>>,
    /// Ends to send again (#2396), and one sender at a time.
    pending: Mutex<PendingStore>,
    sending_pending: tokio::sync::Mutex<()>,
    retrying: std::sync::atomic::AtomicBool,
    /// The current session's outbox, as numbers (#2438).
    outbox_stats: Arc<Mutex<OutboxStats>>,
    /// Interactive (a TUI) or a daemon (12.6): a daemon never asks at a keyboard and never signs
    /// a device decision (7.8.4).
    mode: Mutex<HarnessMode>,
    /// The person's name for this harness (12.6 `label`, ≤ 64 chars, `""` when unset).
    label: Mutex<String>,
    /// Who may approve a new device (7.8.4): `Keyboard` closes every AMP request as failed.
    device_approval: Mutex<approval::DeviceApproval>,
    /// Device requests from AMP this harness handled, and when (7.8.5 step 7: 24 h).
    amp_handled: Mutex<std::collections::HashMap<String, i64>>,
    /// A daemon's state directory (12.6): its session is resumed across restarts.
    daemon_store: Mutex<Option<DaemonStore>>,
}

/// The remote link of one chat. Cheap to clone.
#[derive(Clone)]
pub struct RemoteLink {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for RemoteLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RemoteLink")
            .field("state", &*self.shared.state.borrow())
            .finish()
    }
}

impl RemoteLink {
    pub fn new(deps: RemoteDeps) -> Self {
        let (state, _) = watch::channel(RemoteState::Off { reason: None });
        let (local_tx, local_rx) = mpsc::unbounded_channel();
        let pending = Mutex::new(PendingStore::new(deps.pending_ends.clone()));
        Self {
            shared: Arc::new(Shared {
                pending,
                sending_pending: tokio::sync::Mutex::new(()),
                retrying: std::sync::atomic::AtomicBool::new(false),
                outbox_stats: Arc::new(Mutex::new(OutboxStats::default())),
                mode: Mutex::new(HarnessMode::Interactive),
                label: Mutex::new(approval::label_from_env()),
                device_approval: Mutex::new(approval::DeviceApproval::Amp),
                amp_handled: Mutex::new(Default::default()),
                daemon_store: Mutex::new(None),
                deps,
                state,
                local_tx,
                local_rx: Mutex::new(Some(local_rx)),
                control: Mutex::new(None),
                pins: Mutex::new(None),
                key: Mutex::new(None),
            }),
        }
    }

    /// Marks this link a headless daemon's (12.6): it publishes its identity with `mode:
    /// "daemon"`, never asks at a keyboard about a device request and never signs a device
    /// decision: AMP is the only way a new device is approved (7.8.4). Interactive by default.
    pub fn set_mode(&self, mode: HarnessMode) {
        *lock(&self.shared.mode) = mode;
    }

    pub fn mode(&self) -> HarnessMode {
        *lock(&self.shared.mode)
    }

    /// Sets this harness's label (12.6; `AMP_HARNESS_LABEL` by default), cut to 64 chars. It is
    /// sent in the next `hello` and identity publish.
    pub fn set_label(&self, label: &str) {
        *lock(&self.shared.label) = label.trim().chars().take(64).collect();
    }

    pub fn label(&self) -> String {
        lock(&self.shared.label).clone()
    }

    /// `[remote] device_approval` (7.8.4). With `Keyboard`, AMP device requests are never
    /// asked about or pinned: each is closed as `failed` with `amp_approval_disabled` (signed,
    /// #6322) and only link pairing pins a device. `Amp` by default.
    pub fn set_device_approval(&self, setting: approval::DeviceApproval) {
        *lock(&self.shared.device_approval) = setting;
    }

    pub fn device_approval(&self) -> approval::DeviceApproval {
        *lock(&self.shared.device_approval)
    }

    /// A daemon keeps its remote session in `store` across restarts (12.6, #6282); used only in
    /// [`HarnessMode::Daemon`]. The AMP device requests handled in the last 24 h are read back
    /// from it now, so a restart doesn't handle one again.
    pub fn set_daemon_store(&self, store: DaemonStore) {
        let handled = store.load_handled(now_ms(), approval::HANDLED_FOR_MS);
        lock(&self.shared.amp_handled).extend(handled);
        *lock(&self.shared.daemon_store) = Some(store);
    }

    /// The daemon store, when this link is a daemon's and has one.
    fn daemon_store(&self) -> Option<DaemonStore> {
        (self.mode() == HarnessMode::Daemon)
            .then(|| lock(&self.shared.daemon_store).clone())
            .flatten()
    }

    /// Stops for a restart (12.6): the events held go out (bounded), and the session stays live
    /// on the relay ("Agent offline") for the next process to resume. Without a daemon store
    /// this is [`Self::disable`].
    pub async fn suspend(&self) {
        if self.daemon_store().is_none() {
            return self.disable().await;
        }
        let tx = lock(&self.shared.control).clone();
        if let Some(tx) = tx {
            let (done, rx) = oneshot::channel();
            if tx.send(Control::Suspend { done }).is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(10), rx).await;
            }
        }
    }

    /// The badge's state; changes are sent as they happen.
    pub fn state(&self) -> watch::Receiver<RemoteState> {
        self.shared.state.subscribe()
    }

    pub fn current(&self) -> RemoteState {
        self.shared.state.borrow().clone()
    }

    pub fn is_on(&self) -> bool {
        !matches!(*self.shared.state.borrow(), RemoteState::Off { .. })
    }

    /// What the current session holds for the relay, and the most it held (#2438).
    pub fn outbox_stats(&self) -> OutboxStats {
        *lock(&self.shared.outbox_stats)
    }

    /// Pairing prompts and notices for the chat (once: the first caller gets the receiver).
    /// Without a taker, every pairing request is answered N.
    pub fn take_local_events(&self) -> Option<mpsc::UnboundedReceiver<LocalEvent>> {
        lock(&self.shared.local_rx).take()
    }

    fn pins(&self) -> Result<std::sync::MutexGuard<'_, Option<PinStore>>, String> {
        let mut guard = lock(&self.shared.pins);
        if guard.is_none() {
            *guard = Some(match &self.shared.deps.pins {
                Some(path) => PinStore::load(path)?,
                None => PinStore::memory(),
            });
        }
        Ok(guard)
    }

    /// Every pinned device (expired ones included), for `/remote devices`.
    pub fn devices(&self) -> Result<Vec<StoredPin>, String> {
        Ok(self
            .pins()?
            .as_ref()
            .map(|p| p.all().to_vec())
            .unwrap_or_default())
    }

    /// Unpins one device (local only). Returns whether it was pinned.
    pub fn unpin(&self, device_id: &str) -> Result<bool, String> {
        let removed = self
            .pins()?
            .as_mut()
            .map(|p| p.unpin(device_id))
            .transpose()?
            .unwrap_or(false);
        self.notify_devices_changed();
        Ok(removed)
    }

    /// Unpins every device (`/remote devices` → unpin all). Returns how many there were.
    pub fn unpin_all(&self) -> Result<usize, String> {
        let n = self
            .pins()?
            .as_mut()
            .map(PinStore::unpin_all)
            .transpose()?
            .unwrap_or(0);
        self.notify_devices_changed();
        Ok(n)
    }

    fn notify_devices_changed(&self) {
        if let Some(tx) = lock(&self.shared.control).as_ref() {
            let _ = tx.send(Control::DevicesChanged);
        }
    }

    /// A fresh pairing link (`/remote pair`): a new secret replaces the old one. Local only.
    pub async fn new_pairing_link(&self) -> Result<(String, i64), String> {
        let tx = lock(&self.shared.control)
            .clone()
            .ok_or_else(|| "remote control is off".to_owned())?;
        let (reply, rx) = oneshot::channel();
        tx.send(Control::NewPairing { reply })
            .map_err(|_| "remote control is off".to_owned())?;
        rx.await.map_err(|_| "remote control is off".to_owned())?
    }

    /// Tests only (#2424): stops the link as a killed process would. Nothing reaches the relay,
    /// which keeps the session live and offline, and the session's record stays on disk with no
    /// lock on it, as after a crash or a reboot.
    #[cfg(feature = "mock-relay")]
    pub async fn abandon_for_tests(&self) {
        let tx = lock(&self.shared.control).clone();
        if let Some(tx) = tx {
            let (done, rx) = oneshot::channel();
            if tx.send(Control::Abandon { done }).is_ok() {
                let _ = tokio::time::timeout(Duration::from_secs(10), rx).await;
            }
        }
    }

    /// Ends remote control (`/remote off`, harness exit): `bye`, then `DELETE`. The local session
    /// keeps running.
    pub async fn disable(&self) {
        self.disable_with("harness_ended").await;
    }

    async fn disable_with(&self, reason: &str) {
        let tx = lock(&self.shared.control).clone();
        if let Some(tx) = tx {
            let (done, rx) = oneshot::channel();
            if tx
                .send(Control::Disable {
                    reason: reason.to_owned(),
                    done,
                })
                .is_ok()
            {
                let _ = tokio::time::timeout(Duration::from_secs(10), rx).await;
            }
        }
    }

    /// Turns remote control on (`/remote`): checks the local switches and the login, loads or
    /// creates the harness key, registers the session, opens the command stream and mints the
    /// first pairing link.
    pub async fn enable(&self) -> Result<Enabled, RemoteError> {
        if self.is_on() {
            return Err(RemoteError::new("remote control is already on"));
        }
        let deps = &self.shared.deps;
        (deps.switches)().map_err(RemoteError::new)?;
        if deps.setup.project_id.is_none_or(|id| id <= 0) {
            // The relay binds a session to a project (its org's setting applies).
            return Err(RemoteError::new(
                "remote control needs an AMP project: run the chat in a folder with .amp.json",
            ));
        }
        self.shared.state.send_replace(RemoteState::Starting);
        // Sessions a chat on this computer left behind when it was killed (#2424): turning
        // remote on again here ends them, so they don't stay listed forever.
        self.end_orphans();
        // Ends the relay missed earlier (#2396) go out too, now that it may be back.
        self.retry_pending_ends();
        let result = self.enable_inner().await;
        if let Err(e) = &result {
            self.shared.state.send_replace(RemoteState::Off {
                reason: Some(e.message.clone()),
            });
        }
        result
    }

    async fn enable_inner(&self) -> Result<Enabled, RemoteError> {
        let deps = &self.shared.deps;
        let stored = lock(&self.shared.key).clone();
        let key = match stored {
            Some(k) => k,
            None => {
                let store = deps.keys.clone();
                let key = tokio::task::spawn_blocking(move || store.load_or_create())
                    .await
                    .map_err(|e| RemoteError::new(format!("the harness key: {e}")))?
                    .map_err(|e| RemoteError::new(format!("the harness key: {e}")))?;
                *lock(&self.shared.key) = Some(key.clone());
                key
            }
        };
        let client = RelayClient::new(&deps.setup.api_base, deps.setup.ca_file.as_deref())
            .map_err(RemoteError::new)?;
        let oauth = deps.tokens.oauth_token().await.map_err(RemoteError::new)?;
        super::policy::check_token(&oauth).map_err(RemoteError::new)?;
        let user_id = deps.tokens.user_id().await.map_err(RemoteError::new)?;
        // 12.6: a daemon resumes the session it recorded instead of registering a new one.
        let store = self.daemon_store();
        let resumed = match &store {
            Some(store) => self.resume(store, &client, &oauth, &key).await?,
            None => None,
        };
        let (reg, start) = match resumed {
            Some(r) => r,
            None => {
                let reg = match client
                    .register(
                        &oauth,
                        key.id(),
                        &key.public_b64u(),
                        &deps.setup.host,
                        &deps.setup.os,
                        &deps.setup.version,
                        deps.setup.project_id,
                        self.mode(),
                        &self.label(),
                    )
                    .await
                {
                    Ok(reg) => reg,
                    Err(e) => return Err(self.refused(&client, &oauth, &key, e).await),
                };
                // A daemon records its new session at once (seq_ceiling 0: its first event
                // reserves the first block), and its old command state goes.
                let daemon = store.map(|store| {
                    store.drop_session();
                    let record = DaemonRecord {
                        origin: deps.setup.api_base.clone(),
                        project_id: deps.setup.project_id.unwrap_or_default(),
                        session_id: reg.session_id.clone(),
                        harness_id: key.id().to_owned(),
                        chat_session: None,
                        accepted_through: 0,
                        seq_ceiling: Some(0),
                        started_at_ms: Some(reg.started_at_ms),
                    };
                    Arc::new(DaemonSession::new(store, record))
                });
                (
                    reg,
                    ActorStart {
                        daemon,
                        ..ActorStart::default()
                    },
                )
            }
        };
        if let Some(d) = &start.daemon {
            d.set_chat_session(deps.host.session_file().as_deref());
            if let Err(e) = d.save() {
                tracing::warn!(error = %e, "remote: the daemon session record was not written");
            }
        }
        if reg.protocol_version != 1 {
            let _ = client
                .end(&reg.session_id, &reg.connect_token, "harness_ended")
                .await;
            return Err(RemoteError::new(
                "This AMP server speaks another remote control version; update amp-harness.",
            ));
        }
        {
            let mut pins = self.pins().map_err(RemoteError::new)?;
            if let Some(p) = pins.as_mut() {
                p.reload().map_err(RemoteError::new)?;
            }
        }
        let token = ConnectToken::default();
        token.set(&reg.connect_token);
        // The tokens are secrets too.
        deps.redactor
            .add_values([oauth.clone(), reg.connect_token.clone()]);
        // 7.6 step 13 (#6347): a daemon has no keyboard to answer a link pairing, so it mints no
        // secret and opens no window; AMP approves its devices (7.8).
        let pairing = (self.mode() != HarnessMode::Daemon).then(|| {
            let window = PairingWindow::new(now_ms());
            let link = pairing::pairing_link(
                &deps.setup.web_origin,
                &reg.session_id,
                window.secret(),
                key.id(),
            );
            deps.redactor
                .add_values([crate::remote::crypto::b64u(window.secret())]);
            (window, link)
        });
        if let Some((window, _)) = &pairing
            && let Err(e) = client
                .open_pairing(
                    &reg.session_id,
                    &token.get(),
                    window.id(),
                    window.expires_at_ms(),
                )
                .await
        {
            // Don't leave a registered session behind.
            let _ = client
                .end(&reg.session_id, &token.get(), "harness_ended")
                .await;
            return Err(RemoteError::new(format!(
                "AMP refused the pairing window: {e}"
            )));
        }
        let (ctl_tx, ctl_rx) = mpsc::unbounded_channel();
        *lock(&self.shared.control) = Some(ctl_tx);
        let enabled = Enabled {
            session_id: reg.session_id.clone(),
            link: pairing.as_ref().map(|(_, link)| link.clone()),
            link_expires_at_ms: pairing.as_ref().map(|(w, _)| w.expires_at_ms()),
            expires_at_ms: reg.expires_at(),
            fingerprint: key.display_fingerprint(),
        };
        // #2424: hold this session's record while the process lives (see [`live`]).
        let record = self.live_dir().and_then(|dir| {
            live::claim(
                &dir,
                &LiveEntry {
                    v: 1,
                    api_base: deps.setup.api_base.clone(),
                    session_id: reg.session_id.clone(),
                    harness_id: key.id().to_owned(),
                    started_at_ms: reg.started_at_ms,
                    mode: Some(self.mode()),
                },
            )
            .map_err(|e| tracing::warn!(error = %e, "remote: no live session record"))
            .ok()
        });
        let mut actor = Actor::new(
            self.clone(),
            key,
            client,
            reg,
            token,
            pairing,
            user_id,
            ctl_rx,
            start,
        );
        actor.live = record;
        tokio::spawn(actor.run());
        Ok(enabled)
    }

    /// 13.1 (#6278): an older relay and a refused agent token both answer 401; amp-api's answer
    /// to the same token on the identity publish tells them apart.
    async fn refused(
        &self,
        client: &RelayClient,
        oauth: &str,
        key: &KeyPair,
        e: RelayError,
    ) -> RemoteError {
        let deps = &self.shared.deps;
        if e.status == 401 && amp_mcp::is_agent_token(oauth) {
            let body = approval::identity_body(
                key,
                &deps.setup.host,
                &deps.setup.os,
                &self.label(),
                self.mode(),
                now_ms(),
            );
            let published = approval::publish(client, oauth, key.id(), body).await;
            let text = approval::agent_token_refused_text(&deps.setup.api_base, oauth, &published);
            tracing::warn!("remote: {text}");
            return RemoteError::new(text);
        }
        RemoteError::new(e.register_message())
    }

    /// 12.6: the daemon's recorded session, resumed with a token refresh (8.2). `Ok(None)`: there
    /// is none to resume (no record, another AMP/project/key, a record from before #6304, or the
    /// relay says the session is gone): the record is dropped and the caller registers. An error
    /// the relay may get over (unreachable, a refused proof) is returned, and the record kept.
    async fn resume(
        &self,
        store: &DaemonStore,
        client: &RelayClient,
        oauth: &str,
        key: &KeyPair,
    ) -> Result<Option<(super::relay::Registered, ActorStart)>, RemoteError> {
        let deps = &self.shared.deps;
        let Some(record) = store.load() else {
            return Ok(None);
        };
        let forget = |why: &str| {
            tracing::info!(session_id = %record.session_id, "remote: daemon session not resumed: {why}");
            store.drop_session();
            if let Some(dir) = self.live_dir() {
                live::forget(&dir, &record.session_id);
            }
        };
        if !record.resumable(&deps.setup.api_base, deps.setup.project_id, key.id()) {
            forget("another AMP, project or harness key, or a record from before #6304");
            return Ok(None);
        }
        let refreshed = match client.refresh(&record.session_id, oauth, key).await {
            Ok(r) => r,
            Err(e)
                if e.ended_reason().is_some()
                    || session_gone(&e)
                    || (e.status == 403 && e.code.as_deref() == Some("remote_disabled")) =>
            {
                forget(&format!("the relay answered {e}"));
                return Ok(None);
            }
            Err(e) => return Err(self.refused(client, oauth, key, e).await),
        };
        let ceiling = record.seq_ceiling.unwrap_or_default();
        let next_seq = daemon::next_seq_after(refreshed.accepted_through, ceiling);
        tracing::info!(
            session_id = %record.session_id,
            accepted_through = ?refreshed.accepted_through,
            seq_ceiling = ceiling,
            next_seq,
            "remote: resuming the daemon's session"
        );
        let mut replay = ReplayState::default();
        for (device, seq) in store.load_last_seq(&record.session_id) {
            replay.set_last_seq(&device, seq);
        }
        let reg = super::relay::Registered {
            session_id: record.session_id.clone(),
            protocol_version: 1,
            connect_token: refreshed.connect_token,
            connect_token_expires_at_ms: refreshed.connect_token_expires_at_ms,
            started_at_ms: record.started_at_ms.unwrap_or_else(now_ms),
            // The relay keeps enforcing any org limit; a daemon's session has none by default.
            expires_at_ms: None,
            idle_timeout_s: None,
            device_pin_max_days: 30,
            heartbeat_interval_s: 20,
            session_url: None,
        };
        let session = DaemonSession::new(store.clone(), record);
        Ok(Some((
            reg,
            ActorStart {
                daemon: Some(Arc::new(session)),
                next_seq,
                replay,
                restarted: true,
            },
        )))
    }

    /// The harness key, loaded once (from the store, creating it if there is none).
    async fn harness_key(&self) -> Result<KeyPair, String> {
        if let Some(k) = lock(&self.shared.key).clone() {
            return Ok(k);
        }
        let store = self.shared.deps.keys.clone();
        let key = tokio::task::spawn_blocking(move || store.load_or_create())
            .await
            .map_err(|e| format!("the harness key: {e}"))??;
        *lock(&self.shared.key) = Some(key.clone());
        Ok(key)
    }

    /// Where running sessions keep their records (`<state>/remote-live/`, next to the pending
    /// ends): `None` when the link keeps its state in memory.
    fn live_dir(&self) -> Option<PathBuf> {
        let file = self.shared.deps.pending_ends.as_ref()?;
        Some(file.parent()?.join(live::LIVE_DIR))
    }

    /// Records the end of every session a dead chat on this computer left behind for this AMP
    /// server (#2424, see [`live`]). [`Self::retry_pending_ends`] sends them.
    fn end_orphans(&self) {
        let Some(dir) = self.live_dir() else {
            return;
        };
        let now = now_ms();
        for orphan in live::take_orphans(&dir, &self.shared.deps.setup.api_base) {
            let end = PendingEnd {
                api_base: orphan.api_base,
                session_id: orphan.session_id.clone(),
                harness_id: orphan.harness_id,
                reason: "harness_ended".to_owned(),
                until_ms: now + NO_LIMIT_PENDING_MS,
            };
            if let Err(e) = lock(&self.shared.pending).add(end, now) {
                tracing::warn!(error = %e, "remote: a left-behind session's end was not saved");
            }
            self.log_line("end_orphan", &orphan.session_id);
        }
    }

    fn log_line(&self, op: &str, session_id: &str) {
        if let Some(path) = &self.shared.deps.action_log {
            let line = json!({
                "at_ms": now_ms(), "session_id": session_id, "op": op,
                "device_id": null, "result": "recorded",
            });
            append_private(path, &format!("{line}\n"));
        }
    }

    /// The session ends recorded for this AMP server that the relay hasn't heard yet (#2396).
    pub fn pending_ends(&self) -> Vec<PendingEnd> {
        let api_base = &self.shared.deps.setup.api_base;
        lock(&self.shared.pending)
            .load(now_ms())
            .into_iter()
            .filter(|e| &e.api_base == api_base)
            .collect()
    }

    /// Sends every recorded end for this AMP server once (#2396): a token refresh signed with
    /// the harness key, then `DELETE`. Returns how many are still waiting for the relay. Reads no
    /// key and asks for no login when nothing is waiting.
    pub async fn send_pending_ends(&self) -> usize {
        let _one = self.shared.sending_pending.lock().await;
        let ends = self.pending_ends();
        if ends.is_empty() {
            return 0;
        }
        let deps = &self.shared.deps;
        let mut settled: Vec<String> = Vec::new();
        let left = 'send: {
            let key = match self.harness_key().await {
                Ok(k) => k,
                Err(e) => {
                    tracing::debug!(error = %e, "remote: no harness key for the pending ends");
                    break 'send ends.len();
                }
            };
            let client = match RelayClient::new(&deps.setup.api_base, deps.setup.ca_file.as_deref())
            {
                Ok(c) => c,
                Err(e) => {
                    tracing::debug!(error = %e, "remote: no relay client for the pending ends");
                    break 'send ends.len();
                }
            };
            let oauth = match deps.tokens.oauth_token().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::debug!(error = %e, "remote: no login for the pending ends");
                    break 'send ends.len();
                }
            };
            deps.redactor.add_values([oauth.clone()]);
            let mut left = 0;
            for end in &ends {
                // Only the key the session was registered with can prove the end.
                let result = if end.harness_id != key.id() {
                    pending_ends::Outcome::GiveUp
                } else {
                    match client.refresh(&end.session_id, &oauth, &key).await {
                        Ok(r) => {
                            deps.redactor.add_values([r.connect_token.clone()]);
                            match client
                                .end(&end.session_id, &r.connect_token, &end.reason)
                                .await
                            {
                                Ok(()) => pending_ends::Outcome::Done,
                                Err(e) => pending_ends::outcome(&e),
                            }
                        }
                        Err(e) => pending_ends::outcome(&e),
                    }
                };
                match result {
                    pending_ends::Outcome::Retry => left += 1,
                    done => {
                        let ok = done == pending_ends::Outcome::Done;
                        if let Some(path) = &deps.action_log {
                            let line = json!({
                                "at_ms": now_ms(), "session_id": end.session_id, "op": "end_late",
                                "device_id": null, "result": if ok { "ok" } else { "gave_up" },
                            });
                            append_private(path, &format!("{line}\n"));
                        }
                        settled.push(end.session_id.clone());
                    }
                }
            }
            left
        };
        if !settled.is_empty()
            && let Err(e) = lock(&self.shared.pending).remove(&settled, now_ms())
        {
            tracing::warn!(error = %e, "remote: the pending ends file could not be written");
        }
        left
    }

    /// Sends the recorded ends in the background until the relay has heard them all (or their
    /// deadlines pass), waiting `end_retry`, doubling up to a minute, between tries. One loop
    /// at a time; the chat calls it at start, and `/remote` and a missed end call it too.
    pub fn retry_pending_ends(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        if self.pending_ends().is_empty() || tokio::runtime::Handle::try_current().is_err() {
            return;
        }
        if self.shared.retrying.swap(true, SeqCst) {
            return;
        }
        let link = self.clone();
        tokio::spawn(async move {
            let mut wait = link.shared.deps.tuning.end_retry;
            loop {
                if link.send_pending_ends().await == 0 {
                    break;
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(Duration::from_secs(60));
            }
            link.shared.retrying.store(false, SeqCst);
            // An end recorded while the loop was finishing.
            if !link.pending_ends().is_empty() {
                link.retry_pending_ends();
            }
        });
    }

    fn notice(&self, level: NoticeLevel, text: impl Into<String>) {
        let _ = self.shared.local_tx.send(LocalEvent::Notice {
            level,
            text: text.into(),
            local_only: false,
        });
    }

    /// A notice for the local chat only: the viewers got it as a coded `chat_event` (#6347).
    fn local_notice(&self, level: NoticeLevel, text: impl Into<String>) {
        let _ = self.shared.local_tx.send(LocalEvent::Notice {
            level,
            text: text.into(),
            local_only: true,
        });
    }
}

/// What to tell the person when the relay refuses a token refresh's proof (protocol 8.2), or
/// `None` for an answer that isn't one (a replayed nonce is a retry's, and any other failure is
/// retried quietly). `local_now_ms` is this computer's clock, `token_left_ms` how long the current
/// connect token still works.
pub(crate) fn refused_refresh_notice(
    e: &RelayError,
    local_now_ms: i64,
    token_left_ms: i64,
) -> Option<String> {
    if e.status != 400 && e.status != 403 {
        return None;
    }
    let code = e.code.as_deref()?;
    let stops = if token_left_ms > 60_000 {
        format!(
            "remote control stops when its current token runs out, in about {} min",
            token_left_ms / 60_000
        )
    } else {
        "remote control stops now".to_owned()
    };
    match code {
        "stale_ts" => {
            let off = match e.body.get("now_ms").and_then(Value::as_i64) {
                Some(relay_now) => {
                    let d = local_now_ms - relay_now;
                    let secs = d.unsigned_abs().div_ceil(1000);
                    let amount = if secs >= 120 {
                        format!("{} min", secs.div_ceil(60))
                    } else {
                        format!("{secs} s")
                    };
                    format!(
                        "this computer's clock is {amount} {} AMP's",
                        if d > 0 { "ahead of" } else { "behind" }
                    )
                }
                None => "this computer's clock is more than a minute off AMP's".to_owned(),
            };
            Some(format!(
                "Remote control can't renew its token: {off}. Set the clock automatically \
                 (System Settings > General > Date & Time); until then {stops}."
            ))
        }
        "bad_signature"
        | "wrong_harness"
        | "wrong_session"
        | "malformed"
        | "unsupported_version"
        | "unsupported_alg" => Some(format!(
            "Remote control can't renew its token: AMP refused this session's key ({code}); \
             {stops}. Run /remote again to start a new session."
        )),
        _ => None,
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the actor hears from its tasks.
enum Inbound {
    StreamUp(u64),
    Frame(u64, Frame),
    StreamDown(u64, Option<RelayError>),
    /// The poster or heartbeat hit a terminal answer.
    Fatal(String, Option<String>),
    TokenExpired,
    Viewers(u32),
    /// The poster sent a gap notice: send a fresh snapshot (#2438).
    Resync,
    /// The identity publish's answer (8.5.1).
    Published(ApiOutcome<()>),
    /// amp-api's open device requests (8.5.3).
    DeviceRequests(ApiOutcome<Vec<DeviceRequestRow>>),
    /// amp-api's answer to the keyboard's decision on `request_id` (8.5.3).
    Decided(String, Decided),
}

/// The link's side of device approval through AMP (7.8, #6276).
#[derive(Default)]
struct AmpApproval {
    /// Whether amp-api serves `/harness/v1/`: `None` until the first publish answered.
    available: Option<bool>,
    /// The "too old" line was said (13.1: once, again only when the state changes).
    told_missing: bool,
    publishing: bool,
    /// The next identity publish (ms).
    publish_at_ms: i64,
    polling: bool,
    /// A read was asked for while one ran, or before the publish answered.
    poll_again: bool,
    /// The next 30 s read while a request isn't final (7.8.4).
    poll_at_ms: Option<i64>,
    /// The keyboard prompts open in the TUI, by `request_id`.
    prompts: std::collections::HashMap<String, oneshot::Receiver<bool>>,
    /// Requests asked about at the keyboard once (not asked again).
    prompted: std::collections::HashSet<String>,
    /// Keyboard decisions on their way to amp-api: the device's name.
    deciding: std::collections::HashMap<String, String>,
    /// Requests this keyboard approved: their pin gets no `device_added` notice (7.8.5).
    keyboard_approved: std::collections::HashSet<String>,
}

/// A prompt waiting in the follow-up queue.
#[derive(Debug, Clone)]
struct Queued {
    prompt_id: String,
    text: String,
    origin: PromptOrigin,
    /// Claimed when the prompt arrived (5.9.5); deleted if `stop` drops the prompt.
    attachments: Vec<PromptAttachment>,
}

/// A token bucket.
#[derive(Debug)]
struct Bucket {
    tokens: f64,
    per_ms: f64,
    burst: f64,
    at: i64,
}

impl Bucket {
    fn new(per_min: f64, burst: f64) -> Self {
        Self {
            tokens: burst,
            per_ms: per_min / 60_000.0,
            burst,
            at: now_ms(),
        }
    }

    fn take(&mut self, now: i64) -> bool {
        self.tokens = (self.tokens + (now - self.at).max(0) as f64 * self.per_ms).min(self.burst);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

enum PosterMsg {
    Flush(oneshot::Sender<()>),
}

/// How the actor starts: a new session, or a daemon's resumed one (12.6).
struct ActorStart {
    /// A daemon's session record (seq ceiling, `last_seq`); `None` for a chat.
    daemon: Option<Arc<DaemonSession>>,
    /// The first event's seq.
    next_seq: i64,
    /// The commands' per-device `last_seq` (reloaded after a restart).
    replay: ReplayState,
    /// Resumed after a restart: say `harness_restarted` after the first `hello`.
    restarted: bool,
}

impl Default for ActorStart {
    fn default() -> Self {
        Self {
            daemon: None,
            next_seq: 1,
            replay: ReplayState::default(),
            restarted: false,
        }
    }
}

struct Actor {
    link: RemoteLink,
    key: KeyPair,
    client: RelayClient,
    user_id: i64,
    session_id: String,
    token: ConnectToken,
    token_expires_ms: i64,
    /// No token refresh before this (a failed refresh backs off).
    refresh_after_ms: i64,
    /// The person was told their login was refused (once).
    told_login: bool,
    /// The refusal code of a token refresh the person was told about (once per code, until a
    /// refresh works again).
    told_refresh: Option<String>,
    /// Events for the relay, numbered and signed when the poster takes them (#2438).
    outbox: Arc<Mutex<Outbox>>,
    outbox_wake: Arc<tokio::sync::Notify>,
    replay: ReplayState,
    window: Option<PairingWindow>,
    window_link: Option<String>,
    pending_pair: Option<(PairCandidate, oneshot::Receiver<bool>)>,
    queue: VecDeque<Queued>,
    queued_ids: u64,
    prompts: Bucket,
    ops: Bucket,
    /// `attach` chunks: 300 a minute, burst 20 (5.9.5).
    chunks: Bucket,
    /// This remote session's uploads (5.9.5); `None`: no state directory, `attach` isn't
    /// advertised.
    uploads: Option<Uploads>,
    refused_at: std::collections::HashMap<String, i64>,
    /// A manager reply is running, as this link saw it: set when it starts a prompt and on
    /// `RunStart`, cleared on `RunEnd` (the shell's reply events; workers send none).
    busy: bool,
    feed_seen: u64,
    guard: DeltaGuard,
    /// The open run and the live state, as sent: the latest history page's tail (6.6.4).
    tail: LiveState,
    /// `history` commands per device (6.6.3: at most 20 a minute).
    history_rate: std::collections::HashMap<String, Bucket>,
    /// The history cursors this remote session issued (6.6.2): any other is `bad_cursor`. At
    /// most one per position in the session file.
    cursors: std::collections::HashSet<String>,
    viewers: u32,
    online: bool,
    started_at_ms: i64,
    /// `None`: no lifetime; `idle_timeout_ms` `None`: no idle limit (the defaults, #2424).
    expires_at_ms: Option<i64>,
    idle_timeout_ms: Option<i64>,
    last_activity_ms: i64,
    /// This session's record while the process lives (#2424).
    live: Option<LiveRecord>,
    pin_days: i64,
    heartbeat_every: Duration,
    last_status: Option<Value>,
    last_status_ms: i64,
    /// The last `commands` body sent (5.9.1): sent again when the host's list changes.
    last_commands: Option<Value>,
    /// The last `questions` items sent (5.9.4): `None` until one is sent (none is sent while
    /// nothing is open); sent again when the set or the content changes.
    last_questions: Option<Vec<envelope::QuestionItem>>,
    /// Questions a device answered that the host's snapshot still lists (its board poll hasn't
    /// seen the answer yet): left out of `questions` so every viewer sees it go at once.
    answered: std::collections::HashSet<String>,
    stream_gen: u64,
    backoff: Duration,
    reconnect_at: Option<tokio::time::Instant>,
    last_byte_ms: Arc<AtomicI64>,
    inbound_tx: mpsc::UnboundedSender<Inbound>,
    inbound_rx: mpsc::UnboundedReceiver<Inbound>,
    poster: mpsc::UnboundedSender<PosterMsg>,
    poster_rx: Option<mpsc::UnboundedReceiver<PosterMsg>>,
    control: mpsc::UnboundedReceiver<Control>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
    /// Device approval through AMP (7.8).
    amp: AmpApproval,
    /// A daemon's session record (12.6): seq ceiling, `accepted_through`, `last_seq`.
    daemon: Option<Arc<DaemonSession>>,
    /// The session was resumed after a restart and `harness_restarted` wasn't sent yet.
    restarted: bool,
}

impl Actor {
    #[allow(clippy::too_many_arguments)]
    fn new(
        link: RemoteLink,
        key: KeyPair,
        client: RelayClient,
        reg: super::relay::Registered,
        token: ConnectToken,
        pairing: Option<(PairingWindow, String)>,
        user_id: i64,
        control: mpsc::UnboundedReceiver<Control>,
        start: ActorStart,
    ) -> Self {
        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
        let (poster, poster_rx) = mpsc::unbounded_channel();
        let now = now_ms();
        let mut outbox = Outbox::new(
            EventSigner::with_next_seq(key.clone(), reg.session_id.clone(), start.next_seq),
            link.shared.deps.tuning.outbox,
            Arc::clone(&link.shared.outbox_stats),
        );
        let (window, window_link) = pairing.unzip();
        if let Some(d) = &start.daemon {
            // #6304: nothing above the durable ceiling is signed.
            let d = Arc::clone(d);
            outbox.set_ceiling(d.seq_ceiling(), Box::new(move |c| d.reserve(c)));
        }
        Self {
            outbox: Arc::new(Mutex::new(outbox)),
            outbox_wake: Arc::new(tokio::sync::Notify::new()),
            key,
            client,
            user_id,
            session_id: reg.session_id.clone(),
            token,
            token_expires_ms: reg.connect_token_expires_at_ms,
            refresh_after_ms: 0,
            told_login: false,
            told_refresh: None,
            replay: start.replay,
            window,
            window_link,
            pending_pair: None,
            queue: VecDeque::new(),
            queued_ids: 0,
            prompts: Bucket::new(20.0, 5.0),
            ops: Bucket::new(120.0, 120.0),
            chunks: Bucket::new(300.0, 20.0),
            uploads: uploads_for(&link.shared.deps, &reg.session_id),
            refused_at: Default::default(),
            busy: false,
            feed_seen: link.shared.deps.feed.last_seq(),
            guard: DeltaGuard::default(),
            tail: LiveState::default(),
            history_rate: Default::default(),
            cursors: Default::default(),
            viewers: 0,
            online: false,
            started_at_ms: reg.started_at_ms,
            expires_at_ms: reg.expires_at(),
            idle_timeout_ms: reg.idle_timeout_ms(),
            last_activity_ms: now,
            live: None,
            pin_days: reg.device_pin_max_days,
            heartbeat_every: Duration::from_secs(reg.heartbeat_interval_s.clamp(1, 60) as u64),
            last_status: None,
            last_status_ms: 0,
            last_commands: None,
            last_questions: None,
            answered: Default::default(),
            stream_gen: 0,
            backoff: link.shared.deps.tuning.backoff_base,
            reconnect_at: None,
            last_byte_ms: Arc::new(AtomicI64::new(now)),
            inbound_tx,
            inbound_rx,
            poster,
            poster_rx: Some(poster_rx),
            control,
            tasks: Vec::new(),
            amp: AmpApproval::default(),
            daemon: start.daemon,
            restarted: start.restarted,
            link,
        }
    }

    fn deps(&self) -> &RemoteDeps {
        &self.link.shared.deps
    }

    fn tuning(&self) -> LinkTuning {
        self.deps().tuning
    }

    fn active_pins(&self) -> Vec<envelope::DevicePin> {
        let user = self.user_id;
        self.link
            .pins()
            .ok()
            .and_then(|p| p.as_ref().map(|p| p.active(user, now_ms())))
            .unwrap_or_default()
    }

    fn publish_state(&self) {
        let now = now_ms();
        let link = self
            .window
            .as_ref()
            .filter(|w| w.is_open(now))
            .and(self.window_link.clone());
        self.link
            .shared
            .state
            .send_replace(RemoteState::On(RemoteOn {
                session_id: self.session_id.clone(),
                link_expires_at_ms: link
                    .as_ref()
                    .and_then(|_| self.window.as_ref().map(PairingWindow::expires_at_ms)),
                link,
                viewers: self.viewers,
                devices: self.active_pins().len(),
                online: self.online,
                expires_at_ms: self.expires_at_ms,
                idle_deadline_ms: self.idle_deadline(),
                queue_len: self.queue.len(),
                fingerprint: self.key.display_fingerprint(),
            }));
    }

    fn log_action(&self, op: &str, device_id: Option<&str>, result: &str) {
        let Some(path) = &self.deps().action_log else {
            return;
        };
        let line = json!({
            "at_ms": now_ms(), "session_id": self.session_id, "op": op,
            "device_id": device_id, "result": result,
        });
        append_private(path, &format!("{line}\n"));
    }

    /// Hands one event (after redaction) to the poster, which numbers and signs it (#2438).
    fn send(&mut self, op: &str, device_id: Option<&str>, mut body: Value) {
        self.deps().redactor.redact_value(&mut body);
        lock(&self.outbox).push(op, device_id, body);
        self.outbox_wake.notify_one();
    }

    /// Events were dropped (an outage outlasted the outbox, or the feed's own gap): send what
    /// the page needs to resync, a fresh `hello` with its status and the follow-up queue. The
    /// newest events follow as they come (section 11, #2438).
    fn resync(&mut self) {
        self.send_hello();
        self.push_queue_event();
    }

    fn status_body(&self) -> Value {
        let s = self.deps().host.status();
        let devices: Vec<Value> = self
            .active_pins()
            .iter()
            .map(|p| json!({"device_id": p.device_id, "name": p.name}))
            .collect();
        json!({
            "model": s.model,
            "busy": reply_busy(&s, self.busy),
            "context_pct": s.context_pct,
            "cost_usd_micros": s.cost_usd_micros,
            "project": s.project.map(|(id, name)| json!({"id": id, "name": name})),
            "ticket_id": s.ticket_id,
            "branch": s.branch,
            "queue_len": self.queue.len(),
            "workers_running": s.workers_running,
            "devices": devices,
            // #2388 (optional within v1: an older harness leaves these out).
            "ticket_name": s.ticket_name.as_deref().map(|t| cap(t, 200)),
            "ticket_state": s.ticket_state,
            "epic": s.epic.as_deref().map(|t| cap(t, 200)),
            "story": s.story.as_deref().map(|t| cap(t, 200)),
            "usage": s.usage.map(|u| json!({
                "input_tokens": u.input, "output_tokens": u.output,
                "cache_read_tokens": u.cache_read, "cache_write_tokens": u.cache_write,
            })),
            "thinking": s.thinking,
            "role": s.role,
            "cwd": s.cwd.as_deref().and_then(cwd_basename),
            "board": s.board.map(|b| json!({
                "in_progress": b.in_progress, "ready": b.ready,
                "question": b.question, "scheduled": b.scheduled,
            })),
            "plan_approval": s.plan_approval.map(|(yours, others)| json!({
                "yours": yours, "others": others,
            })),
            "amp_connection": s.amp_connection.map(|c| json!({
                "state": c.state, "latency_ms": c.latency_ms,
            })),
        })
    }

    fn send_hello(&mut self) {
        let setup = &self.deps().setup;
        let body = json!({
            "harness": {
                "harness_id": self.key.id(), "harness_pub": self.key.public_b64u(),
                "host": cap(&setup.host, 64), "os": setup.os, "version": cap(&setup.version, 64),
                // 12.6 (#6251, additive).
                "mode": self.link.mode(), "label": self.link.label(),
            },
            "user_id": self.user_id,
            "ops": self.ops(),
            "started_at_ms": self.started_at_ms,
            // null: no lifetime / no idle limit (#2424).
            "expires_at_ms": self.expires_at_ms,
            "idle_timeout_s": self.idle_timeout_ms.map(|ms| ms / 1000),
            "status": self.status_body(),
        });
        self.send("hello", None, body);
        self.last_status = Some(self.status_body());
        self.last_status_ms = now_ms();
        // 5.9.1: right after every hello, since `slash` is advertised.
        self.send_commands();
        // 5.9.4: a viewer that (re)starts from this hello learns what is open.
        self.last_questions = None;
        self.maybe_questions();
    }

    /// The open questions as viewers see them: the host's, less those a device just answered.
    fn open_questions(&mut self) -> Vec<envelope::QuestionItem> {
        let items = self.deps().host.status().questions;
        // Forget answers the host's snapshot no longer lists.
        self.answered
            .retain(|id| items.iter().any(|q| q.question_id == *id));
        items
            .into_iter()
            .filter(|q| !self.answered.contains(&q.question_id))
            .collect()
    }

    /// The `questions` chat event (5.9.4), a snapshot like `queue`: sent when the set or the
    /// content changed; nothing while nothing was ever open.
    fn maybe_questions(&mut self) {
        let items = self.open_questions();
        let changed = match &self.last_questions {
            Some(last) => *last != items,
            None => !items.is_empty(),
        };
        if changed {
            self.send("chat_event", None, envelope::questions_event(&items));
            self.last_questions = Some(items);
        }
    }

    /// The `commands` event (5.9.1): what a device may run with `slash`.
    fn send_commands(&mut self) {
        let body = self.deps().host.commands().body();
        self.send("commands", None, body.clone());
        self.last_commands = Some(body);
    }

    /// Sends `commands` again when the host's list changed (5.9.1: "whenever the list changes").
    fn maybe_commands(&mut self) {
        let body = self.deps().host.commands().body();
        if self.last_commands.as_ref() != Some(&body) {
            self.send("commands", None, body.clone());
            self.last_commands = Some(body);
        }
    }

    fn maybe_status(&mut self, force: bool) {
        let now = now_ms();
        let t = self.tuning();
        if !force && now - self.last_status_ms < t.status_min.as_millis() as i64 {
            return;
        }
        let body = self.status_body();
        let stale = now - self.last_status_ms >= t.status_max.as_millis() as i64;
        if force || stale || self.last_status.as_ref() != Some(&body) {
            self.send("status", None, body.clone());
            self.last_status = Some(body);
            self.last_status_ms = now;
        }
    }

    fn start_tasks(&mut self) {
        // Poster.
        if let Some(rx) = self.poster_rx.take() {
            let poster = Poster {
                client: self.client.clone(),
                session_id: self.session_id.clone(),
                token: self.token.clone(),
                every: self.tuning().batch_every,
                inbound: self.inbound_tx.clone(),
                outbox: Arc::clone(&self.outbox),
                wake: Arc::clone(&self.outbox_wake),
                daemon: self.daemon.clone(),
            };
            self.tasks.push(tokio::spawn(poster.run(rx)));
        }
        // Heartbeat.
        let client = self.client.clone();
        let sid = self.session_id.clone();
        let token = self.token.clone();
        let every = self.heartbeat_every;
        let inbound = self.inbound_tx.clone();
        self.tasks.push(tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            ticker.tick().await;
            loop {
                ticker.tick().await;
                match client.heartbeat(&sid, &token.get()).await {
                    Ok(v) => {
                        if let Some(n) = v.get("viewers").and_then(Value::as_u64) {
                            let _ = inbound.send(Inbound::Viewers(n as u32));
                        }
                    }
                    Err(e) => {
                        if let Some(reason) = e.ended_reason() {
                            let _ = inbound.send(Inbound::Fatal(reason, None));
                            return;
                        }
                        if e.status == 401 {
                            let _ = inbound.send(Inbound::TokenExpired);
                        }
                    }
                }
            }
        }));
        self.open_stream();
    }

    fn open_stream(&mut self) {
        self.stream_gen += 1;
        let gen_ = self.stream_gen;
        let client = self.client.clone();
        let sid = self.session_id.clone();
        let token = self.token.get();
        let inbound = self.inbound_tx.clone();
        let last = Arc::clone(&self.last_byte_ms);
        self.tasks.push(tokio::spawn(async move {
            let up = inbound.clone();
            let frames = inbound.clone();
            let result = client
                .command_stream(
                    &sid,
                    &token,
                    last,
                    move || {
                        let _ = up.send(Inbound::StreamUp(gen_));
                    },
                    move |f| frames.send(Inbound::Frame(gen_, f)).is_ok(),
                )
                .await;
            let _ = inbound.send(Inbound::StreamDown(gen_, result.err()));
        }));
    }

    async fn run(mut self) {
        self.start_tasks();
        // 8.5.1: a TUI publishes its identity when /remote is enabled, a daemon when it starts.
        self.spawn_publish();
        self.publish_state();
        let feed = Arc::clone(&self.deps().feed);
        self.seed_tail(&feed);
        let (catch_up, mut feed_rx) = feed.subscribe_from(self.feed_seen);
        if let Ok(entries) = catch_up {
            for e in entries {
                self.on_feed(e).await;
            }
        }
        let mut ticker = tokio::time::interval(self.tuning().tick);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let end: Option<(String, bool)> = loop {
            let pair_wait = async {
                match self.pending_pair.as_mut() {
                    Some((_, rx)) => Some(rx.await.unwrap_or(false)),
                    None => std::future::pending().await,
                }
            };
            let reconnect = async {
                match self.reconnect_at {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                msg = self.control.recv() => match msg {
                    Some(Control::Disable { reason, done }) => {
                        self.finish(&reason, true).await;
                        let _ = done.send(());
                        return;
                    }
                    Some(Control::NewPairing { reply }) => {
                        let r = self.new_window().await;
                        let _ = reply.send(r);
                    }
                    Some(Control::DevicesChanged) => {
                        self.maybe_status(true);
                        self.publish_state();
                    }
                    Some(Control::Suspend { done }) => {
                        self.suspend().await;
                        let _ = done.send(());
                        return;
                    }
                    #[cfg(feature = "mock-relay")]
                    Some(Control::Abandon { done }) => {
                        for t in self.tasks.drain(..) {
                            t.abort();
                        }
                        // Closing the file drops the lock; the record stays, as after a crash.
                        drop(self.live.take());
                        *lock(&self.link.shared.control) = None;
                        self.link.shared.state.send_replace(RemoteState::Off {
                            reason: Some("abandoned".into()),
                        });
                        let _ = done.send(());
                        return;
                    }
                    None => break Some(("harness_ended".to_owned(), true)),
                },
                inbound = self.inbound_rx.recv() => {
                    let Some(inbound) = inbound else { break Some(("harness_ended".into(), true)) };
                    if let Some(end) = self.on_inbound(inbound).await {
                        break Some(end);
                    }
                }
                entry = feed_rx.recv() => match entry {
                    Ok(e) => self.on_feed(e).await,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        self.catch_up_feed().await;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        break Some(("harness_ended".into(), true));
                    }
                },
                answer = pair_wait => {
                    if let Some(answer) = answer {
                        self.on_pair_answer(answer);
                    }
                }
                _ = reconnect => {
                    self.reconnect_at = None;
                    if let Some(end) = self.reconnect().await {
                        break Some(end);
                    }
                }
                _ = ticker.tick() => {
                    if let Some(end) = self.on_tick().await {
                        break Some(end);
                    }
                }
            }
        };
        if let Some((reason, tell_relay)) = end {
            self.finish(&reason, tell_relay).await;
        }
    }

    /// The chat before `/remote` (#6258): a run already going, the queue and worker chips, from
    /// what the feed still holds up to where the link starts reading. The file has the rest.
    fn seed_tail(&mut self, feed: &ManagerFeed) {
        let Some(oldest) = feed.oldest_seq() else {
            return;
        };
        for e in feed.since(oldest.saturating_sub(1)).unwrap_or_default() {
            if e.seq <= self.feed_seen {
                self.tail.observe(&history::tidy(e.event), e.at_ms);
            }
        }
    }

    async fn catch_up_feed(&mut self) {
        let feed = Arc::clone(&self.deps().feed);
        match feed.since(self.feed_seen) {
            Ok(entries) => {
                for e in entries {
                    self.on_feed(e).await;
                }
            }
            Err(gap) => {
                // The feed dropped events before we read them: mark the gap and resync, then go
                // on from the newest event (section 11).
                self.feed_seen = gap.last;
                let body = serde_json::to_value(ChatEvent::notice(
                    NoticeLevel::Warn,
                    Some("events_dropped"),
                    "Some of the laptop's chat events were dropped; the transcript has a gap.",
                ))
                .unwrap_or(Value::Null);
                self.send("chat_event", None, body);
                self.resync();
            }
        }
    }

    /// When the session ends without remote activity, if the org set an idle limit.
    fn idle_deadline(&self) -> Option<i64> {
        self.idle_timeout_ms
            .map(|t| self.last_activity_ms.saturating_add(t))
    }

    /// `expired` or `idle` once a limit the org set has passed; never without limits (#2424).
    fn time_limit_passed(&self, now: i64) -> Option<(String, bool)> {
        if self.expires_at_ms.is_some_and(|t| now >= t) {
            return Some(("expired".into(), true));
        }
        if self.idle_deadline().is_some_and(|t| now >= t) {
            return Some(("idle".into(), true));
        }
        None
    }

    async fn on_tick(&mut self) -> Option<(String, bool)> {
        let now = now_ms();
        if let Some(end) = self.time_limit_passed(now) {
            return Some(end);
        }
        // A delta whose last word waits for more text: send it once the feed is quiet.
        // (The feed numbers a quiet delta after ~100 ms, so a word still growing arrives sooner.)
        // A tail that could start a known secret stays held (#2399, N4a).
        if self.guard.is_stale(Duration::from_millis(400)) {
            let redactor = self.deps().redactor.clone();
            if let Some((message_id, thinking, text)) = self.guard.flush_quiet(&redactor) {
                self.send_delta(&message_id, thinking, text);
            }
        }
        // Silence: no byte (not even a keepalive) for too long.
        if self.online
            && now - self.last_byte_ms.load(Ordering::Relaxed)
                > self.tuning().silence.as_millis() as i64
        {
            self.stream_down(None);
        }
        // Token refresh at two thirds of its life.
        let left = self.token_expires_ms - now;
        if left < 5 * 60 * 1000 && now >= self.refresh_after_ms {
            self.refresh_token().await;
        }
        // The pairing window's expiry (the prompt answers N).
        if let Some((cand, _)) = &self.pending_pair
            && self
                .window
                .as_ref()
                .is_none_or(|w| now >= w.expires_at_ms())
        {
            let pid = cand.pairing_id.clone();
            let dev = cand.device_id.clone();
            self.pending_pair = None;
            if let Some(w) = self.window.as_mut() {
                w.consume();
            }
            self.send_pair_result(PairResult {
                pairing_id: pid,
                device_id: Some(dev.clone()),
                result: "expired",
                code: Some(Code::PairingExpired),
                tries_left: None,
                pinned_until_ms: None,
            });
            self.log_action("pair", Some(&dev), "expired");
            self.publish_state();
        }
        // A queued prompt waiting for a run that ended without our noticing (a server switch).
        if !self.queue.is_empty() && !reply_busy(&self.deps().host.status(), self.busy) {
            self.start_next().await;
        }
        if let Some(u) = self.uploads.as_mut() {
            u.sweep(now);
        }
        self.amp_tick(now);
        self.maybe_status(false);
        if self.last_commands.is_some() {
            self.maybe_commands();
            self.maybe_questions();
        }
        None
    }

    async fn refresh_token(&mut self) {
        let oauth = match self.deps().tokens.oauth_token().await {
            Ok(t) => t,
            Err(e) => {
                tracing::debug!(error = %e, "remote: no OAuth token for the refresh");
                return;
            }
        };
        match self
            .client
            .refresh(&self.session_id, &oauth, &self.key)
            .await
        {
            Ok(r) => {
                self.deps()
                    .redactor
                    .add_values([oauth, r.connect_token.clone()]);
                self.token.set(&r.connect_token);
                self.token_expires_ms = r.connect_token_expires_at_ms;
                self.refresh_after_ms = 0;
                self.told_login = false;
                self.told_refresh = None;
            }
            Err(e) => {
                self.refresh_after_ms = now_ms() + 30_000;
                if e.status == 401 && !self.told_login {
                    // A 401 on refresh is the OAuth login (#2374): log in again. The link keeps
                    // trying, so `amp-harness login` in another terminal heals it. For an agent
                    // token (8.4.4, #6278) it was revoked or has expired: a new one is needed.
                    self.told_login = true;
                    let text = if amp_mcp::is_agent_token(&oauth) {
                        approval::agent_token_refresh_refused_text(&oauth)
                    } else {
                        "remote control: AMP did not accept your login; run `amp-harness login`"
                            .to_owned()
                    };
                    tracing::warn!("{text}");
                    self.link.notice(NoticeLevel::Warn, text);
                }
                if let Some(reason) = e.ended_reason() {
                    let _ = self.inbound_tx.send(Inbound::Fatal(reason, None));
                } else if session_gone(&e) {
                    // The relay doesn't know the session (a reset database): it can't come back.
                    let _ = self.inbound_tx.send(Inbound::Fatal(
                        "harness_ended".into(),
                        Some(
                            "AMP no longer has this remote session; /remote starts a new one."
                                .into(),
                        ),
                    ));
                } else if let Some(text) =
                    refused_refresh_notice(&e, now_ms(), self.token_expires_ms - now_ms())
                {
                    // The relay refused the harness key's proof (#2399, re-review #2394 N5): a
                    // clock that's off, or a key it doesn't know. Retrying won't help, and
                    // without a word remote control would just stop when the token runs out.
                    let code = e.code.clone().unwrap_or_default();
                    if self.told_refresh.as_deref() != Some(code.as_str()) {
                        self.told_refresh = Some(code);
                        self.local_copy(NoticeLevel::Warn, &text);
                        let body = serde_json::to_value(ChatEvent::notice(
                            NoticeLevel::Warn,
                            Some("token_refresh_refused"),
                            &text,
                        ))
                        .unwrap_or(Value::Null);
                        self.send("chat_event", None, body);
                    }
                } else if e.status == 403 && e.code.as_deref() == Some("remote_disabled") {
                    // The org switch went off (section 12.3). Another 403 (a refused proof,
                    // #2390) is retried like any other failure.
                    let _ = self.inbound_tx.send(Inbound::Fatal(
                        "policy_off".into(),
                        Some(e.register_message()),
                    ));
                }
            }
        }
    }

    fn stream_down(&mut self, err: Option<RelayError>) {
        // Ignore the old reader from now on.
        self.stream_gen += 1;
        self.online = false;
        if let Some(e) = &err {
            tracing::debug!(error = %e, "remote: the command stream is down");
        }
        let t = self.tuning();
        let jitter = 0.8 + (crate::remote::crypto::random_bytes(1)[0] as f64 / 255.0) * 0.4;
        let delay = self.backoff.mul_f64(jitter);
        self.backoff = (self.backoff * 2).min(t.backoff_max);
        self.reconnect_at = Some(tokio::time::Instant::now() + delay);
        self.publish_state();
    }

    /// Section 12.3: re-check the switch, the deadlines, the token and the pins, then reopen.
    async fn reconnect(&mut self) -> Option<(String, bool)> {
        // With no limits (the default, #2424) there is no deadline: it keeps trying, however long
        // the laptop slept or the relay was away.
        if let Some(end) = self.time_limit_passed(now_ms()) {
            return Some(end);
        }
        if let Err(why) = (self.deps().switches)() {
            self.link.notice(NoticeLevel::Warn, why);
            return Some(("harness_ended".into(), true));
        }
        self.refresh_token().await;
        if let Ok(mut pins) = self.link.pins()
            && let Some(p) = pins.as_mut()
            && let Err(e) = p.reload()
        {
            tracing::warn!(error = %e, "remote: the pin file could not be read again");
        }
        self.open_stream();
        None
    }

    async fn on_inbound(&mut self, inbound: Inbound) -> Option<(String, bool)> {
        match inbound {
            Inbound::StreamUp(g) if g == self.stream_gen => {
                self.online = true;
                self.backoff = self.tuning().backoff_base;
                self.send_hello();
                if std::mem::take(&mut self.restarted) {
                    // 12.6: after hello, status and commands; the page clears its open run and
                    // asks for a fresh latest page (as after events_dropped).
                    let body = serde_json::to_value(ChatEvent::notice(
                        NoticeLevel::Info,
                        Some("harness_restarted"),
                        "The agent restarted.",
                    ))
                    .unwrap_or(Value::Null);
                    self.send("chat_event", None, body);
                }
                self.publish_state();
                // 7.8.4: the device requests are read after every connection of the stream.
                self.want_device_requests();
            }
            Inbound::StreamDown(g, err) if g == self.stream_gen => {
                if let Some(reason) = err.as_ref().and_then(RelayError::ended_reason) {
                    return Some((reason, false));
                }
                if err.as_ref().is_some_and(|e| e.status == 401) {
                    self.refresh_token().await;
                }
                // The relay's own 404 says the session is gone. A 404 or a page that isn't the
                // relay's means it isn't there right now (switched off, a rollout): a pause, so
                // keep trying (#2424).
                if err.as_ref().is_some_and(session_gone) {
                    return Some(("harness_ended".into(), false));
                }
                self.stream_down(err);
            }
            Inbound::Frame(g, frame) if g == self.stream_gen => return self.on_frame(frame).await,
            Inbound::StreamUp(_) | Inbound::StreamDown(..) | Inbound::Frame(..) => {}
            Inbound::Fatal(reason, message) => {
                if let Some(m) = message {
                    self.link.notice(NoticeLevel::Warn, m);
                }
                let tell = reason == "bad_batch";
                return Some((if tell { "harness_ended".into() } else { reason }, tell));
            }
            Inbound::TokenExpired => self.refresh_token().await,
            Inbound::Viewers(n) => self.set_viewers(n),
            Inbound::Resync => self.resync(),
            Inbound::Published(out) => self.on_published(out),
            Inbound::DeviceRequests(out) => self.on_device_requests(out),
            Inbound::Decided(request_id, out) => self.on_decided(request_id, out),
        }
        None
    }

    fn set_viewers(&mut self, n: u32) {
        if n > self.viewers {
            // A new viewer attach is remote activity (section 10).
            self.last_activity_ms = now_ms();
        }
        if n != self.viewers {
            self.viewers = n;
            self.publish_state();
        }
    }

    async fn on_frame(&mut self, frame: Frame) -> Option<(String, bool)> {
        match frame {
            Frame::Command(text) => return self.on_command(text.as_bytes()).await,
            Frame::PairRequest(data) => self.on_pair_request(data.as_bytes()),
            Frame::Viewers(n) => self.set_viewers(n),
            Frame::DeviceRevoked { device_id, all } => {
                // #2376: the chat says which device AMP revoked.
                let name = device_id.as_deref().and_then(|d| {
                    self.link
                        .devices()
                        .ok()?
                        .into_iter()
                        .find(|p| p.device_id == d)
                        .map(|p| p.name)
                });
                let text = match (all, name) {
                    (true, _) => "Remote control: AMP revoked every paired device; each must pair \
                                  again (/remote pair)."
                        .to_owned(),
                    (false, Some(n)) => format!(
                        "Remote control: AMP revoked \"{n}\"; its commands are refused from now on."
                    ),
                    (false, None) => "Remote control: AMP revoked a paired device.".to_owned(),
                };
                self.link.notice(NoticeLevel::Info, text);
                if let Ok(mut pins) = self.link.pins()
                    && let Some(p) = pins.as_mut()
                {
                    let r = if all {
                        p.unpin_all().map(|_| ())
                    } else if let Some(d) = &device_id {
                        p.unpin(d).map(|_| ())
                    } else {
                        Ok(())
                    };
                    if let Err(e) = r {
                        tracing::warn!(error = %e, "remote: unpin failed");
                    }
                }
                self.log_action(
                    "device_revoked",
                    device_id.as_deref(),
                    if all { "all" } else { "one" },
                );
                self.maybe_status(true);
                self.publish_state();
            }
            // Another stream of this session took over: not a session end. Reconnect (which
            // replaces it back, since only the connect token's holder can open one).
            Frame::End(reason) if reason == "replaced" => self.stream_down(None),
            Frame::End(reason) => return Some((reason, false)),
            // Only a hint (7.8.1): read the requests from amp-api, never act on the frame.
            Frame::DeviceRequest => self.want_device_requests(),
            Frame::Other(_) => {}
        }
        None
    }

    fn refuse(&mut self, r: &Refusal) {
        self.refuse_saying(r, None);
    }

    /// [`Self::refuse`] with the refusal's own `message` in place of the code's (`answer_failed`
    /// says why AMP didn't take an answer).
    fn refuse_saying(&mut self, r: &Refusal, message: Option<String>) {
        self.log_action(
            r.op.as_deref().unwrap_or("?"),
            r.device_id.as_deref(),
            r.code.as_str(),
        );
        // At most one refused event per second per device.
        let key = r.device_id.clone().unwrap_or_default();
        let now = now_ms();
        let every = self.tuning().refused_every.as_millis() as i64;
        if self.refused_at.get(&key).is_some_and(|t| now - t < every) {
            return;
        }
        self.refused_at.insert(key, now);
        let device = r.device_id.clone();
        let mut body = envelope::refused_body(r);
        if let Some(m) = message {
            body["message"] = Value::String(m);
        }
        self.send("refused", device.as_deref(), body);
    }

    async fn on_command(&mut self, text: &[u8]) -> Option<(String, bool)> {
        let pins = self.active_pins();
        let ctx = CommandContext {
            now_ms: now_ms(),
            user_id: self.user_id,
            session_id: &self.session_id,
            harness_id: self.key.id(),
            pins: &pins,
        };
        let ops = self.ops();
        let checked = envelope::check_command_with_ops(text, &ctx, &mut self.replay, ops);
        // 12.6 (#6303): a daemon's `last_seq` is on disk before the command is acted on (or
        // refused after step 11); if it can't be written, the command is refused instead.
        let committed = match &checked {
            Ok(_) => true,
            Err(r) => matches!(r.code, Code::UnknownOp | Code::InvalidBody),
        };
        if committed
            && let Some(d) = &self.daemon
            && let Err(e) = d.save_last_seq(self.replay.last_seqs())
        {
            tracing::warn!(error = %e, "remote: the command state was not written; refused");
            let refusal = match &checked {
                Ok(c) => Refusal {
                    code: Code::InternalError,
                    device_id: Some(c.device_id.clone()),
                    seq: Some(c.seq),
                    op: Some(c.command.op().into()),
                    last_seq: None,
                },
                Err(r) => Refusal {
                    code: Code::InternalError,
                    ..r.clone()
                },
            };
            self.refuse(&refusal);
            return None;
        }
        let cmd = match checked {
            Ok(c) => c,
            Err(r) => {
                self.refuse(&r);
                return None;
            }
        };
        // Step 14: rate limits.
        let now = now_ms();
        let allowed = match cmd.command.rate_class() {
            envelope::RateClass::Prompt => self.prompts.take(now),
            // `history`, attach `start` and `cancel` are "other ops" (6.6.3, 5.9.5).
            envelope::RateClass::Other => self.ops.take(now),
            envelope::RateClass::Chunk => self.chunks.take(now),
        };
        if !allowed {
            // A refused chunk ends its upload (5.9.5).
            if let (Command::Attach(envelope::Attach::Chunk { upload_id, .. }), Some(u)) =
                (&cmd.command, self.uploads.as_mut())
            {
                u.cancel(&cmd.device_id, upload_id);
            }
            self.refuse(&Refusal {
                code: Code::RateLimited,
                device_id: Some(cmd.device_id.clone()),
                seq: Some(cmd.seq),
                op: Some(cmd.command.op().into()),
                last_seq: None,
            });
            return None;
        }
        self.last_activity_ms = now;
        self.act(cmd).await
    }

    async fn act(&mut self, cmd: VerifiedCommand) -> Option<(String, bool)> {
        let VerifiedCommand {
            device_id,
            device_name,
            seq,
            command,
        } = cmd;
        match command {
            Command::Prompt {
                text, attachments, ..
            } => {
                let origin = PromptOrigin::Remote {
                    device_id: device_id.clone(),
                    device_name,
                };
                if self.queue.len() >= QUEUE_MAX {
                    self.refuse(&Refusal {
                        code: Code::QueueFull,
                        device_id: Some(device_id),
                        seq: Some(seq),
                        op: Some("prompt".into()),
                        last_seq: None,
                    });
                    return None;
                }
                // The prompt claims its uploads at once, all or none (5.9.5).
                let attachments = if attachments.is_empty() {
                    Vec::new()
                } else {
                    let claimed = match self.uploads.as_mut() {
                        Some(u) => u.claim(&device_id, &attachments),
                        None => Err(Code::UnknownUpload),
                    };
                    match claimed {
                        Ok(c) => c,
                        Err(code) => {
                            self.refuse(&Refusal {
                                code,
                                device_id: Some(device_id),
                                seq: Some(seq),
                                op: Some("prompt".into()),
                                last_seq: None,
                            });
                            return None;
                        }
                    }
                };
                self.queued_ids += 1;
                let prompt_id = format!("r_{}", self.queued_ids);
                let started = self.queue.is_empty()
                    && !self.busy
                    && self
                        .start_on_host(&prompt_id, &text, &origin, &attachments)
                        .await;
                if started {
                    self.busy = true;
                    self.send(
                        "ack",
                        Some(&device_id),
                        envelope::ack_body(
                            &device_id,
                            seq,
                            "prompt",
                            "started",
                            Some(&prompt_id),
                            None,
                        ),
                    );
                    self.log_action("prompt", Some(&device_id), "started");
                } else {
                    self.queue.push_back(Queued {
                        prompt_id: prompt_id.clone(),
                        text,
                        origin,
                        attachments,
                    });
                    let pos = self.queue.len();
                    self.send(
                        "ack",
                        Some(&device_id),
                        envelope::ack_body(
                            &device_id,
                            seq,
                            "prompt",
                            "queued",
                            Some(&prompt_id),
                            Some(pos),
                        ),
                    );
                    self.log_action("prompt", Some(&device_id), "queued");
                    self.push_queue_event();
                }
                self.publish_state();
            }
            Command::Stop => {
                self.deps().host.stop().await;
                let had = !self.queue.is_empty();
                self.clear_queue();
                self.send(
                    "ack",
                    Some(&device_id),
                    envelope::ack_body(&device_id, seq, "stop", "done", None, None),
                );
                if had {
                    self.push_queue_event();
                }
                self.log_action("stop", Some(&device_id), "done");
                self.publish_state();
            }
            Command::Detach => {
                self.send(
                    "ack",
                    Some(&device_id),
                    envelope::ack_body(&device_id, seq, "detach", "done", None, None),
                );
                self.log_action("detach", Some(&device_id), "done");
                return Some(("detached".into(), true));
            }
            Command::History { before, limit } => {
                self.history(device_id, seq, before, limit).await;
            }
            Command::Slash { name, args } => {
                self.slash(device_id, device_name, seq, name, args).await;
            }
            Command::Answer {
                question_id,
                option,
                text,
            } => {
                self.answer(device_id, device_name, seq, question_id, option, text)
                    .await;
            }
            Command::Attach(a) => self.attach(device_id, seq, a),
        }
        None
    }

    /// The ops `hello` advertises and the command check accepts.
    fn ops(&self) -> &'static [&'static str] {
        if self.uploads.is_some() {
            &OPS
        } else {
            &OPS_NO_ATTACH
        }
    }

    /// `attach` (5.9.5): `start` is acked `started`, a middle chunk gets no ack, the last one
    /// `done`, `cancel` `done`. Any failure is a `refused`, and a refused chunk ends its upload.
    fn attach(&mut self, device_id: String, seq: i64, a: envelope::Attach) {
        let now = now_ms();
        if matches!(a, envelope::Attach::Start { .. }) {
            self.follow_chat_uploads();
        }
        let Some(uploads) = self.uploads.as_mut() else {
            // Not advertised: the command check refused it already.
            return;
        };
        let result = match &a {
            envelope::Attach::Start {
                upload_id,
                name,
                mime,
                size,
                sha256,
            } => uploads
                .start(&device_id, upload_id, name, mime, *size, *sha256, now)
                .map(|()| Some("started")),
            envelope::Attach::Chunk {
                upload_id,
                index,
                data,
            } => uploads
                .chunk(&device_id, upload_id, *index, data, now)
                .map(|o| (o == ChunkOutcome::Ready).then_some("done")),
            envelope::Attach::Cancel { upload_id } => {
                uploads.cancel(&device_id, upload_id);
                Ok(Some("done"))
            }
        };
        let phase = match &a {
            envelope::Attach::Start { .. } => "start",
            envelope::Attach::Chunk { .. } => "chunk",
            envelope::Attach::Cancel { .. } => "cancel",
        };
        match result {
            Ok(Some(r)) => {
                self.send(
                    "ack",
                    Some(&device_id),
                    envelope::ack_body(&device_id, seq, "attach", r, None, None),
                );
                self.log_action(&format!("attach_{phase}"), Some(&device_id), r);
            }
            Ok(None) => {}
            Err(code) => self.refuse(&Refusal {
                code,
                device_id: Some(device_id),
                seq: Some(seq),
                op: Some("attach".into()),
                last_seq: None,
            }),
        }
    }

    /// Starts a prompt on the host now: with its attachments through
    /// [`RemoteHost::start_prompt_with_attachments`], and an `attachment_not_shown` notice for
    /// each image the model got as a path only.
    async fn start_on_host(
        &mut self,
        prompt_id: &str,
        text: &str,
        origin: &PromptOrigin,
        attachments: &[PromptAttachment],
    ) -> bool {
        let host = Arc::clone(&self.deps().host);
        if attachments.is_empty() {
            return host
                .start_prompt(prompt_id.to_owned(), text.to_owned(), origin.clone())
                .await;
        }
        // #6332: the paths the model is told are in the directory of the session the chat writes
        // now, and the policy lets the chat read that one.
        let mut attachments = attachments.to_vec();
        self.follow_chat_uploads();
        if let Some(u) = self.uploads.as_mut() {
            u.relocate(&mut attachments);
        }
        let r = host
            .start_prompt_with_attachments(
                prompt_id.to_owned(),
                text.to_owned(),
                origin.clone(),
                attachments,
            )
            .await;
        for name in &r.images_not_shown {
            let notice = envelope::attachment_not_shown_notice(name);
            self.deps().feed.push(ChatEvent::notice(
                NoticeLevel::Info,
                Some("attachment_not_shown"),
                notice["text"].as_str().unwrap_or_default(),
            ));
        }
        r.started
    }

    /// Points the uploads at the chat's directory now ([`uploads_chat_id`]: the session file the
    /// chat writes, which a `/sessions` resume changes, else this remote session's id) and has
    /// the host fence that same directory as the chat's own (#6332). Called before an upload
    /// starts and before a prompt's paths reach the model.
    fn follow_chat_uploads(&mut self) {
        let chat_id = uploads_chat_id(self.deps(), &self.session_id);
        let Some(u) = self.uploads.as_mut() else {
            return;
        };
        u.set_chat(&chat_id);
        let (root, dir) = (absolute_path(u.root()), absolute_path(u.dir()));
        self.deps().host.uploads_dir(&root, &dir);
    }

    /// Empties the follow-up queue; the uploads its prompts claimed are deleted (5.9.5: like
    /// unsent ones), since the model never heard of them.
    fn clear_queue(&mut self) {
        for q in self.queue.drain(..) {
            if let Some(u) = self.uploads.as_mut() {
                u.discard(&q.attachments);
            }
        }
    }

    /// `slash` (5.9.2): step 15's checks in order (the 5.9.3 argument forms, the host's own
    /// `commands` list, idle-only while busy), then the host runs it as typed and the ack carries
    /// its printed text, redacted and then cut to 16 KiB. Never queued.
    async fn slash(
        &mut self,
        device_id: String,
        device_name: String,
        seq: i64,
        name: String,
        args: Option<String>,
    ) {
        let refusal = |code| Refusal {
            code,
            device_id: Some(device_id.clone()),
            seq: Some(seq),
            op: Some("slash".into()),
            last_seq: None,
        };
        let listed = || {
            self.deps()
                .host
                .commands()
                .commands
                .iter()
                .any(|c| c.name == name)
        };
        let checked = envelope::slash_check(&name, args.as_deref()).and_then(|()| {
            if !listed() {
                Err(Code::UnknownCommand)
            } else if envelope::slash_idle_only(&name, args.as_deref())
                && reply_busy(&self.deps().host.status(), self.busy)
            {
                // The host also refuses one while a compaction runs, which only it knows.
                Err(Code::Busy)
            } else {
                Ok(())
            }
        });
        if let Err(code) = checked {
            self.refuse(&refusal(code));
            return;
        }
        let outcome = self
            .deps()
            .host
            .run_slash(name.clone(), args, device_name)
            .await;
        let body = match outcome {
            SlashOutcome::Done(output) => {
                // R-M11: redacted before it is cut (the cut could split a secret).
                let output = output.map(|o| self.deps().redactor.redact(&o));
                envelope::slash_ack_body(&device_id, seq, "done", output.as_deref())
            }
            SlashOutcome::Started => envelope::slash_ack_body(&device_id, seq, "started", None),
            SlashOutcome::Refused(code) => {
                self.refuse(&refusal(code));
                return;
            }
        };
        let result = body["result"].as_str().unwrap_or_default().to_owned();
        self.send("ack", Some(&device_id), body);
        self.log_action("slash", Some(&device_id), &result);
        if name == "reload" {
            // 5.9.3: a reload is followed by a new `commands` event.
            self.send_commands();
        }
        self.maybe_status(true);
    }

    /// `answer` (5.9.4): only an open, answerable ticket question is answered, in AMP as the
    /// session's owner; a `local_confirm` (a self-management confirm, [`crate::approval`]) stays
    /// at the laptop. `ack done` once AMP took it, and the next `questions` leaves it out.
    async fn answer(
        &mut self,
        device_id: String,
        device_name: String,
        seq: i64,
        question_id: String,
        option: Option<u32>,
        text: Option<String>,
    ) {
        let refusal = |code| Refusal {
            code,
            device_id: Some(device_id.clone()),
            seq: Some(seq),
            op: Some("answer".into()),
            last_seq: None,
        };
        let open = self.open_questions();
        let checked = match open.iter().find(|q| q.question_id == question_id) {
            None => Err(Code::UnknownQuestion),
            Some(q) if !q.answerable || q.kind != envelope::QuestionKind::TicketQuestion => {
                Err(Code::LocalOnly)
            }
            Some(q) => match (q.task_id, option) {
                (None, _) => Err(Code::LocalOnly),
                (Some(_), Some(i)) if i as usize >= q.options.len() => Err(Code::InvalidBody),
                (Some(task_id), _) => {
                    let label = option.map(|i| q.options[i as usize].label.as_str());
                    answer_text(label, text.as_deref())
                        .map(|a| (task_id, a))
                        .ok_or(Code::InvalidBody)
                }
            },
        };
        let (task_id, answer) = match checked {
            Ok(a) => a,
            Err(code) => {
                self.refuse(&refusal(code));
                return;
            }
        };
        match self.deps().host.answer(task_id, answer, device_name).await {
            Ok(()) => {
                self.send(
                    "ack",
                    Some(&device_id),
                    envelope::ack_body(&device_id, seq, "answer", "done", None, None),
                );
                self.log_action("answer", Some(&device_id), "done");
                self.answered.insert(question_id);
                self.maybe_questions();
            }
            Err(e) => {
                // Why AMP didn't take it, never the answer (the browser keeps it to resend).
                let why = cap(&self.deps().redactor.redact(&e), 200);
                self.refuse_saying(
                    &refusal(Code::AnswerFailed),
                    Some(format!("AMP did not take the answer: {why}")),
                );
            }
        }
    }

    /// `history` (6.6.3): the latest page for `before: null`, built here between two events so
    /// the outbox can give it `through_seq` = its seq - 1 (6.6.4); for a cursor this session
    /// issued, the static older page ending there (6.6.5, `through_seq: null`), any other cursor
    /// being `bad_cursor`.
    async fn history(&mut self, device_id: String, seq: i64, before: Option<String>, limit: u32) {
        let refuse = |code| Refusal {
            code,
            device_id: Some(device_id.clone()),
            seq: Some(seq),
            op: Some("history".into()),
            last_seq: None,
        };
        let now = now_ms();
        let allowed = self
            .history_rate
            .entry(device_id.clone())
            .or_insert_with(|| {
                Bucket::new(
                    history::HISTORY_PER_DEVICE_PER_MIN,
                    history::HISTORY_PER_DEVICE_PER_MIN,
                )
            })
            .take(now);
        if !allowed {
            self.refuse(&refuse(Code::RateLimited));
            return;
        }
        let older = match &before {
            None => None,
            Some(c) => match history::cursor_index(c).filter(|_| self.cursors.contains(c)) {
                Some(i) => Some(i),
                None => {
                    self.refuse(&refuse(Code::BadCursor));
                    return;
                }
            },
        };
        let file = self.deps().host.session_file();
        // The actor waits for the read: no event is sent meanwhile, so the page and the tail
        // stay at one place in the stream.
        let read = tokio::task::spawn_blocking(move || read_history(file.as_deref())).await;
        let entries = match read {
            Ok(Ok(entries)) => entries,
            Ok(Err(e)) => {
                tracing::warn!(error = %e, "remote: the session file can't be read for history");
                self.refuse(&refuse(Code::HistoryUnavailable));
                return;
            }
            Err(_) => {
                self.refuse(&refuse(Code::HistoryUnavailable));
                return;
            }
        };
        // 6.6.4 item 3: the latest page ends with `questions` while any is open (5.9.4).
        let questions = match (&older, &self.last_questions) {
            (None, Some(items)) if !items.is_empty() => Some(envelope::questions_event(items)),
            _ => None,
        };
        let parts = match older {
            // Deltas held back by the redaction guard are not in the tail: they follow the page.
            None => {
                let room = questions
                    .as_ref()
                    .map_or(0, |q| serde_json::to_vec(q).map_or(0, |b| b.len()));
                let mut parts = history::latest_page(
                    &entries,
                    &self.tail,
                    limit,
                    history::PAGE_BODY_BUDGET.saturating_sub(room),
                );
                parts.events.extend(questions);
                parts
            }
            Some(i) => history::older_page(&entries, i, limit, history::PAGE_BODY_BUDGET),
        };
        if let Some(c) = &parts.cursor {
            self.cursors.insert(c.clone());
        }
        let page = envelope::HistoryPage {
            reference: envelope::CommandRef {
                device_id: device_id.clone(),
                seq,
            },
            // The outbox sets a latest page's to its own seq - 1 when it signs it; an older page
            // is static (null).
            through_seq: older.map_or(Some(0), |_| None),
            before,
            events: parts.events,
            cursor: parts.cursor,
            start_reached: false,
            entries: parts.entries,
            truncated: parts.truncated,
        };
        self.send(super::outbox::HISTORY_PAGE, Some(&device_id), page.body());
        self.log_action("history", Some(&device_id), "sent");
    }

    /// The queue changed: a `queue` chat event through the feed, so the local chat and every
    /// viewer see it in order.
    fn push_queue_event(&self) {
        let items = self
            .queue
            .iter()
            .map(|q| QueueItem::new(q.prompt_id.clone(), &q.text, &q.origin))
            .collect();
        self.deps().feed.push(ChatEvent::Queue { items });
    }

    async fn start_next(&mut self) {
        let Some(next) = self.queue.pop_front() else {
            return;
        };
        let started = self
            .start_on_host(&next.prompt_id, &next.text, &next.origin, &next.attachments)
            .await;
        if started {
            self.busy = true;
            self.push_queue_event();
        } else {
            self.queue.push_front(next);
        }
        self.publish_state();
    }

    fn flush_guard(&mut self) {
        if let Some((message_id, thinking, text)) = self.guard.flush() {
            self.send_delta(&message_id, thinking, text);
        }
    }

    fn send_delta(&mut self, message_id: &str, thinking: bool, delta: String) {
        if delta.is_empty() {
            return;
        }
        let event = if thinking {
            ChatEvent::ThinkingDelta {
                message_id: message_id.to_owned(),
                delta,
            }
        } else {
            ChatEvent::TextDelta {
                message_id: message_id.to_owned(),
                delta,
            }
        };
        self.tail.observe(&event, now_ms());
        if let Ok(body) = serde_json::to_value(&event) {
            self.send("chat_event", None, body);
        }
    }

    async fn on_feed(&mut self, entry: FeedEntry) {
        if entry.seq <= self.feed_seen {
            return;
        }
        self.feed_seen = entry.seq;
        let event = entry.event;
        // Deltas: hold a trailing word, or a tail a known value starts with, back so a split
        // secret is redacted whole.
        match &event {
            ChatEvent::TextDelta { message_id, delta }
            | ChatEvent::ThinkingDelta { message_id, delta } => {
                let thinking = matches!(event, ChatEvent::ThinkingDelta { .. });
                let redactor = self.deps().redactor.clone();
                let (flushed, now) = self.guard.push(message_id, thinking, delta, &redactor);
                if let Some((id, th, text)) = flushed {
                    self.send_delta(&id, th, text);
                }
                let id = message_id.clone();
                self.send_delta(&id, thinking, now);
                return;
            }
            _ => self.flush_guard(),
        }
        let event = history::tidy(event);
        self.tail.observe(&event, entry.at_ms);
        let run_end = match &event {
            ChatEvent::RunStart { .. } => {
                self.busy = true;
                None
            }
            ChatEvent::RunEnd { outcome, .. } => {
                self.busy = false;
                Some(*outcome)
            }
            _ => None,
        };
        if let Ok(body) = serde_json::to_value(&event) {
            self.send("chat_event", None, body);
        }
        match run_end {
            // A stop (remote or local Esc / /abort) clears the queue (section 5.4).
            Some(RunOutcome::Aborted) => {
                if !self.queue.is_empty() {
                    self.clear_queue();
                    self.push_queue_event();
                    self.publish_state();
                }
            }
            Some(_) => self.start_next().await,
            None => {}
        }
        if run_end.is_some()
            || matches!(
                event,
                ChatEvent::RunStart { .. } | ChatEvent::WorkerStatus { .. }
            )
        {
            self.maybe_status(false);
        }
    }

    fn on_pair_request(&mut self, data: &[u8]) {
        let harness_pub = self.key.public_raw().to_vec();
        let input = PairCheckInput {
            now_ms: now_ms(),
            session_id: &self.session_id,
            harness_id: self.key.id(),
            harness_pub: &harness_pub,
            user_id: self.user_id,
        };
        let Some(window) = self.window.as_mut() else {
            return;
        };
        match window.check(data, &input) {
            Err(result) => {
                let dev = result.device_id.clone();
                self.log_action(
                    "pair",
                    dev.as_deref(),
                    result.code.map_or(result.result, Code::as_str),
                );
                self.send_pair_result(result);
                self.publish_state();
            }
            Ok(cand) => {
                let (answer, rx) = oneshot::channel();
                let prompt = PairingPrompt {
                    device_id: cand.device_id.clone(),
                    device_name: cand.device_name.clone(),
                    email: cand.email.clone(),
                    user_agent: cand.user_agent.clone(),
                    code: cand.code.clone(),
                    expires_at_ms: window.expires_at_ms(),
                    answer,
                    via: PairVia::Link,
                };
                // Nobody to ask: dropping the prompt answers N.
                let _ = self.link.shared.local_tx.send(LocalEvent::Pairing(prompt));
                self.pending_pair = Some((cand, rx));
            }
        }
    }

    fn send_pair_result(&mut self, r: PairResult) {
        self.send_pair_result_via(r, PairVia::Link);
    }

    /// `pair_result` with its `via` (7.8.5: `"link"` for link pairing, `"amp"` for AMP).
    fn send_pair_result_via(&mut self, r: PairResult, via: PairVia) {
        let dev = r.device_id.clone();
        self.send(
            "pair_result",
            dev.as_deref(),
            envelope::pair_result_body(&r, via),
        );
    }

    fn on_pair_answer(&mut self, yes: bool) {
        let Some((cand, _)) = self.pending_pair.take() else {
            return;
        };
        if let Some(w) = self.window.as_mut() {
            w.consume();
        }
        if !yes {
            self.send_pair_result(PairResult {
                pairing_id: cand.pairing_id,
                device_id: Some(cand.device_id.clone()),
                result: "rejected",
                code: Some(Code::Rejected),
                tries_left: None,
                pinned_until_ms: None,
            });
            self.log_action("pair", Some(&cand.device_id), "rejected");
            self.publish_state();
            return;
        }
        let now = now_ms();
        let until = self.pin_device(
            &cand.device_id,
            &cand.device_pub,
            &cand.device_name,
            PairVia::Link,
            now,
        );
        self.send_pair_result(PairResult {
            pairing_id: cand.pairing_id,
            device_id: Some(cand.device_id.clone()),
            result: "accepted",
            code: None,
            tries_left: None,
            pinned_until_ms: Some(until),
        });
        self.log_action("pair", Some(&cand.device_id), "accepted");
        self.last_activity_ms = now;
        self.maybe_status(true);
        self.publish_state();
    }

    /// Pins a device for this user (7.7) and says so in the status: `pinned_until_ms`. A pin the
    /// file can't keep is still used for this session (the person is told).
    fn pin_device(
        &mut self,
        device_id: &str,
        device_pub: &[u8],
        name: &str,
        via: PairVia,
        now: i64,
    ) -> i64 {
        // A session-only pin lasts the session: its lifetime, or the longest pin without one.
        let session_end = self
            .expires_at_ms
            .unwrap_or(now + pairing::MAX_PIN_DAYS * pairing::DAY_MS);
        let until = pairing::pin_until(now, self.pin_days, session_end);
        let pin = StoredPin {
            device_id: device_id.to_owned(),
            device_pub: crate::remote::crypto::b64u(device_pub),
            name: name.to_owned(),
            user_id: self.user_id,
            paired_at_ms: now,
            pinned_until_ms: until,
            session_only: self.pin_days <= 0,
            via: Some(via),
        };
        let saved = self
            .link
            .pins()
            .and_then(|mut p| p.as_mut().map(|p| p.pin(pin, now)).unwrap_or(Ok(())));
        if let Err(e) = saved {
            self.link.notice(
                NoticeLevel::Error,
                format!("remote: the paired device could not be saved: {e}"),
            );
        }
        until
    }

    // -- Device approval through AMP (7.8, 8.5; #6276) ----------------------------------------

    fn spawn_amp(&mut self, f: impl std::future::Future<Output = ()> + Send + 'static) {
        self.tasks.retain(|t| !t.is_finished());
        self.tasks.push(tokio::spawn(f));
    }

    /// The harness's own credential for `/harness/v1/`: the OAuth login or the agent token.
    fn bearer_source(&self) -> Arc<dyn TokenSource> {
        Arc::clone(&self.deps().tokens)
    }

    /// `PUT /harness/v1/harnesses/:harness_id` with a fresh signed proof (8.5.1).
    fn spawn_publish(&mut self) {
        if self.amp.publishing {
            return;
        }
        self.amp.publishing = true;
        let setup = &self.deps().setup;
        let body = approval::identity_body(
            &self.key,
            &setup.host,
            &setup.os,
            &self.link.label(),
            self.link.mode(),
            now_ms(),
        );
        let (client, tokens, tx) = (
            self.client.clone(),
            self.bearer_source(),
            self.inbound_tx.clone(),
        );
        let harness_id = self.key.id().to_owned();
        self.spawn_amp(async move {
            let out = match tokens.oauth_token().await {
                Ok(t) => approval::publish(&client, &t, &harness_id, body).await,
                Err(e) => ApiOutcome::Failed(no_login(e)),
            };
            let _ = tx.send(Inbound::Published(out));
        });
    }

    /// Reads the device requests now, or as soon as the current read (or the first publish)
    /// answered. Nothing while this AMP has no `/harness/v1/`.
    fn want_device_requests(&mut self) {
        match self.amp.available {
            Some(true) if !self.amp.polling => self.spawn_poll(),
            Some(true) | None => self.amp.poll_again = true,
            Some(false) => {}
        }
    }

    fn spawn_poll(&mut self) {
        self.amp.polling = true;
        self.amp.poll_again = false;
        self.amp.poll_at_ms = None;
        let (client, tokens, tx) = (
            self.client.clone(),
            self.bearer_source(),
            self.inbound_tx.clone(),
        );
        let harness_id = self.key.id().to_owned();
        self.spawn_amp(async move {
            let out = match tokens.oauth_token().await {
                Ok(t) => approval::device_requests(&client, &t, &harness_id).await,
                Err(e) => ApiOutcome::Failed(no_login(e)),
            };
            let _ = tx.send(Inbound::DeviceRequests(out));
        });
    }

    /// Says once that this AMP has no `/harness/v1/` (13.1) and retries the publish slowly.
    fn amp_missing(&mut self) {
        let was = self.amp.available;
        self.amp.available = Some(false);
        self.amp.poll_again = false;
        self.amp.poll_at_ms = None;
        if !self.amp.told_missing || was == Some(true) {
            self.amp.told_missing = true;
            let text = approval::too_old_text(&self.deps().setup.api_base);
            tracing::warn!("{text}");
            self.link.notice(NoticeLevel::Warn, text);
        }
        self.amp.publish_at_ms =
            now_ms() + approval::jittered(approval::RETRY_EVERY).as_millis() as i64;
    }

    fn on_published(&mut self, out: ApiOutcome<()>) {
        self.amp.publishing = false;
        match out {
            ApiOutcome::Ok(()) => {
                self.amp.available = Some(true);
                self.amp.told_missing = false;
                self.amp.publish_at_ms = now_ms() + approval::PUBLISH_EVERY.as_millis() as i64;
                // The requests made while the identity wasn't there yet (or before this start).
                self.want_device_requests();
                if self.amp.poll_again && !self.amp.polling {
                    self.spawn_poll();
                }
            }
            ApiOutcome::Missing => self.amp_missing(),
            ApiOutcome::Failed(e) => {
                // AMP approval waits; nothing else does (8.5.1: best effort for a TUI, a daemon
                // retries). Paired devices and link pairing keep working.
                tracing::warn!(error = %e, "remote: the harness identity wasn't published to AMP");
                self.amp.publish_at_ms =
                    now_ms() + approval::jittered(approval::RETRY_EVERY).as_millis() as i64;
            }
        }
    }

    fn on_device_requests(&mut self, out: ApiOutcome<Vec<DeviceRequestRow>>) {
        self.amp.polling = false;
        match out {
            ApiOutcome::Ok(rows) => self.on_device_rows(rows),
            ApiOutcome::Missing => {
                self.amp_missing();
                return;
            }
            ApiOutcome::Failed(e) => {
                tracing::debug!(error = %e, "remote: the device requests couldn't be read");
                self.amp.poll_at_ms = Some(now_ms() + approval::POLL_EVERY.as_millis() as i64);
            }
        }
        if self.amp.poll_again {
            self.spawn_poll();
        }
    }

    /// Runs 7.8.5 on every request amp-api listed (oldest first).
    fn on_device_rows(&mut self, rows: Vec<DeviceRequestRow>) {
        let now = now_ms();
        let handled: std::collections::HashSet<String> = {
            let mut h = lock(&self.link.shared.amp_handled);
            h.retain(|_, at| now - *at < approval::HANDLED_FOR_MS);
            h.keys().cloned().collect()
        };
        let keyboard_only = self.link.device_approval() == approval::DeviceApproval::Keyboard;
        let mut open = false;
        let mut listed = std::collections::HashSet::new();
        for row in rows {
            listed.insert(row.request_id.clone());
            if handled.contains(&row.request_id) {
                continue;
            }
            let sid = self.session_id.clone();
            let live = [sid.as_str()];
            let ctx = envelope::DeviceRequestContext {
                now_ms: now,
                live_session_ids: &live,
                harness_id: self.key.id(),
                harness_user_id: self.user_id,
                row_user_id: row.user_id,
                expires_at_ms: row.expires_at_ms,
                already_handled: false,
            };
            let checked = envelope::check_device_request(&row.request, &row.sig, &ctx);
            match (row.state.as_str(), checked) {
                ("denied", Ok(_) | Err(Code::RequestExpired)) => self.amp_denied(&row),
                // A denied row that isn't this session's (or isn't sound) needs nothing.
                ("denied", Err(_)) => self.amp_handled(&row.request_id),
                ("pending" | "approved", Err(code)) => self.amp_failed(&row, code),
                // 7.8.4: this harness approves devices only by link pairing.
                ("pending" | "approved", Ok(_)) if keyboard_only => {
                    self.amp_failed(&row, Code::AmpApprovalDisabled)
                }
                ("pending", Ok(req)) => {
                    open = true;
                    self.amp_prompt(&row, &req);
                }
                ("approved", Ok(req)) => self.amp_approved(&row, &req),
                _ => {}
            }
        }
        // A prompt whose request amp-api no longer lists (expired, cancelled) or that this link
        // handled is over: dropping its end closes it in the TUI.
        let handled_now = lock(&self.link.shared.amp_handled).clone();
        self.amp
            .prompts
            .retain(|id, _| listed.contains(id) && !handled_now.contains_key(id));
        self.amp.poll_at_ms = (open || !self.amp.deciding.is_empty())
            .then(|| now + approval::POLL_EVERY.as_millis() as i64);
    }

    fn amp_handled(&mut self, request_id: &str) {
        {
            let mut handled = lock(&self.link.shared.amp_handled);
            handled.insert(request_id.to_owned(), now_ms());
            // A daemon remembers them across a restart (#6276 follow-up).
            if let Some(d) = &self.daemon
                && let Err(e) = d.store().save_handled(&handled)
            {
                tracing::warn!(error = %e, "remote: the handled device requests were not written");
            }
        }
        self.amp.prompts.remove(request_id);
        self.amp.prompted.remove(request_id);
    }

    /// Reports what this harness did with a request to amp-api in the background (`…/result`,
    /// signed with the harness key, #6322; best effort: logged).
    fn amp_report(&mut self, request_id: &str, result: approval::DeviceResult) {
        let (client, tokens) = (self.client.clone(), self.bearer_source());
        let rid = request_id.to_owned();
        let body = approval::device_result_body(&self.key, request_id, result, now_ms());
        self.spawn_amp(async move {
            let r = match tokens.oauth_token().await {
                Ok(t) => approval::report(&client, &t, &rid, body).await,
                Err(e) => Err(no_login(e)),
            };
            if let Err(e) = r {
                tracing::warn!(error = %e, ?result, "remote: a device request's result wasn't recorded in AMP");
            }
        });
    }

    /// Steps 1-7 failed: `failed` to amp-api and to the device.
    fn amp_failed(&mut self, row: &DeviceRequestRow, code: Code) {
        let device = row.member("device_id").map(str::to_owned);
        self.amp_handled(&row.request_id);
        self.amp_report(&row.request_id, approval::DeviceResult::Failed(code));
        self.send_pair_result_via(
            PairResult {
                pairing_id: row.request_id.clone(),
                device_id: device.clone(),
                result: "failed",
                code: Some(code),
                tries_left: None,
                pinned_until_ms: None,
            },
            PairVia::Amp,
        );
        self.log_action("device_request", device.as_deref(), code.as_str());
    }

    /// Denied (in AMP or at this keyboard): `rejected` to the device; amp-api is already final.
    fn amp_denied(&mut self, row: &DeviceRequestRow) {
        let device = row.member("device_id").map(str::to_owned);
        let asked = self.amp.prompts.contains_key(&row.request_id);
        self.amp_handled(&row.request_id);
        self.send_pair_result_via(
            PairResult {
                pairing_id: row.request_id.clone(),
                device_id: device.clone(),
                result: "rejected",
                code: Some(Code::Rejected),
                tries_left: None,
                pinned_until_ms: None,
            },
            PairVia::Amp,
        );
        if asked {
            let name = sanitize_name(row.member("device_name").unwrap_or_default());
            self.link.notice(
                NoticeLevel::Info,
                format!("The device request from \"{name}\" was denied in AMP."),
            );
        }
        self.log_action("device_request", device.as_deref(), "rejected");
    }

    /// Approved (in AMP or at this keyboard), steps 1-7 passed: pin it (`via: amp`), report
    /// `pinned`, `pair_result accepted`, and the `device_added` notice unless this keyboard
    /// approved it (7.8.5).
    fn amp_approved(&mut self, row: &DeviceRequestRow, req: &envelope::DeviceRequest) {
        let now = now_ms();
        let Some(device_pub) = crate::remote::crypto::b64u_decode(&req.device_pub) else {
            // check_device_request decoded it already.
            return self.amp_failed(row, Code::DeviceIdMismatch);
        };
        let name = sanitize_name(&req.device_name);
        let by_keyboard = self.amp.keyboard_approved.remove(&row.request_id);
        self.amp_handled(&row.request_id);
        let until = self.pin_device(&req.device_id, &device_pub, &name, PairVia::Amp, now);
        self.amp_report(
            &row.request_id,
            approval::DeviceResult::Pinned {
                pinned_until_ms: until,
            },
        );
        self.send_pair_result_via(
            PairResult {
                pairing_id: row.request_id.clone(),
                device_id: Some(req.device_id.clone()),
                result: "accepted",
                code: None,
                tries_left: None,
                pinned_until_ms: Some(until),
            },
            PairVia::Amp,
        );
        // The keyboard's own `y` was said in the chat already; anything else is announced.
        if !by_keyboard {
            let body = envelope::device_added_notice(&req.device_name, &device_pub);
            if let Some(text) = body.get("text").and_then(Value::as_str) {
                self.local_copy(NoticeLevel::Warn, text);
            }
            self.send("chat_event", None, body);
        }
        self.log_action("device_request", Some(&req.device_id), "accepted");
        self.last_activity_ms = now;
        self.maybe_status(true);
        self.publish_state();
    }

    /// The local transcript's copy of a notice this actor also sends to the viewers as a coded
    /// `chat_event`. A daemon (`amp-harness serve`) has no transcript of its own: its shell puts
    /// every link notice in the manager feed, which reaches the viewers a second time, without
    /// the code (#6346). So a daemon's viewers get only the coded one, and an interactive chat
    /// shows its copy without putting it in the feed (`local_only`, #6347).
    fn local_copy(&self, level: NoticeLevel, text: &str) {
        if self.link.mode() != HarnessMode::Daemon {
            self.link.local_notice(level, text.to_owned());
        }
    }

    /// A pending request that passed steps 1-7: in an interactive chat, ask at the keyboard once
    /// (7.8.4). A daemon only waits for AMP.
    fn amp_prompt(&mut self, row: &DeviceRequestRow, req: &envelope::DeviceRequest) {
        if self.link.mode() != HarnessMode::Interactive
            || self.amp.prompted.contains(&row.request_id)
            || self.amp.deciding.contains_key(&row.request_id)
        {
            return;
        }
        let fp = crate::remote::crypto::b64u_decode(&req.device_pub)
            .map(|raw| crate::remote::crypto::fingerprint_display(&raw))
            .unwrap_or_default();
        let (answer, rx) = oneshot::channel();
        let prompt = PairingPrompt {
            device_id: req.device_id.clone(),
            device_name: sanitize_name(&req.device_name),
            email: pairing::sanitize_for_terminal(&row.user_email, 254),
            user_agent: pairing::sanitize_for_terminal(&row.user_agent, 200),
            code: fp,
            expires_at_ms: row.expires_at_ms,
            answer,
            via: PairVia::Amp,
        };
        if self
            .link
            .shared
            .local_tx
            .send(LocalEvent::Pairing(prompt))
            .is_ok()
        {
            self.amp.prompted.insert(row.request_id.clone());
            self.amp.prompts.insert(row.request_id.clone(), rx);
        }
    }

    /// The keyboard's answers to AMP requests, and the slow timers (publish, 30 s read).
    fn amp_tick(&mut self, now: i64) {
        let mut answers = Vec::new();
        self.amp.prompts.retain(|id, rx| match rx.try_recv() {
            Ok(yes) => {
                answers.push((id.clone(), yes));
                false
            }
            Err(oneshot::error::TryRecvError::Empty) => true,
            // The TUI closed it unanswered (replaced, expired, remote off): AMP still can.
            Err(oneshot::error::TryRecvError::Closed) => false,
        });
        for (request_id, yes) in answers {
            self.keyboard_decision(request_id, yes);
        }
        if !self.amp.publishing && self.amp.publish_at_ms > 0 && now >= self.amp.publish_at_ms {
            self.spawn_publish();
        }
        if self.amp.poll_at_ms.is_some_and(|at| now >= at) {
            self.amp.poll_at_ms = None;
            self.want_device_requests();
        }
    }

    /// Sends the decision typed at this keyboard, signed with the harness key (8.5.3). Never for
    /// a daemon, and only for a request that passed steps 1-7 when it was asked.
    fn keyboard_decision(&mut self, request_id: String, yes: bool) {
        if self.link.mode() != HarnessMode::Interactive {
            return;
        }
        let decision = if yes {
            Decision::Approve
        } else {
            Decision::Deny
        };
        let proof = envelope::device_decision_body(&self.key, &request_id, decision, now_ms());
        self.amp.deciding.insert(request_id.clone(), String::new());
        let (client, tokens, tx) = (
            self.client.clone(),
            self.bearer_source(),
            self.inbound_tx.clone(),
        );
        self.spawn_amp(async move {
            let out = match tokens.oauth_token().await {
                Ok(t) => approval::decide(&client, &t, &request_id, decision, proof).await,
                Err(e) => Decided::Refused(no_login(e).message),
            };
            let _ = tx.send(Inbound::Decided(request_id, out));
        });
    }

    fn on_decided(&mut self, request_id: String, out: Decided) {
        self.amp.deciding.remove(&request_id);
        match out {
            Decided::Taken(Decision::Approve) => {
                self.amp.keyboard_approved.insert(request_id.clone());
            }
            Decided::Taken(Decision::Deny) => {}
            Decided::AlreadyDecided(state) => {
                // First decision wins (7.8.3): AMP's answer stands.
                self.link.notice(
                    NoticeLevel::Info,
                    format!(
                        "AMP had already answered that device request ({state}); its answer stands."
                    ),
                );
            }
            Decided::Refused(code) => {
                self.link.notice(
                    NoticeLevel::Warn,
                    format!(
                        "AMP didn't take the keyboard's answer to that device request ({code})."
                    ),
                );
            }
        }
        // The pin (or the rejection) follows from amp-api's state.
        self.want_device_requests();
    }

    async fn new_window(&mut self) -> Result<(String, i64), String> {
        if self.link.mode() == HarnessMode::Daemon {
            // 7.6 step 13 (#6347): no pairing window without a keyboard to answer it.
            return Err(DAEMON_PAIRING.to_owned());
        }
        let now = now_ms();
        let window = PairingWindow::new(now);
        self.client
            .open_pairing(
                &self.session_id,
                &self.token.get(),
                window.id(),
                window.expires_at_ms(),
            )
            .await
            .map_err(|e| format!("AMP refused the pairing window: {e}"))?;
        let link = pairing::pairing_link(
            &self.deps().setup.web_origin,
            &self.session_id,
            window.secret(),
            self.key.id(),
        );
        self.deps()
            .redactor
            .add_values([crate::remote::crypto::b64u(window.secret())]);
        let expires = window.expires_at_ms();
        // A pending y/N for the old secret is answered N.
        self.pending_pair = None;
        self.window = Some(window);
        self.window_link = Some(link.clone());
        self.publish_state();
        Ok((link, expires))
    }

    /// Aborts the link's tasks and waits (bounded) until they have stopped. `abort()` only takes
    /// effect at a task's next await, so a task in synchronous code (the poster writing the daemon
    /// record in `reserve()`) runs on until it gets there; awaiting the handle waits for that.
    async fn stop_tasks(&mut self) {
        let tasks = std::mem::take(&mut self.tasks);
        for t in &tasks {
            t.abort();
        }
        let all = futures::future::join_all(tasks);
        if tokio::time::timeout(TASK_STOP_WAIT, all).await.is_err() {
            tracing::warn!("remote: the link's tasks did not stop in time");
        }
    }

    /// Ends the session: `bye` and `DELETE` when the relay should hear it, then everything stops.
    /// A daemon stops for a restart (12.6): no `bye`, no `DELETE`. What the outbox holds goes
    /// out (bounded by `bye_wait`), the record is written with the relay's `accepted_through`,
    /// and the live record stays for the next process (its lock goes with this one).
    async fn suspend(&mut self) {
        self.flush_guard();
        let (done, rx) = oneshot::channel();
        if self.poster.send(PosterMsg::Flush(done)).is_ok() {
            let _ = tokio::time::timeout(self.tuning().bye_wait, rx).await;
        }
        // The poster may be inside a reserve() (synchronous, so abort() alone doesn't stop it):
        // the final save comes after it has stopped (#6335).
        self.stop_tasks().await;
        drop(self.live.take());
        if let Some(d) = &self.daemon
            && let Err(e) = d.save()
        {
            tracing::warn!(error = %e, "remote: the daemon session record was not written");
        }
        if let Some(u) = self.uploads.as_mut() {
            u.end();
        }
        self.log_action("suspend", None, "restart");
        *lock(&self.link.shared.control) = None;
        self.link.shared.state.send_replace(RemoteState::Off {
            reason: Some("suspended".to_owned()),
        });
    }

    async fn finish(&mut self, reason: &str, tell_relay: bool) {
        self.flush_guard();
        let mut late_end = false;
        if tell_relay {
            self.send("bye", None, json!({"reason": reason}));
            let (done, rx) = oneshot::channel();
            if self.poster.send(PosterMsg::Flush(done)).is_ok() {
                let _ = tokio::time::timeout(self.tuning().bye_wait, rx).await;
            }
            let delete_reason = match reason {
                "detached" | "idle" | "expired" => reason,
                _ => "harness_ended",
            };
            if let Err(e) = self
                .client
                .end(&self.session_id, &self.token.get(), delete_reason)
                .await
            {
                tracing::debug!(error = %e, "remote: DELETE failed");
                // #2396: the relay is out of reach (or the token lapsed during an outage).
                // Remote control is off here now; the relay hears it when it's back. An idle or
                // expired session needs nothing: the relay ends it by itself.
                // With no limits (#2424) the relay never ends it by itself: keep trying for
                // NO_LIMIT_PENDING_MS.
                let until_ms = [self.expires_at_ms, self.idle_deadline()]
                    .into_iter()
                    .flatten()
                    .min()
                    .unwrap_or(now_ms() + NO_LIMIT_PENDING_MS);
                if pending_ends::outcome(&e) == pending_ends::Outcome::Retry
                    && matches!(delete_reason, "harness_ended" | "detached")
                    && until_ms > now_ms()
                {
                    let end = PendingEnd {
                        api_base: self.deps().setup.api_base.clone(),
                        session_id: self.session_id.clone(),
                        harness_id: self.key.id().to_owned(),
                        reason: delete_reason.to_owned(),
                        until_ms,
                    };
                    match lock(&self.link.shared.pending).add(end, now_ms()) {
                        Ok(()) => late_end = true,
                        Err(e) => {
                            tracing::warn!(error = %e, "remote: the pending end was not saved")
                        }
                    }
                }
            }
        }
        // Stopped before the daemon record goes, so a reserve() still running in the poster
        // can't write it back after drop_session (#6335).
        self.stop_tasks().await;
        // Ended here (or its end is a pending end now): nothing is left behind (#2424).
        if let Some(record) = self.live.take() {
            record.release();
        }
        // A daemon's session is over: the next start registers a new one (12.6).
        if let Some(d) = &self.daemon {
            d.store().drop_session();
        }
        if !self.queue.is_empty() {
            self.clear_queue();
            self.push_queue_event();
        }
        // Uploads in progress or ready and unsent go with the remote session (5.9.5).
        if let Some(u) = self.uploads.as_mut() {
            u.end();
        }
        if let Ok(mut pins) = self.link.pins()
            && let Some(p) = pins.as_mut()
        {
            p.end_session();
        }
        self.log_action("end", None, reason);
        *lock(&self.link.shared.control) = None;
        let text = end_notice(
            reason,
            self.idle_timeout_ms,
            self.expires_at_ms.map(|t| (t - self.started_at_ms).max(0)),
        );
        self.link.notice(NoticeLevel::Info, text);
        if late_end {
            self.link.notice(
                NoticeLevel::Warn,
                "AMP's relay couldn't be reached, so AMP still lists this remote session; the \
                 harness tells it the session ended once the relay is back (or the next time it \
                 starts).",
            );
        }
        self.link.shared.state.send_replace(RemoteState::Off {
            reason: Some(reason.to_owned()),
        });
        if late_end {
            self.link.retry_pending_ends();
        }
    }
}

/// The remote session's uploads (5.9.5) under `<state>/uploads`, `<state>` being the pin
/// file's directory (`<state>/remote-devices.json`); `None` without a pin file (nothing is kept
/// on disk, so `attach` isn't advertised). The chat session's directory is [`uploads_chat_id`]'s,
/// followed again before each upload and prompt ([`Actor::follow_chat_uploads`]).
fn uploads_for(deps: &RemoteDeps, remote_session_id: &str) -> Option<Uploads> {
    let state = deps.pins.as_ref()?.parent()?;
    if state.as_os_str().is_empty() {
        return None;
    }
    Some(Uploads::new(
        &state.join(uploads::UPLOADS_DIR),
        &uploads_chat_id(deps, remote_session_id),
    ))
}

/// The chat's uploads directory name: the stem of the session file the chat writes now (its id;
/// the policy's own directory is built from the same file, [`uploads::session_uploads_dir`]),
/// else the remote session's id (`--no-session`: the link tells the host to fence that one).
fn uploads_chat_id(deps: &RemoteDeps, remote_session_id: &str) -> String {
    deps.host
        .session_file()
        .and_then(|f| f.file_stem().map(|s| s.to_string_lossy().into_owned()))
        .unwrap_or_else(|| remote_session_id.to_owned())
}

/// `p` made absolute against the working directory (the pin file's directory normally is).
fn absolute_path(p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_owned()
    } else {
        std::env::current_dir()
            .map(|d| d.join(p))
            .unwrap_or_else(|_| p.to_owned())
    }
}

/// A device's name for the terminal and the pin (7.5 step 13's sanitising), as link pairing
/// keeps it.
fn sanitize_name(name: &str) -> String {
    pairing::sanitize_for_terminal(name, 64)
}

/// An error for a `/harness/v1/` call made without a login.
fn no_login(e: String) -> RelayError {
    RelayError {
        status: 0,
        code: None,
        message: e,
        body: Box::new(Value::Null),
    }
}

/// How long a missed end is retried when the session has no limit (#2424): the relay never ends
/// such a session by itself, so the end is worth sending for as long as a device stays trusted.
pub const NO_LIMIT_PENDING_MS: i64 = 30 * 24 * 3600 * 1000;

/// Whether a command stream error says the session is gone for good: the relay's own `404
/// not_found`. A bare 404, or an answer that isn't the relay's, is a relay that isn't there right
/// now (#2424: the relay's kill switch pauses a session, it doesn't end it).
fn session_gone(e: &RelayError) -> bool {
    e.status == 404 && e.code.as_deref() == Some("not_found")
}

/// What the person is told when remote control ends, one sentence per end reason (protocol 12.2).
/// `idle_timeout_ms` and `lifetime_ms` are the org's limits, when it set them (#2424). Each reason
/// has its own words (#2455): losing access to the project is not a Revoke all. A reason this
/// harness doesn't know yet (a newer AMP) is named as it is.
/// The notice for the end reason `token_revoked` (12.2): the agent token the session used was
/// revoked. A daemon (`serve`) retries slowly after it, as for a refused token (13.1).
pub const TOKEN_REVOKED_NOTICE: &str = "Remote control turned off: the agent token it used was revoked in AMP. Set a new \
     AMP_AGENT_TOKEN.";

fn end_notice(reason: &str, idle_timeout_ms: Option<i64>, lifetime_ms: Option<i64>) -> String {
    match reason {
        "idle" => format!(
            "Remote control turned off after {} without remote activity. That is the \
             organization's limit.",
            human_duration(idle_timeout_ms.unwrap_or(0))
        ),
        "expired" => format!(
            "Remote control turned off: {} since it was turned on (the organization's limit).",
            human_duration(lifetime_ms.unwrap_or(0))
        ),
        "detached" => "Remote control turned off from the paired device (detach).".to_owned(),
        "harness_ended" => "Remote control is off.".to_owned(),
        "disconnected" => "Remote control turned off from the web app (Disconnect).".to_owned(),
        "revoked" => {
            "Remote control turned off: all remote sessions were revoked in AMP.".to_owned()
        }
        "access_lost" => {
            "Remote control ended: you no longer have access to this project.".to_owned()
        }
        "deactivated" => "Remote control ended: your AMP account was deactivated.".to_owned(),
        "policy_off" => "Remote control turned off by the organization's setting.".to_owned(),
        "killed" => "Remote control ended: an AMP admin ended this session.".to_owned(),
        // 12.2 (#6251, #6305).
        "token_revoked" => TOKEN_REVOKED_NOTICE.to_owned(),
        "superseded" => "Remote control ended: this harness started a newer remote session, \
                         which replaced this one."
            .to_owned(),
        "unproven" => "Remote control turned off: AMP never got a signed message from this \
                       harness within 2 minutes of turning it on. Turn it on again with /remote."
            .to_owned(),
        other => format!("Remote control turned off ({other})."),
    }
}

/// `30 minutes`, `1 hour`, `45 seconds`.
fn human_duration(ms: i64) -> String {
    let s = ms / 1000;
    let (n, unit) = if s >= 3600 && s % 3600 == 0 {
        (s / 3600, "hour")
    } else if s >= 60 {
        (s / 60, "minute")
    } else {
        (s, "second")
    };
    format!("{n} {unit}{}", if n == 1 { "" } else { "s" })
}

/// The session file's history entries (6.6.1). No file (`--no-session`) or none yet (the chat has
/// had no turn) is an empty history, not an error.
fn read_history(
    file: Option<&std::path::Path>,
) -> Result<Vec<crate::chat_event::HistoryEntry>, String> {
    let Some(path) = file else {
        return Ok(Vec::new());
    };
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(crate::chat_event::session_history_entries(&text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn cap(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Appends `line` to `path` (mode 0600).
fn append_private(path: &std::path::Path, line: &str) {
    use std::io::Write as _;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    if let Ok(mut f) = opts.open(path) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// Batches events (about every 100 ms, ≤ 64 / 2 MiB a batch) from the outbox and posts them in
/// order, keeping each one until the relay has accepted it. The outbox is shared with the actor,
/// so events keep arriving (and the oldest are dropped past its limits) while a post waits on
/// an outage (#2438).
struct Poster {
    client: RelayClient,
    session_id: String,
    token: ConnectToken,
    every: Duration,
    inbound: mpsc::UnboundedSender<Inbound>,
    outbox: Arc<Mutex<Outbox>>,
    wake: Arc<tokio::sync::Notify>,
    /// A daemon's record: `accepted_through` follows the relay's answers (12.6).
    daemon: Option<Arc<DaemonSession>>,
}

/// How long ending or suspending a session waits for its aborted tasks to stop. They stop at
/// their next await; only a write in progress (milliseconds) can hold one up.
const TASK_STOP_WAIT: Duration = Duration::from_secs(1);
const BATCH_EVENTS: usize = 64;
const BATCH_BYTES: usize = 2 * 1024 * 1024 - 64;

impl Poster {
    async fn run(self, mut rx: mpsc::UnboundedReceiver<PosterMsg>) {
        let mut flushes: Vec<oneshot::Sender<()>> = Vec::new();
        let mut retry = Duration::from_millis(250);
        loop {
            // Wait for something to send.
            if lock(&self.outbox).is_empty() {
                tokio::select! {
                    _ = self.wake.notified() => {}
                    msg = rx.recv() => match msg {
                        // The event a flush follows (`bye`) may have arrived with it.
                        Some(PosterMsg::Flush(done)) if lock(&self.outbox).is_empty() => {
                            let _ = done.send(());
                            continue;
                        }
                        Some(PosterMsg::Flush(done)) => flushes.push(done),
                        None => return,
                    },
                }
            }
            // Gather for one batch interval.
            let deadline = tokio::time::Instant::now() + self.every;
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(PosterMsg::Flush(done)) => flushes.push(done),
                    None => return,
                },
                _ = tokio::time::sleep_until(deadline) => {}
            }
            loop {
                let batch = lock(&self.outbox).next_batch(BATCH_EVENTS, BATCH_BYTES);
                if batch.envelopes.is_empty() {
                    break;
                }
                match self
                    .client
                    .post_events(&self.session_id, &self.token.get(), &batch.envelopes)
                    .await
                {
                    Ok(a) => {
                        if lock(&self.outbox).accepted(a.accepted_through) {
                            let _ = self.inbound.send(Inbound::Resync);
                        }
                        if let Some(d) = &self.daemon {
                            d.accepted(a.accepted_through);
                        }
                        retry = Duration::from_millis(250);
                    }
                    Err(e) if e.status == 409 => {
                        // seq_gap: drop what the relay already has, resend from there.
                        let through = e
                            .body
                            .get("accepted_through")
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        {
                            let mut outbox = lock(&self.outbox);
                            if outbox.accepted(through) {
                                let _ = self.inbound.send(Inbound::Resync);
                            }
                            let expected = e.body.get("expected_seq").and_then(Value::as_i64);
                            if expected
                                .is_some_and(|x| outbox.first_unaccepted().is_some_and(|s| s > x))
                            {
                                // The relay lost events we no longer hold (a failover): it takes
                                // the next batch as a new start (section 11), so drop nothing more.
                                tracing::debug!("remote: the relay's buffer starts over");
                            }
                        }
                        tokio::time::sleep(retry).await;
                        retry = (retry * 2).min(Duration::from_secs(5));
                    }
                    Err(e) if e.ended_reason().is_some() => {
                        let _ = self
                            .inbound
                            .send(Inbound::Fatal(e.ended_reason().unwrap_or_default(), None));
                        return;
                    }
                    Err(e) if e.status == 429 => {
                        // Over the session's event byte rate (#2390): wait as told, keep the batch.
                        let told = e
                            .body
                            .get("retry_after_s")
                            .and_then(Value::as_u64)
                            .unwrap_or(1)
                            .clamp(1, 30);
                        tokio::time::sleep(Duration::from_secs(told).max(retry)).await;
                        retry = (retry * 2).min(Duration::from_secs(5));
                    }
                    Err(e) if e.status == 401 => {
                        let _ = self.inbound.send(Inbound::TokenExpired);
                        tokio::time::sleep(retry).await;
                        retry = (retry * 2).min(Duration::from_secs(5));
                    }
                    Err(e) if e.status == 400 || e.status == 413 => {
                        // A bug on one side: end remote with a local notice (section 8.2).
                        let _ = self.inbound.send(Inbound::Fatal(
                            "bad_batch".into(),
                            Some(format!(
                                "remote control stopped: AMP refused an event ({e})"
                            )),
                        ));
                        return;
                    }
                    Err(_) => {
                        // Network trouble: keep the batch and try again. New events wait in
                        // the outbox, within its limits.
                        tokio::time::sleep(retry).await;
                        retry = (retry * 2).min(Duration::from_secs(5));
                    }
                }
                // A flush asked for meanwhile is answered once the outbox is empty.
                while let Ok(PosterMsg::Flush(done)) = rx.try_recv() {
                    flushes.push(done);
                }
            }
            for f in flushes.drain(..) {
                let _ = f.send(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// #2838: `busy` is a running manager reply (a wake turn is one), never running workers.
    #[test]
    fn busy_is_the_managers_reply_not_its_workers() {
        let idle_with_workers = HostStatus {
            busy: false,
            workers_running: 4,
            ..HostStatus::default()
        };
        assert!(!reply_busy(&idle_with_workers, false));
        let replying = HostStatus {
            busy: true,
            ..idle_with_workers.clone()
        };
        assert!(reply_busy(&replying, false));
        // The link saw the reply (or a wake turn) start before the host's status caught up.
        assert!(reply_busy(&idle_with_workers, true));
        assert!(reply_busy(&replying, true));
        assert!(!reply_busy(&HostStatus::default(), false));
    }

    /// #2455: every end reason has its own words; losing project access isn't a Revoke all.
    /// 5.9.4: the chosen option as `Chose: <label>`, the text, or both with the label first.
    #[test]
    fn answer_text_puts_the_label_first() {
        assert_eq!(answer_text(Some("Stripe"), None).unwrap(), "Chose: Stripe");
        assert_eq!(answer_text(None, Some("use B")).unwrap(), "use B");
        assert_eq!(
            answer_text(Some("Stripe"), Some("cheaper")).unwrap(),
            "Chose: Stripe\n\ncheaper"
        );
        assert_eq!(answer_text(None, None), None);
    }

    #[test]
    fn end_notice_per_reason() {
        assert_eq!(
            end_notice("access_lost", None, None),
            "Remote control ended: you no longer have access to this project."
        );
        assert_eq!(
            end_notice("deactivated", None, None),
            "Remote control ended: your AMP account was deactivated."
        );
        assert_eq!(
            end_notice("revoked", None, None),
            "Remote control turned off: all remote sessions were revoked in AMP."
        );
        let revoked = end_notice("token_revoked", None, None);
        assert!(
            revoked.contains("agent token") && revoked.contains("AMP_AGENT_TOKEN"),
            "{revoked}"
        );
        assert_eq!(
            end_notice("idle", Some(30 * 60_000), None),
            "Remote control turned off after 30 minutes without remote activity. That is the \
             organization's limit."
        );
        assert_eq!(
            end_notice("expired", None, Some(3_600_000)),
            "Remote control turned off: 1 hour since it was turned on (the organization's limit)."
        );
        let reasons = [
            "idle",
            "expired",
            "detached",
            "harness_ended",
            "disconnected",
            "revoked",
            "access_lost",
            "deactivated",
            "policy_off",
            "killed",
            "token_revoked",
            "superseded",
            "unproven",
        ];
        let texts: std::collections::HashSet<String> =
            reasons.iter().map(|r| end_notice(r, None, None)).collect();
        assert_eq!(texts.len(), reasons.len(), "two reasons share a sentence");
        for r in reasons {
            assert!(
                !end_notice(r, None, None).contains(&format!("({r})")),
                "{r} falls through to the generic text"
            );
        }
        assert_eq!(
            end_notice("something_new", None, None),
            "Remote control turned off (something_new)."
        );
    }

    fn refused(status: u16, code: &str, body: Value) -> RelayError {
        RelayError {
            status,
            code: Some(code.to_owned()),
            message: String::new(),
            body: Box::new(body),
        }
    }

    /// #2399 (N5): what the person is told when a token refresh is refused, and when not.
    #[test]
    fn refused_refresh_notices() {
        let now = 1_800_000_000_000;
        let ahead = refused(400, "stale_ts", json!({"now_ms": now - 75_000}));
        let text = refused_refresh_notice(&ahead, now, 10 * 60_000).unwrap();
        assert!(text.contains("clock is 75 s ahead of AMP's"), "{text}");
        assert!(text.contains("in about 10 min"), "{text}");
        let behind = refused(400, "stale_ts", json!({"now_ms": now + 3 * 3_600_000}));
        let text = refused_refresh_notice(&behind, now, 30_000).unwrap();
        assert!(text.contains("clock is 180 min behind AMP's"), "{text}");
        assert!(text.contains("remote control stops now"), "{text}");
        let unknown = refused(400, "stale_ts", json!({}));
        assert!(
            refused_refresh_notice(&unknown, now, 0)
                .unwrap()
                .contains("more than a minute off")
        );
        for code in ["bad_signature", "wrong_harness"] {
            let status = if code == "bad_signature" { 403 } else { 400 };
            let text = refused_refresh_notice(&refused(status, code, json!({})), now, 0).unwrap();
            assert!(text.contains(code) && text.contains("/remote"), "{text}");
        }
        // A retry's own replay, policy, login and outages are handled elsewhere (or retried).
        for (status, code) in [
            (400, "replayed_nonce"),
            (403, "remote_disabled"),
            (401, "unauthenticated"),
            (503, "relay_unavailable"),
            (429, "rate_limited"),
        ] {
            assert_eq!(
                refused_refresh_notice(&refused(status, code, json!({})), now, 0),
                None,
                "{code}"
            );
        }
    }
}

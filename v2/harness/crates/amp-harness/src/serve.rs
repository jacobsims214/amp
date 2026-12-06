//! `amp-harness serve`: the manager chat as a headless daemon (AMP #6259, protocol.md 12.6).
//!
//! The same engine as the chat ([`crate::chat`]): the session is built by
//! [`crate::session::build`] exactly as the chat builds it (background worker dispatch, a JSONL
//! session, the offline retry), and handed to the same [`amp_tui::Shell`]. Only the terminal is
//! gone: instead of [`amp_tui::terminal::run`], [`drive`] feeds the shell its agent events, its
//! run results and its 120 ms poll tick, and nothing is ever drawn.
//!
//! - **No terminal needed, none read.** stdin is never read (a closed or `/dev/null` stdin is
//!   fine) and stdout is never a screen. Nothing is refused for lack of a TTY.
//! - **Input only from remote control.** Remote control is turned on at start (the daemon's start
//!   is the local action, R-M2) through the shell's own `/remote`, and turned on again with a
//!   backoff whenever it is off (a detach, an org limit, AMP unreachable). When it can't be used
//!   at all here (`AMP_HARNESS_DISABLE_REMOTE=1`, a `[remote] enabled = false`, no OAuth login),
//!   the daemon says why in its log and keeps running: the switch may be a test's, and the
//!   manager's background workers still report.
//!   With an agent token (`AMP_AGENT_TOKEN`, #6278) no stored login is needed. When AMP refuses
//!   that token (revoked, expired, mistyped) or its relay is too old for one, retrying soon won't
//!   help: the daemon tries again every 10 minutes (±20%) instead, and logs a `serve`
//!   `remote_refused` line at most once an hour (#6280, protocol 13.1).
//! - **Structured logs on stdout**, one JSON object per line, `{"type": ...}`; fields may be
//!   added, never renamed or removed:
//!   - `serve`: lifecycle (`event`: `starting`, `ready`, `stopping`, `stopped`), with `mode:
//!     "daemon"`, the role, model, cwd, project, state dir and session file on `ready`.
//!   - `remote`: each state change of the link (`off` with its `reason`, `starting`, `on` with
//!     `session_id`, `online`, `viewers`, `devices`, `pairing_link_open`). The pairing link itself
//!     carries a one-time secret and is never logged.
//!   - `chat_event`: every numbered [`amp_core::chat_event::ChatEvent`] of the manager's feed
//!     (`seq`, `at_ms`, `event`), the stream the remote page renders, except the per-token
//!     `text_delta` / `thinking_delta` (the `message_end` carries the text). Secret values the
//!     harness knows (environment, provider keys) are redacted.
//! - **State:** `$XDG_STATE_HOME/amp-harness` (else `~/.local/state/amp-harness`), as for every
//!   command; a daemon points `XDG_STATE_HOME` (and `XDG_CONFIG_HOME` for the file credential
//!   store) at its persistent volume (12.6).
//! - **Restarts keep the session (12.6, #6282):** the remote session is recorded in
//!   `<state>/remote-daemon.json` (with its seq ceiling) and the commands' per-device `last_seq` in
//!   `<state>/remote-daemon-seq.json` ([`amp_core::remote::daemon`]). The next start reopens the
//!   recorded chat session file (`chat_session`; a new one, with a notice, only when it is missing
//!   or can't be reopened) and resumes the same remote session with a token refresh, so viewers
//!   find it again with its history. Only when the relay says the session is gone does it register
//!   a new one (`mode: "daemon"`; the relay then supersedes the old one).
//! - **Stopping (#6284):** SIGTERM, SIGHUP or Ctrl-C winds down within one bound,
//!   `AMP_HARNESS_STOP_TIMEOUT` seconds ([`STOP_TIMEOUT_DEFAULT`]): the turn in progress is
//!   checkpointed (stopped, and its session file completed, as quitting the chat does), workers
//!   are cancelled and reported, and when that takes too long their tickets are handed back to
//!   ready. Then remote control is suspended: the events held go out, and the session stays live
//!   on the relay ("Agent offline") for the next start, with no bye and no DELETE. It shuts the
//!   MCP hub down and exits 0, also when the bound passed (`stopped` then says `timed_out`). A
//!   second signal skips the wait for workers.
//! - **Health (#6284):** the daemon keeps `<state>/serve-status.json` up to date (its phase, and
//!   remote control `linked`, `unlinked`, `refused` or `disabled`, rewritten every
//!   [`STATUS_EVERY`]). `amp-harness serve --health` reads it, prints one JSON line and exits 0
//!   only while the daemon is ready, linked, and the file is fresh: a container `HEALTHCHECK`.
//!
//! Pairing a new device needs an approval this daemon can't give from a keyboard, so it opens no
//! pairing window and makes no pairing link (protocol 7.6 step 13, #6347: `pairing_link_open` is
//! false, and the chat says once that devices are approved in AMP); devices paired before keep
//! working. A device is approved in AMP instead (protocol 7.8, #6276): the link runs in daemon mode, so it
//! never asks at a keyboard and never signs a device decision.

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use amp_core::{
    chat_event::ChatEvent,
    manager_feed::FeedEntry,
    remote::{RemoteLink, RemoteState, daemon::DaemonStore, redact::Redactor},
};
use amp_tui::{Shell, shell::QuitOutcome};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc::UnboundedReceiver, watch};

use crate::{
    chat,
    conn::{self, CliError, ConnArgs},
    run::StopSignals,
    server_cmd::Switcher,
    session,
};

/// The shell's tick, as the terminal loop's.
const TICK: Duration = Duration::from_millis(120);
/// The first wait before turning remote control on again, and its cap (doubling in between).
const REMOTE_RETRY_FIRST: Duration = Duration::from_secs(5);
const REMOTE_RETRY_MAX: Duration = Duration::from_secs(300);
/// The wait after AMP refused the agent token (#6280, 13.1), jittered ±20% at each try.
const REFUSED_RETRY: Duration = amp_core::remote::device_approval::RETRY_EVERY;
/// At most one `remote_refused` log line this often while the token stays refused.
const REFUSED_LOG_EVERY: Duration = Duration::from_secs(3600);
/// The whole wind-down after a stop signal, unless `AMP_HARNESS_STOP_TIMEOUT` (seconds) says
/// otherwise. A container's stop grace (`docker stop -t`, compose `stop_grace_period`) should be
/// a few seconds longer.
pub const STOP_TIMEOUT_DEFAULT: Duration = Duration::from_secs(25);
const STOP_TIMEOUT_ENV: &str = "AMP_HARNESS_STOP_TIMEOUT";
/// What the wind-down keeps, out of its bound, for after the wait for the turn and the workers:
/// handing unfinished tickets back (`amp_tui::shell::RELEASE_BOUND`), suspending remote control
/// (its flush is bounded by the link's `bye_wait`) and closing the MCP servers.
const DETACH_RESERVE: Duration = Duration::from_secs(8);
/// The status file, in the state dir.
pub const STATUS_FILE: &str = "serve-status.json";
/// How often the daemon rewrites the status file while nothing changes.
pub const STATUS_EVERY: Duration = Duration::from_secs(10);
/// A status file not rewritten for this long belongs to a daemon that is hung or gone.
pub const STATUS_STALE: Duration = Duration::from_secs(45);

#[derive(Args, Debug)]
pub struct ServeArgs {
    #[command(flatten)]
    conn: ConnArgs,
    /// The role to serve (default: the manager).
    #[arg(long)]
    role: Option<String>,
    /// Working directory for the agent's tools (default: the current directory).
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// Keep the transcript in memory instead of a JSONL file under
    /// $XDG_STATE_HOME/amp-harness/sessions/<role>/.
    #[arg(long)]
    no_session: bool,
    /// Don't serve: report the running daemon's health from its status file in the state dir
    /// (one JSON line) and exit 0 only while it is ready and linked to remote control. For a
    /// container HEALTHCHECK.
    #[arg(long)]
    health: bool,
}

/// One log line on stdout.
fn log(value: &Value) {
    if let Ok(line) = serde_json::to_string(value) {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    }
}

fn lifecycle(event: &str, more: Value) -> Value {
    let mut v = json!({"type": "serve", "event": event, "mode": "daemon"});
    if let (Some(obj), Value::Object(more)) = (v.as_object_mut(), more) {
        obj.extend(more);
    }
    v
}

/// The `chat_event` log line for `entry`, `None` for the per-token deltas.
fn chat_event_line(entry: &FeedEntry, redactor: &Redactor) -> Option<String> {
    if matches!(
        entry.event,
        ChatEvent::TextDelta { .. } | ChatEvent::ThinkingDelta { .. }
    ) {
        return None;
    }
    let line = serde_json::to_string(&json!({
        "type": "chat_event",
        "seq": entry.seq,
        "at_ms": entry.at_ms,
        "event": entry.event,
    }))
    .ok()?;
    Some(redactor.redact(&line))
}

/// The `remote` log line for `state`. Never the pairing link (a one-time secret).
fn remote_line(state: &RemoteState) -> Value {
    match state {
        RemoteState::Off { reason } => json!({"type": "remote", "state": "off", "reason": reason}),
        RemoteState::Starting => json!({"type": "remote", "state": "starting"}),
        RemoteState::On(on) => json!({
            "type": "remote",
            "state": "on",
            "session_id": on.session_id,
            "online": on.online,
            "viewers": on.viewers,
            "devices": on.devices,
            "pairing_link_open": on.link.is_some(),
            "expires_at_ms": on.expires_at_ms,
            "idle_deadline_ms": on.idle_deadline_ms,
        }),
    }
}

/// Logs the feed until it closes. Started before the shell gets the feed, so nothing is missed.
async fn log_feed(mut rx: broadcast::Receiver<FeedEntry>, redactor: Redactor) {
    loop {
        match rx.recv().await {
            Ok(entry) => {
                if let Some(line) = chat_event_line(&entry, &redactor) {
                    let mut out = std::io::stdout().lock();
                    let _ = writeln!(out, "{line}");
                    let _ = out.flush();
                }
            }
            Err(broadcast::error::RecvError::Lagged(n)) => {
                log(&json!({"type": "serve", "event": "log_lagged", "skipped": n}));
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

/// Logs each remote state change until the link goes away.
async fn log_remote(mut rx: watch::Receiver<RemoteState>) {
    log(&remote_line(&rx.borrow_and_update().clone()));
    while rx.changed().await.is_ok() {
        let state = rx.borrow_and_update().clone();
        log(&remote_line(&state));
    }
}

/// The secrets the log redacts: the environment's, the agent token's and the providers' keys.
fn redactor(rt: &Arc<amp_core::agent::Runtime>) -> Redactor {
    let redactor = Redactor::new();
    redactor.add_env(std::env::vars());
    // `main` took AMP_AGENT_TOKEN out of the environment (8.4.3), so `vars()` no longer has it.
    if let Some(token) = amp_mcp::agent_token_env().filter(|t| !t.trim().is_empty()) {
        redactor.add_values([token.trim()]);
    }
    let rt = Arc::clone(rt);
    redactor.add_source(Arc::new(move || {
        amp_core::providers::secret_values(
            &rt.current_models(),
            &amp_core::providers::SystemKeys::from_env(),
        )
    }));
    redactor
}

/// config.toml's text, for the `[manager]` settings (`--config` / `--config-dir` apply).
fn config_text() -> Option<String> {
    conn::config_paths()
        .user_file
        .and_then(|p| std::fs::read_to_string(p).ok())
}

pub async fn run(args: ServeArgs) -> Result<(), CliError> {
    if args.health {
        return health();
    }
    let mut signals =
        StopSignals::install().map_err(|e| CliError::new(format!("signal handlers: {e}")))?;
    log(&lifecycle(
        "starting",
        json!({"version": env!("CARGO_PKG_VERSION"), "pid": std::process::id()}),
    ));

    // 12.6: the daemon's state (on its volume) and the chat session its remote session records.
    let state_dir = amp_core::agent::state_dir(&|k| std::env::var(k).ok());
    let mut status = StatusFile::new(state_dir.as_deref());
    status.write();
    let store = state_dir.clone().map(DaemonStore::new);
    let (mut resume, mut chat_notice) = recorded_chat(store.as_ref(), args.no_session);
    let request = |resume: Option<PathBuf>| session::SessionRequest {
        conn: &args.conn,
        role: args.role.as_deref(),
        cwd: args.cwd.as_deref(),
        memory: args.no_session,
        // As the chat: AMP unreachable at start is retried in the background.
        allow_offline: true,
        wait_mcp: false,
        // Nobody to ask: untrusted repo MCP servers are skipped with a warning.
        ask_trust: false,
        // As the chat: workers run in the background while the manager keeps taking prompts.
        dispatch: session::CHAT_DISPATCH,
        // No person at a keyboard: every self-management write is denied, as in `run -p`.
        confirmer: None,
        // The same chat after a restart, so history continues (12.6).
        resume,
    };
    let (session, session_resumed) = loop {
        let built = tokio::select! {
            s = session::build(request(resume.clone())) => s,
            signal = signals.recv() => {
                return Err(CliError::new(format!("stopped while starting ({signal})")));
            }
        };
        match (built, resume.take()) {
            (Ok(s), r) => break (s, r.is_some()),
            // The recorded chat can't be reopened (another cwd, a live writer, damaged): a new
            // chat session, said in a notice.
            (Err(e), Some(path)) => {
                let text = format!(
                    "The daemon's chat session {} could not be reopened ({e}); a new chat \
                     session was started.",
                    path.display()
                );
                log(&lifecycle(
                    "chat_session_not_resumed",
                    json!({"reason": e.to_string()}),
                ));
                chat_notice = Some(text);
            }
            (Err(e), None) => return Err(e),
        }
    };
    let settings = args.conn.settings()?;
    let redactor = redactor(&session.rt);
    status.redactor = redactor.clone();

    let marker_warning = chat::marker_warning(&session).await;
    let info = chat::shell_info(&session, marker_warning.as_deref());
    let models = chat::model_choices(
        &session.rt.current_models(),
        &session.rt.current_providers(),
    );
    let (mut shell, mut done) = Shell::new(session.agent.harness.clone(), info, models);
    // The log reads the feed from its first event: subscribed before the shell writes to it.
    let feed_log = tokio::spawn(log_feed(session.feed.subscribe(), redactor));
    shell.set_feed(Some(Arc::clone(&session.feed)));
    let _feed_flusher = session.feed.spawn_flusher();
    shell.set_role_caps(session.agent.resolved.caps);
    for w in session.rt.current_models().load_warnings() {
        shell.view().add_warning(&format!("warning: {w}"));
    }
    // The chat's [manager] settings, from the same env and config.toml.
    let env = |k: &str| std::env::var(k).ok();
    let config = config_text();
    shell.set_auto_resume(
        amp_core::approval_wait::resolve_auto_resume(&env, config.as_deref())
            .map_err(CliError::usage)?,
    );
    shell.set_wake_on_worker_end(
        amp_core::approval_wait::resolve_wake_on_worker_end(&env, config.as_deref())
            .map_err(CliError::usage)?,
    );
    let (wake_limit, wake_window) =
        chat::wake_limit_from(&env, config.as_deref()).map_err(CliError::usage)?;
    shell.set_wake_limit(wake_limit, wake_window);
    // No browser and no clipboard here: `/remote open` says so (the desktop stays off).
    shell.set_opener(Arc::new(|_url: &str| {
        Err("amp-harness serve does not open a browser".to_owned())
    }));
    if let Some(text) = &chat_notice {
        shell.notifier().notice(text);
    }
    shell.set_supervisor(session.supervisor.clone());
    if let Some(reporter) = &session.reporter {
        let notes = shell.notifier();
        reporter.set_notice(Arc::new(move |text: &str| notes.notice(text)));
    }
    // AMP #2802: what a dead harness process on this machine dispatched is handed back.
    if let Some(sup) = session.supervisor.clone() {
        let notes = shell.notifier();
        tokio::spawn(async move {
            for release in sup
                .release_orphans_within(amp_core::supervisor::ORPHAN_RELEASE_TIMEOUT)
                .await
            {
                let text = release.notice();
                if release.result.is_ok() {
                    notes.notice(text);
                } else {
                    notes.error(text);
                }
            }
        });
    }
    let project_id = session.project.as_ref().map(|p| p.project_id);
    let project_marker = session
        .project
        .as_ref()
        .and_then(|p| crate::relink::parent_note(p, &session.cwd));
    let switcher = Arc::new(
        Switcher::new(
            args.conn.clone(),
            settings.clone(),
            Arc::clone(&session.rt),
            Arc::clone(&session.agent.harness),
            Arc::clone(&session.agent.policy),
            session.project.clone(),
            true,
        )
        .await,
    );
    shell.set_server_control(Arc::clone(&switcher) as Arc<dyn amp_tui::ServerControl>);
    let connected = Arc::new(AtomicBool::new(session.offline.is_none()));
    status.connected = Some(Arc::clone(&connected));
    if let Some(e) = &session.offline {
        shell.view().add_error(&format!(
            "{} The daemon keeps retrying (the manager gets its AMP tools once connected).",
            conn::connect_message(&settings.url, Some(&settings.auth), e)
        ));
        tokio::spawn(chat::retry_offline(
            Arc::clone(&switcher),
            shell.notifier(),
            Arc::clone(&connected),
        ));
    }
    for line in crate::trust_cmd::warnings(&session.rt.repo_untrusted()) {
        shell.view().add_warning(&line);
    }
    for u in session.rt.mcp_hub.untrusted() {
        shell.view().add_warning(&format!(
            "MCP server `{}` not started: {}",
            u.name,
            u.reason()
        ));
    }
    tokio::spawn(chat::forward_mcp_events(
        session.mcp_events,
        shell.notifier(),
    ));
    shell.set_meta(chat::start_meta_with(
        settings.clone(),
        project_id,
        project_marker,
    ));

    // Remote control: the only way in.
    let remote = crate::remote::build(
        &session.rt,
        &session.feed,
        project_id,
        &settings,
        // #6258 (protocol 6.6.7): a 24/7 daemon answers history from its session file too.
        Arc::new(crate::remote::WithSessionFile {
            host: shell.remote_host(),
            file: Arc::new(std::sync::Mutex::new(session.agent.session_file.clone())),
            policy: Some(Arc::clone(&session.agent.policy)),
        }),
    )
    .await;
    let (link, remote_log) = match &remote {
        Ok((link, warning)) => {
            // AMP is the only way a new device is approved here: no keyboard question, and no
            // decision is ever signed (protocol 7.8.4, #6276).
            link.set_mode(amp_core::remote::envelope::HarnessMode::Daemon);
            // 12.6: the same remote session after a restart (unless `--no-session`: no chat
            // file to reopen, so nothing to resume either).
            if let Some(store) = store.clone().filter(|_| !args.no_session) {
                link.set_daemon_store(store);
            }
            link.retry_pending_ends();
            shell.set_remote(Ok(link.clone()), warning.clone());
            (
                Some(link.clone()),
                Some(tokio::spawn(log_remote(link.state()))),
            )
        }
        Err(why) => {
            shell.set_remote(Err(why.clone()), None);
            status.set_remote(remote_status(None, Some(why)));
            (None, None)
        }
    };

    log(&lifecycle(
        "ready",
        json!({
            "role": session.agent.role.id,
            "model": session.agent.resolved.model_ref(),
            "cwd": session.cwd,
            "project_id": project_id,
            "state_dir": session.rt.state_dir,
            "session_file": session.agent.session_file,
            "chat_session_resumed": session_resumed,
            "amp": if session.offline.is_none() { "connected" } else { "offline" },
            "remote": match &remote {
                Ok(_) => json!({"available": true}),
                Err(why) => json!({"available": false, "reason": why}),
            },
        }),
    ));
    status.phase = Phase::Ready;
    status.write();

    let hub = Arc::clone(&session.rt.mcp_hub);
    let mut events = session.events;
    let signal = drive(
        &mut shell,
        &mut events,
        &mut done,
        link.as_ref(),
        &mut signals,
        &mut status,
    )
    .await;
    let bound = stop_timeout(&|k| std::env::var(k).ok());
    log(&lifecycle(
        "stopping",
        json!({"signal": signal, "timeout_s": bound.as_secs_f64()}),
    ));
    status.phase = Phase::Stopping;
    status.write();

    let started = tokio::time::Instant::now();
    let shell_ref = &mut shell;
    let wound = wind_down(
        bound,
        // As quitting the chat: the turn in progress stopped and its session file completed
        // (the checkpoint the next start resumes from), workers cancelled and their reports
        // waited for. A second signal, or the bound minus the reserve, skips that wait (the
        // workers' tickets are then handed back to ready).
        |quit_by| async move {
            let quit = shell_ref
                .quit(
                    &mut events,
                    &mut done,
                    async {
                        tokio::select! {
                            _ = signals.recv() => {}
                            () = tokio::time::sleep_until(quit_by) => {}
                        }
                    },
                    |_| {},
                )
                .await;
            match quit {
                QuitOutcome::Skipped | QuitOutcome::TimedOut => shell_ref.live_tickets(),
                QuitOutcome::Idle | QuitOutcome::Settled => Vec::new(),
            }
        },
        // 12.6: a stop is a restart to come: what the outbox holds goes out, the session stays
        // live, no bye, no DELETE.
        async {
            if let Some(link) = &link {
                link.suspend().await;
            }
        },
        async { hub.shutdown().await },
    )
    .await;
    if let Some(task) = remote_log {
        task.abort();
    }
    // Let the feed's last events reach the log, then stop it.
    shell.poll();
    tokio::time::sleep(Duration::from_millis(50)).await;
    feed_log.abort();
    status.phase = Phase::Stopped;
    if let Some(link) = &link {
        status.set_remote(remote_status(Some(&link.current()), None));
    }
    status.write();
    log(&lifecycle(
        "stopped",
        json!({
            "signal": signal,
            "unreported_tickets": wound.unreported.unwrap_or_default(),
            "timed_out": wound.timed_out,
            "took_ms": u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
        }),
    ));
    if wound.timed_out {
        // Something did not stop within the bound: don't let the runtime's own shutdown wait on
        // it past the container's grace. Exit 0 all the same (the stop was asked for).
        std::process::exit(0);
    }
    Ok(())
}

/// The stop bound: `AMP_HARNESS_STOP_TIMEOUT` (whole or fractional seconds, at least 1), else
/// [`STOP_TIMEOUT_DEFAULT`].
fn stop_timeout(env: &dyn Fn(&str) -> Option<String>) -> Duration {
    env(STOP_TIMEOUT_ENV)
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 1.0 && *s <= 86_400.0)
        .map_or(STOP_TIMEOUT_DEFAULT, Duration::from_secs_f64)
}

/// What [`wind_down`] did.
#[derive(Debug)]
struct WoundDown<T> {
    /// `quit`'s result, `None` when the bound cut it off.
    unreported: Option<T>,
    /// A step was cut off by the bound.
    timed_out: bool,
}

/// Runs the stop's three steps within `bound` from now. `quit` is told when to stop waiting
/// (the bound minus [`DETACH_RESERVE`], so detaching keeps its time) and is cut off at the
/// bound; `suspend` and then `shutdown` run even after a cut-off, each with what is left (at
/// least a second, so the outbox gets its flush), and the whole never takes more than the bound
/// plus two seconds.
async fn wind_down<T, Q, QF, S, H>(
    bound: Duration,
    quit: Q,
    suspend: S,
    shutdown: H,
) -> WoundDown<T>
where
    Q: FnOnce(tokio::time::Instant) -> QF,
    QF: std::future::Future<Output = T>,
    S: std::future::Future<Output = ()>,
    H: std::future::Future<Output = ()>,
{
    let start = tokio::time::Instant::now();
    let deadline = start + bound;
    let quit_by = start + bound.saturating_sub(DETACH_RESERVE);
    let unreported = tokio::time::timeout_at(deadline, quit(quit_by)).await.ok();
    let mut timed_out = unreported.is_none();
    let left = |floor: Duration| {
        tokio::time::Instant::now()
            + deadline
                .saturating_duration_since(tokio::time::Instant::now())
                .max(floor)
    };
    timed_out |= tokio::time::timeout_at(left(Duration::from_secs(1)), suspend)
        .await
        .is_err();
    timed_out |= tokio::time::timeout_at(left(Duration::from_secs(1)), shutdown)
        .await
        .is_err();
    WoundDown {
        unreported,
        timed_out,
    }
}

/// The daemon's phase in the status file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Starting,
    Ready,
    Stopping,
    Stopped,
}

/// `<state>/serve-status.json`: what `serve --health` reads. No secret goes in it (the off
/// reason is redacted as the log is).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Status {
    pid: u32,
    version: String,
    phase: Phase,
    /// `linked`, `unlinked`, `refused` (AMP refused the agent token: an operator must act) or
    /// `disabled` (remote control can't be used here at all).
    remote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    /// `connected` or `offline` (AMP unreachable, retried in the background).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    amp: Option<String>,
    started_at_ms: u64,
    updated_at_ms: u64,
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The remote fields of the status: (`remote`, `reason`, `session_id`). `state` is the link's,
/// `None` when there is no link (`unavailable` says why).
fn remote_status(
    state: Option<&RemoteState>,
    unavailable: Option<&str>,
) -> (&'static str, Option<String>, Option<String>) {
    match state {
        None => ("disabled", unavailable.map(str::to_owned), None),
        Some(RemoteState::On(on)) => ("linked", None, Some(on.session_id.clone())),
        Some(RemoteState::Starting) => ("unlinked", Some("starting".to_owned()), None),
        Some(RemoteState::Off { reason }) => match off_kind(reason.as_deref()) {
            Off::Refused(r) => ("refused", Some(r), None),
            Off::Other => ("unlinked", reason.clone(), None),
        },
    }
}

/// Keeps the status file: written at each change, and every [`STATUS_EVERY`] so its age tells a
/// live daemon from a hung or dead one. Without a state dir it writes nothing.
struct StatusFile {
    path: Option<PathBuf>,
    status: Status,
    phase: Phase,
    redactor: Redactor,
    connected: Option<Arc<AtomicBool>>,
    written: Option<tokio::time::Instant>,
    /// The last write failed (and was logged).
    failing: bool,
}

impl StatusFile {
    fn new(state_dir: Option<&Path>) -> Self {
        let now = unix_ms();
        Self {
            path: state_dir.map(|d| d.join(STATUS_FILE)),
            status: Status {
                pid: std::process::id(),
                version: env!("CARGO_PKG_VERSION").to_owned(),
                phase: Phase::Starting,
                remote: "unlinked".to_owned(),
                reason: Some("starting".to_owned()),
                session_id: None,
                amp: None,
                started_at_ms: now,
                updated_at_ms: now,
            },
            phase: Phase::Starting,
            redactor: Redactor::new(),
            connected: None,
            written: None,
            failing: false,
        }
    }

    fn set_remote(
        &mut self,
        (remote, reason, session_id): (&'static str, Option<String>, Option<String>),
    ) {
        self.status.remote = remote.to_owned();
        self.status.reason = reason.map(|r| self.redactor.redact(&r));
        self.status.session_id = session_id;
    }

    /// Rewrites the file when something changed or [`STATUS_EVERY`] passed.
    fn tick(&mut self, link: Option<&RemoteLink>, now: tokio::time::Instant) {
        let before = self.status.clone();
        if let Some(link) = link {
            self.set_remote(remote_status(Some(&link.current()), None));
        }
        let changed = before != self.current();
        if changed || self.written.is_none_or(|at| now >= at + STATUS_EVERY) {
            self.write();
        }
    }

    /// The status as it would be written now (but for the time).
    fn current(&self) -> Status {
        let mut s = self.status.clone();
        s.phase = self.phase;
        s.amp = self.connected.as_ref().map(|c| {
            if c.load(Ordering::Relaxed) {
                "connected"
            } else {
                "offline"
            }
            .to_owned()
        });
        s.updated_at_ms = self.status.updated_at_ms;
        s
    }

    /// Writes the file (temp file, then rename, so a reader never sees half of it).
    fn write(&mut self) {
        self.status = self.current();
        self.status.updated_at_ms = unix_ms();
        self.written = Some(tokio::time::Instant::now());
        let Some(path) = &self.path else { return };
        match write_status(path, &self.status) {
            Ok(()) => self.failing = false,
            // Said once per failing spell, not every few seconds.
            Err(e) if !self.failing => {
                self.failing = true;
                log(&lifecycle(
                    "status_not_written",
                    json!({"path": path, "error": e.to_string()}),
                ));
            }
            Err(_) => {}
        }
    }
}

fn write_status(path: &Path, status: &Status) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let body = serde_json::to_vec(status).map_err(std::io::Error::other)?;
    std::fs::write(&tmp, body)?;
    std::fs::rename(&tmp, path)
}

/// What `serve --health` reports for `status` (`None`: no file, or not readable) at `now_ms`,
/// and whether that is healthy: ready, linked and fresh.
fn health_report(status: Option<&Status>, now_ms: u64) -> (Value, bool) {
    let Some(s) = status else {
        return (
            json!({"type": "health", "healthy": false, "status": "missing"}),
            false,
        );
    };
    let age_ms = now_ms.saturating_sub(s.updated_at_ms);
    let stale = u128::from(age_ms) > STATUS_STALE.as_millis();
    let word = match s.phase {
        Phase::Stopped => "stopped",
        _ if stale => "stale",
        Phase::Starting => "starting",
        Phase::Stopping => "stopping",
        Phase::Ready => s.remote.as_str(),
    };
    let healthy = word == "linked";
    let mut v = json!({
        "type": "health",
        "healthy": healthy,
        "status": word,
        "phase": s.phase,
        "remote": s.remote,
        "pid": s.pid,
        "version": s.version,
        "age_ms": age_ms,
    });
    if let Some(obj) = v.as_object_mut() {
        for (k, val) in [
            ("reason", s.reason.clone()),
            ("session_id", s.session_id.clone()),
            ("amp", s.amp.clone()),
        ] {
            if let Some(val) = val {
                obj.insert(k.to_owned(), Value::String(val));
            }
        }
    }
    (v, healthy)
}

/// `serve --health`: one JSON line from the status file; exit 0 only when healthy.
fn health() -> Result<(), CliError> {
    let path = amp_core::agent::state_dir(&|k| std::env::var(k).ok()).map(|d| d.join(STATUS_FILE));
    let status = path
        .as_ref()
        .and_then(|p| std::fs::read(p).ok())
        .and_then(|b| serde_json::from_slice::<Status>(&b).ok());
    let (mut report, healthy) = health_report(status.as_ref(), unix_ms());
    if let (Some(obj), Some(p)) = (report.as_object_mut(), &path) {
        obj.insert("file".to_owned(), json!(p));
    }
    log(&report);
    if healthy {
        Ok(())
    } else {
        Err(CliError::silent(1))
    }
}

/// The chat session file the recorded remote session names (12.6), to reopen, and the notice
/// to give when it names one that is gone.
fn recorded_chat(
    store: Option<&DaemonStore>,
    no_session: bool,
) -> (Option<PathBuf>, Option<String>) {
    if no_session {
        return (None, None);
    }
    let Some(path) = store
        .and_then(DaemonStore::load)
        .and_then(|r| r.chat_session)
        .map(PathBuf::from)
    else {
        return (None, None);
    };
    if path.is_file() {
        (Some(path), None)
    } else {
        let text = format!(
            "The daemon's chat session {} is missing; a new chat session was started.",
            path.display()
        );
        (None, Some(text))
    }
}

/// The headless loop: what [`amp_tui::terminal::run`]'s event loop does, minus the terminal.
/// Turns remote control on now and again (with a backoff) while it is off. Returns the signal
/// that ended it.
async fn drive(
    shell: &mut Shell,
    events: &mut UnboundedReceiver<rpi_agent::AgentEvent>,
    done: &mut UnboundedReceiver<amp_tui::shell::RunDone>,
    link: Option<&RemoteLink>,
    signals: &mut StopSignals,
    status: &mut StatusFile,
) -> &'static str {
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut retry = RemoteRetry::new(tokio::time::Instant::now());
    let mut refused_log = RefusedLog::default();
    loop {
        tokio::select! {
            signal = signals.recv() => return signal,
            Some(event) = events.recv() => shell.handle_event(&event),
            Some(result) = done.recv() => {
                while let Ok(event) = events.try_recv() {
                    shell.handle_event(&event);
                }
                shell.finish_run(result);
            }
            _ = ticker.tick() => {
                shell.view().tick();
                shell.poll();
                // Remote `slash` commands the poll handed over (#6266).
                shell.run_remote_commands().await;
                status.tick(link, tokio::time::Instant::now());
                if let Some(link) = link {
                    let now = tokio::time::Instant::now();
                    let off = off(link);
                    if let Some(Off::Refused(reason)) = &off
                        && refused_log.due(now)
                    {
                        log(&lifecycle(
                            "remote_refused",
                            json!({
                                "reason": reason,
                                "retry_every_s": REFUSED_RETRY.as_secs(),
                            }),
                        ));
                    }
                    if off.is_none() {
                        refused_log = RefusedLog::default();
                    }
                    if retry.due(
                        off.as_ref().map(Off::refused),
                        now,
                        amp_core::remote::device_approval::jittered(REFUSED_RETRY),
                    ) {
                        // The chat's own `/remote`: its reply lands in a later `poll`.
                        shell.submit("/remote").await;
                    }
                }
            }
        }
    }
}

/// Why the link is off.
#[derive(Debug, Clone, PartialEq)]
enum Off {
    /// Not on yet, detached, AMP unreachable, an org limit: retried with the doubling backoff.
    Other,
    /// AMP refused the agent token, or the relay is too old for one (13.1): retried slowly.
    Refused(String),
}

impl Off {
    fn refused(&self) -> bool {
        matches!(self, Off::Refused(_))
    }
}

/// `None` while the link is on or registering, else why it is off.
fn off(link: &RemoteLink) -> Option<Off> {
    match link.current() {
        RemoteState::Off { reason } => Some(off_kind(reason.as_deref())),
        _ => None,
    }
}

/// Classifies an off reason. The texts are `amp_core::remote::device_approval`'s
/// (`agent_token_refused_text`, `agent_token_refresh_refused_text`), `/remote`'s for a 401 on
/// `AMP_AGENT_TOKEN` while asking AMP who you are (`remote::whoami_error_text`), and the end
/// reason `token_revoked` (#6345): a revoked token can't come back, so none of them is retried
/// every few seconds. A test here pins them, so a wording change there fails it.
fn off_kind(reason: Option<&str>) -> Off {
    match reason {
        Some(r)
            if r == "token_revoked"
                || r.contains("refused the agent token")
                || r.contains("too old for agent tokens")
                || r.contains(crate::remote::AGENT_TOKEN_REFUSED_MARK) =>
        {
            let r = if r == "token_revoked" {
                amp_core::remote::link::TOKEN_REVOKED_NOTICE
            } else {
                r
            };
            Off::Refused(r.to_owned())
        }
        _ => Off::Other,
    }
}

/// When to log that the token is refused: at once, then at most every [`REFUSED_LOG_EVERY`].
#[derive(Default)]
struct RefusedLog {
    last: Option<tokio::time::Instant>,
}

impl RefusedLog {
    fn due(&mut self, now: tokio::time::Instant) -> bool {
        if self.last.is_some_and(|last| now < last + REFUSED_LOG_EVERY) {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// When to turn remote control on again: at once the first time, then after a wait that doubles
/// from [`REMOTE_RETRY_FIRST`] to [`REMOTE_RETRY_MAX`] while it stays off, back to the first wait
/// once it was on. While AMP refuses the agent token, [`REFUSED_RETRY`] (jittered) after the last
/// try instead.
struct RemoteRetry {
    next: tokio::time::Instant,
    wait: Duration,
    last_try: Option<tokio::time::Instant>,
    /// The jittered [`REFUSED_RETRY`] drawn at the last try.
    refused_wait: Duration,
}

impl RemoteRetry {
    fn new(now: tokio::time::Instant) -> Self {
        Self {
            next: now,
            wait: REMOTE_RETRY_FIRST,
            last_try: None,
            refused_wait: REFUSED_RETRY,
        }
    }

    /// Whether to try now. `refused` is `None` while the link is on or registering, else whether
    /// it is off because AMP refused the agent token. `refused_wait` is the (jittered) wait after
    /// this try should the token be refused.
    fn due(
        &mut self,
        refused: Option<bool>,
        now: tokio::time::Instant,
        refused_wait: Duration,
    ) -> bool {
        let Some(refused) = refused else {
            // On or registering: the next time it goes off, wait the first wait.
            self.wait = REMOTE_RETRY_FIRST;
            self.next = now + REMOTE_RETRY_FIRST;
            return false;
        };
        let next = match (refused, self.last_try) {
            (true, Some(last)) => last + self.refused_wait,
            _ => self.next,
        };
        if now < next {
            return false;
        }
        self.last_try = Some(now);
        self.refused_wait = refused_wait;
        self.next = now + self.wait;
        self.wait = (self.wait * 2).min(REMOTE_RETRY_MAX);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deltas_are_not_logged_and_secrets_are_redacted() {
        let redactor = Redactor::new();
        redactor.add_env([(
            "OPENROUTER_API_KEY".to_owned(),
            "sk-or-secret-0001".to_owned(),
        )]);
        let delta = FeedEntry {
            seq: 1,
            at_ms: 5,
            event: ChatEvent::TextDelta {
                message_id: "m".into(),
                delta: "hi".into(),
            },
        };
        assert_eq!(chat_event_line(&delta, &redactor), None);
        let notice: ChatEvent = serde_json::from_value(json!({
            "type": "notice", "level": "info", "text": "key sk-or-secret-0001 stored"
        }))
        .unwrap();
        let line = chat_event_line(
            &FeedEntry {
                seq: 2,
                at_ms: 6,
                event: notice,
            },
            &redactor,
        )
        .unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["type"], "chat_event");
        assert_eq!(v["seq"], 2);
        assert_eq!(v["event"]["type"], "notice");
        assert!(!line.contains("sk-or-secret-0001"), "{line}");
    }

    #[test]
    fn the_remote_line_never_carries_the_pairing_link() {
        let on = RemoteState::On(amp_core::remote::RemoteOn {
            session_id: "s1".into(),
            link: Some("https://amp/sessions/s1#p=SECRET&h=h1".into()),
            link_expires_at_ms: Some(1),
            viewers: 1,
            devices: 2,
            online: true,
            expires_at_ms: None,
            idle_deadline_ms: None,
            queue_len: 0,
            fingerprint: "fp".into(),
        });
        let line = remote_line(&on);
        assert_eq!(line["state"], "on");
        assert_eq!(line["pairing_link_open"], true);
        assert!(!line.to_string().contains("SECRET"), "{line}");
        assert_eq!(
            remote_line(&RemoteState::Off {
                reason: Some("detached".into())
            })["reason"],
            "detached"
        );
    }

    #[test]
    fn the_stop_timeout_comes_from_the_environment_within_sane_limits() {
        let env = |v: Option<&'static str>| {
            move |k: &str| {
                (k == STOP_TIMEOUT_ENV)
                    .then_some(v)
                    .flatten()
                    .map(str::to_owned)
            }
        };
        assert_eq!(stop_timeout(&env(None)), STOP_TIMEOUT_DEFAULT);
        assert_eq!(stop_timeout(&env(Some("40"))), Duration::from_secs(40));
        assert_eq!(
            stop_timeout(&env(Some(" 2.5 "))),
            Duration::from_millis(2500)
        );
        for bad in ["0", "0.5", "-3", "soon", "NaN", "inf", "1e9"] {
            assert_eq!(stop_timeout(&env(Some(bad))), STOP_TIMEOUT_DEFAULT, "{bad}");
        }
    }

    /// #6284: whatever hangs, the wind-down ends within the bound plus the two detach floors,
    /// and still runs the suspend (the outbox flush) and the shutdown after a cut-off.
    #[tokio::test]
    async fn the_wind_down_is_bounded_even_when_every_step_hangs() {
        let start = tokio::time::Instant::now();
        let ran = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (r1, r2) = (Arc::clone(&ran), Arc::clone(&ran));
        let wound = wind_down(
            Duration::from_secs(2),
            |_quit_by| std::future::pending::<Vec<u64>>(),
            async move {
                r1.lock().unwrap().push("suspend");
                std::future::pending::<()>().await;
            },
            async move {
                r2.lock().unwrap().push("shutdown");
                std::future::pending::<()>().await;
            },
        )
        .await;
        let took = start.elapsed();
        assert!(wound.timed_out);
        assert!(wound.unreported.is_none());
        assert_eq!(*ran.lock().unwrap(), ["suspend", "shutdown"]);
        assert!(took >= Duration::from_secs(2), "{took:?}");
        assert!(took < Duration::from_millis(4500), "{took:?}");
    }

    /// The quit step is told to stop waiting at the bound minus the reserve, and a wind-down
    /// that keeps to it is not a time-out.
    #[tokio::test]
    async fn the_quit_step_stops_waiting_before_the_reserve() {
        let start = tokio::time::Instant::now();
        let bound = DETACH_RESERVE + Duration::from_secs(1);
        let wound = wind_down(
            bound,
            |quit_by| async move {
                tokio::time::sleep_until(quit_by).await;
                vec![7_u64]
            },
            async {},
            async {},
        )
        .await;
        let took = start.elapsed();
        assert!(!wound.timed_out);
        assert_eq!(wound.unreported, Some(vec![7]));
        assert!(
            took >= Duration::from_secs(1) && took < Duration::from_secs(3),
            "{took:?}"
        );
    }

    #[test]
    fn remote_status_says_linked_unlinked_refused_or_disabled() {
        let on = RemoteState::On(amp_core::remote::RemoteOn {
            session_id: "s1".into(),
            link: None,
            link_expires_at_ms: None,
            viewers: 0,
            devices: 0,
            online: true,
            expires_at_ms: None,
            idle_deadline_ms: None,
            queue_len: 0,
            fingerprint: "fp".into(),
        });
        assert_eq!(
            remote_status(Some(&on), None),
            ("linked", None, Some("s1".into()))
        );
        assert_eq!(
            remote_status(Some(&RemoteState::Starting), None).0,
            "unlinked"
        );
        let off = |r: &str| RemoteState::Off {
            reason: Some(r.into()),
        };
        assert_eq!(
            remote_status(Some(&off("AMP unreachable")), None),
            ("unlinked", Some("AMP unreachable".into()), None)
        );
        assert_eq!(remote_status(Some(&off("suspended")), None).0, "unlinked");
        let refused = amp_core::remote::device_approval::agent_token_refresh_refused_text(
            "aat_abcdef0123456789xxxxxxxxxxxxxxxxxxxx",
        );
        assert_eq!(remote_status(Some(&off(&refused)), None).0, "refused");
        assert_eq!(
            remote_status(None, Some("AMP_HARNESS_DISABLE_REMOTE=1")),
            (
                "disabled",
                Some("AMP_HARNESS_DISABLE_REMOTE=1".into()),
                None
            )
        );
    }

    fn status(phase: Phase, remote: &str, updated_at_ms: u64) -> Status {
        Status {
            pid: 42,
            version: "0".into(),
            phase,
            remote: remote.into(),
            reason: None,
            session_id: None,
            amp: Some("connected".into()),
            started_at_ms: 0,
            updated_at_ms,
        }
    }

    #[test]
    fn health_is_ok_only_while_ready_linked_and_fresh() {
        let now = 1_000_000;
        let fresh = now - 5_000;
        let stale = now - u64::try_from(STATUS_STALE.as_millis()).unwrap() - 1;
        for (s, word, ok) in [
            (Some(status(Phase::Ready, "linked", fresh)), "linked", true),
            (
                Some(status(Phase::Ready, "unlinked", fresh)),
                "unlinked",
                false,
            ),
            (
                Some(status(Phase::Ready, "refused", fresh)),
                "refused",
                false,
            ),
            (
                Some(status(Phase::Ready, "disabled", fresh)),
                "disabled",
                false,
            ),
            (Some(status(Phase::Ready, "linked", stale)), "stale", false),
            (
                Some(status(Phase::Starting, "unlinked", fresh)),
                "starting",
                false,
            ),
            (
                Some(status(Phase::Stopping, "linked", fresh)),
                "stopping",
                false,
            ),
            (
                Some(status(Phase::Stopped, "unlinked", stale)),
                "stopped",
                false,
            ),
            (None, "missing", false),
        ] {
            let (v, healthy) = health_report(s.as_ref(), now);
            assert_eq!((v["status"].as_str().unwrap(), healthy), (word, ok), "{v}");
            assert_eq!(v["healthy"], ok);
        }
    }

    /// The file the daemon writes is what `--health` reads, and the off reason is redacted.
    #[test]
    fn the_status_file_round_trips_and_is_redacted() {
        let dir = std::env::temp_dir().join(format!("amp-serve-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut file = StatusFile::new(Some(&dir));
        file.redactor.add_values(["sekrit-value-0001"]);
        file.set_remote(("unlinked", Some("AMP said sekrit-value-0001".into()), None));
        file.phase = Phase::Ready;
        file.write();
        let read: Status =
            serde_json::from_slice(&std::fs::read(dir.join(STATUS_FILE)).unwrap()).unwrap();
        assert_eq!(read.phase, Phase::Ready);
        assert_eq!(read.remote, "unlinked");
        assert!(
            !read.reason.as_deref().unwrap().contains("sekrit"),
            "{read:?}"
        );
        let (v, healthy) = health_report(Some(&read), unix_ms());
        assert_eq!(v["status"], "unlinked");
        assert!(!healthy);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// [`REFUSED_RETRY`] scaled by `f`.
    fn w(f: f64) -> Duration {
        REFUSED_RETRY.mul_f64(f)
    }

    #[test]
    fn remote_is_turned_on_at_once_then_with_a_doubling_backoff() {
        let t0 = tokio::time::Instant::now();
        let mut r = RemoteRetry::new(t0);
        let off = Some(false);
        assert!(r.due(off, t0, w(1.0)), "at start");
        assert!(!r.due(off, t0 + Duration::from_secs(4), w(1.0)));
        assert!(r.due(off, t0 + Duration::from_secs(5), w(1.0)));
        // Next wait is 10 s from that try.
        assert!(!r.due(off, t0 + Duration::from_secs(14), w(1.0)));
        assert!(r.due(off, t0 + Duration::from_secs(15), w(1.0)));
        // On: the backoff resets; off again waits the first wait.
        let t1 = t0 + Duration::from_secs(100);
        assert!(!r.due(None, t1, w(1.0)));
        assert!(!r.due(off, t1 + Duration::from_secs(1), w(1.0)));
        assert!(r.due(off, t1 + REMOTE_RETRY_FIRST, w(1.0)));
    }

    /// #6280 (13.1): a refused agent token is tried again 10 minutes (±20%) after the last try,
    /// not on the doubling backoff; once AMP takes a token again the backoff is back.
    #[test]
    fn a_refused_token_is_retried_every_ten_minutes_with_jitter() {
        let t0 = tokio::time::Instant::now();
        let mut r = RemoteRetry::new(t0);
        // The first try draws a short wait (-20%): 480 s.
        assert!(r.due(Some(false), t0, w(0.8)));
        let refused = Some(true);
        assert!(!r.due(refused, t0 + Duration::from_secs(5), w(1.2)));
        assert!(!r.due(refused, t0 + Duration::from_secs(479), w(1.2)));
        assert!(r.due(refused, t0 + Duration::from_secs(480), w(1.2)));
        // That try drew +20%: 720 s.
        let t1 = t0 + Duration::from_secs(480);
        assert!(!r.due(refused, t1 + Duration::from_secs(719), w(1.0)));
        assert!(r.due(refused, t1 + Duration::from_secs(720), w(1.0)));
        // A new token works: on, then off for another reason waits the first wait.
        let t2 = t1 + Duration::from_secs(2000);
        assert!(!r.due(None, t2, w(1.0)));
        assert!(!r.due(Some(false), t2 + Duration::from_secs(4), w(1.0)));
        assert!(r.due(Some(false), t2 + REMOTE_RETRY_FIRST, w(1.0)));
    }

    /// #6345: the agent token is revoked while remote control is on. The session ends
    /// `token_revoked`, and every `/remote` after it fails with whoami's 401 text: serve tries
    /// at most once at the end, then waits the refused-token wait (at least 8 min), never the
    /// 5-10 s backoff.
    #[test]
    fn a_revoked_agent_token_is_not_retried_every_few_seconds() {
        let t0 = tokio::time::Instant::now();
        let mut r = RemoteRetry::new(t0);
        assert!(r.due(Some(false), t0, w(1.0)));
        // On for an hour, then AMP ends the session.
        let on = t0 + Duration::from_secs(5);
        assert!(!r.due(None, on, w(1.0)));
        let ended = on + Duration::from_secs(3600);
        let revoked = off_kind(Some("token_revoked"));
        assert!(revoked.refused());
        assert!(r.due(Some(revoked.refused()), ended, w(0.8)));
        // That try's whoami got a 401 on AMP_AGENT_TOKEN.
        let text =
            crate::remote::tests::refused_whoami_text(&crate::remote::tests::agent_token_auth());
        let refused = Some(off_kind(Some(&text)).refused());
        assert_eq!(refused, Some(true), "{text}");
        let mut tries = 0;
        for s in 1..480 {
            if r.due(refused, ended + Duration::from_secs(s), w(0.8)) {
                tries += 1;
            }
        }
        assert_eq!(
            tries, 0,
            "retried within 8 minutes of a refused agent token"
        );
        assert!(r.due(refused, ended + Duration::from_secs(480), w(0.8)));
        assert!(REFUSED_RETRY.mul_f64(0.8) >= Duration::from_secs(300));
    }

    #[test]
    fn the_refused_line_is_logged_at_most_hourly() {
        let t0 = tokio::time::Instant::now();
        let mut l = RefusedLog::default();
        assert!(l.due(t0));
        assert!(!l.due(t0 + Duration::from_secs(600)));
        assert!(!l.due(t0 + Duration::from_secs(3599)));
        assert!(l.due(t0 + REFUSED_LOG_EVERY));
    }

    /// The off reasons the link gives for a refused token (device_approval's texts) are the ones
    /// classified as refused; reaching AMP failing, or anything else, is not.
    #[test]
    fn refused_token_reasons_are_recognised() {
        use amp_core::remote::{
            device_approval::{
                ApiOutcome, agent_token_refresh_refused_text, agent_token_refused_text,
            },
            relay::RelayError,
        };
        let token = "aat_abcdef0123456789xxxxxxxxxxxxxxxxxxxx";
        let origin = "https://amp.example";
        let failed = |status| {
            ApiOutcome::Failed(RelayError {
                status,
                code: None,
                message: String::new(),
                body: Box::default(),
            })
        };
        for text in [
            agent_token_refused_text(origin, token, &failed(401)),
            agent_token_refused_text(origin, token, &ApiOutcome::Missing),
            agent_token_refused_text(origin, token, &ApiOutcome::Ok(())),
            agent_token_refresh_refused_text(token),
            // #6345: the session ended because the token was revoked, and /remote's whoami 401.
            "token_revoked".to_owned(),
            crate::remote::tests::refused_whoami_text(&crate::remote::tests::agent_token_auth()),
        ] {
            assert!(off_kind(Some(&text)).refused(), "{text}");
        }
        assert_eq!(
            off_kind(Some("token_revoked")),
            Off::Refused(amp_core::remote::link::TOKEN_REVOKED_NOTICE.to_owned())
        );
        // An amp_ token refused while asking who you are is not the agent token's case.
        let amp_token = amp_mcp::Auth::Static {
            token: amp_mcp::StaticToken::new("amp_0123456789").unwrap(),
            env: amp_mcp::ENV_TOKEN.to_owned(),
        };
        assert_eq!(
            off_kind(Some(&crate::remote::tests::refused_whoami_text(&amp_token))),
            Off::Other
        );
        for text in [
            agent_token_refused_text(origin, token, &failed(503)),
            "AMP unreachable".to_owned(),
            "detached".to_owned(),
        ] {
            assert_eq!(off_kind(Some(&text)), Off::Other, "{text}");
        }
        assert_eq!(off_kind(None), Off::Other);
    }
}

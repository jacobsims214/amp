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
//! - **Stopping:** SIGTERM, SIGHUP or Ctrl-C winds down as quitting the chat does (workers
//!   cancelled and reported, bounded), then suspends remote control: the events held go out, and
//!   the session stays live on the relay ("Agent offline") for the next start, with no bye and no
//!   DELETE. It shuts the MCP hub down and exits 0. A second signal skips the wait.
//!
//! Pairing a new device needs an approval this daemon can't give from a keyboard: a pairing
//! request expires refused (logged as a `chat_event` notice); devices paired before keep working.
//! A device is approved in AMP instead (protocol 7.8, #6276): the link runs in daemon mode, so it
//! never asks at a keyboard and never signs a device decision.

use std::{
    io::Write,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use amp_core::{
    chat_event::ChatEvent,
    manager_feed::FeedEntry,
    remote::{RemoteLink, RemoteState, daemon::DaemonStore, redact::Redactor},
};
use amp_tui::{Shell, shell::QuitOutcome};
use clap::Args;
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
    let mut signals =
        StopSignals::install().map_err(|e| CliError::new(format!("signal handlers: {e}")))?;
    log(&lifecycle(
        "starting",
        json!({"version": env!("CARGO_PKG_VERSION"), "pid": std::process::id()}),
    ));

    // 12.6: the daemon's state (on its volume) and the chat session its remote session records.
    let store = amp_core::agent::state_dir(&|k| std::env::var(k).ok()).map(DaemonStore::new);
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

    let hub = Arc::clone(&session.rt.mcp_hub);
    let mut events = session.events;
    let signal = drive(
        &mut shell,
        &mut events,
        &mut done,
        link.as_ref(),
        &mut signals,
    )
    .await;
    log(&lifecycle("stopping", json!({"signal": signal})));

    // As quitting the chat: workers cancelled, the reply aborted, their reports waited for
    // (bounded); a second signal skips the wait.
    let quit = shell
        .quit(
            &mut events,
            &mut done,
            async {
                signals.recv().await;
            },
            |_| {},
        )
        .await;
    let unreported = match quit {
        QuitOutcome::Skipped | QuitOutcome::TimedOut => shell.live_tickets(),
        QuitOutcome::Idle | QuitOutcome::Settled => Vec::new(),
    };
    // 12.6: a stop is a restart to come: the session stays live, no bye, no DELETE.
    if let Some(link) = &link {
        link.suspend().await;
    }
    if let Some(task) = remote_log {
        task.abort();
    }
    hub.shutdown().await;
    // Let the feed's last events reach the log, then stop it.
    shell.poll();
    tokio::time::sleep(Duration::from_millis(50)).await;
    feed_log.abort();
    log(&lifecycle(
        "stopped",
        json!({"signal": signal, "unreported_tickets": unreported}),
    ));
    Ok(())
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
/// (`agent_token_refused_text`, `agent_token_refresh_refused_text`); a test here pins them, so a
/// change there fails it rather than silently retrying a refused token every few seconds.
fn off_kind(reason: Option<&str>) -> Off {
    match reason {
        Some(r)
            if r.contains("refused the agent token") || r.contains("too old for agent tokens") =>
        {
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
        ] {
            assert!(off_kind(Some(&text)).refused(), "{text}");
        }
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

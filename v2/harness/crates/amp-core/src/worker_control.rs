//! The manager's worker-control tools (story 582): `amp_stop_worker` (#4233) stops one of the
//! workers this process's [`Supervisor`] runs; `amp_restart_worker` and `amp_resume_worker`
//! (#4240) stop it if it is live, wait until it is not, and run the ticket again through the
//! normal dispatch path ([`Supervisor::launch`]: a new `amp_dispatch_task`, a claim with the new
//! dispatch_id, a ledger record), so a second live worker on one ticket stays impossible.
//! `amp_steer_worker` (#6092) hands a message to a running worker through
//! [`Supervisor::steer_worker`] without stopping it. `amp_worker_output` (#6111) reads the newest
//! events of a live or finished worker's feed ([`Supervisor::feed`], [`WorkerFeed::tail`]) as
//! compact text.
//!
//! Register them with [`tools`], next to the supervisor's `amp_run_ticket`, both when the
//! manager's session is built and on `/reload`; nothing else needs to change when a tool is added.
//! Only the manager gets them: a worker never receives the manager's extra tools, and
//! [`crate::policy`] refuses them to every child role all the same
//! ([`crate::policy::DenialReason::ChildWorkerControl`]).
//!
//! Scope is this process's supervisor: a ticket it never ran is `not_found`. A stop never closes
//! the ticket: the run ends `cancelled` with the error `stopped by manager: <reason>`, run
//! reporting records it abandoned with that note and hands the ticket back to ready (#2204,
//! #2802), and the tool waits (bounded) for that to finish so it can say what really happened.

use std::{
    collections::HashSet,
    path::Path,
    sync::{Arc, LazyLock, Mutex, PoisonError},
    time::Duration,
};

use rpi_agent::{
    AgentError as ToolError, AgentEvent, AgentMessage, AgentTool, AgentToolResult,
    TextContentOrImage, ToolResultPartial,
};
use rpi_ai::types::{AssistantMessage, Content, Tool, UserContent};
use rpi_harness::types::HarnessTool;
use serde::Serialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::{
    policy::{RESTART_WORKER_TOOL, RESUME_WORKER_TOOL, STOP_WORKER_TOOL},
    run_report::ResumeMode,
    supervisor::{
        ControlNote, DispatchMode, RunRequest, RunTicketError, SteerError, StopBy, StopError,
        Supervisor, TicketHold, WorkerSessionInfo, task_id_arg,
    },
    worker_session::{TimedEvent, WorkerFeed},
};

/// The longest reason `amp_stop_worker` takes, in characters.
pub const REASON_MAX_CHARS: usize = 200;

/// How much longer than the supervisor's `abort_grace` a stop waits for the run's end: the
/// hand-back after it is an MCP round-trip (readiness review #3138).
pub const STOP_WAIT_SLACK: Duration = Duration::from_secs(20);

/// The manager's worker-control tools, for `sup`. Call it wherever `sup.tool()` is registered.
pub fn tools(sup: &Arc<Supervisor>) -> Vec<HarnessTool> {
    vec![
        HarnessTool::new(Arc::new(StopWorkerTool::new(Arc::clone(sup)))),
        HarnessTool::new(Arc::new(RelaunchTool::restart(Arc::clone(sup)))),
        HarnessTool::new(Arc::new(RelaunchTool::resume(Arc::clone(sup)))),
        HarnessTool::new(Arc::new(SteerWorkerTool::new(Arc::clone(sup)))),
        HarnessTool::new(Arc::new(WorkerOutputTool::new(Arc::clone(sup)))),
    ]
}

/// What a stop found or did (`status` in the tool's result).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopStatus {
    /// The run ended and its ticket is back in ready.
    Stopped,
    /// The run ended but handing the ticket back failed: it may still be in progress in AMP.
    StoppedNotReturned,
    /// Someone had already asked this worker to stop; nothing more was done.
    AlreadyStopping,
    /// The worker had already finished; nothing was done.
    AlreadyFinished,
    /// The worker completed or blocked its ticket while it was being stopped: that stands.
    ClosedBeforeStop,
    /// It was still waiting for a slot: nothing was dispatched, the ticket is untouched.
    NotDispatched,
    /// The run had not ended when the wait ran out; it will, and its ticket will be handed back.
    Stopping,
    /// This chat has no worker on that ticket.
    NotFound,
}

impl StopStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::StoppedNotReturned => "stopped_not_returned",
            Self::AlreadyStopping => "already_stopping",
            Self::AlreadyFinished => "already_finished",
            Self::ClosedBeforeStop => "closed_before_stop",
            Self::NotDispatched => "not_dispatched",
            Self::Stopping => "stopping",
            Self::NotFound => "not_found",
        }
    }
}

/// `amp_stop_worker`'s result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StopResult {
    pub task_id: i64,
    /// Always `"stop"` (restart and resume share the shape, #4240).
    pub action: &'static str,
    pub status: StopStatus,
    /// How the run ended (`cancelled`, or `completed`/`blocked` for `closed_before_stop`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Whether its ticket was handed back to ready (`None`: no hand-back was attempted or known).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub returned: Option<bool>,
    /// Why the hand-back failed, when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub return_error: Option<String>,
    /// What the manager should know, in words.
    pub note: String,
}

/// The reason as a stop records it: one line, whitespace collapsed, required, at most
/// [`REASON_MAX_CHARS`].
pub fn normalize_reason(reason: &str) -> Result<String, String> {
    let reason = reason.split_whitespace().collect::<Vec<_>>().join(" ");
    if reason.is_empty() {
        return Err("reason is required: say in a few words why the worker is stopped".into());
    }
    let n = reason.chars().count();
    if n > REASON_MAX_CHARS {
        return Err(format!(
            "reason is {n} characters; keep it to {REASON_MAX_CHARS} (one line)"
        ));
    }
    Ok(reason)
}

/// Stops the worker on `task_id` for the manager, with `reason`, and waits at most `bound` for
/// its run to end and its ticket to be handed back. `cancel` ends the wait early (the manager's
/// turn was aborted): the stop stands and the result says `stopping`.
///
/// Never calls `amp_complete_task`: the abandoned run and the hand-back are run reporting's
/// (`WorkerHooks::on_finish`).
pub async fn stop_worker(
    sup: &Supervisor,
    task_id: i64,
    reason: &str,
    bound: Duration,
    cancel: &CancellationToken,
) -> StopResult {
    // The finished entry a run of this stop will replace, to tell it from an earlier run's.
    let before = sup.finished_session(task_id).and_then(|s| s.ended);
    let by = StopBy::Manager {
        reason: reason.to_owned(),
    };
    let result = |status, note: String| StopResult {
        task_id,
        action: "stop",
        status,
        outcome: None,
        returned: None,
        return_error: None,
        note,
    };
    match sup.stop_worker_as(task_id, by) {
        Err(StopError::NotFound(_)) => {
            return result(
                StopStatus::NotFound,
                format!(
                    "#{task_id} has no worker in this chat. amp_stop_worker only stops workers \
                     this chat started with amp_run_ticket."
                ),
            );
        }
        Err(StopError::AlreadyStopping(_)) => {
            return result(
                StopStatus::AlreadyStopping,
                format!(
                    "the worker on #{task_id} is already stopping; its end will arrive in your \
                     worker summaries."
                ),
            );
        }
        Err(StopError::Finished(_)) => {
            let mut r = result(
                StopStatus::AlreadyFinished,
                format!("the worker on #{task_id} had already finished; nothing was stopped."),
            );
            if let Some(s) = sup.finished_session(task_id) {
                fill_end(&mut r, &s);
            }
            return r;
        }
        Ok(()) => {}
    }

    let ended = tokio::select! {
        ended = sup.wait_not_live(task_id, bound) => ended,
        _ = cancel.cancelled() => false,
    };
    if !ended {
        return result(
            StopStatus::Stopping,
            format!(
                "the worker on #{task_id} was told to stop but had not ended after {}s. It will \
                 end as cancelled and its ticket will be handed back; its end arrives in your \
                 worker summaries.",
                bound.as_secs()
            ),
        );
    }
    match sup
        .finished_session(task_id)
        .filter(|s| s.ended.is_some() && s.ended != before)
    {
        // Ended without a run of its own: it was still waiting for a slot.
        None => result(
            StopStatus::NotDispatched,
            format!(
                "the worker on #{task_id} was still waiting for a slot; nothing was dispatched \
                 and the ticket was not touched."
            ),
        ),
        Some(s) => {
            let closed = s.outcome.is_some_and(|o| o.closed_ticket());
            let mut r = result(StopStatus::Stopped, String::new());
            fill_end(&mut r, &s);
            if closed {
                r.status = StopStatus::ClosedBeforeStop;
                r.note = format!(
                    "the worker on #{task_id} closed its ticket ({}) before it stopped; that \
                     stands and nothing was handed back.",
                    r.outcome.as_deref().unwrap_or("closed")
                );
            } else if let Some(Err(e)) = &s.returned {
                r.status = StopStatus::StoppedNotReturned;
                r.note = format!(
                    "the worker on #{task_id} stopped, but its ticket could not be returned to \
                     ready: {e}. It may still be in progress in AMP."
                );
            } else {
                r.note = format!(
                    "the worker on #{task_id} stopped; its run was recorded abandoned \
                     ({}) and the ticket is back in ready.",
                    s.error.as_deref().unwrap_or("cancelled")
                );
            }
            r
        }
    }
}

fn fill_end(r: &mut StopResult, s: &WorkerSessionInfo) {
    r.outcome = s.outcome.map(|o| o.as_str().to_owned());
    match &s.returned {
        Some(Ok(())) => r.returned = Some(true),
        Some(Err(e)) => {
            r.returned = Some(false);
            r.return_error = Some(e.clone());
        }
        None => {}
    }
}

/// `amp_stop_worker {task_id, reason}`: the manager stops one of its running workers.
pub struct StopWorkerTool {
    sup: Arc<Supervisor>,
    schema: Tool,
}

impl StopWorkerTool {
    pub fn new(sup: Arc<Supervisor>) -> Self {
        let schema = Tool {
            name: STOP_WORKER_TOOL.to_owned(),
            description: format!(
                "Stop a worker you started with amp_run_ticket that is still running (or \
                 waiting for a slot) in this chat. Use it when the worker is going the wrong \
                 way, the ticket changed under it, or it is stuck. Its run ends as cancelled \
                 and is recorded abandoned with your reason (`stopped by manager: <reason>`), \
                 and its ticket goes back to ready; this never completes the ticket. Waits \
                 until the worker has ended and its ticket is handed back (up to the abort \
                 grace plus {}s), then returns `status`: stopped, stopped_not_returned, \
                 already_stopping, already_finished, closed_before_stop (it completed or \
                 blocked first; that stands), not_dispatched (it was still queued), stopping \
                 (still ending; its end comes in your worker summaries) or not_found (no \
                 worker on that ticket in this chat). Works on launched workers: while \
                 amp_run_ticket awaits a worker, your turn is blocked in it.",
                STOP_WAIT_SLACK.as_secs()
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": {"type": "integer", "description": "REQUIRED. The ticket whose worker to stop."},
                    "reason": {"type": "string", "description": format!("REQUIRED. Why, in one line (at most {REASON_MAX_CHARS} characters). Recorded on the abandoned run.")}
                },
                "required": ["task_id", "reason"],
                "additionalProperties": false
            })
            .into(),
            constrained_sampling: None,
        };
        Self { sup, schema }
    }
}

impl std::fmt::Debug for StopWorkerTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StopWorkerTool").finish_non_exhaustive()
    }
}

/// `amp_stop_worker`'s arguments: `task_id` may come as a string.
fn parse_args(params: &Value) -> Result<(i64, String), String> {
    if !params.is_object() {
        return Err(format!("arguments must be a JSON object, not {params}"));
    }
    let task_id = match params.get("task_id") {
        None | Some(Value::Null) => return Err("task_id is required".into()),
        Some(v) => task_id_arg(params)
            .filter(|id| *id > 0)
            .ok_or_else(|| format!("task_id must be a ticket id, not {v}"))?,
    };
    let reason = params
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok((task_id, normalize_reason(reason)?))
}

#[async_trait::async_trait]
impl AgentTool for StopWorkerTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "Stop worker"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, ToolError> {
        let (task_id, reason) = parse_args(&params).map_err(ToolError::Validation)?;
        let bound = self.sup.config().abort_grace + STOP_WAIT_SLACK;
        let out = stop_worker(&self.sup, task_id, &reason, bound, &signal).await;
        let value = serde_json::to_value(&out).unwrap_or(Value::Null);
        let mut result =
            AgentToolResult::text(serde_json::to_string_pretty(&value).unwrap_or_default());
        result.details = value;
        Ok(result)
    }
}

// ------------------------------------------------------------------------------------------------
// #4240: amp_restart_worker and amp_resume_worker.
// ------------------------------------------------------------------------------------------------

/// What the manager asks [`relaunch`] to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Relaunch {
    /// `amp_restart_worker`: a fresh session (the run note is `restarted`).
    Restart,
    /// `amp_resume_worker`: the ticket's last session, continued or replayed (`resumed:<mode>`).
    Resume(ResumeMode),
}

impl Relaunch {
    fn action(self) -> &'static str {
        match self {
            Self::Restart => "restart",
            Self::Resume(_) => "resume",
        }
    }

    fn tool(self) -> &'static str {
        match self {
            Self::Restart => RESTART_WORKER_TOOL,
            Self::Resume(_) => RESUME_WORKER_TOOL,
        }
    }

    /// The request's `resume` and `control`, which only these tools set (AMP #4239).
    fn request_fields(self) -> (Option<ResumeMode>, Option<ControlNote>) {
        match self {
            Self::Restart => (None, Some(ControlNote::Restarted)),
            Self::Resume(mode) => (Some(mode), Some(ControlNote::Resumed(mode))),
        }
    }
}

/// What a restart or resume did (`status` in the tool's result).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RelaunchStatus {
    /// A fresh worker was started on the ticket through a new dispatch.
    Restarted,
    /// The ticket's last session was started again through a new dispatch.
    Resumed,
    /// Nothing was dispatched: the old worker is still live (its stop had not finished, or
    /// another restart/resume of the ticket is under way), or its hand-back failed and AMP still
    /// has the ticket in progress under the old dispatch (or checking AMP failed, #4304), or the
    /// session's lock is held.
    Busy,
    /// Resume only: no session of the ticket's to resume here (none, unreadable, other cwd).
    NoSession,
    /// Resume `replay` only: nothing was interrupted, or the resume budget is used up.
    NothingToReplay,
    /// The live worker completed or blocked its ticket while it was being stopped: that stands
    /// and nothing was dispatched.
    ClosedBeforeStop,
    /// This chat has no worker on that ticket and no `agent_id` was given.
    NotFound,
    /// The run was refused for another reason (AMP refused the dispatch, a bad agent, ...).
    Refused,
}

impl RelaunchStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Restarted => "restarted",
            Self::Resumed => "resumed",
            Self::Busy => "busy",
            Self::NoSession => "no_session",
            Self::NothingToReplay => "nothing_to_replay",
            Self::ClosedBeforeStop => "closed_before_stop",
            Self::NotFound => "not_found",
            Self::Refused => "refused",
        }
    }

    /// The status of a resume refusal's code (`no_session`, `busy`, `nothing_to_replay`).
    fn from_refusal_code(code: &str) -> Option<Self> {
        match code {
            "no_session" => Some(Self::NoSession),
            "busy" => Some(Self::Busy),
            "nothing_to_replay" => Some(Self::NothingToReplay),
            _ => None,
        }
    }
}

/// `amp_restart_worker` / `amp_resume_worker`'s result.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RelaunchResult {
    pub task_id: i64,
    /// `"restart"` or `"resume"`.
    pub action: &'static str,
    /// The resume mode (`continue` / `replay`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<&'static str>,
    pub status: RelaunchStatus,
    /// What stopping the old worker did, when one was live.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop: Option<StopResult>,
    /// The new run: the launch ack (launched workers) or the worker's report (awaited).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run: Option<Value>,
    /// What the manager should know, in words.
    pub note: String,
}

/// Restarts or resumes in flight, per supervisor and ticket: a second concurrent call for the
/// same ticket is `busy` at once instead of stopping the first call's new worker.
static IN_FLIGHT: LazyLock<Mutex<HashSet<(usize, i64)>>> = LazyLock::new(Default::default);

/// Holds a ticket's place in [`IN_FLIGHT`] for one call.
struct InFlight((usize, i64));

impl InFlight {
    fn take(sup: &Supervisor, task_id: i64) -> Option<Self> {
        Self::take_key((std::ptr::from_ref(sup) as usize, task_id))
    }

    fn take_key(key: (usize, i64)) -> Option<Self> {
        // The lock is released before a `Self` exists: dropping one (its `Drop` locks it too)
        // under the lock would deadlock.
        let taken = IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key);
        taken.then(|| Self(key))
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        IN_FLIGHT
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.0);
    }
}

/// How often [`wait_session_free`] tries the session's lock.
const LOCK_POLL: Duration = Duration::from_millis(25);

/// Waits until no writer holds `session`'s lock, trying it every [`LOCK_POLL`] (the lock is taken
/// and dropped at once), until `deadline`. `true` once it is free; `false` when it is still held
/// at `deadline` or `cancel` fires first (#4281). A stopped run's lock can outlive its live entry
/// by ~1.5 s when its killed tool was a long bash command, so a resume right after a stop waits
/// here instead of being refused `busy`.
async fn wait_session_free(
    session: &Path,
    deadline: tokio::time::Instant,
    cancel: &CancellationToken,
) -> bool {
    loop {
        if crate::session_lock::claim_session_lock(session).is_ok() {
            return true;
        }
        if cancel.is_cancelled() || tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::select! {
            () = tokio::time::sleep(LOCK_POLL) => {}
            () = cancel.cancelled() => return false,
        }
    }
}

/// The prompt addition that tells the new worker why it runs again.
fn relaunch_instructions(what: Relaunch, reason: &str, extra: Option<&str>) -> String {
    let mut text = match what {
        Relaunch::Restart => format!(
            "The manager restarted this ticket's worker in a fresh session ({reason}). An \
             earlier worker may have worked on it: read the ticket's newest comments first \
             (amp_get_task with comments), check what is already in your working directory, \
             and build on it rather than redoing finished work."
        ),
        Relaunch::Resume(mode) => format!(
            "The manager resumed this worker ({}): {reason}. Read the ticket's newest comments \
             first; they may change what to do.",
            mode.as_str()
        ),
    };
    if let Some(extra) = extra.map(str::trim).filter(|s| !s.is_empty()) {
        text.push_str("\n\n");
        text.push_str(extra);
    }
    text
}

/// What the caller of [`relaunch`] may set besides the ticket and the reason.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelaunchOptions {
    /// The agent to run it. Default: the agent of the ticket's last worker in this chat.
    pub agent_id: Option<String>,
    /// More instructions for the new worker, after the restart/resume note.
    pub instructions: Option<String>,
}

/// Restarts or resumes the worker on `task_id` for the manager (#4240): stops it with `reason`
/// if it is live ([`stop_worker`], waiting at most `bound`), refuses `busy` while it is still
/// live or when handing its ticket back failed and AMP still has the ticket under the old
/// run's dispatch (#4304: re-read with [`Supervisor::ticket_hold`], so returning the ticket in
/// AMP lets the next call through; another dispatch is `refused`), waits (resume only, #4281)
/// until the old
/// session's lock is free, then runs the ticket again through the supervisor's normal dispatch
/// path, exactly once per call. `bound` is the limit for all the waiting together: a lock still
/// held when it runs out is `busy`, with nothing dispatched. `cancel` (the manager's turn) ends
/// the waits early, which is `busy`, and cancels a run not dispatched yet:
/// `Err(RunTicketError::Cancelled)`.
pub async fn relaunch(
    sup: &Arc<Supervisor>,
    task_id: i64,
    what: Relaunch,
    reason: &str,
    opts: RelaunchOptions,
    bound: Duration,
    cancel: &CancellationToken,
) -> Result<RelaunchResult, RunTicketError> {
    let deadline = tokio::time::Instant::now() + bound;
    let mut out = RelaunchResult {
        task_id,
        action: what.action(),
        mode: match what {
            Relaunch::Resume(mode) => Some(mode.as_str()),
            Relaunch::Restart => None,
        },
        status: RelaunchStatus::Busy,
        stop: None,
        run: None,
        note: String::new(),
    };
    let refuse = |mut out: RelaunchResult, status, note: String| {
        out.status = status;
        out.note = note;
        Ok(out)
    };
    let Some(_in_flight) = InFlight::take(sup, task_id) else {
        return refuse(
            out,
            RelaunchStatus::Busy,
            format!(
                "another restart or resume of #{task_id} is already under way; nothing was \
                 dispatched."
            ),
        );
    };

    let prior = sup.session(task_id);
    let agent_id = match (&opts.agent_id, &prior) {
        (Some(a), _) if !a.trim().is_empty() => a.trim().to_owned(),
        (_, Some(p)) => p.agent_id.clone(),
        _ => {
            return refuse(
                out,
                RelaunchStatus::NotFound,
                format!(
                    "#{task_id} has no worker in this chat; name the agent (agent_id) to {} it \
                     anyway, or start it with amp_run_ticket.",
                    what.action()
                ),
            );
        }
    };

    if prior.as_ref().is_some_and(WorkerSessionInfo::is_live) {
        let stop = stop_worker(sup, task_id, reason, bound, cancel).await;
        let status = stop.status;
        out.stop = Some(stop);
        match status {
            StopStatus::ClosedBeforeStop => {
                return refuse(
                    out,
                    RelaunchStatus::ClosedBeforeStop,
                    format!(
                        "the worker on #{task_id} closed its ticket before it stopped; that \
                         stands and nothing was dispatched."
                    ),
                );
            }
            StopStatus::StoppedNotReturned => {
                return refuse(
                    out,
                    RelaunchStatus::Busy,
                    format!(
                        "the worker on #{task_id} stopped, but its ticket could not be handed \
                         back, so it may still be held by the old dispatch; nothing was \
                         dispatched. Return the ticket in AMP, then try again."
                    ),
                );
            }
            StopStatus::Stopping => {}
            StopStatus::AlreadyStopping => {
                // Someone else's stop: wait for its end like a stop of ours.
                tokio::select! {
                    _ = sup.wait_not_live(task_id, bound) => {}
                    _ = cancel.cancelled() => {}
                }
            }
            StopStatus::Stopped
            | StopStatus::NotDispatched
            | StopStatus::AlreadyFinished
            | StopStatus::NotFound => {}
        }
    }
    if cancel.is_cancelled() {
        return Err(RunTicketError::Cancelled);
    }
    if sup.session(task_id).is_some_and(|s| s.is_live()) {
        return refuse(
            out,
            RelaunchStatus::Busy,
            format!(
                "the worker on #{task_id} is still ending; nothing was dispatched. Its end comes \
                 in your worker summaries; try again after it."
            ),
        );
    }
    if let Some(Err(e)) = sup.finished_session(task_id).and_then(|s| s.returned) {
        // That record stays until the ticket runs again here, so ask AMP who holds the ticket
        // now: once a person or the manager has returned it, the relaunch goes ahead (#4304).
        let old = sup.finished_dispatch_id(task_id).unwrap_or_default();
        let hold = tokio::select! {
            hold = sup.ticket_hold(task_id, &old) => hold,
            () = cancel.cancelled() => return Err(RunTicketError::Cancelled),
        };
        let old_named = if old.is_empty() {
            "the old dispatch".to_owned()
        } else {
            format!("the old dispatch ({old})")
        };
        match hold {
            Ok(TicketHold::Free(_)) => {}
            Ok(TicketHold::Held) => {
                return refuse(
                    out,
                    RelaunchStatus::Busy,
                    format!(
                        "the last worker on #{task_id} could not hand its ticket back ({e}), and \
                         AMP still has it in progress under {old_named}; nothing was dispatched. \
                         Return the ticket in AMP (amp_return_task with that dispatch_id), then \
                         try again."
                    ),
                );
            }
            Ok(TicketHold::HeldElsewhere(current)) => {
                return refuse(
                    out,
                    RelaunchStatus::Refused,
                    format!(
                        "#{task_id} is in progress in AMP under another dispatch ({current}), not \
                         this chat's last run ({old}); nothing was dispatched. Another worker has \
                         it now: leave it, or return it in AMP first."
                    ),
                );
            }
            Err(why) => {
                return refuse(
                    out,
                    RelaunchStatus::Busy,
                    format!(
                        "the last worker on #{task_id} could not hand its ticket back ({e}), and \
                         checking the ticket in AMP failed ({why}), so it may still be held by \
                         {old_named}; nothing was dispatched. Return the ticket in AMP, then try \
                         again."
                    ),
                );
            }
        }
    }

    // A resume opens the old session file, whose lock the stopped run may still hold for a
    // moment after it is no longer live (#4281). Wait for it, within what is left of `bound`.
    // A restart starts a new session file, so it has nothing to wait for.
    if let (Relaunch::Resume(_), Some(session)) = (what, sup.latest_session_file(task_id)) {
        let free = wait_session_free(&session, deadline, cancel).await;
        if cancel.is_cancelled() {
            return Err(RunTicketError::Cancelled);
        }
        if !free {
            return refuse(
                out,
                RelaunchStatus::Busy,
                format!(
                    "the session of #{task_id} ({}) is still held by the stopped worker; nothing \
                     was dispatched. Try again in a moment.",
                    session.display()
                ),
            );
        }
    }

    let (resume, control) = what.request_fields();
    let req = RunRequest {
        task_id,
        agent_id,
        instructions: Some(relaunch_instructions(
            what,
            reason,
            opts.instructions.as_deref(),
        )),
        // The worktree (`.worktrees/<id>`) is reused as it is; keep its branch.
        branch: prior.and_then(|p| p.branch),
        resume,
        control,
        ..RunRequest::default()
    };
    let started = match what {
        Relaunch::Restart => RelaunchStatus::Restarted,
        Relaunch::Resume(_) => RelaunchStatus::Resumed,
    };
    let run = match sup.config().dispatch {
        DispatchMode::Launch => sup
            .launch(req, cancel.clone())
            .await
            .map(|ack| serde_json::to_value(ack).unwrap_or(Value::Null)),
        DispatchMode::Await => sup
            .run_ticket(req, cancel.clone())
            .await
            .map(|report| serde_json::to_value(report).unwrap_or(Value::Null)),
    };
    match run {
        Ok(run) => {
            // An awaited run refused after its dispatch ends with "resume refused (<code>)".
            let refused = run["error"]
                .as_str()
                .and_then(|e| e.strip_prefix("resume refused ("))
                .and_then(|e| e.split_once(')'))
                .and_then(|(code, _)| RelaunchStatus::from_refusal_code(code));
            out.run = Some(run);
            match refused {
                Some(status) => refuse(
                    out,
                    status,
                    format!(
                        "#{task_id} was dispatched but the resume was refused before the worker \
                         started; the ticket was handed back."
                    ),
                ),
                None => {
                    out.status = started;
                    out.note = format!(
                        "#{task_id} runs again through a new dispatch ({}). If a resume is \
                         refused after the dispatch (`resume refused (<code>)`), the ticket is \
                         handed back and the end comes in your worker summaries.",
                        what.request_fields()
                            .1
                            .map(ControlNote::note)
                            .unwrap_or_default()
                    );
                    Ok(out)
                }
            }
        }
        Err(RunTicketError::Cancelled) => Err(RunTicketError::Cancelled),
        Err(RunTicketError::AlreadyRunning(_)) => refuse(
            out,
            RelaunchStatus::Busy,
            format!("#{task_id} already has a live worker in this chat; nothing was dispatched."),
        ),
        Err(RunTicketError::ResumeRefused {
            refusal, detail, ..
        }) => refuse(
            out,
            RelaunchStatus::from_refusal_code(refusal.code()).unwrap_or(RelaunchStatus::Refused),
            format!("cannot resume #{task_id}: {detail}; nothing was dispatched."),
        ),
        Err(e) => refuse(out, RelaunchStatus::Refused, e.to_string()),
    }
}

/// `amp_restart_worker {task_id, reason}` / `amp_resume_worker {task_id, mode, reason}`.
pub struct RelaunchTool {
    sup: Arc<Supervisor>,
    resume: bool,
    schema: Tool,
}

impl RelaunchTool {
    /// `amp_restart_worker`.
    pub fn restart(sup: Arc<Supervisor>) -> Self {
        let description = format!(
            "Restart the worker on a ticket in a fresh session. If it is still running (or \
             queued) in this chat it is stopped first, exactly as amp_stop_worker would (its run \
             is recorded abandoned with your reason and the ticket handed back); once it has \
             ended, the ticket is dispatched again through the normal path (a new dispatch and \
             claim, in the same worktree), recorded `restarted`. Never a second worker on one \
             ticket. Returns `status`: restarted, busy (it had not ended within the abort grace \
             plus {}s, its hand-back failed and AMP still has the ticket under the old dispatch \
             (return it in AMP, then call again), or another restart/resume of it is under way: \
             nothing was dispatched), closed_before_stop (it completed or blocked first; that \
             stands), not_found (no worker on it in this chat and no agent_id) or refused. For \
             launched workers (the chat): while amp_run_ticket awaits a worker, your turn is \
             blocked in it.",
            STOP_WAIT_SLACK.as_secs()
        );
        let parameters = json!({
            "type": "object",
            "properties": {
                "task_id": {"type": "integer", "description": "REQUIRED. The ticket whose worker to restart."},
                "reason": {"type": "string", "description": format!("REQUIRED. Why, in one line (at most {REASON_MAX_CHARS} characters). Recorded on the stopped run and told to the new worker.")},
                "agent_id": {"type": "string", "description": "Optional. The agent to run it. Default: the agent of its last worker in this chat."},
                "instructions": {"type": "string", "description": "Optional. More instructions for the new worker."}
            },
            "required": ["task_id", "reason"],
            "additionalProperties": false
        });
        Self::new(sup, false, RESTART_WORKER_TOOL, description, parameters)
    }

    /// `amp_resume_worker`.
    pub fn resume(sup: Arc<Supervisor>) -> Self {
        let description = format!(
            "Resume the worker on a ticket in its last session instead of a fresh one. If it is \
             still running (or queued) in this chat it is stopped first, exactly as \
             amp_stop_worker would; once it has ended, the ticket is dispatched again through \
             the normal path (a new dispatch and claim, never the old dispatch_id), recorded \
             `resumed:<mode>`. mode `continue`: the session carries on with a continue prompt \
             and nothing it did is re-run. mode `replay`: only after a crash or a run dropped \
             mid-tool; read-only tools of the interrupted turn re-run, others get an \
             unknown-outcome stand-in. Returns `status`: resumed, busy (still ending, hand-back \
             failed, session locked, or another restart/resume under way: nothing dispatched; \
             the stop waits up to the abort grace plus {}s), no_session (no session here, or \
             it is in another folder), nothing_to_replay (use continue), closed_before_stop, \
             not_found or refused. A refusal found after the dispatch ends the run with `resume \
             refused (<code>)` and hands the ticket back; it comes in your worker summaries. \
             For launched workers (the chat): while amp_run_ticket awaits a worker, your turn \
             is blocked in it.",
            STOP_WAIT_SLACK.as_secs()
        );
        let parameters = json!({
            "type": "object",
            "properties": {
                "task_id": {"type": "integer", "description": "REQUIRED. The ticket whose worker to resume."},
                "mode": {"type": "string", "enum": ["continue", "replay"], "description": "REQUIRED. continue (the usual) or replay (after a crash)."},
                "reason": {"type": "string", "description": format!("REQUIRED. Why, in one line (at most {REASON_MAX_CHARS} characters). Recorded on the stopped run and told to the worker.")},
                "agent_id": {"type": "string", "description": "Optional. Only for a ticket with no worker in this chat (after a crash): the agent that ran it. A different agent's place is refused."},
                "instructions": {"type": "string", "description": "Optional. More instructions for the resumed worker."}
            },
            "required": ["task_id", "mode", "reason"],
            "additionalProperties": false
        });
        Self::new(sup, true, RESUME_WORKER_TOOL, description, parameters)
    }

    fn new(
        sup: Arc<Supervisor>,
        resume: bool,
        name: &str,
        description: String,
        parameters: Value,
    ) -> Self {
        let schema = Tool {
            name: name.to_owned(),
            description,
            parameters: parameters.into(),
            constrained_sampling: None,
        };
        Self {
            sup,
            resume,
            schema,
        }
    }
}

impl std::fmt::Debug for RelaunchTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RelaunchTool")
            .field("tool", &self.schema.name)
            .finish_non_exhaustive()
    }
}

/// A restart's or resume's arguments: what to do, the ticket, the reason and the options.
fn parse_relaunch_args(
    params: &Value,
    resume: bool,
) -> Result<(Relaunch, i64, String, RelaunchOptions), String> {
    let (task_id, reason) = parse_args(params)?;
    let what = if resume {
        match params.get("mode").and_then(Value::as_str).map(str::trim) {
            Some("continue") => Relaunch::Resume(ResumeMode::Continue),
            Some("replay") => Relaunch::Resume(ResumeMode::Replay),
            None | Some("") => return Err("mode is required: continue or replay".into()),
            Some(other) => {
                return Err(format!("mode must be continue or replay, not `{other}`"));
            }
        }
    } else {
        if params.get("mode").is_some_and(|m| !m.is_null()) {
            return Err(
                "amp_restart_worker takes no mode; resume a session with amp_resume_worker".into(),
            );
        }
        Relaunch::Restart
    };
    let text = |key: &str| -> Result<Option<String>, String> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(v) => Err(format!("{key} must be a string, not {v}")),
        }
    };
    let opts = RelaunchOptions {
        agent_id: text("agent_id")?,
        instructions: text("instructions")?,
    };
    Ok((what, task_id, reason, opts))
}

#[async_trait::async_trait]
impl AgentTool for RelaunchTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        if self.resume {
            "Resume worker"
        } else {
            "Restart worker"
        }
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, ToolError> {
        let (what, task_id, reason, opts) =
            parse_relaunch_args(&params, self.resume).map_err(ToolError::Validation)?;
        debug_assert_eq!(what.tool(), self.schema.name);
        let bound = self.sup.config().abort_grace + STOP_WAIT_SLACK;
        let out = match relaunch(&self.sup, task_id, what, &reason, opts, bound, &signal).await {
            Ok(out) => out,
            Err(RunTicketError::Cancelled) => return Err(ToolError::Abort),
            Err(e) => return Err(ToolError::Tool(e.to_string())),
        };
        let value = serde_json::to_value(&out).unwrap_or(Value::Null);
        let mut result =
            AgentToolResult::text(serde_json::to_string_pretty(&value).unwrap_or_default());
        result.details = value;
        Ok(result)
    }
}

// ------------------------------------------------------------------------------------------------
// #6092 (inbox #8): amp_steer_worker.
// ------------------------------------------------------------------------------------------------

/// The manager's message to one of its running workers (#6092). Not yet in
/// [`crate::policy::WORKER_CONTROL_TOOLS`]: adding it there also needs the manager's permission
/// and the self-management skill (the asset tests require both), which is a follow-up.
pub const STEER_WORKER_TOOL: &str = "amp_steer_worker";

/// The longest message `amp_steer_worker` takes, in characters.
pub const STEER_MESSAGE_MAX_CHARS: usize = 4000;

/// Who a manager's steer is from, as the worker's report names an undelivered one.
pub const MANAGER_STEER_FROM: &str = "manager";

/// What [`steer_worker`] hands messages to: the [`Supervisor`], or a fake in tests.
#[async_trait::async_trait]
pub trait SteerTarget: Send + Sync {
    async fn steer(&self, task_id: i64, text: &str, from: &str) -> Result<(), SteerError>;
}

#[async_trait::async_trait]
impl SteerTarget for Supervisor {
    async fn steer(&self, task_id: i64, text: &str, from: &str) -> Result<(), SteerError> {
        self.steer_worker(task_id, text, from).await
    }
}

/// What a steer found or did (`status` in the tool's result), one per [`SteerError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SteerStatus {
    /// Queued: the worker's model reads it before its next model call.
    Delivered,
    /// The worker is waiting for a slot or still being built: try again shortly.
    NotReady,
    /// This chat has no worker on that ticket.
    NotFound,
    /// The worker has already finished.
    Finished,
    /// The worker is being stopped.
    Stopping,
    /// The worker's amp_complete_task/amp_block_task is in flight.
    Closing,
    /// The worker has closed its ticket.
    Closed,
    /// The worker's harness refused the message.
    Failed,
}

impl SteerStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Delivered => "delivered",
            Self::NotReady => "not_ready",
            Self::NotFound => "not_found",
            Self::Finished => "finished",
            Self::Stopping => "stopping",
            Self::Closing => "closing",
            Self::Closed => "closed",
            Self::Failed => "failed",
        }
    }

    fn of(e: &SteerError) -> Self {
        match e {
            SteerError::NotReady(_) => Self::NotReady,
            SteerError::NotFound(_) => Self::NotFound,
            SteerError::Finished(_) => Self::Finished,
            SteerError::Stopping(_) => Self::Stopping,
            SteerError::Closing(_) => Self::Closing,
            SteerError::Closed(_) => Self::Closed,
            SteerError::Failed(..) => Self::Failed,
        }
    }

    /// Whether the supervisor still holds a live (queued or running) worker on the ticket.
    pub fn live(self) -> bool {
        !matches!(self, Self::NotFound | Self::Finished)
    }
}

/// `amp_steer_worker`'s result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SteerResult {
    pub task_id: i64,
    /// Always `"steer"`.
    pub action: &'static str,
    pub status: SteerStatus,
    /// Whether this chat has a live (queued or running) worker on the ticket.
    pub live: bool,
    /// Whether the message was queued for the worker.
    pub delivered: bool,
    /// Whether the same steer may succeed if sent again shortly (only `not_ready`).
    pub retryable: bool,
    /// The supervisor's refusal, when there was one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// What the manager should know, in words.
    pub note: String,
}

/// The manager's message, normalized: trimmed, required, at most [`STEER_MESSAGE_MAX_CHARS`].
/// Line breaks are kept: a message may be a short list.
pub fn normalize_message(message: &str) -> Result<String, String> {
    let message = message.trim();
    if message.is_empty() {
        return Err("message is required: say what the worker should know or change".into());
    }
    let n = message.chars().count();
    if n > STEER_MESSAGE_MAX_CHARS {
        return Err(format!(
            "message is {n} characters; keep it to {STEER_MESSAGE_MAX_CHARS}"
        ));
    }
    Ok(message.to_owned())
}

/// The steering text a worker gets for the manager's `message`: a fixed header and footer around
/// it, so the worker knows who sent it and that its ticket is unchanged.
pub fn manager_envelope(task_id: i64, message: &str) -> String {
    format!(
        "[message from your manager about #{task_id}, sent with amp_steer_worker]\n{message}\n\
         [end of message] This is guidance on the ticket you are working, not a new task. Take \
         it into account and continue; finish with amp_complete_task or amp_block_task as usual."
    )
}

/// Hands the manager's `message` (already normalized) to the worker on `task_id`, wrapped in
/// [`manager_envelope`]. Never closes, stops or dispatches anything.
pub async fn steer_worker(target: &dyn SteerTarget, task_id: i64, message: &str) -> SteerResult {
    let text = manager_envelope(task_id, message);
    match target.steer(task_id, &text, MANAGER_STEER_FROM).await {
        Ok(()) => SteerResult {
            task_id,
            action: "steer",
            status: SteerStatus::Delivered,
            live: true,
            delivered: true,
            retryable: false,
            error: None,
            note: format!(
                "the worker on #{task_id} has your message; it reads it before its next model \
                 call (after any tool calls it is running now)."
            ),
        },
        Err(e) => {
            let status = SteerStatus::of(&e);
            let note = match status {
                SteerStatus::NotReady => format!(
                    "the worker on #{task_id} is not running yet (waiting for a slot or still \
                     starting); send the message again shortly."
                ),
                SteerStatus::NotFound => format!(
                    "#{task_id} has no worker in this chat. amp_steer_worker only reaches \
                     workers this chat started with amp_run_ticket; nothing was sent."
                ),
                SteerStatus::Finished | SteerStatus::Closed => format!(
                    "the worker on #{task_id} has already finished or closed its ticket; \
                     nothing was sent. Comment on the ticket or use amp_resume_worker instead."
                ),
                SteerStatus::Stopping => {
                    format!("the worker on #{task_id} is stopping; nothing was sent.")
                }
                SteerStatus::Closing => format!(
                    "the worker on #{task_id} is closing its ticket; nothing was sent. Its end \
                     arrives in your worker summaries."
                ),
                SteerStatus::Failed | SteerStatus::Delivered => {
                    format!("the message could not be given to the worker on #{task_id}.")
                }
            };
            SteerResult {
                task_id,
                action: "steer",
                status,
                live: status.live(),
                delivered: false,
                retryable: e.is_retryable(),
                error: Some(e.to_string()),
                note,
            }
        }
    }
}

/// `amp_steer_worker {task_id, message}`: the manager talks to one of its running workers.
pub struct SteerWorkerTool {
    target: Arc<dyn SteerTarget>,
    schema: Tool,
}

impl SteerWorkerTool {
    pub fn new(sup: Arc<Supervisor>) -> Self {
        Self::with_target(sup)
    }

    /// The tool on any [`SteerTarget`] (tests use a fake).
    pub fn with_target(target: Arc<dyn SteerTarget>) -> Self {
        let schema = Tool {
            name: STEER_WORKER_TOOL.to_owned(),
            description: format!(
                "Send a message to a worker you started with amp_run_ticket that is still \
                 running in this chat: a correction, a missing detail, an answer to something it \
                 asked on its ticket. It does not stop, restart or close anything: the worker \
                 reads the message before its next model call (after the tool calls it is \
                 running now) and carries on with its ticket. Returns `live` (whether this chat \
                 has a worker on that ticket), `delivered`, and `status`: delivered, not_ready \
                 (still queued or starting; `retryable` is true, send it again shortly), \
                 not_found (no worker on that ticket in this chat), finished, stopping, closing, \
                 closed or failed. To change course completely use amp_restart_worker; to stop \
                 it use amp_stop_worker. Message at most {STEER_MESSAGE_MAX_CHARS} characters."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": {"type": "integer", "description": "REQUIRED. The ticket whose worker to message."},
                    "message": {"type": "string", "description": format!("REQUIRED. What the worker should know or change (at most {STEER_MESSAGE_MAX_CHARS} characters).")}
                },
                "required": ["task_id", "message"],
                "additionalProperties": false
            })
            .into(),
            constrained_sampling: None,
        };
        Self { target, schema }
    }
}

impl std::fmt::Debug for SteerWorkerTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SteerWorkerTool").finish_non_exhaustive()
    }
}

/// `amp_steer_worker`'s arguments: `task_id` may come as a string.
fn parse_steer_args(params: &Value) -> Result<(i64, String), String> {
    if !params.is_object() {
        return Err(format!("arguments must be a JSON object, not {params}"));
    }
    let task_id = match params.get("task_id") {
        None | Some(Value::Null) => return Err("task_id is required".into()),
        Some(v) => task_id_arg(params)
            .filter(|id| *id > 0)
            .ok_or_else(|| format!("task_id must be a ticket id, not {v}"))?,
    };
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    Ok((task_id, normalize_message(message)?))
}

#[async_trait::async_trait]
impl AgentTool for SteerWorkerTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "Message worker"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, ToolError> {
        let (task_id, message) = parse_steer_args(&params).map_err(ToolError::Validation)?;
        let out = steer_worker(self.target.as_ref(), task_id, &message).await;
        let value = serde_json::to_value(&out).unwrap_or(Value::Null);
        let mut result =
            AgentToolResult::text(serde_json::to_string_pretty(&value).unwrap_or_default());
        result.details = value;
        Ok(result)
    }
}

// ------------------------------------------------------------------------------------------------
// #6111 (inbox #8): amp_worker_output.
// ------------------------------------------------------------------------------------------------

/// The manager's peek at what one of its workers has been doing (#6111). Like
/// [`STEER_WORKER_TOOL`], not yet in [`crate::policy::WORKER_CONTROL_TOOLS`] (same follow-up).
pub const WORKER_OUTPUT_TOOL: &str = "amp_worker_output";

/// How many entries `amp_worker_output` returns when `tail` is not given.
pub const WORKER_OUTPUT_DEFAULT_TAIL: usize = 40;

/// The most entries `amp_worker_output` returns; a larger `tail` is clamped to it.
pub const WORKER_OUTPUT_MAX_TAIL: usize = 200;

/// The longest one rendered entry gets, in characters (the rest is cut with `…`).
pub const WORKER_OUTPUT_LINE_MAX_CHARS: usize = 300;

/// How many raw feed entries are read per entry asked for: turn markers, message starts and
/// streaming frames render to nothing, so the window is wider than `tail` to still fill it.
const WORKER_OUTPUT_READ_FACTOR: usize = 4;

/// Where [`worker_output`] reads a worker's events: the [`Supervisor`], or a fake in tests.
pub trait WorkerOutputSource: Send + Sync {
    /// The feed of ticket `task_id`'s worker in this chat and whether it is still live, or `None`
    /// when this chat never ran one.
    fn worker_feed(&self, task_id: i64) -> Option<(Arc<WorkerFeed>, bool)>;
}

impl WorkerOutputSource for Supervisor {
    fn worker_feed(&self, task_id: i64) -> Option<(Arc<WorkerFeed>, bool)> {
        // A finished worker whose in-memory feed was evicted (AMP #6181) is read back from its
        // session file; with that file gone too it reads as finished with nothing left to show.
        let session = self.session(task_id)?;
        let feed = self.feed_or_replay(task_id).unwrap_or_else(WorkerFeed::new);
        Some((feed, session.is_live()))
    }
}

/// What `amp_worker_output` found (`status` in the tool's result).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputStatus {
    /// The worker is running (or queued).
    Live,
    /// The worker has finished; these are its last events.
    Finished,
    /// This chat has no worker on that ticket.
    NotFound,
}

/// `amp_worker_output`'s result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorkerOutput {
    pub task_id: i64,
    pub status: OutputStatus,
    pub live: bool,
    /// The `tail` used, after the default and clamp.
    pub tail: usize,
    /// The rendered entries, oldest first: at most `tail` of them.
    pub entries: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// `tail` as asked: absent is [`WORKER_OUTPUT_DEFAULT_TAIL`]; anything else is clamped to
/// `1..=`[`WORKER_OUTPUT_MAX_TAIL`].
pub fn clamp_tail(tail: Option<u64>) -> usize {
    match tail {
        None => WORKER_OUTPUT_DEFAULT_TAIL,
        Some(n) => usize::try_from(n)
            .unwrap_or(usize::MAX)
            .clamp(1, WORKER_OUTPUT_MAX_TAIL),
    }
}

/// `text` on one line (whitespace runs collapsed), at most [`WORKER_OUTPUT_LINE_MAX_CHARS`].
fn one_line(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= WORKER_OUTPUT_LINE_MAX_CHARS {
        return flat;
    }
    let mut cut: String = flat
        .chars()
        .take(WORKER_OUTPUT_LINE_MAX_CHARS - 1)
        .collect();
    cut.push('…');
    cut
}

fn blocks_text(blocks: &[Content]) -> String {
    blocks
        .iter()
        .filter_map(|c| match c {
            Content::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn assistant_line(m: &AssistantMessage, streaming: bool) -> Option<String> {
    let text = blocks_text(&m.content);
    let who = if streaming {
        "assistant (writing)"
    } else {
        "assistant"
    };
    if !text.trim().is_empty() {
        return Some(one_line(&format!("{who}: {text}")));
    }
    if let Some(err) = m.error_message.as_deref().filter(|e| !e.trim().is_empty()) {
        return Some(one_line(&format!("assistant error: {err}")));
    }
    let thinking = m.content.iter().any(|c| matches!(c, Content::Thinking(_)));
    (streaming && thinking).then(|| "assistant: thinking…".to_owned())
}

fn result_line(result: &AgentToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|c| match c {
            TextContentOrImage::Text(t) => Some(t.text.as_str()),
            TextContentOrImage::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// One feed event as one compact line, or `None` for events that add nothing to read (turn
/// markers, message starts, tool results already shown by their tool call's end, and a streaming
/// frame whose message has since ended).
pub fn render_event(event: &AgentEvent, ended_later: bool) -> Option<String> {
    match event {
        AgentEvent::AgentStart => Some("status: run started".into()),
        AgentEvent::AgentEnd { .. } => Some("status: run ended".into()),
        AgentEvent::RetryScheduled {
            attempt,
            max_retries,
            delay_ms,
            error,
        } => Some(one_line(&format!(
            "status: provider retry {attempt}/{max_retries} in {delay_ms} ms: {error}"
        ))),
        AgentEvent::TurnStart | AgentEvent::TurnEnd { .. } | AgentEvent::MessageStart { .. } => {
            None
        }
        AgentEvent::MessageUpdate { message, .. } => {
            if ended_later {
                None
            } else {
                assistant_line(message, true)
            }
        }
        AgentEvent::MessageEnd { message } => match message {
            AgentMessage::User(u) => {
                let text = match &u.content {
                    UserContent::Text(t) => t.clone(),
                    UserContent::Blocks(b) => blocks_text(b),
                };
                Some(one_line(&format!("user: {text}")))
            }
            AgentMessage::Assistant(m) => assistant_line(m, false),
            AgentMessage::ToolResult(_) | AgentMessage::Custom(_) => None,
        },
        AgentEvent::ToolExecutionStart {
            tool_name, args, ..
        } => Some(one_line(&format!("tool {tool_name} {args}"))),
        AgentEvent::ToolExecutionUpdate { .. } => None,
        AgentEvent::ToolExecutionEnd {
            tool_name,
            result,
            is_error,
            ..
        } => {
            let verdict = if *is_error { "error" } else { "ok" };
            let text = result_line(result);
            Some(one_line(&if text.trim().is_empty() {
                format!("tool {tool_name} {verdict}")
            } else {
                format!("tool {tool_name} {verdict}: {text}")
            }))
        }
    }
}

/// The rendered events, oldest first, keeping only the newest `tail`.
pub fn render_tail(events: &[TimedEvent], tail: usize) -> Vec<String> {
    let last_end = events
        .iter()
        .rposition(|(_, e)| matches!(e, AgentEvent::MessageEnd { .. }));
    let mut lines: Vec<String> = events
        .iter()
        .enumerate()
        .filter_map(|(i, (_, e))| render_event(e, last_end.is_some_and(|end| end > i)))
        .collect();
    let skip = lines.len().saturating_sub(tail);
    lines.drain(..skip);
    lines
}

/// The newest `tail` (already clamped) rendered events of `task_id`'s worker.
pub fn worker_output(source: &dyn WorkerOutputSource, task_id: i64, tail: usize) -> WorkerOutput {
    let Some((feed, live)) = source.worker_feed(task_id) else {
        return WorkerOutput {
            task_id,
            status: OutputStatus::NotFound,
            live: false,
            tail,
            entries: Vec::new(),
            note: Some(format!(
                "#{task_id} has no worker in this chat. amp_worker_output only reads workers this \
                 chat started with amp_run_ticket; read the ticket's comments instead."
            )),
        };
    };
    let (events, _) = feed.tail(tail.saturating_mul(WORKER_OUTPUT_READ_FACTOR));
    let entries = render_tail(&events, tail);
    let note = entries.is_empty().then(|| {
        if live {
            format!("the worker on #{task_id} has no output yet.")
        } else {
            format!(
                "the worker on #{task_id} has finished and none of its output is left to show \
                 (its session file is gone)."
            )
        }
    });
    WorkerOutput {
        task_id,
        status: if live {
            OutputStatus::Live
        } else {
            OutputStatus::Finished
        },
        live,
        tail,
        entries,
        note,
    }
}

/// `amp_worker_output`'s arguments: `task_id` may come as a string; `tail` is optional.
fn parse_output_args(params: &Value) -> Result<(i64, usize), String> {
    if !params.is_object() {
        return Err(format!("arguments must be a JSON object, not {params}"));
    }
    let task_id = match params.get("task_id") {
        None | Some(Value::Null) => return Err("task_id is required".into()),
        Some(v) => task_id_arg(params)
            .filter(|id| *id > 0)
            .ok_or_else(|| format!("task_id must be a ticket id, not {v}"))?,
    };
    let tail = match params.get("tail") {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) if n.as_i64().is_some_and(|n| n <= 0) => Some(0),
        Some(v) => Some(
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
                .ok_or_else(|| format!("tail must be a whole number, not {v}"))?,
        ),
    };
    Ok((task_id, clamp_tail(tail)))
}

/// `amp_worker_output {task_id, tail?}`: the newest events of one of the manager's workers.
pub struct WorkerOutputTool {
    source: Arc<dyn WorkerOutputSource>,
    schema: Tool,
}

impl WorkerOutputTool {
    pub fn new(sup: Arc<Supervisor>) -> Self {
        Self::with_source(sup)
    }

    /// The tool on any [`WorkerOutputSource`] (tests use a fake).
    pub fn with_source(source: Arc<dyn WorkerOutputSource>) -> Self {
        let schema = Tool {
            name: WORKER_OUTPUT_TOOL.to_owned(),
            description: format!(
                "Show what a worker you started with amp_run_ticket in this chat has been doing: \
                 its newest events, oldest first, one compact line each (tool calls and their \
                 results, assistant text, user messages, run status). Works while it runs and \
                 after it finished. Read-only: it never stops, steers or closes anything. \
                 Returns `status` (live, finished or not_found), `live`, `tail` and `entries`. \
                 `tail` defaults to {WORKER_OUTPUT_DEFAULT_TAIL}, at most \
                 {WORKER_OUTPUT_MAX_TAIL}."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": {"type": "integer", "description": "REQUIRED. The ticket whose worker to read."},
                    "tail": {"type": "integer", "minimum": 1, "maximum": WORKER_OUTPUT_MAX_TAIL, "description": format!("Optional. How many recent entries (default {WORKER_OUTPUT_DEFAULT_TAIL}, at most {WORKER_OUTPUT_MAX_TAIL}).")}
                },
                "required": ["task_id"],
                "additionalProperties": false
            })
            .into(),
            constrained_sampling: None,
        };
        Self { source, schema }
    }
}

impl std::fmt::Debug for WorkerOutputTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkerOutputTool").finish_non_exhaustive()
    }
}

#[async_trait::async_trait]
impl AgentTool for WorkerOutputTool {
    fn schema(&self) -> &Tool {
        &self.schema
    }

    fn label(&self) -> &str {
        "Worker output"
    }

    async fn execute(
        &self,
        _tool_call_id: &str,
        params: Value,
        _signal: CancellationToken,
        _on_update: Arc<dyn Fn(ToolResultPartial) + Send + Sync>,
    ) -> Result<AgentToolResult, ToolError> {
        let (task_id, tail) = parse_output_args(&params).map_err(ToolError::Validation)?;
        let out = worker_output(self.source.as_ref(), task_id, tail);
        let status = serde_json::to_value(out.status).unwrap_or(Value::Null);
        let mut text = format!(
            "#{task_id} worker: {} ({} of at most {tail} entries)",
            status.as_str().unwrap_or_default(),
            out.entries.len()
        );
        if let Some(note) = &out.note {
            text.push('\n');
            text.push_str(note);
        }
        for line in &out.entries {
            text.push_str("\n- ");
            text.push_str(line);
        }
        let mut result = AgentToolResult::text(text);
        result.details = serde_json::to_value(&out).unwrap_or(Value::Null);
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasons_are_one_required_line_of_at_most_200_chars() {
        assert_eq!(
            normalize_reason("  wrong\n approach\t ").unwrap(),
            "wrong approach"
        );
        assert!(normalize_reason(" \n ").is_err());
        assert!(normalize_reason(&"x".repeat(REASON_MAX_CHARS)).is_ok());
        assert!(normalize_reason(&"x".repeat(REASON_MAX_CHARS + 1)).is_err());
    }

    #[test]
    fn arguments_need_a_positive_task_id_and_a_reason() {
        assert_eq!(
            parse_args(&json!({"task_id": "42", "reason": "stuck"})).unwrap(),
            (42, "stuck".to_owned())
        );
        assert!(parse_args(&json!({"reason": "stuck"})).is_err());
        assert!(parse_args(&json!({"task_id": 0, "reason": "stuck"})).is_err());
        assert!(parse_args(&json!({"task_id": 4})).is_err());
        assert!(parse_args(&json!([1])).is_err());
    }

    #[test]
    fn statuses_serialize_as_the_kb_contract_names_them() {
        for s in [
            StopStatus::Stopped,
            StopStatus::StoppedNotReturned,
            StopStatus::AlreadyStopping,
            StopStatus::AlreadyFinished,
            StopStatus::ClosedBeforeStop,
            StopStatus::NotDispatched,
            StopStatus::Stopping,
            StopStatus::NotFound,
        ] {
            assert_eq!(serde_json::to_value(s).unwrap(), json!(s.as_str()));
        }
    }

    #[test]
    fn restart_and_resume_arguments() {
        let (what, id, reason, opts) =
            parse_relaunch_args(&json!({"task_id": 7, "reason": " stuck\n"}), false).unwrap();
        assert_eq!((what, id, reason.as_str()), (Relaunch::Restart, 7, "stuck"));
        assert_eq!(opts, RelaunchOptions::default());
        assert!(parse_relaunch_args(&json!({"task_id": 7}), false).is_err());
        assert!(
            parse_relaunch_args(
                &json!({"task_id": 7, "reason": "x", "mode": "replay"}),
                false
            )
            .is_err(),
            "restart takes no mode"
        );

        let (what, ..) = parse_relaunch_args(
            &json!({"task_id": 7, "reason": "x", "mode": "continue"}),
            true,
        )
        .unwrap();
        assert_eq!(what, Relaunch::Resume(ResumeMode::Continue));
        let (what, _, _, opts) = parse_relaunch_args(
            &json!({"task_id": "7", "reason": "x", "mode": "replay", "agent_id": "amp:amp-worker-backend", "instructions": "go"}),
            true,
        )
        .unwrap();
        assert_eq!(what, Relaunch::Resume(ResumeMode::Replay));
        assert_eq!(opts.agent_id.as_deref(), Some("amp:amp-worker-backend"));
        assert_eq!(opts.instructions.as_deref(), Some("go"));
        assert!(parse_relaunch_args(&json!({"task_id": 7, "reason": "x"}), true).is_err());
        assert!(
            parse_relaunch_args(&json!({"task_id": 7, "reason": "x", "mode": "redo"}), true)
                .is_err()
        );
        assert!(
            parse_relaunch_args(
                &json!({"task_id": 7, "reason": "x", "mode": "continue", "agent_id": 3}),
                true
            )
            .is_err()
        );
    }

    #[test]
    fn restart_and_resume_set_only_their_own_request_fields() {
        assert_eq!(
            Relaunch::Restart.request_fields(),
            (None, Some(ControlNote::Restarted))
        );
        assert_eq!(
            Relaunch::Resume(ResumeMode::Replay).request_fields(),
            (
                Some(ResumeMode::Replay),
                Some(ControlNote::Resumed(ResumeMode::Replay))
            )
        );
        assert_eq!(ControlNote::Restarted.note(), "restarted");
        assert_eq!(
            ControlNote::Resumed(ResumeMode::Continue).note(),
            "resumed:continue"
        );
        assert_eq!(Relaunch::Restart.tool(), RESTART_WORKER_TOOL);
        assert_eq!(
            Relaunch::Resume(ResumeMode::Continue).tool(),
            RESUME_WORKER_TOOL
        );
    }

    #[test]
    fn relaunch_instructions_say_why_and_to_read_the_newest_comments() {
        let text = relaunch_instructions(Relaunch::Restart, "wrong approach", Some(" also X "));
        assert!(
            text.contains("restarted") && text.contains("wrong approach"),
            "{text}"
        );
        assert!(text.contains("newest comments"), "{text}");
        assert!(text.ends_with("also X"), "{text}");
        let text = relaunch_instructions(Relaunch::Resume(ResumeMode::Continue), "r", None);
        assert!(text.contains("resumed this worker (continue)"), "{text}");
        assert!(text.contains("newest comments"), "{text}");
    }

    #[test]
    fn relaunch_statuses_serialize_and_map_resume_refusals() {
        use crate::supervisor::ResumeRefusal;
        for s in [
            RelaunchStatus::Restarted,
            RelaunchStatus::Resumed,
            RelaunchStatus::Busy,
            RelaunchStatus::NoSession,
            RelaunchStatus::NothingToReplay,
            RelaunchStatus::ClosedBeforeStop,
            RelaunchStatus::NotFound,
            RelaunchStatus::Refused,
        ] {
            assert_eq!(serde_json::to_value(s).unwrap(), json!(s.as_str()));
        }
        for r in [
            ResumeRefusal::NoSession,
            ResumeRefusal::Busy,
            ResumeRefusal::NothingToReplay,
        ] {
            let s = RelaunchStatus::from_refusal_code(r.code()).expect("mapped");
            assert_eq!(s.as_str(), r.code());
        }
        assert_eq!(RelaunchStatus::from_refusal_code("other"), None);
    }

    /// #4281: a resume waits for the stopped run's session lock, but only until the limit.
    #[tokio::test]
    async fn the_session_wait_ends_when_the_lock_frees_or_the_limit_runs_out() {
        use tokio::time::Instant;
        // Never /tmp (D13): cargo's target tmp dir, as the session_lock tests do.
        let dir = std::env::var_os("CARGO_TARGET_TMPDIR")
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("CARGO_MANIFEST_DIR")
                    .map(|d| std::path::PathBuf::from(d).join("../../target").join("tmp"))
            })
            .unwrap_or_else(|| std::path::PathBuf::from("target/tmp"))
            .join("amp-core-worker-control")
            .join("session-wait");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let session = dir.join("1-a.jsonl");
        let cancel = CancellationToken::new();

        // Free: at once.
        assert!(wait_session_free(&session, Instant::now(), &cancel).await);

        // Held past the limit: false, after waiting out the limit.
        let held = crate::session_lock::claim_session_lock(&session).unwrap();
        let start = Instant::now();
        let limit = Duration::from_millis(150);
        assert!(!wait_session_free(&session, start + limit, &cancel).await);
        assert!(start.elapsed() >= limit, "gave up early");

        // Freed during the wait: true, before the limit.
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            drop(held);
        });
        let start = Instant::now();
        assert!(wait_session_free(&session, start + Duration::from_secs(10), &cancel).await);
        assert!(start.elapsed() < Duration::from_secs(5));
        release.await.unwrap();

        // Cancelled: false at once, even with time left.
        let _held = crate::session_lock::claim_session_lock(&session).unwrap();
        cancel.cancel();
        let start = Instant::now();
        assert!(!wait_session_free(&session, start + Duration::from_secs(10), &cancel).await);
        assert!(start.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_relaunch_of_one_ticket_is_refused_until_the_first_ends() {
        let sup = 0u8;
        let key = (std::ptr::from_ref(&sup) as usize, 4240);
        let take = || InFlight::take_key(key);
        let first = take().expect("the first call takes the ticket");
        assert!(take().is_none(), "a concurrent second call is refused");
        drop(first);
        assert!(take().is_some(), "free again once the first call ended");
    }

    // -- #6092: amp_steer_worker ------------------------------------------------------------

    /// A supervisor stand-in: the tickets with a live worker, each with the queue of messages
    /// it was handed (text, from), and the tickets whose worker has finished.
    #[derive(Default)]
    struct FakeWorkers {
        live: Mutex<std::collections::HashMap<i64, Vec<(String, String)>>>,
        finished: HashSet<i64>,
        not_ready: HashSet<i64>,
    }

    #[async_trait::async_trait]
    impl SteerTarget for FakeWorkers {
        async fn steer(&self, task_id: i64, text: &str, from: &str) -> Result<(), SteerError> {
            if self.not_ready.contains(&task_id) {
                return Err(SteerError::NotReady(task_id));
            }
            match self.live.lock().unwrap().get_mut(&task_id) {
                Some(queue) => {
                    queue.push((text.to_owned(), from.to_owned()));
                    Ok(())
                }
                None if self.finished.contains(&task_id) => Err(SteerError::Finished(task_id)),
                None => Err(SteerError::NotFound(task_id)),
            }
        }
    }

    async fn call_steer(target: Arc<dyn SteerTarget>, args: Value) -> Result<Value, ToolError> {
        let tool = SteerWorkerTool::with_target(target);
        assert_eq!(tool.schema().name, STEER_WORKER_TOOL);
        tool.execute("call-1", args, CancellationToken::new(), Arc::new(|_| {}))
            .await
            .map(|r| r.details)
    }

    #[test]
    fn steer_schema_requires_task_id_and_message() {
        let tool = SteerWorkerTool::with_target(Arc::new(FakeWorkers::default()));
        let schema = serde_json::to_value(&tool.schema().parameters).unwrap();
        assert_eq!(schema["required"], json!(["task_id", "message"]));
        assert_eq!(schema["additionalProperties"], json!(false));
        assert_eq!(tool.schema().name, "amp_steer_worker");
    }

    #[test]
    fn steer_arguments_need_a_positive_task_id_and_a_message() {
        assert_eq!(
            parse_steer_args(&json!({"task_id": "#42", "message": "  use pgx\n not sqlx "}))
                .unwrap(),
            (42, "use pgx\n not sqlx".to_owned())
        );
        assert!(parse_steer_args(&json!({"message": "x"})).is_err());
        assert!(parse_steer_args(&json!({"task_id": -1, "message": "x"})).is_err());
        assert!(parse_steer_args(&json!({"task_id": 4, "message": " \n "})).is_err());
        assert!(parse_steer_args(&json!({"task_id": 4})).is_err());
        let long = "x".repeat(STEER_MESSAGE_MAX_CHARS + 1);
        assert!(parse_steer_args(&json!({"task_id": 4, "message": long})).is_err());
    }

    /// A live worker's queue gets the manager's message, wrapped, from "manager"; the result says
    /// it was live and delivered.
    #[tokio::test]
    async fn steering_a_live_worker_enqueues_the_message() {
        let fake = Arc::new(FakeWorkers::default());
        fake.live.lock().unwrap().insert(6092, Vec::new());
        let out = call_steer(
            fake.clone(),
            json!({"task_id": 6092, "message": "the schema moved to v2; read it first"}),
        )
        .await
        .expect("answers");
        assert_eq!(out["status"], "delivered");
        assert_eq!(out["live"], true);
        assert_eq!(out["delivered"], true);
        assert_eq!(out["action"], "steer");
        assert!(out.get("error").is_none(), "{out}");

        let queue = fake.live.lock().unwrap()[&6092].clone();
        assert_eq!(queue.len(), 1, "exactly one message queued");
        let (text, from) = &queue[0];
        assert_eq!(from, MANAGER_STEER_FROM);
        assert!(
            text.contains("the schema moved to v2; read it first"),
            "{text}"
        );
        assert!(
            text.starts_with("[message from your manager about #6092"),
            "{text}"
        );
        assert!(text.contains("not a new task"), "{text}");
    }

    /// A ticket with no worker in this chat is a clear not_found error, and nothing is queued.
    #[tokio::test]
    async fn steering_an_unknown_task_returns_a_clear_error() {
        let fake = Arc::new(FakeWorkers::default());
        fake.live.lock().unwrap().insert(1, Vec::new());
        let out = call_steer(fake.clone(), json!({"task_id": 999, "message": "hello"}))
            .await
            .expect("answers");
        assert_eq!(out["status"], "not_found");
        assert_eq!(out["live"], false);
        assert_eq!(out["delivered"], false);
        assert_eq!(out["retryable"], false);
        assert_eq!(out["error"], "#999 has no worker in this chat");
        assert!(
            out["note"]
                .as_str()
                .unwrap()
                .contains("no worker in this chat"),
            "{out}"
        );
        assert!(fake.live.lock().unwrap()[&1].is_empty(), "nothing queued");
    }

    #[tokio::test]
    async fn steer_statuses_say_whether_the_worker_is_live_and_retryable() {
        let fake = FakeWorkers {
            finished: HashSet::from([5]),
            not_ready: HashSet::from([6]),
            ..FakeWorkers::default()
        };
        let done = steer_worker(&fake, 5, "x").await;
        assert_eq!(
            (done.status, done.live, done.retryable),
            (SteerStatus::Finished, false, false)
        );
        let queued = steer_worker(&fake, 6, "x").await;
        assert_eq!(
            (queued.status, queued.live, queued.retryable),
            (SteerStatus::NotReady, true, true)
        );
        for (e, s) in [
            (SteerError::Stopping(1), SteerStatus::Stopping),
            (SteerError::Closing(1), SteerStatus::Closing),
            (SteerError::Closed(1), SteerStatus::Closed),
            (SteerError::Failed(1, "x".into()), SteerStatus::Failed),
        ] {
            assert_eq!(SteerStatus::of(&e), s);
            assert!(s.live(), "{s:?}");
            assert_eq!(serde_json::to_value(s).unwrap(), s.as_str());
        }
    }

    // -- amp_worker_output (#6111) ---------------------------------------------------------------

    /// Workers as a [`WorkerOutputSource`] sees them: a feed per ticket and whether it is live.
    #[derive(Default)]
    struct FakeFeeds(std::collections::HashMap<i64, (Arc<WorkerFeed>, bool)>);

    impl WorkerOutputSource for FakeFeeds {
        fn worker_feed(&self, task_id: i64) -> Option<(Arc<WorkerFeed>, bool)> {
            self.0.get(&task_id).map(|(f, l)| (Arc::clone(f), *l))
        }
    }

    /// A feed with a run start and `calls` tool calls (a start and an end each).
    fn feed_with_calls(calls: usize) -> Arc<WorkerFeed> {
        let feed = WorkerFeed::new();
        feed.push(&AgentEvent::AgentStart);
        for i in 0..calls {
            feed.push(&AgentEvent::TurnStart);
            feed.push(&AgentEvent::ToolExecutionStart {
                tool_call_id: format!("c{i}"),
                tool_name: "bash".into(),
                args: json!({"command": format!("echo {i}")}),
            });
            feed.push(&AgentEvent::ToolExecutionEnd {
                tool_call_id: format!("c{i}"),
                tool_name: "bash".into(),
                result: AgentToolResult::text(format!("out {i}")),
                is_error: i % 2 == 1,
            });
        }
        feed
    }

    async fn call_output(source: Arc<dyn WorkerOutputSource>, args: Value) -> Value {
        let tool = WorkerOutputTool::with_source(source);
        assert_eq!(tool.schema().name, WORKER_OUTPUT_TOOL);
        tool.execute("call-1", args, CancellationToken::new(), Arc::new(|_| {}))
            .await
            .expect("answers")
            .details
    }

    #[test]
    fn output_tail_defaults_to_40_and_clamps_to_1_through_200() {
        assert_eq!(clamp_tail(None), WORKER_OUTPUT_DEFAULT_TAIL);
        assert_eq!(clamp_tail(None), 40);
        assert_eq!(clamp_tail(Some(0)), 1);
        assert_eq!(clamp_tail(Some(7)), 7);
        assert_eq!(clamp_tail(Some(200)), 200);
        assert_eq!(clamp_tail(Some(201)), WORKER_OUTPUT_MAX_TAIL);
        assert_eq!(clamp_tail(Some(u64::MAX)), 200);
        let parse = |v: Value| parse_output_args(&v);
        assert_eq!(parse(json!({"task_id": 9})).unwrap(), (9, 40));
        assert_eq!(
            parse(json!({"task_id": "#9", "tail": 5000})).unwrap(),
            (9, 200)
        );
        assert_eq!(parse(json!({"task_id": 9, "tail": -3})).unwrap(), (9, 1));
        assert_eq!(parse(json!({"task_id": 9, "tail": "12"})).unwrap(), (9, 12));
        assert!(parse(json!({"task_id": 9, "tail": "lots"})).is_err());
        assert!(parse(json!({"tail": 3})).is_err());
        assert!(parse(json!({"task_id": 0})).is_err());
        let tool = WorkerOutputTool::with_source(Arc::new(FakeFeeds::default()));
        let schema = serde_json::to_value(&tool.schema().parameters).unwrap();
        assert_eq!(schema["required"], json!(["task_id"]));
        assert_eq!(schema["properties"]["tail"]["maximum"], json!(200));
    }

    /// A live worker returns exactly `tail` entries, the newest, oldest first; a large `tail` is
    /// clamped to 200 and never returns more than that.
    #[tokio::test]
    async fn output_returns_at_most_tail_newest_entries_of_a_live_worker() {
        let mut feeds = FakeFeeds::default();
        feeds.0.insert(6111, (feed_with_calls(300), true));
        let source: Arc<dyn WorkerOutputSource> = Arc::new(feeds);

        let out = call_output(Arc::clone(&source), json!({"task_id": 6111, "tail": 3})).await;
        assert_eq!(out["status"], "live");
        assert_eq!(out["live"], true);
        assert_eq!(out["tail"], 3);
        assert_eq!(
            out["entries"],
            json!([
                "tool bash ok: out 298",
                r#"tool bash {"command":"echo 299"}"#,
                "tool bash error: out 299",
            ])
        );

        let out = call_output(Arc::clone(&source), json!({"task_id": 6111, "tail": 9999})).await;
        assert_eq!(out["tail"], 200);
        assert_eq!(out["entries"].as_array().unwrap().len(), 200);

        let out = call_output(source, json!({"task_id": 6111})).await;
        assert_eq!(out["entries"].as_array().unwrap().len(), 40);
    }

    /// A finished worker's short feed comes back whole, with its status lines; streaming frames
    /// of a message that ended are not repeated.
    #[tokio::test]
    async fn output_reads_a_finished_worker_and_skips_noise() {
        let feed = feed_with_calls(1);
        let mut msg = AssistantMessage::empty(rpi_ai::types::Api::AnthropicMessages, "p", "m", 0);
        msg.content.push(Content::Text(rpi_ai::types::TextContent {
            kind: Default::default(),
            text: "all\n done".into(),
            text_signature: None,
        }));
        feed.push(&AgentEvent::MessageEnd {
            message: AgentMessage::Assistant(Box::new(msg)),
        });
        feed.push(&AgentEvent::AgentEnd { messages: vec![] });
        let mut feeds = FakeFeeds::default();
        feeds.0.insert(7, (feed, false));
        let out = call_output(Arc::new(feeds), json!({"task_id": 7, "tail": 50})).await;
        assert_eq!(out["status"], "finished");
        assert_eq!(out["live"], false);
        assert_eq!(
            out["entries"],
            json!([
                "status: run started",
                r#"tool bash {"command":"echo 0"}"#,
                "tool bash ok: out 0",
                "assistant: all done",
                "status: run ended",
            ])
        );
    }

    /// A ticket with no worker in this chat is not_found with no entries and a clear note.
    #[tokio::test]
    async fn output_of_an_unknown_task_is_not_found() {
        let mut feeds = FakeFeeds::default();
        feeds.0.insert(1, (feed_with_calls(2), true));
        let out = call_output(Arc::new(feeds), json!({"task_id": 999, "tail": 5})).await;
        assert_eq!(out["status"], "not_found");
        assert_eq!(out["live"], false);
        assert_eq!(out["entries"], json!([]));
        assert!(
            out["note"]
                .as_str()
                .unwrap()
                .contains("#999 has no worker in this chat"),
            "{out}"
        );
    }

    #[test]
    fn output_lines_are_one_line_and_bounded() {
        let long = "word ".repeat(200);
        let line = one_line(&long);
        assert_eq!(line.chars().count(), WORKER_OUTPUT_LINE_MAX_CHARS);
        assert!(line.ends_with('…'));
        assert!(!one_line("a\n\tb").contains('\n'));
    }
}

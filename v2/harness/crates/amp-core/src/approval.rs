//! Plan approval and the steps only a person takes, in the web UI (#2171, epic 162).
//!
//! Since #2167 AMP refuses every agent attempt to approve a plan, approve an artifact, mark a
//! person's ticket done or turn plan approval off: "… is done by a person in the AMP web UI, not by
//! an agent or over MCP: <link>. Stop and ask your person to do it there." It also refuses to
//! dispatch (or complete) a ticket nobody approved: before #2198 one "planned after the plan was
//! last approved"; since #2198 (per-ticket approval) a ticket that "isn't approved … since it was
//! planned or its scope last changed", which "Its owner approves … (a project lead may approve it
//! on their behalf)". The prompts (#2169)
//! tell the manager to hand the link to its person and stop; this module makes the harness hold
//! it to that:
//!
//! - [`refusal`] recognises those refusals in a tool error's text, for the TUI's notice
//!   (`amp-tui`'s `ApprovalNotice`) and the metadata poller's refresh.
//! - [`end_turn_on_refusal`] is the manager's `after_tool_call` hook: a refused call ends the
//!   tool batch (`terminate`), and a line tells the model why.
//! - [`ManagerGuard`] is the manager's `before_tool_call` hook, before the role policy. Once a
//!   refusal came back since the user's last message, every further tool call in the run is
//!   blocked with `terminate`, so a batch that was not all refusals still ends at the next turn
//!   instead of retrying another way. It also keeps the manager's `amp_complete_task` and
//!   `amp_claim_task` to the tickets its user named in this session or that it dispatched itself
//!   (status questions are read-only; never touch a ticket nobody asked about). Whether a ticket
//!   is a person's is the server's call: completing one is refused there, with its link.
//!
//! `amp_approve_plan`, and `amp_update_project_settings` with `require_plan_approval` or
//! `open_reassign`, are denied to every role by the role policy itself
//! ([`crate::policy::person_only`]).

use std::{collections::BTreeSet, future::Future, pin::Pin, sync::Arc};

use rpi_agent::{
    AfterToolCall, AfterToolCallContext, AfterToolCallResult, AgentContext, AgentMessage,
    BeforeToolCall, BeforeToolCallContext, BeforeToolCallResult, TextContentOrImage,
};
use rpi_ai::types::{Content, UserContent};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// A refused call's own row in the chat (#2226): the approval notice under it carries the
/// server's sentence. The TUI draws it, and the manager feed's `tool_end.refused_line` carries it
/// (#2388) so a remote viewer shows the same line.
pub const REFUSED_LINE: &str = "AMP refused: this needs a person in the AMP web UI (below)";

/// The UI-only refusal (`authz.UIOnly` in amp-api).
pub const UI_ONLY_MARK: &str = "is done by a person in the AMP web UI";
/// The plan-approval gate (`planApprovalGate`, `approvalGate` in amp-api) before #2198.
pub const PLAN_GATE_MARK: &str = "planned after the plan was last approved";
/// The same gates since #2198 (per-ticket approval): "ticket N isn't approved: nobody has approved
/// it since it was planned or its scope last changed" (dispatch), "ticket N can't be completed: it
/// isn't approved since it was planned or its scope last changed" (complete).
pub const TICKET_GATE_MARK: &str = "since it was planned or its scope last changed";
/// Words in the #2198 dispatch refusal saying the ticket's owner approves it.
const OWNER_APPROVES: &str = "Its owner approves it";

/// Tools the manager may use only on tickets its user named or it dispatched.
pub const TICKET_SCOPED_TOOLS: &[&str] = &["amp_complete_task", "amp_claim_task"];
/// Tools that dispatch a ticket in this session (their `task_id` is then in scope).
const DISPATCH_TOOLS: &[&str] = &["amp_run_ticket", "amp_dispatch_task"];

/// What a refusal asks of the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalKind {
    /// The plan waits for a person's approval (the project's My work tab; Flight plan before
    /// #2495).
    PlanApproval,
    /// Another step only a person takes in the web UI (an artifact, a person's ticket, settings).
    PersonInUi,
}

/// A refusal recognised in a tool error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub kind: RefusalKind,
    /// The server's sentence(s), without the JSON detail `amp_approve_plan` appends.
    pub message: String,
    /// The link the server gave (absolute, or relative when AMP has no public URL). Untrusted:
    /// show it as text; build clickable links from the instance's own URL helpers.
    pub link: Option<String>,
    /// `/project/{id}/…` in the link (a canonical `/t/` link names no project).
    pub project_id: Option<i64>,
    /// `/t/{id}` or `/t/{CODE}-{id}` in the link (AMP #131), `?task={id}` (older AMPs), or the
    /// "ticket N" a plan-gate refusal names.
    pub ticket_id: Option<i64>,
    /// The server approves per ticket (#2198): the refusal is about one ticket, approved by its
    /// owner (or a project lead on their behalf), not by whoever approves the plan.
    pub per_ticket: bool,
}

/// Recognises an approval or UI-only refusal in a tool error's text.
pub fn refusal(text: &str) -> Option<Refusal> {
    let ui = text.contains(UI_ONLY_MARK);
    let ticket_gate = text.contains(TICKET_GATE_MARK);
    let gate = ticket_gate || text.contains(PLAN_GATE_MARK);
    if !ui && !gate {
        return None;
    }
    // amp_approve_plan appends its status JSON after the sentence; the harness appends
    // [`TURN_ENDED`] when it ends the manager's turn.
    let message = text.split("[amp-harness]").next().unwrap_or(text);
    let message = match message.find(" {\"") {
        Some(i) => &message[..i],
        None => message,
    };
    let message = message.split_whitespace().collect::<Vec<_>>().join(" ");
    let message = server_sentence(&message).to_owned();
    let link = find_link(&message);
    let project_id = link.as_deref().and_then(|l| number_after(l, "/project/"));
    let ticket_id = link
        .as_deref()
        .and_then(|l| ticket_in_link(l).or_else(|| number_after(l, "task=")))
        .or_else(|| gate.then(|| ticket_named(text)).flatten());
    // The approval page: My work (`/project/N/my-work?approve=all`, #2495), or Flight plan
    // (`/project/N/plan`) from an AMP older than My work.
    let plan_link = link
        .as_deref()
        .is_some_and(|l| crate::meta::is_my_work_link(l) || crate::meta::is_flight_plan_link(l));
    let kind = if gate || plan_link || message.contains("Plan approval is done by a person") {
        RefusalKind::PlanApproval
    } else {
        RefusalKind::PersonInUi
    };
    let per_ticket = ticket_gate || message.contains(OWNER_APPROVES);
    Some(Refusal {
        kind,
        message,
        link,
        project_id,
        ticket_id,
        per_ticket,
    })
}

/// AMP's own sentence in a tool error, without the transport's wrapping before it:
/// `tool error: amp_x: `, `AMP refused to dispatch ticket #N: ` (`amp_run_ticket`, #2226),
/// `tools/call amp_x: Mcp error: -32603: `.
pub fn server_sentence(text: &str) -> &str {
    let mut text = text.trim();
    if let Some(at) = text.find("Mcp error: ") {
        text = &text[at + "Mcp error: ".len()..];
        // The JSON-RPC code, `-32603: `.
        if let Some((code, rest)) = text.split_once(": ")
            && !code.is_empty()
            && code
                .trim_start_matches('-')
                .chars()
                .all(|c| c.is_ascii_digit())
        {
            text = rest;
        }
        return text.trim_start();
    }
    if let Some(rest) = text.strip_prefix("tool error: ") {
        text = rest;
    }
    if let Some(rest) = text.strip_prefix("AMP refused to dispatch ticket #")
        && let Some((id, rest)) = rest.split_once(": ")
        && id.chars().all(|c| c.is_ascii_digit())
    {
        text = rest;
    }
    // A tool's name (`amp_dispatch_task: `), as `tools/call amp_x: ` without an MCP code.
    let text = text.strip_prefix("tools/call ").unwrap_or(text);
    match text.split_once(": ") {
        Some((name, rest)) if name.starts_with("amp_") && !name.contains(' ') => rest.trim_start(),
        _ => text,
    }
}

/// The first "ticket N" or "ticket #N" in `text`.
fn ticket_named(text: &str) -> Option<i64> {
    text.match_indices("ticket ").find_map(|(i, m)| {
        let rest = &text[i + m.len()..];
        number_after(rest.strip_prefix('#').unwrap_or(rest), "")
    })
}

/// The first `http(s)://…` or `/project/…` token, without trailing punctuation.
fn find_link(text: &str) -> Option<String> {
    text.split_whitespace()
        .find(|w| {
            w.starts_with("http://")
                || w.starts_with("https://")
                || w.starts_with("/project/")
                || w.starts_with("/t/")
        })
        .map(|w| {
            w.trim_end_matches(['.', ',', ';', ')', '"', '\''])
                .to_owned()
        })
        .filter(|w| !w.is_empty())
}

/// The ticket a canonical link opens: `/t/34` or `/t/BA-34` (the trailing number; ids are
/// global), relative or absolute. None for any other link.
fn ticket_in_link(link: &str) -> Option<i64> {
    let start = link.find("/t/")? + "/t/".len();
    let r: String = link[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '%')
        .collect();
    let digits = r.rsplit('-').next()?;
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

/// Whether the server's link is a canonical ticket link (`/t/…`, AMP #131): the web UI finds
/// the ticket's project by itself.
pub fn is_ticket_link(link: &str) -> bool {
    ticket_in_link(link).is_some()
}

fn number_after(text: &str, prefix: &str) -> Option<i64> {
    let start = text.find(prefix)? + prefix.len();
    let digits: String = text[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// The text of a tool result's content.
fn result_text(content: &[TextContentOrImage]) -> String {
    content
        .iter()
        .filter_map(|c| match c {
            TextContentOrImage::Text(t) => Some(t.text.as_str()),
            TextContentOrImage::Image(_) => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The line added to a refused result, so the model knows the turn ended on purpose.
pub const TURN_ENDED: &str = "[amp-harness] This needs a person in the AMP web UI. The harness \
     ended your turn: your user sees the link. When they're back, give them the link and what to \
     click, and wait; don't look for another way round it.";

type AfterFuture = Pin<Box<dyn Future<Output = Option<AfterToolCallResult>> + Send>>;
type BeforeFuture = Pin<Box<dyn Future<Output = Option<BeforeToolCallResult>> + Send>>;

/// The manager's `after_tool_call` hook: a refused call terminates the batch (rpi ends the run
/// when every call in the batch terminates; [`ManagerGuard`] covers the rest).
pub fn end_turn_on_refusal() -> AfterToolCall {
    Arc::new(
        |ctx: AfterToolCallContext<'_>, _signal: CancellationToken| -> AfterFuture {
            let result = if ctx.is_error && refusal(&result_text(&ctx.result.content)).is_some() {
                let mut content = ctx.result.content.clone();
                content.push(TextContentOrImage::text(TURN_ENDED));
                Some(AfterToolCallResult {
                    content: Some(content),
                    terminate: Some(true),
                    ..Default::default()
                })
            } else {
                None
            };
            Box::pin(async move { result })
        },
    )
}

/// The manager's extra `before_tool_call` rules (checked before the role policy).
#[derive(Debug, Clone, Default)]
pub struct ManagerGuard;

/// Why the guard blocked a call. `Display` is what the model reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardDenial {
    /// A refusal came back since the user's last message: the run is over.
    AfterRefusal,
    /// `amp_complete_task` / `amp_claim_task` on a ticket nobody asked about.
    OutOfScope { tool: String, ticket: Option<i64> },
}

impl std::fmt::Display for GuardDenial {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GuardDenial::AfterRefusal => write!(
                f,
                "Not run: AMP refused an earlier call because it needs a person in the AMP web UI, \
                 so the harness ended this turn. Give your user the link and wait."
            ),
            GuardDenial::OutOfScope { tool, ticket } => {
                let which = ticket.map_or_else(|| "this ticket".to_owned(), |t| format!("#{t}"));
                write!(
                    f,
                    "Denied by the amp-manager tool policy: `{tool}` on {which}, which your user \
                     didn't name in this session and you didn't dispatch. Only touch the tickets \
                     you were asked about; status questions are read-only. A person's own ticket \
                     is marked done by them in the AMP web UI. Tell your user what you see and \
                     ask before acting."
                )
            }
        }
    }
}

impl ManagerGuard {
    /// `Err` when the call must not run, given the conversation so far.
    pub fn check(
        &self,
        tool: &str,
        args: &Value,
        context: &AgentContext,
    ) -> Result<(), GuardDenial> {
        if refused_since_last_user(&context.messages) {
            return Err(GuardDenial::AfterRefusal);
        }
        if TICKET_SCOPED_TOOLS.contains(&tool) {
            let ticket = id_of(&args["task_id"]);
            let in_scope = ticket.is_some_and(|t| {
                user_named(&context.messages).contains(&t)
                    || dispatched(&context.messages).contains(&t)
            });
            if !in_scope {
                return Err(GuardDenial::OutOfScope {
                    tool: tool.to_owned(),
                    ticket,
                });
            }
        }
        Ok(())
    }

    /// The hook: the guard, then `next` for allowed calls.
    pub fn before_tool_call_then(self: &Arc<Self>, next: Option<BeforeToolCall>) -> BeforeToolCall {
        let this = Arc::clone(self);
        Arc::new(
            move |ctx: BeforeToolCallContext<'_>, signal: CancellationToken| -> BeforeFuture {
                match this.check(&ctx.tool_call.name, ctx.args, ctx.context) {
                    Err(denial) => {
                        let terminate = denial == GuardDenial::AfterRefusal;
                        let result = BeforeToolCallResult {
                            block: true,
                            reason: Some(denial.to_string()),
                            terminate,
                            args: None,
                        };
                        Box::pin(async move { Some(result) })
                    }
                    Ok(()) => match &next {
                        Some(next) => next(ctx, signal),
                        None => Box::pin(async { None }),
                    },
                }
            },
        )
    }
}

/// A tool call's `task_id` argument (`9`, `"9"`, `"#9"`).
pub fn task_id_arg(args: &Value) -> Option<i64> {
    id_of(&args["task_id"])
}

fn id_of(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().trim_start_matches('#').parse().ok(),
        _ => None,
    }
}

/// Whether an error tool result after the user's last message is a refusal.
pub fn refused_since_last_user(messages: &[AgentMessage]) -> bool {
    messages
        .iter()
        .rev()
        .take_while(|m| !matches!(m, AgentMessage::User(_)))
        .any(|m| match m {
            AgentMessage::ToolResult(r) => {
                r.is_error && refusal(&content_text(&r.content)).is_some()
            }
            _ => false,
        })
}

fn content_text(content: &[Content]) -> String {
    content
        .iter()
        .filter_map(|c| match c {
            Content::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every number the user typed in this session (`#2171`, `2171`, `ticket 2171`).
pub fn user_named(messages: &[AgentMessage]) -> BTreeSet<i64> {
    let mut out = BTreeSet::new();
    for m in messages {
        let AgentMessage::User(u) = m else { continue };
        let text = match &u.content {
            UserContent::Text(s) => s.clone(),
            UserContent::Blocks(blocks) => content_text(blocks),
        };
        out.extend(numbers(&text));
    }
    out
}

/// Digit runs that stand alone as words (`#12`, `12.` count; `v12`, `12px` don't).
fn numbers(text: &str) -> Vec<i64> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_ascii_digit() && (i == 0 || !chars[i - 1].is_alphanumeric()) {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let bounded = i == chars.len() || !chars[i].is_alphanumeric();
            if bounded && let Ok(n) = chars[start..i].iter().collect::<String>().parse() {
                out.push(n);
            }
        } else {
            i += 1;
        }
    }
    out
}

/// Tickets this session dispatched (`amp_run_ticket` / `amp_dispatch_task` calls).
pub fn dispatched(messages: &[AgentMessage]) -> BTreeSet<i64> {
    let mut out = BTreeSet::new();
    for m in messages {
        let AgentMessage::Assistant(a) = m else {
            continue;
        };
        for c in &a.content {
            if let Content::ToolCall(tc) = c
                && DISPATCH_TOOLS.contains(&tc.name.as_str())
                && let Some(id) = id_of(&tc.arguments["task_id"])
            {
                out.insert(id);
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Person confirmation for self-management writes (#4247, story 583).
// ---------------------------------------------------------------------------------------------
//
// A manager tool that writes the harness's own agents, skills or MCP servers (#4252, #4253) must
// first get a "yes" from the person at the keyboard. This is the contract between those tools and
// whatever asks the person (the chat/TUI y/N prompt, #4259):
//
// - [`ConfirmRequest`] says what would be written: the tool, the target path, the scope, a one-line
//   summary and detail lines (a diff, a widening note, a TOML block, a stdio command).
// - [`Confirmer`] is the person's side. Only a front end with a person behind it implements it;
//   [`ChannelConfirmer`] is the ready-made bridge: the tool side sends a [`PendingConfirm`] down a
//   channel and the TUI answers it with [`PendingConfirm::answer`].
// - [`confirm_or_deny`] is the only way a tool asks. It denies when there is no confirmer
//   (headless `run -p`, a worker, a remote viewer), when the person does not answer in time, and
//   when the responder goes away. Nothing approves by default.
//
// There is no auto-approve: [`ConfirmKind::auto_approvable`] is false for every kind, the role
// policy's `ask` is already a deny (`policy.rs`), and the model's own words never reach
// [`Confirmed::Approved`] (an answer comes only through a [`Confirmer`], which the model has no
// handle on).

/// How long a tool waits for the person before [`confirm_or_deny`] denies.
pub const CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// What a confirmation asks the person to allow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ConfirmKind {
    /// A write to the harness's own configuration: an agent, a skill, an MCP server (story 583).
    SelfManagementWrite,
}

impl ConfirmKind {
    /// Whether anything but a person's answer may approve this kind. Always false: no setting,
    /// role policy or model output stands in for the person.
    pub const fn auto_approvable(self) -> bool {
        match self {
            ConfirmKind::SelfManagementWrite => false,
        }
    }

    /// Whether a paired remote device may answer this kind with the `answer` op (protocol.md
    /// 5.9.4, #6272). Always false: a self-management write widens what the agent itself can do,
    /// so it needs a person at the keyboard who can read the detail, with the arm window against
    /// type-ahead; a device signature is weaker than that until the per-prompt step-up exists.
    /// Viewers see it only as "waiting at the laptop" ([`ConfirmRequest::remote_question`]), and
    /// with nobody at the laptop it times out denied ([`CONFIRM_TIMEOUT`]), as without a link.
    pub const fn remote_answerable(self) -> bool {
        match self {
            ConfirmKind::SelfManagementWrite => false,
        }
    }
}

/// The `question_id` of the confirm waiting at the laptop in the `questions` event (5.9.4). One
/// at a time is on screen, so one id does.
pub const REMOTE_CONFIRM_QUESTION_ID: &str = "lc_confirm";

/// A write that waits for the person's "yes".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfirmRequest {
    pub kind: ConfirmKind,
    /// The tool asking (`amp_manage_agent`, `amp_add_mcp_server`, …).
    pub tool: String,
    /// The file or directory that would be written.
    pub path: std::path::PathBuf,
    /// Where it lands: `user` or `repo` (the CLI's `--user`/`--repo`).
    pub scope: String,
    /// One line: what changes ("create agent amp-foo", "edit skill bar").
    pub summary: String,
    /// Shown under the summary, in order: a diff, a permission-widening note (#4246), "this agent
    /// becomes dispatchable", a TOML block or a stdio command (#4253).
    pub details: Vec<String>,
}

impl ConfirmRequest {
    /// A self-management write with no detail lines yet.
    pub fn self_management(
        tool: impl Into<String>,
        path: impl Into<std::path::PathBuf>,
        scope: impl Into<String>,
        summary: impl Into<String>,
    ) -> Self {
        Self {
            kind: ConfirmKind::SelfManagementWrite,
            tool: tool.into(),
            path: path.into(),
            scope: scope.into(),
            summary: summary.into(),
            details: Vec::new(),
        }
    }

    /// Adds a detail line (builder style).
    pub fn detail(mut self, line: impl Into<String>) -> Self {
        self.details.push(line.into());
        self
    }

    /// How a remote viewer sees this request while it waits (5.9.4): a `local_confirm` item that
    /// is not answerable and carries no detail (the fixed "answer at the laptop" text), since the
    /// detail can hold configuration values. A remote `answer` to it is refused `local_only`.
    pub fn remote_question(
        &self,
        asked_at_ms: Option<i64>,
    ) -> crate::remote::envelope::QuestionItem {
        debug_assert!(!self.kind.remote_answerable());
        crate::remote::envelope::QuestionItem::local_confirm(
            REMOTE_CONFIRM_QUESTION_ID,
            asked_at_ms,
        )
    }

    /// The prompt as plain lines, for a front end without its own layout: summary, target, then
    /// the details.
    pub fn prompt_lines(&self) -> Vec<String> {
        let mut lines = vec![
            format!("{} wants to: {}", self.tool, self.summary),
            format!("{} scope: {}", self.scope, self.path.display()),
        ];
        lines.extend(self.details.iter().cloned());
        lines
    }
}

/// Why a confirmation did not approve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DenyReason {
    /// The person said no.
    Declined,
    /// Nobody can answer: headless, a worker, no TUI attached.
    NoResponder,
    /// The person did not answer in time.
    TimedOut,
    /// The responder went away before answering (the TUI closed, the request was dropped).
    ResponderGone,
}

impl std::fmt::Display for DenyReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            DenyReason::Declined => "the person declined it",
            DenyReason::NoResponder => {
                "no person can confirm it here (headless or no TUI); run it from the chat"
            }
            DenyReason::TimedOut => "the person did not confirm it in time",
            DenyReason::ResponderGone => "the confirmation prompt closed before an answer",
        })
    }
}

/// A confirmation's outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirmed {
    Approved,
    Denied(DenyReason),
}

impl Confirmed {
    pub fn is_approved(self) -> bool {
        matches!(self, Confirmed::Approved)
    }

    /// The tool error to return when denied ("not written: …"), `None` when approved.
    pub fn denial_message(self) -> Option<String> {
        match self {
            Confirmed::Approved => None,
            Confirmed::Denied(why) => Some(format!("not written: {why}")),
        }
    }
}

/// The person's side of a confirmation. Implemented only by a front end with a person behind it.
#[async_trait::async_trait]
pub trait Confirmer: Send + Sync {
    /// Shows the request and waits for the person's answer. May wait forever:
    /// [`confirm_or_deny`] bounds it.
    async fn confirm(&self, request: ConfirmRequest) -> Confirmed;
}

/// Asks the person through `confirmer` and waits at most `timeout`. Denies without a confirmer,
/// on timeout, and when the responder goes away. The only way a tool should ask.
pub async fn confirm_or_deny(
    confirmer: Option<&dyn Confirmer>,
    request: ConfirmRequest,
    timeout: std::time::Duration,
) -> Confirmed {
    let Some(confirmer) = confirmer else {
        return Confirmed::Denied(DenyReason::NoResponder);
    };
    debug_assert!(!request.kind.auto_approvable());
    match tokio::time::timeout(timeout, confirmer.confirm(request)).await {
        Ok(answer) => answer,
        Err(_) => Confirmed::Denied(DenyReason::TimedOut),
    }
}

/// A request waiting for the person, as the front end receives it from a [`ChannelConfirmer`].
#[derive(Debug)]
pub struct PendingConfirm {
    pub request: ConfirmRequest,
    reply: tokio::sync::oneshot::Sender<bool>,
}

impl PendingConfirm {
    /// Whether the tool that asked has already given up: [`confirm_or_deny`] timed out or the tool
    /// call was cancelled, and it has already reported the write as not done. A stale prompt must
    /// not be shown (or must be closed if it is on screen): any answer to it is ignored.
    pub fn is_stale(&self) -> bool {
        self.reply.is_closed()
    }

    /// The person's answer: `true` for yes. Returns whether the tool that asked received it;
    /// `false` means the prompt was stale and nothing happened, so the front end should say so
    /// (e.g. "that request already timed out; nothing was written") rather than imply a yes took
    /// effect. Dropping a `PendingConfirm` unanswered denies it.
    #[must_use = "a false return means the request had already timed out and the answer was dropped"]
    pub fn answer(self, yes: bool) -> bool {
        self.reply.send(yes).is_ok()
    }
}

/// A [`Confirmer`] that hands each request to the front end over a channel and waits for its
/// answer. The front end (#4259) keeps the receiver from [`ChannelConfirmer::new`], shows each
/// [`PendingConfirm`] as a y/N prompt and calls [`PendingConfirm::answer`].
///
/// A prompt can go stale while it waits in the channel or on screen: [`confirm_or_deny`] stops
/// waiting after its timeout (and a cancelled tool call stops too), and the tool reports the write
/// as not done. The front end must skip a received prompt whose [`PendingConfirm::is_stale`] is
/// true, close one on screen when it becomes stale, and treat a `false` from
/// [`PendingConfirm::answer`] as "that request already timed out; nothing was written". The person
/// must only ever see live prompts, and a yes must never seem to approve a denied write.
#[derive(Debug, Clone)]
pub struct ChannelConfirmer {
    tx: tokio::sync::mpsc::Sender<PendingConfirm>,
}

impl ChannelConfirmer {
    /// The confirmer and the receiver the front end reads prompts from.
    pub fn new() -> (Self, tokio::sync::mpsc::Receiver<PendingConfirm>) {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        (Self { tx }, rx)
    }
}

#[async_trait::async_trait]
impl Confirmer for ChannelConfirmer {
    async fn confirm(&self, request: ConfirmRequest) -> Confirmed {
        let (reply, answer) = tokio::sync::oneshot::channel();
        if self
            .tx
            .send(PendingConfirm { request, reply })
            .await
            .is_err()
        {
            return Confirmed::Denied(DenyReason::ResponderGone);
        }
        match answer.await {
            Ok(true) => Confirmed::Approved,
            Ok(false) => Confirmed::Denied(DenyReason::Declined),
            Err(_) => Confirmed::Denied(DenyReason::ResponderGone),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 5.9.4: a self-management confirm stays at the laptop; a viewer sees no detail of it.
    #[test]
    fn a_self_management_confirm_is_local_only_and_shows_no_detail() {
        assert!(!ConfirmKind::SelfManagementWrite.remote_answerable());
        let req = ConfirmRequest::self_management(
            "amp_add_mcp_server",
            "/home/ada/.config/amp-harness/mcp.toml",
            "user",
            "add MCP server secret-svc",
        )
        .detail("env TOKEN=hunter2");
        let q = req.remote_question(Some(7));
        assert_eq!(q.question_id, REMOTE_CONFIRM_QUESTION_ID);
        assert_eq!(q.kind, crate::remote::envelope::QuestionKind::LocalConfirm);
        assert!(!q.answerable && q.options.is_empty() && q.task_id.is_none());
        assert_eq!(q.text, crate::remote::envelope::LOCAL_CONFIRM_TEXT);
        let shown = serde_json::to_string(&q).unwrap();
        for secret in ["hunter2", "secret-svc", "mcp.toml", "amp_add_mcp_server"] {
            assert!(!shown.contains(secret), "{secret} leaked: {shown}");
        }
    }

    const PLAN: &str = "Plan approval is done by a person in the AMP web UI, not by an agent or \
         over MCP: http://localhost:5173/project/2/plan. Stop and ask your person to do it there. \
         {\"approve_url\":\"http://localhost:5173/project/2/plan\",\"awaiting_approval\":[7,8]}";

    #[test]
    fn recognises_the_servers_refusals() {
        let r = refusal(PLAN).unwrap();
        assert_eq!(r.kind, RefusalKind::PlanApproval);
        assert_eq!(
            r.link.as_deref(),
            Some("http://localhost:5173/project/2/plan")
        );
        assert_eq!(r.project_id, Some(2));
        assert!(!r.message.contains("approve_url"), "{}", r.message);
        assert!(r.message.ends_with("do it there."), "{}", r.message);

        let gate = "ticket 9 was planned after the plan was last approved; this project needs the \
             plan approved before agents start new tickets. A person approves it in the AMP web UI \
             (Approve plan): /project/3/plan. Agents can't approve: stop and ask your person.";
        let r = refusal(gate).unwrap();
        assert_eq!(r.kind, RefusalKind::PlanApproval);
        assert_eq!(r.link.as_deref(), Some("/project/3/plan"));
        assert_eq!(r.ticket_id, Some(9));
        assert!(!r.per_ticket);

        // What an AMP before #131 sent.
        let human = "amp_complete_task: Marking ticket 41 (a person's ticket) done is done by a \
             person in the AMP web UI, not by an agent or over MCP: \
             https://amp.test/project/2/board?task=41. Stop and ask your person to do it there.";
        let r = refusal(human).unwrap();
        assert_eq!(r.kind, RefusalKind::PersonInUi);
        assert_eq!((r.project_id, r.ticket_id), (Some(2), Some(41)));
        assert!(!r.per_ticket);

        // What the server sends now (#131): the canonical /t/ link, relative or absolute.
        for link in ["/t/41", "https://amp.test/t/41", "https://amp.test/t/BA-41"] {
            let human = format!(
                "amp_complete_task: Marking ticket 41 (a person's ticket) done is done by a \
                 person in the AMP web UI, not by an agent or over MCP: {link}. Stop and ask your \
                 person to do it there."
            );
            let r = refusal(&human).unwrap();
            assert_eq!(r.kind, RefusalKind::PersonInUi);
            assert_eq!((r.project_id, r.ticket_id), (None, Some(41)), "{link}");
            assert_eq!(r.link.as_deref(), Some(link));
            assert!(is_ticket_link(link));
        }
        assert!(!is_ticket_link("/project/2/plan"));
        assert!(!is_ticket_link("/t/tmp"));

        // #2198: per-ticket approval.
        let dispatch = "tool error: amp_dispatch_task: tools/call amp_dispatch_task: Mcp error: \
             -32603: ticket 2203 isn't approved: nobody has approved it since it was planned or its \
             scope last changed, and this project needs each ticket approved before agents start \
             it. Its owner approves it in the AMP web UI (Approve plan; a project lead may approve \
             it on their behalf): /project/2/plan. Agents can't approve: stop and ask your person.";
        let r = refusal(dispatch).unwrap();
        assert_eq!(r.kind, RefusalKind::PlanApproval);
        assert_eq!((r.project_id, r.ticket_id), (Some(2), Some(2203)));
        assert!(r.per_ticket);
        let complete = "ticket 77 can't be completed: it isn't approved since it was planned or its \
             scope last changed, and agents can't move unapproved work forward. A person approves \
             the plan in the AMP web UI: https://amp.test/project/4/plan. Stop and ask.";
        let r = refusal(complete).unwrap();
        assert_eq!(
            (r.kind, r.ticket_id, r.per_ticket),
            (RefusalKind::PlanApproval, Some(77), true)
        );

        // #2495: approval links point at the project's My work tab.
        let my_work = "ticket 2203 isn't approved: nobody has approved it since it was planned or \
             its scope last changed, and this project needs each ticket approved before agents \
             start it. Its owner approves it in the AMP web UI (My work, Review and approve; a \
             project lead may approve it on their behalf): /project/2/my-work?approve=all. Agents \
             can't approve: stop and ask your person to approve it there.";
        let r = refusal(my_work).unwrap();
        assert_eq!(r.kind, RefusalKind::PlanApproval);
        assert_eq!(r.link.as_deref(), Some("/project/2/my-work?approve=all"));
        assert_eq!((r.project_id, r.ticket_id), (Some(2), Some(2203)));
        assert!(r.per_ticket);
        let ui_only = "Plan approval is done by a person in the AMP web UI, not by an agent or \
             over MCP: https://amp.test/project/5/my-work?approve=all. Stop and ask your person \
             to do it there. {\"approve_url\":\"https://amp.test/project/5/my-work?approve=all\"}";
        let r = refusal(ui_only).unwrap();
        assert_eq!(r.kind, RefusalKind::PlanApproval);
        assert_eq!(
            (r.link.as_deref(), r.project_id, r.ticket_id),
            (
                Some("https://amp.test/project/5/my-work?approve=all"),
                Some(5),
                None
            )
        );

        for other in [
            "ticket 5 is backlog: it was never dispatched, so an agent can't complete it",
            "task 99999 not found",
            "",
        ] {
            assert_eq!(refusal(other), None, "{other}");
        }
    }

    /// #2226: `amp_run_ticket` wraps the dispatch refusal; the ticket is the one it names.
    #[test]
    fn run_ticket_refusals_name_their_ticket() {
        let wrapped = "tool error: AMP refused to dispatch ticket #196: tools/call \
             amp_dispatch_task: Mcp error: -32603: ticket 196 isn't approved: nobody has approved \
             it since it was planned or its scope last changed, and this project needs each ticket \
             approved before agents start it. Its owner approves it in the AMP web UI (Approve \
             plan; a project lead may approve it on their behalf): /project/71/plan. Agents can't \
             approve: stop and ask your person to approve it there.";
        let r = refusal(wrapped).unwrap();
        assert_eq!(r.kind, RefusalKind::PlanApproval);
        assert_eq!((r.project_id, r.ticket_id), (Some(71), Some(196)));
        assert!(r.per_ticket);
        assert!(
            r.message.starts_with("ticket 196 isn't approved"),
            "{}",
            r.message
        );
        for noise in [
            "tool error",
            "tools/call",
            "Mcp error",
            "-32603",
            "refused to dispatch",
        ] {
            assert!(!r.message.contains(noise), "{noise}: {}", r.message);
        }

        // Only the harness's own wrapping (no MCP code): the ticket is still the one named.
        let r = refusal(
            "AMP refused to dispatch ticket #12: ticket #12 was planned after the plan was last \
             approved. A person approves it: /project/3/plan.",
        )
        .unwrap();
        assert_eq!(r.ticket_id, Some(12));
        assert!(
            r.message.starts_with("ticket #12 was planned"),
            "{}",
            r.message
        );

        assert_eq!(
            server_sentence("tool error: amp_dispatch_task: ticket 9 isn't approved"),
            "ticket 9 isn't approved"
        );
        assert_eq!(server_sentence("plain words: here"), "plain words: here");
    }

    #[test]
    fn numbers_stand_alone() {
        assert_eq!(
            numbers("finish #2171 and 12, not v3 or 4px; ticket 88."),
            vec![2171, 12, 88]
        );
    }
}

//! A mock AMP for the CLI tests: rmcp's Streamable HTTP server in-process, serving `amp_*` tools
//! whose results are shaped like AMP's (`v2/amp-api/internal/mcp`), plus a runner for the binary
//! with an isolated HOME, a file credential store and no AMP_* variables leaking in.
#![allow(dead_code, reason = "each test binary uses a different subset")]

pub mod provider;

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use axum::{
    extract::Request,
    http::{HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, DiscoverResult,
        ErrorCode, Implementation, ListToolsResult, PaginatedRequestParams, ProtocolVersion,
        ServerCapabilities, ServerConfig, Tool,
    },
    service::{MaybeSendFuture, RequestContext},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde_json::{Value, json};

/// The tools the mock serves that are not contract tools: one for the KB, one that always fails,
/// and the two AMP tools from #2204/#2801 a harness may have to do without (an old server has
/// neither, and the harness's fallbacks cover it).
pub const EXTRA_TOOLS: &[&str] = &[
    "amp_kb_search",
    "amp_fail",
    "amp_set_task_state",
    "amp_return_task",
];

/// The D11 contract (kept in sync by `doctor_reports_missing_contract_tools`).
pub const CONTRACT: &[&str] = &[
    "amp_whoami",
    "amp_get_project",
    "amp_list_projects",
    "amp_list_tasks",
    "amp_get_task",
    "amp_get_plan",
    "amp_check_plan",
    "amp_dispatch_task",
    "amp_claim_task",
    "amp_complete_task",
    "amp_block_task",
    "amp_report_run",
    "amp_answer_question",
    "amp_list_artifacts",
    "amp_create_project",
    "amp_kb_write",
];

#[derive(Clone)]
pub struct MockAmp {
    /// Answer `server/discover` with "method not found" (an AMP older than 2026-07-28).
    pub legacy_only: bool,
    /// Tools to leave out of `tools/list`.
    pub omit: Vec<&'static str>,
    /// Every `tools/call` as (name, arguments).
    pub calls: Arc<Mutex<Vec<(String, Value)>>>,
    /// #2425: what `amp_check_plan` answers, changed by the test as a person's approval in the
    /// web UI would change it; with it, project 2 requires plan approval. `None`: the fixed
    /// answer below.
    pub plan: Option<Arc<Mutex<Value>>>,
    /// #4241: ticket comments, stored like AMP stores them. With it, `amp_add_task_comment` is
    /// listed and stores a comment (ids increasing, `author` defaulting to `agent`), a claim
    /// posts AMP's "{agent} picked this up", and `amp_get_task(include=comments)` answers for
    /// any ticket other than 2085 with its newest `limit` comments (default 30, 0 for all).
    /// `None`: none of that (the fixed 2085 answer only).
    pub comments: Option<Arc<Mutex<Comments>>>,
    /// #4265: a new dispatch id per dispatch, like AMP. With it, `amp_dispatch_task` answers
    /// `d_mock<id>-<n>` (n = 1, 2, ... per ticket) and `amp_claim_task` starts the ticket only
    /// with its current id (an earlier one is refused as stale), so a test can tell a run's
    /// dispatch from the one before it. `None`: every dispatch of a ticket is `d_mock<id>`.
    pub fresh_dispatches: Option<Arc<Mutex<HashMap<i64, u32>>>>,
    /// #4304: tickets a person returned in AMP's web UI ([`MockAmp::return_in_ui`]) since their
    /// last dispatch. With `fresh_dispatches` (and no `comments`), `amp_get_task` answers a
    /// ticket's state from it: `backlog` once returned, else `in_progress` under its current
    /// dispatch id once dispatched.
    pub returned_in_ui: Arc<Mutex<HashSet<i64>>>,
}

/// The mock's comment store (#4241).
#[derive(Debug, Default)]
pub struct Comments {
    next_id: i64,
    /// Every comment, oldest first: `{id, task_id, author, body, created_at}`.
    pub all: Vec<Value>,
    /// The agent each ticket was last dispatched to (AMP authors the claim comment with it).
    dispatched_to: HashMap<i64, String>,
}

impl Comments {
    /// Stores a comment and returns its id.
    pub fn add(&mut self, task_id: i64, author: &str, body: &str) -> i64 {
        self.next_id += 1;
        let id = self.next_id;
        self.all.push(json!({
            "id": id, "task_id": task_id, "author": author, "body": body,
            "author_user_id": 7, "created_at": format!("2026-11-14T15:{:02}:00Z", id % 60),
        }));
        id
    }

    /// `task_id`'s comments, oldest first.
    pub fn on(&self, task_id: i64) -> Vec<Value> {
        self.all
            .iter()
            .filter(|c| c["task_id"] == task_id)
            .cloned()
            .collect()
    }
}

impl MockAmp {
    pub fn new() -> Self {
        Self {
            legacy_only: false,
            omit: Vec::new(),
            calls: Arc::default(),
            plan: None,
            comments: None,
            fresh_dispatches: None,
            returned_in_ui: Arc::default(),
        }
    }

    /// Returns `task_id` to ready as a person in AMP's web UI would (#4304): `amp_get_task`
    /// answers `backlog` until the ticket is dispatched again.
    pub fn return_in_ui(&self, task_id: i64) {
        self.returned_in_ui.lock().unwrap().insert(task_id);
    }

    /// A mock that issues a new dispatch id per dispatch (#4265).
    pub fn with_fresh_dispatches() -> Self {
        Self {
            fresh_dispatches: Some(Arc::default()),
            ..Self::new()
        }
    }

    /// A mock that stores ticket comments (#4241).
    pub fn with_comments() -> Self {
        Self {
            comments: Some(Arc::default()),
            ..Self::new()
        }
    }

    /// Posts a comment on `task_id` as `author` (a person in the web UI, say); returns its id.
    pub fn add_comment(&self, task_id: i64, author: &str, body: &str) -> i64 {
        self.comments
            .as_ref()
            .expect("MockAmp::with_comments")
            .lock()
            .unwrap()
            .add(task_id, author, body)
    }

    /// `task_id`'s stored comments, oldest first.
    pub fn comments_on(&self, task_id: i64) -> Vec<Value> {
        self.comments
            .as_ref()
            .map(|c| c.lock().unwrap().on(task_id))
            .unwrap_or_default()
    }

    pub fn calls_to(&self, tool: &str) -> Vec<Value> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(name, _)| name == tool)
            .map(|(_, args)| args.clone())
            .collect()
    }
}

fn tool(name: &str) -> Tool {
    let Value::Object(schema) = json!({"type": "object", "properties": {}}) else {
        unreachable!()
    };
    Tool::new(name.to_owned(), format!("{name} (mock)"), Arc::new(schema))
}

fn ok_json(value: Value) -> Result<CallToolResponse, ErrorData> {
    Ok(CallToolResult::success(vec![ContentBlock::text(value.to_string())]).into())
}

fn tool_error(message: &str) -> Result<CallToolResponse, ErrorData> {
    Ok(CallToolResult::error(vec![ContentBlock::text(message.to_owned())]).into())
}

pub fn whoami_json() -> Value {
    json!({
        "user_id": 7, "email": "local-dev@example.com", "global_admin": false, "account": "human",
        "via_api_token": false,
        "orgs": [{
            "id": 3, "name": "simstech", "slug": "simstech", "created_by": 1,
            "created_at": "2026-10-16T19:21:01Z", "my_role": "owner",
            "teams": [{"user_id": 4, "email": "Engineering", "display_name": "", "role": "lead"}]
        }]
    })
}

fn task(id: i64, name: &str, state: &str, extra: Value) -> Value {
    let mut t = json!({
        "id": id, "project_id": 2, "epic_id": 161, "story_id": 391, "name": name,
        "description": "", "acceptance_criteria": "", "state": state, "priority": "2",
        "dependency_ids": null, "created_by": 7, "owner_user_id": 7, "performer": "agent",
        "metadata": {}, "created_at": "2026-10-22T13:17:39Z", "updated_at": "2026-10-22T14:17:16Z"
    });
    if let (Value::Object(t), Value::Object(extra)) = (&mut t, extra) {
        t.extend(extra);
    }
    t
}

/// `amp_list_tasks` with `format: "full"`, like AMP's buckets.
pub fn list_tasks_json(owner: &str) -> Value {
    let question = task(
        2084,
        "M1-3 OAuth",
        "blocked",
        json!({"block_reason": "Keychain or file?", "assigned_to": "amp:amp-worker-backend"}),
    );
    json!({
        "ready_to_dispatch": [task(2086, "M1-5 Smoke test", "backlog", json!({"assigned_to": "amp:amp-worker-backend"}))],
        "in_progress": [task(2085, "M1-4 CLI", "in_progress", json!({"assigned_to": "amp:amp-worker-backend", "dependency_ids": [2084]}))],
        "blocked": [
            task(2087, "M1-6 KB how-to", "blocked", json!({"assigned_to": "amp:amp-worker-docs", "dependency_ids": [2086], "blocked_by_ids": [2086]})),
            question.clone()
        ],
        "scheduled": [task(2090, "Later", "blocked", json!({"block_reason": "scheduled: 2026-11-01", "start_at": "2026-11-01T09:00:00Z"}))],
        "questions": [question],
        "completed": [task(2083, "M1-2 connect", "completed", json!({"assigned_to": "amp:amp-worker-backend", "completed_at": "2026-10-22T12:00:00Z"}))],
        "quiet": [],
        "waiting_on_people": [{"id": 2092, "name": "Merge PR M1", "reason": "merge", "owner": "jacob@example.com", "state": "ready", "waiting_hours": 3}],
        "count": 7,
        "owner_filter": owner
    })
}

/// `amp_list_tasks(owner=any, format=compact)`: the board the metadata poller reads.
pub fn compact_tasks_json() -> Value {
    json!({
        "ready_to_dispatch": [2086], "in_progress": [2085],
        "questions": [{"id": 2084, "name": "M1-3 OAuth", "question": "Keychain or file?"}],
        "waiting": 1, "scheduled": 1, "completed": 1, "quiet": [], "waiting_on_people": [2092],
        "by_epic": {"AMP Harness": [
            {"id": 2085, "name": "M1-4 CLI", "state": "in_progress", "assigned_to": "amp:amp-worker-backend"}
        ]},
        "count": 7, "owner_filter": "any"
    })
}

pub fn get_task_json(with_comments: bool) -> Value {
    let mut out = json!({
        "task": task(2085, "M1-4 CLI", "in_progress", json!({
            "description": "Build the CLI.\nSecond line.",
            "acceptance_criteria": "- doctor works",
            "assigned_to": "amp:amp-worker-backend",
            "dependency_ids": [2084],
            "dispatched_at": "2026-10-22T14:17:16Z"
        })),
        "effective_metadata": {}
    });
    if with_comments {
        out["comments"] = json!([
            {"id": 1, "task_id": 2085, "body": "Starting work.", "author": "amp-worker", "created_at": "2026-10-22T14:20:00Z"}
        ]);
        out["comments_total"] = json!(1);
    }
    out
}

impl MockAmp {
    /// #4241: the calls the comment store answers or adds to, when there is one. `None`: the
    /// call goes on to the fixed answers (a claim is answered there after its comment is posted).
    fn comment_call(
        &self,
        name: &str,
        args: &Value,
    ) -> Option<Result<CallToolResponse, ErrorData>> {
        let store = self.comments.as_ref()?;
        let task_id = args["task_id"].as_i64();
        match (name, task_id) {
            ("amp_add_task_comment", Some(id)) => {
                let author = args["author"].as_str().unwrap_or("agent");
                let body = args["body"].as_str().unwrap_or("");
                store.lock().unwrap().add(id, author, body);
                Some(ok_json(json!({"comment_added": true, "task_id": id})))
            }
            ("amp_add_task_comment", None) => Some(tool_error("task_id is required")),
            ("amp_dispatch_task", Some(id)) => {
                if let Some(agent) = args["agent_id"].as_str() {
                    let mut store = store.lock().unwrap();
                    store.dispatched_to.insert(id, agent.to_owned());
                }
                None
            }
            // AMP's claim posts "{agent} picked this up" as that agent (task_actor.go).
            ("amp_claim_task", Some(id))
                if args["dispatch_id"].as_str() == Some(format!("d_mock{id}").as_str()) =>
            {
                let mut store = store.lock().unwrap();
                let agent = store
                    .dispatched_to
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| "agent".to_owned());
                store.add(id, &agent, &format!("{agent} picked this up"));
                None
            }
            ("amp_get_task", Some(id)) if id != 2085 => {
                let all = store.lock().unwrap().on(id);
                let with_comments = args["include"]
                    .as_array()
                    .is_some_and(|a| a.iter().any(|v| v == "comments"));
                let mut out = json!({
                    "task": task(id, "Worker control", "in_progress",
                                 json!({"assigned_to": "amp:amp-worker-backend"})),
                    "effective_metadata": {}
                });
                if with_comments {
                    // AMP's lastN: the newest `limit` (default 30; 0 for all), oldest first.
                    let limit = match args["limit"].as_i64() {
                        Some(0) => all.len(),
                        Some(n) if n > 0 => n as usize,
                        _ => 30,
                    };
                    let newest = all[all.len().saturating_sub(limit)..].to_vec();
                    out["comments"] = Value::Array(newest);
                    out["comments_total"] = json!(all.len());
                }
                Some(ok_json(out))
            }
            _ => None,
        }
    }
}

impl MockAmp {
    /// #4265: dispatch and claim with a new dispatch id per dispatch, when enabled. `None`: the
    /// call goes on to the other answers.
    fn fresh_dispatch_call(
        &self,
        name: &str,
        args: &Value,
    ) -> Option<Result<CallToolResponse, ErrorData>> {
        let issued = self.fresh_dispatches.as_ref()?;
        let id = args["task_id"].as_i64()?;
        match name {
            // #4304: the ticket as AMP has it now, when no comment store answers it instead.
            "amp_get_task" if self.comments.is_none() => {
                let current = issued.lock().unwrap().get(&id).copied();
                let returned = self.returned_in_ui.lock().unwrap().contains(&id);
                let task = match current {
                    Some(n) if !returned => json!({
                        "id": id, "state": "in_progress", "dispatch_id": format!("d_mock{id}-{n}"),
                    }),
                    _ => json!({"id": id, "state": "backlog"}),
                };
                Some(ok_json(json!({"task": task, "effective_metadata": {}})))
            }
            "amp_dispatch_task" => {
                self.returned_in_ui.lock().unwrap().remove(&id);
                let n = {
                    let mut issued = issued.lock().unwrap();
                    let n = issued.entry(id).or_insert(0);
                    *n += 1;
                    *n
                };
                Some(ok_json(json!({
                    "task_id": id,
                    "agent_id": args["agent_id"],
                    "state": "in_progress",
                    "phase": "not_started",
                    "dispatch_id": format!("d_mock{id}-{n}"),
                    "start_by": "2026-10-29T15:40:00Z",
                    "flag_after_minutes": 10,
                    "next": "Start the worker now, in this same turn.",
                })))
            }
            "amp_claim_task" => {
                let current = issued
                    .lock()
                    .unwrap()
                    .get(&id)
                    .map(|n| format!("d_mock{id}-{n}"));
                Some(match (args["dispatch_id"].as_str(), current) {
                    (Some(d), Some(current)) if d == current => ok_json(json!({
                        "task": {"id": id}, "started_at": "2026-10-29T15:41:00Z",
                        "phase": "started", "dispatch_id": d, "already_started": false,
                    })),
                    (d, current) => tool_error(&format!(
                        "ticket {id}: dispatch {} is no longer current (current: {})",
                        d.unwrap_or(""),
                        current.as_deref().unwrap_or("none")
                    )),
                })
            }
            _ => None,
        }
    }
}

impl ServerHandler for MockAmp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("amp-mock", "1.2.3"))
            .with_instructions("AMP mock instructions.")
    }

    fn supported_protocol_versions(&self) -> Cow<'static, [ProtocolVersion]> {
        Cow::Borrowed(ProtocolVersion::KNOWN_VERSIONS)
    }

    fn discover(
        &self,
        _context: RequestContext<RoleServer>,
    ) -> impl Future<Output = Result<DiscoverResult, ErrorData>> + MaybeSendFuture + '_ {
        std::future::ready(if self.legacy_only {
            Err(ErrorData::new(
                ErrorCode::METHOD_NOT_FOUND,
                "Method not found",
                None,
            ))
        } else {
            Ok(DiscoverResult::from_server_info(
                self.supported_protocol_versions().into_owned(),
                self.get_info(),
            ))
        })
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        let comment_tool = self.comments.as_ref().map(|_| &"amp_add_task_comment");
        let tools = CONTRACT
            .iter()
            .chain(EXTRA_TOOLS)
            .chain(comment_tool)
            .filter(|name| !self.omit.contains(name))
            .map(|name| tool(name))
            .collect();
        Ok(ListToolsResult::with_all_items(tools))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let args = Value::Object(request.arguments.clone().unwrap_or_default());
        self.calls
            .lock()
            .unwrap()
            .push((request.name.to_string(), args.clone()));
        // A tool this server doesn't list is one it doesn't have: answer the way AMP's mcp-go
        // does (a JSON-RPC invalid-params error, ErrToolNotFound), e.g. amp_return_task on a
        // server from before AMP #2801 (#2946).
        if self.omit.contains(&request.name.as_ref()) {
            return Err(ErrorData::invalid_params(
                format!("tool '{}' not found: tool not found", request.name),
                None,
            ));
        }
        if let Some(answer) = self.fresh_dispatch_call(request.name.as_ref(), &args) {
            return answer;
        }
        if let Some(answer) = self.comment_call(request.name.as_ref(), &args) {
            return answer;
        }
        match request.name.as_ref() {
            "amp_whoami" => ok_json(whoami_json()),
            "amp_get_project" => match args["project_id"].as_i64() {
                Some(2) => ok_json(
                    json!({"project": {"id": 2, "name": "AMP v2", "code": "amp-v2", "state": "active",
                                       "require_plan_approval": self.plan.is_some()}}),
                ),
                _ => tool_error("project not found"),
            },
            "amp_list_tasks" => {
                // M3-3: the metadata poller's board (render-chrome --live).
                if args["format"] == "compact" && args["owner"] == "any" && args["project_id"] == 2
                {
                    return ok_json(compact_tasks_json());
                }
                if args["format"] != "full" {
                    return tool_error("mock: the CLI must ask for format=full");
                }
                if args["project_id"] != 2 {
                    return tool_error("project not found");
                }
                ok_json(list_tasks_json(args["owner"].as_str().unwrap_or("mine")))
            }
            "amp_get_task" => match args["task_id"].as_i64() {
                Some(2085) => {
                    let with_comments = args["include"]
                        .as_array()
                        .is_some_and(|a| a.iter().any(|v| v == "comments"));
                    ok_json(get_task_json(with_comments))
                }
                _ => tool_error("task not found"),
            },
            // M2-5: ticket 4040 belongs to someone else, like AMP's refusal. Since AMP #2801 the
            // answer also carries the dispatch token the worker starts and closes the ticket
            // with; ticket 4043 answers like an older server (no token at all).
            "amp_dispatch_task" => match args["task_id"].as_i64() {
                Some(4040) => tool_error("task 4040 is owned by someone else"),
                Some(4043) => ok_json(json!({
                    "task_id": 4043, "dispatched_to": args["agent_id"], "state": "in_progress",
                })),
                Some(id) => ok_json(json!({
                    "task_id": id,
                    "agent_id": args["agent_id"],
                    "state": "in_progress",
                    "phase": "not_started",
                    "dispatch_id": format!("d_mock{id}"),
                    "start_by": "2026-10-29T15:40:00Z",
                    "flag_after_minutes": 10,
                    "next": "Start the worker now, in this same turn.",
                })),
                None => tool_error("task_id is required"),
            },
            // AMP #2801: the worker starts its ticket with the token from dispatch. A stale one
            // is refused, as AMP refuses it (the ticket was returned and dispatched again);
            // ticket 4044's token is stale, and 4045's claim is refused for another reason.
            "amp_claim_task" => match args["task_id"].as_i64() {
                Some(4045) => {
                    tool_error("ticket 4045 is not dispatched: there is nothing to start")
                }
                Some(id) => match args["dispatch_id"].as_str() {
                    None | Some("") => {
                        ok_json(json!({"task": {"id": id}, "already_started": true}))
                    }
                    Some(d) if d == format!("d_mock{id}") => ok_json(json!({
                        "task": {"id": id}, "started_at": "2026-10-29T15:41:00Z",
                        "phase": "started", "dispatch_id": d, "already_started": false,
                    })),
                    Some(d) => tool_error(&format!(
                        "ticket {id}: dispatch {d} is no longer current (current: d_mock{id})"
                    )),
                },
                None => tool_error("task_id is required"),
            },
            // AMP #2801: the returned path. It refuses a started ticket — that is what the
            // harness's fallback is for, so the mock tells them apart by task id: 4046's ticket
            // was started, everything else is still dispatched-and-unstarted.
            "amp_return_task" => match args["task_id"].as_i64() {
                Some(4046) | Some(4048) => tool_error(
                    "task 4046 was started (by amp:amp-worker-backend): returning it would pull                      it out from under a worker that is running. Block it with a question, or                      close it out with closeout_reason",
                ),
                // AMP #2909: 4049 answers like a current server. Its ticket was started (the
                // harness claimed it), and only the run holding its current dispatch may return
                // it; no token, or a stale one, is refused.
                Some(4049) => match args["dispatch_id"].as_str() {
                    Some("d_mock4049") => ok_json(json!({
                        "task_id": 4049, "state": "backlog", "returned": true,
                        "returned_reason": args["reason"],
                    })),
                    Some(d) if !d.is_empty() => tool_error(&format!(
                        "task 4049: dispatch \"{d}\" is no longer current (current: d_mock4049)"
                    )),
                    _ => tool_error(
                        "task 4049 was started (by amp:amp-worker-backend): returning it would pull \
                         it out from under a worker that is running. Block it with a question, or \
                         close it out with closeout_reason",
                    ),
                },
                Some(4047) => tool_error("task 4047 not found"),
                Some(4042) => tool_error("task 4042 is owned by someone else"),
                Some(id) => ok_json(json!({
                    "task_id": id, "state": "backlog", "returned": true,
                    "returned_reason": args["reason"],
                })),
                None => tool_error("task_id is required"),
            },
            "amp_complete_task" | "amp_block_task" => {
                ok_json(json!({"task_id": args["task_id"], "ok": true}))
            }
            // M2-6: ticket 4041's runs are refused, like AMP refusing a run it can't record.
            "amp_report_run" => match args["task_id"].as_i64() {
                Some(4041) => tool_error("task 4041 not found"),
                Some(id) => ok_json(json!({"task_id": id, "outcome": args["outcome"]})),
                None => tool_error("task_id is required"),
            },
            // #2204: an abandoned ticket handed back to ready; ticket 4042 is refused (as AMP
            // refuses moving someone else's ticket).
            "amp_set_task_state" => match args["task_id"].as_i64() {
                Some(4042) => tool_error("task 4042 is owned by someone else"),
                // #2802: the fallback path for a ticket amp_return_task refused because it was
                // started. 4048 refuses here too, so a test can see both refusals reported.
                Some(4048) => tool_error("task 4048 cannot be set back to backlog"),
                Some(id) => ok_json(
                    json!({"task_id": id, "from_state": "in_progress", "to_state": args["state"]}),
                ),
                None => tool_error("task_id is required"),
            },
            "amp_get_plan" => ok_json(json!({"project_id": 2, "epics": [
                {"id": 150, "name": "Earlier", "stories": []},
                {"id": 161, "name": "AMP Harness", "stories": [{"id": 391, "name": "M1 CLI"}]}
            ]})),
            "amp_list_artifacts" => ok_json(json!({"artifacts": []})),
            // #2205: amp-api without APP_PUBLIC_URL (compose) gives relative web UI links.
            "amp_check_plan" if self.plan.is_some() => {
                ok_json(self.plan.as_ref().unwrap().lock().unwrap().clone())
            }
            "amp_check_plan" => ok_json(json!({
                "project_id": 2, "require_plan_approval": true, "awaiting_approval": [4042],
                "approve_url": "/project/2/my-work?approve=all"
            })),
            // M3-4: /questions answers through the metadata poller's connection.
            "amp_answer_question" => match args["task_id"].as_i64() {
                Some(2084) => ok_json(json!({"task_id": 2084, "state": "backlog", "ok": true})),
                _ => tool_error("task is not blocked with a question"),
            },
            // M4-1 setup: the project picker and project creation.
            "amp_list_projects" => ok_json(json!({"projects": [
                {"id": 2, "name": "AMP v2", "code": "AV", "state": "active", "org_id": 1},
                {"id": 9, "name": "Old", "code": "OLD", "state": "archived", "org_id": 1},
                {"id": 68, "name": "QA throwaway", "code": "QT", "state": "archived", "org_id": 1}
            ]})),
            "amp_list_orgs" => ok_json(json!({"orgs": [{"id": 1, "name": "Default"}]})),
            "amp_create_project" => match (args["name"].as_str(), args["code"].as_str()) {
                // Codes are unique, archived projects included (OLD and QT are archived; HI
                // belongs to a project this user can't list). Like compose, the refusal is a
                // JSON-RPC error (-32603), not a tool result.
                (Some(_), Some(code @ ("AV" | "OLD" | "QT" | "HI"))) => {
                    Err(ErrorData::internal_error(
                        format!("project code \"{code}\" already exists"),
                        None,
                    ))
                }
                (Some(name), Some(code)) if !name.is_empty() && !code.is_empty() => ok_json(
                    json!({"id": 77, "name": name, "code": code, "state": "active", "org_id": 1}),
                ),
                _ => tool_error("name and code are required"),
            },
            "amp_fail" => tool_error("it broke"),
            "amp_kb_search" => Ok(CallToolResult::success(vec![ContentBlock::text(
                "plain text, not JSON",
            )])
            .into()),
            other => Err(ErrorData::invalid_params(
                format!("unknown tool {other}"),
                None,
            )),
        }
    }
}

/// A mock AMP on a loopback port; stops when dropped.
pub struct Running {
    pub url: String,
    pub mock: MockAmp,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serves `mock` at `/mcp`. With `bearer`, requests without that token get a 401 challenge.
pub async fn spawn(mock: MockAmp, bearer: Option<&'static str>) -> Running {
    let app = app(&mock, bearer);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Running {
        url: format!("http://{addr}/mcp"),
        mock,
        task,
    }
}

/// Serves `app` (built from `mock`, e.g. [`app`] plus more routes) on a loopback port.
pub async fn serve(app: axum::Router, mock: MockAmp) -> Running {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Running {
        url: format!("http://{addr}/mcp"),
        mock,
        task,
    }
}

/// The mock's axum app (`/mcp`), for tests that serve it themselves (tests/doctor.rs: over TLS).
pub fn app(mock: &MockAmp, bearer: Option<&'static str>) -> axum::Router {
    let served = mock.clone();
    let service: StreamableHttpService<MockAmp, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(served.clone()),
        Default::default(),
        StreamableHttpServerConfig::default().with_json_response(true),
    );
    let mut app = axum::Router::new().nest_service("/mcp", service);
    if let Some(token) = bearer {
        app = app.layer(middleware::from_fn(move |req: Request, next: Next| {
            require_bearer(token, req, next)
        }));
    }
    app
}

async fn require_bearer(token: &'static str, req: Request, next: Next) -> Response {
    let ok = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v == format!("Bearer {token}"));
    if ok {
        return next.run(req).await;
    }
    let mut response = (StatusCode::UNAUTHORIZED, "unauthorized").into_response();
    response.headers_mut().insert(
        header::WWW_AUTHENTICATE,
        HeaderValue::from_static(
            r#"Bearer resource_metadata="http://127.0.0.1/.well-known/oauth-protected-resource""#,
        ),
    );
    response
}

/// A per-test directory under cargo's target tmp dir (never /tmp: D13). `marker` writes a
/// `.amp.json` (with a stale `amp_api` that must be ignored).
pub fn workdir(name: &str, marker: Option<i64>) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("amp-harness-cli")
        .join(name);
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("home")).unwrap();
    std::fs::create_dir_all(dir.join("project")).unwrap();
    if let Some(id) = marker {
        std::fs::write(
            dir.join("project/.amp.json"),
            json!({"project_id": id, "project_name": "AMP v2", "project_code": "amp-v2",
                   "amp_api": "https://stale.invalid"})
            .to_string(),
        )
        .unwrap();
    }
    dir
}

/// Writes the person's Context7 off switch (`[mcp.context7]` with `enabled = false`) into the
/// workdir's user config.toml, before the first run. Setup leaves a table that is already there
/// alone, so a test that asserts nothing leaves the machine (or a quiet first run) does not get
/// the default https://mcp.context7.com server or its one-time notice (#6695).
pub fn context7_off(dir: &Path) {
    let path = dir.join("home/.config/amp-harness/config.toml");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, "[mcp.context7]\nenabled = false\n").unwrap();
}

pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.stdout)
            .unwrap_or_else(|e| panic!("stdout is not JSON ({e}):\n{}", self.stdout))
    }
}

/// `--snapshot` rows of a `width`-column screen without the chat's padding: the left padding
/// (`[tui] padding`, #2251; halved at 80 columns or fewer, #2344), the blank row above the
/// screen (#2344, checked blank), and the boxes' side edges (#2882: a box's `│` sits in
/// the padding's last column, so it reads as padding; the right one goes), so a test that checks
/// where something sits reads rows and columns as before. amp-tui's `tests/padding.rs` and
/// `tests/boxes.rs` cover the padding and the boxes themselves.
pub fn unpad(mut rows: Vec<String>, width: usize) -> Vec<String> {
    // The blank row above the screen (since #2882, none below it).
    let gap = amp_tui::Gap::rows_at(rows.len());
    for _ in 0..gap {
        assert!(rows[0].trim().is_empty(), "top padding row: {rows:#?}");
        rows.remove(0);
    }
    let cols = amp_tui::Padding::new(amp_tui::DEFAULT_PADDING).at(width);
    let pad = " ".repeat(cols);
    let edge = format!("{}│", " ".repeat(cols.saturating_sub(1)));
    rows.into_iter()
        .map(|r| match r.strip_prefix(&edge) {
            Some(inner) if cols > 0 => {
                let inner = inner.trim_end();
                inner
                    .strip_suffix('│')
                    .unwrap_or(inner)
                    .trim_end()
                    .to_owned()
            }
            _ => r.strip_prefix(&pad).map(str::to_owned).unwrap_or(r),
        })
        .collect()
}

/// The screen's words on one line, so a wrapped line reads as one. Each row loses one box side
/// edge (#2882: `│`, or `|` in the ASCII boxes) at its start and one at its end before its words
/// are joined, so the edges of a box that wraps a line don't land inside the text. Only edges
/// are dropped: a `│` or `|` inside a row stays. A token wider than a row (a long path) is
/// hard-broken by the wrap (amp-tui `wrap.rs`) and reads here as two words.
pub fn flat(screen: &str) -> String {
    const EDGES: [char; 2] = ['│', '|'];
    screen
        .lines()
        .flat_map(|row| {
            let row = row.trim();
            let row = row.strip_prefix(EDGES).unwrap_or(row);
            let row = row.strip_suffix(EDGES).unwrap_or(row);
            row.split_whitespace()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A command that runs the amp-harness binary with the pty on its stdin as its controlling
/// terminal (#2906). Give it the pty slave as stdin before spawning. Without this the child
/// keeps the test runner's controlling terminal, and amp-harness reads that terminal for its
/// size (crossterm `window_size()` opens `/dev/tty`) and for the OSC 11 background query
/// (amp-tui `theme/select.rs`). Under `script -q /dev/null` (a 0x0 tty) it draws nothing to the
/// test's pty. A new session plus `TIOCSCTTY` on stdin make `/dev/tty` the test's pty. This
/// crate forbids `unsafe` (`Command::pre_exec`), so python3 does that and then execs the binary,
/// keeping the same pid, like `setup_ctrl_c.rs`. Add the binary's arguments with `.args`.
pub fn pty_command() -> std::process::Command {
    let mut cmd = std::process::Command::new("python3");
    cmd.args([
        "-c",
        "import fcntl, os, sys, termios\n\
         os.setsid()\n\
         fcntl.ioctl(0, termios.TIOCSCTTY, 0)\n\
         os.execv(sys.argv[1], sys.argv[1:])",
        env!("CARGO_BIN_EXE_amp-harness"),
    ]);
    cmd
}

/// `XDG_STATE_HOME`, `XDG_CACHE_HOME` and `XDG_DATA_HOME` under `home`, for every amp-harness
/// child a test spawns (#4279). Left inherited, a developer's or CI's exported XDG_STATE_HOME
/// sends trust records, MCP logs and sessions into that real state dir (with
/// `~/.local/state`, the live harness's), and the child disagrees with the in-process runtime
/// that looks under `home/.local/state`. Pass to `Command::envs` before per-test overrides.
pub fn xdg_env(home: &Path) -> [(&'static str, PathBuf); 3] {
    [
        ("XDG_STATE_HOME", home.join(".local/state")),
        ("XDG_CACHE_HOME", home.join(".cache")),
        ("XDG_DATA_HOME", home.join(".local/share")),
    ]
}

/// Runs the binary in `dir/project` with HOME in `dir/home` (and XDG_CONFIG_HOME,
/// XDG_STATE_HOME, XDG_CACHE_HOME, XDG_DATA_HOME under it), the file credential store,
/// `AMP_MCP_URL=url` and no other AMP_* settings. `env` adds variables.
pub async fn run(dir: &Path, url: &str, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_amp-harness"));
    cmd.args(args)
        .current_dir(dir.join("project"))
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .envs(xdg_env(&dir.join("home")))
        .env("AMP_CREDENTIAL_STORE", "file")
        .env("AMP_MCP_URL", url)
        // The worktree's own .amp.json sits above target/; never find it.
        .env("AMP_HARNESS_CEILING_DIR", dir)
        .env_remove("AMP_TOKEN")
        .env_remove("AMP_CA_FILE")
        .env_remove("AMP_WEB_URL")
        .env_remove("AMP_MCP_PROTOCOL")
        .env_remove("AMP_HARNESS_PROFILE")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("RUST_LOG");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = tokio::time::timeout(std::time::Duration::from_secs(60), cmd.output())
        .await
        .expect("amp-harness finished within 60 s")
        .expect("run amp-harness");
    Output {
        code: out.status.code().unwrap_or(-1),
        stdout: String::from_utf8(out.stdout).unwrap(),
        stderr: String::from_utf8(out.stderr).unwrap(),
    }
}

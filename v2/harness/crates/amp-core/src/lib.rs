//! AMP harness core: the glue between amp-mcp and the rpi agent crates (D1, D5-D9).
//!
//! M1-4:
//! - [`project`]: the `.amp.json` project marker (D4; its stale `amp_api` field is ignored).
//! - [`tickets`]: AMP task records with the web UI's state words (`Ready`, `In progress`, `Waiting`,
//!   `Question`, `Scheduled`, `Done`).
//! - [`tools`]: the tool contract (D11) and calling AMP tools for JSON from harness code.
//!
//! M2-1:
//! - [`assets`]: the agent roster and skills generated from `v2/.opencode` (D5), embedded, with
//!   user (`~/.config/amp-harness/`) and repo (`.amp/harness/`) per-file overrides.
//!
//! M2-3 (#2091):
//! - [`models`]: providers, models and the model each role runs on (shipped `models.toml` + the
//!   user's `config.toml`; opencode-style, several providers at once, no default provider).
//! - [`providers`]: live rpi providers from that config: keys (env, then keychain), the stall
//!   guard (header / stream-idle timeouts), and the faux provider for tests.
//!
//! M2-2 (#2093):
//! - [`roles`]: the role registry (prompt, preloaded skills, model key, policy) built from the assets.
//! - [`policy`]: each role's opencode `permission` rules, enforced in an rpi before-tool hook; a
//!   denied call is a tool error the model sees, nothing ever prompts, and children get neither
//!   the question tool nor the dispatch tool.
//!
//! M2-4 (#2095):
//! - [`agent`]: [`agent::Runtime`] (what every session shares) and [`agent::Runtime::build`], one
//!   rpi `AgentHarness` per role: model, rpi-tools + AMP tools filtered by the role's policy, the
//!   system prompt (role + AMP server instructions + `.amp.json` context + preloaded skills +
//!   AGENTS.md), and an in-memory or JSONL session.
//! - [`mcp_tools`]: every AMP MCP tool as a native rpi tool under AMP's own name.
//! - [`events`]: rpi agent events as `run --json` events, the channel emitter and usage totals.
//! - [`faux`]: faux-provider scripts from a JSON file (`AMP_HARNESS_FAUX_SCRIPT`).
//!
//! M2-5 (#2096):
//! - [`supervisor`]: the worker supervisor behind the manager's `amp_run_ticket` (D7): dispatch in
//!   AMP, a git worktree per ticket, an independent harness per worker on its own model, a cap on
//!   parallel workers, a wall-clock timeout, a turn budget and cancellation, ending in a
//!   [`supervisor::WorkerReport`] with a [`supervisor::WorkerOutcome`].
//! - [`worker_control`]: the manager's worker-control tools (#4233: `amp_stop_worker`), registered
//!   next to `amp_run_ticket` through [`worker_control::tools`].
//! - [`comment_watch`] (#4235): polls live workers' tickets and steers each new comment into its
//!   worker in a fixed envelope, through [`supervisor::Supervisor::steer_worker`].
//!
//! M2-6 (#2098):
//! - [`run_report`]: automatic run reporting (D8). [`run_report::RunReporter`] fills the model,
//!   tokens, cost and git fields a worker left out of `amp_complete_task` / `amp_block_task`, and
//!   reports a worker that ended without closing its ticket with `amp_report_run` ("abandoned:
//!   <reason>"); [`run_report::SessionUsageTool`] is the native `amp_session_usage`.
//!
//! M3-2 (#2104):
//! - [`meta`]: the AMP metadata poller behind the chat TUI's header and status line (D10): its own
//!   MCP client, never the model; polled on #2078 §2's intervals and refreshed right after any
//!   `amp_*` tool call; the TUI reads one shared [`meta::AmpMeta`] snapshot.
//!
//! #2225:
//! - [`repeat`]: the repeat guard. A model that makes the same tool call (same name, same
//!   arguments) again and again is nudged, then stopped, for every role.
//!
//! Story 397 (#2233, H2):
//! - [`mcp_config`]: `[mcp.<name>]` external MCP servers in the user and repo config files:
//!   schema, validation, layering, `${...}` substitution, keychain accounts and `mcp__<server>__<tool>`
//!   names.
//!
//! Story 397 (#2237, H4):
//! - [`mcp_http`]: a resolved http `[mcp.<name>]` table to amp-mcp's `HttpServerOptions`, reading
//!   its secrets (keychain `secret_headers` / OAuth client secret, `bearer_env`).
//!
//! Story 397 (#2236, H3):
//! - [`mcp_stdio`]: a resolved stdio server as an [`amp_mcp::StdioSpec`]: the D7 child environment
//!   (the bash scrub of #2142 plus the server's own env and keychain secrets), cwd, stderr log.
//!
//! AMP #2802 (story 444, dispatch integrity):
//! - [`dispatch_ledger`]: the tickets this machine dispatched, with a per-process liveness lock,
//!   so a chat that dies is noticed and its tickets are handed back at the next startup.
//!
//! Story 454 (#3000, local session resume):
//! - [`session_index`]: which saved sessions belong to the working directory the harness is in now
//!   (`/sessions`). It scans the existing per-role JSONL directories, matches the header's
//!   canonical `cwd` exactly, skips worker (ticket id) directories, and reads only a bounded head
//!   and tail of each file — never repairing, rewriting or locking one.
//! - [`session_lock`] (#3004): who owns a session file (local session storage §10). One live
//!   writer per session, through a per-file sidecar and a non-blocking OS lock: a second writer is
//!   refused rather than allowed to append concurrently, the OS lock alone decides ownership
//!   (never a timestamp or a pid), a crashed run's leftover sidecar is simply claimable, and any
//!   failure to take the lock fails closed.
//! - [`session_store`] (#3006): the one way a session file is opened for writing. A
//!   [`session_store::LockedStorage`] carries its [`session_lock::SessionLock`] inside the
//!   `SessionStorage`, so the file is owned for the whole storage-writing lifetime — not just a
//!   `Runtime`'s — and every append goes through it. `create` claims before the first byte;
//!   `load` validates without repairing, refuses a live writer before reading, and only then runs
//!   `JsonlSessionStorage::load` under the guard. [`agent::resume_session`] switches a live harness
//!   onto a loaded session, leaving it untouched if anything fails.
//!
//! #2364:
//! - [`workspace`]: `[workers] isolation` (auto | worktree | folder | shared) and what git offers
//!   the manager's folder: git worktrees in a usable repository, a folder per ticket outside git.
//!
//! Remote control M1 (#2370):
//! - [`events::FanOutEmitter`]: the manager's events go to the TUI, the manager feed and any later
//!   subscriber (the remote link).
//! - [`chat_event`]: everything the chat shows as [`chat_event::ChatEvent`]s, the wire shape of
//!   `v2/docs/remote-control/protocol.md` section 6.4 (a superset of `run --json`'s events).
//! - [`manager_feed`]: the manager's append-only, sequence-numbered, bounded chat feed with replay
//!   from any seq and a resync from the session file.
//!
//! Remote control M1 (#2373):
//! - [`remote`]: the remote link: protocol (JCS, envelopes, signatures, pairing), the relay
//!   client, secret redaction, the local off switches and [`remote::RemoteLink`].
//!
//! Depends on amp-mcp and rpi-ai/agent/tools/harness, never on amp-tui.
#![forbid(unsafe_code)]

pub mod agent;
pub mod approval;
pub mod approval_wait;
pub mod assets;
pub mod chat_event;
pub mod comment_watch;
pub mod config_check;
pub mod dispatch_ledger;
pub mod events;
pub mod faux;
pub mod links;
pub mod manager_feed;
pub mod mcp_config;
pub mod mcp_http;
pub mod mcp_hub;
pub mod mcp_stamp;
pub mod mcp_stdio;
pub mod mcp_tools;
pub mod mcp_trust;
pub mod meta;
pub mod models;
pub mod policy;
pub mod project;
pub mod provider_auth;
pub mod provider_error;
pub mod providers;
pub mod remote;
pub mod repeat;
pub mod repo_config;
pub mod repo_trust;
pub mod request_time;
pub mod roles;
pub mod run_report;
pub mod session_index;
pub mod session_lock;
pub mod session_store;
pub mod supervisor;
pub mod templates;
pub mod text_tool_calls;
pub mod tickets;
pub mod tool_guide;
pub mod tools;
pub mod worker_control;
pub mod worker_session;
pub mod workspace;

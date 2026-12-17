# Changelog

All notable changes to `amp-harness` are listed here. The harness has its own version, separate
from AMP's server images, and follows [Semantic Versioning](https://semver.org/). Releases are
tagged `harness-vX.Y.Z`. The versioning and compatibility policy is D14 in the AMP project 2 KB,
`decisions/amp-harness-architecture.md`. How to cut a release: [RELEASING.md](RELEASING.md).

## [0.7.0] - 2026-12-17

The architect arrives: a planning-only role that designs a feature and breaks it into tickets in a
KB plan doc, with the planning and manager guidance rewired around it. Context7 MCP is set up by
default, and `amp_check_plan` grows scope warnings. (#226)

### Added

- amp-architect role: design and breakdown into a KB plan doc. The architect plans only: it can't
  edit files, commit, start agents or change the board (no task tool, no board-changing or
  dispatch amp tools, no KB writes, bash reduced to a read-only allowlist). It preloads
  `amp-architecture`, joins the manager's role-map group, and defaults to the manager's model.
  Role resolution lets a specific role beat its group or `all` in any order (#6642-#6690, #6714-
  #6750).
- Context7 MCP is configured by default on init and first run: the harness setup adds a default
  `[mcp.context7]` table (only after setup succeeds, or on an offline first run), and the agent
  container adds it to the generated config too, detecting every TOML spelling already present
  (#6646, #6647, #6692-#6695).
- `amp_check_plan` scope warnings: bundled comma lists, `missing_files_touched` (capped at 10
  ticket names), `story_without_review` and `story_without_test` (#6648, #6655, #6662, #6667,
  #6689).

### Fixed

- Agent container: `gh` reads `GH_TOKEN_FILE`, so workers no longer block on "no token" (#225).

## [0.6.5] - 2026-12-10

The `harness-v0.6.4` tag was cut before the crate version was bumped (it still read 0.6.3), so
its release could not pass the tag/version check. 0.6.5 is the same content plus this bump.

### Changed

- Manager and worker guidance from a review of three days of AvWare sessions (Dec 7-9, ~12.8K
  model calls on avware-general; findings in the agentic-data-platform repo,
  `docs/AVWARE-GPU.md` "AMP agent adapters"). The time went into behaviour, not model latency:
  - Manager: a procedure for errors and hotfixes (one fix ticket per error, no dependencies, no
    runtime proof inside a fix; one verify ticket at the end), facts the user states are recorded
    in `decisions/project-facts.md` and outrank what the manager reads, no arguing, status
    answers in four lines. Harness only: when to look at a running worker, stop it when it loops,
    and never resume or re-run a `timeout` / `turn_budget` ticket with the same scope; short
    `amp_run_ticket` instructions.
  - Workers (`amp-execution`): edit and commit early, never repeat a command whose answer they
    have, keep tool output bounded, stop at the ticket's own fix when a different error appears,
    ask after an environment fails twice, and change something after a tool error.

## [0.6.3] - 2026-12-07

### Fixed

- A model stream cut mid-response no longer kills the worker or the chat turn (#6420). When the
  connection drops while the reply is streaming (reset, EOF / TLS close_notify missing, h2
  GOAWAY / RST_STREAM, a body that ends before its final event, or `stream_idle_timeout_secs`
  passing mid-stream), the provider sends the same request again, up to 3 times with 1 s / 2 s /
  4 s backoff plus jitter. No tool from that turn has run yet. The cut attempt's partial output is
  dropped: the TUI clears it, and the remote chat ends that message as cut and streams the retry
  as a new one, so no text shows twice. Each retry is logged once, with no prompt content. HTTP
  errors (4xx included) and content errors are not retried this way, and after 3 retries the
  error ends the turn as before. Seen with the Avware gateway's load balancer, where one cut
  ended every worker that shared the connection (#6419).

## [0.6.2] - 2026-12-07

Re-release of 0.6.0's content (remote control v2) with the release-workflow fix. The
`harness-v0.6.0` and `harness-v0.6.1` tags never published binaries: 0.6.0's release run was
skipped when the macOS install test was cancelled for lack of a runner, and the `harness-v0.6.1`
tag failed the tag-vs-crate-version check because `Cargo.toml` still said 0.6.0. 0.6.2 is the
first installable 0.6 release; there is no separate 0.6.1 release.

### Fixed

- Release workflow: the macOS install test is now a non-blocking job, so a cancelled or queued
  macOS runner can no longer skip the build, package and publish jobs (#6403, PR #207).

## [0.6.0] - 2026-12-07

Remote control v2: the harness runs as an always-online daemon, AMP's web UI becomes a full
remote for it (history, slash commands, answers, attachments), new devices are approved from AMP,
and agents can sign in with an agent token. A base agent container ships alongside. Delivered in
PR #201 (AMP epic 258).

### Added

- `amp-harness serve` runs the manager chat headless as a daemon, remote by default, and keeps its
  remote session across restarts. SIGTERM winds down within a bound, `serve --health` reports
  status, record writes are durable and serialized, and a daemon opens no pairing link (#6259,
  #6282, #6284, #6334, #6335, #6347).
- History replay: on attach the harness sends the latest page of the transcript and serves older
  pages on request, so the web session view shows full scrollback (#6245, #6258, #6262).
- Input parity with the TUI from the web: the harness advertises and runs the remote-safe slash
  commands, accepts ticket-question answers with their options, and receives attachments (paste,
  drop, file picker) into its uploads directory, passing images to the model (#6249, #6266, #6269,
  #6272, #6274, #6316, #6317, #6323, #6332, #6339).
- Device approval: a new device can be approved in the AMP UI as well as from the TUI keyboard,
  with harness-key proofs and recorded revocations (#6251, #6276, #6280, #6322, #6324, #6325,
  #6346).
- Agent tokens: the harness authenticates with an `aat_` token set by `AMP_AGENT_TOKEN`. A revoked
  token says so and is retried slowly; tokens are redacted by shape and scrubbed from child
  process environments (#6278, #6306, #6331, #6345, #6356).
- Base agent container at `v2/agent-container` (Docker and NVIDIA OpenShell), configured by
  environment variables, keeping the harness key in its state directory so it keeps its identity
  when recreated, and refusing `AMP_HARNESS_DUMPABLE=1` when real secrets are set (#6287, #6288,
  #6291, #6338, #6350, #6352).

### Changed

- Remote control speaks protocol v2 (relay forwarding with proven sessions); see
  `v2/docs/remote-control/protocol.md`. Release order for the server side is in its section 13.1
  (#6256, #6312, #6321).

## [0.5.0] - 2026-12-05

Long sessions stay fast and quiet: the chat no longer fills with remote-control reconnect lines,
the transcript repaints from a cache and memory stays bounded. The manager's wake cap is
configurable and unlimited by default, and the manager can steer a running worker and read its
latest output.

### Added

- `[manager] wake_limit` and `wake_window_minutes` in `config.toml` (env
  `AMP_HARNESS_WAKE_LIMIT` / `AMP_HARNESS_WAKE_WINDOW_MINUTES`) set how many times worker events
  may wake the manager within the window. `wake_limit = 0`, the default, means unlimited (the old
  fixed cap was 5 wakes in 10 minutes). `config check` refuses negative, non-integer and
  out-of-range values, and `/config` shows both settings (inbox #8; #6091, #6109, #6110, #6119,
  #6125).
- Manager tool `amp_steer_worker {task_id, message}` hands a message to a running worker between
  turns, in a fixed manager envelope, and reports whether it was delivered (#6092, #6120).
- Manager tool `amp_worker_output {task_id, tail?}` returns the newest events (default 40, at most
  200) of a live or finished worker as one line each, so the manager can check a slow worker
  without stopping it (#6111, #6120). Both new tools are allowed for the manager and denied to
  workers (#6183), and the manager prompt and `amp-self-management` skill cover them (#6134,
  #6185).

### Changed

- Refreshed bundled planning, git and testing guidance: plan the whole graph up front with small
  time-boxed tickets, Build → Review → Fix → Test with shared test environments and mandatory
  teardown, and agents land their work on a non-default integration branch while one final PR per
  repo goes to the default branch for a person to merge (inbox #4, #5, #6; #6136).
- Bundled agents and skills refreshed from AMP: `amp-designer`, `amp-design-tools`,
  `amp-execution` and `amp-mcp` cover publishing a local file as an artifact through a one-time
  upload URL (#4937, 649f67c1).

### Fixed

- Remote-control reconnects no longer post "lost its connection; reconnecting" and "Remote
  control reconnected." lines to the chat; the footer's REMOTE ON / REMOTE OFFLINE badge already
  shows the state (inbox #2; #6088).
- Long-session TUI performance: the transcript caches its rendered rows per revision and draws
  only live entries fresh, selection repaints only the changed rows in sight, mouse hit-tests
  reuse the last layout (and re-lay out when the dock changes height), wheel scroll and selection
  drags repaint over the cached rows, and finished dispatch groups and static notices settle into
  the cache (inbox #7; #6089, #6107, #6108, #6118, #6180, #6182).
- Memory stays bounded in multi-day sessions: a worker's event feed keeps at most 2000 entries,
  and feeds are kept for only the 32 most recently finished workers (inbox #7; #6090, #6181).
- A third identical tool call in a row is refused instead of run, so the model sees a distinct
  error rather than another identical success; the run continues and stops only if the model keeps
  repeating (#199, #5624).
- The remote pairing QR code is drawn at ordinary terminal sizes such as 80x24; only the width
  decides whether it fits (#4901, f3500896).

## [0.4.0] - 2026-11-15

The manager can control its running workers and manage its own agents, skills and MCP servers
with your confirmation, transcript text can be selected and copied with the mouse, and the chat
manages its context window.

### Added

- Worker control for the manager: `amp_stop_worker` stops a running worker with a reason and
  hands its ticket back, `amp_restart_worker` runs the ticket again in a fresh session, and
  `amp_resume_worker` continues the stopped worker's own session. Resume continues without
  re-running any tool, or replays only when the run has a pending step that is safe to repeat.
  The tools refuse with `busy`, `no_session` or `nothing_to_replay` rather than dispatch twice,
  and runs record `stopped by manager: <reason>`, `restarted` or `resumed:<mode>` (#4233, #4239,
  #4240, #4241, #4265).
- Comments on a running worker's ticket reach the worker: new comments are steered into it
  between turns, never mid-tool, in a fenced envelope that says a comment cannot approve, grant
  permissions or change policy. The worker acknowledges each one on its ticket, its own comments
  are never steered back, and a steer it never received becomes a run note (#4232, #4235, #4236,
  #4237).
- Self-management for the manager: `amp_manage_agent` and `amp_manage_skill` create or update
  agents and skills in your user layer, and `amp_add_mcp_server` adds an http, sse or stdio MCP
  server to your user `config.toml` (add-only, roles required, stdio servers added disabled). An
  update first backs up the old file under `<layer>/.edit/backup/`. The tools refuse primary and
  manager agents, any permission widening, skills a primary preloads, and secret-looking values,
  and they never run headless (#4244, #4245, #4246, #4252, #4253).
- Every self-management write asks you first: a y/N question in the chat with the tool, scope,
  path and the text being written (all of it for a new file, a diff for an update). Only a plain
  `y` allows it. When the question is cut short, `y` waits until `v` has shown every line. The
  question arms only after 750 ms on screen with no key pressed, so a key typed ahead answers
  nothing. A request that has already timed out says so and writes nothing (#4247, #4259, #4277,
  #4302, #4317, #4319).
- Workers cannot use the self-management or worker-control tools: the generated agents allow
  them for `amp-manager` only, and the harness refuses them to child roles. A new
  `amp-self-management` skill tells the manager when it may use them (#4255, #4256).
- `/mcp login amp` signs in to AMP again from inside the chat, and calls in flight carry on over
  the new login. When AMP needs a new login, the `/amp` panel offers the command on its first row
  and the header names it (#4250, #4251).
- Select-to-copy: drag over transcript text (the manager chat, a worker's session or a restored
  one) to select it, and it is copied when you release, over OSC 52 and the system clipboard,
  without blocking the chat. Wrapped lines, list hangs, quote borders and code blocks copy as
  their source text. A click that doesn't move still acts as a click. Turn it off with
  `[tui] select_copy = false` or `AMP_HARNESS_SELECT_COPY`, and see "Selecting and copying text"
  in the README (#4210, #4211, #4212, #4214, #4215, #4217, #4218).
- Context management: a `[compaction]` table in your `config.toml` (`enabled`, `reserve_tokens`,
  `keep_recent_tokens`; defaults true / 16384 / 20000), checked against every model's context
  window, and `[roles.X] context_window` / `max_tokens` caps that can only lower a role's window and
  output per turn. Both reach the manager chat and every worker. `/compact [instructions]`
  summarizes the manager chat's older turns now. Compaction is lossy, and the full history stays
  in the session file. `/usage` and the footer show the compaction threshold, the count and
  estimated sizes, `/config` and `doctor` show the settings in force with their sources, and
  `/reload` says that budget changes apply to new sessions and workers. The chat also says when
  automatic compaction fails or frees nothing. See "Context window and compaction" in the README
  (#4221, #4222, #4224, #4225, #4226, #4227, #4229, #4262, #4263, #4264).

### Fixed

- The models-config load warnings (a window larger than the model's, an assumed window, a capped
  role, compaction that does not fit) are shown in the chat when it starts, not only in `/config`
  and `doctor` (#4294).
- `/compact` reports its after-estimate on the same basis as its before-estimate, so a short chat
  no longer shows "~11k -> ~21"; `/usage` budgets the summary with the role-capped `max_tokens`
  (#4276, #4280).
- A reload never changes the manager's tools inside a running turn: it waits until the reply
  ends, and no turn starts while a reload is in flight (#4267, #4301).
- An external MCP server whose login expires mid-session moves to needs-login, so `/mcp login` is
  offered, instead of failing every call while it shows as ready (#4248).
- Skills are materialized into content-addressed directories that are never rewritten while
  workers read them, and old copies and crash-left temp directories are pruned (#4266, #4278).
- Worker control: a comment posted before the watcher's first poll is still steered; resume waits
  for the stopped worker's session lock instead of answering `busy`; restart and resume check AMP
  again after a failed hand-back instead of staying `busy` (#4281, #4303, #4304).
- Select-to-copy decides click or drag on screen, so a click on a thinking header or a `#ticket`
  while output streams is not a copy and acts on the row that was pressed (#4315).
- Test isolation: every spawned child pins `XDG_STATE_HOME`, `XDG_CACHE_HOME` and `XDG_DATA_HOME`,
  and a notice assertion no longer depends on the target directory's length (#4275, #4279).

### Security

- `amp_manage_agent` judges a write against the built-ins and your user layer, not the current
  repo, so an untrusted repo's wide agent cannot be copied into your user config as an update that
  "widens nothing" (#4316).
- `amp_manage_skill` refuses a skill a user-layer primary preloads even when a repo file overrides
  that primary and hides the preload (#4600).
- `amp_add_mcp_server` refuses environment references (`${env:VAR}`, `${VAR}` and their defaults)
  in `url`, `command` and `args`, naming the field but never the value, so one y/N cannot send an
  environment secret to another host (#4318).
- A steered comment's author and time are cleaned to one line outside the fence, so an author
  name cannot add its own lines to the worker's prompt (#4305).
- The remote pairing y/N question arms after 750 ms on screen like the self-management
  confirmation, so a key typed ahead cannot pair a device (#4599).

## [0.3.0] - 2026-11-05

Resume a saved conversation from the chat, and worker runs that change nothing no longer ask for a
merge.

### Added

- Resume a saved conversation: `/sessions` lists the chats started in the current directory, newest
  activity first, with the id, age, role and latest text, and marks the one this chat is writing. A
  second Enter loads it and the conversation carries on with its own history; the chat keeps its
  current model, tools and policy and says so (#3000, #3010, #3012).
- Resuming is a transaction that refuses rather than half-doing it: another directory's session, a
  file a live writer holds, a damaged header or an unsupported format are rows that say why, and a
  resume is refused while the manager is replying, prompts are queued, a worker of this chat is
  running, remote control is on or an approval wait is armed (#3010, #3012).
- One writer per saved session: a per-file lock beside the session file, refused rather than joined,
  released by the OS when the holder dies however it dies, and held for the whole time the session
  can be written. Repairs run only under the lock (#3004, #3006, #3220).
- End-to-end tests for close, reopen and resume through the real binary: a saved conversation is
  reopened and continued, a compacted one resumes from its summary, a recorded dispatch and its
  queued prompts are shown but never run, and a truncated tail is repaired while the conversation
  before it is kept (#3014).
- A worktree handover records the commit the run starts from, so a run's own work can be told from
  the branch it inherited (#3003).

### Fixed

- A worker run that changes nothing no longer reports a branch or `pushed`: an untouched worktree on
  an already-public base was reported as pushed and landed in Merge needed waiting for a merge that
  did not exist (#3005).
- A `--no-session` chat that resumes a saved conversation stops claiming the session is in memory;
  the banner names the file the chat writes now, like `/usage` and the exit line (#3129).
- Test isolation: the busy-turn resume test waits on the product's queue notice instead of its own
  typed draft, and the compaction test gives in-process teardown a bounded grace before asserting a
  lock is free (#3108, #3109, #3146).

## [0.2.0] - 2026-10-31

Interactive chat launches workers in the background, and dispatch is safer end to end.

### Added

- The interactive chat launches workers in the background: a launched dispatch acks the chat
  at once, and the manager ends its turn after launching (#2834, #2837, #2892).
- A launched worker's end shows the moment it lands, idle or mid-reply, and starts a manager
  turn when the chat is idle; the next manager turn opens with the workers that ended since the
  last one (#2835, #2857, #2861, #2891).
- Prompts typed while the manager replies are queued and run after it (#2889).
- Boxed chat layout: Conversation, Workers and Message boxes (#2882).

### Fixed

- The supervisor starts its worker's ticket, returns it on every non-closing outcome, and
  sweeps orphaned dispatches; `run -p` releases orphans at startup like the chat (#2802, #2910).
- Dispatch ledger records name their AMP server, so the startup sweep releases only that
  server's; hand-back falls back to `set_state` when the server has no `amp_return_task`
  (#2946, #2948).
- A launched worker that panics still ends and returns its ticket; worker ends tell the
  manager where the ticket went; headless `run -p` always awaits its workers (#2883, #2884,
  #2885).
- Esc in Launch mode stops only the reply; `/workers` follows the supervisor; remote busy is
  the manager's reply, never its workers (#2838, #2858, #2862).

## [0.1.0] - 2026-10-28

The first release. AMP Harness is AMP's own coding-agent harness: a single Rust binary, built on
pi-rust's core crates (`rpi-*` 0.8.0) with an MCP client on `rmcp` 3.6.0. You chat with AMP's
manager agent, which plans on the AMP board and dispatches specialist worker agents itself. The
chat runs next to the AMP web UI. It needs no Claude Code or opencode setup.

Platforms: macOS 13+ (Apple silicon and Intel) and Linux on x86_64 and aarch64 with glibc 2.35+.
Not yet supported: Windows, and musl-based Linux such as Alpine.

### Install and first run

- One-line install: `curl -fsSL …/install.sh | sh`. It downloads the newest `harness-v*`
  release for your platform, checks its SHA-256 and installs into `~/.local/bin` without sudo.
  Options: `--version`, `--prefix`, `--preset`, `--no-setup`, `--modify-path`, `--archive`,
  `--uninstall`. Running it again upgrades in place. Prereleases install only with `--version`.
  install.sh refuses musl and glibc older than 2.35 with a clear message (#2115, #2276, #2122).
- `amp-harness setup` (alias `init`) is the first run. It sets the server, logs you in, links the
  folder to a project (picking one or creating one and writing `.amp.json`) and connects a model
  provider. It can also run non-interactively with flags, or from an org preset (`--preset`).
  install.sh offers to run it, and it works under `curl | sh` (#2113, #2275).
- A folder below a linked folder is asked about, not linked silently. Setup never overwrites a
  parent's `.amp.json` (#2356).
- `make -C v2/harness install` builds, packs and installs from a checkout (#2115).

### Connecting to AMP

- MCP over Streamable HTTP. The harness negotiates the stateless 2026-07-28 protocol and falls
  back to the legacy 2025-11-25 `initialize` protocol on servers that only speak that.
  `--protocol` / `AMP_MCP_PROTOCOL` forces one (#2083).
- OAuth login in the browser (PKCE, dynamic client registration, refresh). Credentials go in the
  OS keychain, or in a 0600 file when no keychain is available. `AMP_TOKEN` is supported for
  headless use (#2084, #2165).
- Saved servers: `amp-harness server show|set|use|remove` and `/server` in the chat. Each server
  keeps its own login (#2164).
- `--ca-file` / `AMP_CA_FILE` for self-signed AMP certificates (#2083).
- The chat opens even when AMP is unreachable and keeps retrying. Connection errors are one
  sentence with a next step (#2178).

### Chat with the manager

- `amp-harness` with no subcommand opens the full-screen chat with the manager (#2097).
- AMP theme (dark and light, truecolor and 256 colours), with a header and status line showing
  the org, project, current ticket, MCP health and board counts. Ticket ids, state words and
  colours match the web UI (#2103, #2104, #2106).
- Slash commands: `/amp`, `/ticket`, `/workers`, `/questions` (answer a question in place),
  `/plan`, `/project`, `/open`, `/server`, `/connect`, `/model`, `/mcp`, `/agents`, `/skills`,
  `/config`, `/reload`, `/usage`, `/stop`, `/help`. Typing `/` opens a command menu (#2108,
  #2182, #2245).
- The transcript: one line per tool call with a short summary, collapsible thinking
  (Ctrl+T or a click), word wrap, markdown tables, keyboard and mouse scrolling with a
  "new output" pill, Up/Down prompt history, compact or comfortable density (`[tui] density`),
  and a spinner that shows the tool call being written (#2176, #2177, #2180, #2183, #2185,
  #2345, #2346, #2348, #2384).
- Plan approval stays with people. The manager cannot approve its own plan. It shows "waiting
  for your approval" and resumes by itself once you approve in the AMP web UI
  (`[manager] auto_resume_on_approval`) (#2171, #2201, #2425).
- The manager's system prompt is about 22k tokens, down from about 38k (#2367).
- Asks before quitting while a worker is running, and hands abandoned tickets back (#2204).

### Workers and run reporting

- The manager dispatches workers with its own `amp_run_ticket` tool. Each worker is an
  independent agent session with its role's model, prompt and tools. By default up to 4 run in
  parallel, each with a 60-minute limit and 400 turns, set under `[workers]` (#2096).
- Where a worker works (`[workers] isolation = auto|worktree|folder|shared`): a git worktree per
  ticket in a repository, or a folder per ticket (`amp-work/<ticket>/`) for work outside git
  (#2364).
- Open a running worker's live session from the chat (Ctrl+W or a click), switch between
  workers, and stop one (#2252, #2347).
- Run reporting is automatic. Model, tokens, cost, branch, commit and pushed are filled in on
  `amp_complete_task` / `amp_block_task`. A worker that ends without closing its ticket is
  reported as an abandoned run (#2098, #2146).
- `amp-harness run -p "…"` runs the manager headless, with optional `--json` events (#2095).

### Agents, skills, roles and tool policy

- The manager and 10 worker roles ship embedded. They are generated from the same source as
  AMP's opencode and Claude Code plugins (#2090).
- Each role's tool policy is enforced by the harness and never asks a person. A denied call is a
  tool error the model sees. Restricted bash fails closed (#2093, #2139, #2140, #2145).
- `amp-harness agents …` and `skills …` add, edit, remove, reset and validate agents and skills
  from templates, at user or repo level (#2234).
- A repository's own agents, skills, roles, model profile and MCP servers are used only after
  `amp-harness trust` (#2241, #2310).
- Changes from another terminal reach an open chat live, or straight away with `/reload` (#2242).

### Models and providers

- Several providers can be active at once, and each role resolves its own provider, model and
  thinking level. The defaults follow AMP's opencode roster on OpenRouter, with an `anthropic`
  profile and an `inherit` mode as alternatives (#2091).
- The default manager model is `openai/gpt-6.1-sol` on OpenRouter at low thinking, chosen by the
  manager eval (#2363).
- `amp-harness connect` / `disconnect` and `/connect` add a provider. Keys are entered hidden,
  checked against the provider and kept in the OS keychain (#2163).
- Your company's own OpenAI-compatible endpoint, with models per role and org presets. Endpoint
  auth can be a bearer token, a header, a token command, OAuth client credentials or Azure
  Entra, with CA, mTLS and proxy settings (#2275, #2277).
- `amp-harness models list|set|reset|profile` and `config show|check` (#2235).
- Every model request carries the current date, time and timezone (#2250).

### MCP servers

- Any MCP server, not only AMP: stdio, Streamable HTTP (headers, bearer, OAuth) and legacy
  HTTP+SSE (#2236, #2237, #2238).
- `amp-harness mcp …`: list, add, edit, remove, enable, disable, test, log in, set secrets and
  trust servers (#2243).
- `amp-harness mcp import` from Claude Code, opencode, VS Code, Cursor and Claude Desktop (#2244).
- External MCP tools work in the chat, in `run -p` and in workers (#2239).
- Per-role MCP access policy with `mcp` rules on `<server>/<tool>` (#2240).
- A repository's MCP servers can't read your secrets, and URLs are redacted in errors (#2308).

### Remote control

- `/remote` in the chat pairs your phone or another computer through the AMP web app. You watch
  the chat live and can send messages and press Stop. The laptop still does all the work. It is
  off until you turn it on each time. It needs your own AMP login (not `AMP_TOKEN`), and it must
  be allowed for your org. A self-hosted AMP also needs the relay enabled (#2373, #2376, #2423,
  #2424).
- Text sent to the remote is redacted. This covers provider keys, MCP secrets and keys added
  later (#2391, #2399).

### Safety

- Agents' bash never sees `AMP_TOKEN` or provider keys unless you list them in
  `[secrets] pass_to_bash` (#2142).
- Bash never waits on a person. There is a default 600 s timeout and a non-interactive
  environment for git, ssh and package managers (#2143).
- A model that repeats one tool call is stopped (#2225).

### Diagnostics

- `amp-harness doctor [--json] [--offline]` checks the connection, negotiated protocol, auth,
  the AMP tool contract, CA trust, provider keys, pinned models, MCP servers, agents, skills,
  trust and the worker workspace. Every warning or failure comes with a fix (#2085, #2114,
  #2246).
- `amp-harness --version` prints the harness version, the rpi and rmcp pins, the embedded assets
  commit and the build commit (#2114, #2122).
- `whoami`, `tickets list|get` (#2085).

### Release and CI

- Release archives for four targets, published as GitHub Releases on `harness-v*` tags with
  checksums, `SHA256SUMS`, `install.sh` and a rendered Homebrew formula (#2115, #2122).
- Compatibility CI: the smoke test runs against a real AMP stack in three MCP protocol modes
  (auto, forced 2026-07-28, forced 2025-11-25) (#2086, #2123).
- Publish gate: a release is published only if `Harness` and `Harness smoke` both have a
  successful run on the tagged commit. Otherwise the release run fails and nothing is
  published. `-test` versions skip the gate (#2607).

### Known limitations

- Binaries are not signed or notarized.
- There is no Homebrew tap yet. `amp-harness.rb` is attached to each release for when there
  is one.
- No Windows or musl builds.

[0.2.0]: https://github.com/jacobsims214/amp/releases/tag/harness-v0.2.0
[0.1.0]: https://github.com/jacobsims214/amp/releases/tag/harness-v0.1.0

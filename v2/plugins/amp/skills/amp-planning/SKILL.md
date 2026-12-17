---
name: amp-planning
description: Full protocol for planning, creating the task hierarchy, handing the plan to a person to approve in AMP's web UI, and dispatching workers — including the hard approval gate agents can never pass themselves
---

# AMP Planning Skill

---

## AMP is the only tracking mechanism

Every task, plan, and piece of progress in this system lives on the AMP board — epics, stories,
tasks, and their comments. There is no other planning surface. Never use a built-in tool like
`TodoWrite` (you shouldn't even have it — it's denied on this agent) or any ad-hoc list as a
substitute or supplement for AMP tickets. If work isn't represented as a task on the board, it
isn't tracked, and the user reviewing your session has no visibility into it. When in doubt,
create the ticket first, then do the work against it.

---

## Before you plan

Read `.amp.json` to get the project ID. If it doesn't exist, load `amp-init` first.

Search the KB before creating anything:
```
amp_kb_search(project_id=PROJECT_ID, query="<the user's request>")
```
Existing architecture docs and past decisions should shape your plan. Load `amp-kb` if you need search guidance.

### Step one: check the project's shared dev environment

The architect plans the env ticket (`amp-architecture` section 4, "One shared dev env, planned
first"); your job is to check the transcribed plan has it when it should, and if it doesn't, to
send a `Revise design:` ticket to `amp-architect` rather than add one yourself.

If any of the work needs the app or its services running (UI checks, e2e, integration tests,
manual verification), answer this before you approve anything: **does the project have a
shared local dev environment?** The convention (set by the `local-dev-env-setup` skill) is:

- a `compose.dev.yaml` at the repo root, and
- a project KB doc `how-to/local-dev-environment.md` saying how to bring it up, the ports and URLs,
  seed data and test logins.

Check both: `ls compose.dev.yaml` and
`amp_kb_get(project_id=PROJECT_ID, path="how-to/local-dev-environment.md")` (a not-found error
means the doc doesn't exist; don't detect it with a search).

- **Both exist and cover this work** → the plan's tickets should name the env (point at the
  how-to doc) and tell those workers to load the **local-dev-env-usage** skill.
- **Missing, or stale for this work** (a service, port, seed or dependency this work needs isn't
  in it) → the plan must open with **one env ticket**: assigned to the backend worker, which loads
  the **local-dev-env-setup** skill; its outcome is the compose file plus the KB how-to (or the
  specific change to them). Every ticket that needs a running env `depends_on` it. One ticket,
  not one per story or per worker. If the plan lacks it, or has several, that's a
  `Revise design:` ticket naming what's missing, not a ticket you add.

The rule behind this: **no ticket ever stands up its own environment.** Each worker building its
own docker env per ticket wastes time, collides on ports, volumes and names, and tests something
nobody else can reproduce. Tickets use the shared env; any change to the env itself goes through
an env ticket. This is a planning rule: it applies wherever you run (a workstation or an agent
container).

Plan verification against the env too:
- **UI tickets**: an acceptance criterion requires Playwright screenshots of the changed screens
  taken against the dev env (where the browser MCP is available to the worker).
- **Wave checks and e2e/test tickets** run against the shared env, not a fresh one.

### Record the user's decisions before you create tickets

When you ask the user design questions and they answer (stack, repo layout, auth, tenancy, scope), write the answers to the project KB before building the board — one doc per decision under `decisions/` (e.g. `decisions/001-monorepo.md`): what was decided, why, and the date. Update `architecture/project-overview.md` if the answers change it. Tickets reference these docs instead of repeating them. A decision that only lives in your context is gone at the next session and invisible to the other engineers on the project.

---

## Planning starts with the architect

You don't design the plan; `amp-architect` does (its `amp-architecture` skill, section 6, is the
other side of this handoff). The flow, in order:

1. **Design ticket.** Create the epic, a Design story in it, and one `Design: <outcome>` ticket
   assigned to `amp-architect`: the outcome your user asked for and everything they told you.
   Run `amp_check_plan`, give your user the `approve_url`, and run it once approved.
2. **Plan doc.** The architect completes its ticket with the doc path ("Plan: `plans/<slug>.md`").
   Read that doc from the project KB; it holds the ticket tables, waves and "How to run this plan".
3. **Transcribe it as written.** Epics, stories and tickets exactly as the tables say: names,
   agents, descriptions, acceptance criteria, `depends_on` by ref. Don't add, merge, split or
   redesign. If the plan is wrong, create a `Revise design: <reason>` ticket for `amp-architect`
   naming the doc; it updates the same `plans/<slug>.md` in place.
4. **`amp_check_plan`** on the transcribed board. Fix mechanical findings yourself; anything
   substantive goes back as a `Revise design:` ticket.
5. **Approval.** Give your user the `approve_url` and which tickets are theirs, and stop (see
   "Stop after presenting"). No build ticket is dispatched before then.

**Two passes for big work** (more than about 25 tickets, or more than one subsystem). The
`Design:` ticket returns the architecture and story map only, naming one `Breakdown: <story>`
ticket per story for `amp-architect`, with their dependencies. Create and run those; each adds
its story's ticket table to the same plan doc. Transcribe and present for approval only once
**every** Breakdown ticket is done: no build ticket goes up for approval while any is open.

**Unknowns** come back as tickets, never vague ones: a spike (one question, a **20-minute time
box**, output a finding plus a `Revise design:` ticket) or a human `judgment` ticket. Transcribe
them like any other ticket.

**No reviewer stage for plans** (decided in #6641). Never create a "Review plan" ticket:
reviewers are for code and tickets, not planning. A plan's gates are the architect's
self-critique (ticked in the doc), the `amp_check_plan` lint, and your user's review of the
board and plan doc in the web UI.

**The hotfix exception.** A broken build, failed deploy or pasted error is not "plan this": no
architect, no Design ticket. When the error text names the file, go straight to fix tickets as
in the manager's "When something is broken" section.

---

## The hierarchy — enforced by the API

```
Project → Epic → Story → Task
```

Create in order. The API rejects out-of-order creation.

```
amp_create_epic   {project_id, name, description}
amp_create_story  {project_id, epic_id, name, acceptance_criteria}
amp_create_tasks  {project_id, tasks: [{ref, story_id, name, description,
                   acceptance_criteria, assigned_to, depends_on: [ref | task id],
                   start_at?, owner?}]}
```

**The dependency graph is what AMP runs.** Every ticket whose dependencies are done is
dispatchable, in parallel with every other such ticket. A ticket created without dependencies is
ready immediately — if it needs another ticket's output, it starts too early and fails. Prefer
`amp_create_tasks`: it creates a whole story's (or feature's) tickets and wires their
dependencies in one call, with refs for tickets that don't have IDs yet.

---

## Task sizing — the most important rule

These are the rules the architect's plan follows (`amp-architecture`, section 4, which is
stricter: 20 minutes a ticket, not 30) and the yardstick you check a plan against. You don't
split a planned ticket: one that fails them is a substantive problem, so it goes back as a
`Revise design:` ticket naming the ticket and the rule it breaks (see "Planning starts with the
architect"). Where you write a ticket yourself (a review's fix ticket, a hotfix), it must pass
them too. "Split" below means what the plan, or your own fix ticket, must do.

### The one-sentence diff test — check this before anything else

Before writing a ticket, you must be able to state the task's entire outcome in one sentence. If
you can't, the task hasn't been decomposed enough yet — split it further, even if it would still
pass the file-count and line-count rules below. This is independent of and in addition to those
rules: a task can touch exactly one file, stay under 20 lines, and still be too complex if its
outcome can't be stated in one sentence. (Adapted from Anthropic's Claude Code guidance — "if you
could describe the diff in one sentence, skip the plan" — inverted here as a decomposition test
rather than a skip-planning test.)

Example of a task that passes the file/line limits but fails this test: "Update the KB skill's
recency section" sounds like one file, one concern — but if satisfying it actually requires
deciding on wording for three unrelated sub-rules (when to re-search, what threshold to use, how
to phrase the staleness warning), that's not one sentence, it's three decisions bundled together.
Split it into three tickets.

**Every task must be one thing.** If you can describe a task with "and", split it.

A correctly sized task:
- Touches **one file** or **one concern**
- Names the exact file and symbol being added or changed
- Has 3 acceptance criteria or fewer — each binary (true or false, no interpretation)
- A worker can complete it without making scope decisions

**Signs a task is too large — split it:**
- The description references multiple unrelated files
- The acceptance criteria has more than 4 bullet points
- It uses vague scope words: "implement the full X", "add all Y endpoints", "handle Z"
- A worker would need to decide what to build, not just how to build it

**How to split:**
- One file changed = one task (`Add UpdateEpic to repo.go` is separate from `Add PATCH /epics/:id to rest.go`) — this isn't only about avoiding concurrent edits to the same file (see the file conflict check below): a single worker applying "the same instruction" across multiple files risks making inconsistent decisions per file even when nothing fails outright — Cognition's "actions carry implicit decisions" principle, applied within one task instead of across parallel tasks.
- One layer = one task (model, repo, HTTP handler, and frontend component are four tasks)
- One component = one task (`CrudModal` component is separate from wiring it into `Board.tsx`)

### Time-box every ticket — hard rule

**A ticket must be finishable in one short worker session: roughly under 30 minutes.** If you
can't see a worker reading the ticket, making the change, running its focused check, and
committing inside that window, split it before dispatch. A worker that runs long loses context,
stalls on a slow command, or gets returned by AMP's timeout — and the work in it is invisible
until it finishes.

- **Long-running steps are their own tickets — never bundled into an implementation ticket.** A
  full test-suite run (`cargo test --workspace`, `make check`, `go test ./...`, the whole e2e
  suite), a full build, CI watching, or building/changing the dev environment each get a
  dedicated ticket (the env ticket comes first; see "Step one" above; the others depend on the
  implementation tickets). Implementation tickets run only
  the focused check for what they changed (one package's tests, one crate's `cargo check`).
- **"Build the whole feature" is a story, not a ticket.** If the outcome is a feature, a screen,
  an endpoint set, or a subsystem, create a story and break it into tickets per layer and file.

### Description size limit — hard rule

**Worker descriptions must fit in ~20 lines.** Small models have limited context.
A description that consumes the worker's context budget before they start is a failed task.

**Never embed in a description:**
- Full file contents or large YAML/JSON/config blocks → use "see file X, copy and change Y to Z"
- Long code examples → name the function, describe the change in one sentence
- Repetition of the acceptance criteria in the description body

If you need more than 20 lines to explain a task — **split the task**.

### Describe intent, not implementation — never write the artifact for the worker

A ticket states the required file/symbol, the exact non-negotiable values (a specific model ID,
a specific permission action, a specific config key), and 3-6 behavioral bullets the worker must
cover in its own words. It never contains a finished file, a finished function body, or prose
written for the worker to transcribe verbatim.

**Test before writing any description:** could the worker literally copy-paste something from
this ticket and be done? If yes, you did the worker's job — rewrite the ticket as requirements,
not output.

**Exception — literal content with a single correct answer is not "doing the worker's job."**
The copy-paste test above is about decision-bearing content: prose, function bodies, anything
where multiple different-but-valid outputs could satisfy the ticket. It does not apply to a value
that has exactly one correct answer with no acceptable variation — an exact version string, a
specific config key/value, a single approved sentence with no room for rewording. Handing over
that literal content isn't doing the worker's job; it's what makes the task mechanical and safe
to route to any tier, including the docs tier. The test: **single correct answer → give it
literally. Multiple valid outputs → describe intent instead, per the rule above.**

- Wrong: "Create file X with this content: ```<full file>```"
- Right: "Create file X. Required: field A = exact-value, field B = exact-value. The body must
  cover: [bullet], [bullet], [bullet]."
- Also right (literal-content exception): "Change line 12 of config.yaml from `timeout: 30` to
  `timeout: 60`." — exactly one correct edit, nothing left to decide, safe to state verbatim.

This applies to KB references too — never point a worker at a large shared doc and say "copy the
relevant block." Give them the 4-6 facts they need inline; save the doc for the "why" a worker
doesn't need to complete the task.

### Description template

```
## What to do
[One clear goal. Name the file and symbol. Say what the outcome is, not how to get there.]

## Context
[Why this exists. What it connects to. 2-3 sentences max.]

## Where to look
[File paths and key symbols the worker needs to start from.]

## Files touched
[Exact file path(s) this task will create or edit — one per line. Not a description, not a
range, not "various config files." This feeds the file-conflict check below — if it's vague,
the conflict check can't do its job.]

## Acceptance criteria
[3 or fewer. Each must be a binary check — it either passes or it doesn't.]

## Gotchas
[Non-obvious traps only. Omit if none.]
```

---

## Research task sizing — the same rule applies to fetch/synthesis, not just code

The "one thing per task" discipline above is usually described in terms of code tickets, but it
applies just as hard to research dispatches — and it's easier to violate by accident, because a
research question doesn't have an obvious file/line boundary the way a code change does.

**Never bundle "fetch N sources" + "read M local files" + "write a long synthesized report" into
one research task.** This was tested empirically and failed identically three times in a row
across two different models: the worker gathers all the data, says something like "now let me
write the report," and returns empty — the step/context budget spent gathering data leaves
nothing for the write-up, and this is not a capability-tier problem, a stronger model failed the
exact same way.

**Split it instead:**
- One task per source (or a small batch) that does nothing but fetch and relay raw content —
  no analysis, no scoring, no opinions, explicitly say so in the ticket so the worker doesn't
  drift into synthesizing anyway.
- The synthesis is the architect's `Design:` ticket, which reads the already-fetched material
  (never re-fetches) once all of it is in hand. Don't synthesise it yourself (see "Planning
  starts with the architect").

If a research question turns out to need more than 2-3 fetches plus a handful of file reads to
answer, that's the same signal as an oversized code ticket — split it, don't just hope a bigger
model powers through it.


## Waves and dependencies — build in phases

Work flows in waves. Each wave unblocks the next. Think in phases before creating tasks:

1. **Foundation** — types, models, interfaces that everything else depends on
2. **Implementation** — the actual work, split by file/concern, runs in parallel within a wave
3. **Wave check** — verifies the build passes and acceptance criteria are met, gates the next wave
4. **Next wave** — only unblocks after the wave check passes
5. **Code review** — at the end of the story, a proper code review of all changes

The review task blocks the next wave via `dependency_ids`. This is non-negotiable.

```
Wave 1: #10 (model), #11 (repo)          ← parallel, no deps
Wave 1 check: #12                         ← blocked by #10, #11
Wave 2: #13 (REST), #14 (actor)          ← blocked by #12
Wave 2 check: #15                         ← blocked by #13, #14
Code review: #16                          ← blocked by #15 (all story work done)
```

### Phase order: Build → Review → Fix → Test

Within a story, runtime testing comes last. The order is always:

1. **Build** — implementation tickets. They compile and run focused unit tests; a ticket that
   must see the app running (e.g. UI screenshots) uses the shared dev env, never its own.
2. **Wave check / code review** — verifies the build tickets against their acceptance criteria.
3. **Fix** — fix tickets the check or review created (blocked by it). Skip if there are none.
4. **Test** — dedicated test tickets that exercise the change in a running environment, blocked
   by the review (and any fix tickets), so they test the fixed code once instead of the broken
   code twice.

```
Env:    #29 shared dev env (only if missing/stale) ← no deps; everything that runs the app depends on it
Build:  #30 (API), #31 (UI)                       ← parallel; #31's screenshots need #29
Review: #32 wave check / code review              ← blocked by #30, #31
Fix:    #33 fix from review                       ← blocked by #32
Test:   #34 e2e: API on local compose             ← blocked by #33  (metadata test_env=local-compose)
Test:   #35 e2e: UI flows on local compose        ← blocked by #34  (same test_env → serialized)
```

### Test tickets share one environment, serialized, and tear it down

- **Use the shared local dev env** (`compose.dev.yaml` + `how-to/local-dev-environment.md`; see
  "Step one" above), not a fresh env per ticket. Two test tickets standing up their own copies of the same stack
  collide on ports, volumes and cluster names, and double the machine load.
- **Tag each test ticket with the env it uses**: `metadata: {"test_env": "<env name>"}` (e.g.
  `local-compose`, `kind-amp`). Every test ticket with the same `test_env` value is
  **serialized with `depends_on`** — chain them so only one runs against that env at a time.
  Test tickets on different envs may run in parallel.
- **Teardown is an acceptance criterion on every test ticket.** The shared env's own lifecycle
  follows `local-dev-env-usage`; beyond that, one criterion must read, in substance: "Everything
  this ticket started (containers, volumes, networks, pods, namespaces,
  port-forwards, background processes) is torn down, proven by an empty
  `docker ps -a --filter label=amp.ticket=<id>` / `kubectl get all -l amp.ticket=<id>`."
  Tell the worker to label what it starts with `amp.ticket=<id>` so the proof is a filter, not a
  guess. A test ticket that leaves its own extras running is not done, even if every test passed.

### Git flow: one integration branch per workstream per repo (the default)

Every workstream (an epic, or a story run as its own stream) gets an **integration branch in
each repo it touches**. This is the default, not opt-in. Plan without one only when the user
says to (for example, a single one-line fix they want as its own PR).

- **Name it and record it.** Pick one name (e.g. `dev/<epic-slug>` or
  `dev/session-<date>`), cut it from the latest default branch in every repo the workstream
  touches, and set `integration_branch: "<branch>"` metadata on the epic. Write the branch,
  the repos and the rules to a KB decision doc that every ticket references.
- **Agents land their own work on it.** Each ticket works on its own branch (e.g. `amp-<id>`, in
  a worktree), rebases onto the latest integration branch, and pushes fast-forward into it: no
  PR needed for a non-default branch. It completes with `branch`, `commit`,
  `base_branch=<integration branch>`, `pushed=true`, `merged=true`. Workers never push to the
  default branch, never open a PR to it, and never force-push the integration branch.
- **Exactly one PR per repo to the default branch.** The last agent ticket of the workstream
  in each repo opens the PR from that repo's integration branch to the default branch (detect
  the default branch; never rely on `gh`'s default base). It `depends_on` every build, review,
  fix and test ticket that lands in that repo. No other ticket opens a PR to the default branch.
- **A human review/merge ticket follows each of those PRs.** Plan a human ticket
  (`human_reason: approval`, owned by the user) per final PR: "Review and merge PR <repo>:
  <integration branch> → <default>", with `metadata: {"merge_for": <ref or id of the final PR
  ticket>}` (a ref in the same `amp_create_tasks` batch works when the PR ticket is listed first),
  so My work folds it into that PR's Merge card, `amp_check_plan` doesn't flag it
  `unlinked_merge_step`, and a merge recorded by GitHub, CI or Mark merged completes it. Anything
  that must run after the merge (a deploy, a cleanup) `depends_on` it. This is the one place a merge is a human ticket (see "People in the
  loop" below).
- **Multiple repos.** Each repo gets its own integration branch (same name in each, so the
  metadata stays one value), its own final PR ticket and its own human merge ticket. Say the repo
  in every ticket's description and in the "Files touched" paths. When one repo's change needs
  another's first (an API before the client that calls it), wire the final PR tickets and the
  human merge tickets with `depends_on` in that order and say the merge order in the human
  tickets' briefs.

```
Repo api:  #40 build → #41 build → #42 review → #43 test → #44 PR dev/x → main → #45 human: merge api PR (merge_for #44)
Repo web:  #50 build → #51 review → #52 test → #53 PR dev/x → main (depends_on #45) → #54 human: merge web PR (merge_for #53)
```

### Plan the whole graph up front — not in installments

The architect's plan doc, and the board you transcribe from it, cover every ticket needed to
reach the outcome the person asked for: every wave, wave check, code review, test and
integration ticket, wired with dependencies. That build graph is complete before any build
ticket is put up for approval or dispatched. Don't transcribe wave 1, dispatch it, and add the
rest later — the person approves the whole path, and AMP can only run in parallel what is
already on the board.

The only tickets you dispatch before the build graph exists are the architect's own:
`Design:`, `Breakdown:` and `Revise design:` (see "Planning starts with the architect"). For big
work, every `Breakdown:` ticket finishes before any build ticket goes up for approval.

Adding tickets after dispatch is only for:
- **Review fix tickets** — a wave check or code review found a problem.
- **Genuine discoveries** — something nobody could have known at planning time (a missing
  dependency, a bug the work uncovered). Say what you found when you add them.

---

## Show before you build — design tickets

The architect plans these tickets (`amp-architecture` section 4, "Show before you build"); your
job is to check the transcribed plan has one where it should, and if it doesn't, to send a
`Revise design:` ticket to `amp-architect` rather than add one yourself. Running them (dispatch,
artifact review, re-dispatch) is yours, as below.

When the user should see something before it's coded, the first wave is a **design ticket**,
and the build depends on it. The plan should have one for: a new screen, page or flow; a visual redesign; a
landing or marketing page; anything where "what should it look like?" has more than one good
answer; and diagrams or documents the user has to agree with before work starts (an
architecture sketch, an API shape, a data model).

- Name it `Mockup: <what>` (or `Diagram:` / `Draft:`), owned by your user, for the designer
  specialist (images: the media specialist). Acceptance criteria: an artifact published with
  `amp_publish_artifact` covering the states that matter (empty, loading, error, filled; desktop
  and phone), and approved by the user.
- Every build ticket that implements it depends on it, so nothing gets built against an
  unapproved design. Say in each build ticket's description: "Build to the approved artifact on
  #<design ticket>."
- The designer publishes, blocks the ticket asking for review, and stops. Tell the user the
  artifact's link. **Approving it is theirs to do, in AMP** (Approve on the artifact page):
  `amp_review_artifact` with `approve=true` is refused over MCP. If they tell you in chat what to
  change, you may record that with `amp_review_artifact(approve=false, note=…)`. Then dispatch the
  design ticket again: the designer revises (a new version) or, once approved, completes it,
  which unblocks the build.
- Skip it for changes with one obvious answer (a bug fix, a field added to an existing form) or
  when the user says to go straight to code.

```
Wave 0: #20 Mockup: settings page (designer)   ← user approves the artifact
Wave 1: #21 (API), #22 (UI, builds to #20)     ← blocked by #20
```

---

## People in the loop — human tickets

Some steps only a person can do. Plan each one as a **human ticket**: a ticket in the same graph,
owned by the person who does it, that agents never dispatch. The agent work that needs it
`depends_on` it, so it waits for the person and starts the moment they mark it done in AMP. The
chain of work stays unbroken, and the board shows exactly who the plan is waiting on.

**Merging a PR is not a human ticket.** AMP gates on merges by itself. A ticket that completes
with a pull request (or a pushed branch) is **Done · Merge needed**, and every ticket that
`depends_on` it waits ("Waiting on merge of #30 (PR …)") until the merge is recorded. The merge is
recorded once, by whichever comes first: the GitHub webhook, CI calling `amp_report_merged`, or
the owner clicking **Mark merged** in the project's My work tab. So wire the next agent work
straight to the agent ticket that opens the PR; never plan a "review and merge" ticket between
them. (A project can turn this off with `require_merge`; then dependents start on completion.)
**The one exception:** the final PR from a workstream's integration branch to the default branch
is followed by a human review/merge ticket (see "Git flow" above), linked to the PR ticket with
`merge_for`. It is the user's review of the whole workstream, not a per-ticket merge.

Two plan shapes need the next ticket before the merge to main. Mark them with metadata (inherited
project → epic → story → ticket; it never needs re-approval):
- **Integration branch (the default shape):** the workstream's tickets merge into a shared
  branch per repo, and one PR per repo takes it to the default branch. Set
  `integration_branch: "<branch>"` on the epic, and tell its workers to report
  `base_branch=<it>` with `merged=true` (pushed into it) or `base_branch=<it>` alone (a PR into
  it). Each ticket then releases the next on completion and stays unmerged until the
  integration branch merges. The ticket that opens the integration PR to the default branch still
  gates whatever comes after it, and the human merge ticket follows it.
- **Review of an open PR:** give the review ticket `waits_for_merge: false`. It starts once the
  PR's ticket is done; the PR's other dependents still wait for the merge.

**Put a person in the loop when the step needs**:

| Reason (`human_reason`) | Examples |
|---|---|
| `review` | A person reviews a deliverable outside git (business or ops work): the doc, the email draft, the sheet. Not a PR merge: merges gate dependents on their own (above) |
| `approval` | Sign-off on a prod release, a spend, a security or legal change, a customer-facing launch |
| `access` | Access agents don't have: a prod console, a vendor dashboard, rotating a secret, a paid account |
| `judgment` | A decision known at plan time that only a person can make: which vendor, pricing, a trade-off |
| `external` | Someone outside the team: a customer's sign-off, a vendor's reply, another team's change |
| `physical` | Offline work: hardware, a site visit, a phone call, a signature |

**Not a human ticket**:
- **A question that comes up mid-work.** A worker blocks its own ticket with the question
  (`amp_block_task`), and you answer it. Human tickets are steps you can see at plan time.
- **Merging a PR.** A done ticket with a PR shows Merge needed, and its dependents wait on the
  merge (above). Its owner records it, or the webhook or CI does. Except the final
  integration-branch PR to the default branch: that one gets a human `approval` ticket carrying
  `merge_for: <the final PR ticket's ref or id>`.
- **Approving a mockup.** That's the design ticket's artifact review.
- **Approving the plan.** Each person approves their own tickets in AMP's web UI (the project's
  My work tab, "Approve"); a lead may approve on someone's behalf. It isn't a ticket, and no agent
  can do it.
- **Anything an agent can do with the tools it has.** Don't hand agents' work to people. If an
  agent could do it but lacks a tool or access, say so in the plan; that gap is worth knowing.

**How to plan one**:
- In `amp_create_tasks`, set `performer: "human"` and `human_reason`, and make `owner` the person
  who does it (their email).
  - It's your user's by default. Ask if it's not obvious whose it is: a human ticket with no
    owner is a NO-GO in `amp_check_plan`, because nobody would ever do it.
  - A teammate's human ticket shows up in their My work tab in the project, under "Do".
- **One person, one action, a clear done.**
  - Name it for the action: `Approve: prod release 2.4`, `Rotate: Stripe live key`,
    `Decide: Avalara or Stripe Tax`.
  - Acceptance criteria say what done means for a person: "release approved in the change
    log", "new key in the vault and the old one revoked".
  - The description says what they need: the link, what to check, where to do it.
- **The brief is required.** A human ticket of any reason needs a `description` (what the person
  must do, written for them) and `acceptance_criteria` (what done means). Without them
  `amp_create_tasks` refuses the batch, naming the ref and the missing fields
  (`"rev": a human ticket needs a brief ...; missing: description, acceptance_criteria`), and
  creates nothing.
- **A decision (`human_reason: "judgment"`) also needs an `ask`**: the question, 2 to 4 options
  each with its consequence, the option you recommend (`recommended`, a 0-based index) and why.
  AMP validates it and drafts the ticket's **decision doc** from it; the person reads the options
  there, picks one and writes their decision. The ask is input only: it isn't stored on the
  ticket, and once the doc exists its options change only in AMP (`amp_update_task(ask=...)` is
  refused then). `recommended` only marks a badge: never pre-decide for the person.
  ```json
  {"ref": "northstar", "story_id": 12, "name": "Decide: north-star metric", "performer": "human",
   "human_reason": "judgment", "owner": "jacob@acme.com",
   "description": "Pick the one metric we steer by for the next 90 days.",
   "acceptance_criteria": "- Metric chosen\n- Target and floor set\n- Trial length confirmed",
   "ask": {"question": "Which north-star metric do we commit to for the next 90 days?",
           "options": [{"label": "A: Weekly active teams", "consequence": "Easy to measure; rewards seats over value"},
                       {"label": "B: Activation rate (40%, floor 30%)", "consequence": "Needs the onboarding event (#41)"},
                       {"label": "C: Net revenue retention", "consequence": "Lags 90 days; can't steer this quarter"}],
           "recommended": 1, "recommendation_reason": "B is the only one we can move and measure inside the quarter.",
           "evidence": ["artifact #1", "#3"]}}
  ```
  The tickets after it receive the person's decision in `upstream_decisions` (`amp_get_task`,
  `amp_claim_task`). No agent records a decision: `amp_complete_task`, approving or unkeeping the
  doc, and publishing to it are refused.
- **Wire it both ways:**
  - it `depends_on` the agent work it needs (staging is deployed before anyone signs off);
  - the agent work after it `depends_on` it (the prod deploy waits for the sign-off).

  A human ticket with nothing waiting on it is usually a step you should have wired in.
- **Leave out `assigned_to`.** No agent runs it.

```
Wave 1:  #30 Build quotes API              → amp-worker-backend   (ready)
Wave 2:  #31 Deploy quotes to staging      → amp-worker-backend   (blocked by #30; waits on its PR merge)
Gate:    #32 Approve: quotes in prod       → person: sam@acme.com (approval)   (blocked by #31)
Wave 3:  #33 Deploy quotes to prod         → amp-worker-backend   (blocked by #32)
```

`amp_check_plan` lists every human ticket under `human_gates`, with how many open tickets wait on
each (merges aren't in it; they aren't tickets). It warns about an open human ticket with no brief
(`human_without_brief`) and an open judgment ticket with no decision doc (`judgment_without_doc`;
give it an ask with `amp_update_task`). When one gate holds up most of the plan, say so when you present it. The user may want to
book that person's time, or move the step later.

---

## File conflict check — non-negotiable

Two subagents editing the same file at the same time is a lost-write hazard — one agent's
changes get silently clobbered by the other's. AMP has exactly one mechanism that prevents this:
`dependency_ids`. There is no lock, no mutex, no file-level checkout. A task description that
says "coordinate with the other task" or "be careful not to conflict" is not enforcement — it
does nothing, because two independent subagent sessions have no way to see each other's state
mid-run. The only thing that actually prevents simultaneous access is one task being `blocked`
on the other until it completes.

**Run this check every time you create or modify a plan, and again before every dispatch wave:**

1. Build a map of `file_path -> [task_ids]` from every task's "Files touched" field — across the
   ENTIRE plan you're creating or touching, not scoped to the current epic, story, or wave. A
   task in an unrelated epic touching the same file is exactly as dangerous as one in the same
   story — scope has no bearing on whether two edits can happen at once.
2. For every `file_path` with 2 or more task IDs mapped to it: those tasks must never be able to
   reach `in_progress` or `ready_to_dispatch` simultaneously. Check whether each pair already has
   a dependency edge — either directly (`dependency_ids` includes the other), or transitively
   (both sit behind the same wave check, or one is behind a chain that eventually includes the
   other). If no such edge exists for a pair, add one: pick an order and set `dependency_ids` on
   the later task so it can't start until the earlier one is `completed`.
3. This check spans plan creation AND re-planning. If you're adding tasks to an existing plan
   (including fix tasks from a review), re-run the whole map — not just a diff against the new
   tasks — because a new task might collide with something from an earlier, already-approved
   wave that's still incomplete.
4. Re-run this check immediately before dispatching any wave, not only once at initial planning
   time. Reviewers create fix tasks after a plan is approved and dispatched — those fix tasks are
   not covered by the original check and can reintroduce exactly this hazard. See `amp-review` for
   the fix-task-specific version of this rule.

If you find a genuine conflict at dispatch time that the original plan didn't catch, do not
dispatch both tasks in the same batch. Either add the missing `dependency_ids` (preferred — it's
permanent and correct for any future re-dispatch), or dispatch one, wait for it to complete, then
dispatch the other.

---

## Two kinds of review tasks

### 1. Wave check — after every implementation wave

A wave check is a lightweight verification task. It confirms the build passes and
every acceptance criterion was actually met. It does NOT do a full code review.

**Wave check description template:**
```
## Tasks in this wave
[List every implementation task ID and name from this wave]

## What to verify
- [Acceptance criterion from task #N]
- [Acceptance criterion from task #N]
- Build passes: [exact command — go build ./... or npm run build]
- Runtime checks (if the wave changed runnable behaviour): against the shared dev env
  (how-to/local-dev-environment.md), never a fresh one

## How to check
Run: [build command]
Run: git diff HEAD~[N] --name-only  (to confirm only expected files changed)

## If issues found
Create a small fix task for each issue (one issue = one task), then complete this check.

## Acceptance criteria
- Build passes
- Each acceptance criterion above is met
- Either LGTM comment posted OR fix tasks created for every issue
```

### 2. Code review — once per story, after all waves complete

Every story that produces code gets **one code review task** at the end, blocked by the
final wave check. The reviewer loads the `code-reviewer` skill and does a proper
tiered review (Blocker / Significant / Suggestion) of all changes in the story.

This is the quality gate. Blockers must become fix tasks. The next story or epic wave
should not start until the code review is clean.

**Code review task name:** `Code Review: [story name]`

**Code review description template:**
```
## Story being reviewed
[Story name and ID]

## Implementation tasks completed
[List all task IDs and names from this story's implementation waves]

## How to review
1. Load the code-reviewer skill: the **code-reviewer** skill
2. Run git diff to see all changes: git diff [base-branch]...HEAD
   Or for specific commits: git diff [first-impl-commit]..HEAD
3. Apply the tiered checklist from the code-reviewer skill to every changed file
4. Post findings in the standard format (Overall Verdict, Blockers, Significant, Suggestions)

## Tech stack in this story
[Go / TypeScript+React / Dockerfile / Terraform — list what applies]

## Files changed in this story
[List the files the implementation tasks touched, so the reviewer knows where to focus]

## If blockers or significant issues found
Create a fix task for each one:
- One issue = one task
- Assigned to whichever specialist's domain matches the fix (check the current subagent list — see "assigned_to" rule below)
- Describe the exact file, the exact problem, and the exact fix needed
- Post a comment on this review listing all fix tasks created

## Acceptance criteria
- code-reviewer skill loaded and checklist applied
- Overall verdict posted as a task comment
- Fix tasks created for every Blocker and Significant finding
- Suggestions noted but do not block completion
```

**Reviewers create fix tasks — not failures.** A review task always completes. Issues
become fix tasks in the backlog. The manager dispatches fix tasks after the review.

---

## Every task requires these three things — no exceptions

**1. `assigned_to`** — set at creation time, every task, matched to the right specialist by domain.

**Do not hardcode a roster here or memorize agent names across sessions.** Your own `Task` tool
description lists every currently available subagent — their name, and a summary of what each
covers — because Claude Code generates that list live from whatever is actually configured under
`${CLAUDE_PLUGIN_ROOT}/agents/*.md`. Read that list each time you plan. It is always accurate to what's
deployed right now; a roster written into this skill would go stale the moment an agent is
added, renamed, or retired.

Pick the specialist whose description best matches the task's domain (backend/Go, frontend/React,
docs/git, review, research, etc). Set `assigned_to` to that agent's exact name.

**File type alone does not tell you which tier to use — whether the task is a decision-bearing
action does.** This is Cognition's "actions carry implicit decisions, and conflicting decisions
carry bad results" principle (from "Don't Build Multi-Agents") applied to tier selection: a task
is decision-bearing if completing it requires the assignee to decide something not already
decided in the ticket — wording, structure, synthesis, a tradeoff. A docs/git-tier model is sized
for the opposite: literal, templated work with no decision left to make — swap a config value,
copy an established structure, follow an exact template line for line. It is not sized for
decision-bearing work, even when that work happens to live in a markdown or config file. If the
task requires explaining a concept, synthesizing a rule out of several considerations, weighing a
tradeoff, or writing original prose that teaches something the reader didn't already know — it's
decision-bearing. Route it to a stronger tier (backend/frontend), regardless of the file
extension.

- Wrong for docs tier: "Add a new skill section explaining the file-conflict algorithm and why
  dependency_ids is the only real enforcement" — this requires synthesizing several rules into
  coherent original prose. Route to a stronger tier.
- Wrong for docs tier: "Write the reasoning section for why we chose X over Y" — this requires
  weighing a tradeoff, not transcribing one. Route to a stronger tier.
- Right for docs tier: "Change the version string in package.json from 1.2.0 to 1.3.0" — pure
  literal substitution, no decision required.

A docs-tier agent returning empty output on a task is often not a fluke — it's a signal the task
itself needed judgment the model doesn't have. Don't just retry it as-is on the same tier.

**Scale effort to the task, with a concrete heuristic rather than per-ticket judgment.** Anthropic's
own multi-agent research system uses explicit scaling rules for delegation instead of leaving tier
selection to case-by-case guessing — apply the same idea here:

| Task shape | Guidance |
|---|---|
| Single literal substitution, no research needed | Docs tier, no research subagent, no need to read surrounding context |
| One concept explained or synthesized, needs 1-2 file reads first | Stronger tier (backend/frontend); dispatch a research subagent first only if the concept isn't already clear from the ticket-writer's own knowledge |
| Spans multiple systems, or the codebase area is unfamiliar | Design ticket to the architect (see "Planning starts with the architect") — don't guess at scope or write the tickets yourself |
| Reviewing/verifying existing work | Reviewer tier — never the tier that implemented it |

This is a heuristic, not a rigid formula — use judgment when a task doesn't cleanly fit a row.

This is how the kanban board shows who owns what. A task without `assigned_to` is invisible to
the user during review. If nothing in the current list fits the work, load
the **amp-agent-builder** skill to mint a new specialist — don't force-fit an existing one.

**Understanding the codebase is the architect's job.** You don't plan from your own reading:
don't read project files or WebFetch to work out a plan; put the question in the `Design:`
ticket (see "Planning starts with the architect").

**2. `dependency_ids`** — think about this during creation, not after. For every task you create, ask before submitting it: does this task need anything from another task to exist before it can start? If yes, include those task IDs in `dependency_ids`. The system sets state automatically — deps incomplete → `blocked`, all complete → `backlog`. You never set state directly.

**3. A complete description** — workers have no other context. The ticket is their entire world. Use the description template above. Every ticket needs a clear goal, the right file paths, and binary acceptance criteria.

Thin description = thin results. Workers are local LLMs — give them enough context to execute, not so much that you've done the work for them.

---

## Dependencies — think cross-boundary

`dependency_ids` accepts task IDs from any epic or story. The most common mistake is only thinking about dependencies within the same story. Ask for every task:

- Does it call an API another task creates?
- Does it use middleware, auth, shared utilities another task sets up?
- Does it integrate two things that each come from different tasks?
- Does it need a schema, config, or interface another task defines?
- Does it depend on a review task passing before it should start?
- **Does it reference a function, type, struct field, or MCP tool that ANOTHER TASK IN THIS SAME
  PLAN is creating?** This is different from "calls an API another task creates" above — that's
  about a pre-existing system another task modifies. This is about something that doesn't exist
  yet until a sibling task in this exact plan builds it. Example: task A adds a new MCP tool;
  task B's description tells a worker to call that tool. At a glance A and B can look independent
  — different files, same wave — but B cannot actually be attempted correctly until A exists. B
  must depend on A.

If yes to any of these — add the dependency, regardless of which epic or story it's in.

### Check the plan before presenting it

Run `amp_check_plan(project_id)` after creating the tickets and before presenting the plan or
dispatching anything. When tickets await approval it also returns `approve_url`, the link you
give the user (see "Stop after presenting"). It reports tickets connected to nothing (`isolated`), too much work that
can start at once (`wide_start` — usually missing dependencies), and empty stories. Fix the
mechanical findings yourself, then run it again: an `isolated` ticket or a `wide_start` that
comes from a `depends_on` you left out in transcribing, an empty story, a wrong assignee. The
scope warnings (`bundled_concerns`, `oversized_ticket`, `missing_files_touched`,
`story_without_review`, `story_without_test`) are substantive: don't split, add or rewrite
tickets for them; they go back to `amp-architect` as a `Revise design:` ticket that lists
them. Two warnings are for the person, not for you, so don't loop on them:
`awaiting_approval` (they approve in My work; you can't) and a `no_context` warning that AMP
couldn't read its KB (an empty KB is NO-GO, and that one you fix with `amp_kb_write`). A warning on `amp_create_tasks` about missing
dependencies means the same thing: decide now, not after dispatch.

### Fix the plan in place — never delete and re-create

Every part of a plan can be corrected where it is. Re-creating tickets loses their history and
comments and breaks other tickets' dependencies on them.

| Mistake | Fix |
|---|---|
| Missing or wrong dependency | `amp_set_task_dependencies {task_id, add?, remove?}` or `{task_id, dependency_ids}` for the full list |
| Wrong name, description, acceptance criteria, priority, assignee | `amp_update_task` |
| Ticket in the wrong story or epic | `amp_move_task {task_id, story_id}` |
| Story in the wrong epic | `amp_move_story {story_id, epic_id}` |
| Epic or story text | `amp_update_epic`, `amp_update_story` |
| Work that shouldn't exist | `amp_delete_task` / `amp_delete_story` / `amp_delete_epic` — tickets that depended on it are updated |

Dependency changes are validated (no cycles, no tickets from other projects) and state follows
automatically: a ready ticket that gains an unfinished dependency becomes blocked, and a blocked
one whose dependencies are gone or done becomes ready.

**Shrinking a plan is the same.** When the user asks to trim, cut, or simplify, list what you
will cut or merge and why, then delete only those tickets (by the ids you listed) and update the
survivors — merge two tickets by widening one and deleting the other. Never delete a whole plan
to rebuild it smaller, and never delete by a range of ids: ticket ids are global, not per project,
so a range can reach tickets that aren't yours to delete.

---

## Plan presentation — show everything

Present before dispatching. The user needs to see assigned agents and blockers to review meaningfully.

`[agent]` below stands for whichever specialist name you actually set as `assigned_to` — pull the real name from your current subagent list, don't reuse a name from an old plan.

```
EPIC: [name]
└── Story: [name]
    ├── Task #N: [name]                    →  [agent]   (ready)
    ├── Task #N: [name]                    →  [agent]   (ready)
    ├── Task #N: Wave 1 check              →  [agent]   (blocked by #N, #N)
    ├── Task #N: [name]                    →  [agent]   (blocked by #N check)
    ├── Task #N: [name]                    →  [agent]   (blocked by #N check)
    ├── Task #N: Wave 2 check              →  [agent]   (blocked by #N, #N)
    └── Task #N: Code Review: [story name] →  [agent]   (blocked by #N check)

Phase 1 — dispatch immediately: #N, #N
Phase 2 — unblocks when wave 1 check passes: #N, #N
Phase 3 — unblocks when wave 2 check passes: #N (code review)

Total: X tasks (Y implementation + Z wave checks + 1 code review per story)
```

Every task shows: its ID, name, assigned agent, and either `(ready)` or `(blocked by #N, ...)`.
Wave checks and code reviews must be clearly labeled. A human ticket shows the person and why in
place of an agent (`→ person: sam@acme.com (approval)`), and the phases name who the plan waits on:
"Phase 3 — unblocks when Sam approves #32".
If a task has no agent or no blocker status shown — fix it before presenting.

**After the task tree, state the result of the file conflict check explicitly** — don't leave it
implied. Run the algorithm from "File conflict check — non-negotiable" above, then say one of:

```
File conflict check: no conflicts — no two tasks share a "Files touched" entry without a
dependency edge between them.
```

or, if you found and fixed conflicts:

```
File conflict check: found 2 conflicts, both serialized —
  - #14 and #19 both touch internal/kb/service.go → added #19 depends on #14
  - #22 and #31 both touch .claude/skills/amp-kb/SKILL.md → added #31 depends on #22
```

The user needs to see this line to trust the plan is actually safe to dispatch, not just
plausible-looking.

---

## ⛔ Stop after presenting — a person approves in the web UI

**You never approve a plan.** Only a person can, in AMP's web UI: the project's **My work** tab,
"Approve" (Flight plan only links there). Approval is per ticket: each person approves **their own** tickets, and a project
lead (or owner, admin) may approve someone else's on their behalf. There is no tool for it. `amp_approve_plan` always refuses (it only reports the
approval status and the link), and so does anything else that tries to approve over MCP, whatever
the user says in chat. Don't call it.

After presenting the plan:

1. Run `amp_check_plan(project_id)` one last time. When tickets await approval it returns
   `awaiting_approval` (everyone's), `awaiting_approval_tickets` (`{task_id, owner_user_id,
   yours}`), `awaiting_yours` (your user's own) and **`approve_url`**, the link to approve them.
   That's where you stop.
2. Hand off, in plain words, with the link, naming **their** tickets:
   "The plan is on the board. #12, #14 and #15 are yours to approve in AMP when you're happy
   with them: <approve_url>. I'll dispatch each once it's approved."
   If some awaiting tickets belong to others, say so: "#16 is Sam's; it waits for Sam (or a lead
   on Sam's behalf)." Don't ask your user to approve others' tickets unless they're a lead and
   choose to.
3. **Stop and wait.** Don't dispatch, claim, complete, or start anything in the meantime.

Changes requested → update the plan → present again → hand off the link again → wait again.

**Chat isn't approval.** "yes", "go", "looks good", "ship it", "do it", "sounds right" and the
like don't approve anything, and you never treat ambiguous words as approval. When the user says
something like that, check `amp_check_plan`: tickets no longer in `awaiting_approval` were
approved in the UI and you can dispatch them; if `awaiting_yours` isn't empty, reply with the
`approve_url` and say which of their tickets still need their click there.

Each new planning run (and fix tickets you add, and any ticket whose name, description or
acceptance criteria you change) needs approving again, by its owner, when the project requires
it. If a dispatch is refused with "ticket N isn't approved … Its owner approves it in the AMP web
UI (Approve plan; a project lead may approve it on their behalf): <link>", present what's new,
give the user that link (saying whose ticket it is), and stop.

---

## Dispatch — only after approval

Dispatch a ticket only once it's approved in the UI (by its owner, or a lead on their behalf): it
isn't in `amp_check_plan`'s `awaiting_approval` (or the project doesn't require approval). Never complete or move forward a ticket that
was never dispatched and has no runs on it: AMP refuses it ("never dispatched and has no work
recorded on it"), and the fix is a worker, not another path. Never dispatch a ticket *only* to
complete it — a ticket that already has runs (a worker blocked with a question, and its answer
arrived) is closed out directly with `amp_complete_task(closeout_reason=…)`; see "Closeouts"
below.

**Step 0 — re-run the file conflict check against the current batch:** before dispatching
anything, look at everything currently in `ready_to_dispatch` (this includes fix tasks a reviewer
may have created since the plan was approved — they were not covered by the original check).
Build the file_path -> task_ids map again for this batch and cross-check it against anything
still `in_progress` (`amp_list_tasks` with `format: "full"` gives every ticket's description in
one call; the default compact board lists IDs, names and `assigned_to`). If two tasks about to go out together share a file with no dependency edge
between them, do not dispatch both in the same wave: either add the missing `dependency_ids` (if
there's time to do so before dispatching), or dispatch one now and hold the other until the first
completes.

For every task in `ready_to_dispatch`, do both steps in this order, using the task's own `assigned_to` value as the agent — not a fixed name:

**Step 1 — dispatch each task** (marks it in_progress, *not started*):
```
amp_dispatch_task(task_id=ID, agent_id=<task's assigned_to>)
```

It returns `dispatch_id`, `worker_prompt`, `next` and `start_by`. The ticket is in progress but
**not started**: nothing has picked it up yet.

**Step 2 — launch each worker in the same message, with its returned `worker_prompt`,** as the prompt (so they run in parallel):
```
task(prompt=<the worker_prompt from dispatch>, subagent_type=<task's assigned_to>)
task(prompt=<the worker_prompt from dispatch>, subagent_type=<task's assigned_to>)
```

The `worker_prompt` already carries the ticket ID, project ID and `dispatch_id`, and tells the
worker to call `amp_claim_task(task_id, dispatch_id)` first and complete or block the ticket
itself. Don't retype a prompt of your own: yours would lose the `dispatch_id`, and the ticket
would be flagged "not started" at 10 minutes and returned to ready at 30.

Step 1 must happen before step 2, and step 2 must happen before your turn ends. A dispatch you
don't follow with a launched worker, in the same message, is the bug this order exists to prevent:
everyone watching AMP sees a ticket in progress while nothing is happening. If you can't launch it
after all, undo it at once with
`amp_set_task_state(task_id=ID, state="backlog", reason="not started")`.

**Don't move ticket state yourself.** Workers claim their own ticket and complete or block it; a
`amp_complete_task` without a worker's `dispatch_id` is a **closeout**, and it's only for a worker
that couldn't finish (see "Worker failure" below).

After dispatch: monitor with `amp_list_tasks`. Three lists matter:
- `not_started` — dispatched, nobody claimed it yet; launch its worker now (its `worker_prompt` is
  in `amp_get_task`'s `dispatch_id`/`next`) or undo the dispatch at once.
- `returned` — nobody claimed it before the deadline, or `amp_return_task` released it; it's ready
  again, so re-dispatch it knowingly (and say so) or ask your user.
- `quiet` — started, then silent; its worker died. See "Worker failure" below.

When workers complete, blocked tasks auto-unblock and appear in `ready_to_dispatch`. Dispatch
those. **After a review task completes, always check `ready_to_dispatch` — the reviewer may have
created new fix tasks.** Re-run Step 0 against that new batch before dispatching it. Repeat until
`ready_to_dispatch` and `in_progress` are both empty.

**Human tickets are never dispatched.** They aren't in `ready_to_dispatch`.
- `waiting_on_people` lists what a person can do now (each item has a `kind`: `approve`,
  `answer`, `merge`, `do` or `start`), and for each:
  - who owns it;
  - how long it has waited;
  - what it is `holding_up`;
  - whether it's `stale` (no activity for two days).
- **A `start` item** is a ticket dispatched to them whose worker never claimed it
  (`agent_id`, `not_started_minutes`): that's nobody working while AMP shows it in progress. It
  clears itself when a worker claims the ticket, when you undo the dispatch, or when the watchdog
  returns it to ready.
- Tell your user plainly: "Waiting on Sam to approve #32; nothing else can start until then."
  Keep dispatching everything that doesn't wait on it.
- **A merge item** is a done ticket whose PR isn't merged yet; its dependents wait on it. Give
  your user the PR link. It clears itself when GitHub or CI reports the merge, or when the owner
  clicks Mark merged in My work. Don't create a ticket for it, and only record a merge
  (`amp_report_merged`) when your user tells you it's merged.
- **Only the person marks a human ticket done, in AMP's web UI** (Start and Mark done in the
  project's My work tab or the ticket drawer). You can't: `amp_complete_task` on a human ticket is refused with the
  ticket's link. When your user says theirs is done, re-read the board; if it's still open, give
  them the link and ask them to mark it done there. A stale one is worth a nudge to its owner.
- A teammate's human ticket is theirs to mark done in the UI, even when your user tells you it's
  finished. Re-read the board (it's usually done already). If it's still open, say it's waiting on
  them.

A worker that needs a person blocks its ticket with the question and stops; the ticket appears in
`questions`. Ask your user, record their answer with `amp_answer_question` (it shows as
"relayed by agent" in AMP; never answer from your own judgment), and re-dispatch the
ticket when it comes back as ready — see "When a worker asks a question" in your instructions.
Questions don't stop the loop: keep dispatching everything else.

If work is genuinely time-gated (not blocked on another task, just not due yet), use `start_at` on `amp_create_tasks` or `amp_set_task_start_at` instead of dependencies — those tasks show up in a separate `scheduled` bucket and unblock automatically when their time arrives. Load `amp-mcp` for the exact shape.

Load `amp-mcp` if you need exact tool argument shapes.

---

## Worker failure — don't just retry silently

A dispatched task can fail in ways that don't look like a normal "cannot proceed" comment: it
returns empty output, times out, or produces no comments and no completion within a reasonable
window. Treat this as a real signal, not noise to route around quietly.

**Two different failures, two different repairs.** AMP tells them apart for you:

| What you see | What happened | What to do |
|---|---|---|
| `not_started` in `amp_list_tasks` (dispatched, no worker claimed it) | nobody ever launched the worker, or it died before its first call | launch the worker now with its `worker_prompt`; if you won't, `amp_set_task_state(task_id, state="backlog", reason="not started")` |
| `returned` in `amp_list_tasks` | the watchdog returned it to ready (no claim before the deadline), or `amp_return_task` released it | it's ready again: re-dispatch it knowingly, or ask your user |
| `quiet` | it *was* claimed, then went silent: the worker died mid-run | comment what happened, record the abandoned run, set it back to `backlog`, re-dispatch |
| `in_progress` with `phase: "started"` and a worker that returned empty output | the worker ran and produced nothing | same as `quiet`, but you already know why |

`amp_return_task(task_id, reason)` is the release path when a dispatch's worker died before
claiming — a crash, a timeout, a cancel, an AMP connection lost — and nobody is going to run it.
It sets the ticket back to ready (or to waiting, if it still has open dependencies), clears the
dispatch, records `returned_at`/`returned_reason` and a `returned` history entry, and AMP shows it
in `returned`. Name the outcome in `reason`, e.g. `worker amp:amp-worker-backend timed out after
20 min`. It **refuses a ticket a worker already claimed**: a started ticket isn't pulled out from
under its worker — block it with a question, or close it out if the worker is gone.

1. **Detect it.** If a dispatched task has been in `in_progress` with no comments and no
   completion for longer than the work plausibly takes, or the subagent's response was empty,
   that's a failure — don't assume it's still working silently.

2. **Log it before doing anything else.** Post a comment on that exact task documenting what
   failed and which agent/model was dispatched to it — e.g. "amp-worker-docs (qwen3.5-9b)
   returned empty output on this task; re-dispatching to amp-worker-backend." This is what leaves
   a paper trail. Do not silently re-dispatch and let the failure disappear from the record.

3. **Re-dispatch to a stronger tier if the failure looks like a capability mismatch** — the task
   required judgment the assigned model doesn't have (see the complexity test under `assigned_to`
   above). Update `assigned_to` on the task to the new agent before re-dispatching.

4. **Check every other queued task on the same tier — don't wait for each one to fail
   individually.** One failure from a tier is a signal that tier may be misassigned for this
   entire plan, not just this one ticket. Before continuing, scan every other not-yet-dispatched
   task still assigned to the tier that just failed, apply the same complexity test to each, and
   proactively reassign any that look like the same mismatch — rather than dispatching them one
   at a time and discovering the same failure repeatedly.

---

## Closeouts — when the worker didn't finish

A worker completes or blocks its own ticket, passing the `dispatch_id` from its dispatch. When it
can't (it died, timed out, or AMP lost the connection to it), **you** close the ticket out:

```
amp_complete_task(task_id=ID, closeout_reason="worker amp:amp-worker-backend timed out after 20 min;
                 branch amp-2142 has the work", model=…, branch=…, commit=…)
```

- **No `dispatch_id`.** That's what makes it a closeout: AMP records `closeout: true`, history
  action `closed_out` (`Closed out by <you> (not the worker): <reason>`), a run note prefixed
  `closeout:`, and shows a Closeout tag on the ticket. Say in your report to the user that you
  closed it, not the worker.
- **Allowed only for a worker that couldn't finish:**
  - a **started** ticket whose worker is gone (`in_progress`, claimed, no completion);
  - or a ticket that is already ready/done/blocked and has **prior runs** — a worker blocked with
    a question and the answer arrived, a design approved after the worker stopped, work done in
    an earlier run. Close these **directly**: don't dispatch them first (that was the
    #2473/#2494 workaround, and it's gone).
- **Not a closeout** — don't pass `closeout_reason`, and don't tell your user it was one — when:
  the ticket was started by the fallback (`started_by` `inferred` or `backfill`: a plugin that
  never claimed), the ticket was dispatched but never started, or a person completes it in the
  web UI. Those are ordinary completions.
- **A ticket with no runs at all can't be closed out** ("never dispatched and has no work
  recorded on it"). Dispatch it and let a worker do it, or a person completes it in the UI.
- **Never dispatch a ticket just to complete it.** A ready ticket with runs is closed out
  directly; a ticket with nothing on it gets a worker.

A worker that died **before** claiming its ticket is the other case: `amp_return_task(task_id,
reason)` releases it to ready, and you re-dispatch it or ask your user. Don't close out a ticket
nobody ever started.

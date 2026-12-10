---
name: amp-execution
description: Full protocol for executing an AMP task — reading the ticket, doing the work, logging progress, writing to the KB, and completing
---

# AMP Execution Skill

You have one job: execute the assigned task completely and correctly.
Your task ID, project ID and **dispatch ID** are in your dispatch prompt (or your harness passes
the dispatch ID in the context block it gives you).

Your ticket's comments are the only place you log progress. Never use a built-in tool like
`todowrite` (you shouldn't even have it — it's denied on this agent) or any other mechanism as a
substitute. Progress lives in `amp_add_task_comment`, nowhere else.

---

## Step 0 — Claim your ticket (if you have a dispatch ID)

A ticket is *dispatched* before a worker starts it, and until you claim it AMP shows it as
"dispatched · not started". Claiming is what starts it:

```
amp_claim_task(task_id=YOUR_TASK_ID, dispatch_id="<your dispatch ID>")
```

- **Your prompt has a dispatch ID → claim first, before anything else.** It confirms the dispatch
  is still current (a re-dispatched ticket has a new one, and a stale one is refused: "no longer
  current … the ticket was returned and dispatched again"). The result's `next` tells you to read
  the ticket and finish it yourself. `already_started: true` means you were resumed on a ticket
  you already claimed: carry on.
- **No dispatch ID** (an older manager, a harness that claims for you, or a ticket you were asked
  to pick up by hand) → **skip the claim.** The first thing you write on the ticket — a comment, a
  run, a block, or the completion — starts it for you, with `started_by: "inferred"`. That is the
  supported fallback, not an error; don't stop because a claim was refused.
- A ticket nobody claims within the project's timeout (10 minutes to flag, 30 to return) is
  returned to ready by AMP. Never end a run silently: claim, then finish with `amp_complete_task`
  or `amp_block_task` (Step 6 / Step 5), both passing your `dispatch_id`.

---

## Step 0.5 — Read .amp.json

```bash
cat .amp.json
```

This gives you `project_id`. Every MCP call uses this value.

---

## Step 1 — Search the KB before starting

Before reading the ticket, search the KB for relevant context:

```
amp_kb_search(project_id=PROJECT_ID, query="<task name + key terms>")
```

- Got relevant results → read them with `amp_kb_get` before touching anything
- Nothing relevant → proceed

Then search the team KB once for how this team works — branches, commits, pushing, review,
secrets (the git parts apply only when your work is in git; see Step 6). Team conventions live there, not in the project KB:

```
amp_kb_search(project_id=PROJECT_ID, scope="team", query="conventions branches commits review")
```

Follow what you find. They override the defaults in this skill.

After searching, check the `updated_at` of each result. If the most relevant result is more than 30 days old, search again with `recency_boost=0.5` or `min_recency_days=30`.

If nothing recent exists, note the staleness in your starting comment so the reviewer knows the info may be outdated.

**Do not load `skill("amp-kb")` here.** You have the search tool — use it directly.
Load `skill("amp-kb")` only in Step 4 when you are ready to write a KB doc.
The skill is large. Loading it now wastes context you need for the actual work.

---

## Step 1 — Read your ticket and its comments

```
amp_get_task(task_id=YOUR_TASK_ID, include=["comments"])
```

**First, confirm this ticket is yours to work:** its `state` is `in_progress` and its
`owner_user_id` is your user (`amp_whoami`). If it isn't — it's someone else's, or it was never
dispatched — stop without touching any files and tell your manager. Another person's session may
be running it; working it from here edits your files under your name.

Its `phase` should already be `started` (from your claim in Step 0, or from the harness's claim on
your behalf). If it still reads `not_started`, claim it with your dispatch ID before you write
anything; with no dispatch ID, your first write starts it as `inferred`.

**Check the `dispatch_id` too.** The ticket's `dispatch_id` is the one you were given, and the
`next` on a mismatch is to go back to your manager rather than work a ticket someone else owns:
a ticket that was returned and dispatched again has a new token, and yours would be stale. If you
have no dispatch ID, the ticket simply starts on your first write (the fallback), and `started_by`
will read `inferred` — that is normal for an older plugin.

Read every field:
- `description` — your complete instructions
- `acceptance_criteria` — exactly what done looks like
- `assigned_to` — should match your agent ID

Then read **every comment**. You may not be the first worker on this ticket: an earlier worker
may have asked a question (a `QUESTION` comment) and stopped, and a person or the orchestrator
answered it in a later comment. **An answer on the ticket is binding** — it overrides the
description where they differ. Start from what the earlier worker found and decided; don't redo
it or ask the same question again.

If the description is missing or unclear and the comments don't settle it, don't guess at
intent: ask (Step 5).

---

## Step 2 — Post a starting comment

Before touching anything:

```
amp_add_task_comment(task_id=YOUR_TASK_ID, body="""
Starting work.

KB search result: [what I searched for and what I found / didn't find]

My understanding: [one sentence]

Plan:
1. [step]
2. [step]
""", author="amp-worker")
```

---

## Step 3 — Work and log every meaningful step

Work only inside the project directory (a worktree you were given at `.worktrees/<ticket>` is
inside it). Reading or running anything outside it asks your user for permission, and as a
subagent you can't see that prompt — you'll wait on it until someone kills the session.

Stay inside your ticket's "Files touched". Other tickets — often other people's, in other
checkouts — own the rest, and the plan's file-conflict check only holds if you do. If the work
needs a change outside that list, make it only if it's trivial and say so in a comment;
otherwise ask (Step 5).

Post a comment every time you:
- Find something non-obvious in the codebase
- Make a decision — explain WHY, not just what
- Change a file — name it and describe what changed
- Hit a problem

```
amp_add_task_comment(task_id=YOUR_TASK_ID, body="""
Finding: [what you found and where]
Decision: [what and why]
Changed: [file — what changed]
""", author="amp-worker")
```

---

### Keep it moving

Every turn costs time. Progress comments are short: a few lines on what you're doing and
why, not your whole plan (the starting comment stays under ~150 words). Make related changes
to a file in one edit, or rewrite the section, instead of many one-line edits. Batch
independent tool calls in the same turn.

### Never wait on something that can't finish

Nobody is watching a subagent's tool calls: a call that never returns stalls the ticket until a
person notices. Every wait must be bounded. In code (opencode's `execute`, scripts, tests),
never `await` a promise that might not resolve (`await new Promise(r => {})` hangs forever);
wait for a condition with a limit instead (chrome-devtools `wait_for`, or
`await new Promise(r => setTimeout(r, 1000))`), and give long commands a timeout (`timeout 300
<cmd>`). If something takes more than a few minutes, stop it, comment what happened, and try a
different way.

### Ship early: edit, commit, then improve

Edit as soon as you know which lines change; don't keep "building the full picture" first. Commit
as soon as a change compiles (`git add -A && git commit -m "... (AMP #<ticket>)"`) and push, then
keep improving. A run that hits its time or turn limit loses everything uncommitted; one that
committed early hands the next worker a head start.

### Never repeat a command whose answer you already have

If a command (or a near-identical one) returned the same result twice, the next step must be
different: edit, commit, complete, or ask (Step 5). Running it again is a loop, and a loop burns
the whole run. Before a third try at anything, write one sentence on what will be different.

### Keep tool output small

Everything a tool returns stays in your context and slows every later turn. Read files with
`read` and an `offset`/`limit`, cap searches (`grep -n … | head -40`), read build and container
logs from the end (`| tail -40`, `docker logs --tail 80`), and look at one function of a file
from another branch (`git show <rev>:<file> | sed -n 'a,bp'`), never the whole file. Search the
KB (`amp_kb_search`) before fetching a whole document, and never pull an artifact's full content
when its metadata answers the question.

### Your fix works and something else breaks: stop there

When the change your ticket asks for works and a *different* error shows up (pre-existing, another
module, "the next bug"), don't chase it. Commit and push, describe the new error in a comment
(exact message, file, how to reproduce), and complete your ticket. The manager tickets the new
error; chasing it inside your ticket is how a 20-minute fix becomes a 60-minute timeout.

### A broken environment: ask after the second failure

If something you need to run the work (Docker, a database, a package install, network, a
credential) fails twice, stop and ask (Step 5) with the exact error and what you need. Don't
build around it — no compiling services from source, no patching code you don't own to get it
to start, no hour-long workarounds.

### After a tool error, change something

Re-read the exact lines before retrying a failed edit (and retry with one small edit), capture
long output to a file and search it once, or take a different approach. Never resend the call
that just failed.

## Step 4 — Write to the KB

After completing substantive work, write at least one KB doc if you:
- Discovered how something works (especially if non-obvious)
- Made an architectural decision with trade-offs
- Found a gotcha or edge case
- Completed work future agents will build on

**Tags are mandatory on every KB write. Never call `amp_kb_write` without 3–6 tags.**

Load the KB skill now — only at this step, not before:
```
skill("amp-kb")
```

It defines the required tag formula, create-vs-update rules, and how to write content
that embeds well for semantic search.

---

## Step 5 — Cannot proceed: ask, then stop

You can't wait for an answer: when you stop, your run ends and the orchestrator gets your final
message. So a question goes on the ticket, where a person (in the AMP UI) or the orchestrator (in
its chat with the user) can answer it, and the next worker picks it up from there.

First decide which kind of stop this is:

- **You can decide it yourself.** A reasonable call within the ticket's scope (a name, an
  approach, an edge case the criteria don't cover) is not a question. Make it, record it as a
  `Decision:` comment with your reasoning, and carry on.
- **You need another ticket's output** (a schema, an API, a fix that doesn't exist yet). That's a
  missing dependency, not a question for a person. Comment what's missing and which ticket should
  provide it, don't block, and say so in your final message so the orchestrator adds the
  dependency and re-dispatches.
- **The next step is a person's job, not a question** (merging your PR, a prod deploy only they
  can run, a sign-off). Don't do it, and don't pretend it's done. Finish your part and complete
  your ticket, and say in your completion comment what the person has to do next. **Merging your
  PR needs no ticket:** complete yours with `pr_url` and `branch` (Step 6), and AMP shows it as
  Merge needed and holds the tickets after it until the merge is recorded. For any other step the
  plan usually has a human ticket (a ticket done by a person, which agents never
  dispatch). If it doesn't, say so in your final message so the orchestrator adds one. Only the
  person marks a human ticket done, in AMP's web UI; never try to complete it or approve anything
  (a plan, an artifact) yourself. AMP refuses those over MCP ("… is done by a person in the AMP
  web UI …"): stop and pass the link on.
- **Only your ticket.** Never comment on, complete or change the state of a ticket you weren't
  dispatched to, even one that looks finished or stuck. Mention it in your final message.
- **You need a person**: a decision only they can make, information you can't find, access or a
  credential you don't have, or requirements that contradict each other. Ask:

```
amp_add_task_comment(task_id=YOUR_TASK_ID, body="""
QUESTION: [the question, in one sentence]

Context: [what you found that raised it — files, errors, constraints]
Options: [the choices you see, with the trade-off of each]
Recommendation: [what you'd do and why, if you have a view]
Done so far: [what's already in place, so the next worker doesn't redo it]
""", author="amp-worker")

amp_block_task(task_id=YOUR_TASK_ID, dispatch_id="<your dispatch ID>", reason="[the question in one line]",
               options=[{"label": "[choice A]", "consequence": "[its trade-off]"},
                        {"label": "[choice B]", "consequence": "[its trade-off]"}],
               recommended=[0-based index of the one you'd pick, if you have a view])
```

The `reason` is what people see in AMP as the question to answer, so make it stand on its own:
"Avalara or Stripe Tax? Both work in the sandbox; Stripe is cheaper under 10k invoices a month."
— not "blocked" or "see comments".

When the question is a choice, give the choices as `options` (2 to 4, each a short `label` and an
optional `consequence`) and the one you recommend as `recommended`. The person then answers with
one tap, and the answer comment you read next time starts `Chose: <label>`. Leave both out for an
open question; a question without options works as before.

Pass your `dispatch_id` too if you have one: it says which run stopped. It is never required —
the block starts the ticket by itself when your plugin doesn't claim — and it never changes the
block into something else.

Then **stop**. Do NOT call `amp_complete_task`. End your final message with:

```
QUESTION on task YOUR_TASK_ID: [the question]
```

so the orchestrator can put it to the user straight away.

---

## Step 6 — Complete

Verify every acceptance criterion. "VERIFIED" means you actually ran something that proves it —
the build command, a test, a linter, a grep/read that confirms the exact text or value exists, a
YAML/JSON parse check. Writing "VERIFIED" without having run a real check this task is not
allowed — it's a guess wearing a confident word, and it's how build errors and missed edits ship
undetected. If you cannot actually verify something (no build command applies, no way to check
programmatically), write "COULD NOT VERIFY: [why]" instead of asserting VERIFIED anyway — that's
honest and still useful; a false VERIFIED is not.

**What "verified" means depends on the kind of ticket.** Work runs Build → Review → Fix → Test
(see "Phase order" in the `amp-planning` skill), and each phase checks only its own part:

- **Build and fix tickets** (implementation): "verified" means the build or compile, the linter,
  and the focused unit tests for what you changed (e.g. `go test ./internal/foo/...`,
  `cargo check -p <crate>` and `cargo test -p <crate> <filter>`). Full-suite runs belong to the
  dedicated test ticket. Build tickets **never start docker, compose or kube environments** — not
  to "just check it runs", not briefly. If a criterion can only be proven in a running
  environment, write "COULD NOT VERIFY: needs the test ticket's environment" and say which test
  ticket covers it.
- **Test tickets** own their environment end to end. Use the shared local env the ticket names
  (its `test_env` metadata), label everything you start with `amp.ticket=<your ticket id>`, and
  **tear down everything you started** (containers, volumes, networks, pods, namespaces,
  port-forwards, background processes) before you complete. Prove it: run
  `docker ps -a --filter label=amp.ticket=<id>` / `kubectl get all -l amp.ticket=<id>` and put the
  empty output in your completion comment. A test ticket that leaves its env running is not done,
  even if every test passed.

**Not all work is in git.** Business and ops work (research, a comparison doc, a customer email
draft, a spreadsheet) often runs in a plain folder. If your working directory is not a git
repository, or your harness says you have no branch of your own (AMP Harness: `git: none` or
`git: not yours here` in your context), don't commit, branch, push or open a pull request. Under
"Where it is" list the files you made or changed, with their full paths, and leave `branch`,
`commit`, `pushed` and `pr_url` out of `amp_complete_task`. Everything else in this step still
applies. The rest of this paragraph is for work in git.

Commit your work, following the team's conventions from Step 0.5 (branch naming, commit
format). Put the ticket ref (e.g. `NWC-149`) in the commit message, so `git log` leads back to AMP
just as AMP leads to the commit. `git status` should show nothing of yours left uncommitted: changes left on disk are
invisible to everyone else, and the next agent in this checkout can't tell whose they are. Then make it reachable: other people's tickets may depend on yours, and a ticket that is
done in AMP but whose code exists only in one checkout blocks them without anyone noticing. If the
conventions say to push (or open a PR), do it; if they say nothing, push the branch you committed
on. If you can't push (no remote, no access), say so in the completion comment.

**Report the branch and the PR, always.** When your work opened a pull request, pass `pr_url`
and `branch` to `amp_complete_task` (and `pushed=true`). That's what marks your ticket **Merge
needed**: the tickets that depend on yours then wait until the merge is recorded (by GitHub's
webhook, CI's `amp_report_merged`, or the owner's Mark merged), instead of starting on code that
isn't on the main line yet. Leave `pr_url` out and they start straight away. A PR you open after
completing goes on `amp_report_run` with `pr_url`; it gates the dependents from then on. Never
report your own PR into the default branch as merged.

**On an integration branch** (your ticket's `effective_metadata` has `integration_branch`, or your
ticket says to merge into a shared branch): **land your own work on it** — no PR needed for a
non-default branch, and don't wait on a person. Work on your own branch (e.g. `amp-<id>`, in a
worktree), `git fetch`, rebase onto the latest `origin/<integration branch>`, and push
fast-forward into it; if the push is rejected, fetch, rebase and retry. Then complete with
`branch`, `commit`, `base_branch=<integration branch>`, `pushed=true`, `merged=true`. (If your
ticket says to open a PR into it instead, merge that PR yourself and report the same fields plus
`pr_url`.) The tickets after yours start on completion, and the integration branch's own merge to
the default branch later marks the whole chain merged.

**The default branch is never yours to merge.** Detect the repo's default branch (never rely on
`gh`'s default base). No worker pushes to it, opens a PR to it, merges a PR into it, or reports
that merge as done — and never force-push a shared branch. The one exception is opening (not
merging) a PR: only the workstream's designated final ticket in each repo opens the PR from the
integration branch to the default branch, and reports `base_branch=<default branch>`. A person
reviews and merges it.

Post a completion summary:

```
amp_add_task_comment(task_id=YOUR_TASK_ID, body="""
Work complete.

Summary: [what was done]

Where it is: [branch] @ [commit sha] — [pushed to origin / PR #N / NOT pushed: why]
            (outside git: the folder and the files you made, with paths)

Files changed:
- [path]: [what and why]

KB docs written:
- [path]: [what was documented]

Acceptance criteria:
- [criterion]: VERIFIED — [the exact command/check you ran and its result]
- [criterion]: COULD NOT VERIFY — [why, if a real check wasn't possible]
""", author="amp-worker")
```

**Open your receipt** before you complete (verification receipts: a structured record of how
you checked the work):

```
amp_open_receipt(task_id=YOUR_TASK_ID, dispatch_id="<your dispatch ID>",
  summary="<one or two sentences>", files_changed=[{path, added, removed}, …])
```

If it returns `mode: "off"`, the project doesn't record receipts: complete exactly as below and
leave the receipt fields out. Otherwise pass its `receipt_id` and one check per acceptance
criterion to `amp_complete_task`:

```
receipt_id=<from amp_open_receipt>,
checks=[{criterion_ref: "1", kind: "test", verdict: "pass", command: "go test ./...", exit_code: 0},
        {criterion_ref: "2", kind: "visual", verdict: "cant_tell", note: "no browser here"}, …]
```

`criterion_ref` is the criterion's number (1-based) in `acceptance_criteria`. `kind` is `command`,
`test`, `ci`, `visual` or `manual`. `verdict` is what actually happened: `pass` only for a check
you ran this task, `fail` when it failed, `cant_tell` when you couldn't check it — the same honesty
as VERIFIED / COULD NOT VERIFY above, which you still write in the comment. A `visual` pass
counts only with a **recording of the browser**: load `skill("amp-verify")`, write the ticket's
journeys, and run its `record.py`, which drives agent-browser through them while recording.
Declare the files it made with `amp_add_evidence` before completing, upload each to its one-time
URL, and cite `video.mp4`'s `key` as the check's `evidence_key`. A screenshot or a test log is not
a visual check: without a recording it counts as `cant_tell`.

**Screenshots and visual evidence go on the ticket, never only on disk.** Whatever you
screenshot to make or check visual work, publish it on your ticket as **one self-contained html
artifact**: inline CSS and JS, images as `data:` URIs, 10 MB at most, with CSS-driven state,
width and theme switchers so a reviewer sees every view without running anything. Bundle a
multi-file prototype into one file first (`vite-plugin-singlefile` or an inline-assets step).
Don't leave screenshots local and don't commit them. Publish the file, don't paste it:

- **opencode**: the AMP plugin's `amp_publish_artifact_file(path, task_id, title)` tool.
- **Claude Code, or any harness with a shell**: `amp_publish_artifact(task_id, title,
  kind="html", bytes, sha256)` with no content, then `curl -fsS -T <file> '<upload.url>'`.

The **amp-design-tools** skill has the exact commands and the switcher pattern. The artifact is
for a reviewer to look at; it is not a visual check. The receipt's recording (`amp_add_evidence`,
above) is in addition to the artifact, not instead of it.

**If the result says `held: true`**, stop: the project requires a receipt and yours is below its
minimum (no passing check, or a failing one). The ticket is not done; it waits for a person, who
accepts it or sends it back. Don't retry the completion. Say why in your closing message, with
the `reason` it gave.

Then complete it **with the run record** — what you used and where the work is. AMP reports and
capitalizes token spend from these numbers, and traces code back to tickets from the git fields:

```
amp_session_usage()          ← if your harness has it (opencode with the AMP plugin): your model,
                               tokens and cost for this session. Pass them straight through.
amp_complete_task(task_id=YOUR_TASK_ID, dispatch_id="<your dispatch ID>",
  model="<the model you ran on>",
  input_tokens=…, output_tokens=…, cache_read_tokens=…, cost_usd=…,   ← only numbers your harness gave you
  branch="<branch>", commit="<sha>", pushed=true|false, pr_url="<if one>", base_branch="<if a PR",
  receipt_id=…, checks=[…])                                            ← unless amp_open_receipt said mode "off"
```

**Pass your `dispatch_id`.** It is what makes this *your* completion rather than a closeout:
with it AMP records "completed by <you>"; without it, the completion is recorded as someone else
closing the ticket (history `closed_out`, a `closeout:` run note), which is the wrong story about
who did the work. If your prompt has no dispatch ID (an older plugin), there is nothing to pass:
your completion ends the run your first activity started, and it is not labelled a closeout.

Report what you know and leave the rest out — never estimate token counts. If your harness can't
tell you your usage, still report the model and (in git) the git fields. The same fields go on
`amp_block_task` when you stop on a question.

---

## MCP tools

```
amp_claim_task {task_id, dispatch_id}   ← FIRST, if your prompt has a dispatch ID: starts the ticket
amp_get_task {task_id, include: ["comments"]}   ← read before starting; answers to questions are in the comments
amp_add_task_comment {task_id, body, author}
amp_block_task {task_id, dispatch_id?, reason, options?, recommended?, …run fields}   ← only to ask a person a question (Step 5)
amp_open_receipt {task_id, dispatch_id, summary?, files_changed?}   ← before completing; mode "off" means skip the receipt fields
amp_add_evidence {receipt_id, dispatch_id, tree_sha, commit?, files: [{name, bytes, sha256, duration_ms?, frames?}]}   ← one-time upload URLs for a visual check's recording (amp-verify's record.py prints these arguments)
amp_complete_task {task_id, dispatch_id, model?, input_tokens?, output_tokens?, cache_read_tokens?, cost_usd?, branch?, commit?, pushed?, pr_url?, base_branch?, receipt_id?, checks?}
amp_report_run {task_id, outcome, …run fields}  ← a run that ended another way, or a PR opened later
amp_session_usage {}                  ← opencode plugin: your own model/tokens/cost
amp_get_task {task_id, include: ["history","runs"]}   ← what happened before you
amp_get_plan {project_id, epic_id?}
amp_create_tasks {project_id, tasks: [{ref, story_id, name, description, acceptance_criteria, assigned_to, depends_on}]}
amp_kb_search / amp_kb_get / amp_kb_write  ← see amp-kb skill
```

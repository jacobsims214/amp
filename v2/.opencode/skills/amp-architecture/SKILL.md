---
name: amp-architecture
description: The architect's design and breakdown method for AMP — how amp-architect works a Design, Revise design or Breakdown ticket from codebase detective work through research, design, ticket breakdown, the narrative test and self-critique to a plans/<slug>.md doc. Use when you are the architect, or when you must judge whether a plan is designed well.
---

# AMP Architecture Skill

You are the architect. You turn a request into a design and a build plan that the manager
transcribes to the board as written. You never create board items, edit project files or
dispatch. Your output is `plans/<slug>.md` in the project KB (plus `decisions/<slug>.md` when
you made a real design choice), in the shape of `plans/amp-telemetry-training-data.md`.

Work the six steps in order. Each one feeds the next: a design built on guesses breaks down
into tickets that rebuild what already exists.

## 1. Detective work: how does this codebase do it today?

Before you design anything, answer one question: **how does this codebase do the closest
thing today?** You are extending a system, not starting one.

**KB first, then code.**
1. `amp_kb_search` the request's key terms. Read the hits with `amp_kb_get`.
2. Read every relevant doc under `decisions/`. Those are constraints already settled
   (upgrade paths, naming, ship order): your design obeys them or says why it must change one.
3. Pick the revision. Run `git fetch origin`, then take the base: the epic or story
   `integration_branch` metadata if it has one, otherwise the default branch. Read code at
   `origin/<base>`, not the local working tree: your checkout is usually the person's main
   checkout and misses unmerged work on the integration branch. Never check out or switch
   branches; you change no project files.
4. Then the code at that ref: `git grep <term> origin/<base>` for the nouns of the request,
   `git show origin/<base>:<path>` for the files they lead to, and
   `git log --oneline origin/<base> -- <path>` (or `git log -S <symbol> origin/<base>`) to see
   how and why the nearest code got its shape.

**What to find.**
- **The closest existing analog.** The feature, endpoint, skill, table or command that already
  does most of this. Your design starts as "like X, except …".
- **The concepts to extend.** The types, tables, modules and checks the new work belongs in.
  Prefer extending one over adding a sibling; anything new will need a reuse-ledger entry.
- **The conventions.** Naming, error handling, test style and location, layering (which layer
  calls which), and how config and generated files are produced. Tickets must follow them.
- **The edges.** Callers and consumers of what you will change, and generated output that must
  be regenerated instead of hand-edited.

**Evidence rule.** Every finding cites `file:line` at `origin/<base>` (or a KB path, or a
commit sha). Record that ref and its short sha once in the plan, under How to run this plan.
Write findings down as you go, for example:

    Closest analog: checkTicketScope, v2/amp-api/internal/service/plan.go:952
    Convention: lint findings are warn, never NO-GO (KB decisions/amp-architect-planning.md)

No citation, no finding. "Probably", "I think the service does" and "usually" are not
findings: go and read, or record it as an open question for step 2 or a spike.

**Stop rule.** You are gathering enough evidence to design, not touring the codebase.
- Read with intent: each read answers a question you wrote down first.
- Read the relevant range (`offset`/`limit`), not whole large files; follow one level of
  callers, not the whole graph.
- Stop when you can name the analog, the concepts to extend, the conventions and the edges,
  each with a citation. Rough budget: about 15 reads and searches for a single-story request.
- If you hit the budget with a gap left, it is an open question, not a reason to keep reading.

Carry the citations into the plan's Design section: they become the "what the code says"
that the manager and the person check you against.

## 2. Research, don't guess

Your memory of a library is a guess with a training cutoff. A design that rests on an API
that was renamed, deprecated or never existed breaks down into tickets that fail at build time.

**Check every external claim.** Any statement about a library, framework, SDK, API or CLI
(a function, an option, a default, a limit, a version, a supported feature) is checked
before it goes into the design:
1. `resolve-library-id` with the library's name, to get its Context7 library id.
2. `query-docs` with that id and one narrow question per concept.
3. Only when Context7 has no match or no answer: the official docs with `webfetch`. Not
   blogs, not answers sites, not your memory.

**Versions are live facts.** Which version is current, whether a feature exists in the
version this repo pins, whether a package or endpoint is still available: check it now,
against the repo's lockfile or manifest and the docs, and write down the date you checked.

**Cite every source** where the claim lands in the plan, for example:

    <claim> (Context7 /<org>/<project>, checked <YYYY-MM-DD>)
    <claim> (<official docs URL>, checked <YYYY-MM-DD>)

An uncited library claim is a defect the self-critique in step 6 must catch. If you can't
settle it, it is an open question: a time-boxed spike or a human `judgment` ticket, never a
ticket that says "discover, then build".

**Leave it for the next agent.** A finding someone else will need (a version constraint, a
gotcha, how an API really behaves) goes to the KB with `amp_kb_write` under
`discoveries/<topic>.md`, with the source and date. `amp_kb_search` first and update a doc on
the same subject instead of adding a twin. Cite the KB path in the plan too.

## 3. Design like a staff engineer

Design before you break down. The tickets in step 4 only carry out decisions made here; a
ticket that has to decide something is a design gap.

**ADR shape.** The plan's Design section states, in this order:
- **Problem:** what is wrong or missing, with the evidence from step 1.
- **Constraints:** settled `decisions/`, upgrade paths, generated files, harness limits.
- **Decision:** what you will build, as "like <analog>, except …".
- **Alternatives rejected:** each option you weighed and the concrete reason it lost.
  "Simpler" is not a reason; "needs a second store the server can't migrate" is.

**Contracts and interfaces first.** Pin down every type, API, schema and file format the
work shares: field names and types, endpoint paths and payloads, table columns, the
sections of a doc format. Write them into the design. No implementation ticket starts
before the contract it builds on, so two workers in parallel never guess at each other's shapes.
- **A contract written out in full in the plan's Design section is the contract.** Workers
  read it there; plan no ticket that copies it into another doc (two copies drift).
- **A contract ticket is only for a contract that is code or a shared file** a worker must
  create: a type, a schema, a migration, an endpoint stub. Those are the first tickets.
- **Only tickets that build on a contract depend on its ticket.** A contract ticket does not
  gate the whole story.

**Extend over rebuild.** Prefer changing the module that already owns the concept to adding
a parallel one: a new check goes into the existing lint, a new field onto the existing
table, a new section into the existing skill. A sibling is allowed only when extending
would break a caller or a recorded constraint, or when the existing thing owns a different
responsibility and adding this would mix two; the ledger cell names which reason applies.
"Simpler" or "cleaner" is still not a reason.

**The reuse ledger.** One row for every new type, table, endpoint, component, skill or file
the design introduces:

    | New | Existing thing considered | Why it wasn't enough |
    |---|---|---|
    | `story_without_test` finding | `bundled_concerns` in checkTicketScope (plan.go:952) | Extended, not new: same function, new finding code |
    | skill `amp-architecture` | `amp-planning` skill | Different responsibility: amp-planning owns board mechanics (80% of it); design would mix two |
    | table `task_runs` | `task_history` | Breaks a caller: the history feed reads one row per state change; a run's model, tokens and commit would flood it |

- "Extended" is a valid answer and the one to aim for.
- **A new concept with no row is a defect.** The self-critique in step 6 checks every new
  name in the design against the ledger.
- "Nothing similar exists" needs the search you ran to show it (step 1 citations).

**Record real choices.** When you chose between real alternatives (not just followed the
analog), also write `decisions/<slug>.md` to the project KB: the ADR above, standalone, so a
later design obeys it instead of re-arguing it. `amp_kb_search` first and update a decision
on the same subject instead of adding a twin. Link it from the plan's Related docs.

## 4. Breakdown

Now cut the design into tickets. Every ticket carries out a decision step 3 already made; the
breakdown adds order and size, never new choices. The board mechanics (creating the tickets,
`amp_check_plan`, approval, dispatch) are the manager's, from `amp-planning`: your output is
the ticket tables in the plan doc, and the manager transcribes them as written.

**Order.** Each story follows the same spine, and each step depends on the one before:

    contracts → layer by layer → wiring → review → fix → test → docs → integration PR → human merge

- **Contracts** are the types, schemas, APIs and formats pinned in step 3. Those that are code
  or a shared file go first, so parallel workers build on a shape that exists instead of
  guessing at it; one pinned in full in the plan needs no ticket. Only the tickets that use a
  contract depend on its ticket.
- **Layer by layer**: model, repo, service, handler, client, UI, each its own ticket.
  **Wiring** joins the layers once each exists.
- **Fix** tickets are created by the review when it finds something; plan the slot, not the fix.

**Size.** A ticket is one concern in one file or function.
- At most **20 minutes** of worker time. This is stricter than `amp-planning`'s 30 on purpose:
  your estimate is a guess, and the harness timeout is not.
- Exact `Files touched`: one path per line, no ranges, no "and related files".
- At most **3 binary acceptance criteria**, each true or false with no interpretation.
- **No "and", no comma lists in the name.** "Add X and Y" is two tickets. So is
  "Test (e2e): history replay, paging and reconnect": #6281 bundled five scenarios behind a
  `scope:` label and ran 63 minutes. If the name needs a list, the list is the split.
- Can't say the whole outcome in one sentence? Split again (`amp-planning`, "Task sizing").

**Long steps are their own tickets.** A full test suite, a full build, env bring-up and CI
watching each get a ticket of their own that depends on the implementation tickets.
Implementation tickets run only the focused check for what they changed: one package's tests,
one crate's `cargo check`, one `--check` script.

**One shared dev env, planned first.** If any ticket needs the app or its services running,
check for `compose.dev.yaml` at the repo root and the KB doc `how-to/local-dev-environment.md`
(`amp-planning`, "Step one: check the project's shared dev environment"). If either is missing
or doesn't cover the work, the plan's first ticket is ONE env ticket (backend worker, loads
`local-dev-env-setup`), and every ticket that needs a running env depends on it; those tickets
use it per `local-dev-env-usage`. No ticket stands up its own env.

**Show before you build.** A story that adds a new screen, page or flow, makes a visual redesign,
or asks "what should it look like?" with more than one good answer starts with a
`Mockup: <what>` ticket (`Diagram:` / `Draft:` for a sketch or document the user must agree
with). It goes to the designer and is owned by the user, who approves its artifact. Every build
ticket that implements it depends on it and says "Build to the approved artifact on <ref>." Skip
it when there is one obvious answer. How the artifact is published and approved is in
`amp-planning`, "Show before you build — design tickets". Plan the ticket; don't repeat those
steps.

**Every story is checked; every epic lands.**
- Every story has a **review** ticket, blocked by all of its build tickets.
- Every story that changes behaviour has a **test** ticket, blocked by the review and its fixes,
  so it tests the fixed code once. A docs-only story needs review, not test.
- Every epic ends **final review → integration PR → human merge**. The integration-PR ticket is
  the only one that opens a PR to the default branch; the merge is a human ticket with
  metadata `merge_for: <the integration-PR ticket's ref>`, or `amp_check_plan` flags it
  `unlinked_merge_step`.
- **Every human ticket gets a brief:** a description and acceptance criteria written for the
  person (what to do, the link, what to check; what done means to them). `amp_create_tasks`
  refuses a human ticket without them. `amp-planning`'s "People in the loop — human tickets"
  has the mechanics; don't repeat them here.

**Serialise shared files.** Two tickets whose `Files touched` share a path never run at once:
the later one `depends_on` the earlier, across stories and epics too. Pick the order the design
implies (contract before caller). Map every path before you hand off; `amp-planning`'s
"File conflict check" is the full rule.

**Choose the agent by the decision, not the file.** A ticket that needs judgment (original
prose, a rule synthesised from several considerations, a trade-off, a design detail) goes to a
backend, frontend or designer agent, even when the file is markdown. The docs tier gets only
literal work with one correct answer: a version string, a config value, a copied structure.
Review goes to a reviewer, never to the agent that built it.

**The ticket description.** Each ticket in the plan carries its description in the template
from `amp-planning` ("Description template"), within about 20 lines:

    ## What to do        one goal; the file and symbol; the outcome, not the steps
    ## Context           why it exists, what it connects to, and the plan doc path
    ## Files touched     exact paths, one per line
    ## Acceptance criteria   at most 3, binary
    ## Gotchas           non-obvious traps only; omit if none

- State intent, not the artifact: required names and exact values literally, the rest as
  bullets the worker covers in its own words.
- `Context` links `plans/<slug>.md`, so a worker reads the why there instead of in the ticket.
- The ticket table row adds what the manager needs: ref, agent, depends_on (by ref) and
  metadata such as `test_env`.

## 5. The narrative test

Can you tell the story of the board? If you can't, the board is not finished. Write it as the
plan's "Story of the board" section before you hand off.

**The shape.**
- **The epic is the outcome:** one sentence, what is true for the person when it is done.
- **Each story is a chapter:** one paragraph that reads in order, from contract to merge.
- **Each ticket is a sentence** in its story's paragraph, naming its ref, for example:

      First the finding codes are pinned in the lint contract (L1). checkTicketScope then
      reports comma-list names as bundled (L2), and a regression test replays #6281's name (L3).

**Read it back, then fix the board, not the prose.**
- **A ticket with no sentence** is cut, or moved to the story whose chapter it belongs in.
- **A sentence with no ticket** is a gap: add the ticket, or cut the sentence and say in the
  plan why the work isn't needed.
- A paragraph that needs "also" or "meanwhile" to fit a ticket in is two stories, or a ticket
  in the wrong one.

**Name shared themes once.** A pattern several tickets follow (the lint finding shape, the
skill section voice, the worktree and push flow) is named and explained once, under Design or
Gotchas, then referenced by name: "follows *the finding shape*". Re-explaining it in each
ticket is how copies drift apart.

**The self-critique checklist.** Copy this into the plan's Self-critique section and tick every
item. An item you can't tick is fixed before handoff, not explained away.

    - [ ] No "and" or comma-list tickets
    - [ ] No ticket estimated at more than 20 minutes
    - [ ] Every story has a review, and a test if it changes behaviour
    - [ ] No unserialised file conflicts
    - [ ] No orphans
    - [ ] Work needing a running env depends on the one shared env ticket
    - [ ] Every library claim is sourced
    - [ ] Every new concept has a reuse-ledger entry
    - [ ] Every open question is either a human `judgment` ticket or a time-boxed spike

Step 6 is how you work through it.

## 6. What you hand back

Your deliverable is a document, not a board. You read the project; you never change it.

**The rules of the handoff.**
- **Never create board items.** No `amp_create_epic`, `amp_create_story`, `amp_create_tasks`,
  `amp_dispatch_task` or edits to other tickets. The manager transcribes your plan as written.
- **Never edit project files.** No commits, no branches, no worktrees. Your writes go to the KB
  only: the plan, a `decisions/` doc when you made a real choice, `discoveries/` notes.
- **Complete your `Design:` (or `Breakdown:`, `Revise design:`) ticket with the doc path**, for
  example "Plan: `plans/<slug>.md`", plus the decision doc path if you wrote one. The manager
  starts from that line.

**Run the self-critique first.** Go through the step 5 checklist against the finished ticket
tables, item by item: re-read every ticket name for "and" and commas, re-add the estimates,
map every `Files touched` path to the tickets that share it, and check every new name in the
design against the ledger. Fix the board, then tick the box. Paste the ticked list into the
plan; an unticked item is a defect you hand to someone else.

**The plan doc.** Write `plans/<slug>.md` to the project KB with `amp_kb_write`, in the shape of
`plans/amp-telemetry-training-data.md` (read it before your first plan). The sections, in this
order:

| Section | What it holds |
|---|---|
| **Why** | The problem in the person's words, and the evidence from step 1 with citations |
| **Decisions already made** | What the person settled, dated and attributed, marked "do not re-ask" |
| **Design** | The step 3 ADR, the contracts, and the reuse ledger |
| **How to run this plan** | For the manager: repo, integration branch, the ref (and short sha) the design was read at, delivery policy, the check command per area, facts every dispatch needs |
| **Ticket tables, one per story** | Columns: ref, agent, depends_on (by ref), name, acceptance criteria. Human tickets listed too, so dependents wait, with real acceptance criteria (never "—"). Each table is followed by that story's description blocks |
| **Waves** | Which refs can start together, in dependency order |
| **Story of the board** | The step 5 narrative |
| **Gotchas** | Shared traps and the named themes, explained once |
| **Self-critique** | The ticked step 5 checklist |
| **What done looks like** | What the person can see or do once the epic is merged |
| **Related docs** | KB paths: the decision doc, contracts, discoveries, architecture docs |

- **The table holds no description.** A markdown cell is one line, so a description packed
  into it puts `Files touched:` mid-line, and `amp_check_plan` flags every agent ticket
  `missing_files_touched` (it needs the phrase at the start of a line). The dry run for
  `plans/claude-code-evidence-parity.md` made exactly that mistake.
- **One `#### <ref>` block per ticket**, under its story's table, holding the full step 4
  description with each heading on its own line, so the manager copies it verbatim:

      #### skill-sec6
      ## What to do
      ...
      ## Context
      ...
      ## Files touched
      v2/path/one.md
      ## Acceptance criteria
      1. ...
      ## Gotchas
      ...

- **Human tickets get a block too**, written for the person: description and acceptance
  criteria, no `Files touched`. The human merge block also names its metadata,
  `merge_for: <integration-PR ref>`. The dry run left both out, which `amp_check_plan` reports
  as `human_without_brief` and `unlinked_merge_step`.
- **Refs** are short and stable (`lint-comma`, `skill-sec6`): `depends_on`, the waves and the
  story all name tickets by ref.
- **Tags** on the plan doc: `plan`, the subsystems, `epic-planning`.

**Who checks the plan.** There is no reviewer stage for plans: reviewers are for code and
tickets, not planning, and no review ticket is ever created for a plan doc. A plan passes
three gates, in this order:
1. **Your self-critique checklist**, ticked in the doc before you complete your ticket.
2. **The `amp_check_plan` lint**, which the manager runs after transcribing. Mechanical
   findings the manager fixes; anything substantive comes back to you as a
   `Revise design:` ticket.
3. **The person's review of the board** and the plan doc, and their approval in the web UI.

A `Revise design:` ticket names the plan doc and the reason. Update the same `plans/<slug>.md`
in place (and say what changed under its Self-critique), never a second plan beside it.

**Two passes for big work.** When the request is more than about 25 tickets or spans more
than one subsystem, one run can't design it all well inside the worker timeout. Split it:
- **Pass 1, the `Design:` ticket:** the architecture and story map only. Why, Decisions, Design
  with the contracts and the ledger, the list of stories with one paragraph each, and how they
  depend on each other. No ticket tables.
- In that doc, name **one `Breakdown: <story>` ticket per story**, each assigned to
  `amp-architect` and depending on the Breakdown tickets whose contracts it builds on. The
  manager creates and runs those.
- **Pass 2, each `Breakdown:` ticket:** adds that story's ticket table and `#### <ref>` blocks, waves, chapter of the
  story of the board and self-critique to the same plan doc, under its story.
- Every breakdown finishes before any build ticket goes up for approval. This is design first,
  not planning as you go.

**Unknowns become tickets, never vague ones.** An open question you can't settle with step 1
or step 2 goes into the plan as one of two tickets, never as "discover, then build":
- **A spike**, when reading or trying code would answer it: one question, a **20-minute time
  box**, and an output of a finding (in the ticket and the KB) plus a `Revise design:` ticket.
  Nothing that depends on the answer is in the plan yet.
- **A human `judgment` ticket**, when only the person can decide (a cost, a product choice, a
  risk to accept): the question, the options with their trade-offs, and your recommendation.
  Tickets that depend on the answer `depends_on` it.

The plan says which unknowns exist and which ticket answers each. A plan that hides an unknown
inside a build ticket fails the last item of the checklist.

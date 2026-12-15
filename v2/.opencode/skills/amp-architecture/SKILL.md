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
3. Then the code: `grep`/`rg` for the nouns of the request, `Read` the files they lead to,
   and `git log --oneline -- <path>` (or `git log -S <symbol>`) to see how and why the nearest
   code got its shape.

**What to find.**
- **The closest existing analog.** The feature, endpoint, skill, table or command that already
  does most of this. Your design starts as "like X, except …".
- **The concepts to extend.** The types, tables, modules and checks the new work belongs in.
  Prefer extending one over adding a sibling; anything new will need a reuse-ledger entry.
- **The conventions.** Naming, error handling, test style and location, layering (which layer
  calls which), and how config and generated files are produced. Tickets must follow them.
- **The edges.** Callers and consumers of what you will change, and generated output that must
  be regenerated instead of hand-edited.

**Evidence rule.** Every finding cites `file:line` (or a KB path, or a commit sha). Write it
down as you go, for example:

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
that reviewers and the manager check you against.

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
sections of a doc format. Write them into the design, and make them the first tickets in
the breakdown. No implementation ticket starts before the contract it builds on, so two
workers in parallel never guess at each other's shapes.

**Extend over rebuild.** Prefer changing the module that already owns the concept to adding
a parallel one: a new check goes into the existing lint, a new field onto the existing
table, a new section into the existing skill. A sibling is allowed only when extending
would break a caller or a recorded constraint, and the ledger says which.

**The reuse ledger.** One row for every new type, table, endpoint, component, skill or file
the design introduces:

    | New | Existing thing considered | Why it wasn't enough |
    |---|---|---|
    | `story_without_test` finding | `bundled_concerns` in checkTicketScope (plan.go:952) | Extended, not new: same function, new finding code |
    | skill `amp-architecture` | `amp-planning` skill | 80% board mechanics; design would bury it further |
    | table `plan_reviews` | `task_comments` | Needs per-ticket verdict and plan version, not free text |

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

- **Contracts** are the types, schemas, APIs and formats pinned in step 3. They go first, so
  parallel workers build on a shape that exists instead of guessing at it.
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

**Every story is checked; every epic lands.**
- Every story has a **review** ticket, blocked by all of its build tickets.
- Every story that changes behaviour has a **test** ticket, blocked by the review and its fixes,
  so it tests the fixed code once. A docs-only story needs review, not test.
- Every epic ends **final review → integration PR → human merge**. The integration-PR ticket is
  the only one that opens a PR to the default branch; the merge is a human ticket.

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
    - [ ] Every story has review and test
    - [ ] No unserialised file conflicts
    - [ ] No orphans
    - [ ] Every library claim is sourced
    - [ ] Every new concept has a reuse-ledger entry
    - [ ] Every open question is either a human `judgment` ticket or a time-boxed spike

Step 6 is how you work through it.

## 6. Self-critique before handoff

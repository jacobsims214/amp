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

## 3. Design

## 4. Breakdown

## 5. The narrative test

## 6. Self-critique before handoff

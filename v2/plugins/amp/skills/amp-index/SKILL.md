---
name: amp-index
description: Skill index for AMP agents — load this first to understand what skills are available and when to use them
---

# AMP Skills

Load skills on demand using the **name** skill when you determine they are relevant.
Do not load skills you don't need. Skills cost context — use them purposefully.

---

## Agents (snapshot — always confirm against your live `Task` tool context)

These are the agents currently defined under `${CLAUDE_PLUGIN_ROOT}/agents/*.md`. This list is for onboarding
context only — when actually picking who to dispatch, read the live list from your own `task`
tool description, since the roster can change after this doc was last updated.

- **amp-manager** (primary) — plans work, builds the board via AMP MCP, dispatches specialist subagents; never edits project code, runs builds, or fetches the web itself
- **amp-architect** (subagent) — designs and breaks down work into a plan doc in the KB; read-only on project files; dispatched via a Design ticket
- **amp-worker-backend** (subagent) — Go, chi/pgx, Docker, Terraform/TFE, backend tests
- **amp-worker-frontend** (subagent) — React, TypeScript, Tailwind, frontend tests
- **amp-worker-docs** (subagent) — git commits/PRs, KB writes, markdown docs, config-only edits
- **amp-reviewer** (subagent) — wave checks and full code reviews, never original implementation
- **amp-researcher** (subagent) — read-only investigation, dispatched by the manager to answer a question
- **amp-kb-curator** (subagent) — prunes stale docs, merges duplicates, compacts annotations, reports KB health
- **amp-github-researcher** (subagent) — GitHub research via gh CLI, jq, fzf, delta, bat; searches repos/issues/PRs, checks CI
- **amp-github-reviewer** (subagent) — full in-depth review of one specific GitHub PR, posts line-level comments and an approve/request-changes decision

---

## Skills

**amp-init**
Use when there is no `.amp.json` in the current directory.
Covers: creating a new project, scanning the codebase, seeding the knowledge base.

**amp-planning**
Use when planning and dispatching work for an existing project.
Covers: the full planning protocol, task hierarchy, DAG dependencies, dispatch, and the approval gate: approval is per ticket, each person approves their own tickets in AMP's web UI (a lead may approve on someone's behalf; agents never approve), so after planning you tell them which of their tickets await approval, give them the `approve_url` and wait.

**amp-architecture**
Use when you are the architect working a Design, Breakdown or Revise design ticket.
Covers: detective work, research with Context7, design and reuse ledger, breakdown, narrative test, plan-doc format.

**amp-execution**
Use when executing an assigned task as a worker agent.
Covers: reading a ticket, logging progress, writing to the KB, completing a task. Does not cover reviewer protocol — see amp-review for that.

**amp-review**
Use when your task name contains "check", "review", or "Code Review:".
Covers: wave check vs full code review distinction, the fix-task template, rules for creating fix tasks instead of failing.

**amp-verify**
Use for every `visual` check on a verification receipt, when `amp_open_receipt` returns a mode other than "off".
Covers: writing a ticket's journeys (`.amp/journeys/<task_id>.json`), `record.py` (agent-browser drives each journey while recording, on head and optionally on the base revision), and uploading the video as receipt evidence. Screenshots and test logs are not a visual check.

**amp-agent-builder**
Use when the existing agent/skill roster doesn't fit a new domain, or an existing specialist is underperforming. Manager-only.
Covers: agent-file frontmatter shape, steps sizing, model-selection heuristic, registering new skills, the restart-required caveat.

**amp-kb**
Use when you need to search or write to the project knowledge base.
Covers: search strategy, create vs update rules, writing content that embeds well.

**amp-mcp**
Use when you need the exact tool names, arguments, or return shapes for AMP MCP calls.
Covers: full tool list by area, task scheduling (start_at), and key argument types.

**amp-day-report**
Use when the user wants to wrap up the day ("wrap up today", "end of day report"), wants a status update from someone's daily reports, or wants daily work synced to Jira/Odoo.
Covers: drafting with amp_day_report, writing the summary with the user, saving, reading others' reports and velocity, mapping report items to other trackers via metadata.

**amp-kb-curator**
Use for scheduled or requested KB maintenance — pruning stale docs, merging duplicates, compacting annotations. Manager-only dispatch.
Covers: health assessment via amp_kb_status, staleness threshold, dedup and compaction workflow.

**code-reviewer**
Use when reviewing Go, TypeScript/React, Dockerfile, or Terraform code changes.
Covers: tiered code review framework (Blocker/Significant/Suggestion/Skip), focused feedback on critical issues.

**docker-engineering**
Use when writing Dockerfiles, docker-compose configs, or troubleshooting container builds.
Covers: multi-stage builds, layer caching, security hardening, health checks, corporate CA certificate injection.

**git-workflow**
Use when making commits, naming branches, or opening pull requests.
Covers: conventional commit format, branch naming conventions, PR hygiene, rebase vs merge rules, force-push safety.

**go-engineer**
Use when writing or reviewing Go backend code.
Covers: Go 1.22+ patterns, error handling, pgx/v5, HTTP handlers, chi routing, concurrency, and testing.

**react-engineer**
Use when writing or reviewing React frontend code.
Covers: React 18+ with TypeScript and Vite patterns, Zustand state management, TanStack Query, Tailwind CSS, async UX patterns.

**testing-strategy**
Use when writing or reviewing tests in Go or React/TypeScript.
Covers: table-driven tests, testify assertions, interface mocking, RTL query priority, MSW v2 handlers, what not to test.

**tfe-manager**
Use when creating, configuring, or investigating Terraform Cloud/Enterprise workspaces.
Covers: workspace lifecycle, variable sets, run types, run investigation, VCS integration.

**github-research**
Use when researching GitHub repos, searching code/issues/PRs, cross-referencing data, or investigating CI/workflow status across repos. Covers: gh CLI search/view commands, jq/fzf/delta companion tools, gh api REST+GraphQL.

**github-pr-review**
Use when performing a full in-depth code review on a GitHub PR — fetching diffs, checking CI, posting line-level comments, approving or requesting changes. Covers: gh pr diff/view/checks/review commands, delta diff viewing, review state management.

**ui-ux-pro-max**
Use when a frontend task needs visual/UX design guidance — color, typography, layout, component patterns, stack-specific conventions.
Covers: searchable design-pattern database (colors, typography, icons, stacks, UX guidelines) via its own search script.

**aws-sso-auth**
Use when you need to authenticate with AWS via SSO (aws-sso CLI) and run AWS CLI commands against AWS accounts and services (EKS, S3, CloudWatch, etc.).
Covers: aws-sso exec authentication flow, credential management, common AWS CLI commands, EKS cluster token, troubleshooting auth issues.

**kubectl-eks**
Use when you need to interact with Kubernetes clusters (especially EKS) using kubectl — viewing pods, reading logs, exec into containers, restarting deployments, and troubleshooting.
Covers: context switching, pod management, log retrieval, exec into containers, rollout restart, EKS-specific commands with aws-sso wrapper, AvWare production cluster reference.

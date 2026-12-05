---
name: git-workflow
description: Use when making commits, naming branches, or opening pull requests — covers conventional commit format, branch prefixes, PR hygiene, and force-push safety rules.
userInvokable: true
---

# Git Workflow

## Commits

Format: `type(scope): description`

| Type | Use for |
|------|---------|
| `feat` | New feature |
| `fix` | Bug fix |
| `chore` | Maintenance, deps, config |
| `docs` | Documentation only |
| `refactor` | No behavior change |
| `test` | Adding or fixing tests |
| `perf` | Performance improvement |

| Rule | Do | Don't |
|------|-----|-------|
| Mood | Imperative: `add feature` | Past tense: `added feature` |
| Length | Under 72 chars subject line | Long run-on subject lines |
| Body | Explain WHY in the body | Repeat WHAT (code shows that) |
| Scope | `feat(api):`, `fix(ui):` | Omit scope on every commit |

## Branches

| Rule | Do | Don't |
|------|-----|-------|
| Prefix | `feat/`, `fix/`, `chore/`, `docs/` | Bare descriptive names |
| Slug | `feat/add-auth-middleware` | `feat/johns-work`, `feat/WIP` |
| Source | Branch from the workstream's integration branch (`origin/<integration branch>`, e.g. `dev/session-<date>`) | Branch from the default branch (`main`) or another ticket's branch |
| Characters | Lowercase, hyphens only | Spaces, uppercase, slashes in slug |

**Integration branch (the default).** Every workstream has one integration branch per repo it
touches, named in the epic's `integration_branch` metadata and its KB decision doc. An AMP ticket
works on its own branch (`amp-<id>`, in a worktree at `.worktrees/<id>`) based on the latest
`origin/<integration branch>`, not on the default branch. In amp-harness, `amp_run_ticket`
already made that worktree, from the manager's checkout: before your first edit, `git fetch`
and `git rebase origin/<integration branch>`, then check `git log --oneline
origin/<integration branch>..HEAD` lists nothing that isn't yours. Only when a workstream has
no integration branch (the user said so) do you work from the default branch.

## Pull Requests

- **One concern per PR** — if it needs a long explanation, split it
- Description must include: what changed, why, and how to test
- Link the related issue or ticket in the description
- Keep diff under ~400 lines where possible
- Title follows the same conventional commit format as commits

## Rules

| Do | Don't |
|----|-------|
| `--force-with-lease` if you must force push | `--force` on any branch |
| Rebase onto the integration branch, push fast-forward (or squash-merge your PR into it) | Merge commits on ticket branches or PRs |
| Delete branch after merge | Let stale branches accumulate |
| Rebase your branch onto `origin/<integration branch>` before landing | Merge the base into your branch |
| `git commit --amend` for local unpushed fixups | `--no-verify` to skip hooks |
| Fix what the hook rejects | Bypass hooks to work around failures |

## Rebase vs Merge

```bash
# Keep your branch up to date — rebase, don't merge
git fetch origin
git rebase origin/<integration branch>

# Never rebase shared/public branches
```

| Scenario | Use |
|----------|-----|
| Update your branch with its base | `git rebase origin/<integration branch>` |
| Land a ticket on a non-default branch (integration or feature branch) | **The agent merges it, no person needed:** rebase onto the latest base and push fast-forward (`git push origin HEAD:<integration branch>`; if rejected, fetch, rebase, retry), or squash-merge its PR into that branch. Complete with `branch`, `commit`, `base_branch=<integration branch>`, `pushed=true`, `merged=true` |
| Integration branch → default branch (`main`) | **A person merges it.** Exactly one PR per repo, opened only by the workstream's designated final ticket (detect the default branch; never rely on `gh`'s default base). The person reviews and merges it; the agent only opens it |
| Push to the default branch, merge a PR into it, or open a PR to it from any ticket but the final one | Never — no agent does this, and none reports that merge as done |
| Shared branch diverged | Coordinate with team — never force-push a shared branch |

## Commit Examples

```
feat(auth): add JWT refresh token endpoint
fix(api): return 404 when resource not found instead of 500
chore(deps): bump axios from 1.6.0 to 1.7.2
docs(readme): add local development setup instructions
refactor(db): extract query builder into separate package
test(handler): add table-driven tests for pagination logic
perf(cache): replace in-memory map with LRU eviction
```

Use scope when the change is clearly contained to one area. Omit scope for
cross-cutting changes: `chore: update all docker base images to alpine 3.20`.

---
name: local-dev-env-setup
description: Use on the ticket that builds or changes a project's SHARED local dev environment (compose.dev.yaml at the repo root plus the KB doc how-to/local-dev-environment.md). Covers the convention, designing it to be shared by parallel workers, building it, the setup-time smoke check, keeping it current, and the agent container's Docker limits. To use an existing env on an ordinary ticket, load local-dev-env-usage instead.
userInvokable: true
---

# Building a project's shared local dev environment

Every project gets **one** local dev environment, and all workers in the agent container share it.
Backing services (databases, queues, caches, other dependencies) run **once**. The app under test
usually runs **per worker** from that worker's own worktree and talks to the shared services.

This skill is for the ticket that **creates or changes** that environment. Workers who only use it
load `local-dev-env-usage`.

## 1. Convention: two artifacts, fixed paths

The environment is these two things. The manager finds an env by looking for both of them, so
use these exact paths:

| Artifact | Path | Holds |
|---|---|---|
| Compose file | `compose.dev.yaml` at the **repo root** | Every service of the dev env |
| Project KB doc | `how-to/local-dev-environment.md` | How to use it (see below) |

Don't add a second compose file for dev. Don't use `docker-compose.dev.yml`, and don't put it in a
subfolder. If the repo already has a `docker-compose.yml` for production or CI, leave it alone.
`compose.dev.yaml` may `include:` or `extends:` it.

The KB doc must list:
- **Services**: name, image or build context, and what each one is for
- **Ports and URLs**: every published port, the app URL(s), and health endpoints
- **Seed and login data**: the test users and passwords, API keys for local fakes, and what the seed creates
- **Commands**: start, stop, reset (wipe data and reseed), logs, and how a worker runs the app from its worktree
- **Env vars** the app needs to reach the shared services (DSNs, URLs), with their local values
- **Mode**: per-worker app or shared hot-reload app (section 2), and why

Write the KB doc with `amp_kb_write` and tags such as `how-to`, `local-dev`, `docker`, `compose`,
and the project name.

## 2. Design it to be shared by parallel workers

### Shared backing services

- Use one compose project name for every checkout. Set a top-level `name: <project>-dev` in
  `compose.dev.yaml`. Without it, compose takes the project name from the directory, so each
  worktree (`.worktrees/<id>`) would start its own copy of the stack.
- Run backing services from the **main checkout** (the repo root under `/workspace`), not from a
  worktree. A worktree gets removed when its ticket ends.
- Publish each backing service on **one fixed host port** (the service's default when it's free,
  e.g. 5432 for Postgres, 6379 for Redis) and record it in the KB doc. All workers connect to
  `localhost:<port>`.
- When workers need isolated data, give each its own database, schema, or key prefix
  (e.g. `app_<task_id>`) instead of its own container. Say how in the KB doc.

### The app under test: per-worker (default) or shared hot-reload

**Rule: run the app per worker unless it can't be.** Per-worker means each worker starts the app
from its own worktree (`go run`, `npm run dev`, and so on) against the shared services, so each
worker tests its own code.

Choose a **shared hot-reload service** only when the app can't run per worker. That happens when:
- the agent image lacks the toolchain the app needs and it must be built in a container, or
- the app can't take its port and backing-service addresses from env vars or flags, or
- it's too heavy to run several copies inside the 30Gi or memory budget.

Shared mode is one compose service that bind-mounts **one** checkout and hot-reloads it. Only one
worker's code is live at a time, so the manager must serialize tickets that test against it. Write
that limit in the KB doc.

In `compose.dev.yaml`, put the app service under `profiles: ["app"]`. Then
`docker compose -f compose.dev.yaml up -d` starts only the backing services by default, and shared
mode is opted into with `--profile app`.

### Avoiding port clashes

- Backing services use fixed ports from the KB doc, and no worker starts a second copy.
- Per-worker app instances **must not** use the app's default ports. Each worker derives two
  ports from its ticket ID, in ranges that never overlap:
  - API/backend: `API_PORT=$((20000 + TASK_ID % 10000))`
  - frontend dev server: `WEB_PORT=$((30000 + TASK_ID % 10000))`, e.g.
    `vite --port $WEB_PORT --strictPort`

  The frontend's API proxy target is the API port (`http://localhost:$API_PORT`). If a port is
  taken, the worker asks the OS for a free one instead. Document the formulas and the env vars or
  flags the app and the dev server read them from.
- Bind published ports to `127.0.0.1` (`"127.0.0.1:5432:5432"`). The dind sidecar shares the
  pod's network, so `localhost` in the agent container reaches them.

## 3. Building it

1. **Detect what exists.** Find the existing files:
   `git ls-files | grep -Ei '(^|/)(Dockerfile[^/]*|[^/]*compose[^/]*\.ya?ml|\.env\.example)$'`.
   Read them, along with the README and Makefile/Taskfile targets. Reuse the existing Dockerfiles
   and the image versions already pinned. Don't invent a parallel build.
2. **Check that Docker works.** Run `docker version`. If it fails, the agent pod is running without
   the dockerd sidecar (`docker.enabled` is off in the amp-agent chart). That isn't something a
   worker can fix, so block the ticket and ask for it.
3. **Write `compose.dev.yaml`** with these requirements (load `docker-engineering` for Dockerfile
   rules):
   - **Health checks** on every service (`pg_isready`, `redis-cli ping`, an HTTP `/health`), with
     `depends_on: { db: { condition: service_healthy } }` for dependants.
   - **Seed data** that is idempotent and comes from the repo: SQL files in
     `/docker-entrypoint-initdb.d`, or a one-shot `seed` service that runs migrations and then the
     seed and exits. Seed known test logins and record them in the KB doc.
   - **`user: "1000:1000"`** on any service that writes into the workspace (bind-mounted source,
     build output, generated files). The agent runs as uid 1000 and must be able to edit and
     delete what containers write.
   - **Bind mounts only under `/workspace`.** dockerd runs in the sidecar, and agent paths such as
     `/tmp` and `/home/agent` don't exist there. Relative paths (`./src:/app/src`) resolve against
     the compose file, so they are fine when the repo lives under `/workspace`.
   - **Named volumes for database data** (`volumes: { db-data: {} }`). Don't bind-mount DB data
     into the workspace, because of permissions and because it bloats the PVC.
   - **Pinned image tags** (`postgres:16.4-alpine`, not `latest`). Prefer small images.
4. **Write the KB doc** `how-to/local-dev-environment.md` with everything listed in section 1.
5. **Commit `compose.dev.yaml`** along with any seed or init files and Dockerfile changes.

## 4. Smoke check at setup time

Run this once, on the ticket that builds or changes the env, to prove the env comes up. The
day-to-day verification flow belongs to `local-dev-env-usage`.

```bash
docker compose -f compose.dev.yaml up -d --build --wait   # --wait blocks until healthchecks pass
docker compose -f compose.dev.yaml ps                     # every service running (healthy)
```

Then start the app the way the KB doc says (per worker, from your worktree, on your derived port)
and open it in the browser with the Playwright MCP tools:

1. `mcp__playwright__browser_navigate` to the app URL
2. `mcp__playwright__browser_snapshot` to confirm the page rendered (log in with the seeded user if
   there is a login)
3. `mcp__playwright__browser_take_screenshot` and attach the image to the ticket as evidence

Post the `ps` output and the screenshot on the ticket. If a service never turns healthy, read
`docker compose -f compose.dev.yaml logs <svc>` and fix it before completing the ticket.

## 5. Keeping it current

The env is only as good as its last update. **When a ticket changes any of these, it updates
`compose.dev.yaml` and `how-to/local-dev-environment.md` in the same ticket:**

- a dependency: a new service, a version bump, a new env var
- a schema: migrations, or seed data that no longer matches
- a port, URL, or login

Rerun the smoke check (section 4) after the change. If you notice drift that your ticket didn't
cause, annotate the KB doc with `amp_kb_annotate` and tell the manager instead of fixing it out of
scope.

## 6. Agent container limits

Docker in the agent pod is a privileged `docker:dind` sidecar. The socket is
`unix:///run/docker/docker.sock` and `/var/lib/docker` sits on a node-local `emptyDir`. Design for
these limits:

- **30Gi data cap** (`docker.dataSizeLimit`). Images, build cache, containers, and named volumes
  all count toward it, and going over evicts the pod. Keep images small, and check usage with
  `docker system df`.
- **Prune** what you don't need: `docker image prune -f` and `docker builder prune -f`. Don't run
  `docker volume prune` or `docker compose down -v` unless you mean to reset the shared database
  for everyone. Reset is a documented command, so use that.
- **Everything is lost on pod restart**: images, build cache, containers, and named volumes,
  including DB data. Make cold start fast and repeatable:
  - Use small, pinned base images and multi-stage builds with dependency layers before source
    layers.
  - Pull prebuilt images for backing services instead of building them.
  - Make the seed fully reproducible from the repo, so a fresh `up --wait` gets back to a usable
    state with no manual steps.
  - Measure the cold `up --build --wait` time and record it in the KB doc.

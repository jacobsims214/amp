---
name: local-dev-env-usage
description: For workers and reviewers who need to run or check their change against the project's shared local dev environment (compose.dev.yaml). Covers finding the env and checking it is up, running your worktree's app against the shared backing services without clashing with parallel workers, UI/UX checks with the Playwright MCP tools (mcp__playwright__*), backend integration tests and migrations, and hygiene and troubleshooting. It does not set the env up or change it.
userInvokable: true
---

# Using the shared local dev environment

Each project has **one** shared local dev env. The backing services (databases, queues, caches)
run once and every worker uses them. The app you are testing runs **per worker, from your own
worktree**, against those shared services. That is the default. A project can instead run one
shared hot-reload app service, and the KB doc says so when it does.

This skill is about *using* that env. Setting it up or changing it (new services, ports, volumes,
seeds) is the `local-dev-env-setup` skill's job, done on its own ticket. Never redesign the env
from a worker ticket.

## 1. Find the env and check it is up

1. Read the KB doc first: `amp_kb_get(project_id, path="how-to/local-dev-environment.md")`. It is
   the source of truth for:
   - which services exist and their ports
   - how the app connects to them (env vars, `.env.dev`)
   - the run mode: per-worker app (the default) or a shared hot-reload service
   - seed and reset commands
   - anything specific to the project

   Don't work from memory or from this skill where the doc says something else.
2. The compose file is always `compose.dev.yaml` at the repo root. Read it to check the service
   names and the fixed host ports. It sets a top-level `name: <project>-dev`, so every checkout
   and worktree addresses the **same** stack. Never pass `-p` with a different name, because that
   starts a second copy.
3. Check whether it is running:
   ```bash
   docker compose -f compose.dev.yaml ps
   ```
   - Services are `running` / `healthy`: use them.
   - Nothing is running: start the backing services **from the main checkout** (the repo root
     under `/workspace`, not your worktree, which is removed when your ticket ends):
     `docker compose -f compose.dev.yaml up -d --wait`. That starts only the backing services.
     The shared app service sits behind `profiles: ["app"]` and starts only with `--profile app`,
     so don't add that unless the KB doc says the project uses shared mode. Run `ps` again
     afterwards. Starting the env as written is fine. Editing it is not.
   - A pod restart wipes everything Docker holds: images, containers and named volumes,
     **including DB data**. A stack that is down or empty after a restart is normal. Bring it back
     with `up -d --wait` plus the KB doc's seed or reset command. The seed is reproducible from
     the repo by design, so don't hand-patch data.
   - A service is unhealthy or keeps restarting: check `docker compose -f compose.dev.yaml logs
     --tail 100 <service>`. Restart that one service only if you are sure nobody else depends on
     its current state. Otherwise comment on your ticket and ask.
4. If something is missing, stop and ask with `amp_block_task`. That covers: no KB doc, no
   `compose.dev.yaml`, a doc that contradicts the compose file, or a service your change needs
   that isn't there. Phrase it as a question, e.g. "No compose.dev.yaml in the repo; set up the
   local dev env first (local-dev-env-setup ticket), or test against X?". Don't build your own
   env to work around it.

   **Reviewers (wave checks, code reviews) don't block.** Record the affected checks as
   `cant_tell` with the reason, say so in the review for the manager, and complete. Blocking with
   a question is for workers only.

## 2. Run your change against it

Follow the run mode in the KB doc.

**Per-worker app (default).** Run the app process from **your worktree** on the host (or agent
container), pointed at the shared services through the connection settings the KB doc lists.
Then:
- **Use your ticket's ports, never the app's defaults.** Parallel workers each run their own app,
  so the default ports (3000, 5173, 8080) clash. Each ticket gets two ports, in ranges that never
  overlap:
  - API/backend: `API_PORT=$((20000 + TASK_ID % 10000))`
  - frontend dev server: `WEB_PORT=$((30000 + TASK_ID % 10000))`, e.g.
    `vite --port $WEB_PORT --strictPort`

  The frontend's API proxy target is the API port (`http://localhost:$API_PORT`). Pass each port
  through the env var or flag the KB doc names. Check a port before you use it (the image has no
  `lsof` or `ss`; this uses bash): `(: </dev/tcp/127.0.0.1/$API_PORT) 2>/dev/null && echo taken`. If it is
  taken, ask the OS for a free port instead. Note the ports in your ticket comment.
- **Backing services are on fixed ports** (`localhost:<port>` from the KB doc). Connect to them.
  Never start a second copy.
- **Run long processes in the background with a bound.** Use `run_in_background`, or `nohup
  ... &` with the PID recorded, and wait for readiness with a time limit, never an unbounded wait:
  ```bash
  timeout 60 sh -c 'until curl -fsS http://localhost:<p>/healthz >/dev/null; do sleep 1; done'
  ```
- **Isolate your data** where the KB doc offers a way: a per-worker database or schema, a key
  prefix, or a queue name suffixed with your ticket ID.
- **Stop your app process when you are done.** Never stop the shared services.

**Shared hot-reload service.** If the doc says the app is one shared compose service, don't run
your own copy. It is the service under `profiles: ["app"]`, started with
`docker compose -f compose.dev.yaml --profile app up -d --wait`. It bind-mounts **one** checkout,
so only one worker's code is live at a time. The manager serializes tickets that test against it.
Follow the doc on how to point it at your change, and don't assume you have it to yourself.

Inside an agent container, dockerd runs as a sidecar in the same pod. Published compose ports are
reachable at `localhost:<port>` from the agent. Bind mounts work only for paths under
`/workspace`, not `/tmp` or `/home/agent`.

## 3. UI/UX verification with Playwright MCP (`mcp__playwright__*`)

The agent image ships `@playwright/mcp` 0.0.86 (Playwright `1.66.0-alpha-2026-11-18`, Chromium
1255). The harness starts it with `--headless --browser chromium --no-sandbox --isolated
--output-dir /tmp/playwright-mcp`. `--isolated` gives each session an in-memory profile, so
parallel workers don't share cookies or logins. See KB `architecture/agent-image-playwright-mcp.md`.

These are the core tools you need. They are always on, and the names are exact:

| Tool | Use |
| --- | --- |
| `browser_navigate` (`url`) | Open `http://localhost:<your port>/...` |
| `browser_snapshot` | Accessibility tree with element refs. **Use it by default** to read the page, find elements and check text and structure. It is cheap and exact. |
| `browser_take_screenshot` (`fullPage`, `filename`, `target`) | Pixels. Use it for layout, spacing, colour, overflow and anything visual a snapshot can't show, and for evidence. |
| `browser_resize` (`width`, `height`) | Switch the viewport |
| `browser_click`, `browser_type` (`target`, `text`, `submit`), `browser_fill_form` (`fields`), `browser_select_option`, `browser_press_key`, `browser_hover` | Interact. `target` is a ref from the latest snapshot. |
| `browser_wait_for` (`text`, `textGone`, `time` ≤ 30 s) | Wait for a result with a bound. Never sleep blindly. |
| `browser_console_messages` (`level`, `all`) | JS errors and warnings. Use `level: "error"`. |
| `browser_network_requests` (`filter`, `static`) then `browser_network_request` | Failed or unexpected API calls (4xx/5xx), with request details |
| `browser_navigate_back`, `browser_tabs`, `browser_handle_dialog`, `browser_file_upload`, `browser_evaluate` | Other flow steps |

Recording, tracing and video (`browser_start_video`, `browser_start_tracing`, ...) and the
`browser_verify_*` assertions need extra `--caps`. Don't count on them being there.

**The check loop** for each page or flow your ticket touches:
1. `browser_navigate` to the page, then `browser_snapshot`. Check that the content and controls
   your change adds are there, with sensible names and roles.
2. **Desktop:** `browser_resize` to 1440x900, then `browser_take_screenshot`, with `fullPage:
   true` if the page is long.
3. **Mobile:** `browser_resize` to 390x844, then snapshot and screenshot again. Look for
   horizontal overflow, clipped text, overlapping controls and unreachable menus.
4. **Interact** through the real flow. Fill forms (`browser_fill_form` / `browser_type`), submit,
   and `browser_wait_for` the success text. Also try the error path: empty required fields and
   invalid input.
5. **Errors:** `browser_console_messages` with `level: "error"` and `browser_network_requests`
   after each step. An uncaught error or a 4xx/5xx your change caused means the check fails.
   Note pre-existing noise in your comment but don't fix it outside your scope.

**Evidence.** Screenshots go on the ticket, never only on disk, and never in a commit.
- If you leave `filename` out, screenshots land in `/tmp/playwright-mcp`, outside your worktree.
- An explicit relative `filename` resolves against the workspace root, so it could end up in
  `git status`. Use an absolute `/tmp/...` path instead.
- Publish screenshots as the self-contained HTML artifact described in `amp-execution`, using
  `amp-design-tools` for the commands.
- A receipt's `visual` check passes only with a recording. That comes from the `amp-verify` skill
  (record.py, then `amp_add_evidence`), not from Playwright MCP screenshots. If that tool isn't
  available, say what you checked and record the visual check as `cant_tell`.

**When to write an `@playwright/test` script instead.** Use one for repeatable regression tests
that belong in the repo, many viewports or data sets, or anything CI should run. The baked
browsers work only with Playwright exactly `1.66.0-alpha-2026-11-18`, because
`PLAYWRIGHT_BROWSERS_PATH=/ms-playwright` holds only that revision. With any other
`@playwright/test` version, Playwright tries to download a browser, and the agent pod can't. In
that case, use the MCP tools for the check, or run the project's tests where they normally run,
and say so on the ticket. Don't change the project's Playwright version just to make the
container work.

## 4. Backend: integration tests, migrations, data

- **Integration tests** run against the compose services, using the connection settings in the KB
  doc. Prefer the project's own test command (e.g. `make test-integration`, or `go test -tags
  integration ./...`) with those env vars. Give long runs a `timeout`.
- **Use a database of your own when you can.** Create one named the way the KB doc says (e.g. `app_<task_id>`), or a schema, point
  your tests and app at it, and drop it when you are done. This is the safe way to test
  migrations, destructive fixtures and truncating tests while other workers share the server.
- **Migrations.** Apply new migrations to *your* database first. Don't run them against the shared
  default database unless the KB doc says that's how the project works. If you must, make sure
  the migration is additive. A half-applied or down-migrated shared schema breaks every other
  worker. Test the down migration on your own database only.
- **Resetting data.** Use the KB doc's reset or seed commands, scoped to your own database, schema
  or prefix. Never `TRUNCATE`, `DROP` or `FLUSHALL` shared data, and never restart a service just
  to clear it.
- **Queues and caches.** Use your own queue, topic or key prefix, and clean up only those.

## 5. Hygiene and troubleshooting

**Hygiene**
- **Never `docker compose down -v`** (or `docker volume rm` / `docker system prune --volumes`) on
  the shared env. It deletes everyone's data. Don't `down` it at all. Other workers are using it.
- Clean up **only what you started**: your app process (by PID), your database, schema or keys,
  your one-off containers (`docker run --rm`), and your `/tmp` files.
- Leave the env as you found it. If you had to start it, leave it running and say so in your
  ticket comment.
- Containers that write into bind-mounted workspace paths should run as `--user 1000:1000`.
  Otherwise they leave root-owned files nobody can delete.
- Label any container you start beyond the shared env with `amp.ticket=<id>`
  (`docker run --label amp.ticket=<id> ...`). amp-planning's teardown check filters on that label.

**Troubleshooting**

| Symptom | What to do |
| --- | --- |
| `permission denied` on a bind-mounted path, or root-owned files in the worktree | The container ran as root. Rerun with `--user 1000:1000` (or `user:` in compose, through the setup ticket). In an agent container, mount only `/workspace/...` paths. `/tmp` and the home directory don't exist inside dockerd. |
| `Cannot connect to the Docker daemon` / `docker.sock` not found | Check `echo $DOCKER_HOST` (agent pods: `unix:///run/docker/docker.sock`) and `docker version`. If there's no daemon (the pod has `docker.enabled=false`) you can't use the env from here. Block with a question (reviewers: `cant_tell` and complete, see §1 step 4); don't try to start dockerd yourself. |
| Port already allocated / `EADDRINUSE` | Another worker holds it. Pick another port for your app (section 2). Never kill a process you didn't start. |
| Chromium crashes, `Target closed`, or the page renders blank | Usually memory. Close tabs (`browser_close`), avoid huge `fullPage` screenshots, then retry once. Check `free -m` / `dmesg` for OOM. If it keeps crashing, comment with the error and fall back to snapshots or API checks. |
| `browser_navigate` can't connect | The app isn't listening on that port, or it's bound to a different interface. Check with `curl -fsS localhost:<p>` first. |
| `No space left on device` / disk pressure | `docker system df`. Remove only your own images and containers, and `docker builder prune` for build cache. Never prune volumes. In agent pods `/var/lib/docker` is capped (30Gi by default), and passing it evicts the whole pod. |
| Stack gone, or the DB empty after the pod restarted | Expected, because a restart wipes images, containers and named volumes. From the main checkout: `docker compose -f compose.dev.yaml up -d --wait`, then the KB doc's seed or reset command. |
| Shared service unhealthy and the cause isn't yours | Don't recreate it. Comment with the logs and ask (`amp_block_task`) if it blocks your ticket (reviewers: `cant_tell` and complete, see §1 step 4). |

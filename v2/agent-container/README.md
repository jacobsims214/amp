# AMP agent container

An image that runs `amp-harness serve`: the always-online AMP agent. It has no terminal. You talk
to it from AMP's **Sessions** page in a browser, as you would to a laptop chat you put on remote
control, and it keeps running (and keeps its session) across restarts.

| File | What it is |
|------|------------|
| [`Dockerfile`](Dockerfile) | The image: amp-harness built from this repo, on Ubuntu 24.04, with git, gh, Node 22, Go, Python. `linux/amd64` and `linux/arm64`. |
| [`entrypoint.sh`](entrypoint.sh) | Configures the daemon from environment variables only, then execs it. Its header is the reference for every variable (copied [below](#environment-variables)). |
| [`docker-compose.example.yml`](docker-compose.example.yml), [`.env.example`](.env.example), [`secrets/`](secrets/README.md) | A compose setup with secrets as files and persistent volumes. |
| [`openshell/`](openshell/run.sh) | Running the same image as an NVIDIA OpenShell sandbox (`run.sh`, `policy.yaml`, `providers/`). |
| [`../../.github/workflows/agent-container.yml`](../../.github/workflows/agent-container.yml) | CI: builds both platforms and pushes `ghcr.io/<owner>/amp/agent`. |

The daemon itself (log format, signals, health file, restart behaviour) is documented in
[`v2/harness/README.md`, "Daemon: `amp-harness serve`"](../harness/README.md#daemon-amp-harness-serve-6259-6280-6282-6284).

## Quick start

You need: an AMP whose org has remote control turned on, a project in it, a model key (OpenRouter
or Anthropic), and Docker.

1. **Create an agent token in AMP.** Settings › Remote control › **Agent tokens**
   (`/settings/remote-control/agent-tokens`) › Create. Give it a name and an expiry (90 days by
   default). The secret (`aat_...`) is shown once: copy it now.

2. **Put the secrets in files**, not in environment variables (see [why](#why-secrets-go-in-as-files)):

   ```sh
   cd v2/agent-container
   cp .env.example .env                                # no secrets in this file
   umask 077
   printf %s 'aat_...'   > secrets/amp_agent_token
   printf %s 'sk-or-...' > secrets/openrouter_api_key
   ```

   On Linux the files must be readable by uid 1000 (`sudo chown 1000:1000 secrets/*`);
   [`secrets/README.md`](secrets/README.md) explains.

3. **Point it at your AMP.** The example compose file is set up for the shared *local* test env
   (see [Local-dev mode](#local-dev-mode)). For a real AMP over https, edit it:
   - in `.env`: `AMP_URL=https://amp.example.com`, `AMP_PROJECT_ID=<your project id>`,
     `AMP_HARNESS_REMOTE_INSECURE_LOOPBACK=0`; to use a published image instead of building,
     `AMP_AGENT_IMAGE=ghcr.io/<owner>/amp/agent:sha-<7>` ([tags](#published-images));
   - in `docker-compose.example.yml`: delete the `amp-fwd` service and the agent's
     `network_mode:` and `depends_on:` lines.

4. **Start it.**

   ```sh
   docker compose -f docker-compose.example.yml up -d      # add `build` first if you didn't set an image
   docker compose -f docker-compose.example.yml logs -f agent
   ```

   The `amp-agent:` lines on stderr are the entrypoint (what it configured, and any problem by
   variable name). The JSON lines on stdout are the daemon. Within a minute `docker ps` shows the
   container `healthy`.

5. **Open AMP › Sessions.** The agent is listed under its label (`AMP_HARNESS_LABEL`, default
   `agent-container`). Open it.

6. **Approve this browser.** The daemon has no keyboard to show a pairing link, so the first time
   a browser opens its session it shows a *waiting for approval* screen with a device key. An
   approval card appears on **My work** and on **Sessions**: approve it if the key matches the one
   on the waiting screen. Approving needs a recent AMP sign-in (under 12 hours by default); if AMP
   says so, sign in again and approve.

7. **Talk to it.** The session opens by itself once the device is approved. Type as you would in
   the harness chat. The agent is the **AMP manager**: it does not edit files or run builds
   itself. Ask it for work and it plans tickets on the board; you approve them in AMP (**My
   work** › Approve); it then dispatches a worker per ticket that does the editing in
   `/workspace`, and reports back. Asking it to "edit X and commit" directly gets a tool-policy
   refusal ("Denied by the amp-manager tool policy"): that is expected, not a fault. See
   [What the agent can do](#what-the-agent-can-do). Stopping and restarting the container keeps
   the same session and history ("The agent restarted.").

Without compose, the same thing with `docker run`:

```sh
docker run -d --name amp-agent --stop-timeout 30 \
  -e AMP_HARNESS_STOP_TIMEOUT=25 \
  -e AMP_URL=https://amp.example.com -e AMP_PROJECT_ID=2 \
  -v "$PWD/secrets/amp_agent_token:/run/secrets/amp_agent_token:ro" \
  -e AMP_AGENT_TOKEN_FILE=/run/secrets/amp_agent_token \
  -v "$PWD/secrets/openrouter_api_key:/run/secrets/openrouter_api_key:ro" \
  -e OPENROUTER_API_KEY_FILE=/run/secrets/openrouter_api_key \
  -e GIT_REPO_URL=https://github.com/org/repo.git \
  -v "$PWD/secrets/gh_token:/run/secrets/gh_token:ro" -e GH_TOKEN_FILE=/run/secrets/gh_token \
  -v amp-agent-state:/data/state -v amp-agent-work:/workspace \
  ghcr.io/<owner>/amp/agent:sha-<7>
```

## What the agent can do

By default the container serves the `manager` role, the same manager as `amp-harness` with no
subcommand on a laptop. Its tool policy (`v2/harness/assets/agents/amp-manager.md`) denies `edit`
and `bash`, apart from read-only commands (`git status/diff/log/show`, `ls`, `cat`, `grep`, ...),
and the harness never asks for an exception: a denied call comes back to the model as an error.
So the work happens the AMP way:

1. **Ask it for the work** in the session ("fix the login redirect", "write up the release notes").
2. **It plans tickets** on the project's board (epics, stories, tickets with dependencies) and
   sends you the approval link. "yes" or "go" in the chat approves nothing.
3. **You approve the tickets in AMP** (**My work** › Approve, on each ticket that is yours; a
   project lead may approve on someone's behalf). A project with `require_plan_approval: false`
   skips this step.
4. **It dispatches a worker per approved ticket** (`amp_run_ticket`): a specialist (backend,
   frontend, docs, reviewer, ...) with its own model and a tool policy that can edit and run
   commands. Where it works is `[workers] isolation` (`AMP_HARNESS_WORKER_ISOLATION`, default
   `auto`): in a git workspace (`GIT_REPO_URL` cloned) a worktree `/workspace/.worktrees/<ticket>`
   on branch `amp-<ticket>`; without git a folder `/workspace/amp-work/<ticket>/`; with `shared`,
   `/workspace` itself, editing workers taking turns. Workers run in the background, up to
   `AMP_HARNESS_MAX_WORKERS` (default 4) at once.
5. **It reports back** in the session when each worker ends: the outcome, and where the work is
   (branch, commit). The worker's run, tokens and commit are also recorded on its ticket.

Details: [`v2/harness/README.md`, "Dispatching workers"](../harness/README.md#dispatching-workers-m2-5).

**Running one worker role directly: `AMP_HARNESS_ROLE`.** It is passed to `serve --role`, e.g.
`AMP_HARNESS_ROLE=worker-backend` (`amp-worker-backend` works too). The session is then that role
itself, with its tool policy: it edits and runs commands in `/workspace` when you ask, with no
tickets and no approval step. The trade-off: a worker role is not a primary role, so it gets no
`amp_run_ticket`, plans nothing on the board, can't run work in parallel or in separate worktrees,
and nothing is approved or recorded on a ticket unless you point it at one. Use it for a sandbox
you drive by hand; keep the default `manager` for work that should go through AMP.

**Models.** Without model settings, each role runs on the shipped roster's model for it
(OpenRouter's, with `OPENROUTER_API_KEY`; the `anthropic` profile when `ANTHROPIC_API_KEY` is the
only key, or with `AMP_HARNESS_PROFILE=anthropic`). Then:

- `AMP_HARNESS_MODEL=provider/model` puts every role, manager and workers alike, on that one model
  (`[models] profile = "inherit"` in the generated config).
- For a model per role, give `[roles.<role>]` tables in `AMP_HARNESS_CONFIG_TOML`, e.g.

  ```sh
  AMP_HARNESS_CONFIG_TOML='[roles.manager]
  model = "anthropic/claude-opus-5-5"
  [roles.worker-backend]
  model = "anthropic/claude-sonnet-5-5"'
  ```

  Roles you don't name keep their model (or `AMP_HARNESS_MODEL`'s, which these override). A
  `[models]` table there can't be combined with `AMP_HARNESS_MODEL`; the entrypoint fails the start
  if both are set. Role names and how a role's model resolves:
  [`v2/harness/README.md`, "Providers and models"](../harness/README.md#providers-and-models-m2-3).

## Why secrets go in as files

A value passed with `docker run -e`, compose `environment:` or `.env` is in the environment of
PID 1 (tini) for the container's whole life, and `/proc/1/environ` is readable by every process of
the agent user, **including the agent's own bash tool calls**. So pass every secret as a mounted
file and give its path in a `*_FILE` variable:

| Secret | File variable | How it is used |
|--------|---------------|----------------|
| Agent token | `AMP_AGENT_TOKEN_FILE` | The entrypoint reads it into an unexported variable and exports it only for the final `exec`, so only amp-harness gets it (not git, jq or the clone), which reads it once and removes it from its environment. On Linux amp-harness also marks itself non-dumpable, so other processes without `CAP_SYS_PTRACE` can't read its `/proc/<pid>/environ`, and (glibc, which this image uses) blanks every value in its original environment block in place, so its `/proc/<pid>/environ` shows only `NAME=` entries even to root with `CAP_SYS_PTRACE`. |
| Model keys | `OPENROUTER_API_KEY_FILE`, `ANTHROPIC_API_KEY_FILE` | Same as the agent token. |
| Git token | `GIT_TOKEN_FILE` or `GH_TOKEN_FILE` | Never read into any environment: git's credential helper reads the file at each git call. `gh` gets it from the image's `gh` wrapper (`/usr/local/bin/gh`), which reads the file into that one gh process. |

The plain forms (`AMP_AGENT_TOKEN`, `OPENROUTER_API_KEY`, `ANTHROPIC_API_KEY`, `GIT_TOKEN`,
`GH_TOKEN`) still work. When a secret comes from the environment, the entrypoint logs a note
naming it (never its value): `note: AMP_AGENT_TOKEN came from the container environment, where
processes in the container can read it (/proc/1/environ); mount it as a file ...`. Treat that note
as a warning. OpenShell placeholders (`openshell:resolve:env:...`, `aat_OPENSHELL-RESOLVE-ENV-...`)
are not secrets and get no note.

What a file does *not* do: the agent runs as the same user that can read the mounted file. The
file form keeps the secret out of every process environment (where anything that dumps or logs an
environment picks it up); it does not hide it from a determined agent. For the git token that is
intended (the agent is meant to push); for the AMP token and model keys, the stronger boundary is
[OpenShell mode](#openshell-mode), where the sandbox only ever holds placeholders.

What amp-harness does on Linux (none of it applies to tini's `/proc/1/environ`, so a secret passed
as a plain environment variable stays readable there whatever amp-harness does; use `*_FILE`):

| Layer | Effect | Limit |
|-------|--------|-------|
| Non-dumpable (`prctl(PR_SET_DUMPABLE, 0)` at start) | Other processes, including the agent's own bash calls (same user), can't read amp-harness's `/proc/<pid>/environ`, `mem` or `fd`. | A process with `CAP_SYS_PTRACE` still can. Skipped with `AMP_HARNESS_DUMPABLE=1` ([OpenShell mode](#openshell-mode) only). |
| Environment block scrubbed in place (glibc) | `/proc/<pid>/environ` is read live from the process's original environment strings. amp-harness zeroes every value there and keeps its environment in heap copies, so even root with `CAP_SYS_PTRACE` sees only `NAME=` entries: no agent token, `AMP_TOKEN` or model key. | Not done on musl or non-Linux systems. |
| Redaction | The daemon's log and the remote link redact every known secret and anything shaped like an agent token. | Covers output only. |

Residual risk (accepted, see protocol.md 8.4.3): the agent token and model keys still live in
amp-harness's memory, which a process with `CAP_SYS_PTRACE` can read. So don't add `SYS_PTRACE` or
`--privileged` to this container (Docker drops `CAP_SYS_PTRACE` by default), and don't share its
PID namespace with a privileged container (`--pid=container:...`).

## Environment variables

This is the table from the header of [`entrypoint.sh`](entrypoint.sh), which is the source of
truth. A missing or invalid required value fails the start with every problem listed by name, exit
64 (a restart won't fix it).

| Variable                 | Req. | What it does |
|--------------------------|------|--------------|
| AMP_AGENT_TOKEN_FILE     | yes§ | Path to a mounted file holding the agent token (Docker/Kubernetes secret). Preferred: see "Secrets" below. |
| AMP_AGENT_TOKEN          | yes§ | The agent token (`aat_...`) made in AMP for this agent. Checked for the prefix here, never printed or written anywhere; amp-harness reads it once at start and removes it from its environment (bash and MCP servers never get it). |
| AMP_MCP_URL              | yes* | AMP's MCP endpoint, e.g. `https://amp.example.com/mcp`. |
| AMP_URL                  | yes* | Alternative to AMP_MCP_URL: AMP's origin (`https://amp.example.com`); `/mcp` is appended unless it already ends with it. AMP_MCP_URL wins when both are set. |
| AMP_PROJECT_ID           | yes† | The AMP project this agent works in (positive integer). Written to `<workspace>/.amp.json`, the only place amp-harness reads a project from. If that file already exists it must name the same project. |
| (`.amp.json`)            | yes† | Instead of AMP_PROJECT_ID: an `.amp.json` already in the workspace (from the cloned repo, or a mounted workspace). |
| OPENROUTER_API_KEY       | yes‡ | Model key for the default roster (OpenRouter). OPENROUTER_API_KEY_FILE reads it from a file. |
| ANTHROPIC_API_KEY        | yes‡ | (ANTHROPIC_API_KEY_FILE reads it from a file.) Model key for Anthropic. When it is the only key and AMP_HARNESS_PROFILE is unset, the `anthropic` profile is selected. |
| (config.toml)            | yes‡ | Instead of a key above: a config that names its own providers, via AMP_HARNESS_CONFIG_TOML or a mounted `$XDG_CONFIG_HOME/amp-harness/config.toml` (its keys in the variables it names). amp-harness then checks the keys itself at start. |
| AMP_WORKSPACE            | no   | The agent's working directory, serve's `--cwd` (default `/workspace`, a volume). |
| GIT_REPO_URL             | no   | Repo cloned into the workspace on first start (skipped when the workspace already has `.git`, e.g. after a restart). The workspace must otherwise be empty. Must not contain credentials: use GIT_TOKEN_FILE/GH_TOKEN_FILE (or GIT_TOKEN/GH_TOKEN). |
| GIT_REF                  | no   | Branch or tag to clone (default: the remote's default branch). |
| GIT_CLONE_TIMEOUT        | no   | Seconds the clone may take (default 600). |
| GIT_TOKEN_FILE           | no   | Path to a mounted file holding the HTTPS token for git. Preferred over GIT_TOKEN: the git credential helper reads the file at each git call, so the token is never in any process environment or copied anywhere. See "Git credentials" below. |
| GIT_TOKEN                | no   | HTTPS token for git, from the environment (readable in /proc/1/environ). The credential helper reads it at each git call (nothing stored on disk). |
| GH_TOKEN_FILE            | no   | Path to a mounted file holding a GitHub token: the git credential when neither GIT_TOKEN_FILE nor GIT_TOKEN is set (read at each git call, like GIT_TOKEN_FILE). `gh` uses it too: the image's `gh` wrapper reads it for each gh call. |
| GH_TOKEN                 | no   | GitHub token for `gh`; also the git credential when no GIT_TOKEN[_FILE] is set. From the environment (readable in /proc/1/environ). |
| GIT_USERNAME             | no   | Username sent with the token (default `x-access-token`, which GitHub accepts; GitLab wants `oauth2`). |
| GIT_USER_NAME            | no   | `git config --global user.name` for the agent's commits. |
| GIT_USER_EMAIL           | no   | `git config --global user.email`. |
| AMP_HARNESS_MODEL        | no   | One `provider/model` for every role (`[models] profile = "inherit"`). |
| AMP_HARNESS_ROLE         | no   | The role serve runs (`--role`, default manager). |
| AMP_HARNESS_CONFIG_TOML  | no   | Extra config.toml content (providers, roles, ...), appended to the generated file. Must not repeat a table the entrypoint writes (`[server]`; `[models]` with AMP_HARNESS_MODEL). Holds no keys: keys stay in variables. |
| (Context7)               | no   | The generated config.toml gets `[mcp.context7]` (`type = "http"`, `url = "https://mcp.context7.com/mcp"`, `roles = ["*"]`) unless AMP_HARNESS_CONFIG_TOML declares `mcp.context7` itself (a `[mcp.context7]` table, `context7 = { ... }` under `[mcp]`, or dotted `mcp.context7.*` keys), which wins (`enabled = false` in it turns Context7 off). A mounted config.toml is not edited. |
| AMP_WEB_URL              | no   | AMP web UI origin for links, when it differs from the MCP URL's origin. |
| AMP_CA_FILE              | no   | Extra CA bundle (PEM path inside the container) for AMP. |
| AMP_HARNESS_LABEL        | no   | Name shown in AMP's session list (amp-harness reads it directly). |
| AMP_HARNESS_STOP_TIMEOUT | no   | Stop bound in seconds (image default 7; amp-harness reads it directly). |
| AMP_HARNESS_DISABLE_REMOTE | no | `1`: no remote control (tests only; health then reports `disabled`). |
| XDG_STATE_HOME           | no   | State dir (image: `/data/state`, a volume): sessions, the remote session record, the harness key and approved browsers, so a restart or recreate resumes. |
| XDG_CONFIG_HOME          | no   | Config dir (image: `/data/config`). The entrypoint (re)writes `amp-harness/config.toml` there on each start unless a hand-made one is mounted, which it leaves alone. |
| DOCKER_HOST              | no   | Set by the deployment when a Docker daemon sidecar runs (the amp-agent chart's `docker.enabled`). It also turns on the [global AGENTS.md](#global-agentsmd). |

\* one of AMP_MCP_URL / AMP_URL. † one of AMP_PROJECT_ID / an existing `.amp.json`.
‡ one of OPENROUTER_API_KEY / ANTHROPIC_API_KEY / a config.toml. § one of AMP_AGENT_TOKEN_FILE / AMP_AGENT_TOKEN.

Setting both `NAME` and `NAME_FILE` for the same secret is an error. Git credential precedence,
first set wins: `GIT_TOKEN_FILE`, `GIT_TOKEN`, `GH_TOKEN_FILE`, `GH_TOKEN`; `GIT_TOKEN_FILE` and
`GH_TOKEN_FILE` must be absolute paths to non-empty files.

The entrypoint also sets `AMP_CREDENTIAL_STORE=file` (no keychain in a container),
`AMP_HARNESS_KEYCHAIN_PROMPTS=never` and `GIT_TERMINAL_PROMPT=0`. A few more variables are not
handled by the entrypoint but read by amp-harness itself:

| Variable | What it does |
|----------|--------------|
| `AMP_HARNESS_PROFILE` | The model roster profile (e.g. `anthropic`). Set automatically when only `ANTHROPIC_API_KEY` is given. |
| `AMP_HARNESS_REMOTE_INSECURE_LOOPBACK` | `1`: allow plain `http` to a loopback AMP. [Local-dev mode](#local-dev-mode) only. |
| `AMP_HARNESS_HOST_NAME` | The host name the agent reports (else the container's hostname, i.e. its id). |
| `AMP_HARNESS_DUMPABLE` | `1` or `true`: skip the non-dumpable hardening. [OpenShell mode](#openshell-mode) only. The entrypoint refuses it (exit 64, naming the variable) when `AMP_AGENT_TOKEN` or a model key holds a real secret or came from a `*_FILE`; only OpenShell placeholders pass. |

Arguments: the image's `CMD` is `serve`; extra `serve` flags may follow it. Any other first
argument goes straight to amp-harness without validation, e.g.
`docker run --rm ghcr.io/<owner>/amp/agent:sha-<7> --version`.

## Volumes

| Path | Volume? | What it holds |
|------|---------|---------------|
| `/data/state` | Yes (declared `VOLUME`) | `XDG_STATE_HOME`: chat sessions, the remote session record (`amp-harness/remote-daemon.json`, never a token), the harness key (`amp-harness/remote-harness-key.json`, the "laptop key" browsers approve) and the approved browsers (`amp-harness/remote-devices.json`), per-device seqs, `serve-status.json`. **Keep it** (a named volume) and a restart, a recreate (`docker compose up -d` after an `.env` change) or an image upgrade resumes the same chat and the same remote session, and approved browsers need no new approval. Lose it and the next start registers a new session under a new key, and every browser must be approved again. This is the only path that must persist besides `/workspace`. |
| `/workspace` | Mount one yourself | The agent's working copy (serve's `--cwd`), where `GIT_REPO_URL` is cloned and `.amp.json` written (and added to `.git/info/exclude`). It is deliberately not a declared `VOLUME`, because OpenShell refuses an image whose volume masks its `WORKDIR`. With Docker, mount it: `-v amp-agent-work:/workspace`, or the agent's work is lost with the container. |
| `/data/config` | No (need not persist) | `XDG_CONFIG_HOME`. `amp-harness/config.toml` is regenerated from the environment on every start (first line `# Generated by the amp-agent entrypoint`). Mount your own `config.toml` there to take over; the entrypoint then leaves it alone and refuses `AMP_HARNESS_CONFIG_TOML` / `AMP_HARNESS_MODEL`. `amp-harness/AGENTS.md` is installed there only with the dev environment; see [Global AGENTS.md](#global-agentsmd). |

### Global AGENTS.md

The image ships `/etc/amp-harness/AGENTS.md` (source: [`AGENTS.md`](AGENTS.md)). It holds the
dev-environment facts every role needs: the Docker sidecar, the Playwright MCP server, and the one
shared dev environment per project. amp-harness reads the user config dir's `AGENTS.md`
(`$XDG_CONFIG_HOME/amp-harness/AGENTS.md`, i.e. `/data/config/amp-harness/AGENTS.md`) into every
role's prompt as the global project context, ahead of the repo's own `AGENTS.md`.

On every start the entrypoint installs it there **only when that environment is present**:

- `DOCKER_HOST` is set (the chart sets it with `docker.enabled`), or
- an `[mcp.playwright]` table is configured, in `AMP_HARNESS_CONFIG_TOML` (the chart's
  `playwright.enabled` renders it there) or in a mounted `config.toml`.

Without either, no global `AGENTS.md` is installed, and one left from an earlier start is removed.
The installed copy's first line is the marker
`<!-- Installed by the amp-agent entrypoint ... -->`. A file without that marker is yours: mount
your own `AGENTS.md` at that path and the entrypoint leaves it alone, the same rule as for
`config.toml`. Skills are not installed here; they are built into amp-harness.

`docker rm -f` leaves the anonymous `/data/state` volume behind when you didn't name it; use
named volumes (as above) or `docker rm -fv` for throwaway containers.

## Stopping: stop timeout and tini

On SIGTERM the daemon winds down within `AMP_HARNESS_STOP_TIMEOUT` seconds: it checkpoints the turn
in progress, cancels running workers and reports their runs (handing their tickets back to ready
if that runs late), suspends remote control so the session stays live for the next start
("Agent offline"), and exits 0. That takes up to the bound plus about 2 seconds, so Docker's stop
grace must be longer than the bound or Docker sends SIGKILL mid-checkpoint:

| Setup | Docker grace | `AMP_HARNESS_STOP_TIMEOUT` |
|-------|--------------|----------------------------|
| Image defaults | Docker's default 10 s | 7 (the image's default) |
| More time for workers (the compose example) | `--stop-timeout 30` / `stop_grace_period: 30s` | 25 |

A second signal skips the wait for workers.

**tini** is PID 1 (`ENTRYPOINT ["/usr/bin/tini", "--", "/usr/local/bin/amp-agent-entrypoint"]`).
The entrypoint execs amp-harness, so the daemon is tini's direct child: SIGTERM reaches it, and
tini reaps the processes the agent's bash tool calls leave behind. Don't add Docker's own init on
top (`--init` / compose `init: true`); the compose example sets `init: false`.

## Health check

The image has

```dockerfile
HEALTHCHECK --interval=30s --timeout=5s --start-period=60s --retries=3 \
    CMD ["amp-harness", "serve", "--health"]
```

`serve --health` reads `serve-status.json` from the state dir, prints one JSON line and exits 0
only when the daemon is ready, linked to AMP's relay, and the file is under 45 s old. Otherwise it
exits 1 with `status`:

| `status` | Meaning | What to do |
|----------|---------|------------|
| `linked` | Healthy. | |
| `starting` | Still starting (the 60 s start period covers the first registration). | Wait. |
| `unlinked` | Registering, AMP or the relay unreachable, or detached. It retries by itself (5 s doubling to 5 min). | Check `AMP_URL`, the network, AMP's status. |
| `refused` | AMP refused the agent token (revoked, expired, mistyped), or AMP is too old for agent tokens. | Make a new token, replace the file, restart. |
| `disabled` | Remote control can't be used here (e.g. `AMP_HARNESS_DISABLE_REMOTE=1`). | Expected in tests only. |
| `stopping` / `stopped` | Shutting down / shut down. | |
| `stale` | The status file is older than 45 s: the daemon is hung or was killed. | Restart the container. |
| `missing` | No daemon has run with this state dir. | Check the entrypoint's stderr for a configuration error. |

This is for **Docker's health status only**. It goes unhealthy during an AMP or relay outage,
which a restart does not fix, so don't use `serve --health` as a Kubernetes **liveness** probe (it
would restart healthy agents in a loop during an outage). It suits a readiness probe. Likewise,
don't wire Docker's health to anything that kills the container.

## OpenShell mode

[`openshell/run.sh`](openshell/run.sh) runs the same image as an
[NVIDIA OpenShell](https://docs.nvidia.com/openshell/latest/) sandbox (tested with OpenShell
v0.1.11, Docker compute driver):

```sh
cd v2/agent-container/openshell
AMP_URL=https://amp.example.com AMP_PROJECT_ID=2 \
AMP_AGENT_TOKEN_FILE=../secrets/amp_agent_token \
OPENROUTER_API_KEY_FILE=../secrets/openrouter_api_key \
GH_TOKEN_FILE=../secrets/gh_token \
  ./run.sh up        # then: ./run.sh logs | status | down
```

The image must already be in the Docker the OpenShell gateway uses (`AMP_AGENT_IMAGE`, default
`amp-agent:local`). `run.sh`'s header has its full variable table.

**`AMP_URL` must be https.** amp-harness links remote control over https, or over plain http only
to a *loopback* host (with `AMP_HARNESS_REMOTE_INSECURE_LOOPBACK=1`). The sandbox can't reach
loopback: a `localhost` / `127.0.0.1` `AMP_URL` is rewritten to `host.openshell.internal`, which
is not loopback. So an http AMP would give an agent that never comes online in AMP, and `run.sh up`
refuses it (exit 64) before creating anything. Your options:

- an https AMP with a public certificate;
- an https AMP with a private or corporate CA, with that CA in the gateway's
  `additional_ca_bundle` (below);
- for a local AMP, an https front (a TLS reverse proxy) on the host whose certificate covers
  `host.openshell.internal`, with its CA in the gateway's `additional_ca_bundle`, and
  `AMP_URL=https://localhost:<port>`;
- for the shared local remote-control env (`http://localhost:18480`), plain Docker's
  [local-dev mode](#local-dev-mode) instead of OpenShell.

**A private CA goes in the gateway, not (only) in the image.** For AMP's endpoint
(`protocol: rest`), OpenShell's supervisor, a separate container, terminates the sandbox's TLS and
opens its own TLS connection to AMP, verified against *its* roots. It can't see a CA baked into
the image through `v2/certs/`. Without the setting below, the policy log shows
`NET:OPEN ALLOWED amp-harness -> <AMP host>` followed by `NET:FAIL`, and the agent stays offline
("MCP connection is closed"). Add the CA (a PEM file on the gateway host) to the gateway's
`gateway.toml` and restart the gateway:

```toml
[openshell.supervisor.network]
additional_ca_bundle = "/path/to/private-ca.pem"
```

The gateway logs `additional destination trust configured certificate_count=1`. Per OpenShell's
docs, the supervisor and the workload both trust this CA, so `v2/certs/` isn't needed for
OpenShell (it does no harm; plain Docker still needs it). The CA is trusted for every
policy-allowed destination, so use one you control.

Several sandboxes can run side by side: `AMP_SANDBOX_NAME` (default `amp-agent`) names the sandbox,
its providers and its provider profiles (`<name>-amp`, `<name>-openrouter`, ...), and
`run.sh down` removes only that sandbox's.

What changes compared with plain Docker:

- **Secrets never enter the sandbox.** The agent token, model keys and GitHub token become
  OpenShell providers (`openshell/providers/*.yaml`). Processes in the sandbox hold only
  `openshell:resolve:env:...` placeholders; the supervisor, outside the sandbox, swaps in the real
  value only on an allowed request from an allowed binary to that provider's own host. Anything
  else fails with 403 `credential_endpoint_mismatch`. So `*_FILE` is not needed here: an agent
  reading `/proc/1/environ` finds only placeholders. (`run.sh` rewrites the AMP token's placeholder
  into OpenShell's `aat_`-prefixed alias, because amp-harness refuses a token without `aat_`.)
- **Egress is deny-by-default** ([`policy.yaml`](openshell/policy.yaml)): amp-harness may reach
  AMP and the two model APIs (OpenRouter, Anthropic); git and gh may reach github.com (clone,
  fetch, push) and api.github.com. Nothing else, including loopback (hence the https rule above).
- **`AMP_HARNESS_DUMPABLE=1`.** amp-harness normally marks itself non-dumpable so other processes
  can't read its environment. OpenShell identifies the calling binary through `/proc`, which fails
  for a non-dumpable process: DNS and `connect()` are refused and amp-harness reaches neither AMP
  nor the models. In the sandbox the environment holds only placeholders, so the hardening protects
  nothing there, and `run.sh` sets `AMP_HARNESS_DUMPABLE=1` to skip it (amp-harness logs one line
  saying so). **Never set it with plain Docker**, where the environment holds real secrets: the
  entrypoint enforces this and exits 64 unless `AMP_AGENT_TOKEN` is an `aat_OPENSHELL-RESOLVE-ENV-`
  alias and the model keys are `openshell:resolve:env:` placeholders, none read from a `*_FILE`.
- OpenShell replaces the image's entrypoint with its supervisor; `run.sh` starts tini and the
  entrypoint explicitly, with `--restart-policy on-failure` (exit 64, bad configuration, stays in
  Error with the reason in `run.sh logs`).
- The workspace and state live in the sandbox container's writable layer: kept across
  `openshell sandbox stop`/`start`, lost on `run.sh down`.

On Docker Desktop without host networking, the gateway needs
`supervisor_network_mode = "bridge"` under `[openshell.drivers.docker]` in its `gateway.toml`
(see `run.sh`'s header).

## Local-dev mode

`docker-compose.example.yml` and `.env.example` default to the shared local remote-control env
(`v2/deploy/local-rc/rc.sh up && rc.sh seed`, entry point `http://localhost:18480`, project 1).
Two things make that work, and neither belongs in a real deployment:

- **The `amp-fwd` forwarder.** amp-harness only speaks plain `http` to a *loopback* host, and the
  local env's sign-in is keyed to `http://localhost:18480`. `http://host.docker.internal:18480` is
  not loopback and is refused. So `amp-fwd` (socat) listens on 18480 and relays to the host, and
  the agent shares its network namespace (`network_mode: service:amp-fwd`): inside the agent,
  `http://localhost:18480` is the local env. On Linux, where the env publishes 18480 on 127.0.0.1
  only, set `AMP_FORWARD_TARGET=envoy:8080` and attach `amp-fwd` to the `amp-rc_default` network.
- **`AMP_HARNESS_REMOTE_INSECURE_LOOPBACK=1`**, which allows that plain-http loopback URL. Set it to
  0 (or drop it) for an https AMP.

Make the agent token in the local env's UI (sign in at `http://localhost:18480` as
`admin@amp.local` / `password`, then Settings › Remote control › Agent tokens). A dummy OpenRouter
key is enough for the agent to come online; it needs a real one to answer.

## Homelab Kubernetes (ArgoCD)

Two always-online agents run on the homelab cluster in namespace `amp-agents`: `amp-agent-amp-v2`
(AMP project 2, jacobsims214/amp) and `amp-agent-avware-website` (project 49,
Lifestyle-Aviation-Systems/avware_website). Each is one release of the Helm chart
[`v2/deploy/helm/amp-agent`](../deploy/helm/amp-agent/README.md), deployed by a hand-registered
ArgoCD Application in [`v2/deploy/argocd/`](../deploy/argocd/), and uses `avware-general` on the
Avware AI Gateway.

Each agent needs a hand-made Secret with the keys `agent-token`, `git-token` and `gateway-key`.
Create it from files or stdin, never from inline values:

```sh
<command that prints only the gateway key> | kubectl -n amp-agents create secret generic amp-agent-amp-v2 \
  --from-file=agent-token=<file> --from-file=git-token=<file> --from-file=gateway-key=/dev/stdin
kubectl apply -f v2/deploy/argocd/amp-agent-amp-v2.yaml
```

The full runbook is in the AMP KB, project 2: **`how-to/homelab-agent-containers.md`**. It covers:

- creating the Secrets
- registering the Applications (they track `main`)
- approving each agent's browser in AMP (Sessions / My work) and sending the first prompt
- upgrading the image tag
- rotating the agent, gateway and GitHub tokens
- rollback
- the nightly 00:00–04:00 ET `avware-general` outage
- troubleshooting: exit 64 is a config error, and not-ready during an AMP outage is expected

## Published images

CI ([`agent-container.yml`](../../.github/workflows/agent-container.yml)) builds `linux/amd64` and
`linux/arm64` natively and pushes one multi-arch image to `ghcr.io/<owner>/amp/agent` (for this
repo, `ghcr.io/jacobsims214/amp/agent`):

| Tag | When |
|-----|------|
| `sha-<7>` | Every push to `main` that touches `v2/harness/`, `v2/agent-container/` or the workflow, and every `harness-v*` tag. |
| `<version>` | On a `harness-v*` tag: `harness-v0.4.0` → `0.4.0`, `harness-v0.4.0-rc.1` → `0.4.0-rc.1`. |

There is no `latest`: pin a version or a `sha-` tag. Pull requests build both platforms but push
nothing.

To build locally (context is `v2/`):

```sh
cd v2
docker buildx build --platform linux/arm64 -f agent-container/Dockerfile \
  --build-arg AMP_HARNESS_BUILD_COMMIT=$(git rev-parse --short HEAD) \
  -t amp-agent:local --load .
```

Corporate or VPN CAs: put `*.pem` / `*.crt` in `v2/certs/` (gitignored) before building. A cold
build compiles amp-harness from source (about 10 minutes on arm64); rebuilds reuse BuildKit's cargo
cache.

## Security notes

- **What the agent token is.** An agent token (`aat_...`) acts as **you**, its owner, but only on
  AMP's MCP endpoint and remote-control relay. Every REST `/api` route refuses it ("agent tokens
  work only for MCP and remote control"). Through MCP the agent can do in AMP what you can do in
  the projects you can reach, so create the token as the person whose access the agent should have.
- **Expiry.** 90 days by default, 0 to 365; 0 means never and is discouraged. Renew before it
  expires: when AMP refuses the token, the agent stays up but offline and logs it (see
  [Troubleshooting](#troubleshooting)). You can hold at most 20 live tokens.
- **Revoke** on the Agent tokens page. Revoking ends the token's live remote sessions within
  seconds. Make one token per agent so you can revoke one without touching the others.
- **Device approval.** A browser can only see or drive the agent after you approve it on My work
  or Sessions, from your own signed-in account. Approve only a device you are holding and whose
  key matches the waiting screen. Approval needs a recent sign-in (under 12 hours by default).
- **What the agent can reach.** With plain Docker: whatever the container's network reaches,
  every file in the container (including the mounted secret files: same user), and whatever the git
  token allows. Use a fine-grained git token limited to the repos it works on (contents read/write).
  Under OpenShell: only AMP, OpenRouter/Anthropic, github.com and api.github.com, through the
  policy, and never the raw credentials.
- **Logs.** The entrypoint never prints a secret's value, only variable names. The daemon redacts
  known secrets (and anything shaped like an agent token) from its JSON log and never logs the
  pairing link.
- **Process environment (Linux).** amp-harness is non-dumpable and, on glibc, blanks the values in
  its original environment block, so `/proc/<pid>/environ` of amp-harness shows no secret, even to
  root with `CAP_SYS_PTRACE` (see [Why secrets go in as files](#why-secrets-go-in-as-files)). Two
  things remain: a secret passed as a plain environment variable is still in tini's
  `/proc/1/environ` (use `*_FILE`), and the secrets live in amp-harness's memory, readable with
  `CAP_SYS_PTRACE` (residual risk, protocol.md 8.4.3).
- Don't run it with `--privileged` or `--cap-add SYS_PTRACE`, and don't put secrets in `.env` or
  `environment:`.

## Troubleshooting

**The container exits at once with `amp-agent: error: ...` (exit 64).** A configuration problem;
every one is listed by variable name. `AMP_AGENT_TOKEN_FILE (...) is not a readable file in the
container` on Linux usually means the secret file isn't readable by uid 1000 (see
[`secrets/README.md`](secrets/README.md)). `AMP_AGENT_TOKEN is not an AMP agent token (they start
with aat_)` means the file holds something else, e.g. an `amp_` API token, which remote control
does not accept.

**Refused token.** The log has a `serve` `remote_refused` line (at most once an hour; the daemon
retries every 10 minutes) and health is `refused`, with one of:

- `AMP refused the agent token aat_... (revoked, expired or mistyped): set a new AMP_AGENT_TOKEN`
  — make a new token, replace the secret file, restart the container.
- `AMP at <origin> is too old for agent tokens, or the token aat_... was revoked: check it under
  Agent tokens in AMP` — check the token's state on the Agent tokens page; if it is live, AMP needs
  upgrading.
- `The relay at <origin> is too old for agent tokens (it needs AMP #6251); AMP accepted the agent
  token aat_...` — AMP's relay needs upgrading; the token is fine.
- `Can't reach AMP to check the agent token aat_...; try again later.` — a network problem.

**"AMP too old".** `AMP at <origin> is too old for agent tokens / device approval (no /harness/v1):
AMP approval of new devices is off; paired devices still work` — this AMP can't approve devices, so
a new browser can't be approved for a daemon (it has no keyboard for link pairing). Upgrade AMP.

**Health stays `unlinked`.** AMP or its relay isn't reachable from the container. Check `AMP_URL`
from inside: `docker exec amp-agent sh -c 'curl -sS -o /dev/null -w "%{http_code}\n" "$AMP_URL/mcp"'` (any
HTTP status means it is reachable; a curl error means it is not). A
plain-`http` non-loopback URL is refused by design; use https, or the
[local-dev forwarder](#local-dev-mode).

**The browser keeps waiting for approval.** No card on My work / Sessions: make sure you are signed
in as the token's owner. Approve fails with "Approving a device needs a recent sign-in": sign in
again, then approve.

**`docker compose build` / `rc.sh up` hangs at "load metadata for ..." (Docker Desktop, Mac).** The
Docker Desktop credential helper (keychain) can block with no visible prompt. Workaround, without
touching `~/.docker`: a temporary `DOCKER_CONFIG` whose `config.json` is
`{"cliPluginsExtraDirs":["/Applications/Docker.app/Contents/Resources/cli-plugins"]}` (anonymous
pulls), plus `DOCKER_HOST=unix://$HOME/.docker/run/docker.sock`.

**`docker stop` ends with exit 137 (SIGKILL).** The
grace is shorter than `AMP_HARNESS_STOP_TIMEOUT` + ~2 s: see [Stopping](#stopping-stop-timeout-and-tini).

**A restart starts a new session instead of resuming (and browsers must be approved again).**
`/data/state` wasn't kept (no named volume), or the remote session was detached from the browser
(a detach ends it on purpose).

**`GIT_REPO_URL is set but /workspace is not empty and not a git checkout`.** The clone only runs
into an empty workspace; use a fresh volume, or drop `GIT_REPO_URL` once the workspace has a
checkout.

# Agent container: dev environment facts

These facts apply to every role. Workflows live in role-scoped skills, not here.

## What this container has
- A Docker daemon in a sidecar. `DOCKER_HOST` is already set, so the `docker` CLI reaches it.
- A Playwright browser MCP server (tools `mcp__playwright__*`). Use it to drive the project's
  local dev environment, not for general web browsing.
- GitHub auth for `git` and `gh`, when the container was given a token. It is a mounted file
  (`GH_TOKEN_FILE`), not a `GH_TOKEN` variable, so `GH_TOKEN` being unset means nothing. Run `gh`
  normally; to check, run `gh auth status`. Only if that fails is there no token: say so then.

## One shared dev environment per project
- Each project has ONE local dev environment (a compose stack). The manager plans it and one
  ticket builds it. Don't stand up your own Docker environment per ticket.
- If your role needs that environment, your role prompt names the skill to load.

## Hard limits
- Bind mounts work only for paths under `/workspace`.
- Containers that write to the workspace run as `--user 1000:1000`.
- Docker data is capped at about 30Gi. Prune it when a session runs long.
- Images are lost when the pod restarts.

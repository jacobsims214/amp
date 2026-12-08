# Agent container: dev environment facts

These facts apply to every role. Workflows live in role-scoped skills, not here.

## What this container has
- A Docker daemon in a sidecar. `DOCKER_HOST` is already set, so the `docker` CLI reaches it.
- A Playwright browser MCP server (tools `mcp__playwright__*`). Use it to drive the project's
  local dev environment, not for general web browsing.

## One shared dev environment per project
- Each project has ONE local dev environment (a compose stack). The manager plans it and one
  ticket builds it. Don't stand up your own Docker environment per ticket.
- If your role needs that environment, your role prompt names the skill to load.

## Hard limits
- Bind mounts work only for paths under `/workspace`.
- Containers that write to the workspace run as `--user 1000:1000`.
- Docker data is capped at about 30Gi. Prune it when a session runs long.
- Images are lost when the pod restarts.

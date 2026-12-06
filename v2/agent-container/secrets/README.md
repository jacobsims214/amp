# secrets/ (gitignored, except this file and .gitignore)

`docker-compose.example.yml` mounts these files as compose secrets at `/run/secrets/<name>`, and
the entrypoint reads them through the `*_FILE` variables. Each file holds the bare value, no
`NAME=` prefix; a trailing newline is fine.

```
secrets/
├── amp_agent_token       aat_...      AMP agent token (AMP > Agent tokens)      -> AMP_AGENT_TOKEN_FILE
├── openrouter_api_key    sk-or-...    OpenRouter key (default model roster)    -> OPENROUTER_API_KEY_FILE
└── anthropic_api_key     sk-ant-...   only if you switch to Anthropic          -> ANTHROPIC_API_KEY_FILE
```

```sh
umask 077
printf %s 'aat_...'   > secrets/amp_agent_token
printf %s 'sk-or-...' > secrets/openrouter_api_key
```

Outside swarm, compose secrets are plain read-only bind mounts: the file keeps its host owner and
mode, and compose's `uid`/`gid`/`mode` options are ignored. The container runs as uid 1000
(`agent`). Docker Desktop (Mac) makes bind mounts readable to it regardless; on Linux, either own
the files as uid 1000 (`sudo chown 1000:1000 secrets/*`) or make them group/world readable on a
host you trust. If the entrypoint says `AMP_AGENT_TOKEN_FILE (...) is not a readable file`, this is
why.

Never pass these values with `environment:` or `.env`: a container env var stays readable in
`/proc/1/environ` by the agent's own tool calls for the container's whole life.

# secrets/ (gitignored, except this file and .gitignore)

`docker-compose.example.yml` mounts these files as compose secrets at `/run/secrets/<name>`, and
the entrypoint reads them through the `*_FILE` variables. Each file holds the bare value, no
`NAME=` prefix; a trailing newline is fine.

```
secrets/
├── amp_agent_token       aat_...      AMP agent token (AMP > Agent tokens)      -> AMP_AGENT_TOKEN_FILE
├── openrouter_api_key    sk-or-...    OpenRouter key (default model roster)    -> OPENROUTER_API_KEY_FILE
├── anthropic_api_key     sk-ant-...   only if you switch to Anthropic          -> ANTHROPIC_API_KEY_FILE
└── gh_token              github_pat_. optional: git clone/push (and gh)          -> GH_TOKEN_FILE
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

`gh_token` is optional and commented out in the compose file: uncomment `GH_TOKEN_FILE` and the
two `gh_token` secret lines to use it. git's credential helper reads the file at each git call, so
the token never enters a process environment and is never copied. The agent can still read the
file (it is meant to push). `gh` does not read `GH_TOKEN_FILE` itself, so the image's `gh` wrapper
(`/usr/local/bin/gh`) reads it into each gh process only; the agent runs plain `gh ...`. Use a
fine-grained token limited to the repo(s) the agent works on. For a non-GitHub git host, mount it
the same way and set `GIT_TOKEN_FILE` (plus `GIT_USERNAME`, e.g. `oauth2` for GitLab) instead.

Never pass these values with `environment:` or `.env`: a container env var stays readable in
`/proc/1/environ` by the agent's own tool calls for the container's whole life.

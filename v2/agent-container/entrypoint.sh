#!/usr/bin/env bash
# AMP agent container entrypoint (#6288, epic 258): configures `amp-harness serve` entirely from
# environment variables, then execs it. tini stays PID 1 (the image's ENTRYPOINT is
# `tini -- amp-agent-entrypoint`), so after the exec amp-harness is tini's child: SIGTERM reaches
# the daemon, tini reaps what tool calls leave behind, and `serve --health` works unchanged.
#
# Arguments: the image's CMD is `serve`. `serve [flags]` is validated and run as below; anything
# else (`--version`, `whoami`, `config show`, ...) is passed straight to amp-harness, unvalidated.
#
# Logging: this script writes only to stderr, prefixed `amp-agent:`, so stdout stays the daemon's
# JSON-lines log. It never prints a secret's value: only variable names, the AMP URL, the project
# id and the repo URL (which must not carry credentials).
#
# | Variable                 | Req. | What it does |
# |--------------------------|------|--------------|
# | AMP_AGENT_TOKEN_FILE     | yes§ | Path to a mounted file holding the agent token (Docker/Kubernetes secret). Preferred: see "Secrets" below. |
# | AMP_AGENT_TOKEN          | yes§ | The agent token (`aat_...`) made in AMP for this agent. Checked for the prefix here, never printed or written anywhere; amp-harness reads it once at start and removes it from its environment (bash and MCP servers never get it). |
# | AMP_MCP_URL              | yes* | AMP's MCP endpoint, e.g. `https://amp.example.com/mcp`. |
# | AMP_URL                  | yes* | Alternative to AMP_MCP_URL: AMP's origin (`https://amp.example.com`); `/mcp` is appended unless it already ends with it. AMP_MCP_URL wins when both are set. |
# | AMP_PROJECT_ID           | yes† | The AMP project this agent works in (positive integer). Written to `<workspace>/.amp.json`, the only place amp-harness reads a project from. If that file already exists it must name the same project. |
# | (`.amp.json`)            | yes† | Instead of AMP_PROJECT_ID: an `.amp.json` already in the workspace (from the cloned repo, or a mounted workspace). |
# | OPENROUTER_API_KEY       | yes‡ | Model key for the default roster (OpenRouter). OPENROUTER_API_KEY_FILE reads it from a file. |
# | ANTHROPIC_API_KEY        | yes‡ | (ANTHROPIC_API_KEY_FILE reads it from a file.) Model key for Anthropic. When it is the only key and AMP_HARNESS_PROFILE is unset, the `anthropic` profile is selected. |
# | (config.toml)            | yes‡ | Instead of a key above: a config that names its own providers, via AMP_HARNESS_CONFIG_TOML or a mounted `$XDG_CONFIG_HOME/amp-harness/config.toml` (its keys in the variables it names). amp-harness then checks the keys itself at start. |
# | AMP_WORKSPACE            | no   | The agent's working directory, serve's `--cwd` (default `/workspace`, a volume). |
# | GIT_REPO_URL             | no   | Repo cloned into the workspace on first start (skipped when the workspace already has `.git`, e.g. after a restart). The workspace must otherwise be empty. Must not contain credentials: use GIT_TOKEN_FILE/GH_TOKEN_FILE (or GIT_TOKEN/GH_TOKEN). |
# | GIT_REF                  | no   | Branch or tag to clone (default: the remote's default branch). |
# | GIT_CLONE_TIMEOUT        | no   | Seconds the clone may take (default 600). |
# | GIT_TOKEN_FILE           | no   | Path to a mounted file holding the HTTPS token for git. Preferred over GIT_TOKEN: the git credential helper reads the file at each git call, so the token is never in any process environment or copied anywhere. See "Git credentials" below. |
# | GIT_TOKEN                | no   | HTTPS token for git, from the environment (readable in /proc/1/environ). The credential helper reads it at each git call (nothing stored on disk). |
# | GH_TOKEN_FILE            | no   | Path to a mounted file holding a GitHub token: the git credential when neither GIT_TOKEN_FILE nor GIT_TOKEN is set (read at each git call, like GIT_TOKEN_FILE). `gh` uses it too: the image's `gh` wrapper reads it for each gh call. |
# | GH_TOKEN                 | no   | GitHub token for `gh`; also the git credential when no GIT_TOKEN[_FILE] is set. From the environment (readable in /proc/1/environ). |
# | GIT_USERNAME             | no   | Username sent with the token (default `x-access-token`, which GitHub accepts; GitLab wants `oauth2`). |
# | GIT_USER_NAME            | no   | `git config --global user.name` for the agent's commits. |
# | GIT_USER_EMAIL           | no   | `git config --global user.email`. |
# | AMP_HARNESS_MODEL        | no   | One `provider/model` for every role (`[models] profile = "inherit"`). |
# | AMP_HARNESS_ROLE         | no   | The role serve runs (`--role`, default manager). |
# | AMP_HARNESS_CONFIG_TOML  | no   | Extra config.toml content (providers, roles, ...), appended to the generated file. Must not repeat a table the entrypoint writes (`[server]`; `[models]` with AMP_HARNESS_MODEL). Holds no keys: keys stay in variables. |
# | (Context7)               | no   | The generated config.toml gets `[mcp.context7]` (`type = "http"`, `url = "https://mcp.context7.com/mcp"`, `roles = ["*"]`) unless AMP_HARNESS_CONFIG_TOML declares `mcp.context7` itself (a `[mcp.context7]` table, `context7 = { ... }` under `[mcp]`, or dotted `mcp.context7.*` keys), which wins (`enabled = false` in it turns Context7 off). A mounted config.toml is not edited. |
# | AMP_WEB_URL              | no   | AMP web UI origin for links, when it differs from the MCP URL's origin. |
# | AMP_CA_FILE              | no   | Extra CA bundle (PEM path inside the container) for AMP. |
# | AMP_HARNESS_LABEL        | no   | Name shown in AMP's session list (amp-harness reads it directly). |
# | AMP_HARNESS_STOP_TIMEOUT | no   | Stop bound in seconds (image default 7; amp-harness reads it directly). |
# | AMP_HARNESS_DISABLE_REMOTE | no | `1`: no remote control (tests only; health then reports `disabled`). |
# | AMP_HARNESS_DUMPABLE     | no   | `1`/`true`: amp-harness skips its non-dumpable hardening. OpenShell only (openshell/run.sh sets it). Refused here (exit 64) unless AMP_AGENT_TOKEN is an `aat_OPENSHELL-RESOLVE-ENV-` placeholder and the model keys are `openshell:resolve:env:` placeholders (none from a *_FILE): with real secrets it would leave them readable in amp-harness's /proc/<pid>/environ. |
# | XDG_STATE_HOME           | no   | State dir (image: `/data/state`, a volume): sessions, the remote session record, the harness key and approved browsers, so a restart or recreate resumes. |
# | XDG_CONFIG_HOME          | no   | Config dir (image: `/data/config`). The entrypoint (re)writes `amp-harness/config.toml` there on each start unless a hand-made one is mounted, which it leaves alone. |
# | DOCKER_HOST              | no   | Set by the deployment when a Docker daemon sidecar runs. With it (or an `[mcp.playwright]` table in AMP_HARNESS_CONFIG_TOML or a mounted config.toml) the entrypoint installs the image's /etc/amp-harness/AGENTS.md as the global `amp-harness/AGENTS.md` (dev-environment facts) on each start, unless a hand-made one is mounted, which it leaves alone. |
#
# * one of AMP_MCP_URL / AMP_URL.  † one of AMP_PROJECT_ID / an existing `.amp.json`.
# ‡ one of OPENROUTER_API_KEY / ANTHROPIC_API_KEY / a config.toml.  § one of AMP_AGENT_TOKEN_FILE / AMP_AGENT_TOKEN.
#
# Secrets: a value given with `docker run -e` stays in PID 1's (tini's) environment, and
# /proc/1/environ is readable by every process of the agent user, the agent's bash calls included
# (amp-harness's own environment is not: the process is not dumpable). So pass AMP_AGENT_TOKEN and
# the model keys as files (`*_FILE`, e.g. a `docker run -v ./token:/run/secrets/amp:ro` mount or a
# Kubernetes secret volume): the entrypoint keeps them in unexported shell variables and exports
# them only for the final exec, so amp-harness is the only process that gets them (not git, jq, ...).
# When they come from the environment it says so (by name) on stderr, except for OpenShell
# placeholders. A file keeps the secret out of every process environment; it does not hide it from
# the agent, which runs as the same user and can read the mounted file.
#
# Git credentials (#6338): the agent is *meant* to have git access (it clones, fetches and pushes
# from its bash tool calls), so the goal is not to hide the token from the agent but to keep it out
# of every process environment, where any process of the agent user (and anything that dumps or
# logs an environment) can read it. The intended path is the credential helper reading
# GIT_TOKEN_FILE / GH_TOKEN_FILE at use time: the token then exists only in the mounted file and,
# for the length of one `credential fill`, on the pipe from the helper to git. The agent can still
# read the file (same uid) when it really needs the raw token, e.g. for `gh`. The file is never
# copied, and the token is never exported by this script. Precedence, first set wins:
# GIT_TOKEN_FILE, GIT_TOKEN, GH_TOKEN_FILE, GH_TOKEN (NAME and NAME_FILE together is an error).
# The plain GIT_TOKEN / GH_TOKEN forms keep working, with a stderr note that they are readable in
# /proc/1/environ. Under OpenShell (openshell/run.sh) GH_TOKEN is a provider placeholder
# (`openshell:resolve:env:...`), not the token, so the env form is right there and gets no note.
#
# AMP_CREDENTIAL_STORE is forced to `file` (there is no keychain in a container); amp-harness keeps
# any credentials it stores under XDG_CONFIG_HOME. The agent token is never one of them.

set -euo pipefail
set +x # never trace: a trace would print secrets
umask 077

log() { printf 'amp-agent: %s\n' "$*" >&2; }
die() {
	printf 'amp-agent: error: %s\n' "$*" >&2
	exit 64 # EX_USAGE: the container's configuration is wrong, a restart won't fix it
}

# Anything other than `serve` goes straight to amp-harness (`docker run IMAGE --version`).
if [ "${1:-serve}" != "serve" ]; then
	exec amp-harness "$@"
fi
[ "$#" -gt 0 ] && shift # drop "serve"; the rest are extra serve flags

export AMP_CREDENTIAL_STORE=file
export AMP_HARNESS_KEYCHAIN_PROMPTS=never
export GIT_TERMINAL_PROMPT=0

errors=()
missing() { errors+=("$1"); }

# A value as a TOML basic string: refuse control characters, escape \ and ".
toml_str() {
	case "$1" in *[[:cntrl:]]*) return 1 ;; esac
	local s=${1//\\/\\\\}
	printf '"%s"' "${s//\"/\\\"}"
}

# An OpenShell provider placeholder (openshell/run.sh), not a secret: the model keys as
# `openshell:resolve:env:...`, the agent token as run.sh's `aat_OPENSHELL-RESOLVE-ENV-...` alias.
openshell_placeholder() { # NAME VALUE
	case "$1" in
	AMP_AGENT_TOKEN) [[ $2 == aat_OPENSHELL-RESOLVE-ENV-* ]] ;;
	*) [[ $2 == openshell:resolve:env:* ]] ;;
	esac
}

# --- Secrets from files (NAME_FILE) ------------------------------------------------------------
# A secret passed with `docker run -e` is in PID 1's (tini's) environment for the container's
# life, and /proc/1/environ is readable by every process of the agent user, bash tool calls
# included. Read from a file here, it stays in an unexported variable of this script and is
# exported only for the final exec: then it is in amp-harness's environment alone, which is not
# dumpable (its /proc/<pid>/environ is unreadable).
from_env=()  # secrets that came from the environment (real ones, not OpenShell placeholders)
from_file=() # secrets read from a *_FILE, exported just before the exec
for name in AMP_AGENT_TOKEN OPENROUTER_API_KEY ANTHROPIC_API_KEY; do
	file_var=${name}_FILE
	f=${!file_var:-}
	if [ -z "$f" ]; then
		if [ -n "${!name:-}" ] && ! openshell_placeholder "$name" "${!name}"; then
			from_env+=("$name")
		fi
		continue
	fi
	if [ -n "${!name:-}" ]; then
		missing "both $name and $file_var are set: use one"
	elif ! [ -r "$f" ]; then
		missing "$file_var ($f) is not a readable file in the container"
	else
		v=$(<"$f")
		v=${v%$'\r'}
		printf -v "$name" '%s' "$v"
		# shellcheck disable=SC2163 # un-exports the variable named by name, as intended
		export -n "$name" # an empty NAME may have come in exported: keep the secret from git, jq, ...
		from_file+=("$name")
		unset v
	fi
	unset "$file_var"
done

# --- AMP credential -----------------------------------------------------------------------------
if [ -z "${AMP_AGENT_TOKEN:-}" ]; then
	missing "AMP_AGENT_TOKEN is not set: create an agent token in AMP (Agent tokens) and pass it as AMP_AGENT_TOKEN_FILE (a mounted file) or AMP_AGENT_TOKEN"
elif [[ ${AMP_AGENT_TOKEN} != aat_* ]]; then
	missing "AMP_AGENT_TOKEN is not an AMP agent token (they start with aat_)"
fi

# --- AMP URL ------------------------------------------------------------------------------------
if [ -z "${AMP_MCP_URL:-}" ] && [ -n "${AMP_URL:-}" ]; then
	u=${AMP_URL%/}
	case "$u" in */mcp) ;; *) u="$u/mcp" ;; esac
	AMP_MCP_URL=$u
fi
if [ -z "${AMP_MCP_URL:-}" ]; then
	missing "AMP_MCP_URL (or AMP_URL) is not set: AMP's MCP endpoint, e.g. https://amp.example.com/mcp"
elif ! [[ ${AMP_MCP_URL} =~ ^https?://[^[:space:]@/]+(/[^[:space:]]*)?$ ]]; then
	missing "AMP_MCP_URL (or AMP_URL) must be an http(s) URL without credentials, e.g. https://amp.example.com/mcp"
else
	export AMP_MCP_URL
fi

# --- Workspace and project ----------------------------------------------------------------------
workspace=${AMP_WORKSPACE:-/workspace}
if [ -n "${AMP_PROJECT_ID:-}" ] && ! [[ ${AMP_PROJECT_ID} =~ ^[1-9][0-9]*$ ]]; then
	missing "AMP_PROJECT_ID must be a positive integer (the project's id in AMP)"
fi
# With a repo still to clone, its .amp.json is checked after the clone (below).
if [ -z "${AMP_PROJECT_ID:-}" ] && [ -z "${GIT_REPO_URL:-}" ] && ! [ -f "$workspace/.amp.json" ]; then
	missing "AMP_PROJECT_ID is not set and $workspace/.amp.json does not exist: set AMP_PROJECT_ID to the agent's AMP project id"
fi
if [ -n "${GIT_REPO_URL:-}" ] && [[ ${GIT_REPO_URL} =~ ^https?://[^/]*@ ]]; then
	missing "GIT_REPO_URL must not contain credentials: pass the token as GIT_TOKEN_FILE or GH_TOKEN_FILE (or GIT_TOKEN / GH_TOKEN)"
fi
if [ -n "${AMP_CA_FILE:-}" ] && ! [ -r "$AMP_CA_FILE" ]; then
	missing "AMP_CA_FILE ($AMP_CA_FILE) is not a readable file in the container: mount it"
fi
if [ -n "${AMP_WEB_URL:-}" ] && ! [[ ${AMP_WEB_URL} =~ ^https?://[^[:space:]@]+$ ]]; then
	missing "AMP_WEB_URL must be an http(s) URL, e.g. https://amp.example.com"
fi

# --- Model provider key -------------------------------------------------------------------------
config_dir=${AMP_HARNESS_CONFIG_DIR:-${XDG_CONFIG_HOME:-$HOME/.config}/amp-harness}
config_file=${AMP_HARNESS_CONFIG:-$config_dir/config.toml}
marker='# Generated by the amp-agent entrypoint'
mounted_config=0
if [ -f "$config_file" ] && ! head -n 1 "$config_file" | grep -qxF "$marker"; then
	mounted_config=1
fi
if [ -z "${OPENROUTER_API_KEY:-}" ] && [ -z "${ANTHROPIC_API_KEY:-}" ] &&
	[ -z "${AMP_HARNESS_CONFIG_TOML:-}" ] && [ "$mounted_config" = 0 ]; then
	missing "no model provider key: set OPENROUTER_API_KEY or ANTHROPIC_API_KEY (or their _FILE variants, or describe your own provider in AMP_HARNESS_CONFIG_TOML)"
fi
if [ "$mounted_config" = 1 ] && { [ -n "${AMP_HARNESS_CONFIG_TOML:-}" ] || [ -n "${AMP_HARNESS_MODEL:-}" ]; }; then
	missing "$config_file is mounted (not generated), so AMP_HARNESS_CONFIG_TOML / AMP_HARNESS_MODEL can't be applied: use one or the other"
fi
if [ -n "${AMP_HARNESS_CONFIG_TOML:-}" ]; then
	if grep -qE '^[[:space:]]*\[server\][[:space:]]*(#.*)?$' <<<"$AMP_HARNESS_CONFIG_TOML"; then
		missing "AMP_HARNESS_CONFIG_TOML must not contain [server]: set AMP_MCP_URL / AMP_WEB_URL / AMP_CA_FILE instead"
	fi
	if [ -n "${AMP_HARNESS_MODEL:-}" ] && grep -qE '^[[:space:]]*\[models\][[:space:]]*(#.*)?$' <<<"$AMP_HARNESS_CONFIG_TOML"; then
		missing "AMP_HARNESS_CONFIG_TOML has a [models] table and AMP_HARNESS_MODEL is set: use one or the other"
	fi
fi
if [ -n "${AMP_HARNESS_MODEL:-}" ] && ! [[ ${AMP_HARNESS_MODEL} =~ ^[A-Za-z0-9._-]+/[^[:space:]]+$ ]]; then
	missing "AMP_HARNESS_MODEL must be provider/model, e.g. openrouter/anthropic/claude-sonnet-5-5"
fi

# --- AMP_HARNESS_DUMPABLE (OpenShell only) -------------------------------------------------------
# Same rule as amp-harness (main.rs dumpable_opt_out): trimmed, case-insensitive `1` or `true`.
# It turns off amp-harness's non-dumpable hardening, the only thing keeping real secrets in its
# environment from the agent's tool calls. Under OpenShell the environment holds only placeholders,
# so it's safe there; anywhere else (a copied run.sh environment, debugging) it is refused.
dumpable=${AMP_HARNESS_DUMPABLE:-}
dumpable=${dumpable#"${dumpable%%[![:space:]]*}"}
dumpable=${dumpable%"${dumpable##*[![:space:]]}"}
case "$dumpable" in
1 | [Tt][Rr][Uu][Ee])
	for name in AMP_AGENT_TOKEN OPENROUTER_API_KEY ANTHROPIC_API_KEY; do
		if [[ " ${from_file[*]-} " == *" $name "* ]]; then
			missing "AMP_HARNESS_DUMPABLE=1 is only for OpenShell sandboxes (secrets as provider placeholders); here $name was read from ${name}_FILE, a real secret: unset AMP_HARNESS_DUMPABLE"
		elif [ -n "${!name:-}" ] && ! openshell_placeholder "$name" "${!name}"; then
			missing "AMP_HARNESS_DUMPABLE=1 is only for OpenShell sandboxes (secrets as provider placeholders); here $name holds a real secret: unset AMP_HARNESS_DUMPABLE"
		fi
	done
	;;
esac
unset dumpable

if [ "${#errors[@]}" -gt 0 ]; then
	for e in "${errors[@]}"; do printf 'amp-agent: error: %s\n' "$e" >&2; done
	printf 'amp-agent: %d problem(s) in the container environment; see the variable table in /usr/local/bin/amp-agent-entrypoint\n' "${#errors[@]}" >&2
	exit 64
fi

if [ "${#from_env[@]}" -gt 0 ]; then
	log "note: ${from_env[*]} came from the container environment, where processes in the container can read it (/proc/1/environ); mount it as a file and set ${from_env[0]}_FILE to keep it out of every process environment (the agent can still read the mounted file)"
fi

if [ -z "${OPENROUTER_API_KEY:-}" ] && [ -n "${ANTHROPIC_API_KEY:-}" ] && [ -z "${AMP_HARNESS_PROFILE:-}" ] &&
	[ -z "${AMP_HARNESS_MODEL:-}" ]; then
	export AMP_HARNESS_PROFILE=anthropic
	log "only ANTHROPIC_API_KEY is set: using the anthropic model profile"
fi

# --- Git: credentials (files or environment), identity, clone ------------------------------------
# The helper runs at each git call (under git's /bin/sh) and prints the token from the first of
# GIT_TOKEN_FILE, GIT_TOKEN, GH_TOKEN_FILE, GH_TOKEN set in that call's environment. A *_FILE is read
# right then, into a shell variable that is never exported, so the token is in no process's
# environment and on no disk but the mount; the *_FILE variables (paths, not secrets) stay exported
# for the helper. Nothing is stored. `git config --global` writes ~/.gitconfig (the image's home,
# not a volume).
git_sources=()
for name in GIT_TOKEN GH_TOKEN; do
	file_var=${name}_FILE
	f=${!file_var:-}
	if [ -n "$f" ]; then
		if [ -n "${!name:-}" ]; then
			die "both $name and $file_var are set: use one"
		elif [[ $f != /* ]]; then
			die "$file_var must be an absolute path (git runs the credential helper in other directories)"
		elif ! [ -f "$f" ] || ! [ -r "$f" ]; then
			die "$file_var ($f) is not a readable file in the container"
		elif ! [ -s "$f" ]; then
			die "$file_var ($f) is empty"
		fi
		# shellcheck disable=SC2163 # exports the variable named by file_var, as intended
		export "$file_var"
		git_sources+=("$file_var")
	elif [ -n "${!name:-}" ]; then
		git_sources+=("$name")
		case "${!name}" in
		openshell:resolve:env:*) ;; # an OpenShell provider placeholder, not the token
		*) log "note: $name came from the container environment, where processes in the container can read it (/proc/1/environ); mount it as a file and set $file_var instead" ;;
		esac
	fi
done
if [ "${#git_sources[@]}" -gt 0 ]; then
	# shellcheck disable=SC2016 # expanded by git's shell at call time, not here
	git config --global credential.helper \
		'!f() { [ "$1" = get ] || exit 0; if [ -n "${GIT_TOKEN_FILE:-}" ]; then t=$(tr -d "\r\n" <"$GIT_TOKEN_FILE"); elif [ -n "${GIT_TOKEN:-}" ]; then t=$GIT_TOKEN; elif [ -n "${GH_TOKEN_FILE:-}" ]; then t=$(tr -d "\r\n" <"$GH_TOKEN_FILE"); else t=${GH_TOKEN:-}; fi; [ -n "$t" ] || exit 0; echo "username=${GIT_USERNAME:-x-access-token}"; echo "password=$t"; }; f'
	log "git: HTTPS credentials come from ${git_sources[0]}"
fi
unset git_sources
[ -n "${GIT_USER_NAME:-}" ] && git config --global user.name "$GIT_USER_NAME"
[ -n "${GIT_USER_EMAIL:-}" ] && git config --global user.email "$GIT_USER_EMAIL"

mkdir -p "$workspace" || die "can't create the workspace $workspace"
if [ -n "${GIT_REPO_URL:-}" ]; then
	if [ -e "$workspace/.git" ]; then
		log "git: $workspace already has a checkout; not cloning again"
	elif [ -n "$(ls -A "$workspace")" ]; then
		die "GIT_REPO_URL is set but $workspace is not empty and not a git checkout: use an empty volume"
	else
		log "git: cloning $GIT_REPO_URL${GIT_REF:+ ($GIT_REF)} into $workspace"
		clone=(git clone --quiet)
		[ -n "${GIT_REF:-}" ] && clone+=(--branch "$GIT_REF")
		if ! timeout "${GIT_CLONE_TIMEOUT:-600}" "${clone[@]}" -- "$GIT_REPO_URL" "$workspace"; then
			die "git clone of GIT_REPO_URL failed (check the URL, GIT_REF and GIT_TOKEN[_FILE]/GH_TOKEN[_FILE])"
		fi
	fi
fi

marker_file=$workspace/.amp.json
if [ -n "${AMP_PROJECT_ID:-}" ]; then
	if [ -f "$marker_file" ]; then
		have=$(jq -r '.project_id // empty' "$marker_file" 2>/dev/null || true)
		[ "$have" = "$AMP_PROJECT_ID" ] ||
			die "AMP_PROJECT_ID is $AMP_PROJECT_ID but $marker_file names project ${have:-(none)}: remove one of them"
	else
		origin=$(sed -E 's#^(https?://[^/]+).*#\1#' <<<"$AMP_MCP_URL")
		jq -n --argjson id "$AMP_PROJECT_ID" --arg api "$origin" '{project_id: $id, amp_api: $api}' >"$marker_file"
		chmod 0644 "$marker_file"
		# Keep the generated marker out of the agent's commits.
		if [ -d "$workspace/.git/info" ] && ! grep -qxF '/.amp.json' "$workspace/.git/info/exclude" 2>/dev/null; then
			echo '/.amp.json' >>"$workspace/.git/info/exclude"
		fi
		log "project: wrote $marker_file (project $AMP_PROJECT_ID)"
	fi
elif [ -f "$marker_file" ]; then
	jq -e '.project_id' "$marker_file" >/dev/null 2>&1 || die "$marker_file has no project_id"
	log "project: using $marker_file (project $(jq -r '.project_id' "$marker_file"))"
else
	die "AMP_PROJECT_ID is not set and $marker_file does not exist: set AMP_PROJECT_ID to the agent's AMP project id"
fi

# --- Harness config -----------------------------------------------------------------------------
# Context7 (current library docs) is on for every role by default: the generated config gets an
# [mcp.context7] table unless AMP_HARNESS_CONFIG_TOML already declares one, which then wins as is
# (`enabled = false` in it turns Context7 off). Any TOML spelling counts as declared: a header
# (`[mcp.context7]`, `[ mcp.'context7' ]`, `[mcp."context7".headers]`), an inline table under
# [mcp] (`context7 = { enabled = false }`) or a dotted key (`mcp.context7.enabled = false`).
# The match is deliberately broad: a false positive only means no default block, while a miss
# declares the table twice and the config no longer parses. A mounted config.toml is never edited,
# so it has Context7 only if it says so.
context7_header='^[[:space:]]*\[[[:space:]]*mcp[[:space:]]*\.[[:space:]]*(context7|"context7"|'"'"'context7'"'"')[[:space:]]*(\.[^]]*)?\]'
context7_key='(^|[{,[:space:]])(mcp[[:space:]]*\.[[:space:]]*)?["'"'"']?context7["'"'"']?[[:space:]]*(\.|=)'
context7_table="$context7_header|$context7_key"
if [ "$mounted_config" = 1 ]; then
	log "config: using mounted $config_file as is"
else
	mkdir -p "$(dirname "$config_file")"
	tmp=$(mktemp "$(dirname "$config_file")/.config.toml.XXXXXX")
	{
		echo "$marker"
		echo '# on every start, from the container environment. Mount your own config.toml to stop it.'
		echo
		echo '[server]'
		echo "url = $(toml_str "$AMP_MCP_URL")"
		[ -z "${AMP_WEB_URL:-}" ] || echo "web_url = $(toml_str "$AMP_WEB_URL")"
		[ -z "${AMP_CA_FILE:-}" ] || echo "ca_file = $(toml_str "$AMP_CA_FILE")"
		if [ -n "${AMP_HARNESS_MODEL:-}" ]; then
			echo
			echo '[models]'
			echo 'profile = "inherit"'
			echo "inherit = $(toml_str "$AMP_HARNESS_MODEL")"
		fi
		if [ -n "${AMP_HARNESS_CONFIG_TOML:-}" ]; then
			echo
			echo '# From AMP_HARNESS_CONFIG_TOML:'
			printf '%s\n' "$AMP_HARNESS_CONFIG_TOML"
		fi
		if ! grep -qE "$context7_table" <<<"${AMP_HARNESS_CONFIG_TOML:-}"; then
			echo
			echo '# Context7 by default (declaring mcp.context7 in AMP_HARNESS_CONFIG_TOML replaces this):'
			echo '[mcp.context7]'
			echo 'type = "http"'
			echo 'url = "https://mcp.context7.com/mcp"'
			echo 'roles = ["*"]'
		fi
	} >"$tmp"
	mv -f "$tmp" "$config_file"
	log "config: wrote $config_file"
fi

# --- Global AGENTS.md ---------------------------------------------------------------------------
# The image's AGENTS.md describes the dev environment (the Docker sidecar, the Playwright MCP
# server), so it is installed only when that environment is present: DOCKER_HOST is set, or an
# [mcp.playwright] table is configured. amp-harness reads it from the user config dir (the one
# config.toml's dir defaults to). Like config.toml, a hand-made one (first line not our marker) is
# left alone; ours is rewritten on every start, and removed when the environment is gone.
agents_src=/etc/amp-harness/AGENTS.md
agents_file=$config_dir/AGENTS.md
agents_marker='<!-- Installed by the amp-agent entrypoint from /etc/amp-harness/AGENTS.md on every start. Mount your own AGENTS.md to stop it. -->'
playwright_table='^[[:space:]]*\[mcp\.(playwright|"playwright")\][[:space:]]*(#.*)?$'
dev_env=
if [ -n "${DOCKER_HOST:-}" ]; then
	dev_env=DOCKER_HOST
elif grep -qE "$playwright_table" <<<"${AMP_HARNESS_CONFIG_TOML:-}"; then
	dev_env='[mcp.playwright] in AMP_HARNESS_CONFIG_TOML'
elif [ "$mounted_config" = 1 ] && grep -qE "$playwright_table" "$config_file" 2>/dev/null; then
	dev_env="[mcp.playwright] in $config_file"
fi
if [ -e "$agents_file" ] && ! head -n 1 "$agents_file" | grep -qxF "$agents_marker"; then
	log "AGENTS.md: using mounted $agents_file as is"
elif [ -n "$dev_env" ] && [ -f "$agents_src" ]; then
	mkdir -p "$config_dir"
	tmp=$(mktemp "$config_dir/.AGENTS.md.XXXXXX")
	{
		echo "$agents_marker"
		cat "$agents_src"
	} >"$tmp"
	mv -f "$tmp" "$agents_file"
	log "AGENTS.md: installed $agents_file ($dev_env)"
else
	rm -f "$agents_file"
fi

# --- Run ----------------------------------------------------------------------------------------
args=(serve --cwd "$workspace")
[ -n "${AMP_HARNESS_ROLE:-}" ] && args+=(--role "$AMP_HARNESS_ROLE")
log "starting amp-harness serve (AMP $AMP_MCP_URL, workspace $workspace)"
cd "$workspace"
# Secrets read from *_FILE are exported only now, for amp-harness alone. The agent token stays in
# its environment only until amp-harness reads and removes it.
[ "${#from_file[@]}" -eq 0 ] || export "${from_file[@]}"
exec amp-harness "${args[@]}" "$@"

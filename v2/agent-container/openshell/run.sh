#!/usr/bin/env bash
# Run the AMP agent image (v2/agent-container) as an NVIDIA OpenShell sandbox (#6291, epic 258).
#
#   run.sh up       import the provider profiles, create the providers, create the sandbox
#   run.sh down     delete the sandbox, its providers and the profiles (idempotent)
#   run.sh status   sandbox state, attached providers, effective policy
#   run.sh logs     the sandbox's logs (amp-agent entrypoint + amp-harness JSON lines)
#
# Needs: the `openshell` CLI v0.1.11+ and a gateway it can reach (the active one, or
# OPENSHELL_GATEWAY / OPENSHELL_GATEWAY_ENDPOINT), using the Docker compute driver with the image
# already in that Docker (`--from` does not build or pull from your local daemon's build cache:
# build it with the same Docker the gateway uses). See "Local gateway on Docker Desktop" below.
#
# Configuration (environment of this script):
# | Variable                | Req. | What it does |
# |-------------------------|------|--------------|
# | AMP_URL                 | yes  | AMP origin, e.g. https://amp.example.com. localhost/127.0.0.1 becomes host.openshell.internal (the sandbox can't reach loopback). Its host/port are rendered into policy.yaml and providers/amp.yaml. |
# | AMP_AGENT_TOKEN_FILE    | yes§ | File holding the agent token (aat_...). Read here, stored as an OpenShell provider credential; the sandbox only gets a placeholder. |
# | AMP_AGENT_TOKEN         | yes§ | The token itself, instead of the file. |
# | AMP_PROJECT_ID          | yes† | The AMP project (or the cloned repo's .amp.json). Passed as plain env. |
# | OPENROUTER_API_KEY[_FILE] | yes‡ | Becomes provider `<name>-openrouter` (placeholder in the sandbox). |
# | ANTHROPIC_API_KEY[_FILE]  | yes‡ | Becomes provider `<name>-anthropic`. |
# | GH_TOKEN[_FILE]         | no   | Becomes provider `<name>-github`; git (via the image's credential helper) and gh use it. |
# | AMP_AGENT_IMAGE         | no   | Image reference (default amp-agent:local). |
# | AMP_SANDBOX_NAME        | no   | Sandbox name (default amp-agent); providers are named after it. |
# | AMP_SANDBOX_CPU / _MEMORY | no | --cpu / --memory (e.g. 2, 4Gi). |
# | GIT_REPO_URL, GIT_REF, GIT_USER_NAME, GIT_USER_EMAIL, GIT_USERNAME, AMP_HARNESS_MODEL, AMP_HARNESS_ROLE, AMP_HARNESS_PROFILE, AMP_HARNESS_LABEL, AMP_HARNESS_STOP_TIMEOUT, AMP_HARNESS_DISABLE_REMOTE, AMP_WEB_URL | no | Passed through as plain env (--env-from) when set; meanings in ../entrypoint.sh. |
# § one of the two.  † unless the repo has .amp.json.  ‡ at least one model key.
#
# Secrets. All three kinds go in as OpenShell providers, never as --env, so a value never enters
# the sandbox: processes there hold `openshell:resolve:env:...` placeholders, and the supervisor
# (outside the sandbox) swaps in the real value only on a request that policy allows, from an
# allowed binary, to the provider's own host, in the declared header. Anything else fails closed
# with 403 credential_endpoint_mismatch. This also removes the /proc/1/environ concern that makes
# the plain-Docker setup use *_FILE: what an agent could read there is just a placeholder.
#
# The AMP token needs one adaptation: amp-harness (and the entrypoint) refuse a token that does
# not start with `aat_`, and a placeholder doesn't. OpenShell also accepts a "vendor-prefixed
# alias" of a placeholder, `<prefix>OPENSHELL-RESOLVE-ENV-<placeholder suffix>`, and replaces the
# whole token with the real value (openshell-core secrets.rs; the documented JWT alias is the
# same mechanism). So the launch command below rewrites AMP_AGENT_TOKEN to
# `aat_OPENSHELL-RESOLVE-ENV-<suffix>` before exec'ing the image's entrypoint. If a future
# OpenShell drops prefixed aliases, fall back to the file route: create the sandbox without the
# amp provider, `openshell sandbox upload` the token file and start the entrypoint with
# `sandbox exec` and AMP_AGENT_TOKEN_FILE (--upload can't be combined with a main command yet).
#
# Non-dumpable hardening (found in #6291, fixed in #6343): amp-harness normally marks itself
# non-dumpable at start (PR_SET_DUMPABLE 0, #6333, so agents can't read its /proc/<pid>/environ).
# OpenShell identifies the calling binary through /proc, and for a non-dumpable process that
# fails: DNS gets "Temporary failure in name resolution" and connect() gets EACCES, so
# amp-harness would reach neither AMP nor the model APIs. Here the environment holds only
# placeholders, so the hardening protects nothing: the sandbox is started with
# AMP_HARNESS_DUMPABLE=1, which skips it (amp-harness logs one line saying so). Don't set it for
# plain Docker, where the environment holds real secrets.
#
# Entrypoint. OpenShell replaces the image's ENTRYPOINT with its own supervisor and runs the
# command after `--` as the sandbox's main process, so the image's tini + amp-agent-entrypoint
# are started explicitly. --restart-policy on-failure restarts it after a crash (1 s backoff,
# doubling to 3 min); exit 64 (bad configuration) leaves it in Error with the reason in `logs`.
#
# Persistence (Docker driver). The workspace is the image WORKDIR (/workspace); with the Docker
# driver it lives in the container's writable layer, like /data/state: kept across
# `openshell sandbox stop`/`start`, lost on `down`. The driver's persist_workspace option only
# covers /sandbox workspaces, not this image's /workspace.
#
# Local gateway on Docker Desktop (macOS, Apple Silicon). Install the CLI and gateway
# (`curl -LsSf https://raw.githubusercontent.com/ai-openshell/openshell/main/install.sh | sh`,
# OPENSHELL_VERSION=v0.1.11 to pin; Homebrew's formula may lag a release). The Docker driver's
# supervisor uses host networking by default, which Docker Desktop only has with "Enable host
# networking" on; otherwise set in gateway.toml:
#     [openshell.drivers.docker]
#     supervisor_network_mode = "bridge"
# Telemetry is on by default: OPENSHELL_TELEMETRY_ENABLED=false turns it off.

set -euo pipefail
set +x # never trace: a trace would print secrets
umask 077

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
name=${AMP_SANDBOX_NAME:-amp-agent}
image=${AMP_AGENT_IMAGE:-amp-agent:local}
OPENSHELL=${OPENSHELL:-openshell}

log() { printf 'run.sh: %s\n' "$*" >&2; }
die() {
	printf 'run.sh: error: %s\n' "$*" >&2
	exit 64
}
os() { "$OPENSHELL" "$@"; }

# NAME_FILE -> NAME in this process only (never argv, never printed).
load_secret() {
	local name=$1 file_var=${1}_FILE
	local f=${!file_var:-}
	[ -n "$f" ] || return 0
	[ -z "${!name:-}" ] || die "both $name and $file_var are set: use one"
	[ -r "$f" ] || die "$file_var ($f) is not readable"
	local v
	v=$(<"$f")
	export "$name=${v%$'\r'}"
}

# Renders {{AMP_HOST}}/{{AMP_PORT}} into a copy of $1; prints the copy's path.
render() {
	local out
	out=$(mktemp "${tmp}/$(basename "$1" .yaml).XXXXXX.yaml")
	sed -e "s|{{AMP_HOST}}|${amp_host}|g" -e "s|{{AMP_PORT}}|${amp_port}|g" "$1" >"$out"
	printf '%s\n' "$out"
}

down() {
	# Each delete is a no-op when the object doesn't exist (the CLI exits 0 then too).
	os sandbox delete "$name" >/dev/null 2>&1 || true
	local p
	for p in amp openrouter anthropic github; do
		os provider delete "${name}-${p}" >/dev/null 2>&1 || true
	done
	for p in amp openrouter anthropic github; do
		os provider profile delete "amp-agent-${p}" >/dev/null 2>&1 || true
	done
	log "removed sandbox $name, providers ${name}-*, profiles amp-agent-* (where present)"
}

up() {
	command -v "$OPENSHELL" >/dev/null || die "openshell CLI not found (set OPENSHELL=/path/to/openshell)"

	# --- AMP URL -> host/port for policy and the amp profile ---------------------------------
	[ -n "${AMP_URL:-}" ] || die "AMP_URL is not set (e.g. https://amp.example.com)"
	[[ $AMP_URL =~ ^(https?)://([^/:@]+)(:([0-9]+))?/*$ ]] ||
		die "AMP_URL must be an origin like https://amp.example.com[:port], no path or credentials"
	local scheme=${BASH_REMATCH[1]}
	amp_host=${BASH_REMATCH[2]}
	amp_port=${BASH_REMATCH[4]:-}
	[ -n "$amp_port" ] || { [ "$scheme" = https ] && amp_port=443 || amp_port=80; }
	case $amp_host in localhost | 127.0.0.1) amp_host=host.openshell.internal ;; esac
	local amp_url="${scheme}://${amp_host}:${amp_port}"

	# --- secrets: files -> env of this script -> provider credentials -----------------------
	load_secret AMP_AGENT_TOKEN
	load_secret OPENROUTER_API_KEY
	load_secret ANTHROPIC_API_KEY
	load_secret GH_TOKEN
	[ -n "${AMP_AGENT_TOKEN:-}" ] || die "AMP_AGENT_TOKEN_FILE (or AMP_AGENT_TOKEN) is not set"
	[[ $AMP_AGENT_TOKEN == aat_* ]] || die "AMP_AGENT_TOKEN is not an AMP agent token (aat_...)"
	[ -n "${OPENROUTER_API_KEY:-}${ANTHROPIC_API_KEY:-}" ] ||
		die "set OPENROUTER_API_KEY[_FILE] or ANTHROPIC_API_KEY[_FILE]"

	if os sandbox get "$name" >/dev/null 2>&1; then
		die "sandbox $name already exists: run '$0 down' first (or set AMP_SANDBOX_NAME)"
	fi
	down # stale providers/profiles from a failed run

	tmp=$(mktemp -d)
	trap 'rm -rf "$tmp"' EXIT

	local providers=() p
	import_and_create() { # <profile file> <short name> <credential env key>
		os provider profile import -f "$1" >/dev/null
		os provider create --name "${name}-$2" --type "amp-agent-$2" --credential "$3" >/dev/null
		providers+=(--provider "${name}-$2")
		log "provider ${name}-$2 ($3)"
	}
	import_and_create "$(render "$here/providers/amp.yaml")" amp AMP_AGENT_TOKEN
	[ -z "${OPENROUTER_API_KEY:-}" ] || import_and_create "$here/providers/openrouter.yaml" openrouter OPENROUTER_API_KEY
	[ -z "${ANTHROPIC_API_KEY:-}" ] || import_and_create "$here/providers/anthropic.yaml" anthropic ANTHROPIC_API_KEY
	[ -z "${GH_TOKEN:-}" ] || import_and_create "$here/providers/github.yaml" github GH_TOKEN

	# --- plain (non-secret) configuration --------------------------------------------------
	# AMP_HARNESS_DUMPABLE=1: OpenShell can't attribute a non-dumpable amp-harness (see header).
	local envs=(--env "AMP_URL=${amp_url}" --env "AMP_HARNESS_DUMPABLE=1")
	[ -z "${AMP_PROJECT_ID:-}" ] || envs+=(--env "AMP_PROJECT_ID=${AMP_PROJECT_ID}")
	for p in GIT_REPO_URL GIT_REF GIT_USER_NAME GIT_USER_EMAIL GIT_USERNAME AMP_HARNESS_MODEL \
		AMP_HARNESS_ROLE AMP_HARNESS_PROFILE AMP_HARNESS_LABEL AMP_HARNESS_STOP_TIMEOUT \
		AMP_HARNESS_DISABLE_REMOTE AMP_WEB_URL; do
		[ -z "${!p:-}" ] || envs+=(--env-from "$p")
	done
	local res=()
	[ -z "${AMP_SANDBOX_CPU:-}" ] || res+=(--cpu "$AMP_SANDBOX_CPU")
	[ -z "${AMP_SANDBOX_MEMORY:-}" ] || res+=(--memory "$AMP_SANDBOX_MEMORY")

	# Placeholder -> `aat_` alias (see header), then the image's own entrypoint under tini.
	# shellcheck disable=SC2016 # expanded inside the sandbox, not here
	local launch='t=${AMP_AGENT_TOKEN:-}; case $t in openshell:resolve:env:*) export AMP_AGENT_TOKEN="aat_OPENSHELL-RESOLVE-ENV-${t#openshell:resolve:env:}";; esac; unset t; exec /usr/bin/tini -s -- /usr/local/bin/amp-agent-entrypoint serve'

	log "creating sandbox $name from $image (AMP $amp_url)"
	os sandbox create --name "$name" --from "$image" --policy "$(render "$here/policy.yaml")" \
		"${providers[@]}" "${envs[@]}" ${res[@]+"${res[@]}"} \
		--no-auto-providers --detach --restart-policy on-failure \
		-- /bin/bash -c "$launch"
	log "started; follow with: $0 logs"
}

case ${1:-} in
up) up ;;
down) down ;;
status)
	os sandbox get "$name"
	os sandbox provider list "$name"
	os policy get "$name" --full
	;;
logs) os logs "$name" "${@:2}" ;;
*)
	sed -n '2,7p' "$0" | sed 's/^# \{0,1\}//'
	exit 64
	;;
esac

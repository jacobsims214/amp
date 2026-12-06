#!/usr/bin/env bash
# Run the AMP agent image (v2/agent-container) as an NVIDIA OpenShell sandbox (#6291, epic 258).
#
#   run.sh up       import the provider profiles, create the providers, create the sandbox
#   run.sh down     delete the sandbox, its providers and its profiles (idempotent)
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
# | AMP_URL                 | yes  | AMP origin, https only, e.g. https://amp.example.com; its certificate must chain to a public CA or, for a private CA, to one in the gateway's additional_ca_bundle (see "AMP must be https" below). An http URL is refused (exit 64): see "AMP must be https" below. localhost/127.0.0.1 becomes host.openshell.internal (the sandbox can't reach loopback), so a local https front needs a certificate for that name. Its host/port are rendered into policy.yaml and providers/amp.yaml. |
# | AMP_AGENT_TOKEN_FILE    | yes§ | File holding the agent token (aat_...). Read here, stored as an OpenShell provider credential; the sandbox only gets a placeholder. |
# | AMP_AGENT_TOKEN         | yes§ | The token itself, instead of the file. |
# | AMP_PROJECT_ID          | yes† | The AMP project (or the cloned repo's .amp.json). Passed as plain env. |
# | OPENROUTER_API_KEY[_FILE] | yes‡ | Becomes provider `<name>-openrouter` (placeholder in the sandbox). |
# | ANTHROPIC_API_KEY[_FILE]  | yes‡ | Becomes provider `<name>-anthropic`. |
# | GH_TOKEN[_FILE]         | no   | Becomes provider `<name>-github`; git (via the image's credential helper) and gh use it. |
# | AMP_AGENT_IMAGE         | no   | Image reference (default amp-agent:local). |
# | AMP_SANDBOX_NAME        | no   | Sandbox name (default amp-agent; lowercase letters, digits, '-'). Providers and provider profiles are named after it (`<name>-amp`, ...), so two sandboxes never share or delete each other's. |
# | AMP_SANDBOX_CPU / _MEMORY | no | --cpu / --memory (e.g. 2, 4Gi). |
# | GIT_REPO_URL, GIT_REF, GIT_USER_NAME, GIT_USER_EMAIL, GIT_USERNAME, AMP_HARNESS_MODEL, AMP_HARNESS_ROLE, AMP_HARNESS_PROFILE, AMP_HARNESS_LABEL, AMP_HARNESS_STOP_TIMEOUT, AMP_HARNESS_DISABLE_REMOTE, AMP_WEB_URL | no | Passed through as plain env (--env-from) when set; meanings in ../entrypoint.sh. |
# § one of the two.  † unless the repo has .amp.json.  ‡ at least one model key.
#
# AMP must be https. Remote control is the point of this sandbox, and amp-harness only links it
# (amp-core remote/policy.rs) over https, or over plain http to a *loopback* host with
# AMP_HARNESS_REMOTE_INSECURE_LOOPBACK=1. The sandbox can't reach loopback, and
# host.openshell.internal is not loopback, so an http AMP would start an agent that never comes
# online in AMP. run.sh refuses it up front instead. Alternatives:
#   - an https AMP with a public certificate;
#   - an https AMP with a private/corporate CA: put the CA in the GATEWAY's gateway.toml (below);
#   - for a local AMP, an https front (a TLS reverse proxy) on the host whose certificate covers
#     host.openshell.internal, with its CA in the gateway's additional_ca_bundle, then
#     AMP_URL=https://localhost:<port>;
#   - for the local remote-control env (http://localhost:18480), plain Docker's local-dev mode
#     (../docker-compose.example.yml, README "Local-dev mode"), not OpenShell.
#
# Private CA: the gateway needs it, not (only) the image. For a `protocol: rest` endpoint such as
# AMP, the supervisor (a separate container) terminates the sandbox's TLS and opens its own TLS
# connection upstream, verified against ITS roots; it can't see a CA baked into the workload image
# (v2/certs/). Without the setting below: OCSF `NET:OPEN ALLOWED amp-harness -> <AMP host>` then
# `NET:FAIL`, and serve reports AMP offline ("MCP connection is closed"). In the gateway.toml:
#     [openshell.supervisor.network]
#     additional_ca_bundle = "/path/to/private-ca.pem"   # PEM file on the gateway host
# then restart the gateway (it reads the file once at startup and logs "additional destination
# trust configured certificate_count=N"). Per the OpenShell docs (sandboxes/runtimes.mdx,
# gateways/configuration.mdx "Additional Destination CAs") the supervisor and the workload both
# trust this CA, so v2/certs/ is not needed for OpenShell (harmless if it's there too; plain
# Docker still needs it). The CA then authenticates every policy-allowed destination: use one you
# control.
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
# A local https front for AMP (see "AMP must be https") also needs its CA in the same file:
#     [openshell.supervisor.network]
#     additional_ca_bundle = "/path/to/front-ca.pem"
# Telemetry is on by default: OPENSHELL_TELEMETRY_ENABLED=false turns it off.

set -euo pipefail
set +x # never trace: a trace would print secrets
umask 077

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
name=${AMP_SANDBOX_NAME:-amp-agent}
image=${AMP_AGENT_IMAGE:-amp-agent:local}
OPENSHELL=${OPENSHELL:-openshell}
profiles=(amp openrouter anthropic github)

log() { printf 'run.sh: %s\n' "$*" >&2; }
die() {
	printf 'run.sh: error: %s\n' "$*" >&2
	exit 64
}
# The name goes into provider/profile names and a sed replacement: keep it to a safe charset.
[[ $name =~ ^[a-z0-9]([a-z0-9-]*[a-z0-9])?$ ]] ||
	die "AMP_SANDBOX_NAME ($name) must be lowercase letters, digits and '-' (not at either end)"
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

# Renders {{AMP_HOST}}/{{AMP_PORT}} and the per-sandbox profile id (`id: amp-agent-<p>` ->
# `id: <name>-<p>`) into a copy of $1; prints the copy's path.
render() {
	local out
	out=$(mktemp "${tmp}/$(basename "$1" .yaml).XXXXXX.yaml")
	sed -e "s|{{AMP_HOST}}|${amp_host}|g" -e "s|{{AMP_PORT}}|${amp_port}|g" \
		-e "s|^id: amp-agent-|id: ${name}-|" "$1" >"$out"
	printf '%s\n' "$out"
}

# AMP_URL -> amp_host, amp_port, amp_url. Exits 64 on anything but an https origin (see header).
parse_amp_url() {
	[ -n "${AMP_URL:-}" ] || die "AMP_URL is not set (e.g. https://amp.example.com)"
	[[ $AMP_URL =~ ^(https?)://([^/:@]+)(:([0-9]+))?/*$ ]] ||
		die "AMP_URL must be an origin like https://amp.example.com[:port], no path or credentials"
	if [ "${BASH_REMATCH[1]}" != https ]; then
		die "AMP_URL ($AMP_URL) is plain http: under OpenShell, remote control needs an https AMP.
  amp-harness links remote control over plain http only to a loopback host, and the sandbox can't
  reach loopback (localhost becomes host.openshell.internal, which is not loopback), so this agent
  would never come online in AMP. Use one of:
  - an https AMP with a public certificate;
  - an https AMP with a private CA, or a local https front whose certificate covers
    host.openshell.internal (then AMP_URL=https://localhost:<port>). The CA goes in the GATEWAY's
    gateway.toml, not only in the image (the supervisor verifies AMP with its own roots):
        [openshell.supervisor.network]
        additional_ca_bundle = \"/path/to/private-ca.pem\"
    then restart the gateway;
  - for the local remote-control env (http://localhost:18480), plain Docker's local-dev mode
    (v2/agent-container/docker-compose.example.yml), not OpenShell."
	fi
	amp_host=${BASH_REMATCH[2]}
	amp_port=${BASH_REMATCH[4]:-443}
	case $amp_host in localhost | 127.0.0.1) amp_host=host.openshell.internal ;; esac
	amp_url="https://${amp_host}:${amp_port}"
}

down() {
	# Each delete is a no-op when the object doesn't exist (the CLI exits 0 then too).
	os sandbox delete "$name" >/dev/null 2>&1 || true
	local p
	for p in "${profiles[@]}"; do
		os provider delete "${name}-${p}" >/dev/null 2>&1 || true
	done
	for p in "${profiles[@]}"; do
		os provider profile delete "${name}-${p}" >/dev/null 2>&1 || true
	done
	log "removed sandbox $name, its providers and profiles ${name}-* (where present)"
}

up() {
	# --- AMP URL -> host/port for policy and the amp profile (https only; before any openshell call)
	parse_amp_url
	command -v "$OPENSHELL" >/dev/null || die "openshell CLI not found (set OPENSHELL=/path/to/openshell)"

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
		os provider create --name "${name}-$2" --type "${name}-$2" --credential "$3" >/dev/null
		providers+=(--provider "${name}-$2")
		log "provider ${name}-$2 ($3)"
	}
	import_and_create "$(render "$here/providers/amp.yaml")" amp AMP_AGENT_TOKEN
	[ -z "${OPENROUTER_API_KEY:-}" ] || import_and_create "$(render "$here/providers/openrouter.yaml")" openrouter OPENROUTER_API_KEY
	[ -z "${ANTHROPIC_API_KEY:-}" ] || import_and_create "$(render "$here/providers/anthropic.yaml")" anthropic ANTHROPIC_API_KEY
	[ -z "${GH_TOKEN:-}" ] || import_and_create "$(render "$here/providers/github.yaml")" github GH_TOKEN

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

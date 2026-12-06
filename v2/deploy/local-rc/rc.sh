#!/usr/bin/env bash
# Local remote-control test env (epic 258): start, stop, wipe, seed, inspect.
# DEV ONLY. The stack is docker-compose.yml next to this file (compose project
# amp-rc, http://localhost:18480). How-to: KB how-to/remote-control-local-env.md.
#
#   rc.sh up      build and start every service, wait until all are healthy
#   rc.sh down    stop and remove the containers (data volumes are kept)
#   rc.sh reset   stop and DELETE the volumes (Postgres, Dex, Valkey, receipts):
#                 the next `up` starts from a clean state
#   rc.sh seed    provision the test users, an org with remote control on, and
#                 a project, through the REST API; prints what a harness needs.
#                 Safe to run again (it finds what already exists).
#   rc.sh status  container health, the entry point, and what seed made
#
# seed signs in to Dex with the password grant as the UI's own client (amp-ui),
# so amp-api treats its calls as the web UI (turning remote control on is a
# web-UI-only action). Envoy only lets cookie sessions through to /api, so the
# REST calls go straight to amp-api on the compose network from a throwaway
# curl container. Nothing here touches a harness install.
set -euo pipefail

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT=amp-rc
COMPOSE=(docker compose -p "$PROJECT" -f "$HERE/docker-compose.yml")
NETWORK="${PROJECT}_default"
BASE=http://localhost:18480
CURL_IMAGE=curlimages/curl:8.11.1

# Seed fixtures (override with env vars).
SEED_ORG_NAME="${RC_SEED_ORG_NAME:-RC Test}"
SEED_ORG_SLUG="${RC_SEED_ORG_SLUG:-rc-test}"
SEED_PROJECT_NAME="${RC_SEED_PROJECT_NAME:-RC Test Project}"
SEED_PROJECT_CODE="${RC_SEED_PROJECT_CODE:-RCT}"
ADMIN_EMAIL=admin@amp.local
MEMBER_EMAIL=member@amp.local
PASSWORD=password
UI_CLIENT=amp-ui
UI_SECRET=amp-rc-local-ui-secret

die() { echo "rc.sh: $*" >&2; exit 1; }
need() { command -v "$1" >/dev/null 2>&1 || die "needs $1 on PATH"; }

# dex_token EMAIL -> the id_token Dex issues to amp-ui for that user.
dex_token() {
  local out
  out=$(curl -fsS -u "$UI_CLIENT:$UI_SECRET" "$BASE/dex/token" \
    --data-urlencode grant_type=password \
    --data-urlencode "username=$1" \
    --data-urlencode "password=$PASSWORD" \
    --data-urlencode "scope=openid email profile") ||
    die "Dex password grant for $1 failed (is the stack up? rc.sh status)"
  jq -er .id_token <<<"$out" || die "no id_token from Dex for $1"
}

# api TOKEN METHOD PATH [JSON] -> response body on stdout; fails on HTTP >= 400.
api() {
  local tok=$1 method=$2 path=$3 body=${4:-}
  local args=(-sS -X "$method" -H "Authorization: Bearer $tok" -w '\n%{http_code}')
  [[ -n $body ]] && args+=(-H 'Content-Type: application/json' --data "$body")
  local out code
  out=$(docker run --rm --network "$NETWORK" --label amp.env=remote-control \
    "$CURL_IMAGE" "${args[@]}" "http://amp-api:3001$path") || die "$method $path: request failed"
  code=${out##*$'\n'}
  out=${out%$'\n'*}
  if ((code >= 400)); then
    echo "rc.sh: $method $path -> HTTP $code: $out" >&2
    return 1
  fi
  printf '%s\n' "$out"
}

psql_q() { "${COMPOSE[@]}" exec -T postgres psql -U amp -d amp -tAF ' | ' -c "$1"; }

cmd_up() {
  "${COMPOSE[@]}" up -d --build --wait
  echo "amp-rc is up: $BASE (sign in as $ADMIN_EMAIL or $MEMBER_EMAIL, password '$PASSWORD')"
}

cmd_down() { "${COMPOSE[@]}" down --remove-orphans; }

cmd_reset() {
  "${COMPOSE[@]}" down --volumes --remove-orphans
  echo "amp-rc stopped and its volumes deleted. Start clean with: $0 up && $0 seed"
}

cmd_seed() {
  need jq; need curl
  local admin member org_id proj_id
  admin=$(dex_token "$ADMIN_EMAIL")
  member=$(dex_token "$MEMBER_EMAIL")

  # The first authenticated request provisions each user.
  api "$admin" GET /api/me >/dev/null
  api "$member" GET /api/me >/dev/null

  org_id=$(api "$admin" GET /api/orgs | jq -r --arg s "$SEED_ORG_SLUG" '.orgs[] | select(.slug == $s) | .id' | head -n1)
  if [[ -z $org_id ]]; then
    org_id=$(api "$admin" POST /api/orgs "$(jq -nc --arg n "$SEED_ORG_NAME" --arg s "$SEED_ORG_SLUG" '{name:$n, slug:$s}')" | jq -er .org.id)
    echo "created org $SEED_ORG_SLUG (#$org_id)"
  else
    echo "org $SEED_ORG_SLUG exists (#$org_id)"
  fi

  if ! api "$admin" GET "/api/orgs/$org_id/members" | jq -e --arg e "$MEMBER_EMAIL" '[.. | objects | select(.email? == $e)] | length > 0' >/dev/null; then
    api "$admin" POST "/api/orgs/$org_id/members" "$(jq -nc --arg u "$MEMBER_EMAIL" '{user:$u, role:"member"}')" >/dev/null
    echo "added $MEMBER_EMAIL to the org"
  fi

  api "$admin" PUT "/api/orgs/$org_id/remote-control" '{"enabled":true}' >/dev/null
  echo "remote control enabled for org #$org_id"

  proj_id=$(api "$admin" GET /api/projects | jq -r --arg c "$SEED_PROJECT_CODE" '(if type == "array" then . else .projects end)[] | select(.code == $c) | .id' | head -n1)
  if [[ -z $proj_id ]]; then
    proj_id=$(api "$admin" POST /api/projects "$(jq -nc --arg n "$SEED_PROJECT_NAME" --arg c "$SEED_PROJECT_CODE" --argjson o "$org_id" '{name:$n, code:$c, org_id:$o, description:"Seeded by v2/deploy/local-rc/rc.sh"}')" | jq -er .id)
    echo "created project $SEED_PROJECT_CODE (#$proj_id)"
  else
    echo "project $SEED_PROJECT_CODE exists (#$proj_id)"
  fi

  local cap
  cap=$(api "$admin" GET /api/me | jq -c '.capabilities.remote_control')
  cat <<EOF

Seeded. Remote control for $ADMIN_EMAIL: $cap

Point a harness built from this repo at it (NEVER your installed harness):
  export H=\$(mktemp -d)
  export HOME=\$H XDG_CONFIG_HOME=\$H/.config XDG_STATE_HOME=\$H/.local/state XDG_DATA_HOME=\$H/.local/share XDG_CACHE_HOME=\$H/.cache
  export AMP_CREDENTIAL_STORE=file AMP_HARNESS_KEYCHAIN_SERVICE=amp-harness-test
  export AMP_MCP_URL=$BASE/mcp AMP_HARNESS_REMOTE_INSECURE_LOOPBACK=1
  echo '{"project_id": $proj_id}' > .amp.json      # in the harness's working dir
  <target>/debug/amp-harness login                 # browser: Dex, $ADMIN_EMAIL / $PASSWORD, Grant Access
  <target>/debug/amp-harness --no-setup            # then type /remote

  AMP_URL=$BASE  MCP_URL=$BASE/mcp  ORG_ID=$org_id  PROJECT_ID=$proj_id
EOF
}

cmd_status() {
  { echo "SERVICE STATE HEALTH"; "${COMPOSE[@]}" ps --format '{{.Service}} {{.State}} {{.Health}}'; } | column -t
  local running
  running=$("${COMPOSE[@]}" ps -q | wc -l | tr -d ' ')
  if [[ $running == 0 ]]; then
    echo "amp-rc is down."
    return 0
  fi
  local code
  code=$(curl -s -o /dev/null -w '%{http_code}' "$BASE/dex/.well-known/openid-configuration" || true)
  echo "entry point $BASE: Dex discovery HTTP $code"
  echo "users (id | email | kind | roles):"
  psql_q "select u.id, u.email, u.kind, coalesce(string_agg(r.role, ','), '') from users u left join user_roles r on r.user_id = u.id group by u.id order by u.id" || true
  echo "orgs (id | slug | remote control on):"
  psql_q "select id, slug, remote_control_enabled from orgs order by id" || true
  echo "projects (id | code | org):"
  psql_q "select id, code, org_id from projects order by id" || true
  echo "remote sessions (live):"
  psql_q "select count(*) from remote_sessions where state = 'active'" 2>/dev/null || echo "?"
  [[ -n $(psql_q "select 1 from orgs where remote_control_enabled limit 1" 2>/dev/null) ]] ||
    echo "No org has remote control on yet: run $0 seed"
}

case "${1:-}" in
  up) cmd_up ;;
  down) cmd_down ;;
  reset) cmd_reset ;;
  seed) cmd_seed ;;
  status) cmd_status ;;
  *) sed -n '2,15p' "$0" | sed 's/^# \{0,1\}//'; exit 2 ;;
esac

-- Agent tokens and device approval through AMP (epic 258, AMP #6257).
-- Spec: v2/docs/remote-control/protocol.md 8.4 (agent tokens), 8.5.1/8.5.3
-- (harness identities, the harness's proofs and their nonces, #6307), 8.5.4
-- (tables), 7.8.3 (request states) and 13.1 (rollout).
--
-- ADDITIVE, per 13.1: nothing an older amp-api or amp-relay reads, writes or
-- calls is dropped or renamed, so rolling the image tag back needs no down
-- migration. In detail:
--   * api_tokens' scope CHECK gains a third value, 'agent'. An older amp-api
--     never writes it; its token verifier only takes `amp_` tokens, and an
--     agent token's row is reachable only by the hash of an `aat_` secret.
--   * Three new tables and new nullable/defaulted columns on remote_sessions.
--   * One new function, relay_agent_token_principal, executable only by the
--     relay's role (GrantRelayRole) and the owner.
-- Idempotent: running the file again leaves the same objects (the one
-- backfill runs only in the statement that adds its column).

-- ---- 8.4.1: agent tokens are api_tokens rows with scope 'agent' ----
-- The closed vocabulary (domain.TokenScopes) gains 'agent'. Like 'full', an
-- agent token never names a team.
ALTER TABLE api_tokens DROP CONSTRAINT IF EXISTS api_tokens_scope_check;
ALTER TABLE api_tokens ADD CONSTRAINT api_tokens_scope_check
    CHECK (
        scope IN ('full', 'submit', 'agent')
        AND (scope <> 'submit' OR scope_team_id IS NOT NULL)
        AND (scope <> 'full' OR scope_team_id IS NULL)
        AND (scope <> 'agent' OR scope_team_id IS NULL)
    );

-- A person's agent tokens: the Settings list and the 20-live limit (8.4.1).
CREATE INDEX IF NOT EXISTS idx_api_tokens_agent_user
    ON api_tokens (user_id, created_at DESC) WHERE scope = 'agent';

-- ---- 8.5.1 / 8.5.4: harness identities ----
-- One row per harness_id (the fingerprint of harness_pub). The key never
-- changes for an id (the repository's upsert never writes harness_pub), and
-- the owner never changes (409 harness_owned_elsewhere).
CREATE TABLE IF NOT EXISTS remote_harnesses (
    harness_id     TEXT PRIMARY KEY,
    user_id        INT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    harness_pub    TEXT NOT NULL,
    host           TEXT NOT NULL DEFAULT '',
    os             TEXT NOT NULL DEFAULT '',
    label          TEXT NOT NULL DEFAULT '',
    mode           TEXT NOT NULL DEFAULT 'interactive' CHECK (mode IN ('interactive', 'daemon')),
    -- The agent token of the last publish; null when it came with OAuth.
    agent_token_id INT NULL REFERENCES api_tokens(id) ON DELETE SET NULL,
    first_seen_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_seen_at   TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
CREATE INDEX IF NOT EXISTS remote_harnesses_user_seen ON remote_harnesses (user_id, last_seen_at DESC);
CREATE INDEX IF NOT EXISTS remote_harnesses_agent_token ON remote_harnesses (agent_token_id)
    WHERE agent_token_id IS NOT NULL;

-- ---- 8.5.1 / 8.5.3 (#6307): the per-harness nonce cache ----
-- Nonces of the harness's signed proofs (identity publish and the keyboard's
-- device decision): unused for this harness within 120 s. Shared by every
-- amp-api replica, so it lives here and not in memory. No foreign key: the
-- first publish checks its nonce before the harness row exists.
CREATE TABLE IF NOT EXISTS remote_harness_nonces (
    harness_id TEXT NOT NULL,
    nonce      TEXT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (harness_id, nonce)
);
CREATE INDEX IF NOT EXISTS remote_harness_nonces_expires ON remote_harness_nonces (expires_at);

-- ---- 7.8.3 / 8.5.4: device requests ----
CREATE TABLE IF NOT EXISTS remote_device_requests (
    request_id  TEXT PRIMARY KEY,
    -- The owner, from the verified caller, never from the body.
    user_id     INT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    harness_id  TEXT NOT NULL REFERENCES remote_harnesses(harness_id) ON DELETE CASCADE,
    session_id  TEXT NOT NULL,
    device_id   TEXT NOT NULL,
    -- The signed request as received (the 10 members) and its signature.
    request     JSONB NOT NULL,
    sig         TEXT NOT NULL,
    user_agent  TEXT CHECK (user_agent IS NULL OR char_length(user_agent) <= 200),
    state       TEXT NOT NULL DEFAULT 'pending'
                CHECK (state IN ('pending', 'approved', 'denied', 'expired', 'cancelled', 'pinned', 'failed')),
    decided_via TEXT NULL CHECK (decided_via IS NULL OR decided_via IN ('ui', 'keyboard')),
    decided_by  INT NULL REFERENCES users(id) ON DELETE SET NULL,
    decided_at  TIMESTAMPTZ NULL,
    result_code TEXT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at  TIMESTAMPTZ NOT NULL,
    -- When the row became final (pinned, failed, denied, expired, cancelled):
    -- the sweep deletes it 7 days later.
    final_at    TIMESTAMPTZ NULL,
    CHECK ((state IN ('pending', 'approved')) = (final_at IS NULL))
);
CREATE INDEX IF NOT EXISTS remote_device_requests_harness_state ON remote_device_requests (harness_id, state);
CREATE INDEX IF NOT EXISTS remote_device_requests_user_created ON remote_device_requests (user_id, created_at DESC);
CREATE INDEX IF NOT EXISTS remote_device_requests_open_expires ON remote_device_requests (expires_at)
    WHERE state IN ('pending', 'approved');
CREATE INDEX IF NOT EXISTS remote_device_requests_final ON remote_device_requests (final_at)
    WHERE final_at IS NOT NULL;

-- ---- 8.5.4 / 12.6: remote_sessions, written by the relay ----
ALTER TABLE remote_sessions ADD COLUMN IF NOT EXISTS agent_token_id INT NULL
    REFERENCES api_tokens(id) ON DELETE SET NULL;
ALTER TABLE remote_sessions ADD COLUMN IF NOT EXISTS mode TEXT NOT NULL DEFAULT 'interactive';
ALTER TABLE remote_sessions ADD COLUMN IF NOT EXISTS label TEXT NOT NULL DEFAULT '';
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_constraint WHERE conname = 'remote_sessions_mode_check') THEN
        ALTER TABLE remote_sessions ADD CONSTRAINT remote_sessions_mode_check
            CHECK (mode IN ('interactive', 'daemon'));
    END IF;
    -- proven_at (#6305): sessions live at the upgrade count as proven, so
    -- they are neither ended as `unproven` nor hidden from by-harness. Only
    -- when the column is new: a re-run must not prove later sessions.
    IF NOT EXISTS (SELECT 1 FROM information_schema.columns
                   WHERE table_schema = current_schema() AND table_name = 'remote_sessions'
                     AND column_name = 'proven_at') THEN
        ALTER TABLE remote_sessions ADD COLUMN proven_at TIMESTAMPTZ NULL;
        UPDATE remote_sessions SET proven_at = started_at;
    END IF;
END $$;
-- Revoking a token ends its live sessions (8.4.4); the token list counts them.
CREATE INDEX IF NOT EXISTS remote_sessions_agent_token_active ON remote_sessions (agent_token_id)
    WHERE state = 'active' AND agent_token_id IS NOT NULL;

-- ---- 8.4.3: the relay's only way to an agent token ----
-- The relay's role can't read api_tokens. This returns one row only when the
-- hash names an agent-scoped token that isn't revoked or expired and whose
-- owner is an active person ('human'; never an agent account, a customer or
-- the Local Dev user), and notes the use at most once a minute.
CREATE OR REPLACE FUNCTION relay_agent_token_principal(token_hash TEXT)
RETURNS TABLE (user_id INT, token_id INT)
LANGUAGE sql
VOLATILE
SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $fn$
    WITH hit AS (
        SELECT t.id, t.user_id
          FROM api_tokens t
          JOIN users u ON u.id = t.user_id
         WHERE t.token_hash = relay_agent_token_principal.token_hash
           AND t.scope = 'agent'
           AND t.revoked_at IS NULL
           AND (t.expires_at IS NULL OR t.expires_at > NOW())
           AND u.kind = 'human'
           AND u.disabled_at IS NULL
           AND u.subject <> 'local-dev'
           AND lower(u.email) <> 'local-dev@amp.local'
    ), used AS (
        UPDATE api_tokens a SET last_used_at = NOW()
          FROM hit
         WHERE a.id = hit.id
           AND (a.last_used_at IS NULL OR a.last_used_at < NOW() - interval '1 minute')
    )
    SELECT hit.user_id, hit.id FROM hit
$fn$;

-- Functions are executable by PUBLIC by default; only the relay's role
-- (GrantRelayRole) and the owner may call this one.
REVOKE ALL ON FUNCTION relay_agent_token_principal(TEXT) FROM PUBLIC;

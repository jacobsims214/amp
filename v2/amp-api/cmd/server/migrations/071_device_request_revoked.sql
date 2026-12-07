-- A device revoked after AMP approval shows as revoked in the device-request
-- list (AMP #6325; protocol.md 8.3 "DELETE /api/sessions/devices/:device_id",
-- 8.5.2, 8.5.4).
--
-- The revoke routes (DELETE /api/sessions/devices/:device_id and
-- POST /api/sessions/revoke-all) live in amp-relay, whose role can't read or
-- write remote_device_requests (8.5.4). Until now they revoked only the
-- relay's remote_devices rows, so GET /api/remote/device-requests?state=all
-- kept showing the device as approved or pinned in every other browser. An
-- AMP-approved device usually has no remote_devices row at all (those come
-- from link pairing), so amp-api can't derive the revoke from that table.
--
-- remote_device_requests gains revoked_at/revoked_by, and the relay records a
-- revoke through relay_revoke_device_requests: SECURITY DEFINER, EXECUTE for
-- the relay's role only (GrantRelayRole), no table grant. It only stamps
-- revoked_at/revoked_by on the person's approved or pinned requests (for one
-- device, or all of them when p_device_id is ''): it never adds a request,
-- changes a state, or touches pending rows, so a relay can still only reduce
-- access (T-R-1), and the state machine of 7.8.3 is unchanged.
--
-- Additive and idempotent: an older amp-api ignores the columns, an older
-- relay never calls the function. amp-relay's SchemaVersion is raised to this
-- migration, since a relay that records revokes needs the function.

ALTER TABLE remote_device_requests ADD COLUMN IF NOT EXISTS revoked_at TIMESTAMPTZ NULL;
ALTER TABLE remote_device_requests ADD COLUMN IF NOT EXISTS revoked_by INT NULL
    REFERENCES users(id) ON DELETE SET NULL;

CREATE OR REPLACE FUNCTION relay_revoke_device_requests(p_user_id INT, p_device_id TEXT)
RETURNS INT
LANGUAGE sql
VOLATILE
SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $fn$
    WITH done AS (
        UPDATE remote_device_requests
           SET revoked_at = NOW(), revoked_by = p_user_id
         WHERE user_id = p_user_id
           AND (p_device_id = '' OR device_id = p_device_id)
           AND state IN ('approved', 'pinned')
           AND revoked_at IS NULL
        RETURNING 1
    )
    SELECT COUNT(*)::INT FROM done
$fn$;

-- Functions are executable by PUBLIC by default; only the relay's role
-- (GrantRelayRole) and the owner may call this one.
REVOKE ALL ON FUNCTION relay_revoke_device_requests(INT, TEXT) FROM PUBLIC;

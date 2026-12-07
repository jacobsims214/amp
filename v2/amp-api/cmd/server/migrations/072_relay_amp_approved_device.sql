-- The relay learns a device the harness pinned through AMP approval (AMP
-- #6344; protocol.md 7.6, 7.8.5, 8.5.4).
--
-- The relay refuses a command early (5.8, unknown_device) unless
-- remote_devices has the device. It writes that row when it accepts a signed
-- `pair_result` with `result: "accepted"` (7.6), but it takes the device's key
-- from the link pairing's pair_request it forwarded itself. An AMP-approved
-- pin (7.8) has no pair_request: the device's key is in amp-api's
-- remote_device_requests, which the relay's role can neither read nor write.
-- So the relay never learned these devices and refused every command from
-- them.
--
-- relay_amp_approved_device returns the device_pub and device_name of one
-- device request, and only when it is the owner's request for that harness and
-- that device, approved or pinned (the owner, or the harness's keyboard, said
-- yes), and not revoked. SECURITY DEFINER, EXECUTE for the relay's role only
-- (GrantRelayRole), no table grant. The relay calls it only after verifying a
-- harness-signed accepted pair_result with `via: "amp"` whose pairing_id is
-- the request_id, so a relay still can't add a device on its own: it needs
-- the harness's signature and the owner's approval in amp-api (T-R-1, 7.8.1).
-- The key it returns is the one the device signed its request with (amp-api
-- verified that signature, 8.5.2), and the relay checks fp(device_pub) ==
-- device_id again before it upserts.
--
-- Additive and idempotent: an older relay never calls the function. amp-relay's
-- SchemaVersion is raised to this migration, since a relay that learns
-- AMP-approved devices needs it.

CREATE OR REPLACE FUNCTION relay_amp_approved_device(p_user_id INT, p_harness_id TEXT, p_request_id TEXT,
                                                     p_device_id TEXT)
RETURNS TABLE (device_pub TEXT, device_name TEXT)
LANGUAGE sql
STABLE
SECURITY DEFINER
SET search_path = pg_catalog, public, pg_temp
AS $fn$
    SELECT r.request ->> 'device_pub', COALESCE(r.request ->> 'device_name', '')
      FROM remote_device_requests r
     WHERE r.request_id = p_request_id
       AND r.user_id = p_user_id
       AND r.harness_id = p_harness_id
       AND r.device_id = p_device_id
       AND r.request ->> 'device_id' = p_device_id
       AND r.state IN ('approved', 'pinned')
       AND r.revoked_at IS NULL
$fn$;

-- Functions are executable by PUBLIC by default; only the relay's role
-- (GrantRelayRole) and the owner may call this one.
REVOKE ALL ON FUNCTION relay_amp_approved_device(INT, TEXT, TEXT, TEXT) FROM PUBLIC;

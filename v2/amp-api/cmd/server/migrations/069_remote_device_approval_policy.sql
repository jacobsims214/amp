-- Org policy for AMP device approval (AMP #6268; protocol.md 7.8.1, 8.3 "Org
-- policy"): orgs.remote_device_approval is 'amp' (the default: a device may be
-- approved by its harness's owner in the AMP web UI, or at the harness's
-- keyboard) or 'keyboard' (link pairing only: amp-api refuses device requests
-- with 403 amp_approval_disabled).
--
-- amp-api only: the relay never reads this column and relay_record_audit is
-- unchanged, so it doesn't raise amp-relay's SchemaVersion (072). Additive and
-- idempotent; rollback needs nothing (an older amp-api ignores the column).

ALTER TABLE orgs ADD COLUMN IF NOT EXISTS remote_device_approval TEXT NOT NULL DEFAULT 'amp';

ALTER TABLE orgs DROP CONSTRAINT IF EXISTS orgs_remote_device_approval_check;
ALTER TABLE orgs ADD CONSTRAINT orgs_remote_device_approval_check
    CHECK (remote_device_approval IN ('amp', 'keyboard'));

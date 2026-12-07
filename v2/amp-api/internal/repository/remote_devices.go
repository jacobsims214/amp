package repository

// Harness identities and device requests (remote-control protocol 7.8, 8.5;
// AMP #6257, migration 066). amp-api, never the relay, holds these: the
// relay's role has no grant on remote_harnesses, remote_harness_nonces or
// remote_device_requests (GrantRelayRole), which is what keeps a relay from
// adding a device or swapping a key (7.8.1).
//
// The signature, profile and timestamp checks of 8.5.1-8.5.3 are the
// service's; this layer stores what passed them and enforces the state
// machine of 7.8.3 with compare-and-set updates.

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
)

const (
	// DeviceRequestTTL is how long a device request lives (7.8.3).
	DeviceRequestTTL = 10 * time.Minute
	// HarnessNonceTTL is how long a harness proof's nonce stays used
	// (8.5.1, 8.5.3).
	HarnessNonceTTL = 120 * time.Second
	// DeviceRequestMaxPendingPerHarness and DeviceRequestMaxPerMinute are
	// 8.5.2's rate limits (429 rate_limited).
	DeviceRequestMaxPendingPerHarness = 3
	DeviceRequestMaxPerMinute         = 10
	// deviceRequestFinalRetention: final rows are deleted 7 days after they
	// became final (7.8.3).
	deviceRequestFinalRetention = 7 * 24 * time.Hour
	harnessListLimit            = 100
	deviceRequestListLimit      = 100
	harnessRequestListLimit     = 20
)

// Device request states (7.8.3).
const (
	DeviceRequestPending   = "pending"
	DeviceRequestApproved  = "approved"
	DeviceRequestDenied    = "denied"
	DeviceRequestExpired   = "expired"
	DeviceRequestCancelled = "cancelled"
	DeviceRequestPinned    = "pinned"
	DeviceRequestFailed    = "failed"
)

// Who decided a device request (decided_via).
const (
	DecidedViaUI       = "ui"
	DecidedViaKeyboard = "keyboard"
)

var (
	// ErrHarnessOwnedElsewhere: the harness_id is already another user's
	// (409 harness_owned_elsewhere).
	ErrHarnessOwnedElsewhere = errors.New("harness is owned by another user")
	// ErrHarnessKeyMismatch: a publish names a known harness_id with a
	// different key. The key never changes for an id; the service's
	// fp(harness_pub) == harness_id check makes this unreachable.
	ErrHarnessKeyMismatch = errors.New("harness key differs from the stored one")
	// ErrDuplicateDeviceRequest: the request_id is already used (409
	// duplicate_request).
	ErrDuplicateDeviceRequest = errors.New("device request id already used")
	// ErrDeviceRequestRateLimited: 8.5.2's limits (429 rate_limited).
	ErrDeviceRequestRateLimited = errors.New("too many device requests")
	// ErrDeviceRequestExpired: the request's 10 minutes are over (410
	// request_expired).
	ErrDeviceRequestExpired = errors.New("device request expired")
)

// DeviceRequestStateError is a transition refused because the request isn't
// in a state it can leave that way (409 already_decided {"state"}). It
// matches ErrConflict.
type DeviceRequestStateError struct{ State string }

func (e *DeviceRequestStateError) Error() string {
	return "device request is already " + e.State
}
func (e *DeviceRequestStateError) Is(target error) bool { return target == ErrConflict }

// RemoteHarness is one harness identity (8.5.1).
type RemoteHarness struct {
	HarnessID    string
	UserID       int
	HarnessPub   string
	Host         string
	OS           string
	Label        string
	Mode         string // "interactive" or "daemon"
	AgentTokenID *int   // the token of the last publish; nil with OAuth
	FirstSeenAt  time.Time
	LastSeenAt   time.Time
}

const remoteHarnessCols = `harness_id, user_id, harness_pub, host, os, label, mode, agent_token_id, first_seen_at, last_seen_at`

func scanRemoteHarness(row rowScanner, h *RemoteHarness) error {
	return row.Scan(&h.HarnessID, &h.UserID, &h.HarnessPub, &h.Host, &h.OS, &h.Label, &h.Mode, &h.AgentTokenID,
		&h.FirstSeenAt, &h.LastSeenAt)
}

// UpsertRemoteHarness records a verified identity publish (8.5.1): it creates
// the row, or updates host, os, label, mode, agent_token_id and last_seen_at.
// The key and the owner never change: another user's harness_id is
// ErrHarnessOwnedElsewhere, a different key ErrHarnessKeyMismatch.
func (r *Repo) UpsertRemoteHarness(ctx context.Context, h RemoteHarness) (*RemoteHarness, error) {
	out := &RemoteHarness{}
	err := scanRemoteHarness(r.db.QueryRow(ctx, `
		INSERT INTO remote_harnesses (harness_id, user_id, harness_pub, host, os, label, mode, agent_token_id)
		VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
		ON CONFLICT (harness_id) DO UPDATE SET
			host = EXCLUDED.host, os = EXCLUDED.os, label = EXCLUDED.label, mode = EXCLUDED.mode,
			agent_token_id = EXCLUDED.agent_token_id, last_seen_at = NOW()
		WHERE remote_harnesses.user_id = EXCLUDED.user_id
		  AND remote_harnesses.harness_pub = EXCLUDED.harness_pub
		RETURNING `+remoteHarnessCols,
		h.HarnessID, h.UserID, h.HarnessPub, h.Host, h.OS, h.Label, h.Mode, h.AgentTokenID), out)
	if errors.Is(err, pgx.ErrNoRows) {
		cur, gerr := r.GetRemoteHarness(ctx, h.HarnessID)
		if gerr != nil {
			return nil, gerr
		}
		if cur.UserID != h.UserID {
			return nil, ErrHarnessOwnedElsewhere
		}
		return nil, ErrHarnessKeyMismatch
	}
	if err != nil {
		return nil, err
	}
	return out, nil
}

// GetRemoteHarness returns the harness record, or ErrNotFound.
func (r *Repo) GetRemoteHarness(ctx context.Context, harnessID string) (*RemoteHarness, error) {
	h := &RemoteHarness{}
	err := scanRemoteHarness(r.db.QueryRow(ctx, `SELECT `+remoteHarnessCols+` FROM remote_harnesses
		WHERE harness_id = $1`, harnessID), h)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil, fmt.Errorf("harness %s: %w", harnessID, ErrNotFound)
	}
	return h, err
}

// ListRemoteHarnesses returns userID's harnesses, newest last_seen_at first,
// at most 100 (8.5.1 GET /api/remote/harnesses).
func (r *Repo) ListRemoteHarnesses(ctx context.Context, userID int) ([]RemoteHarness, error) {
	rows, err := r.db.Query(ctx, `SELECT `+remoteHarnessCols+` FROM remote_harnesses
		WHERE user_id = $1 ORDER BY last_seen_at DESC, harness_id LIMIT $2`, userID, harnessListLimit)
	if err != nil {
		return nil, err
	}
	return collect(rows, scanRemoteHarness)
}

// UseHarnessNonce records nonce as used by harnessID for HarnessNonceTTL
// after now (8.5.1, 8.5.3: one cache for both proofs). fresh is false when
// the nonce is already used and not yet expired (400 replayed_nonce). Atomic
// across replicas: of two concurrent uses exactly one is fresh.
func (r *Repo) UseHarnessNonce(ctx context.Context, harnessID, nonce string, now time.Time) (fresh bool, err error) {
	tag, err := r.db.Exec(ctx, `
		INSERT INTO remote_harness_nonces (harness_id, nonce, expires_at) VALUES ($1, $2, $3)
		ON CONFLICT (harness_id, nonce) DO UPDATE SET expires_at = EXCLUDED.expires_at
		WHERE remote_harness_nonces.expires_at <= $4`, harnessID, nonce, now.Add(HarnessNonceTTL), now)
	if err != nil {
		return false, err
	}
	return tag.RowsAffected() == 1, nil
}

// SweepHarnessNonces deletes nonces that expired before now.
func (r *Repo) SweepHarnessNonces(ctx context.Context, now time.Time) (int64, error) {
	tag, err := r.db.Exec(ctx, `DELETE FROM remote_harness_nonces WHERE expires_at <= $1`, now)
	return tag.RowsAffected(), err
}

// DeviceRequest is one device request (7.8.2, 7.8.3), with the harness and
// session context the AMP UI shows.
type DeviceRequest struct {
	RequestID  string
	UserID     int
	HarnessID  string
	SessionID  string
	DeviceID   string
	Request    json.RawMessage // the signed request as received
	Sig        string
	UserAgent  *string
	State      string
	DecidedVia *string
	DecidedBy  *int
	DecidedAt  *time.Time
	ResultCode *string
	CreatedAt  time.Time
	ExpiresAt  time.Time
	FinalAt    *time.Time
	// RevokedAt/RevokedBy: the device was revoked after approval (#6325,
	// migration 071). A label on an approved or pinned row; the state stays.
	RevokedAt *time.Time
	RevokedBy *int

	// Read-only context, filled by the reads (empty on create).
	UserEmail    string
	HarnessHost  string
	HarnessLabel string
	ProjectID    *int    // the session's project, nil when the session row is gone
	ProjectName  *string //
}

const deviceRequestCols = `d.request_id, d.user_id, d.harness_id, d.session_id, d.device_id, d.request, d.sig,
	d.user_agent, d.state, d.decided_via, d.decided_by, d.decided_at, d.result_code, d.created_at, d.expires_at,
	d.final_at, d.revoked_at, d.revoked_by, COALESCE(u.email, ''), h.host, h.label, p.id, p.name`

const deviceRequestFrom = ` FROM remote_device_requests d
	JOIN remote_harnesses h ON h.harness_id = d.harness_id
	LEFT JOIN users u ON u.id = d.user_id
	LEFT JOIN remote_sessions s ON s.id = d.session_id
	LEFT JOIN projects p ON p.id = s.project_id`

func scanDeviceRequest(row rowScanner, d *DeviceRequest) error {
	var req []byte
	if err := row.Scan(&d.RequestID, &d.UserID, &d.HarnessID, &d.SessionID, &d.DeviceID, &req, &d.Sig,
		&d.UserAgent, &d.State, &d.DecidedVia, &d.DecidedBy, &d.DecidedAt, &d.ResultCode, &d.CreatedAt,
		&d.ExpiresAt, &d.FinalAt, &d.RevokedAt, &d.RevokedBy, &d.UserEmail, &d.HarnessHost, &d.HarnessLabel, &d.ProjectID, &d.ProjectName); err != nil {
		return err
	}
	d.Request = json.RawMessage(req)
	return nil
}

// Final reports whether the request can no longer change (7.8.3).
func (d DeviceRequest) Final() bool {
	return d.State != DeviceRequestPending && d.State != DeviceRequestApproved
}

// CreateDeviceRequest stores a verified device request (8.5.2) as pending,
// expiring DeviceRequestTTL after now. The harness must exist (the caller
// checked 409 harness_unknown). Refusals, in 8.5.2's order:
// ErrDuplicateDeviceRequest for a used request_id, then
// ErrDeviceRequestRateLimited when the harness already has
// DeviceRequestMaxPendingPerHarness pending requests or the person made
// DeviceRequestMaxPerMinute in the last minute. The checks and the insert run
// under a lock on the harness row, so concurrent requests can't overshoot.
func (r *Repo) CreateDeviceRequest(ctx context.Context, d DeviceRequest, now time.Time) (*DeviceRequest, error) {
	tx, err := r.db.Begin(ctx)
	if err != nil {
		return nil, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	var hid string
	if err := tx.QueryRow(ctx, `SELECT harness_id FROM remote_harnesses WHERE harness_id = $1 FOR UPDATE`,
		d.HarnessID).Scan(&hid); err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return nil, fmt.Errorf("harness %s: %w", d.HarnessID, ErrNotFound)
		}
		return nil, err
	}
	var used bool
	if err := tx.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM remote_device_requests WHERE request_id = $1)`,
		d.RequestID).Scan(&used); err != nil {
		return nil, err
	}
	if used {
		return nil, ErrDuplicateDeviceRequest
	}
	var pending, recent int
	if err := tx.QueryRow(ctx, `SELECT
		(SELECT count(*) FROM remote_device_requests WHERE harness_id = $1 AND state = 'pending' AND expires_at > $3),
		(SELECT count(*) FROM remote_device_requests WHERE user_id = $2 AND created_at > $3::timestamptz - interval '1 minute')`,
		d.HarnessID, d.UserID, now).Scan(&pending, &recent); err != nil {
		return nil, err
	}
	if pending >= DeviceRequestMaxPendingPerHarness || recent >= DeviceRequestMaxPerMinute {
		return nil, ErrDeviceRequestRateLimited
	}
	if _, err := tx.Exec(ctx, `
		INSERT INTO remote_device_requests (request_id, user_id, harness_id, session_id, device_id, request, sig,
			user_agent, state, created_at, expires_at)
		VALUES ($1, $2, $3, $4, $5, $6, $7, $8, 'pending', $9, $10)`,
		d.RequestID, d.UserID, d.HarnessID, d.SessionID, d.DeviceID, []byte(d.Request), d.Sig, d.UserAgent,
		now, now.Add(DeviceRequestTTL)); err != nil {
		return nil, err
	}
	out := &DeviceRequest{}
	if err := scanDeviceRequest(tx.QueryRow(ctx, `SELECT `+deviceRequestCols+deviceRequestFrom+`
		WHERE d.request_id = $1`, d.RequestID), out); err != nil {
		return nil, err
	}
	return out, tx.Commit(ctx)
}

// GetDeviceRequest returns userID's device request, or ErrNotFound (also for
// another user's, the deliberate 404).
func (r *Repo) GetDeviceRequest(ctx context.Context, userID int, requestID string) (*DeviceRequest, error) {
	d := &DeviceRequest{}
	err := scanDeviceRequest(r.db.QueryRow(ctx, `SELECT `+deviceRequestCols+deviceRequestFrom+`
		WHERE d.request_id = $1 AND d.user_id = $2`, requestID, userID), d)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil, fmt.Errorf("device request %s: %w", requestID, ErrNotFound)
	}
	return d, err
}

// ListDeviceRequests returns userID's device requests for the AMP UI
// (8.5.2): with all false, the pending ones that haven't expired at now;
// with all true, every request of the last 7 days. Newest first, at most
// 100.
func (r *Repo) ListDeviceRequests(ctx context.Context, userID int, all bool, now time.Time) ([]DeviceRequest, error) {
	where := `d.user_id = $1 AND d.state = 'pending' AND d.expires_at > $2`
	if all {
		where = `d.user_id = $1 AND d.created_at > $2::timestamptz - interval '7 days'`
	}
	rows, err := r.db.Query(ctx, `SELECT `+deviceRequestCols+deviceRequestFrom+`
		WHERE `+where+` ORDER BY d.created_at DESC, d.request_id LIMIT $3`, userID, now, deviceRequestListLimit)
	if err != nil {
		return nil, err
	}
	return collect(rows, scanDeviceRequest)
}

// ListHarnessDeviceRequests returns what harnessID's harness reads (8.5.3):
// its requests that aren't final, plus the denied ones decided in the last
// 10 minutes (so it can send the rejected result). Oldest first, at most 20.
func (r *Repo) ListHarnessDeviceRequests(ctx context.Context, harnessID string, now time.Time) ([]DeviceRequest, error) {
	rows, err := r.db.Query(ctx, `SELECT `+deviceRequestCols+deviceRequestFrom+`
		WHERE d.harness_id = $1
		  AND (d.state IN ('pending', 'approved')
		       OR (d.state = 'denied' AND d.decided_at > $2::timestamptz - interval '10 minutes'))
		ORDER BY d.created_at, d.request_id LIMIT $3`, harnessID, now, harnessRequestListLimit)
	if err != nil {
		return nil, err
	}
	return collect(rows, scanDeviceRequest)
}

// DecideDeviceRequest is the first-decision-wins compare-and-set of 7.8.3:
// pending becomes approved or denied, recording via ("ui" or "keyboard") and
// decidedBy (the person in the UI; the harness owner for the keyboard).
// Only userID's request can be decided (else ErrNotFound). A request that
// isn't pending is a *DeviceRequestStateError with its state (409
// already_decided); a pending one past its expiry is marked expired and
// ErrDeviceRequestExpired (410 request_expired).
func (r *Repo) DecideDeviceRequest(ctx context.Context, userID int, requestID string, approve bool, via string,
	decidedBy int, now time.Time) (*DeviceRequest, error) {
	if via != DecidedViaUI && via != DecidedViaKeyboard {
		return nil, fmt.Errorf("decide device request: unknown via %q", via)
	}
	state, finalAt := DeviceRequestDenied, &now
	if approve {
		state, finalAt = DeviceRequestApproved, nil
	}
	tag, err := r.db.Exec(ctx, `UPDATE remote_device_requests
		SET state = $3, decided_via = $4, decided_by = $5, decided_at = $6, final_at = $7
		WHERE request_id = $1 AND user_id = $2 AND state = 'pending' AND expires_at > $6`,
		requestID, userID, state, via, decidedBy, now, finalAt)
	if err != nil {
		return nil, err
	}
	if tag.RowsAffected() == 0 {
		if err := r.refusedTransition(ctx, userID, requestID, now); err != nil {
			return nil, err
		}
	}
	return r.GetDeviceRequest(ctx, userID, requestID)
}

// refusedTransition explains why a compare-and-set on pending matched no
// row: ErrNotFound, ErrDeviceRequestExpired (after marking an overdue
// pending or approved row expired), or a *DeviceRequestStateError.
func (r *Repo) refusedTransition(ctx context.Context, userID int, requestID string, now time.Time) error {
	cur, err := r.GetDeviceRequest(ctx, userID, requestID)
	if err != nil {
		return err
	}
	if !cur.Final() && !cur.ExpiresAt.After(now) {
		if _, err := r.db.Exec(ctx, `UPDATE remote_device_requests SET state = 'expired', final_at = $2
			WHERE request_id = $1 AND state IN ('pending', 'approved')`, requestID, now); err != nil {
			return err
		}
		return ErrDeviceRequestExpired
	}
	if cur.State == DeviceRequestExpired {
		return ErrDeviceRequestExpired
	}
	return &DeviceRequestStateError{State: cur.State}
}

// CancelDeviceRequest is the requester giving up (8.5.2 DELETE): pending
// becomes cancelled; any other state is left as it is. ErrNotFound only when
// the request isn't userID's.
func (r *Repo) CancelDeviceRequest(ctx context.Context, userID int, requestID string, now time.Time) error {
	tag, err := r.db.Exec(ctx, `UPDATE remote_device_requests SET state = 'cancelled', final_at = $3
		WHERE request_id = $1 AND user_id = $2 AND state = 'pending'`, requestID, userID, now)
	if err != nil || tag.RowsAffected() == 1 {
		return err
	}
	_, err = r.GetDeviceRequest(ctx, userID, requestID)
	return err
}

// RecordDeviceRequestResult is the harness's result (8.5.3 POST …/result):
// "pinned" moves approved to pinned while it is within its 10 minutes
// (7.8.5 step 7 refuses a later pin); "failed" moves pending or approved to
// failed with code (a 9.3 code). Anything else is a *DeviceRequestStateError
// (409). Only userID's (the harness owner's) request is reachable.
func (r *Repo) RecordDeviceRequestResult(ctx context.Context, userID int, requestID, result string, code *string,
	now time.Time) (*DeviceRequest, error) {
	var from []string
	switch result {
	case DeviceRequestPinned:
		from, code = []string{DeviceRequestApproved}, nil
	case DeviceRequestFailed:
		from = []string{DeviceRequestPending, DeviceRequestApproved}
	default:
		return nil, fmt.Errorf("device request result %q: want pinned or failed", result)
	}
	tag, err := r.db.Exec(ctx, `UPDATE remote_device_requests SET state = $3, result_code = $4, final_at = $5
		WHERE request_id = $1 AND user_id = $2 AND state = ANY($6)
		  AND ($3 <> 'pinned' OR expires_at > $5)`, requestID, userID, result, code, now, from)
	if err != nil {
		return nil, err
	}
	if tag.RowsAffected() == 0 {
		if err := r.refusedTransition(ctx, userID, requestID, now); err != nil {
			return nil, err
		}
		return nil, &DeviceRequestStateError{State: DeviceRequestPending} // a pin of a pending request
	}
	return r.GetDeviceRequest(ctx, userID, requestID)
}

// RevokeDeviceRequests stamps the revoke of userID's device deviceID (all
// of userID's devices when deviceID is "") on its approved or pinned
// requests not yet revoked, and returns how many (#6325). It goes through
// relay_revoke_device_requests (migration 071) because the relay, which
// serves the revoke routes, has no grant on remote_device_requests; the
// function can do nothing else, so a relay can still only reduce access.
func (r *Repo) RevokeDeviceRequests(ctx context.Context, userID int, deviceID string) (int, error) {
	var n int
	err := r.db.QueryRow(ctx, `SELECT relay_revoke_device_requests($1, $2)`, userID, deviceID).Scan(&n)
	return n, err
}

// AmpApprovedDevice returns the device_pub and device_name of userID's
// device request requestID for harnessID and deviceID, when it is approved or
// pinned and not revoked; ErrNotFound otherwise (AMP #6344, protocol 7.6,
// 7.8.5). The relay calls it after a harness-signed accepted pair_result with
// via "amp", to record the device in remote_devices. It goes through
// relay_amp_approved_device (migration 072) because the relay's role has no
// grant on remote_device_requests.
func (r *Repo) AmpApprovedDevice(ctx context.Context, userID int, harnessID, requestID, deviceID string) (devicePub, name string, err error) {
	err = r.db.QueryRow(ctx, `SELECT device_pub, device_name FROM relay_amp_approved_device($1, $2, $3, $4)`,
		userID, harnessID, requestID, deviceID).Scan(&devicePub, &name)
	if errors.Is(err, pgx.ErrNoRows) {
		return "", "", fmt.Errorf("approved device request %s: %w", requestID, ErrNotFound)
	}
	return devicePub, name, err
}

// SweepDeviceRequests moves pending and approved requests past their expiry
// at now to expired, and deletes rows that became final more than 7 days
// before now (7.8.3, 8.5.4).
func (r *Repo) SweepDeviceRequests(ctx context.Context, now time.Time) (expired, deleted int64, err error) {
	tag, err := r.db.Exec(ctx, `UPDATE remote_device_requests SET state = 'expired', final_at = $1
		WHERE state IN ('pending', 'approved') AND expires_at <= $1`, now)
	if err != nil {
		return 0, 0, err
	}
	expired = tag.RowsAffected()
	tag, err = r.db.Exec(ctx, `DELETE FROM remote_device_requests WHERE final_at IS NOT NULL AND final_at <= $1`,
		now.Add(-deviceRequestFinalRetention))
	if err != nil {
		return expired, 0, err
	}
	return expired, tag.RowsAffected(), nil
}

// HarnessLiveSession is the newest live remote session of a harness, for GET
// /api/remote/harnesses (8.5.1 live_session).
type HarnessLiveSession struct {
	HarnessID   string
	SessionID   string
	ProjectID   int
	ProjectName string
	// Online: the session's harness heartbeat is under 60 s old (best
	// effort; the relay's holder knows better).
	Online bool
}

// HarnessLiveSessions returns, for each of userID's harnesses with a live
// remote session, the newest one.
func (r *Repo) HarnessLiveSessions(ctx context.Context, userID int) (map[string]HarnessLiveSession, error) {
	rows, err := r.db.Query(ctx, `SELECT DISTINCT ON (s.harness_id) s.harness_id, s.id, s.project_id, p.name,
			s.heartbeat_at > NOW() - interval '60 seconds'
		FROM remote_sessions s JOIN projects p ON p.id = s.project_id
		WHERE s.owner_user_id = $1 AND s.state = 'active'
		ORDER BY s.harness_id, s.started_at DESC, s.id`, userID)
	if err != nil {
		return nil, err
	}
	list, err := collect(rows, func(row rowScanner, l *HarnessLiveSession) error {
		var online *bool
		if err := row.Scan(&l.HarnessID, &l.SessionID, &l.ProjectID, &l.ProjectName, &online); err != nil {
			return err
		}
		l.Online = online != nil && *online
		return nil
	})
	if err != nil {
		return nil, err
	}
	out := make(map[string]HarnessLiveSession, len(list))
	for _, l := range list {
		out[l.HarnessID] = l
	}
	return out, nil
}

// AuditLoginTime is when userID's Dex sign-in sessionID happened: the
// created time of its auth.login audit row (written once per sign-in,
// #2440), nil when there is none. Remote control's recent-sign-in check
// (protocol 8.5.2, #6308) falls back to it when the token has no auth_time.
func (r *Repo) AuditLoginTime(ctx context.Context, userID int, sessionID string) (*time.Time, error) {
	var at *time.Time
	err := r.db.QueryRow(ctx, `SELECT min(at) FROM audit_log
		WHERE action = 'auth.login' AND session_id = $1 AND actor_user_id = $2`, sessionID, userID).Scan(&at)
	return at, err
}

// DeviceRequestExists reports whether requestID is used, by anyone (8.5.2:
// 409 duplicate_request comes before the org policy and rate checks).
func (r *Repo) DeviceRequestExists(ctx context.Context, requestID string) (bool, error) {
	var used bool
	err := r.db.QueryRow(ctx, `SELECT EXISTS (SELECT 1 FROM remote_device_requests WHERE request_id = $1)`,
		requestID).Scan(&used)
	return used, err
}

// DeleteDeviceRequest removes a request whose fail-closed creation audit
// couldn't be written (8.5.2: 503 audit_unavailable leaves nothing behind).
func (r *Repo) DeleteDeviceRequest(ctx context.Context, requestID string) error {
	_, err := r.db.Exec(ctx, `DELETE FROM remote_device_requests WHERE request_id = $1`, requestID)
	return err
}

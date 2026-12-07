package service

// Device approval through AMP (remote-control protocol 7.8, 8.5; AMP #6268).
//
// A headless harness has nobody at its keyboard to approve a new browser, so
// a device asks amp-api instead: it signs a device request with its own key
// (7.8.2), amp-api holds it (remote_device_requests, 10 minutes), the
// harness's owner approves or denies it in the AMP web UI (8.5.2) or at the
// harness's keyboard with a proof signed by the harness key (8.5.3), and the
// harness reads the decision from amp-api over its own authenticated
// connection (/harness/v1/, 8.5.3), never from the relay. The relay only
// passes an unsigned hint (OnDeviceRequest -> ctl/device-request -> `event:
// device_request`) that makes the harness look.
//
// Approval has exactly two paths: a person in the web UI (Channel == ui) with
// a sign-in at most 12 h old (#6308), or the harness key. No token alone can
// approve or deny. Creation and approval are audited fail closed.
//
// Storage and the state machine are repository/remote_devices.go (#6257);
// the proof checks are internal/rcsig.

import (
	"context"
	"errors"
	"fmt"
	"log/slog"
	"sync"
	"time"

	"github.com/simstech/amp-api/internal/authz"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/rcsig"
	"github.com/simstech/amp-api/internal/repository"
)

// Device approval audit actions (protocol 12.4).
const (
	AuditRemoteDeviceRequest = "remote.device.request" // fail closed
	AuditRemoteDeviceApprove = "remote.device.approve" // fail closed
	AuditRemoteDeviceDeny    = "remote.device.deny"    // best effort
)

const (
	// RemoteApproveMaxAuthAgeDefault and RemoteApproveMaxAuthAgeMax bound
	// REMOTE_APPROVE_MAX_AUTH_AGE (8.5.2, #6308).
	RemoteApproveMaxAuthAgeDefault = 12 * time.Hour
	RemoteApproveMaxAuthAgeMax     = 18 * time.Hour
	// harnessPublishPerMinute is 8.5.1's limit per harness (429).
	harnessPublishPerMinute = 10
	// deviceUserAgentMax is how much of the requester's User-Agent is kept.
	deviceUserAgentMax = 200
)

// ---- callers ----

// requireRemoteUI is a person in the AMP web UI (8.5: the browser's routes).
func (s *Service) requireRemoteUI(p authz.Principal) error {
	if err := s.requireRemotePerson(p); err != nil {
		return err
	}
	if !p.InUI() {
		return authz.Coded(403, domain.RemoteCodeNotUIChannel,
			"device requests are made and decided by a person in the AMP web UI")
	}
	return nil
}

// requireHarnessCaller is /harness/v1/'s caller (8.5.3): the person's own
// MCP OAuth token or agent token; never an amp_ API token (403
// token_not_allowed) or an agent account (403 agent_not_allowed).
func (s *Service) requireHarnessCaller(p authz.Principal) error {
	return s.requireRemoteHarness(p)
}

// ---- errors ----

// deviceErr maps the repository's device request errors to protocol codes.
func deviceErr(err error, requestID string) error {
	var se *repository.DeviceRequestStateError
	switch {
	case err == nil:
		return nil
	case errors.Is(err, repository.ErrNotFound):
		return authz.Coded(404, domain.RemoteCodeNotFound, "device request %s not found", requestID)
	case errors.As(err, &se):
		return authz.CodedWith(409, domain.RemoteCodeAlreadyDecided, map[string]any{"state": se.State},
			"device request is already %s", se.State)
	case errors.Is(err, repository.ErrDeviceRequestExpired):
		return authz.Coded(410, domain.RemoteCodeRequestExpired, "device request has expired")
	case errors.Is(err, repository.ErrDuplicateDeviceRequest):
		return authz.Coded(409, domain.RemoteCodeDuplicateRequest, "request_id is already used")
	case errors.Is(err, repository.ErrDeviceRequestRateLimited):
		return authz.Coded(429, domain.RemoteCodeRateLimited,
			"too many device requests (at most %d pending per harness and %d a minute)",
			repository.DeviceRequestMaxPendingPerHarness, repository.DeviceRequestMaxPerMinute)
	}
	return err
}

// proofErr is the HTTP error for a failed rcsig check (9.1).
func proofErr(code string, now time.Time) error {
	switch code {
	case rcsig.CodeTooLarge:
		return authz.Coded(413, domain.RemoteCodeTooLarge, "the body must be at most 8 KiB")
	case rcsig.CodeMalformed:
		return authz.Coded(400, domain.RemoteCodeMalformed, "malformed proof or request")
	case rcsig.CodeUnsupportedVersion:
		return authz.CodedWith(400, domain.RemoteCodeUnsupportedVer, map[string]any{"supported_versions": []int{rcsig.Version}},
			"unsupported protocol version")
	case rcsig.CodeUnsupportedAlg:
		return authz.Coded(400, domain.RemoteCodeUnsupportedAlg, "alg must be ES256")
	case rcsig.CodeWrongHarness:
		return authz.Coded(400, domain.RemoteCodeWrongHarness, "harness_id isn't the request's harness")
	case rcsig.CodeBadSignature:
		return authz.Coded(403, domain.RemoteCodeBadSignature, "the signature doesn't verify")
	case rcsig.CodeStaleTS:
		return authz.CodedWith(400, domain.RemoteCodeStaleTS, map[string]any{"now_ms": now.UnixMilli()},
			"ts is more than 60 s from the server's clock")
	case rcsig.CodeReplayedNonce:
		return authz.Coded(400, domain.RemoteCodeReplayedNonce, "this proof's nonce was already used")
	}
	return fmt.Errorf("device approval: unexpected proof code %q", code)
}

// nonceCache is rcsig's Seen backed by remote_harness_nonces; a database
// error counts as seen (fail closed) and is kept for the caller.
func (s *Service) nonceCache(ctx context.Context, harnessID string, now time.Time, dbErr *error) func(string) bool {
	return func(nonce string) bool {
		fresh, err := s.Repo.UseHarnessNonce(ctx, harnessID, nonce, now)
		if err != nil {
			*dbErr = err
			return true
		}
		return !fresh
	}
}

// ---- 8.5.1 harness identities ----

// harnessRate is 8.5.1's per-harness publish limit, per replica.
var harnessRate = struct {
	sync.Mutex
	calls map[string][]time.Time
}{calls: map[string][]time.Time{}}

func harnessRateOK(harnessID string, now time.Time) bool {
	harnessRate.Lock()
	defer harnessRate.Unlock()
	cut := now.Add(-time.Minute)
	kept := harnessRate.calls[harnessID][:0]
	for _, t := range harnessRate.calls[harnessID] {
		if t.After(cut) {
			kept = append(kept, t)
		}
	}
	if len(harnessRate.calls) > 10000 { // bound the map: forget idle harnesses
		for k, v := range harnessRate.calls {
			if len(v) == 0 || !v[len(v)-1].After(cut) {
				delete(harnessRate.calls, k)
			}
		}
	}
	if len(kept) >= harnessPublishPerMinute {
		harnessRate.calls[harnessID] = kept
		return false
	}
	harnessRate.calls[harnessID] = append(kept, now)
	return true
}

// PublishRemoteHarness is PUT /harness/v1/harnesses/:harness_id (8.5.1): the
// harness proves it holds its key, and amp-api records (or refreshes) its
// identity for p. Checks in 8.5.1's order; the key and owner never change.
func (s *Service) PublishRemoteHarness(ctx context.Context, p authz.Principal, harnessID string, body []byte) (*repository.RemoteHarness, error) {
	if err := s.requireHarnessCaller(p); err != nil {
		return nil, err
	}
	now := time.Now()
	var dbErr error
	code, proof := rcsig.CheckHarnessProof(body, rcsig.HarnessProofReceiver{
		NowMS: now.UnixMilli(), HarnessID: harnessID, Seen: s.nonceCache(ctx, harnessID, now, &dbErr),
	})
	if dbErr != nil {
		return nil, dbErr
	}
	if code != rcsig.CodeOK {
		return nil, proofErr(code, now)
	}
	if cur, err := s.Repo.GetRemoteHarness(ctx, harnessID); err == nil && cur.UserID != p.UserID {
		return nil, authz.Coded(409, domain.RemoteCodeHarnessOwned, "this harness is registered to another AMP user")
	} else if err != nil && !errors.Is(err, repository.ErrNotFound) {
		return nil, err
	}
	if !harnessRateOK(harnessID, now) {
		return nil, authz.Coded(429, domain.RemoteCodeRateLimited, "at most %d identity publishes a minute", harnessPublishPerMinute)
	}
	h, err := s.Repo.UpsertRemoteHarness(ctx, repository.RemoteHarness{
		HarnessID: harnessID, UserID: p.UserID, HarnessPub: proof.HarnessPub, Host: proof.Host, OS: proof.OS,
		Label: proof.Label, Mode: proof.Mode, AgentTokenID: agentTokenID(p),
	})
	switch {
	case errors.Is(err, repository.ErrHarnessOwnedElsewhere):
		return nil, authz.Coded(409, domain.RemoteCodeHarnessOwned, "this harness is registered to another AMP user")
	case errors.Is(err, repository.ErrHarnessKeyMismatch):
		return nil, authz.Coded(400, domain.RemoteCodeMalformed, "harness_pub isn't this harness's key")
	}
	return h, err
}

// agentTokenID is the agent token p came with, nil for OAuth.
func agentTokenID(p authz.Principal) *int {
	if !p.AgentToken() || p.TokenID == 0 {
		return nil
	}
	id := int(p.TokenID)
	return &id
}

// RemoteHarnessView is one harness for GET /api/remote/harnesses.
type RemoteHarnessView struct {
	repository.RemoteHarness
	Live *repository.HarnessLiveSession
}

// ListRemoteHarnesses is GET /api/remote/harnesses (8.5.1): p's harnesses,
// newest last_seen_at first, with each one's newest live session.
func (s *Service) ListRemoteHarnesses(ctx context.Context, p authz.Principal) ([]RemoteHarnessView, error) {
	if err := s.requireRemoteUI(p); err != nil {
		return nil, err
	}
	hs, err := s.Repo.ListRemoteHarnesses(ctx, p.UserID)
	if err != nil {
		return nil, err
	}
	live, err := s.Repo.HarnessLiveSessions(ctx, p.UserID)
	if err != nil {
		return nil, err
	}
	out := make([]RemoteHarnessView, 0, len(hs))
	for _, h := range hs {
		v := RemoteHarnessView{RemoteHarness: h}
		if l, ok := live[h.HarnessID]; ok {
			v.Live = &l
		}
		out = append(out, v)
	}
	return out, nil
}

// ---- 8.5.2 the browser's side ----

// CreateDeviceRequest is POST /api/remote/device-requests (8.5.2): a device
// asks to be approved for the harness of one of p's live sessions. Checks in
// 8.5.2's order; remote.device.request is written fail closed (the row is
// removed again and the call is 503 audit_unavailable). Then the hint goes
// to the relay.
func (s *Service) CreateDeviceRequest(ctx context.Context, p authz.Principal, body []byte, userAgent string) (*repository.DeviceRequest, error) {
	if err := s.requireRemoteUI(p); err != nil {
		return nil, err
	}
	now := time.Now()
	code, req := rcsig.ParseDeviceRequest(body)
	if code != rcsig.CodeOK {
		return nil, proofErr(code, now)
	}
	sess, err := s.OwnRemoteSession(ctx, p, req.SessionID)
	if err != nil {
		return nil, err
	}
	if req.HarnessID != sess.HarnessID {
		return nil, authz.Coded(400, domain.RemoteCodeWrongHarness, "harness_id isn't the session's harness")
	}
	h, err := s.Repo.GetRemoteHarness(ctx, req.HarnessID)
	if errors.Is(err, repository.ErrNotFound) || (err == nil && h.UserID != p.UserID) {
		return nil, authz.Coded(409, domain.RemoteCodeHarnessUnknown,
			"this laptop hasn't registered with AMP, so AMP can't approve devices for it; pair it from the laptop")
	}
	if err != nil {
		return nil, err
	}
	if !req.DeviceIDMatches() {
		return nil, authz.Coded(400, domain.RemoteCodeMalformed, "device_id is not the fingerprint of device_pub")
	}
	if !req.SignatureValid() {
		return nil, proofErr(rcsig.CodeBadSignature, now)
	}
	if req.Stale(now.UnixMilli()) {
		return nil, proofErr(rcsig.CodeStaleTS, now)
	}
	if used, err := s.Repo.DeviceRequestExists(ctx, req.RequestID); err != nil {
		return nil, err
	} else if used {
		return nil, deviceErr(repository.ErrDuplicateDeviceRequest, req.RequestID)
	}
	approval, err := s.Repo.ProjectDeviceApproval(ctx, sess.ProjectID)
	if err != nil {
		return nil, err
	}
	if approval != domain.RemoteDeviceApprovalAMP {
		return nil, authz.Coded(403, domain.RemoteCodeApprovalDisabled,
			"this organization allows new devices only by pairing at the laptop (device_approval: keyboard)")
	}
	ua := clip(userAgent, deviceUserAgentMax)
	var uaRef *string
	if ua != "" {
		uaRef = &ua
	}
	d, err := s.Repo.CreateDeviceRequest(ctx, repository.DeviceRequest{
		RequestID: req.RequestID, UserID: p.UserID, HarnessID: req.HarnessID, SessionID: req.SessionID,
		DeviceID: req.DeviceID, Request: req.Request, Sig: req.Sig, UserAgent: uaRef,
	}, now)
	if err != nil {
		return nil, deviceErr(err, req.RequestID)
	}
	if err := s.writeAudit(ctx, p, s.deviceAudit(sess, AuditRemoteDeviceRequest, d, map[string]any{
		"request_id": d.RequestID, "harness_id": d.HarnessID, "device_id": d.DeviceID,
	})); err != nil {
		if derr := s.Repo.DeleteDeviceRequest(context.WithoutCancel(ctx), d.RequestID); derr != nil {
			slog.Error("removing a device request whose audit failed", "request_id", d.RequestID, "err", derr)
		}
		return nil, errAuditUnavailable(AuditRemoteDeviceRequest)
	}
	s.deviceHint(ctx, d)
	return d, nil
}

// deviceAudit is a device approval audit entry on the session's project.
func (s *Service) deviceAudit(sess *domain.RemoteSession, action string, d *repository.DeviceRequest, details map[string]any) domain.AuditEntry {
	e := domain.AuditEntry{Action: action, TargetType: "remote_device_request", TargetID: d.RequestID,
		Summary: fmt.Sprintf("%s: device %s for harness %s", action, d.DeviceID, d.HarnessHost), Details: details}
	if sess != nil {
		e.ProjectID = intRef(sess.ProjectID)
		details["session_id"] = sess.ID
	} else if d.ProjectID != nil {
		e.ProjectID = intRef(*d.ProjectID)
	}
	return e
}

// deviceHint tells the relay replica holding d's session to send the
// harness the `device_request` hint (7.8.3). Best effort: the harness's own
// 30 s poll finds the request anyway.
func (s *Service) deviceHint(ctx context.Context, d *repository.DeviceRequest) {
	if s.OnDeviceRequest == nil {
		return
	}
	sess, err := s.Repo.GetRemoteSession(ctx, d.SessionID)
	if err != nil || !sess.Active() {
		return
	}
	s.OnDeviceRequest(*sess, d.RequestID)
}

// ListDeviceRequests is GET /api/remote/device-requests (8.5.2): p's pending
// requests, or with all every request of the last 7 days.
func (s *Service) ListDeviceRequests(ctx context.Context, p authz.Principal, all bool) ([]repository.DeviceRequest, error) {
	if err := s.requireRemoteUI(p); err != nil {
		return nil, err
	}
	return s.Repo.ListDeviceRequests(ctx, p.UserID, all, time.Now())
}

// GetDeviceRequest is GET /api/remote/device-requests/:id: p's request, 404
// for anyone else's.
func (s *Service) GetDeviceRequest(ctx context.Context, p authz.Principal, id string) (*repository.DeviceRequest, error) {
	if err := s.requireRemoteUI(p); err != nil {
		return nil, err
	}
	d, err := s.Repo.GetDeviceRequest(ctx, p.UserID, id)
	return d, deviceErr(err, id)
}

// CancelDeviceRequest is DELETE /api/remote/device-requests/:id: pending
// becomes cancelled; any other state is left as it is.
func (s *Service) CancelDeviceRequest(ctx context.Context, p authz.Principal, id string) error {
	if err := s.requireRemoteUI(p); err != nil {
		return err
	}
	if err := s.Repo.CancelDeviceRequest(ctx, p.UserID, id, time.Now()); err != nil {
		return deviceErr(err, id)
	}
	if d, err := s.Repo.GetDeviceRequest(ctx, p.UserID, id); err == nil && d.State == repository.DeviceRequestCancelled {
		s.deviceHint(ctx, d)
	}
	return nil
}

// approveMaxAuthAge is RemoteApproveMaxAuthAge, defaulted and capped.
func (s *Service) approveMaxAuthAge() time.Duration {
	switch d := s.RemoteApproveMaxAuthAge; {
	case d <= 0:
		return RemoteApproveMaxAuthAgeDefault
	case d > RemoteApproveMaxAuthAgeMax:
		return RemoteApproveMaxAuthAgeMax
	default:
		return d
	}
}

// requireRecentSignIn is approve's recent sign-in check (8.5.2, #6308): the
// sign-in time is the Dex token's auth_time, else the auth.login audit row
// of its Dex session; with neither, or older than the limit, 403
// reauth_required. Fails closed.
func (s *Service) requireRecentSignIn(ctx context.Context, p authz.Principal, now time.Time) error {
	maxAge := s.approveMaxAuthAge()
	var at time.Time
	switch {
	case p.AuthTime > 0:
		at = time.Unix(p.AuthTime, 0)
	case p.SessionStable && p.SessionID != "":
		t, err := s.Repo.AuditLoginTime(ctx, p.UserID, p.SessionID)
		if err != nil {
			return err
		}
		if t != nil {
			at = *t
		}
	}
	if at.IsZero() || now.Sub(at) > maxAge {
		return authz.CodedWith(403, domain.RemoteCodeReauthRequired,
			map[string]any{"max_auth_age_s": int64(maxAge / time.Second)},
			"sign in again to approve a device (your AMP sign-in must be under %d hours old)", int(maxAge/time.Hour))
	}
	return nil
}

// DecideDeviceRequestUI is POST /api/remote/device-requests/:id/approve or
// /deny (8.5.2): the owner in the web UI. Approve needs a recent sign-in and
// is audited fail closed (before the compare-and-set, so no approval exists
// without its audit row); deny is audited best effort. Both send the hint.
func (s *Service) DecideDeviceRequestUI(ctx context.Context, p authz.Principal, id string, approve bool) (*repository.DeviceRequest, error) {
	if err := s.requireRemoteUI(p); err != nil {
		return nil, err
	}
	now := time.Now()
	cur, err := s.Repo.GetDeviceRequest(ctx, p.UserID, id)
	if err != nil {
		return nil, deviceErr(err, id)
	}
	if approve {
		if err := s.requireRecentSignIn(ctx, p, now); err != nil {
			return nil, err
		}
	}
	return s.decide(ctx, p, cur, approve, repository.DecidedViaUI, now)
}

// decide runs the state checks and the first-decision-wins compare-and-set
// for a request already known to be p's, with its audit and hint.
func (s *Service) decide(ctx context.Context, p authz.Principal, cur *repository.DeviceRequest, approve bool, via string, now time.Time) (*repository.DeviceRequest, error) {
	if cur.State != repository.DeviceRequestPending {
		if cur.State == repository.DeviceRequestExpired {
			return nil, deviceErr(repository.ErrDeviceRequestExpired, cur.RequestID)
		}
		return nil, deviceErr(&repository.DeviceRequestStateError{State: cur.State}, cur.RequestID)
	}
	if !cur.ExpiresAt.After(now) {
		// Let the repository mark it expired (410).
		_, err := s.Repo.DecideDeviceRequest(ctx, p.UserID, cur.RequestID, approve, via, p.UserID, now)
		return nil, deviceErr(err, cur.RequestID)
	}
	sess, _ := s.Repo.GetRemoteSession(ctx, cur.SessionID)
	details := map[string]any{"request_id": cur.RequestID, "via": via, "device_id": cur.DeviceID, "harness_id": cur.HarnessID}
	if approve {
		if err := s.writeAudit(ctx, p, s.deviceAudit(sess, AuditRemoteDeviceApprove, cur, details)); err != nil {
			return nil, errAuditUnavailable(AuditRemoteDeviceApprove)
		}
	}
	d, err := s.Repo.DecideDeviceRequest(ctx, p.UserID, cur.RequestID, approve, via, p.UserID, now)
	if err != nil {
		return nil, deviceErr(err, cur.RequestID)
	}
	if !approve {
		s.audit(ctx, p, s.deviceAudit(sess, AuditRemoteDeviceDeny, d, details))
	}
	s.deviceHint(ctx, d)
	return d, nil
}

// ---- 8.5.3 the harness's side ----

// ownHarness is p's harness record, 404 for anyone else's.
func (s *Service) ownHarness(ctx context.Context, p authz.Principal, harnessID string) (*repository.RemoteHarness, error) {
	h, err := s.Repo.GetRemoteHarness(ctx, harnessID)
	if errors.Is(err, repository.ErrNotFound) || (err == nil && h.UserID != p.UserID) {
		return nil, authz.Coded(404, domain.RemoteCodeNotFound, "harness not found")
	}
	return h, err
}

// HarnessDeviceRequests is GET /harness/v1/harnesses/:id/device-requests
// (8.5.3): what the harness runs 7.8.5 on.
func (s *Service) HarnessDeviceRequests(ctx context.Context, p authz.Principal, harnessID string) ([]repository.DeviceRequest, error) {
	if err := s.requireHarnessCaller(p); err != nil {
		return nil, err
	}
	if _, err := s.ownHarness(ctx, p, harnessID); err != nil {
		return nil, err
	}
	return s.Repo.ListHarnessDeviceRequests(ctx, harnessID, time.Now())
}

// HarnessDecideDeviceRequest is POST /harness/v1/device-requests/:id/decision
// (8.5.3, #6307): the answer typed at the harness's keyboard, proven with the
// harness key. Checks in 8.5.3's order; then the state, as for the web UI,
// with via keyboard. No recent sign-in is needed: the proof is the person.
func (s *Service) HarnessDecideDeviceRequest(ctx context.Context, p authz.Principal, id string, body []byte) (*repository.DeviceRequest, error) {
	if err := s.requireHarnessCaller(p); err != nil {
		return nil, err
	}
	now := time.Now()
	code, proof := rcsig.ParseDecisionProof(body, id)
	if code != rcsig.CodeOK {
		return nil, proofErr(code, now)
	}
	cur, err := s.Repo.GetDeviceRequest(ctx, p.UserID, id)
	if err != nil {
		return nil, deviceErr(err, id)
	}
	h, err := s.Repo.GetRemoteHarness(ctx, cur.HarnessID)
	if err != nil {
		return nil, err
	}
	key, ok := rcsig.ParsePub(h.HarnessPub)
	if !ok {
		return nil, fmt.Errorf("harness %s: stored key isn't a P-256 point", h.HarnessID)
	}
	var dbErr error
	code = proof.Check(rcsig.DecisionReceiver{NowMS: now.UnixMilli(), HarnessID: cur.HarnessID, HarnessPub: key,
		Seen: s.nonceCache(ctx, cur.HarnessID, now, &dbErr)})
	if dbErr != nil {
		return nil, dbErr
	}
	if code != rcsig.CodeOK {
		return nil, proofErr(code, now)
	}
	return s.decide(ctx, p, cur, proof.Approve(), repository.DecidedViaKeyboard, now)
}

// HarnessDeviceRequestResult is POST /harness/v1/device-requests/:id/result
// (8.5.3, #6322): approved -> pinned, or pending/approved -> failed with a 9.3
// code, proven with the harness key under "amp-rc/1 device-result\n" so a
// bearer credential alone can't fail (in effect deny) a pending request.
// Checks in the same order as a decision; then 409 when the request is
// already final (expired included).
func (s *Service) HarnessDeviceRequestResult(ctx context.Context, p authz.Principal, id string, body []byte) (*repository.DeviceRequest, error) {
	if err := s.requireHarnessCaller(p); err != nil {
		return nil, err
	}
	now := time.Now()
	code, proof := rcsig.ParseResultProof(body, id)
	if code != rcsig.CodeOK {
		return nil, proofErr(code, now)
	}
	cur, err := s.Repo.GetDeviceRequest(ctx, p.UserID, id)
	if err != nil {
		return nil, deviceErr(err, id)
	}
	h, err := s.Repo.GetRemoteHarness(ctx, cur.HarnessID)
	if err != nil {
		return nil, err
	}
	key, ok := rcsig.ParsePub(h.HarnessPub)
	if !ok {
		return nil, fmt.Errorf("harness %s: stored key isn't a P-256 point", h.HarnessID)
	}
	var dbErr error
	code = proof.Check(rcsig.DecisionReceiver{NowMS: now.UnixMilli(), HarnessID: cur.HarnessID, HarnessPub: key,
		Seen: s.nonceCache(ctx, cur.HarnessID, now, &dbErr)})
	if dbErr != nil {
		return nil, dbErr
	}
	if code != rcsig.CodeOK {
		return nil, proofErr(code, now)
	}
	d, err := s.Repo.RecordDeviceRequestResult(ctx, p.UserID, id, proof.Result, proof.Code, now)
	if errors.Is(err, repository.ErrDeviceRequestExpired) {
		// 8.5.3: any final request is 409 here, expired included.
		err = &repository.DeviceRequestStateError{State: repository.DeviceRequestExpired}
	}
	return d, deviceErr(err, id)
}

// SweepRemoteDevices moves overdue device requests to expired, deletes final
// ones after 7 days, and drops expired harness proof nonces (7.8.3, 8.5.4).
// Idempotent: every replica may run it.
func (s *Service) SweepRemoteDevices(ctx context.Context) {
	now := time.Now()
	if _, _, err := s.Repo.SweepDeviceRequests(ctx, now); err != nil && ctx.Err() == nil {
		slog.Warn("sweeping device requests failed", "err", err)
	}
	if _, err := s.Repo.SweepHarnessNonces(ctx, now); err != nil && ctx.Err() == nil {
		slog.Warn("sweeping harness nonces failed", "err", err)
	}
}

// RunRemoteDeviceSweep runs SweepRemoteDevices every interval until ctx ends.
func (s *Service) RunRemoteDeviceSweep(ctx context.Context, interval time.Duration) {
	t := time.NewTicker(interval)
	defer t.Stop()
	for {
		s.SweepRemoteDevices(ctx)
		select {
		case <-ctx.Done():
			return
		case <-t.C:
		}
	}
}

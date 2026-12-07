package main

// Device approval through AMP (remote-control protocol 7.8, 8.5; AMP #6268):
// the harness publishes its identity, a device asks amp-api, the owner
// approves or denies in the web UI (with a recent sign-in) or at the
// harness's keyboard (with a harness-key proof), the harness reads the
// decision from /harness/v1 and reports the result, the relay passes the
// unsigned hint, stale requests expire, and only the owner can decide.

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/simstech/amp-api/internal/api"
	"github.com/simstech/amp-api/internal/auth"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/mcp"
	"github.com/simstech/amp-api/internal/rcsig"
	"github.com/simstech/amp-api/internal/service"
)

// devEnv is a relay env plus amp-api's /harness/v1 routes, served as the MCP
// listener serves them (test identities stand in for the /mcp verifier).
type devEnv struct {
	*relayEnv
	harness *httptest.Server
}

func newDevEnv(t *testing.T) *devEnv {
	t.Helper()
	e := newRelayEnv(t, nil)
	hv := e.api.HarnessV1Handler()
	d := &devEnv{relayEnv: e}
	d.harness = httptest.NewServer(http.HandlerFunc(func(rw http.ResponseWriter, r *http.Request) {
		ident, ok := e.ids[r.Header.Get("X-Test-As")]
		if !ok {
			rw.WriteHeader(http.StatusUnauthorized)
			return
		}
		c := *ident
		c.Listener, c.Channel = "mcp", auth.ChannelMCP
		if ch := r.Header.Get("X-Test-Channel"); ch != "" {
			c.Channel = ch
			c.APIToken = ch == auth.ChannelToken
		}
		hv.ServeHTTP(rw, r.WithContext(auth.WithIdentity(r.Context(), &c)))
	}))
	t.Cleanup(d.harness.Close)
	return d
}

// hv calls a /harness/v1 route as who.
func (d *devEnv) hv(t *testing.T, who, method, path string, body []byte, opts ...reqOpt) (int, map[string]any) {
	t.Helper()
	srv := d.srv
	d.srv = d.harness
	defer func() { d.srv = srv }()
	var b any
	if body != nil {
		b = body
	}
	st, out, _ := d.do(t, method, path, b, append([]reqOpt{as(who)}, opts...)...)
	return st, out
}

func signedBody(t *testing.T, k rcKey, prefix, member string, obj map[string]any) []byte {
	t.Helper()
	signed, err := rcsig.Sign(k.priv, prefix, obj)
	if err != nil {
		t.Fatal(err)
	}
	return rcsig.Wrap(member, signed)
}

// identity is an 8.5.1 publish body for k.
func identity(t *testing.T, k rcKey, ts int64, nonce string) []byte {
	return signedBody(t, k, rcsig.PrefixHarness, "proof", map[string]any{"v": int64(1), "alg": "ES256",
		"harness_id": k.id, "harness_pub": k.pub, "host": "amp-agent-1", "os": "linux", "label": "homelab",
		"mode": "daemon", "ts": ts, "nonce": nonce})
}

func (d *devEnv) publish(t *testing.T, who string, k rcKey) {
	t.Helper()
	st, out := d.hv(t, who, "PUT", "/harness/v1/harnesses/"+k.id, identity(t, k, time.Now().UnixMilli(), rcNonce()))
	wantStatus(t, "publish identity", st, out, 200, "")
}

// deviceRequest is a 7.8.2 body: dev asks for s's harness.
func deviceRequest(t *testing.T, sessionID, harnessID string, dev rcKey, requestID string, ts int64) []byte {
	t.Helper()
	req := map[string]any{"type": "device_request", "v": int64(1), "request_id": requestID, "session_id": sessionID,
		"harness_id": harnessID, "device_id": dev.id, "device_pub": dev.pub, "device_name": "Safari on iPhone",
		"ts": ts, "nonce": rcNonce()}
	signed, err := rcsig.Sign(dev.priv, rcsig.PrefixDeviceRequest, req)
	if err != nil {
		t.Fatal(err)
	}
	return rcsig.Canonical(nil, map[string]any{"request": req, "sig": signed["sig"]})
}

// ask makes a device request for s as its owner and returns its id.
func (d *devEnv) ask(t *testing.T, s *rcSession) string {
	t.Helper()
	id := rcNonce()
	st, out, _ := d.do(t, "POST", "/api/remote/device-requests",
		deviceRequest(t, s.id, s.harness.id, newRCKey(t), id, time.Now().UnixMilli()), as(s.who))
	wantStatus(t, "device request", st, out, 201, "")
	return id
}

// decision is an 8.5.3 keyboard proof signed by k.
func decision(t *testing.T, k rcKey, requestID, harnessID, what string, ts int64, nonce string) []byte {
	return signedBody(t, k, rcsig.PrefixDeviceDecision, "proof", map[string]any{"v": int64(1), "alg": "ES256",
		"request_id": requestID, "harness_id": harnessID, "decision": what, "ts": ts, "nonce": nonce})
}

// resultProof is an 8.5.3 result proof (#6322) signed by k: "pinned" with
// pinnedUntil, or "failed" with code.
func resultProof(t *testing.T, k rcKey, requestID, harnessID, what string, code any, pinnedUntil any, ts int64, nonce string) []byte {
	return signedBody(t, k, rcsig.PrefixDeviceResult, "proof", map[string]any{"v": int64(1), "alg": "ES256",
		"request_id": requestID, "harness_id": harnessID, "result": what, "code": code, "pinned_until_ms": pinnedUntil,
		"ts": ts, "nonce": nonce})
}

// pinnedBy and failedBy are fresh result proofs for s's harness.
func pinnedBy(t *testing.T, s *rcSession, id string) []byte {
	return resultProof(t, s.harness, id, s.harness.id, "pinned", nil, time.Now().Add(30*24*time.Hour).UnixMilli(),
		time.Now().UnixMilli(), rcNonce())
}

func failedBy(t *testing.T, s *rcSession, id, code string) []byte {
	return resultProof(t, s.harness, id, s.harness.id, "failed", code, nil, time.Now().UnixMilli(), rcNonce())
}

func (d *devEnv) state(t *testing.T, who, id string) map[string]any {
	t.Helper()
	st, out, _ := d.do(t, "GET", "/api/remote/device-requests/"+id, nil, as(who))
	wantStatus(t, "get device request", st, out, 200, "")
	return out
}

func signedInNow(d *devEnv) { d.w.alice.AuthTime = time.Now().Unix() }

// The identity publish (8.5.1) and the harness list.
func TestDeviceApproval_HarnessIdentity(t *testing.T) {
	d := newDevEnv(t)
	s := d.register(t, "alice")
	k := s.harness
	now := time.Now().UnixMilli()
	body := identity(t, k, now, rcNonce())
	st, out := d.hv(t, "alice", "PUT", "/harness/v1/harnesses/"+k.id, body)
	if st != 200 || out["harness_id"] != k.id || out["first_seen_at_ms"] == nil {
		t.Fatalf("publish: %d %v", st, out)
	}
	st, out = d.hv(t, "alice", "PUT", "/harness/v1/harnesses/"+k.id, body)
	wantStatus(t, "replayed nonce", st, out, 400, "replayed_nonce")
	st, out = d.hv(t, "alice", "PUT", "/harness/v1/harnesses/"+k.id, identity(t, k, now-61_000, rcNonce()))
	wantStatus(t, "stale", st, out, 400, "stale_ts")
	if out["now_ms"] == nil {
		t.Fatalf("stale_ts without now_ms: %v", out)
	}
	other := newRCKey(t)
	st, out = d.hv(t, "alice", "PUT", "/harness/v1/harnesses/"+other.id, identity(t, k, now, rcNonce()))
	wantStatus(t, "not the path's harness", st, out, 400, "malformed")
	st, out = d.hv(t, "alice", "PUT", "/harness/v1/harnesses/"+k.id, signedBody(t, other, rcsig.PrefixHarness, "proof",
		map[string]any{"v": int64(1), "alg": "ES256", "harness_id": k.id, "harness_pub": k.pub, "host": "h", "os": "linux",
			"label": "", "mode": "interactive", "ts": now, "nonce": rcNonce()}))
	wantStatus(t, "signed by another key", st, out, 403, "bad_signature")
	st, out = d.hv(t, "bob", "PUT", "/harness/v1/harnesses/"+k.id, identity(t, k, now, rcNonce()))
	wantStatus(t, "another user's harness", st, out, 409, "harness_owned_elsewhere")
	st, out = d.hv(t, "alice", "PUT", "/harness/v1/harnesses/"+k.id, identity(t, k, now, rcNonce()), via(auth.ChannelToken))
	wantStatus(t, "amp_ token", st, out, 403, "token_not_allowed")
	st, out = d.hv(t, "agent", "PUT", "/harness/v1/harnesses/"+k.id, identity(t, k, now, rcNonce()))
	wantStatus(t, "agent account", st, out, 403, "agent_not_allowed")
	st, out = d.hv(t, "alice", "GET", "/harness/v1/nope", nil)
	wantStatus(t, "unknown route", st, out, 404, "not_found")

	st, out, _ = d.do(t, "GET", "/api/remote/harnesses", nil, as("alice"))
	hs, _ := out["harnesses"].([]any)
	if st != 200 || len(hs) != 1 {
		t.Fatalf("harness list: %d %v", st, out)
	}
	h := hs[0].(map[string]any)
	live, _ := h["live_session"].(map[string]any)
	if h["harness_pub"] != k.pub || h["harness_fp_display"] != rcsig.FingerprintDisplay(k.pub) || h["mode"] != "daemon" ||
		h["label"] != "homelab" || live == nil || live["session_id"] != s.id {
		t.Fatalf("harness = %v", h)
	}
	st, out, _ = d.do(t, "GET", "/api/remote/harnesses", nil, as("bob"))
	if hs, _ := out["harnesses"].([]any); st != 200 || len(hs) != 0 {
		t.Fatalf("bob's harness list: %d %v", st, out)
	}
	st, out, _ = d.do(t, "GET", "/api/remote/harnesses", nil, as("alice"), via(auth.ChannelMCP))
	wantStatus(t, "harness list over MCP", st, out, 403, "not_ui_channel")
}

// Request -> hint -> approve (only the owner, only with a recent sign-in) ->
// the harness reads it -> pinned.
func TestDeviceApproval_RequestApprovePin(t *testing.T) {
	d := newDevEnv(t)
	ctx := context.Background()
	s := d.register(t, "alice")
	hc := s.connect(t)
	d.publish(t, "alice", s.harness)

	dev := newRCKey(t)
	id := rcNonce()
	body := deviceRequest(t, s.id, s.harness.id, dev, id, time.Now().UnixMilli())
	before := time.Now()
	st, out, _ := d.do(t, "POST", "/api/remote/device-requests", body, as("alice"), header("User-Agent", "Mozilla/5.0 (iPhone)"))
	if st != 201 || out["request_id"] != id || out["state"] != "pending" {
		t.Fatalf("create: %d %v", st, out)
	}
	if exp := time.UnixMilli(int64(out["expires_at_ms"].(float64))); exp.Sub(before) < 9*time.Minute || exp.Sub(before) > 11*time.Minute {
		t.Fatalf("expires %v, want +10 min", exp)
	}
	// The unsigned hint reaches the harness through the relay replica.
	if f := hc.expect(t, "device_request"); dataOf(t, f)["request_id"] != id || len(dataOf(t, f)) != 1 {
		t.Fatalf("hint: %v", f)
	}
	if a := remoteAudit(t, d.w.s.repo, d.w.org.ID, service.AuditRemoteDeviceRequest, id); len(a) != 1 ||
		a[0].Details["device_id"] != dev.id || a[0].Details["harness_id"] != s.harness.id {
		t.Fatalf("remote.device.request audit: %+v", a)
	}
	st, out, _ = d.do(t, "POST", "/api/remote/device-requests", body, as("alice"))
	wantStatus(t, "same request_id", st, out, 409, "duplicate_request")

	st, out, _ = d.do(t, "GET", "/api/remote/device-requests", nil, as("alice"))
	reqs, _ := out["requests"].([]any)
	if st != 200 || len(reqs) != 1 {
		t.Fatalf("pending list: %d %v", st, out)
	}
	r := reqs[0].(map[string]any)
	if r["device_fp_display"] != rcsig.FingerprintDisplay(dev.pub) || r["device_name"] != "Safari on iPhone" ||
		r["user_agent"] != "Mozilla/5.0 (iPhone)" || r["harness"].(map[string]any)["label"] != "homelab" ||
		r["project"].(map[string]any)["id"] != float64(d.w.s.projectID) {
		t.Fatalf("pending request = %v", r)
	}

	// Only the owner sees or decides it.
	st, out, _ = d.do(t, "GET", "/api/remote/device-requests", nil, as("bob"))
	if reqs, _ := out["requests"].([]any); st != 200 || len(reqs) != 0 {
		t.Fatalf("bob's list: %d %v", st, out)
	}
	d.w.bob.AuthTime = time.Now().Unix()
	for _, p := range []string{"", "/approve", "/deny"} {
		m := "POST"
		if p == "" {
			m = "GET"
		}
		st, out, _ = d.do(t, m, "/api/remote/device-requests/"+id+p, nil, as("bob"))
		wantStatus(t, "bob "+m+p, st, out, 404, "not_found")
	}
	st, out = d.hv(t, "bob", "GET", "/harness/v1/harnesses/"+s.harness.id+"/device-requests", nil)
	wantStatus(t, "bob reads alice's harness", st, out, 404, "not_found")
	// A token alone can't approve: the REST routes are the web UI's.
	st, out, _ = d.do(t, "POST", "/api/remote/device-requests/"+id+"/approve", nil, as("alice"), via(auth.ChannelMCP))
	wantStatus(t, "approve over MCP", st, out, 403, "not_ui_channel")

	// Approve needs a sign-in under 12 h old.
	st, out, _ = d.do(t, "POST", "/api/remote/device-requests/"+id+"/approve", nil, as("alice"))
	wantStatus(t, "approve with no sign-in time", st, out, 403, "reauth_required")
	if out["max_auth_age_s"] != float64(43200) {
		t.Fatalf("reauth_required without max_auth_age_s: %v", out)
	}
	d.w.alice.AuthTime = time.Now().Add(-13 * time.Hour).Unix()
	st, out, _ = d.do(t, "POST", "/api/remote/device-requests/"+id+"/approve", nil, as("alice"))
	wantStatus(t, "approve with a 13 h old sign-in", st, out, 403, "reauth_required")
	if got := d.state(t, "alice", id); got["state"] != "pending" {
		t.Fatalf("after refused approves: %v", got)
	}
	signedInNow(d)
	st, out, _ = d.do(t, "POST", "/api/remote/device-requests/"+id+"/approve", nil, as("alice"))
	if st != 200 || out["state"] != "approved" || out["request_id"] != id {
		t.Fatalf("approve: %d %v", st, out)
	}
	if f := hc.expect(t, "device_request"); dataOf(t, f)["request_id"] != id {
		t.Fatalf("hint after approve: %v", f)
	}
	if a := remoteAudit(t, d.w.s.repo, d.w.org.ID, service.AuditRemoteDeviceApprove, id); len(a) != 1 || a[0].Details["via"] != "ui" {
		t.Fatalf("remote.device.approve audit: %+v", a)
	}
	// First decision wins.
	for _, p := range []string{"/approve", "/deny"} {
		st, out, _ = d.do(t, "POST", "/api/remote/device-requests/"+id+p, nil, as("alice"))
		wantStatus(t, "decide again "+p, st, out, 409, "already_decided")
		if out["state"] != "approved" {
			t.Fatalf("409 without state: %v", out)
		}
	}

	// The harness reads it, with the signed request as received.
	st, out = d.hv(t, "alice", "GET", "/harness/v1/harnesses/"+s.harness.id+"/device-requests", nil)
	reqs, _ = out["requests"].([]any)
	if st != 200 || len(reqs) != 1 {
		t.Fatalf("harness list: %d %v", st, out)
	}
	hr := reqs[0].(map[string]any)
	inner, _ := hr["request"].(map[string]any)
	if hr["state"] != "approved" || hr["decided_via"] != "ui" || hr["user_id"] != float64(d.w.alice.User.ID) ||
		inner["device_pub"] != dev.pub || inner["request_id"] != id || hr["sig"] == "" {
		t.Fatalf("harness view = %v", hr)
	}
	// The harness's copy still verifies (7.8.5 step 6).
	if code, dr := rcsig.ParseDeviceRequest(rcsig.Canonical(nil, map[string]any{"request": mustParse(t, inner), "sig": hr["sig"]})); code != "ok" || !dr.SignatureValid() {
		t.Fatalf("stored request doesn't verify: %s", code)
	}

	st, out = d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+id+"/result", pinnedBy(t, s, id))
	if st != 200 || out["state"] != "pinned" {
		t.Fatalf("result pinned: %d %v", st, out)
	}
	st, out = d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+id+"/result", pinnedBy(t, s, id))
	wantStatus(t, "result again", st, out, 409, "already_decided")
	if got := d.state(t, "alice", id); got["state"] != "pinned" || got["decided_via"] != "ui" || got["decided_at_ms"] == nil {
		t.Fatalf("after pin: %v", got)
	}
	st, out, _ = d.do(t, "GET", "/api/remote/device-requests?state=all", nil, as("alice"))
	if reqs, _ := out["requests"].([]any); st != 200 || len(reqs) != 1 || reqs[0].(map[string]any)["decided_via"] != "ui" {
		t.Fatalf("state=all: %d %v", st, out)
	}
	_ = ctx
}

// mustParse is the request object through the strict parser (int64 numbers),
// as a harness would hold it.
func mustParse(t *testing.T, v map[string]any) map[string]any {
	t.Helper()
	parsed, err := rcsig.ParseStrict([]byte(mustJSON(v)))
	if err != nil {
		t.Fatal(err)
	}
	return parsed.(map[string]any)
}

// Without auth_time the sign-in time is the auth.login row of the Dex
// session; with neither, approve fails closed.
func TestDeviceApproval_ReauthFromLoginAudit(t *testing.T) {
	d := newDevEnv(t)
	ctx := context.Background()
	s := d.register(t, "alice")
	d.publish(t, "alice", s.harness)
	db, err := pgx.Connect(ctx, testDSN(t))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close(ctx)
	login := func(sid string, at time.Time) {
		t.Helper()
		if _, err := db.Exec(ctx, `INSERT INTO audit_log (actor_user_id, actor_email, action, session_id, at)
			VALUES ($1, $2, 'auth.login', $3, $4)`, d.w.alice.User.ID, d.w.alice.Email, sid, at); err != nil {
			t.Fatal(err)
		}
	}
	approve := func(id string) (int, map[string]any) {
		st, out, _ := d.do(t, "POST", "/api/remote/device-requests/"+id+"/approve", nil, as("alice"))
		return st, out
	}
	a := d.w.alice
	a.AuthTime, a.SessionStable, a.SessionID = 0, true, "0123456789abcdef0123456789abcdef"
	login(a.SessionID, time.Now().Add(-time.Hour))
	if st, out := approve(d.ask(t, s)); st != 200 || out["state"] != "approved" {
		t.Fatalf("approve with a 1 h old auth.login: %d %v", st, out)
	}
	a.SessionID = "fedcba9876543210fedcba9876543210"
	login(a.SessionID, time.Now().Add(-13*time.Hour))
	st, out := approve(d.ask(t, s))
	wantStatus(t, "13 h old auth.login", st, out, 403, "reauth_required")
	a.SessionID = "00000000000000000000000000000000" // no auth.login row
	st, out = approve(d.ask(t, s))
	wantStatus(t, "no auth.login row", st, out, 403, "reauth_required")
	a.SessionStable = false // derived from iat only: never trusted
	login(a.SessionID, time.Now())
	st, out = approve(d.ask(t, s))
	wantStatus(t, "iat-only session id", st, out, 403, "reauth_required")
}

// Deny needs no recent sign-in; the harness still sees denied requests;
// cancel.
func TestDeviceApproval_DenyAndCancel(t *testing.T) {
	d := newDevEnv(t)
	s := d.register(t, "alice")
	d.publish(t, "alice", s.harness)
	id := d.ask(t, s)
	st, out, _ := d.do(t, "POST", "/api/remote/device-requests/"+id+"/deny", nil, as("alice"))
	if st != 200 || out["state"] != "denied" {
		t.Fatalf("deny: %d %v", st, out)
	}
	if a := remoteAudit(t, d.w.s.repo, d.w.org.ID, service.AuditRemoteDeviceDeny, id); len(a) != 1 || a[0].Details["via"] != "ui" {
		t.Fatalf("remote.device.deny audit: %+v", a)
	}
	signedInNow(d)
	st, out, _ = d.do(t, "POST", "/api/remote/device-requests/"+id+"/approve", nil, as("alice"))
	wantStatus(t, "approve a denied request", st, out, 409, "already_decided")
	st, out = d.hv(t, "alice", "GET", "/harness/v1/harnesses/"+s.harness.id+"/device-requests", nil)
	if reqs, _ := out["requests"].([]any); st != 200 || len(reqs) != 1 || reqs[0].(map[string]any)["state"] != "denied" {
		t.Fatalf("harness sees the denial: %d %v", st, out)
	}
	st, out = d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+id+"/result", failedBy(t, s, id, "wrong_user"))
	wantStatus(t, "result of a denied request", st, out, 409, "already_decided")

	c := d.ask(t, s)
	if st, _, _ := d.do(t, "DELETE", "/api/remote/device-requests/"+c, nil, as("bob")); st != 404 {
		t.Fatalf("bob cancels alice's request: %d", st)
	}
	for i := 0; i < 2; i++ {
		if st, _, _ := d.do(t, "DELETE", "/api/remote/device-requests/"+c, nil, as("alice")); st != 204 {
			t.Fatalf("cancel %d: %d", i, st)
		}
	}
	if got := d.state(t, "alice", c); got["state"] != "cancelled" {
		t.Fatalf("after cancel: %v", got)
	}
	// A failed result from the harness (7.8.5 steps 1-7).
	f := d.ask(t, s)
	st, out = d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+f+"/result",
		resultProof(t, s.harness, f, s.harness.id, "failed", nil, nil, time.Now().UnixMilli(), rcNonce()))
	wantStatus(t, "failed without a code", st, out, 400, "malformed")
	st, out = d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+f+"/result", failedBy(t, s, f, "amp_approval_disabled"))
	if st != 200 || out["state"] != "failed" {
		t.Fatalf("failed result: %d %v", st, out)
	}
	if got := d.state(t, "alice", f); got["result_code"] != "amp_approval_disabled" {
		t.Fatalf("result_code: %v", got)
	}
}

// Requests expire after 10 minutes: deciding one is 410, the sweep marks
// overdue rows expired and deletes final rows after 7 days, and used nonces
// are dropped.
func TestDeviceApproval_Expiry(t *testing.T) {
	d := newDevEnv(t)
	ctx := context.Background()
	s := d.register(t, "alice")
	d.publish(t, "alice", s.harness)
	db, err := pgx.Connect(ctx, testDSN(t))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close(ctx)
	overdue := func(id string) {
		t.Helper()
		if _, err := db.Exec(ctx, `UPDATE remote_device_requests SET created_at = NOW() - interval '11 minutes',
			expires_at = NOW() - interval '1 minute' WHERE request_id = $1`, id); err != nil {
			t.Fatal(err)
		}
	}
	signedInNow(d)
	a := d.ask(t, s)
	overdue(a)
	st, out, _ := d.do(t, "POST", "/api/remote/device-requests/"+a+"/approve", nil, as("alice"))
	wantStatus(t, "approve an overdue request", st, out, 410, "request_expired")
	if got := d.state(t, "alice", a); got["state"] != "expired" {
		t.Fatalf("after 410: %v", got)
	}
	k := d.ask(t, s)
	overdue(k)
	st, out = d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+k+"/decision",
		decision(t, s.harness, k, s.harness.id, "approve", time.Now().UnixMilli(), rcNonce()))
	wantStatus(t, "keyboard approve of an overdue request", st, out, 410, "request_expired")

	// Approved but never pinned within the 10 minutes: the sweep expires it,
	// and a late pin is refused.
	b := d.ask(t, s)
	if st, _, _ := d.do(t, "POST", "/api/remote/device-requests/"+b+"/approve", nil, as("alice")); st != 200 {
		t.Fatalf("approve: %d", st)
	}
	c := d.ask(t, s) // left pending
	overdue(b)
	overdue(c)
	if _, err := db.Exec(ctx, `INSERT INTO remote_harness_nonces (harness_id, nonce, expires_at)
		VALUES ($1, 'old-nonce', NOW() - interval '1 second')`, s.harness.id); err != nil {
		t.Fatal(err)
	}
	d.api.Service().SweepRemoteDevices(ctx)
	for _, id := range []string{b, c} {
		if got := d.state(t, "alice", id); got["state"] != "expired" {
			t.Fatalf("%s after the sweep: %v", id, got)
		}
	}
	st, out = d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+b+"/result", pinnedBy(t, s, b))
	wantStatus(t, "pin after expiry", st, out, 409, "already_decided")
	var n int
	if err := db.QueryRow(ctx, `SELECT count(*) FROM remote_harness_nonces WHERE harness_id = $1 AND nonce = 'old-nonce'`,
		s.harness.id).Scan(&n); err != nil || n != 0 {
		t.Fatalf("expired nonce kept: %d %v", n, err)
	}
	// Final rows go 7 days after they became final.
	if _, err := db.Exec(ctx, `UPDATE remote_device_requests SET final_at = NOW() - interval '8 days' WHERE request_id = $1`, b); err != nil {
		t.Fatal(err)
	}
	d.api.Service().SweepRemoteDevices(ctx)
	st, out, _ = d.do(t, "GET", "/api/remote/device-requests/"+b, nil, as("alice"))
	wantStatus(t, "deleted after 7 days", st, out, 404, "not_found")
	if got := d.state(t, "alice", c); got["state"] != "expired" {
		t.Fatalf("a recent final row was deleted: %v", got)
	}
	// Only the unexpired pending ones count against the 3-per-harness limit.
	for i := 0; i < 3; i++ {
		d.ask(t, s)
	}
	st, out, _ = d.do(t, "POST", "/api/remote/device-requests",
		deviceRequest(t, s.id, s.harness.id, newRCKey(t), rcNonce(), time.Now().UnixMilli()), as("alice"))
	wantStatus(t, "a 4th pending request", st, out, 429, "rate_limited")
}

// The keyboard decision (8.5.3, #6307): only with the harness key.
func TestDeviceApproval_KeyboardDecision(t *testing.T) {
	d := newDevEnv(t)
	s := d.register(t, "alice")
	d.publish(t, "alice", s.harness)
	now := time.Now().UnixMilli()
	path := func(id string) string { return "/harness/v1/device-requests/" + id + "/decision" }

	a := d.ask(t, s)
	other := newRCKey(t)
	st, out := d.hv(t, "alice", "POST", path(a), decision(t, other, a, s.harness.id, "approve", now, rcNonce()))
	wantStatus(t, "signed by another key", st, out, 403, "bad_signature")
	st, out = d.hv(t, "alice", "POST", path(a), decision(t, other, a, other.id, "deny", now, rcNonce()))
	wantStatus(t, "another harness", st, out, 400, "wrong_harness")
	st, out = d.hv(t, "alice", "POST", path(a), decision(t, s.harness, rcNonce(), s.harness.id, "approve", now, rcNonce()))
	wantStatus(t, "request_id isn't the path's", st, out, 400, "malformed")
	st, out = d.hv(t, "alice", "POST", path(a), decision(t, s.harness, a, s.harness.id, "approve", now-61_000, rcNonce()))
	wantStatus(t, "stale", st, out, 400, "stale_ts")
	good := decision(t, s.harness, a, s.harness.id, "approve", now, rcNonce())
	st, out = d.hv(t, "bob", "POST", path(a), good)
	wantStatus(t, "bob with alice's proof", st, out, 404, "not_found")
	if got := d.state(t, "alice", a); got["state"] != "pending" {
		t.Fatalf("refused decisions changed the request: %v", got)
	}
	// No recent sign-in needed: the proof is the person at the keyboard.
	st, out = d.hv(t, "alice", "POST", path(a), good)
	if st != 200 || out["state"] != "approved" {
		t.Fatalf("keyboard approve: %d %v", st, out)
	}
	if got := d.state(t, "alice", a); got["decided_via"] != "keyboard" {
		t.Fatalf("decided_via: %v", got)
	}
	if au := remoteAudit(t, d.w.s.repo, d.w.org.ID, service.AuditRemoteDeviceApprove, a); len(au) != 1 || au[0].Details["via"] != "keyboard" {
		t.Fatalf("keyboard approve audit: %+v", au)
	}
	st, out = d.hv(t, "alice", "POST", path(a), good)
	wantStatus(t, "the same proof again", st, out, 400, "replayed_nonce")
	st, out = d.hv(t, "alice", "POST", path(a), decision(t, s.harness, a, s.harness.id, "deny", now, rcNonce()))
	wantStatus(t, "deny after approve", st, out, 409, "already_decided")

	b := d.ask(t, s)
	st, out = d.hv(t, "alice", "POST", path(b), decision(t, s.harness, b, s.harness.id, "deny", now, rcNonce()))
	if st != 200 || out["state"] != "denied" {
		t.Fatalf("keyboard deny: %d %v", st, out)
	}
	// AMP answered first: the keyboard gets 409 with the state.
	c := d.ask(t, s)
	if st, _, _ := d.do(t, "POST", "/api/remote/device-requests/"+c+"/deny", nil, as("alice")); st != 200 {
		t.Fatal("ui deny")
	}
	st, out = d.hv(t, "alice", "POST", path(c), decision(t, s.harness, c, s.harness.id, "approve", now, rcNonce()))
	wantStatus(t, "keyboard after the UI", st, out, 409, "already_decided")
	if out["state"] != "denied" {
		t.Fatalf("409 state: %v", out)
	}
}

// POST …/result needs a harness-key proof (#6322): a bearer credential alone
// (a leaked agent or MCP token) can't fail, in effect deny, a pending request.
func TestDeviceApproval_ResultProof(t *testing.T) {
	d := newDevEnv(t)
	s := d.register(t, "alice")
	d.publish(t, "alice", s.harness)
	now := time.Now().UnixMilli()
	path := func(id string) string { return "/harness/v1/device-requests/" + id + "/result" }

	a := d.ask(t, s)
	other := newRCKey(t)
	st, out := d.hv(t, "alice", "POST", path(a), []byte(`{"result":"failed","code":"wrong_user","pinned_until_ms":null}`))
	wantStatus(t, "the old unsigned body", st, out, 400, "malformed")
	st, out = d.hv(t, "alice", "POST", path(a), resultProof(t, other, a, s.harness.id, "failed", "wrong_user", nil, now, rcNonce()))
	wantStatus(t, "signed by another key", st, out, 403, "bad_signature")
	st, out = d.hv(t, "alice", "POST", path(a), resultProof(t, other, a, other.id, "failed", "wrong_user", nil, now, rcNonce()))
	wantStatus(t, "another harness", st, out, 400, "wrong_harness")
	st, out = d.hv(t, "alice", "POST", path(a), decision(t, s.harness, a, s.harness.id, "deny", now, rcNonce()))
	wantStatus(t, "a decision proof", st, out, 400, "malformed")
	asDecision := signedBody(t, s.harness, rcsig.PrefixDeviceDecision, "proof", map[string]any{"v": int64(1),
		"alg": "ES256", "request_id": a, "harness_id": s.harness.id, "result": "failed", "code": "wrong_user",
		"pinned_until_ms": nil, "ts": now, "nonce": rcNonce()})
	st, out = d.hv(t, "alice", "POST", path(a), asDecision)
	wantStatus(t, "signed under the decision prefix", st, out, 403, "bad_signature")
	st, out = d.hv(t, "alice", "POST", path(a), resultProof(t, s.harness, rcNonce(), s.harness.id, "failed", "wrong_user", nil, now, rcNonce()))
	wantStatus(t, "request_id isn't the path's", st, out, 400, "malformed")
	st, out = d.hv(t, "alice", "POST", path(a), resultProof(t, s.harness, a, s.harness.id, "failed", "wrong_user", nil, now-61_000, rcNonce()))
	wantStatus(t, "stale", st, out, 400, "stale_ts")
	good := failedBy(t, s, a, "wrong_user")
	st, out = d.hv(t, "bob", "POST", path(a), good)
	wantStatus(t, "bob with alice's proof", st, out, 404, "not_found")
	if got := d.state(t, "alice", a); got["state"] != "pending" {
		t.Fatalf("refused results changed the request: %v", got)
	}
	st, out = d.hv(t, "alice", "POST", path(a), good)
	if st != 200 || out["state"] != "failed" {
		t.Fatalf("signed failed result: %d %v", st, out)
	}
	if got := d.state(t, "alice", a); got["result_code"] != "wrong_user" {
		t.Fatalf("result_code: %v", got)
	}
	// The same proof again is a replay, before the state check.
	st, out = d.hv(t, "alice", "POST", path(a), good)
	wantStatus(t, "the same proof again", st, out, 400, "replayed_nonce")
}

// The browser's request checks, the org's keyboard-only policy, and the
// fail-closed audits.
func TestDeviceApproval_RequestRefusalsAndPolicy(t *testing.T) {
	d := newDevEnv(t)
	ctx := context.Background()
	s := d.register(t, "alice")
	now := time.Now().UnixMilli()
	post := func(body []byte, opts ...reqOpt) (int, map[string]any) {
		st, out, _ := d.do(t, "POST", "/api/remote/device-requests", body, append([]reqOpt{as("alice")}, opts...)...)
		return st, out
	}
	dev := newRCKey(t)
	st, out := post(deviceRequest(t, s.id, s.harness.id, dev, rcNonce(), now))
	wantStatus(t, "harness never published", st, out, 409, "harness_unknown")
	d.publish(t, "alice", s.harness)

	st, out = post([]byte(`{"request":{},"sig":"x"}`))
	wantStatus(t, "malformed", st, out, 400, "malformed")
	st, out = post([]byte(`{"request":` + strings.Repeat(" ", 9000) + `{}}`))
	wantStatus(t, "too large", st, out, 413, "too_large")
	st, out = post(deviceRequest(t, "rs_nope", s.harness.id, dev, rcNonce(), now))
	wantStatus(t, "unknown session", st, out, 404, "not_found")
	st, out = post(deviceRequest(t, s.id, newRCKey(t).id, dev, rcNonce(), now))
	wantStatus(t, "not the session's harness", st, out, 400, "wrong_harness")
	st, out = post(deviceRequest(t, s.id, s.harness.id, dev, rcNonce(), now-61_000))
	wantStatus(t, "stale", st, out, 400, "stale_ts")
	// Signed by another key than device_pub.
	impostor := dev
	impostor.priv = newRCKey(t).priv
	st, out = post(deviceRequest(t, s.id, s.harness.id, impostor, rcNonce(), now))
	wantStatus(t, "bad signature", st, out, 403, "bad_signature")
	// device_id isn't fp(device_pub).
	mismatch := dev
	mismatch.id = newRCKey(t).id
	st, out = post(deviceRequest(t, s.id, s.harness.id, mismatch, rcNonce(), now))
	wantStatus(t, "device_id mismatch", st, out, 400, "malformed")
	st, out = post(deviceRequest(t, s.id, s.harness.id, dev, rcNonce(), now), via(auth.ChannelMCP))
	wantStatus(t, "over MCP", st, out, 403, "not_ui_channel")
	bobs := d.register(t, "bob")
	st, out = post(deviceRequest(t, bobs.id, bobs.harness.id, dev, rcNonce(), now))
	wantStatus(t, "bob's session", st, out, 404, "not_found")

	// The org turns AMP approval off (an org admin, web UI).
	st, out, _ = d.do(t, "PUT", fmt.Sprintf("/api/orgs/%d/remote-control", d.w.org.ID), map[string]any{"device_approval": "nope"}, as("orgadmin"))
	wantStatus(t, "bad device_approval", st, out, 400, "malformed")
	st, out, _ = d.do(t, "PUT", fmt.Sprintf("/api/orgs/%d/remote-control", d.w.org.ID), map[string]any{"device_approval": "keyboard"}, as("orgadmin"))
	if st != 200 || out["device_approval"] != "keyboard" || out["enabled"] != true {
		t.Fatalf("set keyboard: %d %v", st, out)
	}
	st, out, _ = d.do(t, "PUT", fmt.Sprintf("/api/orgs/%d/remote-control", d.w.org.ID), map[string]any{"device_pin_days": 7}, as("orgadmin"))
	if st != 200 || out["device_approval"] != "keyboard" {
		t.Fatalf("left out of a PUT, device_approval changed: %d %v", st, out)
	}
	st, out = post(deviceRequest(t, s.id, s.harness.id, dev, rcNonce(), now))
	wantStatus(t, "org says keyboard", st, out, 403, "amp_approval_disabled")
	if _, _, err := func() (int, map[string]any, error) {
		pol, err := d.w.s.repo.GetOrgRemotePolicy(ctx, d.w.org.ID)
		if err == nil {
			pol.DeviceApproval = domain.RemoteDeviceApprovalAMP
			err = d.w.s.repo.SetOrgRemotePolicy(ctx, d.w.org.ID, pol)
		}
		return 0, nil, err
	}(); err != nil {
		t.Fatal(err)
	}

	// remote.device.request fails closed: no audit row, no request.
	undo := breakRemoteAudit(t, d.w.alice.Email, service.AuditRemoteDeviceRequest)
	id := rcNonce()
	st, out = post(deviceRequest(t, s.id, s.harness.id, dev, id, now))
	wantStatus(t, "request with the audit log down", st, out, 503, "audit_unavailable")
	undo()
	st, out, _ = d.do(t, "GET", "/api/remote/device-requests/"+id, nil, as("alice"))
	wantStatus(t, "the refused request is gone", st, out, 404, "not_found")

	// remote.device.approve fails closed: the request stays pending.
	a := d.ask(t, s)
	signedInNow(d)
	undo = breakRemoteAudit(t, d.w.alice.Email, service.AuditRemoteDeviceApprove)
	st, out, _ = d.do(t, "POST", "/api/remote/device-requests/"+a+"/approve", nil, as("alice"))
	wantStatus(t, "approve with the audit log down", st, out, 503, "audit_unavailable")
	st, out = d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+a+"/decision",
		decision(t, s.harness, a, s.harness.id, "approve", time.Now().UnixMilli(), rcNonce()))
	wantStatus(t, "keyboard approve with the audit log down", st, out, 503, "audit_unavailable")
	undo()
	if got := d.state(t, "alice", a); got["state"] != "pending" {
		t.Fatalf("after failed approves: %v", got)
	}
	// Deny is best effort.
	defer breakRemoteAudit(t, d.w.alice.Email, service.AuditRemoteDeviceDeny)()
	st, out, _ = d.do(t, "POST", "/api/remote/device-requests/"+a+"/deny", nil, as("alice"))
	if st != 200 || out["state"] != "denied" {
		t.Fatalf("deny with its audit down: %d %v", st, out)
	}
}

// DELETE /api/sessions/devices/:device_id (#6308): every live harness of the
// caller hears device_revoked {device_id}; sessions stay up.
func TestDeviceApproval_RevokeOneDevice(t *testing.T) {
	d := newDevEnv(t)
	ctx := context.Background()
	a, b := d.register(t, "alice"), d.register(t, "alice")
	ha, hb := a.connect(t), b.connect(t)
	dev, keep := newRCKey(t), newRCKey(t)
	a.pin(t, dev, time.Now().Add(time.Hour))
	a.pin(t, keep, time.Now().Add(time.Hour))

	st, body, _ := d.do(t, "DELETE", "/api/sessions/devices/not-a-device", nil, as("alice"))
	wantStatus(t, "bad device id", st, body, 400, "malformed")
	st, body, _ = d.do(t, "DELETE", "/api/sessions/devices/"+dev.id, nil, as("alice"), fromOrigin("https://evil.test"))
	wantStatus(t, "cross-site", st, body, 403, "cross_site")
	st, body, _ = d.do(t, "DELETE", "/api/sessions/devices/"+dev.id, nil, as("alice"))
	if st != 200 || body["devices_revoked"] != float64(1) {
		t.Fatalf("revoke device: %d %v", st, body)
	}
	for _, c := range []*sseConn{ha, hb} {
		if f := c.expect(t, "device_revoked"); dataOf(t, f)["device_id"] != dev.id || dataOf(t, f)["all"] != nil {
			t.Fatalf("device_revoked: %v", f)
		}
	}
	if got, err := d.w.s.repo.GetRemoteDevice(ctx, d.w.alice.User.ID, a.harness.id, dev.id); err != nil || got.RevokedAt == nil {
		t.Fatalf("device not revoked: %+v %v", got, err)
	}
	if got, err := d.w.s.repo.GetRemoteDevice(ctx, d.w.alice.User.ID, a.harness.id, keep.id); err != nil || got.RevokedAt != nil {
		t.Fatalf("the other device was revoked: %+v %v", got, err)
	}
	for _, s := range []*rcSession{a, b} {
		if after, err := d.w.s.repo.GetRemoteSession(ctx, s.id); err != nil || !after.Active() {
			t.Fatalf("session %s ended: %+v %v", s.id, after, err)
		}
	}
	if au := remoteAudit(t, d.w.s.repo, d.w.org.ID, domain.AuditRemoteDeviceRevoke, ""); len(au) == 0 {
		// Without a session the entry has no org; look it up by actor instead.
		all, err := d.w.s.repo.ListAudit(ctx, domain.AuditFilter{Action: domain.AuditRemoteDeviceRevoke, Limit: 50})
		found := false
		for _, e := range all {
			if e.Details["device_id"] == dev.id {
				found = true
			}
		}
		if err != nil || !found {
			t.Fatalf("remote.device.revoke audit missing: %v", err)
		}
	}
	// Not paired: 0, not an error. Bob's revoke touches nothing of alice's.
	st, body, _ = d.do(t, "DELETE", "/api/sessions/devices/"+dev.id, nil, as("alice"))
	if st != 200 || body["devices_revoked"] != float64(0) {
		t.Fatalf("revoke again: %d %v", st, body)
	}
	st, body, _ = d.do(t, "DELETE", "/api/sessions/devices/"+keep.id, nil, as("bob"))
	if st != 200 || body["devices_revoked"] != float64(0) {
		t.Fatalf("bob: %d %v", st, body)
	}
}

// A revoke (per device, and revoke-all) is stamped on the owner's approved
// and pinned device requests (#6325), so GET /api/remote/device-requests
// ?state=all shows it in any browser. The relay records it through
// relay_revoke_device_requests as its own least-privilege role; the state
// stays, pending requests and other people's are untouched.
func TestDeviceApproval_RevokeMarksRequests(t *testing.T) {
	d := newDevEnv(t)
	s := d.register(t, "alice")
	_ = s.connect(t)
	d.publish(t, "alice", s.harness)
	signedInNow(d)

	askFor := func(dev rcKey) string {
		t.Helper()
		id := rcNonce()
		st, out, _ := d.do(t, "POST", "/api/remote/device-requests",
			deviceRequest(t, s.id, s.harness.id, dev, id, time.Now().UnixMilli()), as("alice"))
		wantStatus(t, "device request", st, out, 201, "")
		return id
	}
	approve := func(id string) {
		t.Helper()
		st, out, _ := d.do(t, "POST", "/api/remote/device-requests/"+id+"/approve", nil, as("alice"))
		if st != 200 || out["state"] != "approved" {
			t.Fatalf("approve %s: %d %v", id, st, out)
		}
	}
	dev, other := newRCKey(t), newRCKey(t)
	pinned := askFor(dev) // approved, then pinned by the harness
	approve(pinned)
	if st, out := d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+pinned+"/result", pinnedBy(t, s, pinned)); st != 200 || out["state"] != "pinned" {
		t.Fatalf("pin: %d %v", st, out)
	}
	approved := askFor(dev) // approved, not pinned yet
	approve(approved)
	pending := askFor(dev) // never decided
	otherReq := askFor(other)
	approve(otherReq)

	// listed is state=all as another browser sees it: request_id -> row.
	listed := func() map[string]map[string]any {
		t.Helper()
		st, out, _ := d.do(t, "GET", "/api/remote/device-requests?state=all", nil, as("alice"),
			header("User-Agent", "Mozilla/5.0 (Windows NT 10.0) Firefox/133.0"))
		reqs, _ := out["requests"].([]any)
		if st != 200 || len(reqs) != 4 {
			t.Fatalf("state=all: %d %v", st, out)
		}
		m := map[string]map[string]any{}
		for _, r := range reqs {
			row := r.(map[string]any)
			if _, ok := row["revoked_at_ms"]; !ok {
				t.Fatalf("state=all row without revoked_at_ms: %v", row)
			}
			m[row["request_id"].(string)] = row
		}
		return m
	}
	for id, row := range listed() {
		if row["revoked_at_ms"] != nil {
			t.Fatalf("%s revoked before any revoke: %v", id, row)
		}
	}

	// Bob revoking the same device id touches nothing of alice's.
	if st, body, _ := d.do(t, "DELETE", "/api/sessions/devices/"+dev.id, nil, as("bob")); st != 200 {
		t.Fatalf("bob's revoke: %d %v", st, body)
	}
	for id, row := range listed() {
		if row["revoked_at_ms"] != nil {
			t.Fatalf("bob's revoke stamped alice's %s: %v", id, row)
		}
	}

	before := time.Now().Add(-time.Second).UnixMilli()
	if st, body, _ := d.do(t, "DELETE", "/api/sessions/devices/"+dev.id, nil, as("alice")); st != 200 {
		t.Fatalf("revoke device: %d %v", st, body)
	}
	rows := listed()
	for _, c := range []struct{ id, state string }{{pinned, "pinned"}, {approved, "approved"}} {
		row := rows[c.id]
		at, _ := row["revoked_at_ms"].(float64)
		if row["state"] != c.state || int64(at) < before {
			t.Fatalf("%s after revoke: %v, want state %s with revoked_at_ms", c.state, row, c.state)
		}
		if got := d.state(t, "alice", c.id); got["revoked_at_ms"] != row["revoked_at_ms"] {
			t.Fatalf("single GET of %s: %v", c.state, got)
		}
	}
	if rows[pending]["revoked_at_ms"] != nil || rows[pending]["state"] != "pending" {
		t.Fatalf("pending request stamped: %v", rows[pending])
	}
	if rows[otherReq]["revoked_at_ms"] != nil {
		t.Fatalf("the other device's request stamped: %v", rows[otherReq])
	}
	if got, err := d.w.s.repo.GetDeviceRequest(context.Background(), d.w.alice.User.ID, pinned); err != nil ||
		got.RevokedBy == nil || *got.RevokedBy != d.w.alice.User.ID {
		t.Fatalf("revoked_by = %+v (%v), want alice", got, err)
	}
	// A second revoke keeps the first time.
	if st, _, _ := d.do(t, "DELETE", "/api/sessions/devices/"+dev.id, nil, as("alice")); st != 200 {
		t.Fatalf("revoke again: %d", st)
	}
	if again := listed(); again[pinned]["revoked_at_ms"] != rows[pinned]["revoked_at_ms"] {
		t.Fatalf("second revoke moved revoked_at_ms: %v -> %v", rows[pinned], again[pinned])
	}

	// Revoke-all stamps the rest of alice's approved and pinned requests.
	if st, body, _ := d.do(t, "POST", "/api/sessions/revoke-all", nil, as("alice")); st != 200 {
		t.Fatalf("revoke-all: %d %v", st, body)
	}
	rows = listed()
	if rows[otherReq]["revoked_at_ms"] == nil || rows[pending]["revoked_at_ms"] != nil {
		t.Fatalf("after revoke-all: other %v, pending %v", rows[otherReq], rows[pending])
	}
}

// /harness/v1 on the real MCP listener (newMCPHTTPHandler with the /mcp
// verifier): an agent token is its owner there, an amp_ token is refused,
// and no credential is 401 (#6268 mounts it; #6264 made aat_ valid there).
func TestDeviceApproval_MountedOnMCPListener(t *testing.T) {
	w := newRBACWorld(t)
	enableOrg(t, w.s.repo, w.org.ID, true)
	rest := api.NewRestHandler(w.s.reg, w.s.repo, w.s.hub, w.s.kb)
	rest.SetRemoteControl(remoteOn)
	mux := http.NewServeMux()
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)
	mux.Handle("/", newMCPHTTPHandler(newMCPServer(mcp.NewServer(w.s.reg, w.s.repo, w.s.hub, w.s.kb)),
		auth.NewAPITokenVerifier(w.s.repo), mcpHTTPConfig{PublicURL: srv.URL + "/mcp", Harness: rest.HarnessV1Handler()}))

	k := newRCKey(t)
	put := func(token string) (int, string) {
		t.Helper()
		req, _ := http.NewRequest("PUT", srv.URL+"/harness/v1/harnesses/"+k.id,
			strings.NewReader(string(identity(t, k, time.Now().UnixMilli(), rcNonce()))))
		req.Header.Set("Content-Type", "application/json")
		if token != "" {
			req.Header.Set("Authorization", "Bearer "+token)
		}
		resp, err := http.DefaultClient.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		raw, _ := io.ReadAll(resp.Body)
		return resp.StatusCode, string(raw)
	}
	if st, _ := put(""); st != http.StatusUnauthorized {
		t.Fatalf("no credential: %d", st)
	}
	ampTok := mintToken(t, newRestAs(t, w), "alice", "me")
	if st, body := put(ampTok); st != 403 || !strings.Contains(body, "token_not_allowed") {
		t.Fatalf("amp_ token: %d %s", st, body)
	}
	secret, tok := mintAgentToken(t, w.s.repo, w.alice.User.ID, "homelab")
	if st, body := put(secret); st != 200 || !strings.Contains(body, k.id) {
		t.Fatalf("agent token: %d %s", st, body)
	}
	h, err := w.s.repo.GetRemoteHarness(context.Background(), k.id)
	if err != nil || h.UserID != w.alice.User.ID || h.AgentTokenID == nil || *h.AgentTokenID != tok.ID {
		t.Fatalf("harness row: %+v %v", h, err)
	}
	// Without remote control the routes don't exist.
	off := api.NewRestHandler(w.s.reg, w.s.repo, w.s.hub, w.s.kb)
	mux2 := http.NewServeMux()
	srv2 := httptest.NewServer(mux2)
	t.Cleanup(srv2.Close)
	mux2.Handle("/", newMCPHTTPHandler(newMCPServer(mcp.NewServer(w.s.reg, w.s.repo, w.s.hub, w.s.kb)),
		auth.NewAPITokenVerifier(w.s.repo), mcpHTTPConfig{PublicURL: srv2.URL + "/mcp", Harness: off.HarnessV1Handler()}))
	srv = srv2
	if st, body := put(secret); st != 404 || !strings.Contains(body, "not_found") {
		t.Fatalf("remote control off: %d %s", st, body)
	}
}

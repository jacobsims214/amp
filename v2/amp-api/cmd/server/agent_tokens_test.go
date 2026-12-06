package main

// Agent tokens over REST (remote-control protocol 8.4.5, AMP #6261):
// POST/GET /api/agent-tokens and DELETE /api/agent-tokens/:id — a person in
// the web UI only, their own tokens only, the secret once, the audit trail,
// and revocation ending the token's live remote sessions (8.4.4).

import (
	"context"
	"fmt"
	"net/http"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/simstech/amp-api/internal/api"
	"github.com/simstech/amp-api/internal/auth"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/service"
)

// agentTokenWorld is a REST server with remote control on, whose service's
// OnRemoteEnded records what it would tell the relay.
type agentTokenWorld struct {
	w   *rbacWorld
	ra  *restAs
	svc *service.Service

	mu    sync.Mutex
	ended []domain.RemoteSession
}

func newAgentTokenWorld(t *testing.T) *agentTokenWorld {
	t.Helper()
	aw := &agentTokenWorld{w: newRBACWorld(t)}
	aw.ra = newRestAsWith(t, aw.w, func(h *api.RestHandler) {
		h.SetRemoteControl(remoteOn)
		aw.svc = h.Service()
		aw.svc.OnRemoteEnded = func(e []domain.RemoteSession) {
			aw.mu.Lock()
			defer aw.mu.Unlock()
			aw.ended = append(aw.ended, e...)
		}
	})
	agent := *aw.w.alice
	agentUser := *aw.w.alice.User
	agentUser.Kind = domain.UserKindAgent
	agent.User = &agentUser
	aw.ra.ids["agent"] = &agent
	return aw
}

func (aw *agentTokenWorld) create(t *testing.T, who string, body map[string]any) map[string]any {
	t.Helper()
	out := aw.ra.want(t, 201, who, "POST", "/api/agent-tokens", body)
	return out
}

func (aw *agentTokenWorld) list(t *testing.T, who string) []map[string]any {
	t.Helper()
	out := aw.ra.want(t, 200, who, "GET", "/api/agent-tokens", nil)
	var toks []map[string]any
	for _, v := range out["tokens"].([]any) {
		toks = append(toks, v.(map[string]any))
	}
	return toks
}

func tokenID(t *testing.T, created map[string]any) int {
	t.Helper()
	tok, ok := created["token"].(map[string]any)
	if !ok {
		t.Fatalf("no token in %v", created)
	}
	return int(tok["id"].(float64))
}

func wantRESTCode(t *testing.T, what string, code int, out map[string]any, wantStatus int, wantCode string) {
	t.Helper()
	if code != wantStatus || out["code"] != wantCode || out["error"] == "" {
		t.Fatalf("%s: %d %v, want %d %s", what, code, out, wantStatus, wantCode)
	}
}

// Create: the shape, the secret once, the defaults and the input checks.
func TestAgentTokens_Create(t *testing.T) {
	aw := newAgentTokenWorld(t)
	ctx := context.Background()

	before := time.Now()
	out := aw.create(t, "alice", map[string]any{"name": "  homelab container  "})
	secret, _ := out["secret"].(string)
	if !strings.HasPrefix(secret, "aat_") || len(secret) != 47 {
		t.Fatalf("secret %q: want aat_ + 43 b64u chars", secret)
	}
	tok := out["token"].(map[string]any)
	if tok["name"] != "homelab container" || tok["scope"] != domain.TokenScopeAgent || tok["prefix"] != secret[:10] ||
		tok["revoked_at_ms"] != nil || tok["last_used_at_ms"] != nil || tok["live_sessions"] != float64(0) {
		t.Fatalf("created token = %v", tok)
	}
	if _, leaked := tok["token_hash"]; leaked {
		t.Fatalf("created token carries its hash: %v", tok)
	}
	// Default lifetime: 90 days.
	exp := time.UnixMilli(int64(tok["expires_at_ms"].(float64)))
	if d := exp.Sub(before); d < 90*24*time.Hour-time.Minute || d > 90*24*time.Hour+time.Minute {
		t.Fatalf("expires in %v, want 90 days", d)
	}
	// The secret is what's stored (its SHA-256), and the relay's function
	// resolves it to alice.
	db, err := pgx.Connect(ctx, testDSN(t))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close(ctx)
	var uid, tid int
	if err := db.QueryRow(ctx, `SELECT user_id, token_id FROM relay_agent_token_principal($1)`,
		auth.HashAPIToken(secret)).Scan(&uid, &tid); err != nil || uid != aw.w.alice.User.ID || tid != tokenID(t, out) {
		t.Fatalf("relay_agent_token_principal = (%d, %d) %v, want (%d, %d)", uid, tid, err, aw.w.alice.User.ID, tokenID(t, out))
	}

	// 0 days: never expires. 365 is allowed.
	never := aw.create(t, "alice", map[string]any{"name": "forever", "expires_in_days": 0})
	if never["token"].(map[string]any)["expires_at_ms"] != nil {
		t.Fatalf("0 days: %v", never)
	}
	aw.create(t, "alice", map[string]any{"name": "a year", "expires_in_days": 365})

	for _, bad := range []map[string]any{
		{"name": ""}, {"name": "   "}, {"name": strings.Repeat("x", 101)},
		{"name": "x", "expires_in_days": -1}, {"name": "x", "expires_in_days": 366},
		{"name": "x", "expires_in_days": "90"},
	} {
		code, o := aw.ra.do(t, "alice", "POST", "/api/agent-tokens", bad)
		wantRESTCode(t, fmt.Sprintf("POST %v", bad), code, o, 400, domain.RemoteCodeMalformed)
	}
	aw.create(t, "alice", map[string]any{"name": strings.Repeat("é", 100)})

	// Not JSON, and too big.
	req, _ := http.NewRequest("POST", aw.ra.server.URL+"/api/agent-tokens", strings.NewReader(`{"name":"x"}`))
	req.Header.Set("X-Test-As", "alice")
	req.Header.Set("Content-Type", "text/plain")
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	resp.Body.Close()
	if resp.StatusCode != 415 {
		t.Fatalf("text/plain: %d, want 415", resp.StatusCode)
	}
	code, o := aw.ra.do(t, "alice", "POST", "/api/agent-tokens", map[string]any{"name": "x", "pad": strings.Repeat("y", 5000)})
	wantRESTCode(t, "5 KB body", code, o, 400, domain.RemoteCodeMalformed)

	// The audit entry, with metadata only.
	entries, err := aw.w.s.repo.ListAudit(ctx, domain.AuditFilter{ActorUserID: aw.w.alice.User.ID,
		Action: service.AuditAgentTokenCreate, Limit: 50})
	if err != nil {
		t.Fatal(err)
	}
	if len(entries) != 4 {
		t.Fatalf("agent_token.create entries: %d, want 4", len(entries))
	}
	first := entries[len(entries)-1]
	if first.Details["token_id"] != float64(tokenID(t, out)) || first.Details["name"] != "homelab container" ||
		first.Details["expires_at"] == nil {
		t.Fatalf("agent_token.create details = %v", first.Details)
	}
	for _, e := range entries {
		if strings.Contains(fmt.Sprint(e.Details)+e.Summary, secret[10:]) {
			t.Fatalf("audit entry carries the secret: %+v", e)
		}
	}
}

// Only a person in the web UI: not an API token, not MCP, not an agent
// account, not unauthenticated.
func TestAgentTokens_UIPersonOnly(t *testing.T) {
	aw := newAgentTokenWorld(t)
	body := map[string]any{"name": "x"}
	for _, ch := range []string{auth.ChannelToken, auth.ChannelMCP, auth.ChannelRESTOther} {
		for _, m := range []struct{ method, path string }{
			{"POST", "/api/agent-tokens"}, {"GET", "/api/agent-tokens"}, {"DELETE", "/api/agent-tokens/1"},
		} {
			code, out := aw.ra.doVia(t, ch, "alice", m.method, m.path, body)
			wantRESTCode(t, m.method+" via "+ch, code, out, 403, domain.RemoteCodeNotUIChannel)
		}
	}
	code, out := aw.ra.do(t, "agent", "POST", "/api/agent-tokens", body)
	wantRESTCode(t, "agent account", code, out, 403, domain.RemoteCodeAgentNotAllowed)
	code, out = aw.ra.do(t, "agent", "GET", "/api/agent-tokens", nil)
	wantRESTCode(t, "agent account list", code, out, 403, domain.RemoteCodeAgentNotAllowed)
	if code, _ := aw.ra.do(t, "", "GET", "/api/agent-tokens", nil); code != 401 {
		t.Fatalf("unauthenticated: %d, want 401", code)
	}
	if code, _ := aw.ra.do(t, "", "POST", "/api/agent-tokens", body); code != 401 {
		t.Fatalf("unauthenticated POST: %d, want 401", code)
	}
}

// List and revoke: each person sees and revokes only their own agent tokens;
// someone else's (or a non-agent token) is the same 404 as a missing one.
func TestAgentTokens_ListAndRevokeOwnOnly(t *testing.T) {
	aw := newAgentTokenWorld(t)
	ctx := context.Background()
	a1 := tokenID(t, aw.create(t, "alice", map[string]any{"name": "one"}))
	a2 := tokenID(t, aw.create(t, "alice", map[string]any{"name": "two"}))
	b1 := tokenID(t, aw.create(t, "bob", map[string]any{"name": "bob's"}))
	// alice's ordinary API token isn't an agent token.
	apiTok := aw.ra.want(t, 200, "alice", "POST", fmt.Sprintf("/api/users/%d/tokens", aw.w.alice.User.ID),
		map[string]any{"name": "cli"})["token"].(map[string]any)
	apiID := int(apiTok["id"].(float64))

	ids := func(toks []map[string]any) []int {
		var out []int
		for _, tk := range toks {
			if _, has := tk["secret"]; has {
				t.Fatalf("list carries a secret: %v", tk)
			}
			out = append(out, int(tk["id"].(float64)))
		}
		return out
	}
	if got := ids(aw.list(t, "alice")); fmt.Sprint(got) != fmt.Sprint([]int{a2, a1}) {
		t.Fatalf("alice's list = %v, want [%d %d] (newest first, no other tokens)", got, a2, a1)
	}
	if got := ids(aw.list(t, "bob")); fmt.Sprint(got) != fmt.Sprint([]int{b1}) {
		t.Fatalf("bob's list = %v, want [%d]", got, b1)
	}
	if got := aw.list(t, "carol"); len(got) != 0 {
		t.Fatalf("carol's list = %v, want empty", got)
	}
	if raw := aw.ra.want(t, 200, "root", "GET", "/api/agent-tokens", nil); len(raw["tokens"].([]any)) != 0 {
		t.Fatalf("a global admin's own list shows others' tokens: %v", raw)
	}

	for _, c := range []struct {
		who string
		id  int
	}{{"bob", a1}, {"root", a1}, {"alice", b1}, {"alice", apiID}, {"alice", 999999999}} {
		code, out := aw.ra.do(t, c.who, "DELETE", fmt.Sprintf("/api/agent-tokens/%d", c.id), nil)
		wantRESTCode(t, fmt.Sprintf("%s deletes %d", c.who, c.id), code, out, 404, domain.RemoteCodeNotFound)
	}
	code, out := aw.ra.do(t, "alice", "DELETE", "/api/agent-tokens/abc", nil)
	wantRESTCode(t, "malformed id", code, out, 404, domain.RemoteCodeNotFound)
	if tk, _ := aw.w.s.repo.GetAgentToken(ctx, aw.w.alice.User.ID, a1); tk == nil || tk.RevokedAt != nil {
		t.Fatalf("a refused revoke revoked it: %+v", tk)
	}

	got := aw.ra.want(t, 200, "alice", "DELETE", fmt.Sprintf("/api/agent-tokens/%d", a1), nil)
	if got["token_id"] != float64(a1) || got["revoked"] != true || got["sessions_ended"] != float64(0) {
		t.Fatalf("revoke = %v", got)
	}
	// Again: still 200, nothing ended, one audit entry.
	got = aw.ra.want(t, 200, "alice", "DELETE", fmt.Sprintf("/api/agent-tokens/%d", a1), nil)
	if got["revoked"] != true || got["sessions_ended"] != float64(0) {
		t.Fatalf("second revoke = %v", got)
	}
	revokes, err := aw.w.s.repo.ListAudit(ctx, domain.AuditFilter{ActorUserID: aw.w.alice.User.ID,
		Action: service.AuditAgentTokenRevoke, Limit: 50})
	if err != nil || len(revokes) != 1 || revokes[0].Details["token_id"] != float64(a1) {
		t.Fatalf("agent_token.revoke entries = %+v %v, want one for %d", revokes, err, a1)
	}
	// Live first, then the revoked one.
	toks := aw.list(t, "alice")
	if fmt.Sprint(ids(toks)) != fmt.Sprint([]int{a2, a1}) || toks[0]["revoked_at_ms"] != nil || toks[1]["revoked_at_ms"] == nil {
		t.Fatalf("list after revoke = %v", toks)
	}
}

// 20 live agent tokens at most; a revoked one frees a slot.
func TestAgentTokens_Limit(t *testing.T) {
	aw := newAgentTokenWorld(t)
	var first int
	for i := 0; i < 20; i++ {
		id := tokenID(t, aw.create(t, "dave", map[string]any{"name": fmt.Sprintf("t%d", i)}))
		if i == 0 {
			first = id
		}
	}
	code, out := aw.ra.do(t, "dave", "POST", "/api/agent-tokens", map[string]any{"name": "t20"})
	wantRESTCode(t, "21st token", code, out, 409, domain.RemoteCodeTokenLimit)
	aw.ra.want(t, 200, "dave", "DELETE", fmt.Sprintf("/api/agent-tokens/%d", first), nil)
	aw.create(t, "dave", map[string]any{"name": "t20"})
}

// Revoking ends the token's live remote sessions with token_revoked, audits
// each as remote.disable and tells the relay (OnRemoteEnded); other sessions
// are untouched. DELETE /api/tokens/:id does the same for an agent token.
func TestAgentTokens_RevokeEndsSessions(t *testing.T) {
	aw := newAgentTokenWorld(t)
	ctx := context.Background()
	enableOrg(t, aw.w.s.repo, aw.w.org.ID, true)
	alice := principalOf(t, aw.w.alice, "")

	db, err := pgx.Connect(ctx, testDSN(t))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close(ctx)
	session := func(tokenID int) *domain.RemoteSession {
		t.Helper()
		pub, fp := remoteKey(t)
		sess, err := aw.svc.EnableRemoteSession(ctx, alice,
			service.RemoteRegistration{ProjectID: aw.w.s.projectID, HarnessID: fp, HarnessPub: pub, Host: "container", Node: "relay-a"})
		if err != nil {
			t.Fatal(err)
		}
		if tokenID != 0 {
			if _, err := db.Exec(ctx, `UPDATE remote_sessions SET agent_token_id = $1 WHERE id = $2`, tokenID, sess.ID); err != nil {
				t.Fatal(err)
			}
		}
		return sess
	}
	tok := tokenID(t, aw.create(t, "alice", map[string]any{"name": "homelab"}))
	other := tokenID(t, aw.create(t, "alice", map[string]any{"name": "other"}))
	s1, s2 := session(tok), session(tok)
	keep, oauth := session(other), session(0)

	if l := aw.list(t, "alice"); l[1]["live_sessions"] != float64(2) || l[0]["live_sessions"] != float64(1) {
		t.Fatalf("live_sessions before revoke: %v", l)
	}
	got := aw.ra.want(t, 200, "alice", "DELETE", fmt.Sprintf("/api/agent-tokens/%d", tok), nil)
	if got["sessions_ended"] != float64(2) {
		t.Fatalf("revoke = %v, want sessions_ended 2", got)
	}
	for _, s := range []*domain.RemoteSession{s1, s2} {
		after, err := aw.w.s.repo.GetRemoteSession(ctx, s.ID)
		if err != nil || after.Active() || after.EndReason == nil || *after.EndReason != domain.RemoteEndTokenRevoked {
			t.Fatalf("session %s after revoke: %+v %v", s.ID, after, err)
		}
		if d := remoteAudit(t, aw.w.s.repo, aw.w.org.ID, domain.AuditRemoteDisable, s.ID); len(d) != 1 ||
			d[0].Details["reason"] != domain.RemoteEndTokenRevoked {
			t.Fatalf("remote.disable for %s: %+v", s.ID, d)
		}
	}
	for _, s := range []*domain.RemoteSession{keep, oauth} {
		if after, err := aw.w.s.repo.GetRemoteSession(ctx, s.ID); err != nil || !after.Active() {
			t.Fatalf("session %s ended by another token's revoke: %+v %v", s.ID, after, err)
		}
	}
	aw.mu.Lock()
	told := map[string]bool{}
	for _, e := range aw.ended {
		told[e.ID] = e.HolderNode != nil && *e.HolderNode == "relay-a"
	}
	aw.mu.Unlock()
	if len(told) != 2 || !told[s1.ID] || !told[s2.ID] {
		t.Fatalf("relay told about %v, want %s and %s on relay-a", told, s1.ID, s2.ID)
	}
	revokes, err := aw.w.s.repo.ListAudit(ctx, domain.AuditFilter{ActorUserID: aw.w.alice.User.ID,
		Action: service.AuditAgentTokenRevoke, Limit: 10})
	if err != nil || len(revokes) != 1 || revokes[0].Details["sessions_ended"] != float64(2) {
		t.Fatalf("agent_token.revoke = %+v %v", revokes, err)
	}

	// The generic revoke route ends an agent token's sessions too.
	aw.ra.want(t, 200, "alice", "DELETE", fmt.Sprintf("/api/tokens/%d", other), nil)
	after, err := aw.w.s.repo.GetRemoteSession(ctx, keep.ID)
	if err != nil || after.Active() || *after.EndReason != domain.RemoteEndTokenRevoked {
		t.Fatalf("session after DELETE /api/tokens/%d: %+v %v", other, after, err)
	}
	if after, _ := aw.w.s.repo.GetRemoteSession(ctx, oauth.ID); !after.Active() {
		t.Fatalf("the OAuth session ended: %+v", after)
	}
}

// agent_token.create fails closed: no audit entry, no token (and no secret).
func TestAgentTokens_CreateFailsClosed(t *testing.T) {
	aw := newAgentTokenWorld(t)
	ctx := context.Background()
	db, err := pgx.Connect(ctx, testDSN(t))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close(ctx)
	sfx := fmt.Sprint(time.Now().UnixNano())
	fn, trig := "at_audit_fail_"+sfx, "at_audit_fail_trg_"+sfx
	if _, err := db.Exec(ctx, fmt.Sprintf(`CREATE FUNCTION %s() RETURNS trigger LANGUAGE plpgsql AS $$
		BEGIN
			IF NEW.actor_email = %s AND NEW.action LIKE 'agent_token.%%' THEN
				RAISE EXCEPTION 'audit log unavailable (test)';
			END IF;
			RETURN NEW;
		END $$`, fn, pgQuote(aw.w.alice.Email))); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Exec(ctx, fmt.Sprintf(`CREATE TRIGGER %s BEFORE INSERT ON audit_log FOR EACH ROW EXECUTE FUNCTION %s()`, trig, fn)); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() {
		db2, err := pgx.Connect(context.Background(), testDSN(t))
		if err != nil {
			return
		}
		defer db2.Close(context.Background())
		db2.Exec(context.Background(), fmt.Sprintf(`DROP TRIGGER IF EXISTS %s ON audit_log`, trig)) //nolint:errcheck
		db2.Exec(context.Background(), fmt.Sprintf(`DROP FUNCTION IF EXISTS %s()`, fn))             //nolint:errcheck
	})

	code, out := aw.ra.do(t, "alice", "POST", "/api/agent-tokens", map[string]any{"name": "x"})
	wantRESTCode(t, "create with the audit log down", code, out, 503, domain.RemoteCodeAuditUnavailable)
	if _, has := out["secret"]; has {
		t.Fatalf("a refused create returned a secret: %v", out)
	}
	var n int
	if err := db.QueryRow(ctx, `SELECT count(*) FROM api_tokens WHERE user_id = $1 AND scope = 'agent'`,
		aw.w.alice.User.ID).Scan(&n); err != nil || n != 0 {
		t.Fatalf("agent tokens left after a refused create: %d %v", n, err)
	}
}

package main

// Where an agent token (aat_, remote-control protocol 8.4) is accepted, AMP
// #6264: on the MCP listener as its owner, on amp-relay's register and
// refresh (through relay_agent_token_principal only), never on REST (403
// token.scope_denied before any handler) or the relay's browser leg (403
// not_ui_channel). A revoked or expired token fails at once, and a row is
// only ever usable under its own prefix's rules.
//
//	go test ./cmd/server -run 'TestAgentTokenAuth_' -count=1 -v   (needs TEST_DATABASE_URL)

import (
	"context"
	"fmt"
	"net/http"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/simstech/amp-api/internal/authz"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/repository"
	"github.com/simstech/amp-api/internal/service"
)

// mintAgentToken stores a new agent token of userID, as POST /api/agent-tokens
// does, and returns the secret with its row.
func mintAgentToken(t *testing.T, repo *repository.Repo, userID int, name string) (string, *domain.APIToken) {
	t.Helper()
	secret, hash, prefix, err := service.NewAgentToken()
	if err != nil {
		t.Fatal(err)
	}
	tok, err := repo.CreateAgentToken(context.Background(), userID, name, hash, prefix, nil)
	if err != nil {
		t.Fatal(err)
	}
	return secret, tok
}

// expireToken makes a token expired a minute ago.
func expireToken(t *testing.T, id int) {
	t.Helper()
	ctx := context.Background()
	db, err := pgx.Connect(ctx, testDSN(t))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close(ctx)
	if _, err := db.Exec(ctx, `UPDATE api_tokens SET expires_at = $2 WHERE id = $1`, id, time.Now().Add(-time.Minute)); err != nil {
		t.Fatal(err)
	}
}

// mcpStatus is the HTTP status of one tools/call on the MCP listener.
func mcpStatus(t *testing.T, url, token string) int {
	t.Helper()
	h := modernHeaders("tools/call", "amp_whoami")
	h["Authorization"] = "Bearer " + token
	return post(t, url, h, modernToolCall(1, "amp_whoami", map[string]any{})).status
}

// MCP: a live agent token is its owner; its use is noted; the amp_ and aat_
// rules never cross; revoked and expired tokens are refused at once.
func TestAgentTokenAuth_MCP(t *testing.T) {
	w := newRBACWorld(t)
	ctx := context.Background()
	url := tokenMCPServer(t, w)
	alice := w.alice.User.ID
	secret, tok := mintAgentToken(t, w.s.repo, alice, "homelab container")

	out, isErr := tokenToolCall(t, url, secret, "amp_whoami", map[string]any{})
	if isErr || !strings.Contains(fmt.Sprint(out), w.alice.User.Email) {
		t.Fatalf("amp_whoami with an agent token: %v", out)
	}
	got, err := w.s.repo.GetAgentToken(ctx, alice, tok.ID)
	if err != nil || got.LastUsedAt == nil {
		t.Fatalf("last_used_at after use: %+v %v", got, err)
	}

	// The prefix and the row's scope must agree (8.4.3): an agent token's row
	// isn't an amp_ token, and an amp_ token's row isn't an agent token.
	if st := mcpStatus(t, url, "amp_"+strings.TrimPrefix(secret, "aat_")); st != http.StatusUnauthorized {
		t.Fatalf("agent token row under amp_: %d, want 401", st)
	}
	ampTok := mintToken(t, newRestAs(t, w), "alice", "me")
	if st := mcpStatus(t, url, ampTok); st != http.StatusOK {
		t.Fatalf("amp_ token on MCP (control): %d", st)
	}
	if st := mcpStatus(t, url, "aat_"+strings.TrimPrefix(ampTok, "amp_")); st != http.StatusUnauthorized {
		t.Fatalf("amp_ token row under aat_: %d, want 401", st)
	}

	// Revoked: refused on the very next call.
	if _, err := w.s.repo.RevokeAgentToken(ctx, alice, tok.ID); err != nil {
		t.Fatal(err)
	}
	if st := mcpStatus(t, url, secret); st != http.StatusUnauthorized {
		t.Fatalf("revoked agent token: %d, want 401", st)
	}

	// Expired: refused.
	expired, etok := mintAgentToken(t, w.s.repo, alice, "expired")
	if st := mcpStatus(t, url, expired); st != http.StatusOK {
		t.Fatalf("fresh agent token: %d", st)
	}
	expireToken(t, etok.ID)
	if st := mcpStatus(t, url, expired); st != http.StatusUnauthorized {
		t.Fatalf("expired agent token: %d, want 401", st)
	}
}

// REST: every /api route refuses an agent token before its handler; the
// generic mint refuses scope agent with the spec's message, and an agent
// token can't mint API tokens through the service either.
func TestAgentTokenAuth_RESTRefused(t *testing.T) {
	w := newRBACWorld(t)
	srv := bearerServer(t, w)
	secret, _ := mintAgentToken(t, w.s.repo, w.alice.User.ID, "homelab container")

	for _, r := range []struct{ method, path string }{
		{"GET", "/api/projects"},
		{"GET", "/api/me"},
		{"GET", "/api/agent-tokens"},
		{"POST", "/api/agent-tokens"},
		{"POST", "/api/users/me/tokens"},
		{"GET", fmt.Sprintf("/api/projects/%d/tasks", w.s.projectID)},
	} {
		st, out := bearerDo(t, srv, secret, r.method, r.path, map[string]any{"name": "x"})
		if st != http.StatusForbidden || out["code"] != authz.CodeTokenScopeDenied {
			t.Fatalf("%s %s with an agent token: %d %v, want 403 %s", r.method, r.path, st, out, authz.CodeTokenScopeDenied)
		}
	}
	// Control: alice's amp_ token reaches the same route.
	ra := newRestAs(t, w)
	ampTok := mintToken(t, ra, "alice", "me")
	if st, out := bearerDo(t, srv, ampTok, "GET", "/api/projects", nil); st != http.StatusOK {
		t.Fatalf("amp_ token on REST: %d %v", st, out)
	}

	// The generic mint, in the web UI: 400 with the spec's sentence (8.4.5).
	st, out := ra.do(t, "alice", "POST", "/api/users/me/tokens", map[string]any{"name": "x", "scope": "agent"})
	if msg, _ := out["error"].(string); st != http.StatusBadRequest || !strings.Contains(msg, "make agent tokens in Settings → Remote control") {
		t.Fatalf("POST /api/users/me/tokens scope agent: %d %v", st, out)
	}

	// An agent token's principal can't mint (MCP or any other surface).
	svc := service.New(w.s.repo, w.s.reg, nil)
	p := authz.Principal{UserID: w.alice.User.ID, Email: w.alice.User.Email, ViaToken: true, Scope: domain.TokenScopeAgent}
	_, err := svc.CreateScopedToken(context.Background(), p, w.alice.User.ID, "escalate", 30, service.TokenScopeRequest{})
	if authz.StatusOf(err, 0) != http.StatusForbidden || authz.CodeOf(err) != authz.CodeTokenScopeDenied {
		t.Fatalf("minting with an agent token: %v", err)
	}
}

// The relay: register and refresh take an agent token through
// relay_agent_token_principal (the relay's role can't read api_tokens), the
// session records the credential of its latest register or refresh, the list
// says which (auth), remote.enable records it, and the browser leg, a revoked
// token and an expired one are refused.
func TestAgentTokenAuth_Relay(t *testing.T) {
	e := newRelayEnv(t, nil)
	ctx := context.Background()
	repo := e.w.s.repo
	alice := e.w.alice.User.ID
	secret, tok := mintAgentToken(t, repo, alice, "homelab container")

	k := newRCKey(t)
	reg := e.registration(k)
	reg["mode"] = "daemon"
	st, body, _ := e.do(t, "POST", "/relay/v1/sessions", reg, bearer(secret))
	wantStatus(t, "register with an agent token", st, body, 201, "")
	id := body["session_id"].(string)

	sessionAuth := func(what string, want string, wantTok *int) {
		t.Helper()
		sess, err := repo.GetRemoteSession(ctx, id)
		if err != nil {
			t.Fatal(err)
		}
		if (wantTok == nil) != (sess.AgentTokenID == nil) || (wantTok != nil && *wantTok != *sess.AgentTokenID) {
			t.Fatalf("%s: agent_token_id = %v, want %v", what, sess.AgentTokenID, wantTok)
		}
		st, body, _ := e.do(t, "GET", "/api/sessions", nil, as("alice"))
		wantStatus(t, "list", st, body, 200, "")
		for _, s := range body["sessions"].([]any) {
			if row := s.(map[string]any); row["session_id"] == id {
				if row["auth"] != want {
					t.Fatalf("%s: list auth = %v, want %s", what, row["auth"], want)
				}
				return
			}
		}
		t.Fatalf("%s: session %s not listed: %v", what, id, body)
	}
	sessionAuth("after register", domain.RemoteAuthAgentToken, &tok.ID)

	// The relay's function noted the use.
	if got, err := repo.GetAgentToken(ctx, alice, tok.ID); err != nil || got.LastUsedAt == nil {
		t.Fatalf("last_used_at after register: %+v %v", got, err)
	}
	// remote.enable says it registered with an agent token (12.4).
	en := remoteAudit(t, repo, e.w.org.ID, domain.AuditRemoteEnable, id)
	if len(en) != 1 || en[0].Details["auth"] != domain.RemoteAuthAgentToken || fmt.Sprint(en[0].Details["token_id"]) != fmt.Sprint(tok.ID) ||
		en[0].AuthMethod != "agent_token" || en[0].TokenID == nil || *en[0].TokenID != int64(tok.ID) || !en[0].ViaToken {
		t.Fatalf("remote.enable: %+v", en)
	}

	// Refresh with OAuth: the session now says oauth.
	st, body, _ = e.do(t, "POST", "/relay/v1/sessions/"+id+"/token", e.tokenProof(t, k, id), as("alice"))
	wantStatus(t, "refresh with OAuth", st, body, 200, "")
	sessionAuth("after an OAuth refresh", domain.RemoteAuthOAuth, nil)

	// Refresh with another of alice's agent tokens: a container given a new
	// token keeps its session, and the session records the new one.
	secret2, tok2 := mintAgentToken(t, repo, alice, "new container token")
	st, body, _ = e.do(t, "POST", "/relay/v1/sessions/"+id+"/token", e.tokenProof(t, k, id), bearer(secret2))
	wantStatus(t, "refresh with another agent token", st, body, 200, "")
	sessionAuth("after an agent-token refresh", domain.RemoteAuthAgentToken, &tok2.ID)

	// Someone else's agent token: the same 404 as any other caller.
	bobSecret, _ := mintAgentToken(t, repo, e.w.bob.User.ID, "bob's")
	st, body, _ = e.do(t, "POST", "/relay/v1/sessions/"+id+"/token", e.tokenProof(t, k, id), bearer(bobSecret))
	wantStatus(t, "bob's token on alice's session", st, body, 404, "not_found")

	// The browser leg never takes a token.
	st, body, _ = e.do(t, "GET", "/api/sessions", nil, bearer(secret))
	wantStatus(t, "browser leg with an agent token", st, body, 403, "not_ui_channel")

	// Revoked: refused at once, on refresh and on register.
	if _, err := repo.RevokeAgentToken(ctx, alice, tok2.ID); err != nil {
		t.Fatal(err)
	}
	st, body, _ = e.do(t, "POST", "/relay/v1/sessions/"+id+"/token", e.tokenProof(t, k, id), bearer(secret2))
	wantStatus(t, "refresh with a revoked agent token", st, body, 401, "unauthenticated")
	st, body, _ = e.do(t, "POST", "/relay/v1/sessions", e.registration(newRCKey(t)), bearer(secret2))
	wantStatus(t, "register with a revoked agent token", st, body, 401, "unauthenticated")

	// Expired: refused.
	expired, etok := mintAgentToken(t, repo, alice, "expired")
	expireToken(t, etok.ID)
	st, body, _ = e.do(t, "POST", "/relay/v1/sessions", e.registration(newRCKey(t)), bearer(expired))
	wantStatus(t, "register with an expired agent token", st, body, 401, "unauthenticated")

	// An unknown aat_ token is the same 401.
	st, body, _ = e.do(t, "POST", "/relay/v1/sessions", e.registration(newRCKey(t)), bearer("aat_"+strings.Repeat("A", 43)))
	wantStatus(t, "unknown agent token", st, body, 401, "unauthenticated")
}

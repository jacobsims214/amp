package repository

// Agent tokens (protocol 8.4, AMP #6257, migration 066): create/list/get/
// revoke scoped to the owner, the 20-live limit, the schema's scope CHECK,
// relay_agent_token_principal, and the relay role's grants on the new
// objects. Run against a disposable Postgres:
//
//	TEST_DATABASE_URL=postgres://amp:amp@127.0.0.1:PORT/amp_test?sslmode=disable \
//	  go test ./internal/repository -run 'TestAgentToken|TestRemoteHarness|TestDeviceRequest|TestRelayAgentToken' -count=1 -v

import (
	"context"
	"crypto/rand"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"net/url"
	"os"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgconn"
	"github.com/simstech/amp-api/internal/domain"
)

func rcRandHex(n int) string {
	b := make([]byte, n)
	_, _ = rand.Read(b)
	return hex.EncodeToString(b)
}

// rcUser inserts a user of kind with a unique subject and email.
func rcUser(t *testing.T, r *Repo, kind string) int {
	t.Helper()
	s := rcRandHex(6)
	var id int
	if err := r.db.QueryRow(context.Background(), `INSERT INTO users (subject, email, kind)
		VALUES ($1, $2, $3) RETURNING id`, "rc-"+s, "rc-"+s+"@rc.test", kind).Scan(&id); err != nil {
		t.Fatalf("insert user: %v", err)
	}
	return id
}

// rcProject inserts an org and a project in it.
func rcProject(t *testing.T, r *Repo) (int, string) {
	t.Helper()
	ctx := context.Background()
	s := rcRandHex(4)
	var org, id int
	if err := r.db.QueryRow(ctx, `INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id`, "rc-org-"+s).Scan(&org); err != nil {
		t.Fatalf("insert org: %v", err)
	}
	name := "RC " + s
	if err := r.db.QueryRow(ctx, `INSERT INTO projects (name, code, org_id) VALUES ($1, $2, $3) RETURNING id`,
		name, "RC"+s, org).Scan(&id); err != nil {
		t.Fatalf("insert project: %v", err)
	}
	return id, name
}

// rcSession inserts a live remote session of owner on project.
func rcSession(t *testing.T, r *Repo, owner, project int, harnessID string, tokenID *int) string {
	t.Helper()
	id := "rs_" + rcRandHex(11)
	if _, err := r.CreateRemoteSession(context.Background(), domain.RemoteSession{ID: id, OwnerUserID: owner,
		ProjectID: project, HarnessID: harnessID, HarnessPub: "pub"}); err != nil {
		t.Fatal(err)
	}
	if tokenID != nil {
		if _, err := r.db.Exec(context.Background(), `UPDATE remote_sessions SET agent_token_id = $2 WHERE id = $1`,
			id, *tokenID); err != nil {
			t.Fatal(err)
		}
	}
	return id
}

// rcSecret returns a fresh aat_ secret and its stored hash and prefix.
func rcSecret() (secret, hash, prefix string) {
	b := make([]byte, 24)
	_, _ = rand.Read(b)
	secret = "aat_" + hex.EncodeToString(b)
	sum := sha256.Sum256([]byte(secret))
	return secret, hex.EncodeToString(sum[:]), secret[:10]
}

func rcAgentToken(t *testing.T, r *Repo, user int, name string, expiresAt *time.Time) (*domain.APIToken, string) {
	t.Helper()
	_, hash, prefix := rcSecret()
	tok, err := r.CreateAgentToken(context.Background(), user, name, hash, prefix, expiresAt)
	if err != nil {
		t.Fatalf("create agent token: %v", err)
	}
	return tok, hash
}

func TestAgentToken_CreateGetList(t *testing.T) {
	r := kbTestRepo(t)
	ctx := context.Background()
	owner := rcUser(t, r, domain.UserKindHuman)
	other := rcUser(t, r, domain.UserKindHuman)
	project, _ := rcProject(t, r)

	exp := AgentTokenExpiry(time.Now(), AgentTokenDefaultDays)
	tok, _ := rcAgentToken(t, r, owner, "homelab container", exp)
	if tok.Scope != domain.TokenScopeAgent || tok.ScopeTeamID != nil || tok.UserID != owner ||
		tok.CreatedBy == nil || *tok.CreatedBy != owner || tok.ExpiresAt == nil {
		t.Fatalf("created token = %+v", tok)
	}
	if d := time.Until(*tok.ExpiresAt); d < 89*24*time.Hour || d > 91*24*time.Hour {
		t.Fatalf("default expiry %v, want ~90 days", d)
	}
	if AgentTokenExpiry(time.Now(), 0) != nil {
		t.Fatal("0 days must mean never")
	}
	never, _ := rcAgentToken(t, r, owner, "never", nil)

	// Get: the owner's agent token only.
	if got, err := r.GetAgentToken(ctx, owner, tok.ID); err != nil || got.Name != "homelab container" {
		t.Fatalf("get own: %+v, %v", got, err)
	}
	if _, err := r.GetAgentToken(ctx, other, tok.ID); !errors.Is(err, ErrNotFound) {
		t.Fatalf("get another's: %v, want ErrNotFound", err)
	}
	full, err := r.CreateAPIToken(ctx, owner, "full", rcRandHex(32), "amp_xxxxxx", &owner, nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := r.GetAgentToken(ctx, owner, full.ID); !errors.Is(err, ErrNotFound) {
		t.Fatalf("get a non-agent token: %v, want ErrNotFound", err)
	}

	// A revoked one (still listed, after the live ones), an old revoked one
	// and an old expired one (not listed: older than 30 days).
	revoked, _ := rcAgentToken(t, r, owner, "revoked", nil)
	if _, err := r.RevokeAgentToken(ctx, owner, revoked.ID); err != nil {
		t.Fatal(err)
	}
	oldRevoked, _ := rcAgentToken(t, r, owner, "old revoked", nil)
	oldExpired, _ := rcAgentToken(t, r, owner, "old expired", nil)
	if _, err := r.db.Exec(ctx, `UPDATE api_tokens SET revoked_at = NOW() - interval '31 days' WHERE id = $1`, oldRevoked.ID); err != nil {
		t.Fatal(err)
	}
	if _, err := r.db.Exec(ctx, `UPDATE api_tokens SET expires_at = NOW() - interval '31 days' WHERE id = $1`, oldExpired.ID); err != nil {
		t.Fatal(err)
	}

	// Sessions and a harness published with tok.
	rcSession(t, r, owner, project, "h-list", &tok.ID)
	ended := rcSession(t, r, owner, project, "h-list", &tok.ID)
	if _, err := r.EndRemoteSession(ctx, ended, "disconnected"); err != nil {
		t.Fatal(err)
	}
	if _, err := r.UpsertRemoteHarness(ctx, RemoteHarness{HarnessID: "h-list-" + rcRandHex(4), UserID: owner,
		HarnessPub: "pub", Host: "amp-agent-1", Label: "homelab", Mode: "daemon", AgentTokenID: &tok.ID}); err != nil {
		t.Fatal(err)
	}

	list, err := r.ListAgentTokens(ctx, owner)
	if err != nil {
		t.Fatal(err)
	}
	var names []string
	for _, a := range list {
		names = append(names, a.Name)
		if a.Scope != domain.TokenScopeAgent {
			t.Fatalf("listed a %s token", a.Scope)
		}
	}
	want := []string{never.Name, tok.Name, revoked.Name}
	if fmt.Sprint(names) != fmt.Sprint(want) {
		t.Fatalf("list = %v, want %v (live newest first, then revoked; no old or non-agent tokens)", names, want)
	}
	if list[1].LiveSessions != 1 || len(list[1].Harnesses) != 1 || list[1].Harnesses[0].Host != "amp-agent-1" {
		t.Fatalf("homelab row = %+v", list[1])
	}
	if list[0].LiveSessions != 0 || len(list[0].Harnesses) != 0 || !list[0].Live(time.Now()) || list[2].Live(time.Now()) {
		t.Fatalf("rows = %+v", list)
	}
	if l, err := r.ListAgentTokens(ctx, other); err != nil || len(l) != 0 {
		t.Fatalf("another user's list = %v, %v", l, err)
	}
}

func TestAgentToken_LiveLimit(t *testing.T) {
	r := kbTestRepo(t)
	ctx := context.Background()
	owner := rcUser(t, r, domain.UserKindHuman)
	var first *domain.APIToken
	for i := 0; i < AgentTokenLiveLimit; i++ {
		tok, _ := rcAgentToken(t, r, owner, fmt.Sprintf("t%d", i), nil)
		if first == nil {
			first = tok
		}
	}
	_, hash, prefix := rcSecret()
	if _, err := r.CreateAgentToken(ctx, owner, "one too many", hash, prefix, nil); !errors.Is(err, ErrAgentTokenLimit) {
		t.Fatalf("21st live token: %v, want ErrAgentTokenLimit", err)
	}
	// A revoked token frees its slot.
	if _, err := r.RevokeAgentToken(ctx, owner, first.ID); err != nil {
		t.Fatal(err)
	}
	if _, err := r.CreateAgentToken(ctx, owner, "after revoke", hash, prefix, nil); err != nil {
		t.Fatalf("after a revoke: %v", err)
	}
}

func TestAgentToken_Revoke(t *testing.T) {
	r := kbTestRepo(t)
	ctx := context.Background()
	owner := rcUser(t, r, domain.UserKindHuman)
	other := rcUser(t, r, domain.UserKindHuman)
	project, _ := rcProject(t, r)
	tok, _ := rcAgentToken(t, r, owner, "c", nil)
	live := rcSession(t, r, owner, project, "h-rev", &tok.ID)
	unrelated := rcSession(t, r, owner, project, "h-rev", nil)

	if _, err := r.RevokeAgentToken(ctx, other, tok.ID); !errors.Is(err, ErrNotFound) {
		t.Fatalf("revoke another's: %v, want ErrNotFound", err)
	}
	if got, _ := r.GetAgentToken(ctx, owner, tok.ID); got.RevokedAt != nil {
		t.Fatal("another user's revoke revoked it")
	}
	newly, err := r.RevokeAgentToken(ctx, owner, tok.ID)
	if err != nil || !newly {
		t.Fatalf("first revoke = %v, %v", newly, err)
	}
	got, _ := r.GetAgentToken(ctx, owner, tok.ID)
	if got.RevokedAt == nil {
		t.Fatal("not revoked")
	}
	if again, err := r.RevokeAgentToken(ctx, owner, tok.ID); err != nil || again {
		t.Fatalf("second revoke = %v, %v; want false, nil", again, err)
	}
	if again, _ := r.GetAgentToken(ctx, owner, tok.ID); !again.RevokedAt.Equal(*got.RevokedAt) {
		t.Fatal("a second revoke moved revoked_at")
	}
	endedSessions, err := r.EndAgentTokenRemoteSessions(ctx, tok.ID, "token_revoked")
	if err != nil || len(endedSessions) != 1 || endedSessions[0].ID != live {
		t.Fatalf("ended = %+v, %v; want only %s", endedSessions, err, live)
	}
	if s, _ := r.GetRemoteSession(ctx, unrelated); s.State != "active" {
		t.Fatal("a session without the token was ended")
	}
}

// The schema's CHECK: 'agent' is storable, never with a team, and other
// values still aren't.
func TestAgentToken_ScopeCheck(t *testing.T) {
	r := kbTestRepo(t)
	ctx := context.Background()
	owner := rcUser(t, r, domain.UserKindHuman)
	var team int
	var org int
	if err := r.db.QueryRow(ctx, `INSERT INTO orgs (name, slug) VALUES ($1, $1) RETURNING id`, "rc-chk-"+rcRandHex(4)).Scan(&org); err != nil {
		t.Fatal(err)
	}
	if err := r.db.QueryRow(ctx, `INSERT INTO teams (org_id, name) VALUES ($1, 'x') RETURNING id`, org).Scan(&team); err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct {
		scope string
		team  *int
		ok    bool
	}{
		{"agent", nil, true}, {"agent", &team, false}, {"bogus", nil, false}, {"submit", &team, true}, {"full", nil, true},
	} {
		_, err := r.db.Exec(ctx, `INSERT INTO api_tokens (user_id, name, token_hash, prefix, scope, scope_team_id)
			VALUES ($1, 'x', $2, 'x', $3, $4)`, owner, rcRandHex(32), c.scope, c.team)
		if (err == nil) != c.ok {
			t.Errorf("scope %s team %v: err %v, want ok=%v", c.scope, c.team, err, c.ok)
		}
	}
}

func TestRelayAgentTokenPrincipal(t *testing.T) {
	r := kbTestRepo(t)
	ctx := context.Background()
	person := rcUser(t, r, domain.UserKindHuman)
	agentAcct := rcUser(t, r, domain.UserKindAgent)
	customer := rcUser(t, r, domain.UserKindCustomer)

	principal := func(hash string) (int, int, bool) {
		t.Helper()
		var u, tok int
		err := r.db.QueryRow(ctx, `SELECT user_id, token_id FROM relay_agent_token_principal($1)`, hash).Scan(&u, &tok)
		if errors.Is(err, pgx.ErrNoRows) {
			return 0, 0, false
		}
		if err != nil {
			t.Fatal(err)
		}
		return u, tok, true
	}

	tok, hash := rcAgentToken(t, r, person, "ok", nil)
	if u, id, ok := principal(hash); !ok || u != person || id != tok.ID {
		t.Fatalf("live token = %d, %d, %v", u, id, ok)
	}
	// last_used_at is set, and at most once a minute.
	got, _ := r.GetAgentToken(ctx, person, tok.ID)
	if got.LastUsedAt == nil {
		t.Fatal("last_used_at not set")
	}
	principal(hash)
	again, _ := r.GetAgentToken(ctx, person, tok.ID)
	if !again.LastUsedAt.Equal(*got.LastUsedAt) {
		t.Fatal("last_used_at moved within a minute")
	}

	// No row: unknown, revoked, expired, a full token, a disabled owner, an
	// agent account, a customer.
	if _, _, ok := principal(rcRandHex(32)); ok {
		t.Error("unknown hash returned a row")
	}
	rev, revHash := rcAgentToken(t, r, person, "rev", nil)
	_, _ = r.RevokeAgentToken(ctx, person, rev.ID)
	if _, _, ok := principal(revHash); ok {
		t.Error("revoked token returned a row")
	}
	past := time.Now().Add(-time.Minute)
	_, expHash := rcAgentToken(t, r, person, "exp", &past)
	if _, _, ok := principal(expHash); ok {
		t.Error("expired token returned a row")
	}
	fullHash := rcRandHex(32)
	if _, err := r.CreateAPIToken(ctx, person, "full", fullHash, "amp_x", &person, nil); err != nil {
		t.Fatal(err)
	}
	if _, _, ok := principal(fullHash); ok {
		t.Error("a full-scope token returned a row")
	}
	for _, u := range []int{agentAcct, customer} {
		_, h := rcAgentToken(t, r, u, "x", nil)
		if _, _, ok := principal(h); ok {
			t.Errorf("user %d (not a person) returned a row", u)
		}
	}
	disabled := rcUser(t, r, domain.UserKindHuman)
	_, dh := rcAgentToken(t, r, disabled, "x", nil)
	if _, err := r.db.Exec(ctx, `UPDATE users SET disabled_at = NOW() WHERE id = $1`, disabled); err != nil {
		t.Fatal(err)
	}
	if _, _, ok := principal(dh); ok {
		t.Error("a disabled owner's token returned a row")
	}
}

// The relay's role: EXECUTE on relay_agent_token_principal, nothing on the
// new tables (8.4.3, 8.5.4), and the function isn't executable by PUBLIC.
func TestRelayAgentToken_RoleGrants(t *testing.T) {
	r := kbTestRepo(t)
	ctx := context.Background()
	const role = "amp_relay_t6257"
	pw := rcRandHex(16)
	if _, err := r.db.Exec(ctx, fmt.Sprintf(`DO $$ BEGIN
		IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '%[1]s') THEN CREATE ROLE %[1]s LOGIN; END IF;
	END $$`, role)); err != nil {
		t.Skipf("can't create a role (needs CREATEROLE): %v", err)
	}
	if _, err := r.db.Exec(ctx, fmt.Sprintf(`ALTER ROLE %s LOGIN NOSUPERUSER PASSWORD '%s'`, role, pw)); err != nil {
		t.Fatal(err)
	}
	if err := r.GrantRelayRole(ctx, role); err != nil {
		t.Fatal(err)
	}
	u, err := url.Parse(os.Getenv("TEST_DATABASE_URL"))
	if err != nil {
		t.Fatal(err)
	}
	u.User = url.UserPassword(role, pw)
	conn, err := pgx.Connect(ctx, u.String())
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close(ctx)

	person := rcUser(t, r, domain.UserKindHuman)
	tok, hash := rcAgentToken(t, r, person, "relay", nil)
	var gotUser, gotTok int
	if err := conn.QueryRow(ctx, `SELECT user_id, token_id FROM relay_agent_token_principal($1)`, hash).Scan(&gotUser, &gotTok); err != nil ||
		gotUser != person || gotTok != tok.ID {
		t.Fatalf("relay call = %d, %d, %v", gotUser, gotTok, err)
	}
	// The relay records the token on its session (FK to api_tokens it can't read).
	project, _ := rcProject(t, r)
	sid := rcSession(t, r, person, project, "h-relay", nil)
	if _, err := conn.Exec(ctx, `UPDATE remote_sessions SET agent_token_id = $2, mode = 'daemon', label = 'x',
		proven_at = NOW() WHERE id = $1`, sid, tok.ID); err != nil {
		t.Fatalf("relay writes the new remote_sessions columns: %v", err)
	}
	for _, q := range []string{
		`SELECT 1 FROM remote_harnesses LIMIT 1`,
		`SELECT 1 FROM remote_device_requests LIMIT 1`,
		`SELECT 1 FROM remote_harness_nonces LIMIT 1`,
		`INSERT INTO remote_harness_nonces (harness_id, nonce, expires_at) VALUES ('h', 'n', NOW())`,
		`SELECT token_hash FROM api_tokens LIMIT 1`,
	} {
		_, err := conn.Exec(ctx, q)
		var pe *pgconn.PgError
		if !errors.As(err, &pe) || pe.Code != "42501" {
			t.Errorf("%s: want permission denied, got %v", q, err)
		}
	}
	var public bool
	if err := r.db.QueryRow(ctx, `SELECT has_function_privilege('public', 'relay_agent_token_principal(text)', 'EXECUTE')`).Scan(&public); err != nil || public {
		t.Fatalf("PUBLIC can execute relay_agent_token_principal (%v)", err)
	}
	var definer bool
	if err := r.db.QueryRow(ctx, `SELECT prosecdef FROM pg_proc WHERE proname = 'relay_agent_token_principal'`).Scan(&definer); err != nil || !definer {
		t.Fatalf("relay_agent_token_principal is not SECURITY DEFINER (%v)", err)
	}
}

// Migration 066 is idempotent (13.1: additive; re-running changes nothing),
// and its proven_at backfill runs only when the column is added.
func TestAgentToken_MigrationRerun(t *testing.T) {
	r := kbTestRepo(t)
	ctx := context.Background()
	person := rcUser(t, r, domain.UserKindHuman)
	project, _ := rcProject(t, r)
	sid := rcSession(t, r, person, project, "h-mig", nil)
	b, err := os.ReadFile("../../cmd/server/migrations/066_agent_tokens_device_requests.sql")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := r.db.Exec(ctx, string(b)); err != nil {
		t.Fatalf("re-run: %v", err)
	}
	var proven *time.Time
	if err := r.db.QueryRow(ctx, `SELECT proven_at FROM remote_sessions WHERE id = $1`, sid).Scan(&proven); err != nil || proven != nil {
		t.Fatalf("a re-run proved a new session: %v, %v", proven, err)
	}
}

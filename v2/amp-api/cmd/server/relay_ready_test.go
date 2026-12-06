package main

// amp-relay's /ready follows the database schema (protocol 13.1, AMP #6312):
// below relay.SchemaVersion (an amp-api rollback under a newer relay, or a
// relay rolled out before amp-api migrated) it answers 503, so Kubernetes
// sends it no traffic; with the migration applied it answers 200. These run
// the real relayserver /ready, the real SchemaGate and the real
// repository.MigrationApplied against Postgres (TEST_DATABASE_URL).
//
//	go test ./cmd/server -run 'TestRelayReady_' -count=1 -v

import (
	"context"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"

	"github.com/simstech/amp-api/internal/relay"
	"github.com/simstech/amp-api/internal/relayserver"
	"github.com/simstech/amp-api/internal/repository"
	"github.com/simstech/amp-api/internal/service"
)

// readyStatus serves /ready from a relayserver whose readiness is gate.
func readyStatus(t *testing.T, repo *repository.Repo, gate *relay.SchemaGate) (int, string) {
	t.Helper()
	rs := relayserver.New(service.New(repo, nil, nil), relayserver.Options{Ready: gate.Check})
	srv := httptest.NewServer(rs.Handler())
	defer srv.Close()
	resp, err := http.Get(srv.URL + "/ready")
	if err != nil {
		t.Fatal(err)
	}
	defer resp.Body.Close()
	body, _ := io.ReadAll(resp.Body)
	return resp.StatusCode, string(body)
}

// olderSchemaRepo is a Repo whose schema_migrations stops before
// relay.SchemaVersion: a schema of its own (search_path) holding just that
// table with 066 and 067, as after a rollback. add records more versions.
func olderSchemaRepo(t *testing.T) (repo *repository.Repo, add func(version string)) {
	t.Helper()
	ctx := context.Background()
	schema := fmt.Sprintf("relay_ready_%d", time.Now().UnixNano())
	admin, err := pgx.Connect(ctx, testDSN(t))
	if err != nil {
		t.Skipf("no test database: %v", err)
	}
	t.Cleanup(func() {
		_, _ = admin.Exec(context.Background(), "DROP SCHEMA IF EXISTS "+schema+" CASCADE")
		admin.Close(context.Background())
	})
	if _, err := admin.Exec(ctx, "CREATE SCHEMA "+schema+"; CREATE TABLE "+schema+
		".schema_migrations (version TEXT PRIMARY KEY, applied_at TIMESTAMPTZ NOT NULL DEFAULT now())"); err != nil {
		t.Fatal(err)
	}
	add = func(version string) {
		if _, err := admin.Exec(ctx, "INSERT INTO "+schema+".schema_migrations (version) VALUES ($1)", version); err != nil {
			t.Fatal(err)
		}
	}
	add("066_remote_control_v2")
	add("067_remote_relay_v2")

	u, err := url.Parse(testDSN(t))
	if err != nil {
		t.Fatal(err)
	}
	q := u.Query()
	q.Set("search_path", schema)
	u.RawQuery = q.Encode()
	repo, err = repository.New(ctx, u.String())
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(repo.Close)
	return repo, add
}

// Below the required migration the relay is unready (503, naming it); once
// amp-api applies it, the relay is ready again after the cached answer
// expires.
func TestRelayReady_OlderSchemaThenRequired(t *testing.T) {
	repo, add := olderSchemaRepo(t)
	at := time.Now()
	gate := &relay.SchemaGate{Version: relay.SchemaVersion, Applied: repo.MigrationApplied, Now: func() time.Time { return at }}

	code, body := readyStatus(t, repo, gate)
	if code != http.StatusServiceUnavailable || !strings.Contains(body, relay.SchemaVersion) {
		t.Fatalf("older schema: /ready %d %s, want 503 naming %s", code, body, relay.SchemaVersion)
	}

	add(relay.SchemaVersion)
	at = at.Add(relay.SchemaGateTTL)
	if code, body := readyStatus(t, repo, gate); code != http.StatusOK {
		t.Fatalf("required schema: /ready %d %s, want 200", code, body)
	}
}

// amp-api's own migrations include relay.SchemaVersion: on a database they
// have migrated, the relay is ready. Guards the constant against naming a
// migration that doesn't exist (the relay would never become ready).
func TestRelayReady_MigratedDatabase(t *testing.T) {
	ctx := context.Background()
	repo, err := repository.New(ctx, testDSN(t))
	if err != nil {
		t.Skipf("no test database: %v", err)
	}
	t.Cleanup(repo.Close)
	if err := repo.RunMigrations(ctx, migrations); err != nil {
		t.Fatalf("migrate: %v", err)
	}
	gate := &relay.SchemaGate{Version: relay.SchemaVersion, Applied: repo.MigrationApplied}
	if code, body := readyStatus(t, repo, gate); code != http.StatusOK {
		t.Fatalf("migrated database: /ready %d %s, want 200", code, body)
	}
	// One newer than anything applied: unready, as after a rollback.
	newer := &relay.SchemaGate{Version: "999_not_applied", Applied: repo.MigrationApplied}
	if code, _ := readyStatus(t, repo, newer); code != http.StatusServiceUnavailable {
		t.Fatalf("missing migration: /ready %d, want 503", code)
	}
}

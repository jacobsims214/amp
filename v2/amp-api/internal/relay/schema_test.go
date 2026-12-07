package relay

import (
	"context"
	"errors"
	"strings"
	"testing"
	"time"
)

// fakeSchema is a schema_migrations table: the versions it holds.
type fakeSchema struct {
	applied map[string]bool
	err     error
	calls   int
}

func (f *fakeSchema) Applied(_ context.Context, v string) (bool, error) {
	f.calls++
	return f.applied[v], f.err
}

func TestSchemaGate_OlderSchemaIsUnready(t *testing.T) {
	db := &fakeSchema{applied: map[string]bool{"066_remote_control_v2": true, "067_relay_audit_actions": true}}
	g := &SchemaGate{Version: SchemaVersion, Applied: db.Applied}
	err := g.Check()
	if err == nil || !strings.Contains(err.Error(), SchemaVersion) {
		t.Fatalf("older schema: %v, want unready naming %s", err, SchemaVersion)
	}
}

func TestSchemaGate_RequiredSchemaIsReady(t *testing.T) {
	db := &fakeSchema{applied: map[string]bool{SchemaVersion: true}}
	g := &SchemaGate{Version: SchemaVersion, Applied: db.Applied}
	if err := g.Check(); err != nil {
		t.Fatalf("required schema: %v, want ready", err)
	}
}

func TestSchemaGate_QueryErrorIsUnready(t *testing.T) {
	db := &fakeSchema{err: errors.New("connection refused")}
	g := &SchemaGate{Version: SchemaVersion, Applied: db.Applied}
	if err := g.Check(); err == nil || !strings.Contains(err.Error(), "connection refused") {
		t.Fatalf("query error: %v, want unready", err)
	}
}

// A rollback after startup takes the replica out of service once the cached
// result expires, and putting the migration back brings it in again; within
// TTL probes reuse one answer.
func TestSchemaGate_CachesThenFollowsTheSchema(t *testing.T) {
	at := time.Unix(1_800_000_000, 0)
	db := &fakeSchema{applied: map[string]bool{SchemaVersion: true}}
	g := &SchemaGate{Version: SchemaVersion, Applied: db.Applied, TTL: 5 * time.Second, Now: func() time.Time { return at }}

	if err := g.Check(); err != nil {
		t.Fatal(err)
	}
	delete(db.applied, SchemaVersion) // amp-api rolled back
	at = at.Add(4 * time.Second)
	if err := g.Check(); err != nil || db.calls != 1 {
		t.Fatalf("within TTL: err %v, %d queries; want the cached ready, 1 query", err, db.calls)
	}
	at = at.Add(2 * time.Second)
	if err := g.Check(); err == nil {
		t.Fatal("after TTL on the older schema: ready, want unready")
	}
	db.applied[SchemaVersion] = true
	at = at.Add(5 * time.Second)
	if err := g.Check(); err != nil || db.calls != 3 {
		t.Fatalf("migration back: err %v, %d queries; want ready, 3 queries", err, db.calls)
	}
}

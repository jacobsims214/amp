package relay

import (
	"context"
	"fmt"
	"sync"
	"time"
)

// SchemaVersion is the newest amp-api migration amp-relay needs (protocol
// 13.1): 066 adds the remote_sessions columns it reads and writes (mode,
// label, proven_at, agent_token_id) and relay_agent_token_principal, 067 the
// #6249 audit actions (AMP #6256), and 068 lets remote.enable record an agent
// token (auth, token_id, auth_method agent_token; AMP #6264), 070 the
// remote.upload action for a forwarded attach start (AMP #6314), 071
// relay_revoke_device_requests, which the device revokes call (AMP #6325),
// 072 relay_amp_approved_device, which records an AMP-approved device (AMP
// #6344).
// It is the one place to raise when the relay starts depending on a newer migration: the
// relay waits for it at startup and reports unready whenever the database is
// below it (SchemaGate).
const SchemaVersion = "072_relay_amp_approved_device"

// SchemaGateTTL is how long SchemaGate reuses a result. Short enough that a
// rollback of amp-api's schema takes the replica out of the Service within a
// probe or two, long enough that probes don't hit the database every time.
const SchemaGateTTL = 5 * time.Second

// SchemaGate answers whether the database has the migration the relay needs,
// for /ready (AMP #6312): a new relay image never serves against an older
// schema, whether the schema was older at startup or went back later (an
// amp-api rollback, a restore). Results, good or bad, are cached for TTL.
type SchemaGate struct {
	// Version is the migration required (SchemaVersion in cmd/relay).
	Version string
	// Applied reports whether a migration is recorded in schema_migrations
	// (repository.Repo.MigrationApplied).
	Applied func(ctx context.Context, version string) (bool, error)
	// TTL is how long a result is reused (0: SchemaGateTTL).
	TTL time.Duration
	// Timeout bounds one check (0: 2s).
	Timeout time.Duration
	// Now is the clock (nil: time.Now).
	Now func() time.Time

	mu      sync.Mutex
	checked time.Time
	err     error
}

// Check returns nil when Version is applied, otherwise why the replica must
// not serve. It queries at most once per TTL; concurrent probes share it.
func (g *SchemaGate) Check() error {
	now := time.Now
	if g.Now != nil {
		now = g.Now
	}
	ttl := g.TTL
	if ttl <= 0 {
		ttl = SchemaGateTTL
	}
	g.mu.Lock()
	defer g.mu.Unlock()
	if t := now(); !g.checked.IsZero() && t.Sub(g.checked) < ttl && !t.Before(g.checked) {
		return g.err
	}
	timeout := g.Timeout
	if timeout <= 0 {
		timeout = 2 * time.Second
	}
	ctx, cancel := context.WithTimeout(context.Background(), timeout)
	defer cancel()
	ok, err := g.Applied(ctx, g.Version)
	switch {
	case err != nil:
		g.err = fmt.Errorf("checking database migration %s: %w", g.Version, err)
	case !ok:
		g.err = fmt.Errorf("database is missing migration %s", g.Version)
	default:
		g.err = nil
	}
	g.checked = now()
	return g.err
}

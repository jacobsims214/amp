package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"testing"
	"time"

	protoactor "github.com/asynkron/protoactor-go/actor"
	"github.com/simstech/amp-api/internal/actor"
)

func probe(t *testing.T, h http.Handler) (int, deepHealthBody) {
	t.Helper()
	rec := httptest.NewRecorder()
	h.ServeHTTP(rec, httptest.NewRequest(http.MethodGet, deepHealthPath, nil))
	var body deepHealthBody
	if err := json.Unmarshal(rec.Body.Bytes(), &body); err != nil {
		t.Fatalf("decode %q: %v", rec.Body.String(), err)
	}
	return rec.Code, body
}

// A project actor busy on one message for 30s (below WedgeAfter) misses
// every ping, but is only slow: /health/deep stays 200 across repeated
// probes, so a DB slowdown can't restart every replica together (AMP #6177).
func TestDeepHealthBusyActorStaysHealthy(t *testing.T) {
	ping := func(time.Duration) map[int]error {
		return map[int]error{1: nil, 7: fmt.Errorf("ping project 7: %w", actor.ErrNoReply)}
	}
	busy := func() map[int]time.Duration { return map[int]time.Duration{7: 30 * time.Second} }
	h := newDeepHealth(ping, busy, nil)

	for i := range 5 {
		code, body := probe(t, h)
		if code != http.StatusOK || body.Status != "ok" || len(body.WedgedActors) != 0 ||
			len(body.SlowActors) != 1 || body.SlowActors[0] != 7 {
			t.Fatalf("probe %d: %d %+v, want 200 with project 7 slow only", i+1, code, body)
		}
	}
}

// A project actor stuck on one message past WedgeAfter makes the replica
// unhealthy (503) and is listed in wedged_actors (not slow_actors); once the
// message finishes it is healthy again.
func TestDeepHealthWedgedActor(t *testing.T) {
	stuck := true
	ping := func(time.Duration) map[int]error {
		res := map[int]error{1: nil, 7: nil}
		if stuck {
			res[7] = fmt.Errorf("ping project 7: %w", actor.ErrNoReply)
		}
		return res
	}
	busy := func() map[int]time.Duration {
		if stuck {
			return map[int]time.Duration{7: actor.WedgeAfter + time.Second}
		}
		return nil
	}
	h := newDeepHealth(ping, busy, nil)

	code, body := probe(t, h)
	if code != http.StatusServiceUnavailable || body.Status != "unhealthy" ||
		len(body.WedgedActors) != 1 || body.WedgedActors[0] != 7 || len(body.SlowActors) != 0 {
		t.Fatalf("stuck past WedgeAfter: %d %+v, want 503 with project 7 wedged", code, body)
	}
	stuck = false
	if code, body = probe(t, h); code != http.StatusOK || len(body.WedgedActors) != 0 {
		t.Fatalf("after recovery: %d %+v, want 200", code, body)
	}
	if body.ActorsLoaded != 2 || body.Goroutines <= 0 {
		t.Errorf("body = %+v, want 2 actors loaded and a goroutine count", body)
	}
}

// The threshold sits well above the worst bounded handler chain (a load,
// child waits of up to ~35s after #6175, and a write).
func TestDeepHealthWedgeAfterAboveBoundedHandlers(t *testing.T) {
	chain := 2*actor.RepoCallTimeout + 35*time.Second
	if actor.WedgeAfter < 3*chain {
		t.Errorf("WedgeAfter = %s, want at least 3x the bounded chain (%s)", actor.WedgeAfter, 3*chain)
	}
}

// Wired to a real Registry with nothing loaded: healthy, and the probe
// spawns nothing. (A stalled real actor is covered by
// internal/actor TestPingLoadedFlagsWedgedActorOnlyAmongLoaded.)
func TestDeepHealthWithRealRegistry(t *testing.T) {
	sys := protoactor.NewActorSystem()
	defer sys.Shutdown()
	reg := actor.NewRegistry(sys, nil, nil)
	h := newDeepHealth(reg.PingLoaded, reg.BusyLoaded, nil)
	h.timeout = 20 * time.Millisecond

	if code, body := probe(t, h); code != http.StatusOK || body.ActorsLoaded != 0 {
		t.Fatalf("empty registry: %d %+v, want 200 with no actors", code, body)
	}
}

func TestDeepHealthPoolExhaustion(t *testing.T) {
	ping := func(time.Duration) map[int]error { return nil }
	cur := poolSnapshot{MaxConns: 4, TotalConns: 4, AcquiredConns: 4, EmptyAcquireCount: 10}
	h := newDeepHealth(ping, nil, func() poolSnapshot { return cur })

	// First probe has no baseline: full but not judged exhausted.
	if code, body := probe(t, h); code != http.StatusOK || body.Pool == nil || body.Pool.AcquiredConns != 4 {
		t.Fatalf("first probe: %d %+v, want 200 with pool stats", code, body)
	}
	// Full and acquirers kept waiting since the last probe: exhausted is
	// reported in the body, but liveness stays 200 (AMP #6174): pool
	// pressure is shared by every replica and a restart cannot fix it.
	cur.EmptyAcquireCount = 15
	if code, body := probe(t, h); code != http.StatusOK || !body.PoolExhausted || body.Status != "ok" {
		t.Fatalf("exhausted pool: %d %+v, want 200 with pool_exhausted", code, body)
	}
	// Full but nobody waited since: busy, not exhausted.
	if code, body := probe(t, h); code != http.StatusOK || body.PoolExhausted {
		t.Fatalf("busy pool with no new waits: %d %+v, want 200 not exhausted", code, body)
	}
	// Free connections: not exhausted even if waits happened earlier.
	cur.AcquiredConns, cur.EmptyAcquireCount = 2, 20
	if code, body := probe(t, h); code != http.StatusOK || body.PoolExhausted {
		t.Fatalf("pool with free conns: %d %+v, want 200 not exhausted", code, body)
	}
}

// /health/deep, like /health and /ready, is reachable without a token.
func TestDeepHealthBypassesAuth(t *testing.T) {
	mux := http.NewServeMux()
	mux.Handle(deepHealthPath, newDeepHealth(func(time.Duration) map[int]error { return nil }, nil, nil))
	h := authExceptHealth(nil, mux)
	if code, _ := probe(t, h); code != http.StatusOK {
		t.Fatalf("unauthenticated /health/deep = %d, want 200", code)
	}
}

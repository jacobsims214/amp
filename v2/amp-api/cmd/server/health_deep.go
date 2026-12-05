package main

import (
	"encoding/json"
	"net/http"
	"runtime"
	"sort"
	"sync"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"
)

// deepHealthPath is the deep liveness probe (AMP #6150). Unlike /health,
// which only proves the process serves HTTP, it fails when a project actor
// is wedged, so a liveness probe can restart a replica that is up but no
// longer doing work. It also reports database pool exhaustion in the body,
// but that never fails the probe (AMP #6174): pool pressure comes from the
// shared database and hits every replica at once, and restarting them all
// together cannot fix it.
const deepHealthPath = "/health/deep"

// deepPingTimeout is how long each loaded project actor gets to answer the
// probe's ping. Short: the probe runs every few seconds, and a healthy actor
// answers a ping as soon as it reaches the front of its mailbox.
const deepPingTimeout = time.Second

// deepMissLimit is how many probes in a row a project actor may miss before
// the replica reports itself unhealthy. One miss can be a long but legitimate
// message ahead of the ping; two in a row means the actor is stuck.
const deepMissLimit = 2

// poolSnapshot is the subset of pgxpool.Stat the probe reports.
type poolSnapshot struct {
	MaxConns          int32 `json:"max_conns"`
	TotalConns        int32 `json:"total_conns"`
	AcquiredConns     int32 `json:"acquired_conns"`
	IdleConns         int32 `json:"idle_conns"`
	AcquireCount      int64 `json:"acquire_count"`
	EmptyAcquireCount int64 `json:"empty_acquire_count"`
}

func snapshotPool(s *pgxpool.Stat) poolSnapshot {
	return poolSnapshot{
		MaxConns:          s.MaxConns(),
		TotalConns:        s.TotalConns(),
		AcquiredConns:     s.AcquiredConns(),
		IdleConns:         s.IdleConns(),
		AcquireCount:      s.AcquireCount(),
		EmptyAcquireCount: s.EmptyAcquireCount(),
	}
}

// deepHealth serves /health/deep. It keeps state between probes: how many
// probes in a row each project actor has missed, and the pool counters from
// the previous probe (exhaustion is judged on what changed since then).
type deepHealth struct {
	// pingLoaded pings the project actors running here (never spawning
	// one) and returns each one's error, nil when it answered in time.
	pingLoaded func(timeout time.Duration) map[int]error
	// poolStat returns the database pool's counters; nil skips the check.
	poolStat func() poolSnapshot
	timeout  time.Duration

	mu       sync.Mutex // one probe at a time: they share misses and prev
	misses   map[int]int
	prevPool *poolSnapshot
}

func newDeepHealth(pingLoaded func(time.Duration) map[int]error, poolStat func() poolSnapshot) *deepHealth {
	return &deepHealth{pingLoaded: pingLoaded, poolStat: poolStat, timeout: deepPingTimeout, misses: map[int]int{}}
}

type deepHealthBody struct {
	Status        string        `json:"status"`
	Goroutines    int           `json:"goroutines"`
	ActorsLoaded  int           `json:"actors_loaded"`
	WedgedActors  []int         `json:"wedged_actors,omitempty"`
	SlowActors    []int         `json:"slow_actors,omitempty"`
	Pool          *poolSnapshot `json:"pool,omitempty"`
	PoolExhausted bool          `json:"pool_exhausted,omitempty"`
}

func (d *deepHealth) ServeHTTP(w http.ResponseWriter, _ *http.Request) {
	d.mu.Lock()
	body := d.check()
	d.mu.Unlock()

	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	if body.Status != "ok" {
		w.WriteHeader(http.StatusServiceUnavailable)
	}
	_ = json.NewEncoder(w).Encode(body)
}

// check runs one probe; d.mu must be held.
func (d *deepHealth) check() deepHealthBody {
	body := deepHealthBody{Status: "ok"}

	results := d.pingLoaded(d.timeout)
	body.ActorsLoaded = len(results)
	for id, err := range results {
		if err == nil {
			delete(d.misses, id)
			continue
		}
		d.misses[id]++
		if d.misses[id] >= deepMissLimit {
			body.WedgedActors = append(body.WedgedActors, id)
		} else {
			body.SlowActors = append(body.SlowActors, id)
		}
	}
	// A project no longer loaded (stopped, passivated, handed over) starts
	// from zero if it comes back.
	for id := range d.misses {
		if _, ok := results[id]; !ok {
			delete(d.misses, id)
		}
	}
	sort.Ints(body.WedgedActors)
	sort.Ints(body.SlowActors)

	if d.poolStat != nil {
		cur := d.poolStat()
		body.Pool = &cur
		body.PoolExhausted = poolExhausted(d.prevPool, cur)
		d.prevPool = &cur
	}

	body.Goroutines = runtime.NumGoroutine()
	// Only an in-process wedge fails liveness. PoolExhausted is reported
	// for diagnosis only: it is true on every replica at once during a DB
	// slowdown or switchover, and failing on it would restart them all.
	if len(body.WedgedActors) > 0 {
		body.Status = "unhealthy"
	}
	return body
}

// poolExhausted reports whether every connection is checked out and callers
// have had to wait for one since the previous probe. A full pool alone is
// just busy; a full pool that keeps making acquirers wait is exhausted. The
// first probe has no baseline, so it never reports exhaustion.
func poolExhausted(prev *poolSnapshot, cur poolSnapshot) bool {
	if prev == nil || cur.MaxConns <= 0 || cur.AcquiredConns < cur.MaxConns {
		return false
	}
	return cur.EmptyAcquireCount > prev.EmptyAcquireCount
}

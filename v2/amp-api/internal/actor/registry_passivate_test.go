package actor

import (
	"sync"
	"testing"
	"time"

	"github.com/asynkron/protoactor-go/actor"
)

// fakeClock is a clock the test moves by hand.
type fakeClock struct {
	mu sync.Mutex
	t  time.Time
}

func (c *fakeClock) Now() time.Time {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.t
}

func (c *fakeClock) Advance(d time.Duration) {
	c.mu.Lock()
	c.t = c.t.Add(d)
	c.mu.Unlock()
}

// passivationRegistry is a registry whose project actors answer pings, on a
// clock the test controls.
func passivationRegistry(t *testing.T) (*Registry, *fakeClock, *actor.ActorSystem) {
	t.Helper()
	sys := actor.NewActorSystem()
	t.Cleanup(sys.Shutdown)
	clock := &fakeClock{t: time.Date(2026, 12, 5, 12, 0, 0, 0, time.UTC)}
	r := NewRegistry(sys, nil, nil)
	r.now = clock.Now
	r.touchWait = 2 * time.Second
	r.newActor = func(int) actor.Actor { return pingAnswerer{} }
	return r, clock, sys
}

// waitStopped waits until pid's process is gone from the actor system.
func waitStopped(t *testing.T, sys *actor.ActorSystem, pid *actor.PID) {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		if _, ok := sys.ProcessRegistry.GetLocal(pid.Id); !ok {
			return
		}
		time.Sleep(5 * time.Millisecond)
	}
	t.Fatalf("actor %s still running after passivation", pid.Id)
}

func TestPassivateIdle_StopsIdleProjectAndRespawnsOnNextAccess(t *testing.T) {
	r, clock, sys := passivationRegistry(t)

	if err := r.Touch(1); err != nil {
		t.Fatalf("first touch: %v", err)
	}
	first, err := r.Get(1)
	if err != nil {
		t.Fatal(err)
	}

	// Not idle long enough yet: nothing happens.
	clock.Advance(PassivateAfter - time.Minute)
	if n := r.PassivateIdle(PassivateAfter); n != 0 {
		t.Fatalf("passivated %d projects before the TTL, want 0", n)
	}

	clock.Advance(2 * time.Minute)
	if n := r.PassivateIdle(PassivateAfter); n != 1 {
		t.Fatalf("passivated %d projects after the TTL, want 1", n)
	}
	r.mu.RLock()
	_, inActors := r.actors[1]
	_, inUsed := r.used[1]
	r.mu.RUnlock()
	if inActors || inUsed {
		t.Fatalf("passivated project still registered (actors=%v used=%v)", inActors, inUsed)
	}
	waitStopped(t, sys, first)

	// Next access starts a new actor that serves requests.
	if err := r.Touch(1); err != nil {
		t.Fatalf("touch after passivation: %v", err)
	}
	second, err := r.Get(1)
	if err != nil {
		t.Fatal(err)
	}
	if second.Id == first.Id {
		t.Fatalf("respawned actor reuses the stopped actor's PID %s", first.Id)
	}
}

func TestPassivateIdle_KeepsRecentlyUsedProjects(t *testing.T) {
	r, clock, _ := passivationRegistry(t)

	for _, id := range []int{1, 2} {
		if _, err := r.Get(id); err != nil {
			t.Fatal(err)
		}
	}
	clock.Advance(PassivateAfter - time.Minute)
	if _, err := r.Get(2); err != nil { // project 2 is still in use
		t.Fatal(err)
	}
	clock.Advance(2 * time.Minute)

	if n := r.PassivateIdle(PassivateAfter); n != 1 {
		t.Fatalf("passivated %d projects, want only the idle one", n)
	}
	r.mu.RLock()
	_, idle := r.actors[1]
	_, busy := r.actors[2]
	r.mu.RUnlock()
	if idle || !busy {
		t.Fatalf("after passivation: project 1 running=%v (want false), project 2 running=%v (want true)", idle, busy)
	}
}

// Across replicas the router and the owned actor are both dropped, and the
// next message routes, adopts and serves the project again.
func TestPassivateIdle_ClusterDropsRouterAndActorThenReadopts(t *testing.T) {
	r, clock, sys := passivationRegistry(t)
	r.place = &fakePlacement{owner: ""} // this replica owns every project

	if err := r.Touch(7); err != nil {
		t.Fatalf("first touch: %v", err)
	}
	r.mu.RLock()
	router, actorPID := r.routers[7], r.actors[7]
	r.mu.RUnlock()
	if router == nil || actorPID == nil {
		t.Fatalf("want a router and an owned actor after the first touch, got router=%v actor=%v", router, actorPID)
	}

	clock.Advance(PassivateAfter + time.Second)
	if n := r.PassivateIdle(PassivateAfter); n != 1 {
		t.Fatalf("passivated %d projects, want 1", n)
	}
	r.mu.RLock()
	nRouters, nActors, nOwners := len(r.routers), len(r.actors), len(r.owners)
	r.mu.RUnlock()
	if nRouters+nActors+nOwners != 0 {
		t.Fatalf("maps not emptied: routers=%d actors=%d owners=%d", nRouters, nActors, nOwners)
	}
	waitStopped(t, sys, router)
	waitStopped(t, sys, actorPID)

	if err := r.Touch(7); err != nil {
		t.Fatalf("touch after passivation: %v", err)
	}
	r.mu.RLock()
	newRouter, newActor := r.routers[7], r.actors[7]
	r.mu.RUnlock()
	if newRouter == nil || newActor == nil || newRouter.Id == router.Id || newActor.Id == actorPID.Id {
		t.Fatalf("want a fresh router and actor, got router=%v actor=%v", newRouter, newActor)
	}
}

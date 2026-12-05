package actor

import (
	"errors"
	"testing"
	"time"

	"github.com/asynkron/protoactor-go/actor"
)

// PingLoaded reports a wedged project actor without waiting past its
// deadline, reports a live one as answering, and never spawns a project
// that isn't loaded (AMP #6150).
func TestPingLoadedFlagsWedgedActorOnlyAmongLoaded(t *testing.T) {
	sys := actor.NewActorSystem()
	defer sys.Shutdown()

	r := NewRegistry(sys, nil, nil)
	r.actors[1] = sys.Root.Spawn(actor.PropsFromProducer(func() actor.Actor { return stalledEpic{} }))
	r.actors[2] = sys.Root.Spawn(actor.PropsFromProducer(func() actor.Actor { return pingAnswerer{} }))

	start := time.Now()
	got := r.PingLoaded(50 * time.Millisecond)
	if elapsed := time.Since(start); elapsed > time.Second {
		t.Errorf("PingLoaded took %s, want about the 50ms deadline", elapsed)
	}
	if len(got) != 2 {
		t.Fatalf("PingLoaded returned %d projects, want 2: %v", len(got), got)
	}
	if !errors.Is(got[1], ErrNoReply) {
		t.Errorf("wedged project 1: err = %v, want ErrNoReply", got[1])
	}
	if got[2] != nil {
		t.Errorf("live project 2: err = %v, want nil", got[2])
	}
	if len(r.actors) != 2 {
		t.Errorf("PingLoaded changed the loaded actors: %d, want 2", len(r.actors))
	}
}

func TestPingLoadedWithNothingLoaded(t *testing.T) {
	sys := actor.NewActorSystem()
	defer sys.Shutdown()
	r := NewRegistry(sys, nil, nil)
	if got := r.PingLoaded(10 * time.Millisecond); len(got) != 0 {
		t.Errorf("PingLoaded on an empty registry = %v, want none", got)
	}
	if len(r.actors) != 0 {
		t.Error("PingLoaded spawned an actor")
	}
}

package actor

import (
	"testing"
	"time"

	"github.com/asynkron/protoactor-go/actor"
)

// msgHold blocks the test actor until release is closed; started is closed
// once the actor is inside Receive.
type msgHold struct {
	started chan struct{}
	release chan struct{}
}

// holdingActor answers pings and blocks on msgHold, standing in for a project
// actor busy on one long message.
type holdingActor struct{}

func (holdingActor) Receive(ctx actor.Context) {
	switch m := ctx.Message().(type) {
	case *MsgPing:
		m.ReplyCh <- ReplySimple{}
	case *msgHold:
		close(m.started)
		<-m.release
	}
}

// BusyLoaded reports how long a project actor's current message has been in
// progress, leaves idle actors out, and clears once the message returns
// (AMP #6177).
func TestBusyLoadedTracksMessageInProgress(t *testing.T) {
	r, clock, _ := passivationRegistry(t)
	r.newActor = func(int) actor.Actor { return holdingActor{} }

	if err := r.Touch(3); err != nil {
		t.Fatalf("Touch: %v", err)
	}
	if got := r.BusyLoaded(); len(got) != 0 {
		t.Fatalf("idle actor stamped busy: %v", got)
	}

	hold := &msgHold{started: make(chan struct{}), release: make(chan struct{})}
	if err := r.Send(3, hold); err != nil {
		t.Fatalf("Send: %v", err)
	}
	select {
	case <-hold.started:
	case <-time.After(2 * time.Second):
		t.Fatal("actor never started the held message")
	}

	clock.Advance(30 * time.Second)
	if got := r.BusyLoaded(); got[3] != 30*time.Second {
		t.Fatalf("busy 30s: BusyLoaded = %v, want project 3 at 30s", got)
	}
	clock.Advance(WedgeAfter)
	if got := r.BusyLoaded(); got[3] <= WedgeAfter {
		t.Fatalf("stuck past WedgeAfter: BusyLoaded = %v, want project 3 above %s", got, WedgeAfter)
	}

	close(hold.release)
	deadline := time.Now().Add(2 * time.Second)
	for len(r.BusyLoaded()) != 0 {
		if time.Now().After(deadline) {
			t.Fatalf("stamp not cleared after the message returned: %v", r.BusyLoaded())
		}
		time.Sleep(5 * time.Millisecond)
	}
}

// BusyLoaded neither spawns a project nor counts as use, so an idle project
// still passivates and its stamp goes with it.
func TestBusyLoadedDoesNotKeepIdleProjectsAlive(t *testing.T) {
	r, clock, _ := passivationRegistry(t)
	if got := r.BusyLoaded(); len(got) != 0 || len(r.actors) != 0 {
		t.Fatalf("BusyLoaded on empty registry = %v, actors %d", got, len(r.actors))
	}
	if err := r.Touch(5); err != nil {
		t.Fatalf("Touch: %v", err)
	}
	clock.Advance(PassivateAfter + time.Minute)
	_ = r.BusyLoaded()
	if n := r.PassivateIdle(PassivateAfter); n != 1 {
		t.Fatalf("PassivateIdle = %d, want 1", n)
	}
	if _, ok := r.busy[5]; ok {
		t.Error("passivated project kept its busy stamp")
	}
	if got := r.BusyLoaded(); len(got) != 0 || len(r.actors) != 0 {
		t.Errorf("after passivation: BusyLoaded = %v, actors %d; want none", got, len(r.actors))
	}
}

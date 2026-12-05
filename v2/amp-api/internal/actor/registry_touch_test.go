package actor

import (
	"errors"
	"testing"
	"time"

	"github.com/asynkron/protoactor-go/actor"
)

// pingAnswerer answers MsgPing like a running ProjectActor.
type pingAnswerer struct{}

func (pingAnswerer) Receive(ctx actor.Context) {
	if m, ok := ctx.Message().(*MsgPing); ok {
		m.ReplyCh <- ReplySimple{}
	}
}

// A project actor that never answers must not hold Touch past its deadline:
// the scheduled-ticket loop touches projects one after another.
func TestTouchReturnsWithinDeadlineWhenProjectNeverReplies(t *testing.T) {
	sys := actor.NewActorSystem()
	defer sys.Shutdown()

	r := NewRegistry(sys, nil, nil)
	r.touchWait = 50 * time.Millisecond
	r.actors[1] = sys.Root.Spawn(actor.PropsFromProducer(func() actor.Actor { return stalledEpic{} }))
	r.actors[2] = sys.Root.Spawn(actor.PropsFromProducer(func() actor.Actor { return pingAnswerer{} }))

	start := time.Now()
	err := r.Touch(1)
	elapsed := time.Since(start)
	if err == nil {
		t.Fatal("Touch on a silent project: want an error, got nil")
	}
	if !errors.Is(err, ErrNoReply) {
		t.Errorf("Touch error = %v, want it to wrap ErrNoReply", err)
	}
	var te *ReplyTimeoutError
	if !errors.As(err, &te) {
		t.Errorf("Touch error = %v, want a *ReplyTimeoutError", err)
	}
	if elapsed > time.Second {
		t.Errorf("Touch took %s, want about %s", elapsed, r.touchWait)
	}

	// The next project is still reachable after the stuck one.
	if err := r.Touch(2); err != nil {
		t.Errorf("Touch on a live project: %v", err)
	}
}

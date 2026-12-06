package actor

import (
	"errors"
	"log/slog"
	"strings"
	"testing"
	"time"

	"github.com/asynkron/protoactor-go/actor"
	"github.com/simstech/amp-api/internal/domain"
)

// epicUnderTest runs an EpicActor without its Started handler (which loads
// stories from the database) so the test can supply its own stories.
type epicUnderTest struct{ e *EpicActor }

func (w epicUnderTest) Receive(ctx actor.Context) {
	if _, ok := ctx.Message().(*actor.Started); ok {
		return
	}
	w.e.Receive(ctx)
}

// A stalled StoryActor must not wedge the EpicActor: the caller gets an
// ErrNoReply error after its child-reply deadline (shortened here via
// childWait) and the stall is logged.
func TestEpicActorStalledStoryRepliesWithError(t *testing.T) {
	sys := actor.NewActorSystem()
	defer sys.Shutdown()
	root := sys.Root

	// stalledEpic (project_actor_timeout_test.go) never replies to anything.
	storyPID := root.Spawn(actor.PropsFromProducer(func() actor.Actor { return stalledEpic{} }))
	var logs syncBuf
	e := &EpicActor{
		epic:        domain.Epic{ID: 3, ProjectID: 1},
		stories:     map[int]*actor.PID{9: storyPID},
		storyStates: map[int]domain.StoryState{},
		taskToStory: map[int]int{},
		log:         slog.New(slog.NewTextHandler(&logs, nil)),
		childWait:   testChildWait,
	}
	epicPID := root.Spawn(actor.PropsFromProducer(func() actor.Actor { return epicUnderTest{e} }))

	replyCh := make(chan ReplyGetStory, 1)
	root.Send(epicPID, &MsgGetStory{StoryID: 9, ReplyCh: replyCh})
	r, err := AwaitWithin(replyCh, testChildWait+5*time.Second)
	if err != nil {
		t.Fatalf("epic actor never replied: %v", err)
	}
	if !errors.Is(r.Err, ErrNoReply) || !strings.Contains(r.Err.Error(), "story 9 did not answer MsgGetStory") {
		t.Fatalf("want ErrNoReply naming story 9/MsgGetStory, got %v", r.Err)
	}
	if out := logs.String(); !strings.Contains(out, "story actor did not reply in time") || !strings.Contains(out, "story_id=9") || !strings.Contains(out, "msg=MsgGetStory") {
		t.Fatalf("missing timeout log line, got %q", out)
	}

	// The epic actor is free again: a task listing also fails with an error
	// instead of hanging or returning a partial list.
	listCh := make(chan ReplyListTasks, 1)
	root.Send(epicPID, &MsgListEpicTasks{ReplyCh: listCh})
	lr, err := AwaitWithin(listCh, testChildWait+5*time.Second)
	if err != nil {
		t.Fatalf("epic actor wedged after first timeout: %v", err)
	}
	if !errors.Is(lr.Err, ErrNoReply) || lr.Tasks != nil {
		t.Fatalf("want ErrNoReply and no tasks, got %+v", lr)
	}
}

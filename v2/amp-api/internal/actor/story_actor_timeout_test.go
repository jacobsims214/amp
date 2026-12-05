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

// storyUnderTest runs a StoryActor without its Started handler (which loads
// tasks from the database) so the test can supply its own task actors.
type storyUnderTest struct{ s *StoryActor }

func (w storyUnderTest) Receive(ctx actor.Context) {
	if _, ok := ctx.Message().(*actor.Started); ok {
		return
	}
	w.s.Receive(ctx)
}

// A stalled TaskActor must not wedge the StoryActor: the caller gets an
// ErrNoReply error after ChildReplyTimeout and the stall is logged.
func TestStoryActorStalledTaskRepliesWithError(t *testing.T) {
	if testing.Short() {
		t.Skip("waits ChildReplyTimeout")
	}
	sys := actor.NewActorSystem()
	defer sys.Shutdown()
	root := sys.Root

	// stalledEpic (project_actor_timeout_test.go) never replies to anything.
	taskPID := root.Spawn(actor.PropsFromProducer(func() actor.Actor { return stalledEpic{} }))
	var logs syncBuf
	s := &StoryActor{
		story:      domain.Story{ID: 3, EpicID: 2, ProjectID: 1},
		tasks:      map[int]*actor.PID{9: taskPID},
		taskStates: map[int]domain.TaskState{},
		log:        slog.New(slog.NewTextHandler(&logs, nil)),
	}
	storyPID := root.Spawn(actor.PropsFromProducer(func() actor.Actor { return storyUnderTest{s} }))

	replyCh := make(chan ReplyGetTask, 1)
	root.Send(storyPID, &MsgGetTask{TaskID: 9, ReplyCh: replyCh})
	r, err := AwaitWithin(replyCh, ChildReplyTimeout+5*time.Second)
	if err != nil {
		t.Fatalf("story actor never replied: %v", err)
	}
	if !errors.Is(r.Err, ErrNoReply) || !strings.Contains(r.Err.Error(), "task 9 did not answer MsgGetTask") {
		t.Fatalf("want ErrNoReply naming task 9/MsgGetTask, got %v", r.Err)
	}
	if out := logs.String(); !strings.Contains(out, "task actor did not reply in time") || !strings.Contains(out, "task_id=9") || !strings.Contains(out, "msg=MsgGetTask") {
		t.Fatalf("missing timeout log line, got %q", out)
	}

	// The story actor is free again: a list request fails with an error
	// instead of hanging or returning a partial list.
	listCh := make(chan ReplyListTasks, 1)
	root.Send(storyPID, &MsgListStoryTasks{StoryID: 3, ReplyCh: listCh})
	lr, err := AwaitWithin(listCh, ChildReplyTimeout+5*time.Second)
	if err != nil {
		t.Fatalf("story actor wedged after first timeout: %v", err)
	}
	if !errors.Is(lr.Err, ErrNoReply) || lr.Tasks != nil {
		t.Fatalf("want ErrNoReply and no tasks, got %+v", lr)
	}

	// A delete that times out reports it and keeps the task indexed.
	delCh := make(chan ReplySimple, 1)
	root.Send(storyPID, &MsgDeleteTask{TaskID: 9, ReplyCh: delCh})
	dr, err := AwaitWithin(delCh, ChildReplyTimeout+5*time.Second)
	if err != nil {
		t.Fatalf("story actor wedged on delete: %v", err)
	}
	if !errors.Is(dr.Err, ErrNoReply) {
		t.Fatalf("want ErrNoReply from delete, got %v", dr.Err)
	}
}

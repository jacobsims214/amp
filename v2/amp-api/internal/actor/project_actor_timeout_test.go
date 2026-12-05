package actor

import (
	"bytes"
	"errors"
	"log/slog"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/asynkron/protoactor-go/actor"
	"github.com/simstech/amp-api/internal/domain"
)

// testChildWait is the child-reply deadline the timeout tests give the actor
// under test, so they run in well under a second instead of 25-35s.
const testChildWait = 300 * time.Millisecond

// stalledEpic receives messages and never replies.
type stalledEpic struct{}

func (stalledEpic) Receive(actor.Context) {}

// projectUnderTest runs a ProjectActor without its Started handler (which
// loads epics from the database) so the test can supply its own epics.
type projectUnderTest struct{ p *ProjectActor }

func (w projectUnderTest) Receive(ctx actor.Context) {
	if _, ok := ctx.Message().(*actor.Started); ok {
		return
	}
	w.p.Receive(ctx)
}

type syncBuf struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (s *syncBuf) Write(p []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.Write(p)
}

func (s *syncBuf) String() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.String()
}

// A stalled EpicActor must not wedge the ProjectActor: the caller gets an
// ErrNoReply error after its child-reply deadline (shortened here via
// childWait) and the stall is logged.
func TestProjectActorStalledEpicRepliesWithError(t *testing.T) {
	sys := actor.NewActorSystem()
	defer sys.Shutdown()
	root := sys.Root

	epicPID := root.Spawn(actor.PropsFromProducer(func() actor.Actor { return stalledEpic{} }))
	var logs syncBuf
	p := &ProjectActor{
		projectID:  1,
		epics:      map[int]*actor.PID{7: epicPID},
		epicStates: map[int]domain.EpicState{},
		taskToEpic: map[int]int{},
		log:        slog.New(slog.NewTextHandler(&logs, nil)),
		childWait:  testChildWait,
	}
	projPID := root.Spawn(actor.PropsFromProducer(func() actor.Actor { return projectUnderTest{p} }))

	replyCh := make(chan ReplyGetEpic, 1)
	root.Send(projPID, &MsgGetEpic{EpicID: 7, ReplyCh: replyCh})
	r, err := AwaitWithin(replyCh, testChildWait+5*time.Second)
	if err != nil {
		t.Fatalf("project actor never replied: %v", err)
	}
	if !errors.Is(r.Err, ErrNoReply) || !strings.Contains(r.Err.Error(), "epic 7 did not answer MsgGetEpic") {
		t.Fatalf("want ErrNoReply naming epic 7/MsgGetEpic, got %v", r.Err)
	}
	if out := logs.String(); !strings.Contains(out, "epic actor did not reply in time") || !strings.Contains(out, "epic_id=7") || !strings.Contains(out, "msg=MsgGetEpic") {
		t.Fatalf("missing timeout log line, got %q", out)
	}

	// The project actor is free again: a list request also fails fast-ish
	// with an error instead of hanging.
	listCh := make(chan ReplyListTasks, 1)
	root.Send(projPID, &MsgListTasks{ReplyCh: listCh})
	lr, err := AwaitWithin(listCh, testChildWait+5*time.Second)
	if err != nil {
		t.Fatalf("project actor wedged after first timeout: %v", err)
	}
	if !errors.Is(lr.Err, ErrNoReply) || lr.Tasks != nil {
		t.Fatalf("want ErrNoReply and no tasks, got %+v", lr)
	}
}

// With tiered deadlines a stalled story is reported by the epic that owns it
// ("story N did not answer"), not hidden behind the project's own timeout on
// the epic (AMP #6175). Real tiers are scaled down here, keeping the order
// project -> epic wait > epic -> story wait.
func TestProjectActorStalledStorySurfacesEpicError(t *testing.T) {
	sys := actor.NewActorSystem()
	defer sys.Shutdown()
	root := sys.Root

	// stalledEpic never replies to anything; here it plays the story.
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
	p := &ProjectActor{
		projectID:  1,
		epics:      map[int]*actor.PID{3: epicPID},
		epicStates: map[int]domain.EpicState{},
		taskToEpic: map[int]int{},
		log:        slog.New(slog.NewTextHandler(&logs, nil)),
		childWait:  testChildWait + 200*time.Millisecond, // outwaits the epic, as EpicReplyTimeout > StoryReplyTimeout
	}
	projPID := root.Spawn(actor.PropsFromProducer(func() actor.Actor { return projectUnderTest{p} }))

	replyCh := make(chan ReplyCreateTask, 1)
	root.Send(projPID, &MsgCreateTask{Req: domain.CreateTaskRequest{EpicID: 3, StoryID: 9}, ReplyCh: replyCh})
	r, err := AwaitWithin(replyCh, testChildWait+5*time.Second)
	if err != nil {
		t.Fatalf("project actor never replied: %v", err)
	}
	if r.Err == nil || !errors.Is(r.Err, ErrNoReply) {
		t.Fatalf("want ErrNoReply, got %v", r.Err)
	}
	if msg := r.Err.Error(); !strings.Contains(msg, "story 9 did not answer MsgCreateTask") || strings.Contains(msg, "epic 3 did not answer") {
		t.Fatalf("want the epic's \"story 9 did not answer\" error, not the project's epic timeout; got %q", msg)
	}
	if out := logs.String(); strings.Contains(out, "epic actor did not reply in time") {
		t.Fatalf("project timed out on the epic before the epic reported its story: %q", out)
	}
}

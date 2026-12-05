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
// ErrNoReply error after ChildReplyTimeout and the stall is logged.
func TestProjectActorStalledEpicRepliesWithError(t *testing.T) {
	if testing.Short() {
		t.Skip("waits ChildReplyTimeout")
	}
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
	}
	projPID := root.Spawn(actor.PropsFromProducer(func() actor.Actor { return projectUnderTest{p} }))

	replyCh := make(chan ReplyGetEpic, 1)
	root.Send(projPID, &MsgGetEpic{EpicID: 7, ReplyCh: replyCh})
	r, err := AwaitWithin(replyCh, ChildReplyTimeout+5*time.Second)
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
	lr, err := AwaitWithin(listCh, ChildReplyTimeout+5*time.Second)
	if err != nil {
		t.Fatalf("project actor wedged after first timeout: %v", err)
	}
	if !errors.Is(lr.Err, ErrNoReply) || lr.Tasks != nil {
		t.Fatalf("want ErrNoReply and no tasks, got %+v", lr)
	}
}

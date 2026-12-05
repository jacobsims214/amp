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
)

// panickyActor panics on every user message except msgOK, which it answers.
type panickyActor struct{}

type msgOK struct{ ReplyCh chan ReplySimple }

type msgNoReply struct{}

func (panickyActor) Receive(ctx actor.Context) {
	switch m := ctx.Message().(type) {
	case msgOK:
		m.ReplyCh <- ReplySimple{Changed: true}
	case *MsgUpdateEpic, *msgNoReply:
		panic("boom")
	}
}

// syncBuffer is a goroutine-safe log sink: the actor logs on its own goroutine.
type syncBuffer struct {
	mu sync.Mutex
	b  bytes.Buffer
}

func (s *syncBuffer) Write(p []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.Write(p)
}

func (s *syncBuffer) String() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.b.String()
}

func TestRecoverMiddlewareRepliesWithErrorAndKeepsActorAlive(t *testing.T) {
	var logs syncBuffer
	log := slog.New(slog.NewTextHandler(&logs, nil))

	sys := actor.NewActorSystem()
	defer sys.Shutdown()
	root := sys.Root
	pid := root.Spawn(actor.PropsFromProducer(
		func() actor.Actor { return panickyActor{} },
		actor.WithReceiverMiddleware(RecoverMiddleware(log)),
	))

	// A panicking handler for a reply-carrying message still answers.
	replyCh := make(chan ReplySimple, 1)
	root.Send(pid, &MsgUpdateEpic{ReplyCh: replyCh})
	reply, err := AwaitWithin(replyCh, 2*time.Second)
	if err != nil {
		t.Fatalf("no reply after panic: %v", err)
	}
	if !errors.Is(reply.Err, ErrActorPanic) {
		t.Fatalf("reply.Err = %v, want ErrActorPanic", reply.Err)
	}
	if !strings.Contains(reply.Err.Error(), "boom") {
		t.Errorf("reply.Err = %q, want it to mention the panic value", reply.Err)
	}

	// A panic on a message without a reply channel is recovered too, and the
	// actor keeps serving afterwards (no restart, no dropped mailbox).
	root.Send(pid, &msgNoReply{})
	okCh := make(chan ReplySimple, 1)
	root.Send(pid, msgOK{ReplyCh: okCh})
	ok, err := AwaitWithin(okCh, 2*time.Second)
	if err != nil || ok.Err != nil || !ok.Changed {
		t.Fatalf("actor not serving after panics: reply=%+v err=%v", ok, err)
	}

	out := logs.String()
	for _, want := range []string{
		"actor panicked handling message",
		"actor_type=actor.panickyActor",
		"message_type=*actor.MsgUpdateEpic",
		"message_type=*actor.msgNoReply",
		"panic=boom",
		"error_replied=true",
		"error_replied=false",
		"runtime/debug.Stack", // the stack is logged
		"recover_test.go",     // ...and reaches the panicking handler
	} {
		if !strings.Contains(out, want) {
			t.Errorf("log missing %q:\n%s", want, out)
		}
	}
	if strings.Count(out, "actor panicked handling message") != 2 {
		t.Errorf("want 2 panic log lines, got:\n%s", out)
	}
}

func TestRecoverReplyPanicSkipsWhenAlreadyRepliedOrNoChannel(t *testing.T) {
	full := make(chan ReplySimple, 1)
	full <- ReplySimple{Changed: true}
	closed := make(chan ReplySimple, 1)
	close(closed)

	cases := []struct {
		name string
		msg  any
		want bool
	}{
		{"nil message", nil, false},
		{"no ReplyCh field", &msgNoReply{}, false},
		{"nil ReplyCh", &MsgUpdateEpic{}, false},
		{"already replied (buffer full)", &MsgUpdateEpic{ReplyCh: full}, false},
		{"closed channel does not panic", &MsgUpdateEpic{ReplyCh: closed}, false},
		{"value message", msgOK{ReplyCh: make(chan ReplySimple, 1)}, true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			if got := replyPanic(tc.msg, "boom"); got != tc.want {
				t.Fatalf("replyPanic = %v, want %v", got, tc.want)
			}
		})
	}
	if r := <-full; r.Err != nil || !r.Changed {
		t.Errorf("handler's own reply was overwritten: %+v", r)
	}
}

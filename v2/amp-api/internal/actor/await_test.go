package actor

import (
	"context"
	"errors"
	"testing"
	"time"
)

func TestAwait(t *testing.T) {
	ch := make(chan ReplySimple, 1)
	ch <- ReplySimple{}
	if r := Await(context.Background(), ch); r.Err != nil {
		t.Fatalf("delivered reply: %v", r.Err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()
	r := Await(ctx, make(chan ReplyGetTask))
	if !errors.Is(r.Err, ErrNoReply) || r.Task != nil {
		t.Fatalf("stalled actor: %+v", r)
	}
}

func TestAwaitWithin(t *testing.T) {
	t.Run("reply arrives", func(t *testing.T) {
		ch := make(chan ReplySimple, 1)
		go func() { time.Sleep(5 * time.Millisecond); ch <- ReplySimple{} }()
		if _, err := AwaitWithin(ch, time.Second); err != nil {
			t.Fatalf("expected reply, got %v", err)
		}
	})
	t.Run("reply never arrives", func(t *testing.T) {
		const d = 30 * time.Millisecond
		start := time.Now()
		r, err := AwaitWithin(make(chan ReplyGetTask), d)
		elapsed := time.Since(start)
		var te *ReplyTimeoutError
		if !errors.As(err, &te) || te.After != d {
			t.Fatalf("want *ReplyTimeoutError after %s, got %v", d, err)
		}
		if !errors.Is(err, ErrNoReply) {
			t.Fatalf("timeout should unwrap to ErrNoReply: %v", err)
		}
		if r.Task != nil {
			t.Fatalf("want zero reply, got %+v", r)
		}
		if elapsed < d || elapsed > d+500*time.Millisecond {
			t.Fatalf("returned after %s, want ~%s", elapsed, d)
		}
	})
	t.Run("non-positive deadline uses default", func(t *testing.T) {
		ch := make(chan ReplySimple, 1)
		ch <- ReplySimple{}
		if _, err := AwaitWithin(ch, 0); err != nil {
			t.Fatalf("expected reply, got %v", err)
		}
		if ChildReplyTimeout != 10*time.Second {
			t.Fatalf("default deadline = %s, want 10s", ChildReplyTimeout)
		}
	})
}

func TestAwaitChild(t *testing.T) {
	ch := make(chan ReplySimple, 1)
	ch <- ReplySimple{}
	if _, err := AwaitChild(ch); err != nil {
		t.Fatalf("expected reply, got %v", err)
	}
}

func TestRepoDeadlines_ContextHasDeadlineAndReleaseCancels(t *testing.T) {
	var d repoDeadlines
	a, b := d.ctx(), d.ctx()
	for _, c := range []context.Context{a, b} {
		dl, ok := c.Deadline()
		if !ok {
			t.Fatal("repo ctx has no deadline")
		}
		if left := time.Until(dl); left <= 0 || left > RepoCallTimeout {
			t.Fatalf("deadline %v away, want within (0, %v]", left, RepoCallTimeout)
		}
		if c.Err() != nil {
			t.Fatalf("fresh repo ctx already done: %v", c.Err())
		}
	}
	d.release()
	for _, c := range []context.Context{a, b} {
		if !errors.Is(c.Err(), context.Canceled) {
			t.Fatalf("after release: err = %v, want context.Canceled", c.Err())
		}
	}
	if len(d.cancels) != 0 {
		t.Fatalf("release left %d cancels", len(d.cancels))
	}
}

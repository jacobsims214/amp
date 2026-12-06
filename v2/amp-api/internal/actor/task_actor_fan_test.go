package actor

import (
	"log/slog"
	"strings"
	"testing"
	"time"
)

// FanAckTimeout must outwait the ProjectActor's own longest child wait, or
// a busy (not stalled) project would get the reply sent before the fan-out.
func TestFanAckTimeoutOutwaitsEpicTier(t *testing.T) {
	if FanAckTimeout <= EpicReplyTimeout {
		t.Fatalf("FanAckTimeout (%s) must exceed EpicReplyTimeout (%s)", FanAckTimeout, EpicReplyTimeout)
	}
	if FanAckTimeout >= forwardTimeout {
		t.Fatalf("FanAckTimeout (%s) must stay under forwardTimeout (%s)", FanAckTimeout, forwardTimeout)
	}
}

// A fan-out the ProjectActor never acknowledges must not leave the caller
// without its reply: replyAfterFan replies once its bound has passed, and
// logs the stall with the task's id.
func TestReplyAfterFanRepliesWhenFanNeverAcked(t *testing.T) {
	var logs syncBuf
	log := slog.New(slog.NewTextHandler(&logs, nil)).With("task_id", 42)
	fan := make(chan ReplySimple, 1) // never acknowledged
	replied := make(chan time.Time, 1)

	start := time.Now()
	replyAfterFan(fan, testChildWait, log, func() { replied <- time.Now() })

	at, err := AwaitWithin(replied, testChildWait+5*time.Second)
	if err != nil {
		t.Fatalf("caller never got its reply: %v", err)
	}
	if took := at.Sub(start); took < testChildWait {
		t.Fatalf("replied after %s, before the %s bound with no ack", took, testChildWait)
	}
	out := logs.String()
	if !strings.Contains(out, "did not acknowledge dependency fan-out") || !strings.Contains(out, "task_id=42") {
		t.Fatalf("missing timeout warning with task_id, got %q", out)
	}
}

// An acknowledged fan-out replies straight away, without waiting out the
// bound or logging a warning.
func TestReplyAfterFanRepliesOnAck(t *testing.T) {
	var logs syncBuf
	log := slog.New(slog.NewTextHandler(&logs, nil))
	fan := make(chan ReplySimple, 1)
	replied := make(chan struct{}, 1)

	replyAfterFan(fan, time.Minute, log, func() { replied <- struct{}{} })
	select {
	case <-replied:
		t.Fatal("replied before the fan-out was acknowledged")
	case <-time.After(50 * time.Millisecond):
	}
	fan <- ReplySimple{}
	if _, err := AwaitWithin(replied, 5*time.Second); err != nil {
		t.Fatalf("no reply after ack: %v", err)
	}
	if out := logs.String(); out != "" {
		t.Fatalf("unexpected log on acked fan-out: %q", out)
	}
}

// No fan-out (nil channel): the reply is sent inline.
func TestReplyAfterFanNilFanRepliesInline(t *testing.T) {
	called := false
	replyAfterFan(nil, time.Minute, slog.Default(), func() { called = true })
	if !called {
		t.Fatal("nil fan must reply synchronously")
	}
}

package actor

import (
	"context"
	"errors"
	"fmt"
	"reflect"
	"time"
)

// ErrNoReply is wrapped into a reply's Err when the caller's context ends
// before the actor answers (a deadline, or the client went away).
var ErrNoReply = errors.New("AMP didn't finish in time")

// Await waits for an actor's reply, or for ctx to end. Every reply type
// carries an Err field; when ctx ends first, Await returns a reply with Err
// set (wrapping ErrNoReply and ctx's error), so callers' existing
// `if reply.Err != nil` handling covers timeouts and cancellations. The
// actor may still process the message afterwards: a write that timed out
// may have happened.
func Await[T any](ctx context.Context, ch <-chan T) T {
	select {
	case r := <-ch:
		return r
	case <-ctx.Done():
		var zero T
		v := reflect.ValueOf(&zero).Elem()
		if f := v.FieldByName("Err"); f.IsValid() && f.CanSet() && f.Type() == reflect.TypeOf((*error)(nil)).Elem() {
			f.Set(reflect.ValueOf(fmt.Errorf("%w (%v): it may still complete, so check before retrying a change", ErrNoReply, ctx.Err())))
		}
		return zero
	}
}

// Child-reply deadlines, tiered so every parent outwaits the child it is
// waiting on (AMP #6175). Actor loops have no request context, so without a
// deadline a stalled child would wedge its parent forever; but a deadline
// shorter than the child's own bounded work turns a slow-but-successful write
// into a reported ErrNoReply (that callers may retry into a duplicate), and
// equal deadlines at two levels let the outer one fire first and hide the
// inner, more specific "story N did not answer" error.
//
// Each tier is the tier below plus a 5s margin:
//
//	RepoCallTimeout (20s) < TaskReplyTimeout (25s) < StoryReplyTimeout (30s) < EpicReplyTimeout (35s)
//
// All stay below forwardTimeout (60s, remote.go) and Envoy's 60s /api route
// timeout, so the API still answers with the actor's error rather than a
// gateway timeout.
const (
	// TaskReplyTimeout bounds a StoryActor's wait on a TaskActor (awaitTask).
	// A task handles a message with at most one bounded repo call at a time.
	TaskReplyTimeout = RepoCallTimeout + 5*time.Second
	// StoryReplyTimeout bounds an EpicActor's wait on a StoryActor (awaitStory).
	StoryReplyTimeout = TaskReplyTimeout + 5*time.Second
	// EpicReplyTimeout bounds a ProjectActor's wait on an EpicActor (awaitEpic).
	EpicReplyTimeout = StoryReplyTimeout + 5*time.Second
)

// childWait returns override when it is positive (tests shorten waits this
// way), otherwise the tier's default deadline.
func childWait(override, tier time.Duration) time.Duration {
	if override > 0 {
		return override
	}
	return tier
}

// ReplyTimeoutError is returned by AwaitWithin when no reply
// arrived before the deadline. It unwraps to ErrNoReply, so
// errors.Is(err, ErrNoReply) matches it like Await's timeouts.
type ReplyTimeoutError struct {
	After time.Duration
}

func (e *ReplyTimeoutError) Error() string {
	return fmt.Sprintf("no reply from actor after %s", e.After)
}

func (e *ReplyTimeoutError) Unwrap() error { return ErrNoReply }

// AwaitWithin waits up to d for a reply on ch. It returns the reply, or the
// zero value and a *ReplyTimeoutError once d has passed; it never blocks
// longer than d. A d <= 0 means TaskReplyTimeout. The child may still
// process the message afterwards, so a timed-out write may have happened.
// Reply channels should be buffered (cap 1) so a late reply doesn't block
// the child.
func AwaitWithin[T any](ch <-chan T, d time.Duration) (T, error) {
	if d <= 0 {
		d = TaskReplyTimeout
	}
	t := time.NewTimer(d)
	defer t.Stop()
	select {
	case r := <-ch:
		return r, nil
	case <-t.C:
		var zero T
		return zero, &ReplyTimeoutError{After: d}
	}
}

// RepoCallTimeout bounds each repository call an actor makes while handling
// a message. Actor loops have no request context, so without a deadline a
// stalled query would wedge the actor (and every caller awaiting it). It sits
// under the pool's 30s statement_timeout so the actor gives up first.
const RepoCallTimeout = 20 * time.Second

// repoDeadlines hands out deadline-bound contexts for the repository calls an
// actor makes while handling one message, and cancels them all once the
// message is done. Each call gets its own RepoCallTimeout, so time spent
// waiting on child actors earlier in the message doesn't eat into a later
// write's budget. It is used only from the actor's own goroutine (Receive),
// so it needs no locking; the zero value is ready to use.
type repoDeadlines struct {
	cancels []context.CancelFunc
}

// ctx returns a context that expires after RepoCallTimeout.
func (d *repoDeadlines) ctx() context.Context {
	ctx, cancel := context.WithTimeout(context.Background(), RepoCallTimeout)
	d.cancels = append(d.cancels, cancel)
	return ctx
}

// release cancels every context handed out since the last release. Receive
// defers it, so contexts never outlive the message they were made for.
func (d *repoDeadlines) release() {
	for _, cancel := range d.cancels {
		cancel()
	}
	d.cancels = d.cancels[:0]
}

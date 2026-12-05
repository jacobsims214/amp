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

// ChildReplyTimeout is how long a parent actor waits for a child actor's
// reply before giving up (AwaitChild). Actor loops have no request context,
// so without a deadline a stalled child would wedge its parent forever.
const ChildReplyTimeout = 10 * time.Second

// ReplyTimeoutError is returned by AwaitWithin/AwaitChild when no reply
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
// longer than d. A d <= 0 means ChildReplyTimeout. The child may still
// process the message afterwards, so a timed-out write may have happened.
// Reply channels should be buffered (cap 1) so a late reply doesn't block
// the child.
func AwaitWithin[T any](ch <-chan T, d time.Duration) (T, error) {
	if d <= 0 {
		d = ChildReplyTimeout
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

// AwaitChild waits for a child actor's reply for at most ChildReplyTimeout.
func AwaitChild[T any](ch <-chan T) (T, error) {
	return AwaitWithin(ch, ChildReplyTimeout)
}

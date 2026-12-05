package actor

import (
	"errors"
	"fmt"
	"log/slog"
	"reflect"
	"runtime/debug"

	"github.com/asynkron/protoactor-go/actor"
)

// ErrActorPanic is wrapped into the reply's Err when an actor panicked while
// handling the message, so callers can tell a crash from an ordinary failure
// with errors.Is.
var ErrActorPanic = errors.New("AMP hit an internal error handling this request")

var errorType = reflect.TypeOf((*error)(nil)).Elem()

// RecoverMiddleware returns a protoactor receiver middleware that recovers a
// panic in the actor's Receive. It logs the panic with the stack, the actor's
// type and PID, and the message type. When the message carries a reply
// channel (a ReplyCh field whose element type has an `Err error` field, as
// every request in messages.go does), it sends a reply with Err wrapping
// ErrActorPanic, so the caller gets an answer instead of waiting on a message
// that was dropped.
//
// The reply is sent without blocking: reply channels are buffered (cap 1), so
// the send succeeds unless the handler had already replied before panicking,
// in which case the caller has its answer and nothing more is sent.
//
// Recovering keeps the actor running rather than escalating to its
// supervisor; the panicking message's partial work is not rolled back.
// A nil log means slog.Default().
func RecoverMiddleware(log *slog.Logger) actor.ReceiverMiddleware {
	if log == nil {
		log = slog.Default()
	}
	return func(next actor.ReceiverFunc) actor.ReceiverFunc {
		return func(c actor.ReceiverContext, env *actor.MessageEnvelope) {
			defer func() {
				r := recover()
				if r == nil {
					return
				}
				var msg any
				if env != nil {
					msg = env.Message
				}
				actorType, actorID := "unknown", ""
				if c != nil {
					if a := c.Actor(); a != nil {
						actorType = fmt.Sprintf("%T", a)
					}
					if self := c.Self(); self != nil {
						actorID = self.String()
					}
				}
				replied := replyPanic(msg, r)
				log.Error("actor panicked handling message",
					"actor_type", actorType,
					"actor_id", actorID,
					"message_type", fmt.Sprintf("%T", msg),
					"panic", fmt.Sprint(r),
					"error_replied", replied,
					"stack", string(debug.Stack()),
				)
			}()
			next(c, env)
		}
	}
}

// replyPanic sends an error reply on msg's ReplyCh, if it has one. It reports
// whether a reply was sent.
func replyPanic(msg any, panicVal any) bool {
	v := reflect.ValueOf(msg)
	for v.IsValid() && v.Kind() == reflect.Pointer {
		if v.IsNil() {
			return false
		}
		v = v.Elem()
	}
	if !v.IsValid() || v.Kind() != reflect.Struct {
		return false
	}
	ch := v.FieldByName("ReplyCh")
	if !ch.IsValid() || ch.Kind() != reflect.Chan || ch.IsNil() || ch.Type().ChanDir()&reflect.SendDir == 0 {
		return false
	}
	reply := reflect.New(ch.Type().Elem()).Elem()
	if reply.Kind() != reflect.Struct {
		return false
	}
	errField := reply.FieldByName("Err")
	if !errField.IsValid() || !errField.CanSet() || errField.Type() != errorType {
		return false
	}
	errField.Set(reflect.ValueOf(fmt.Errorf("%w: %v", ErrActorPanic, panicVal)))
	return trySend(ch, reply)
}

// trySend is a non-blocking send that also survives a closed channel, so the
// recovery path itself can never panic.
func trySend(ch, v reflect.Value) (sent bool) {
	defer func() {
		if recover() != nil {
			sent = false
		}
	}()
	return ch.TrySend(v)
}

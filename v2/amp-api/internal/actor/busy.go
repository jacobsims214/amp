package actor

import (
	"sync/atomic"
	"time"

	"github.com/asynkron/protoactor-go/actor"
)

// WedgeAfter is how long one message may stay in progress in a project
// actor before /health/deep calls the actor wedged and fails liveness
// (AMP #6177). Every wait an actor makes while handling a message is
// bounded, so a message that runs this long is stuck, not slow:
//
//   - each repository call is bounded by RepoCallTimeout (20s);
//   - each wait on a child actor is bounded by ChildReplyTimeout (10s), and
//     after #6175 by tiered deadlines of up to ~35s for project -> epic (the
//     tier already covers the epic -> story -> task chain beneath it);
//   - a heavy handler (collectAllTasks, MsgReset, MsgDeleteStory) is a load,
//     child waits and writes: about 20s + 35s + 20s = 75s for one chain.
//
// WedgeAfter is 4x that chain. A handler that loops over every epic can only
// pass it when many children each time out in turn, which is itself a wedge
// below it. A ping that waits behind long messages in the mailbox is no
// longer a wedge signal at all: /health/deep reports it as slow only.
const WedgeAfter = 5 * time.Minute

// busyMiddleware stamps since with the time the message now being handled
// started (UnixNano from now), and clears it to 0 when Receive returns,
// panicking or not. An idle actor's stamp is 0.
func busyMiddleware(since *atomic.Int64, now func() time.Time) actor.ReceiverMiddleware {
	return func(next actor.ReceiverFunc) actor.ReceiverFunc {
		return func(c actor.ReceiverContext, env *actor.MessageEnvelope) {
			since.Store(now().UnixNano())
			defer since.Store(0)
			next(c, env)
		}
	}
}

// BusyLoaded returns, for each project actor running on this replica that is
// handling a message right now, how long that message has been in progress.
// Idle actors are left out. Like PingLoaded it only reads state: it sends
// nothing and never spawns, wakes or stamps a project as used, so it can't
// keep a project from passivating. Used by /health/deep (AMP #6177).
func (r *Registry) BusyLoaded() map[int]time.Duration {
	now := r.now().UnixNano()
	r.mu.RLock()
	defer r.mu.RUnlock()
	out := map[int]time.Duration{}
	for id := range r.actors {
		b, ok := r.busy[id]
		if !ok {
			continue
		}
		if since := b.Load(); since != 0 {
			out[id] = time.Duration(max(now-since, 0))
		}
	}
	return out
}

package actor

import (
	"sync"
	"time"

	"github.com/asynkron/protoactor-go/actor"
)

// PingLoaded pings every project actor currently running on this replica and
// waits at most timeout for each (in parallel). It returns, per project, nil
// for an actor that answered and an error wrapping ErrNoReply for one that
// didn't. It only looks at actors already loaded: it never spawns, wakes or
// routes to a project, so a liveness probe can't start (or un-passivate)
// actors. Used by /health/deep (AMP #6150).
func (r *Registry) PingLoaded(timeout time.Duration) map[int]error {
	r.mu.RLock()
	loaded := make(map[int]*actor.PID, len(r.actors))
	for id, pid := range r.actors {
		loaded[id] = pid
	}
	r.mu.RUnlock()

	out := make(map[int]error, len(loaded))
	var (
		mu sync.Mutex
		wg sync.WaitGroup
	)
	for id, pid := range loaded {
		wg.Add(1)
		go func(id int, pid *actor.PID) {
			defer wg.Done()
			reply := make(chan ReplySimple, 1) // buffered: a late answer doesn't block the actor
			r.system.Root.Send(pid, &MsgPing{ReplyCh: reply})
			res, err := AwaitWithin(reply, timeout)
			if err == nil {
				err = res.Err
			}
			mu.Lock()
			out[id] = err
			mu.Unlock()
		}(id, pid)
	}
	wg.Wait()
	return out
}

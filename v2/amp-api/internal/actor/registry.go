package actor

import (
	"context"
	"fmt"
	"log/slog"
	"sync"
	"sync/atomic"
	"time"

	"github.com/asynkron/protoactor-go/actor"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/hub"
	"github.com/simstech/amp-api/internal/repository"
)

// Registry maps project IDs to their running ProjectActor PIDs.
// It creates actors on first access (lazy init) and keeps them alive while
// they are used — the supervisor restarts any that crash. A project left
// alone for PassivateAfter is passivated (see PassivateIdle): its actor tree
// and router stop and leave the maps, and the next access starts them again
// from Postgres.
//
// Across replicas (EnableCluster), a project's actors run only on the
// replica that owns it, and Get returns a router that finds them (see
// remote.go).
type Registry struct {
	mu     sync.RWMutex
	system *actor.ActorSystem
	actors map[int]*actor.PID // project actors running here
	repo   *repository.Repo
	hub    *hub.Hub

	place   Placement          // nil: a single replica runs every project
	routers map[int]*actor.PID // project → its router (with place)
	owners  map[int]string     // project → its owner's address, when not here
	spawns  int                // names restarted project actors uniquely

	// used is when each project's actor or router was last handed out, in
	// UnixNano. Entries are added under the write lock and stamped under the
	// read lock, so PassivateIdle (write lock) never stops a PID that a Get
	// running at the same moment is about to return.
	used map[int]*atomic.Int64
	now  func() time.Time // the clock; tests move it

	// busy is, per project actor running here, when the message it is
	// handling started (UnixNano), or 0 while it is idle. busyMiddleware
	// writes it from the actor's goroutine; BusyLoaded reads it for
	// /health/deep (AMP #6177).
	busy map[int]*atomic.Int64

	touchWait time.Duration                   // Touch's deadline; 0 means TouchTimeout (tests shorten it)
	newActor  func(projectID int) actor.Actor // nil: NewProjectActor (tests swap it)
}

// PassivateAfter is how long a project goes unused before its actors are
// stopped and dropped from the registry. Without it every project ever
// touched would stay in memory until the process restarts.
const PassivateAfter = 30 * time.Minute

// TouchTimeout is how long Touch waits for a project actor to answer its
// ping. The scheduled-ticket loop touches projects one after another, so an
// unbounded wait on one stuck project would stall every project behind it.
// A ping does no repo work, so it stays well under the child-reply tiers.
const TouchTimeout = 10 * time.Second

func NewRegistry(system *actor.ActorSystem, repo *repository.Repo, h *hub.Hub) *Registry {
	return &Registry{
		system:  system,
		actors:  make(map[int]*actor.PID),
		repo:    repo,
		hub:     h,
		routers: make(map[int]*actor.PID),
		owners:  make(map[int]string),
		used:    make(map[int]*atomic.Int64),
		busy:    make(map[int]*atomic.Int64),
		now:     time.Now,
	}
}

// stampRLocked records that projectID's actor or router was just used.
// r.mu must be held, for reading at least; projects without an entry (only
// ones a test put in the maps by hand) are never passivated.
func (r *Registry) stampRLocked(projectID int) {
	if u, ok := r.used[projectID]; ok {
		u.Store(r.now().UnixNano())
	}
}

// stampLocked is stampRLocked that also adds the entry; r.mu must be held
// for writing.
func (r *Registry) stampLocked(projectID int) {
	u, ok := r.used[projectID]
	if !ok {
		u = new(atomic.Int64)
		r.used[projectID] = u
	}
	u.Store(r.now().UnixNano())
}

// PassivateIdle stops every project whose actor and router haven't been used
// for idle: their actor tree (the project actor and its epic, story and task
// children) and router stop, and the project leaves actors, routers, owners
// and used. It returns how many projects it passivated.
//
// The next Get, Send or Touch for a passivated project starts it again, with
// its state loaded from Postgres. Across replicas the owner keeps its claim
// in project_owners: the next message for the project, sent from any
// replica, reaches the owner (route or InternalHandler), which adopts it
// again. Other replicas forget their cached owner along with the router, so
// they ask the database again and can take the project over if its owner
// has gone.
func (r *Registry) PassivateIdle(idle time.Duration) int {
	cutoff := r.now().Add(-idle).UnixNano()
	var stop []*actor.PID
	var ids []int

	r.mu.Lock()
	for id, u := range r.used {
		if u.Load() > cutoff {
			continue
		}
		if pid, ok := r.actors[id]; ok {
			stop = append(stop, pid)
			delete(r.actors, id)
		}
		if pid, ok := r.routers[id]; ok {
			stop = append(stop, pid)
			delete(r.routers, id)
		}
		delete(r.owners, id)
		delete(r.used, id)
		delete(r.busy, id)
		ids = append(ids, id)
	}
	r.mu.Unlock()

	// Stopping is asynchronous; respawned actors get new names (spawnLocked,
	// routerPID), so a project used again at once doesn't wait for this.
	for _, pid := range stop {
		r.system.Root.Stop(pid)
	}
	if len(ids) > 0 {
		slog.Info("passivated idle projects", "count", len(ids), "project_ids", ids, "idle_for", idle)
	}
	return len(ids)
}

// RunPassivation calls PassivateIdle(idle) periodically until ctx ends.
func (r *Registry) RunPassivation(ctx context.Context, idle time.Duration) {
	every := max(idle/10, time.Second)
	tick := time.NewTicker(every)
	defer tick.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-tick.C:
			r.PassivateIdle(idle)
		}
	}
}

// actorProps builds the Props every AMP actor (project, epic, story, task,
// and the cluster router) is spawned with: the producer plus
// RecoverMiddleware, so a panic in Receive is logged and answered with an
// error reply instead of leaving the caller waiting on a dropped message.
func actorProps(producer actor.Producer) *actor.Props {
	return actor.PropsFromProducer(producer,
		actor.WithReceiverMiddleware(RecoverMiddleware(nil)))
}

// System exposes the underlying ActorSystem for callers that need to Send messages directly.
func (r *Registry) System() *actor.ActorSystem { return r.system }

// Get returns the PID to send a project's messages to, creating its actor
// if it doesn't exist. Across replicas it is the project's router.
func (r *Registry) Get(projectID int) (*actor.PID, error) {
	r.mu.RLock()
	clustered := r.place != nil
	r.mu.RUnlock()
	if clustered {
		return r.routerPID(projectID)
	}

	r.mu.RLock()
	pid, ok := r.actors[projectID]
	if ok {
		r.stampRLocked(projectID)
	}
	r.mu.RUnlock()
	if ok {
		return pid, nil
	}

	r.mu.Lock()
	defer r.mu.Unlock()

	// Double-check after acquiring write lock.
	if pid, ok = r.actors[projectID]; ok {
		r.stampLocked(projectID)
		return pid, nil
	}
	return r.spawnLocked(projectID)
}

// spawnLocked starts a project's actor; r.mu must be held.
func (r *Registry) spawnLocked(projectID int) (*actor.PID, error) {
	// The project actor also records when its current message started, so
	// /health/deep can tell a wedged actor from a busy one (AMP #6177).
	// Each spawn gets its own stamp: an old actor still stopping can't
	// clear or set the new one's.
	busy := new(atomic.Int64)
	props := actor.PropsFromProducer(func() actor.Actor {
		if r.newActor != nil {
			return r.newActor(projectID)
		}
		return NewProjectActor(projectID, r.repo, r.hub)
	}, actor.WithReceiverMiddleware(busyMiddleware(busy, r.now), RecoverMiddleware(nil)))

	// Every spawn gets a fresh name: a project whose actor was stopped
	// (passivated, or its replica lost and regained it) may be started again
	// while the old one is still shutting down.
	r.spawns++
	name := fmt.Sprintf("project-%d-%d", projectID, r.spawns)
	pid, err := r.system.Root.SpawnNamed(props, name)
	if err != nil {
		return nil, fmt.Errorf("spawn project actor %d: %w", projectID, err)
	}

	r.actors[projectID] = pid
	r.busy[projectID] = busy
	r.stampLocked(projectID)
	return pid, nil
}

// Touch makes sure the project's actor is running somewhere (e.g. so its
// scheduled tickets unblock on time) and waits until it answers, for at
// most TouchTimeout. A project that doesn't answer in time is logged and
// returned as an error wrapping ErrNoReply, so the caller can move on to the
// next project instead of waiting forever.
func (r *Registry) Touch(projectID int) error {
	reply := make(chan ReplySimple, 1) // buffered: a late answer doesn't block the actor
	if err := r.Send(projectID, &MsgPing{ReplyCh: reply}); err != nil {
		return err
	}
	wait := r.touchWait
	if wait <= 0 {
		wait = TouchTimeout
	}
	res, err := AwaitWithin(reply, wait)
	if err != nil {
		slog.Warn("project actor didn't answer a ping in time", "project_id", projectID, "after", wait)
		return fmt.Errorf("touch project %d: %w", projectID, err)
	}
	return res.Err
}

// Publish sends an event to the UI's live stream (and webhooks and the other
// replicas) through the hub the project actors use. Service methods that
// change something outside an actor publish here, so every entry point (REST,
// MCP) gets the same event.
func (r *Registry) Publish(evt domain.Event) {
	if r == nil || r.hub == nil {
		return
	}
	r.hub.Publish(evt)
}

// Send delivers a message to the project actor and returns immediately.
// Use this for fire-and-forget. For request/reply use Ask().
func (r *Registry) Send(projectID int, msg interface{}) error {
	pid, err := r.Get(projectID)
	if err != nil {
		return err
	}
	r.system.Root.Send(pid, msg)
	return nil
}

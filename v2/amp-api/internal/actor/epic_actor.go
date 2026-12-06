package actor

import (
	"errors"
	"fmt"
	"log/slog"
	"time"

	"github.com/asynkron/protoactor-go/actor"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/hub"
	"github.com/simstech/amp-api/internal/repository"
)

// EpicActor owns one epic's state machine and supervises its StoryActors.
//
// Responsibilities:
//   - Spawns and supervises one StoryActor per story
//   - Routes story/task-targeted messages to the right StoryActor
//   - Tracks which stories are complete to drive epic state rollup
//   - Fans MsgDepCompleted to all child StoryActors (for cross-story unblocking)
//   - Notifies parent ProjectActor when epic transitions state
type EpicActor struct {
	dl          repoDeadlines // deadline-bound contexts for this message's repo calls
	childWait   time.Duration // wait on a story actor's reply; 0 means StoryReplyTimeout (tests shorten it)
	epic        domain.Epic
	stories     map[int]*actor.PID // story_id → StoryActor PID
	storyStates map[int]domain.StoryState
	taskToStory map[int]int // task_id → story_id for O(1) routing
	projectPID  *actor.PID  // parent ProjectActor
	repo        *repository.Repo
	hub         *hub.Hub
	log         *slog.Logger
}

func NewEpicActor(
	epic domain.Epic,
	projectPID *actor.PID,
	repo *repository.Repo,
	h *hub.Hub,
) actor.Actor {
	return &EpicActor{
		epic:        epic,
		stories:     make(map[int]*actor.PID),
		storyStates: make(map[int]domain.StoryState),
		taskToStory: make(map[int]int),
		projectPID:  projectPID,
		repo:        repo,
		hub:         h,
		log:         slog.Default().With("actor", "epic", "epic_id", epic.ID, "project_id", epic.ProjectID),
	}
}

func (a *EpicActor) Receive(ctx actor.Context) {
	defer a.dl.release()
	switch msg := ctx.Message().(type) {

	case *actor.Started:
		a.loadAndSpawnStories(ctx)

	case *MsgCreateStory:
		story, err := a.handleCreateStory(ctx, msg.Req)
		msg.ReplyCh <- ReplyCreateStory{Story: story, Err: err}

	case *MsgGetStory:
		pid, ok := a.stories[msg.StoryID]
		if !ok {
			msg.ReplyCh <- ReplyGetStory{Err: fmt.Errorf("story %d not found in epic %d", msg.StoryID, a.epic.ID)}
			return
		}
		replyCh := make(chan ReplyGetStory, 1)
		ctx.Send(pid, &MsgGetStory{StoryID: msg.StoryID, ReplyCh: replyCh})
		reply, err := awaitStory(a, replyCh, msg.StoryID, "MsgGetStory")
		if err != nil {
			reply = ReplyGetStory{Err: err}
		}
		msg.ReplyCh <- reply

	case *MsgUpdateStory:
		pid, ok := a.stories[msg.Req.StoryID]
		if !ok {
			msg.ReplyCh <- ReplySimple{Err: fmt.Errorf("story %d not found in epic %d", msg.Req.StoryID, a.epic.ID)}
			return
		}
		replyCh := make(chan ReplySimple, 1)
		ctx.Send(pid, &MsgUpdateStory{Req: msg.Req, ReplyCh: replyCh})
		reply, err := awaitStory(a, replyCh, msg.Req.StoryID, "MsgUpdateStory")
		if err != nil {
			reply = ReplySimple{Err: err}
		}
		msg.ReplyCh <- reply

	case *MsgListEpicTasks:
		tasks, err := a.collectAllTasks(ctx)
		if err != nil {
			msg.ReplyCh <- ReplyListTasks{Err: err}
			return
		}
		msg.ReplyCh <- ReplyListTasks{Tasks: tasks}

	case *MsgCreateTask:
		pid, ok := a.stories[msg.Req.StoryID]
		if !ok {
			msg.ReplyCh <- ReplyCreateTask{Err: fmt.Errorf("story %d not found in epic %d", msg.Req.StoryID, a.epic.ID)}
			return
		}
		replyCh := make(chan ReplyCreateTask, 1)
		ctx.Send(pid, &MsgCreateTask{Req: msg.Req, ReplyCh: replyCh})
		reply, err := awaitStory(a, replyCh, msg.Req.StoryID, "MsgCreateTask")
		if err != nil {
			reply = ReplyCreateTask{Err: err}
		}
		if reply.Err == nil && reply.Task != nil {
			// Register new task in routing index.
			a.taskToStory[reply.Task.ID] = msg.Req.StoryID
		}
		msg.ReplyCh <- reply

	case *MsgGetTask:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgDispatchTask:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgClaimStart:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgReturnTask:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgCompleteTask:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgAssignTask:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgBlockTask:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgUpdateTask:
		a.routeToStory(ctx, msg.Req.TaskID, msg)

	case *MsgSetTaskState:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgSetTaskStartAt:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgMarkDecisionDoc:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgApproveTask:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgSetMergeState:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgAddComment:
		a.routeToStory(ctx, msg.Req.TaskID, msg)

	case *MsgGetComments:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgDeleteTask:
		a.routeToStory(ctx, msg.TaskID, msg)
		delete(a.taskToStory, msg.TaskID)

	case *MsgSetTaskDeps:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgReconcileDeps:
		a.routeToStory(ctx, msg.TaskID, msg)

	case *MsgRestoreStory:
		if _, ok := a.stories[msg.StoryID]; ok {
			msg.ReplyCh <- ReplySimple{}
			return
		}
		st, err := a.repo.GetStory(a.dl.ctx(), msg.StoryID)
		if err != nil {
			msg.ReplyCh <- ReplySimple{Err: fmt.Errorf("load restored story %d: %w", msg.StoryID, err)}
			return
		}
		a.stories[st.ID] = a.spawnStoryActor(ctx, *st)
		a.storyStates[st.ID] = st.State
		msg.ReplyCh <- ReplySimple{}

	case *MsgAdoptTask:
		pid, ok := a.stories[msg.StoryID]
		if !ok {
			msg.ReplyCh <- ReplyGetTask{Err: fmt.Errorf("story %d not found in epic %d", msg.StoryID, a.epic.ID)}
			return
		}
		replyCh := make(chan ReplyGetTask, 1)
		ctx.Send(pid, &MsgAdoptTask{TaskID: msg.TaskID, StoryID: msg.StoryID, ReplyCh: replyCh})
		reply, err := awaitStory(a, replyCh, msg.StoryID, "MsgAdoptTask")
		if err != nil {
			reply = ReplyGetTask{Err: err}
		}
		if reply.Err == nil {
			a.taskToStory[msg.TaskID] = msg.StoryID
		}
		msg.ReplyCh <- reply

	case *MsgAdoptStory:
		s, err := a.repo.GetStory(a.dl.ctx(), msg.StoryID)
		if err != nil {
			msg.ReplyCh <- ReplyAdoptStory{Err: fmt.Errorf("load moved story %d: %w", msg.StoryID, err)}
			return
		}
		ids, err := a.repo.TaskIDsInStories(a.dl.ctx(), []int{s.ID})
		if err != nil {
			msg.ReplyCh <- ReplyAdoptStory{Err: err}
			return
		}
		a.stories[s.ID] = a.spawnStoryActor(ctx, *s) // loads its tasks as it starts
		a.storyStates[s.ID] = s.State
		for _, id := range ids {
			a.taskToStory[id] = s.ID
		}
		msg.ReplyCh <- ReplyAdoptStory{TaskIDs: ids}

	case *MsgDepCompleted:
		// Fan out to all child StoryActors.
		for _, pid := range a.stories {
			ctx.Send(pid, msg)
		}

	case *MsgTaskDispatched:
		// A task in this epic was dispatched — roll up epic state.
		a.onTaskDispatched(ctx)

	case *MsgStoryCompleted:
		a.storyStates[msg.StoryID] = domain.StoryStateCompleted
		a.rollupState(ctx)

	case *MsgDeleteEpic:
		// Stop all children.
		for storyID, pid := range a.stories {
			ctx.Stop(pid)
			delete(a.stories, storyID)
		}
		a.storyStates = make(map[int]domain.StoryState)
		msg.ReplyCh <- ReplySimple{}

	case *MsgUpdateEpic:
		clr, err := domain.ParseClears(msg.Req.Clear, domain.EpicClearable)
		if err != nil {
			msg.ReplyCh <- ReplySimple{Err: err}
			return
		}
		if err := a.repo.UpdateEpic(a.dl.ctx(), msg.Req); err != nil {
			msg.ReplyCh <- ReplySimple{Err: fmt.Errorf("update epic: %w", err)}
			return
		}
		if msg.Req.Metadata != nil {
			meta, err := a.repo.MergeMetadata(a.dl.ctx(), "epic", msg.Req.EpicID, msg.Req.Metadata)
			if err != nil {
				msg.ReplyCh <- ReplySimple{Err: err}
				return
			}
			a.epic.Metadata = meta
		}
		if msg.Req.Name != "" {
			a.epic.Name = msg.Req.Name
		}
		a.epic.Description = clr.Apply("description", msg.Req.Description, a.epic.Description)
		if msg.Req.Priority != "" {
			a.epic.Priority = msg.Req.Priority
		}
		msg.ReplyCh <- ReplySimple{}

	case *MsgDeleteStory:
		pid, ok := a.stories[msg.StoryID]
		if !ok {
			msg.ReplyCh <- ReplySimple{}
			return
		}
		replyCh := make(chan ReplySimple, 1)
		ctx.Send(pid, &MsgDeleteStory{StoryID: msg.StoryID, ReplyCh: replyCh})
		// A stalled story is still stopped and unindexed; the timeout is reported.
		_, delErr := awaitStory(a, replyCh, msg.StoryID, "MsgDeleteStory")
		ctx.Stop(pid)
		delete(a.stories, msg.StoryID)
		delete(a.storyStates, msg.StoryID)
		// Clean up taskToStory entries for this story's tasks.
		for taskID, storyID := range a.taskToStory {
			if storyID == msg.StoryID {
				delete(a.taskToStory, taskID)
			}
		}
		msg.ReplyCh <- ReplySimple{Err: delErr}

	case *MsgReset:
		// A stalled story is still stopped; its timeout is reported in the reply.
		var timeouts []error
		for storyID, pid := range a.stories {
			replyCh := make(chan ReplySimple, 1)
			ctx.Send(pid, &MsgReset{ReplyCh: replyCh})
			if _, err := awaitStory(a, replyCh, storyID, "MsgReset"); err != nil {
				timeouts = append(timeouts, err)
			}
			ctx.Stop(pid)
			delete(a.stories, storyID)
		}
		a.storyStates = make(map[int]domain.StoryState)
		a.taskToStory = make(map[int]int)
		if len(timeouts) > 0 {
			msg.ReplyCh <- ReplySimple{Err: fmt.Errorf("reset epic %d: %w", a.epic.ID, errors.Join(timeouts...))}
			return
		}
		msg.ReplyCh <- ReplySimple{}
	}
}

// ---- Helpers ----

func (a *EpicActor) loadAndSpawnStories(ctx actor.Context) {
	stories, err := a.repo.ListStories(a.dl.ctx(), a.epic.ID)
	if err != nil {
		a.log.Error("failed to load stories", "err", err)
		return
	}
	for _, s := range stories {
		pid := a.spawnStoryActor(ctx, s)
		a.stories[s.ID] = pid
		a.storyStates[s.ID] = s.State
	}
	// Build task→story index from DB (one cheap query per epic on startup).
	taskIDs, err := a.repo.ListTaskIDsByEpic(a.dl.ctx(), a.epic.ID)
	if err != nil {
		a.log.Error("failed to load task IDs", "err", err)
		return
	}
	for taskID, storyID := range taskIDs {
		a.taskToStory[taskID] = storyID
	}
	a.log.Info("loaded stories", "count", len(stories), "tasks", len(taskIDs))
}

func (a *EpicActor) spawnStoryActor(ctx actor.Context, s domain.Story) *actor.PID {
	props := actorProps(func() actor.Actor {
		return NewStoryActor(s, ctx.Self(), a.projectPID, a.repo, a.hub)
	})
	name := fmt.Sprintf("epic-%d-story-%d", a.epic.ID, s.ID)
	pid, err := ctx.SpawnNamed(props, name)
	if err != nil {
		pid = ctx.ActorSystem().NewLocalPID(name)
		a.log.Warn("story actor already exists, reusing pid", "story_id", s.ID)
	}
	return pid
}

func (a *EpicActor) handleCreateStory(ctx actor.Context, req domain.CreateStoryRequest) (*domain.Story, error) {
	story, err := a.repo.CreateStory(a.dl.ctx(), req)
	if err != nil {
		return nil, fmt.Errorf("db create story: %w", err)
	}
	pid := a.spawnStoryActor(ctx, *story)
	a.stories[story.ID] = pid
	a.storyStates[story.ID] = story.State

	a.hub.Publish(domain.Event{
		Type:      domain.EventStoryCreated,
		ProjectID: a.epic.ProjectID,
		Payload:   story,
		At:        time.Now(),
	})
	a.log.Info("story created", "story_id", story.ID)
	return story, nil
}

// routeToStory routes a task-targeted message to the correct StoryActor using O(1) lookup.
func (a *EpicActor) routeToStory(ctx actor.Context, taskID int, msg interface{}) {
	storyID, ok := a.taskToStory[taskID]
	if !ok {
		a.log.Warn("task not found in routing index, broadcasting to all stories", "task_id", taskID)
		// Fallback: broadcast — the correct story will handle it.
		for _, pid := range a.stories {
			ctx.Send(pid, msg)
		}
		return
	}
	pid, ok := a.stories[storyID]
	if !ok {
		a.log.Error("story pid not found", "story_id", storyID, "task_id", taskID)
		return
	}
	ctx.Send(pid, msg)
}

// collectAllTasks gathers every story's tasks. A stalled story makes it fail
// rather than return a silently incomplete list.
func (a *EpicActor) collectAllTasks(ctx actor.Context) ([]domain.Task, error) {
	var out []domain.Task
	for storyID, pid := range a.stories {
		replyCh := make(chan ReplyListTasks, 1)
		ctx.Send(pid, &MsgListStoryTasks{ReplyCh: replyCh})
		reply, err := awaitStory(a, replyCh, storyID, "MsgListStoryTasks")
		if err != nil {
			return nil, fmt.Errorf("list epic %d tasks: %w", a.epic.ID, err)
		}
		if reply.Err == nil {
			out = append(out, reply.Tasks...)
		}
	}
	return out, nil
}

// awaitStory waits (bounded by StoryReplyTimeout) for a StoryActor's reply to
// msgName. On timeout it logs which story and message stalled and returns an
// error naming them that still matches errors.Is(err, ErrNoReply).
func awaitStory[T any](a *EpicActor, ch <-chan T, storyID int, msgName string) (T, error) {
	wait := childWait(a.childWait, StoryReplyTimeout)
	r, err := AwaitWithin(ch, wait)
	if err != nil {
		a.log.Error("story actor did not reply in time", "story_id", storyID, "msg", msgName, "timeout", wait)
		return r, fmt.Errorf("story %d did not answer %s: %w", storyID, msgName, err)
	}
	return r, nil
}

func (a *EpicActor) onTaskDispatched(ctx actor.Context) {
	if a.epic.State == domain.EpicStateInProgress || a.epic.State == domain.EpicStateCompleted {
		return
	}
	a.epic.State = domain.EpicStateInProgress
	if err := a.repo.SetEpicState(a.dl.ctx(), a.epic.ID, domain.EpicStateInProgress); err != nil {
		a.log.Error("failed to persist epic in_progress", "err", err)
		return
	}
	a.hub.Publish(domain.Event{
		Type:      domain.EventEpicStateChanged,
		ProjectID: a.epic.ProjectID,
		Payload:   a.epic,
		At:        time.Now(),
	})
	a.log.Info("epic moved to in_progress")
	ctx.Send(a.projectPID, &MsgTaskDispatched{TaskID: 0})
}

func (a *EpicActor) rollupState(ctx actor.Context) {
	if len(a.storyStates) == 0 {
		return
	}
	allComplete := true
	for _, s := range a.storyStates {
		if s != domain.StoryStateCompleted {
			allComplete = false
			break
		}
	}
	if !allComplete || a.epic.State == domain.EpicStateCompleted {
		return
	}

	a.epic.State = domain.EpicStateCompleted
	if err := a.repo.SetEpicState(a.dl.ctx(), a.epic.ID, domain.EpicStateCompleted); err != nil {
		a.log.Error("failed to persist epic completed", "err", err)
		return
	}
	a.hub.Publish(domain.Event{
		Type:      domain.EventEpicStateChanged,
		ProjectID: a.epic.ProjectID,
		Payload:   a.epic,
		At:        time.Now(),
	})
	a.log.Info("epic completed")
	ctx.Send(a.projectPID, &MsgEpicCompleted{EpicID: a.epic.ID})
}

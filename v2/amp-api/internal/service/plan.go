package service

import (
	"context"
	"fmt"
	"log/slog"
	"regexp"
	"slices"
	"sort"
	"strings"
	"time"

	"github.com/simstech/amp-api/internal/actor"
	"github.com/simstech/amp-api/internal/authz"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/kb"
	"github.com/simstech/amp-api/internal/repository"
)

// Planning: creating tickets with their dependencies, changing the
// dependency graph and the epic/story structure afterwards, and checking a
// plan. AMP's scheduling is only as good as the dependency graph — a ticket
// with no dependencies is dispatchable immediately, in parallel with every
// other ready ticket — so dependencies are validated on every change and
// missing ones are called out.

// NoDependenciesWarning is returned with a new ticket created without
// dependencies in a project that already has other tickets.
const NoDependenciesWarning = "This ticket has no dependencies, so it is ready to dispatch right now, in parallel with " +
	"every other ready ticket. If it needs another ticket's output (an API, a schema, a design, a fix), add " +
	"dependencies with amp_set_task_dependencies before anything is dispatched. Run amp_check_plan when you " +
	"finish planning."

// ValidateDependencies checks a ticket's proposed dependencies: they exist,
// are in the same project, aren't the ticket itself, and (for an existing
// ticket) don't make a cycle. It returns them de-duplicated and sorted.
func (s *Service) ValidateDependencies(ctx context.Context, projectID, taskID int, deps []int) ([]int, error) {
	seen := map[int]bool{}
	clean := make([]int, 0, len(deps))
	for _, d := range deps {
		if d == taskID && taskID != 0 {
			return nil, authz.BadRequest("task %d can't depend on itself", taskID)
		}
		if !seen[d] {
			seen[d] = true
			clean = append(clean, d)
		}
	}
	sort.Ints(clean)
	infos, err := s.Repo.DepInfos(ctx, clean)
	if err != nil {
		return nil, err
	}
	var missing, elsewhere []string
	for _, d := range clean {
		info, ok := infos[d]
		switch {
		case !ok:
			missing = append(missing, fmt.Sprint(d))
		case info.ProjectID != projectID:
			elsewhere = append(elsewhere, fmt.Sprint(d))
		}
	}
	if len(missing) > 0 {
		return nil, authz.BadRequest("dependency task(s) %s don't exist", strings.Join(missing, ", "))
	}
	if len(elsewhere) > 0 {
		return nil, authz.BadRequest("dependency task(s) %s are in another project; dependencies must be in project %d", strings.Join(elsewhere, ", "), projectID)
	}
	if taskID != 0 && len(clean) > 0 {
		edges, err := s.Repo.ProjectDependencies(ctx, projectID)
		if err != nil {
			return nil, err
		}
		edges[taskID] = clean
		if path := findCycle(edges, taskID); path != nil {
			return nil, authz.BadRequest("that would make a cycle: %s; a ticket can't (indirectly) depend on itself", formatPath(path))
		}
	}
	return clean, nil
}

// findCycle returns a dependency path from start back to start, if any.
func findCycle(edges map[int][]int, start int) []int {
	var path []int
	seen := map[int]bool{}
	var walk func(n int) bool
	walk = func(n int) bool {
		path = append(path, n)
		for _, d := range edges[n] {
			if d == start {
				path = append(path, d)
				return true
			}
			if !seen[d] {
				seen[d] = true
				if walk(d) {
					return true
				}
			}
		}
		path = path[:len(path)-1]
		return false
	}
	if walk(start) {
		return path
	}
	return nil
}

func formatPath(path []int) string {
	parts := make([]string, len(path))
	for i, id := range path {
		parts[i] = fmt.Sprintf("#%d", id)
	}
	return strings.Join(parts, " depends on ")
}

// CreateTask creates a ticket in a story (its epic is the story's), after
// checking its dependencies. The ticket's owner is resolved from ownerRef
// as for ResolveNewTaskOwner. Warnings point out likely planning mistakes.
//
// A human ticket needs its brief (checkHumanBrief); a judgment ticket's ask
// renders its decision doc once the ticket exists. If the doc can't be
// written the ticket is still created, with DecisionDocWarning.
func (s *Service) CreateTask(ctx context.Context, p authz.Principal, req domain.CreateTaskRequest, ownerRef string) (*domain.Task, []string, error) {
	return s.createTask(ctx, p, req, ownerRef, false)
}

// createTask is CreateTask; deferDoc leaves the decision doc to the caller
// (CreateTasks writes docs once the whole batch exists, so a doc lists the
// batch tickets waiting on it).
func (s *Service) createTask(ctx context.Context, p authz.Principal, req domain.CreateTaskRequest, ownerRef string, deferDoc bool) (*domain.Task, []string, error) {
	story, err := s.Repo.GetStory(ctx, req.StoryID)
	if err != nil || story.ProjectID != req.ProjectID {
		return nil, nil, authz.BadRequest("story %d is not in project %d", req.StoryID, req.ProjectID)
	}
	if req.EpicID != 0 && req.EpicID != story.EpicID {
		return nil, nil, authz.BadRequest("story %d belongs to epic %d, not epic %d (epic_id can be left out: it's the story's)", story.ID, story.EpicID, req.EpicID)
	}
	req.EpicID = story.EpicID
	if strings.TrimSpace(req.Name) == "" {
		return nil, nil, authz.BadRequest("name is required")
	}
	if err := s.GuardReceiptsCreate(ctx, p, "story", story.ID, req.Metadata); err != nil {
		return nil, nil, err
	}
	if req.DependencyIDs, err = s.ValidateDependencies(ctx, req.ProjectID, 0, req.DependencyIDs); err != nil {
		return nil, nil, err
	}
	if req.Performer, req.HumanReason, err = domain.NormalizePerformer(req.Performer, req.HumanReason); err != nil {
		return nil, nil, authz.BadRequest("%v", err)
	}
	if err := s.checkHumanBrief(p, req.Performer, req.Description, req.AcceptanceCriteria, req.HumanReason, req.Ask, ""); err != nil {
		return nil, nil, err
	}
	if err := domain.CheckDecideBy(req.Performer, req.DecideBy); err != nil {
		return nil, nil, authz.BadRequest("%v", err)
	}
	if err := s.checkSuggestedDecideBy(p, nil, req.DecideBy, false, time.Now()); err != nil {
		return nil, nil, err
	}
	// merge_for names the ticket whose PR merge this person's step tracks
	// (AMP #3009): checked before the ticket exists, so a bad link never
	// creates a half-wired step.
	if err := s.checkMergeFor(ctx, req.ProjectID, 0, req.Performer, req.Metadata); err != nil {
		return nil, nil, err
	}
	if req.OwnerUserID, err = s.ResolveNewTaskOwner(ctx, p, req.ProjectID, ownerRef); err != nil {
		return nil, nil, err
	}
	if req.Performer == domain.PerformerHuman && req.OwnerUserID == nil && p.UserID != 0 {
		return nil, nil, authz.BadRequest(HumanNeedsOwner)
	}
	req.CreatedBy = p.UserRef()

	pid, err := s.Registry.Get(req.ProjectID)
	if err != nil {
		return nil, nil, err
	}
	replyCh := make(chan actor.ReplyCreateTask, 1)
	s.Registry.System().Root.Send(pid, &actor.MsgCreateTask{Req: req, ReplyCh: replyCh})
	reply := actor.Await(ctx, replyCh)
	if reply.Err != nil {
		return nil, nil, reply.Err
	}

	var warnings []string
	if len(req.DependencyIDs) == 0 {
		others, err := s.Repo.ListTasks(ctx, req.ProjectID, "")
		if err == nil && len(others) > 1 {
			warnings = append(warnings, NoDependenciesWarning)
		}
	}
	if req.Ask != nil && !deferDoc && !s.draftDecisionDoc(ctx, p, reply.Task, req.Ask) {
		warnings = append(warnings, DecisionDocWarning)
	}
	return reply.Task, warnings, nil
}

// loadForPlanning loads a ticket and checks p may change how it fits the plan.
func (s *Service) loadForPlanning(ctx context.Context, p authz.Principal, taskID int) (*domain.Task, error) {
	t, _, err := s.LoadTask(ctx, p, taskID, authz.TaskPlan)
	return t, err
}

// SetTaskDependencies replaces a ticket's dependencies. A ready ticket that
// now waits on something becomes blocked; a ticket blocked only by its
// dependencies becomes ready once none are left.
func (s *Service) SetTaskDependencies(ctx context.Context, p authz.Principal, taskID int, deps []int) (*domain.Task, []string, error) {
	t, err := s.loadForPlanning(ctx, p, taskID)
	if err != nil {
		return nil, nil, err
	}
	if deps, err = s.ValidateDependencies(ctx, t.ProjectID, taskID, deps); err != nil {
		return nil, nil, err
	}
	if err := s.guardDroppedHumanGates(ctx, p, t, deps); err != nil {
		return nil, nil, err
	}
	pid, err := s.Registry.Get(t.ProjectID)
	if err != nil {
		return nil, nil, err
	}
	replyCh := make(chan actor.ReplyGetTask, 1)
	s.Registry.System().Root.Send(pid, &actor.MsgSetTaskDeps{TaskID: taskID, DependencyIDs: deps, ReplyCh: replyCh})
	reply := actor.Await(ctx, replyCh)
	if reply.Err != nil {
		return nil, nil, reply.Err
	}
	var warnings []string
	if (reply.Task.State == domain.TaskStateInProgress || reply.Task.State == domain.TaskStateCompleted) && len(reply.Task.BlockedByIDs) > 0 {
		warnings = append(warnings, fmt.Sprintf("Task %d is already %s, so it keeps that state even though it now depends on unfinished work (%s).",
			taskID, strings.ReplaceAll(string(reply.Task.State), "_", " "), joinIDs(reply.Task.BlockedByIDs)))
	}
	return reply.Task, warnings, nil
}

// guardDroppedHumanGates refuses, off the web UI, a dependency change that
// drops an open human ticket from t's dependencies: that would let the work
// after a person's gate go ahead without the person. Adding dependencies,
// and dropping agent or completed tickets, stays allowed.
func (s *Service) guardDroppedHumanGates(ctx context.Context, p authz.Principal, t *domain.Task, next []int) error {
	if p.InUI() {
		return nil
	}
	current, err := s.Repo.TaskDependencies(ctx, t.ID)
	if err != nil {
		return err
	}
	keep := map[int]bool{}
	for _, d := range next {
		keep[d] = true
	}
	for _, d := range current {
		if keep[d] {
			continue
		}
		dep, err := s.Repo.GetTask(ctx, d)
		if err != nil {
			continue // already gone: nothing left to gate on
		}
		if dep.IsHuman() && dep.State != domain.TaskStateCompleted {
			return authz.UIOnly(fmt.Sprintf("Removing ticket %d's dependency on ticket %d (a person's open ticket)", t.ID, d),
				s.TaskURL(t.ProjectID, d))
		}
	}
	return nil
}

// EditDependencies adds and removes dependencies of a ticket.
func (s *Service) EditDependencies(ctx context.Context, p authz.Principal, taskID int, add, remove []int) (*domain.Task, []string, error) {
	current, err := s.Repo.TaskDependencies(ctx, taskID)
	if err != nil {
		return nil, nil, err
	}
	drop := map[int]bool{}
	for _, r := range remove {
		drop[r] = true
	}
	next := []int{}
	for _, d := range current {
		if !drop[d] {
			next = append(next, d)
		}
	}
	return s.SetTaskDependencies(ctx, p, taskID, append(next, add...))
}

func joinIDs(ids []int) string {
	parts := make([]string, len(ids))
	for i, id := range ids {
		parts[i] = fmt.Sprintf("#%d", id)
	}
	return strings.Join(parts, ", ")
}

// MoveTask puts a ticket under another story (in any epic of its project).
// Its dependencies, owner, and state are unchanged.
func (s *Service) MoveTask(ctx context.Context, p authz.Principal, taskID, storyID int) (*domain.Task, error) {
	t, err := s.loadForPlanning(ctx, p, taskID)
	if err != nil {
		return nil, err
	}
	story, err := s.Repo.GetStory(ctx, storyID)
	if err != nil || story.ProjectID != t.ProjectID {
		return nil, authz.BadRequest("story %d is not in task %d's project", storyID, taskID)
	}
	if story.ID == t.StoryID {
		return t, nil
	}
	if err := s.GuardReceiptsMoveTask(ctx, p, t, story); err != nil {
		return nil, err
	}
	pid, err := s.Registry.Get(t.ProjectID)
	if err != nil {
		return nil, err
	}
	replyCh := make(chan actor.ReplyGetTask, 1)
	s.Registry.System().Root.Send(pid, &actor.MsgMoveTask{TaskID: taskID, FromEpicID: t.EpicID, ToEpicID: story.EpicID, ToStoryID: story.ID, ReplyCh: replyCh})
	reply := actor.Await(ctx, replyCh)
	return reply.Task, reply.Err
}

// MoveStory puts a story, with its tickets, under another epic of its project.
func (s *Service) MoveStory(ctx context.Context, p authz.Principal, storyID, epicID int) (*domain.Story, error) {
	story, err := s.RequireEditStory(ctx, p, storyID)
	if err != nil {
		return nil, err
	}
	epic, err := s.Repo.GetEpic(ctx, epicID)
	if err != nil || epic.ProjectID != story.ProjectID {
		return nil, authz.BadRequest("epic %d is not in story %d's project", epicID, storyID)
	}
	if epic.ID == story.EpicID {
		return story, nil
	}
	if err := s.GuardReceiptsMoveStory(ctx, p, story, epic); err != nil {
		return nil, err
	}
	pid, err := s.Registry.Get(story.ProjectID)
	if err != nil {
		return nil, err
	}
	replyCh := make(chan actor.ReplySimple, 1)
	s.Registry.System().Root.Send(pid, &actor.MsgMoveStory{StoryID: storyID, FromEpicID: story.EpicID, ToEpicID: epicID, ReplyCh: replyCh})
	if reply := actor.Await(ctx, replyCh); reply.Err != nil {
		return nil, reply.Err
	}
	return s.Repo.GetStory(ctx, storyID)
}

// ReconcileDependents makes tickets re-read their dependencies after some
// of their dependencies were deleted, so none stays blocked on work that no
// longer exists. dependents must be found before the delete (it removes the
// dependency rows).
func (s *Service) ReconcileDependents(ctx context.Context, projectID int, dependents, deleted []int) {
	gone := map[int]bool{}
	for _, id := range deleted {
		gone[id] = true
	}
	pid, err := s.Registry.Get(projectID)
	if err != nil {
		return
	}
	for _, id := range dependents {
		if gone[id] {
			continue
		}
		replyCh := make(chan actor.ReplySimple, 1)
		s.Registry.System().Root.Send(pid, &actor.MsgReconcileDeps{TaskID: id, ReplyCh: replyCh})
		actor.Await(ctx, replyCh)
	}
}

// ---- Plan check ----

// PlanIssue is a likely problem in a project's plan.
type PlanIssue struct {
	Kind string `json:"kind"`
	// Severity is "warn" for advice that doesn't make the plan NO-GO.
	Severity string `json:"severity,omitempty"`
	Message  string `json:"message"`
	TaskIDs  []int  `json:"task_ids,omitempty"`
	Fix      string `json:"fix,omitempty"`
}

// PlanReport summarises a project's dependency graph and what looks wrong.
type PlanReport struct {
	OK bool `json:"ok"`
	// Plan approval: open tickets planned since the last approval, when
	// that was, and whether the project requires it before dispatch.
	AwaitingApproval []int `json:"awaiting_approval"`
	// AwaitingApprovalTickets are the same tickets with their owners and
	// whether they're the caller's own to approve (AMP #2198: a person
	// approves their own tickets; others' only on their behalf, as a lead).
	AwaitingApprovalTickets []AwaitingTicket `json:"awaiting_approval_tickets"`
	// AwaitingYours are the caller's own among AwaitingApproval.
	AwaitingYours       []int      `json:"awaiting_yours"`
	ApprovedAt          *time.Time `json:"plan_approved_at,omitempty"`
	ApprovedBy          *int       `json:"plan_approved_by,omitempty"`
	RequirePlanApproval bool       `json:"require_plan_approval"`
	// ApproveURL, when tickets await approval, is the project's My work tab
	// (Approve view) where a person approves them (agents can't).
	ApproveURL   string      `json:"approve_url,omitempty"`
	Tasks        int         `json:"tasks"`
	OpenTasks    int         `json:"open_tasks"`
	Dependencies int         `json:"dependencies"`
	ReadyNow     []int       `json:"ready_now"`
	LongestChain int         `json:"longest_chain"` // tickets on the longest dependency path
	Issues       []PlanIssue `json:"issues"`
	// HumanGates are the open tickets people do, and how much open work
	// waits on each: where the plan puts a person in the loop.
	HumanGates      []HumanGate `json:"human_gates"`
	RepairedTaskIDs []int       `json:"repaired_task_ids,omitempty"`
	Summary         string      `json:"summary"`
}

// HumanGate is an open human ticket in the plan.
type HumanGate struct {
	ID        int    `json:"id"`
	Name      string `json:"name"`
	Reason    string `json:"reason"`
	Owner     *int   `json:"owner_user_id"`
	HoldingUp int    `json:"holding_up"` // open tickets downstream of it
	// MergeFor is the ticket whose PR merge this step tracks (merge_for,
	// AMP #3009): My work shows one card for that merge, not two.
	MergeFor int `json:"merge_for,omitempty"`
}

// readyFanoutThreshold: more ready tickets than this, when they're also more
// than half the open work, usually means dependencies are missing.
const readyFanoutThreshold = 4

// countNoun is "1 ticket" or "3 tickets".
func countNoun(n int, one, many string) string {
	return fmt.Sprintf("%d %s", n, pick(n, one, many))
}

// pick is one for n == 1, many otherwise.
func pick[T any](n int, one, many T) T {
	if n == 1 {
		return one
	}
	return many
}

// kbContextIssue is the plan check's "Context in the KB" finding, or nil when
// the project KB holds docs: an empty KB is a blocking no_context issue, and
// a KB AMP can't read (none configured, or an error reading it) is a warning,
// since nothing shows the plan's context is written down (#129).
func (s *Service) kbContextIssue(ctx context.Context, projectID int) *PlanIssue {
	if s.KB == nil {
		return &PlanIssue{
			Kind: "no_context", Severity: "warn",
			Message: "This AMP has no knowledge base configured, so nothing shows the decisions behind this plan are written down anywhere but the session that made it.",
			Fix:     "Configure the KB (Typesense) for this AMP, then write architecture/project-overview.md and the decisions/ docs with amp_kb_write.",
		}
	}
	n, err := s.KB.CountDocs(ctx, kb.Project(projectID))
	if err != nil {
		// The cause (hosts, paths) stays in the server log, not the report.
		slog.Error("plan check: read project KB", "project_id", projectID, "err", err)
		return &PlanIssue{
			Kind: "no_context", Severity: "warn",
			Message: "AMP couldn't read the project knowledge base, so it can't tell whether the context behind this plan is written down.",
			Fix:     "Check that the KB (Typesense) is reachable, then run the check again.",
		}
	}
	if n > 0 {
		return nil
	}
	return &PlanIssue{
		Kind:    "no_context",
		Message: "The project knowledge base is empty. The decisions behind this plan exist only in the session that made it.",
		Fix:     "Write architecture/project-overview.md (what this is, the stack, how it's laid out) and a doc per decision the user made under decisions/ (what, why, when) with amp_kb_write.",
	}
}

// CheckPlan reviews a project's tickets and dependencies: isolated tickets,
// too much that can start at once, empty stories, and tickets stuck blocked
// on dependencies that are all done (which it repairs).
func (s *Service) CheckPlan(ctx context.Context, p authz.Principal, projectID int) (*PlanReport, error) {
	if _, err := s.Authz.RequireProject(ctx, p, projectID, authz.Member); err != nil {
		return nil, err
	}
	// Read tickets from the actors, not the database: an actor answers after
	// any unblock already on its way to it, so in-flight changes aren't
	// mistaken for problems.
	pid, err := s.Registry.Get(projectID)
	if err != nil {
		return nil, err
	}
	listCh := make(chan actor.ReplyListTasks, 1)
	s.Registry.System().Root.Send(pid, &actor.MsgListTasks{ProjectID: projectID, ReplyCh: listCh})
	listed := actor.Await(ctx, listCh)
	if listed.Err != nil {
		return nil, listed.Err
	}
	tasks := listed.Tasks
	stories, err := s.Repo.ListStoriesByProject(ctx, projectID)
	if err != nil {
		return nil, err
	}
	r := &PlanReport{Tasks: len(tasks), ReadyNow: []int{}, Issues: []PlanIssue{}, AwaitingApproval: []int{},
		AwaitingApprovalTickets: []AwaitingTicket{}, AwaitingYours: []int{}, HumanGates: []HumanGate{}}
	proj, err := s.Repo.GetProject(ctx, projectID)
	if err != nil {
		return nil, err
	}
	r.ApprovedAt, r.ApprovedBy, r.RequirePlanApproval = proj.PlanApprovedAt, proj.PlanApprovedBy, proj.RequirePlanApproval
	for i := range tasks {
		if t := &tasks[i]; t.State != domain.TaskStateCompleted && proj.AwaitsApproval(t) {
			yours := t.ApprovesAsOwn(p.UserID)
			r.AwaitingApproval = append(r.AwaitingApproval, t.ID)
			r.AwaitingApprovalTickets = append(r.AwaitingApprovalTickets, AwaitingTicket{TaskID: t.ID, OwnerUserID: t.OwnerUserID, Yours: yours})
			if yours {
				r.AwaitingYours = append(r.AwaitingYours, t.ID)
			}
		}
	}
	if len(r.AwaitingApproval) > 0 {
		r.ApproveURL = s.PlanURL(projectID)
	}
	stuck := planGraph(r, tasks, stories)
	s.planHumanBriefs(ctx, r, projectID, tasks)
	epics, epicsErr := s.Repo.ListEpics(ctx, projectID)
	if epicsErr == nil {
		checkTestEnvs(r, tasks, taskTestEnvs(proj.Metadata, epics, stories, tasks))
	}

	// Metadata drift: epics missing keys most of their sibling epics carry
	// (e.g. capitalizable, jira_epic), often under a near-miss name instead.
	// Reports group by these keys, so a missing or misspelled one silently
	// drops the epic's work from a finance or Jira rollup.
	if epicsErr == nil && len(epics) >= 3 {
		freq := map[string]int{}
		for _, e := range epics {
			for k := range e.Metadata {
				freq[k]++
			}
		}
		expected := map[string]bool{}
		for k, n := range freq {
			if n >= 2 && n*10 >= len(epics)*6 { // on at least 60% of epics
				expected[k] = true
			}
		}
		var drift []string
		for _, e := range epics {
			var missing, odd []string
			for k := range expected {
				if _, ok := e.Metadata[k]; !ok {
					missing = append(missing, k)
				}
			}
			if len(missing) == 0 {
				continue
			}
			for k := range e.Metadata {
				if !expected[k] && freq[k] == 1 {
					odd = append(odd, k)
				}
			}
			sort.Strings(missing)
			sort.Strings(odd)
			line := fmt.Sprintf("epic %q (#%d) lacks %s", e.Name, e.ID, strings.Join(missing, ", "))
			if len(odd) > 0 {
				line += " but has " + strings.Join(odd, ", ") + " (only this epic uses that)"
			}
			drift = append(drift, line)
		}
		if len(drift) > 0 {
			sort.Strings(drift)
			r.Issues = append(r.Issues, PlanIssue{
				Kind: "metadata_drift", Severity: "warn",
				Message: "Epics don't carry the same metadata: " + strings.Join(drift, "; ") + ". Reports group by these keys, so this work drops out of those rollups.",
				Fix:     "Set the missing keys with amp_update_epic metadata (use the same key names the other epics use), and remove a misspelled key by setting it to null.",
			})
		}
	}

	// A plan with an empty project KB: the decisions behind it live only in
	// the planner's session, and the next session or engineer starts blind.
	// A KB AMP can't read is no evidence of context: it's a warning, never a
	// GO (#129).
	if r.OpenTasks > 0 {
		if iss := s.kbContextIssue(ctx, projectID); iss != nil {
			r.Issues = append(r.Issues, *iss)
		}
	}

	// Tickets nobody has approved yet: the plan can't be called done while a
	// person still has to approve it. A warning, not NO-GO: the planner can't
	// approve (only a person in the web UI can), and a fresh plan always
	// waits for that (#129). Only when the project requires approval: there
	// nothing waits on it.
	if n := len(r.AwaitingApproval); n > 0 && r.RequirePlanApproval {
		msg := fmt.Sprintf("%s %s for a person to approve the plan: %s. %s",
			countNoun(n, "ticket", "tickets"), pick(n, "waits", "wait"), joinIDs(r.AwaitingApproval),
			pick(n, "It can't be dispatched until then.", "They can't be dispatched until then."))
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "awaiting_approval", Severity: "warn", TaskIDs: r.AwaitingApproval,
			Message: msg,
			Fix:     "Its owner approves it in AMP's My work (" + r.ApproveURL + "); a project lead can approve on their behalf. Agents can't approve.",
		})
	}

	// Blocked by dependencies that are all done: left stuck by older versions
	// of AMP. The ticket should be ready; repair it.
	if len(stuck) > 0 {
		s.ReconcileDependents(ctx, projectID, stuck, nil)
		r.RepairedTaskIDs = stuck
	}

	r.LongestChain = longestChain(tasks)
	r.OK = true
	for _, iss := range r.Issues {
		if iss.Severity != "warn" {
			r.OK = false
		}
	}
	r.Summary = fmt.Sprintf("%s (%d open), %s, %d ready to dispatch now, longest chain %d.",
		countNoun(r.Tasks, "ticket", "tickets"), r.OpenTasks, countNoun(r.Dependencies, "dependency", "dependencies"), len(r.ReadyNow), r.LongestChain)
	warns := 0
	for _, iss := range r.Issues {
		if iss.Severity == "warn" {
			warns++
		}
	}
	switch {
	case r.OK && warns == 0:
		r.Summary += " No problems found."
	case r.OK:
		r.Summary += fmt.Sprintf(" No blocking problems; %s worth a look.", countNoun(warns, "warning", "warnings"))
	}
	if n := len(r.HumanGates); n > 0 {
		r.Summary += fmt.Sprintf(" %s done by people (human_gates); the work after %s waits for %s.",
			pick(n, "1 step is", fmt.Sprintf("%d steps are", n)), pick(n, "it", "them"), pick(n, "it", "them"))
	}
	if n := len(stuck); n > 0 {
		r.Summary += fmt.Sprintf(" Repaired %s stuck blocked although all %s dependencies are done; %s ready now: %s.",
			countNoun(n, "ticket", "tickets"), pick(n, "its", "their"), pick(n, "it is", "they are"), joinIDs(stuck))
	}
	return r, nil
}

// planHumanBriefs warns about open human tickets without a brief written
// for their person (human_without_brief), and open judgment tickets with no
// decision doc (judgment_without_doc). Both are warnings: existing plans
// aren't frozen by the brief rule.
func (s *Service) planHumanBriefs(ctx context.Context, r *PlanReport, projectID int, tasks []domain.Task) {
	var noBrief, noDoc []int
	var docs map[int]bool
	for _, t := range tasks {
		if !t.IsHuman() || t.State == domain.TaskStateCompleted {
			continue
		}
		if strings.TrimSpace(t.Description) == "" || strings.TrimSpace(t.AcceptanceCriteria) == "" {
			noBrief = append(noBrief, t.ID)
		}
		if t.HumanReason == "judgment" {
			if docs == nil {
				var err error
				if docs, err = s.Repo.DecisionDocTaskIDs(ctx, projectID); err != nil {
					docs = map[int]bool{}
				}
			}
			if !docs[t.ID] {
				noDoc = append(noDoc, t.ID)
			}
		}
	}
	if len(noBrief) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "human_without_brief", Severity: "warn", TaskIDs: noBrief,
			Message: fmt.Sprintf("%d human ticket(s) have no brief for the person who does them (description or acceptance criteria is empty): %s.", len(noBrief), joinIDs(noBrief)),
			Fix:     "Write each one's description (what the person must do, written for them) and acceptance criteria (what done means) with amp_update_task.",
		})
	}
	if len(noDoc) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "judgment_without_doc", Severity: "warn", TaskIDs: noDoc,
			Message: fmt.Sprintf("%d judgment ticket(s) have no decision doc, so their owner gets no question or options to choose from: %s.", len(noDoc), joinIDs(noDoc)),
			Fix:     "Give each an ask with amp_update_task (question, 2 to 4 options with consequences, a recommended option and why); AMP drafts its decision doc from it.",
		})
	}
}

// planGraph adds to r what the dependency graph of tasks (a whole project's
// tickets) and its stories show: dependency and open counts, the tickets
// ready now, isolated tickets, too much starting at once, empty stories,
// human gates, human tickets without an owner and gates coupling people's
// work. It returns the tickets stuck blocked on dependencies that are all
// done. Pure: CheckPlan and the My work approval plan both use it.
func planGraph(r *PlanReport, tasks []domain.Task, stories []domain.Story) (stuck []int) {
	byID := map[int]domain.Task{}
	dependents := map[int]int{}
	for _, t := range tasks {
		byID[t.ID] = t
		r.Dependencies += len(t.DependencyIDs)
		for _, d := range t.DependencyIDs {
			dependents[d]++
		}
	}

	var isolated []int
	for _, t := range tasks {
		if t.State == domain.TaskStateCompleted {
			continue
		}
		r.OpenTasks++
		waiting := false
		for _, d := range t.DependencyIDs {
			if byID[d].State != domain.TaskStateCompleted {
				waiting = true
			}
		}
		if t.State == domain.TaskStateBacklog && !waiting {
			r.ReadyNow = append(r.ReadyNow, t.ID)
		}
		if t.State == domain.TaskStateBlocked && t.BlockReason == "" && !waiting {
			stuck = append(stuck, t.ID)
		}
		if len(t.DependencyIDs) == 0 && dependents[t.ID] == 0 {
			isolated = append(isolated, t.ID)
		}
	}

	if len(tasks) > 1 && len(isolated) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "isolated", TaskIDs: isolated,
			Message: fmt.Sprintf("%d open ticket(s) neither depend on anything nor have anything depending on them: %s. Each can run at any time, in parallel with everything else.", len(isolated), joinIDs(isolated)),
			Fix:     "If one needs another's output, or something needs its output, wire it with amp_set_task_dependencies. Leave it only if it truly is independent work.",
		})
	}
	if len(r.ReadyNow) > readyFanoutThreshold && len(r.ReadyNow)*2 > r.OpenTasks {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "wide_start", TaskIDs: r.ReadyNow,
			Message: fmt.Sprintf("%d of %d open tickets can be dispatched right now. That much parallel work usually means dependencies are missing.", len(r.ReadyNow), r.OpenTasks),
			Fix:     "Check each ready ticket: does it need anything built first? Add those dependencies.",
		})
	}
	storyTasks := map[int]int{}
	for _, t := range tasks {
		storyTasks[t.StoryID]++
	}
	var empty []string
	for _, st := range stories {
		if storyTasks[st.ID] == 0 {
			empty = append(empty, fmt.Sprintf("%q (#%d)", st.Name, st.ID))
		}
	}
	if len(empty) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind:    "empty_stories",
			Message: "Stories with no tickets: " + strings.Join(empty, ", "),
			Fix:     "Add their tickets, move tickets into them (amp_move_task), or delete them (amp_delete_story).",
		})
	}

	// People in the loop: every open human ticket needs someone to do it,
	// and the plan should say how much agent work waits on each.
	down := map[int][]int{}
	for _, t := range tasks {
		for _, d := range t.DependencyIDs {
			down[d] = append(down[d], t.ID)
		}
	}
	var ownerless []int
	for _, t := range tasks {
		if !t.IsHuman() || t.State == domain.TaskStateCompleted {
			continue
		}
		if t.OwnerUserID == nil {
			ownerless = append(ownerless, t.ID)
		}
		seen := map[int]bool{}
		queue := append([]int(nil), down[t.ID]...)
		n := 0
		for len(queue) > 0 {
			id := queue[0]
			queue = queue[1:]
			if seen[id] {
				continue
			}
			seen[id] = true
			if byID[id].State != domain.TaskStateCompleted {
				n++
			}
			queue = append(queue, down[id]...)
		}
		r.HumanGates = append(r.HumanGates, HumanGate{ID: t.ID, Name: t.Name, Reason: t.HumanReason, Owner: t.OwnerUserID, HoldingUp: n,
			MergeFor: MergeFor(&t)})
	}
	if len(ownerless) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "human_without_owner", TaskIDs: ownerless,
			Message: fmt.Sprintf("%d human ticket(s) have no owner, so nobody will do them and everything after them waits: %s.", len(ownerless), joinIDs(ownerless)),
			Fix:     "Assign each to the person who does it (amp_assign_task), or make it agent work (amp_update_task performer='agent').",
		})
	}
	checkMergeSteps(r, tasks)
	checkTicketScope(r, tasks)
	checkStoryReview(r, tasks)
	checkStoryTest(r, tasks)

	// A gate that couples different people's work: its dependencies belong to
	// two or more people, and so do the tickets waiting on it, so each person's
	// next work waits on everyone's. Often a review that should be split.
	ownerOf := func(id int) string {
		if t, ok := byID[id]; ok && t.OwnerUserID != nil {
			return fmt.Sprint(*t.OwnerUserID)
		}
		return ""
	}
	waiters := map[int][]int{}
	for _, t := range tasks {
		for _, d := range t.DependencyIDs {
			waiters[d] = append(waiters[d], t.ID)
		}
	}
	var coupled []int
	var coupledDetail []string
	for _, t := range tasks {
		if t.State == domain.TaskStateCompleted || len(t.DependencyIDs) < 2 || len(waiters[t.ID]) < 2 {
			continue
		}
		up, down := map[string]bool{}, map[string]bool{}
		for _, d := range t.DependencyIDs {
			if o := ownerOf(d); o != "" {
				up[o] = true
			}
		}
		for _, w := range waiters[t.ID] {
			if o := ownerOf(w); o != "" {
				down[o] = true
			}
		}
		if len(up) >= 2 && len(down) >= 2 {
			coupled = append(coupled, t.ID)
			coupledDetail = append(coupledDetail, fmt.Sprintf("#%d (waits on %d people's tickets; %d tickets of %d people wait on it)", t.ID, len(up), len(waiters[t.ID]), len(down)))
		}
	}
	if len(coupled) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "coupled_gate", Severity: "warn", TaskIDs: coupled,
			Message: "These tickets join different people's work: " + strings.Join(coupledDetail, "; ") +
				". Everyone's next tickets wait until all of it is done, so one person's delay stalls the others.",
			Fix: "If the waiting tickets only need part of it, split the gate (e.g. one check per stack or per person) and re-point dependencies with amp_set_task_dependencies.",
		})
	}
	return stuck
}

// mergeStepWords are what a person's ticket name is checked for when it reads
// as "merge this PR". Matching is a heuristic for a warning only: it never
// changes a ticket, and a false positive costs a sentence.
var mergeStepWords = []string{"merge pr", "merge the pr", "merge pull request", "merge the pull request",
	"review and merge", "review & merge", "merge #"}

// checkMergeSteps warns about the duplicate merge journey (AMP #3009, from
// discoveries/merge-actions-user-journey.md): a person's ticket that is
// plainly a merge step — its name says merge — but carries no merge_for.
// Those are the cards that come back as a second action for a PR My work
// already has a Merge card for, and the ones a GitHub or CI merge can't
// clear, so the person ends up marking done a merge that already happened.
//
// Two shapes are reported, both warnings, so the plan stays GO:
//   - unlinked_merge_step: merge-looking steps with no merge_for at all;
//   - duplicate_merge_step: two of them reaching the same ticket (the same
//     ticket in both their dependency sets), which is two steps for one
//     merge by any reading.
//
// Nothing here edits a ticket: a merge-looking step its owner keeps unlinked
// still works exactly as before (the completion-time bridge is unchanged),
// and a linked step is never flagged.
func checkMergeSteps(r *PlanReport, tasks []domain.Task) {
	var unlinked []domain.Task
	byDep := map[int][]int{} // dependency -> unlinked merge-looking steps reaching it
	for _, t := range tasks {
		if !t.IsHuman() || t.State == domain.TaskStateCompleted || MergeFor(&t) != 0 || !looksLikeMergeStep(t) {
			continue
		}
		unlinked = append(unlinked, t)
		for _, d := range t.DependencyIDs {
			byDep[d] = append(byDep[d], t.ID)
		}
	}
	if len(unlinked) == 0 {
		return
	}
	ids := make([]int, 0, len(unlinked))
	names := make([]string, 0, len(unlinked))
	for _, t := range unlinked {
		ids = append(ids, t.ID)
		names = append(names, fmt.Sprintf("#%d %q", t.ID, t.Name))
	}
	var dupIDs []int
	var dupDetail []string
	for d, steps := range byDep {
		if len(steps) < 2 {
			continue
		}
		slices.Sort(steps)
		dupIDs = append(dupIDs, steps...)
		dupDetail = append(dupDetail, fmt.Sprintf("%s each wait on #%d", joinIDs(steps), d))
	}
	slices.Sort(dupIDs)
	if len(dupDetail) > 0 {
		slices.Sort(dupDetail)
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "duplicate_merge_step", Severity: "warn", TaskIDs: dupIDs,
			Message: "Two or more person's steps look like the same merge: " + strings.Join(dupDetail, "; ") +
				". One PR gets one card in My work, so a second step for it is work nobody owes.",
			Fix: "Keep one step and delete the rest (amp_delete_task), or link each to the ticket whose PR it merges with amp_update_task metadata {\"merge_for\": <ticket id>} if they are genuinely different merges.",
		})
	}
	r.Issues = append(r.Issues, PlanIssue{
		Kind: "unlinked_merge_step", Severity: "warn", TaskIDs: ids,
		Message: fmt.Sprintf("%d person's step(s) look like merge steps but don't say which ticket's PR they merge: %s. My work can't fold an unlinked step into the PR's Merge card, "+
			"so a merge made on GitHub still leaves the step asking to be marked done.", len(unlinked), strings.Join(names, "; ")),
		Fix: "Set merge_for on each to the ticket whose PR it merges (amp_update_task metadata {\"merge_for\": <ticket id>}). " +
			"Leave it unlinked only if the merge has no agent ticket behind it to record.",
	})
}

// looksLikeMergeStep reports whether a person's ticket reads as "merge this
// PR": its name says merge. A step with merge_for set is never asked (the
// caller skips those first).
func looksLikeMergeStep(t domain.Task) bool {
	name := strings.ToLower(t.Name)
	for _, w := range mergeStepWords {
		if strings.Contains(name, w) {
			return true
		}
	}
	return false
}

// checkTicketScope warns about agent tickets planned too big for one
// worker (task_sizing_policy: one independently verifiable concern per
// ticket, a few binary acceptance criteria):
//   - bundled_concerns: the name pairs two pieces of work, such as build and
//     test ("Add the endpoint and its tests") or two actions joined with
//     "and", "&" or "+" ("Fix login and add rate limiting");
//   - oversized_ticket: more than maxAcceptanceCriteria acceptance-criteria
//     lines, or a name that promises the whole of something (full, all,
//     entire, end-to-end);
//   - missing_files_touched: the description has no "Files touched" heading,
//     so the plan's file-conflict check can't see what the ticket will edit
//     (test, design, breakdown, research and spike tickets are exempt: see
//     isFilesTouchedExempt).
//
// All are warnings, so the plan stays GO: matching names is a heuristic and
// a false positive costs a sentence. Person's tickets and review or check
// tickets (see isScopeCheckExempt) are never flagged.
func checkTicketScope(r *PlanReport, tasks []domain.Task) {
	var bundled, oversized, noFiles []int
	var bundledNames, oversizedNames, noFilesNames []string
	for _, t := range tasks {
		if isScopeCheckExempt(t) {
			continue
		}
		if !isFilesTouchedExempt(t) && !hasFilesTouched(t.Description) {
			noFiles = append(noFiles, t.ID)
			noFilesNames = append(noFilesNames, fmt.Sprintf("#%d %q", t.ID, t.Name))
		}
		if looksBundled(t) {
			bundled = append(bundled, t.ID)
			bundledNames = append(bundledNames, fmt.Sprintf("#%d %q", t.ID, t.Name))
		}
		if looksOversized(t) {
			oversized = append(oversized, t.ID)
			oversizedNames = append(oversizedNames, fmt.Sprintf("#%d %q", t.ID, t.Name))
		}
	}
	if len(bundled) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "bundled_concerns", Severity: "warn", TaskIDs: bundled,
			Message: fmt.Sprintf("%s like two pieces of work in one: %s. A worker that finishes one half can't show progress, and a reviewer can't pass one half and fail the other.",
				countNoun(len(bundled), "ticket reads", "tickets read"), strings.Join(bundledNames, "; ")),
			Fix: "Split each into one ticket per concern (e.g. build, then its tests) with amp_create_tasks, wire the order with depends_on, and delete or narrow the original.",
		})
	}
	if len(oversized) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "oversized_ticket", Severity: "warn", TaskIDs: oversized,
			Message: fmt.Sprintf("%s too big for one worker (more than %d acceptance criteria, or a name promising full/all/entire/end-to-end work): %s.",
				countNoun(len(oversized), "ticket looks", "tickets look"), maxAcceptanceCriteria, strings.Join(oversizedNames, "; ")),
			Fix: fmt.Sprintf("Split each into smaller tickets of at most %d binary acceptance criteria, one verifiable concern each, chained with depends_on.", maxAcceptanceCriteria),
		})
	}
	if len(noFiles) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "missing_files_touched", Severity: "warn", TaskIDs: noFiles,
			Message: fmt.Sprintf("%s no \"Files touched\" section: %s. Without it the worker doesn't know where its scope ends, and parallel tickets editing the same file go unnoticed.",
				countNoun(len(noFiles), "ticket has", "tickets have"), listSome(noFilesNames, maxListedTickets)),
			Fix: "Add a \"## Files touched\" heading to each description listing the files the ticket will change, one path per line, with amp_update_task.",
		})
	}
}

// maxListedTickets is how many ticket names missing_files_touched spells out
// in its Message. amp_check_plan scans the whole project, so on a project
// with a legacy backlog the full list would bury every other warning; the
// issue's TaskIDs still carries every id.
const maxListedTickets = 10

// listSome joins at most max items with "; ", and says how many it left out:
// listSome([a b c], 2) is "a; b; and 1 more".
func listSome(items []string, max int) string {
	if len(items) <= max {
		return strings.Join(items, "; ")
	}
	return fmt.Sprintf("%s; and %d more", strings.Join(items[:max], "; "), len(items)-max)
}

// filesTouchedExemptLeads open the names of tickets that aren't expected to
// list the files they change up front: tests, designs, breakdowns, research
// and spikes. Matched case-insensitively at the start of the name.
var filesTouchedExemptLeads = []string{"test", "design", "breakdown", "revise design", "research", "spike"}

// isFilesTouchedExempt reports whether missing_files_touched skips a ticket
// that isScopeCheckExempt already let through: its name starts with one of
// filesTouchedExemptLeads as a whole word ("Test (e2e): …", "Design: …",
// "Tests for …"), but not a longer word ("Testimonials page").
func isFilesTouchedExempt(t domain.Task) bool {
	name := strings.ToLower(strings.TrimSpace(t.Name))
	for _, lead := range filesTouchedExemptLeads {
		if !strings.HasPrefix(name, lead) {
			continue
		}
		rest := strings.TrimPrefix(strings.TrimPrefix(name[len(lead):], "s"), "ing")
		if rest == "" || !(rest[0] >= 'a' && rest[0] <= 'z' || rest[0] >= '0' && rest[0] <= '9') {
			return true
		}
	}
	return false
}

// hasFilesTouched reports whether a ticket description has a "Files touched"
// heading: a line that, after any leading markdown ("#", "*", "-", "_",
// spaces), starts with "files touched" in any case ("## Files touched",
// "**Files touched:**", "Files touched: a.go, b.go").
func hasFilesTouched(desc string) bool {
	for _, line := range strings.Split(desc, "\n") {
		l := strings.ToLower(strings.TrimLeft(line, "#*-_> \t"))
		if strings.HasPrefix(l, "files touched") {
			return true
		}
	}
	return false
}

// maxAcceptanceCriteria is the most acceptance-criteria lines an agent ticket
// carries before oversized_ticket flags it.
const maxAcceptanceCriteria = 4

// actionVerbs open a piece of work in a ticket name. A name joining two of
// them ("Add X and remove Y") is two concerns.
var actionVerbs = map[string]bool{
	"add": true, "build": true, "create": true, "implement": true, "write": true, "fix": true,
	"refactor": true, "remove": true, "delete": true, "update": true, "migrate": true, "wire": true,
	"rename": true, "move": true, "replace": true, "document": true, "deploy": true, "test": true,
	"verify": true, "port": true, "extract": true, "introduce": true, "drop": true, "enable": true,
	"disable": true, "convert": true, "rewrite": true, "integrate": true, "install": true, "configure": true,
	"publish": true, "release": true, "split": true, "upgrade": true, "cover": true,
}

// scopeExemptPrefixes mark review and check tickets: their job is to look
// across other tickets' work, so a broad name is expected. A name whose
// first word is one of scopeExemptLeads is exempt too ("Review and merge
// #12", "Check: full suite").
var scopeExemptPrefixes = []string{"code review", "wave check", "final review", "integration check", "pr review"}

var scopeExemptLeads = map[string]bool{"review": true, "check": true, "verify-wave": true, "qa": true}

// isScopeCheckExempt reports whether checkTicketScope skips a ticket: done
// work, a person's ticket, or a review/check ticket ("Code Review: …",
// "Wave check: …", "Review and merge …").
func isScopeCheckExempt(t domain.Task) bool {
	if t.State == domain.TaskStateCompleted || t.IsHuman() {
		return true
	}
	return isReviewName(t.Name)
}

// isReviewName reports whether a ticket name marks a review or check ticket:
// it starts with one of scopeExemptPrefixes, its first word is one of
// scopeExemptLeads, or it says "review and merge".
func isReviewName(n string) bool {
	name := strings.ToLower(strings.TrimSpace(n))
	for _, p := range scopeExemptPrefixes {
		if strings.HasPrefix(name, p) {
			return true
		}
	}
	if w := nameWords(name); len(w) > 0 && scopeExemptLeads[w[0]] {
		return true
	}
	return strings.Contains(name, "review and merge") || strings.Contains(name, "review & merge")
}

// checkStoryReview warns (story_without_review) about stories with two or
// more open agent build tickets and no review or check ticket (see
// isReviewName) to look over them. A build ticket is one checkTicketScope
// would check (not isScopeCheckExempt) that isn't a test, design, research
// or similar ticket (not isFilesTouchedExempt). A review ticket counts
// whatever its state or performer.
func checkStoryReview(r *PlanReport, tasks []domain.Task) {
	builds := map[int][]int{}
	reviewed := map[int]bool{}
	var order []int
	for _, t := range tasks {
		if isReviewName(t.Name) {
			reviewed[t.StoryID] = true
			continue
		}
		if isScopeCheckExempt(t) || isFilesTouchedExempt(t) {
			continue
		}
		if _, ok := builds[t.StoryID]; !ok {
			order = append(order, t.StoryID)
		}
		builds[t.StoryID] = append(builds[t.StoryID], t.ID)
	}
	var ids []int
	var stories []string
	for _, sid := range order {
		if reviewed[sid] || len(builds[sid]) < 2 {
			continue
		}
		ids = append(ids, builds[sid]...)
		stories = append(stories, fmt.Sprintf("story #%d (%s)", sid, joinIDs(builds[sid])))
	}
	if len(stories) == 0 {
		return
	}
	r.Issues = append(r.Issues, PlanIssue{
		Kind: "story_without_review", Severity: "warn", TaskIDs: ids,
		Message: fmt.Sprintf("%s two or more build tickets and no review or check ticket: %s. Nobody looks over the combined work before it lands.",
			countNoun(len(stories), "story has", "stories have"), strings.Join(stories, "; ")),
		Fix: "Add a \"Code Review: <story>\" (or \"Wave check: …\") ticket to each story with amp_create_tasks, depending on its build tickets.",
	})
}

// checkStoryTest warns (story_without_test) about stories with two or more
// open agent build tickets (as checkStoryReview counts them) and no ticket
// whose name has a test word (isTestWord), so nothing proves the combined
// work runs. A test ticket counts whatever its state or performer. A story
// whose build tickets are all assigned to a docs agent (isDocsAgent) is
// exempt: there is nothing to test.
func checkStoryTest(r *PlanReport, tasks []domain.Task) {
	builds := map[int][]int{}
	tested := map[int]bool{}
	codeWork := map[int]bool{}
	var order []int
	for _, t := range tasks {
		if hasTestWord(t.Name) {
			tested[t.StoryID] = true
			continue
		}
		if isReviewName(t.Name) || isScopeCheckExempt(t) || isFilesTouchedExempt(t) {
			continue
		}
		if _, ok := builds[t.StoryID]; !ok {
			order = append(order, t.StoryID)
		}
		builds[t.StoryID] = append(builds[t.StoryID], t.ID)
		if !isDocsAgent(t.AssignedTo) {
			codeWork[t.StoryID] = true
		}
	}
	var ids []int
	var stories []string
	for _, sid := range order {
		if tested[sid] || !codeWork[sid] || len(builds[sid]) < 2 {
			continue
		}
		ids = append(ids, builds[sid]...)
		stories = append(stories, fmt.Sprintf("story #%d (%s)", sid, joinIDs(builds[sid])))
	}
	if len(stories) == 0 {
		return
	}
	r.Issues = append(r.Issues, PlanIssue{
		Kind: "story_without_test", Severity: "warn", TaskIDs: ids,
		Message: fmt.Sprintf("%s two or more build tickets and no test ticket: %s. Nothing proves the combined work runs.",
			countNoun(len(stories), "story has", "stories have"), strings.Join(stories, "; ")),
		Fix: "Add a \"Test: <story>\" ticket to each story with amp_create_tasks, depending on its build and review tickets.",
	})
}

// hasTestWord reports whether a ticket name has a word that names testing
// work (isTestWord).
func hasTestWord(name string) bool {
	for _, w := range nameWords(name) {
		if isTestWord(w) {
			return true
		}
	}
	return false
}

// isDocsAgent reports whether an assignee is a docs agent
// ("amp:amp-worker-docs", "docs"): the part after any "plugin:" prefix is
// "docs" or ends in "-docs".
func isDocsAgent(assignee string) bool {
	a := strings.ToLower(strings.TrimSpace(assignee))
	if i := strings.LastIndex(a, ":"); i >= 0 {
		a = a[i+1:]
	}
	return a == "docs" || strings.HasSuffix(a, "-docs")
}

// nameWords splits a lowercased ticket name into words, keeping hyphenated
// words ("end-to-end") whole.
func nameWords(s string) []string {
	return strings.FieldsFunc(strings.ToLower(s), func(r rune) bool {
		return !(r >= 'a' && r <= 'z' || r >= '0' && r <= '9' || r == '-' || r == '_')
	})
}

// isTestWord reports whether a word names testing work.
func isTestWord(w string) bool {
	switch w {
	case "test", "tests", "testing", "e2e", "unit-test", "unit-tests":
		return true
	}
	return false
}

// looksBundled reports whether an agent ticket's name pairs two concerns:
// two actions joined with "and", "&" or "+", build work joined to its tests
// ("Implement X and its tests", "Add X with tests"). A leading "scope: "
// label is ignored, so "amp_check_plan: add A and B warnings" (one action
// on two nouns) isn't flagged. A comma list after the label is bundled too
// ("Test (e2e): history replay, paging and reconnect"): see commaListBundled.
func looksBundled(t domain.Task) bool {
	name := strings.ToLower(strings.TrimSpace(t.Name))
	if i := strings.Index(name, ": "); i >= 0 {
		name = name[i+2:]
	}
	if commaListBundled(name) {
		return true
	}
	first := func(s string) string {
		if w := nameWords(s); len(w) > 0 {
			return w[0]
		}
		return ""
	}
	hasTest := func(s string) bool {
		for _, w := range nameWords(s) {
			if isTestWord(w) {
				return true
			}
		}
		return false
	}
	lead := first(name)
	building := actionVerbs[lead] && !isTestWord(lead) && lead != "verify" && lead != "cover"
	for _, sep := range []string{" and ", " & ", " + ", " plus ", " with "} {
		i := strings.Index(name, sep)
		if i <= 0 {
			continue
		}
		left, right := name[:i], name[i+len(sep):]
		// Build work paired with its tests: "Add X and tests", "Implement X with unit tests".
		if building && !hasTest(left) && hasTest(right) {
			return true
		}
		// Two actions: "Fix X and add Y", "Build + test the harness".
		if sep != " with " && actionVerbs[first(left)] && actionVerbs[first(right)] {
			return true
		}
	}
	return false
}

// commaListBundled reports whether a (lower-cased, scope-stripped) ticket
// name lists several concerns with commas: three or more items ("a, b, c"),
// or a comma list whose last item is joined with "and" or "&" ("a, b and c",
// "a, and b"). Only ", " outside parentheses and brackets counts, so
// "Add retries (429, 502, 503)" and "Batch 1,000 rows" aren't lists.
func commaListBundled(name string) bool {
	depth, commas, last := 0, 0, -1
	for i := 0; i < len(name); i++ {
		switch name[i] {
		case '(', '[', '{':
			depth++
		case ')', ']', '}':
			if depth > 0 {
				depth--
			}
		case ',':
			if depth == 0 && i+1 < len(name) && name[i+1] == ' ' {
				commas++
				last = i
			}
		}
	}
	if commas >= 2 {
		return true
	}
	if commas == 1 {
		tail := " " + strings.TrimSpace(name[last+1:]) + " "
		return strings.Contains(tail, " and ") || strings.Contains(tail, " & ")
	}
	return false
}

// looksOversized reports whether an agent ticket is planned too big for one
// worker: more than maxAcceptanceCriteria acceptance-criteria lines, or a
// name with full/all/entire/end-to-end in it.
func looksOversized(t domain.Task) bool {
	if countCriteria(t.AcceptanceCriteria) > maxAcceptanceCriteria {
		return true
	}
	for _, w := range nameWords(t.Name) {
		// Whole words only: "full-text search" or "install" aren't scope.
		switch w {
		case "full", "all", "entire", "end-to-end":
			return true
		}
	}
	return false
}

// countCriteria counts acceptance criteria: list items ("1.", "2)", "-",
// "*", "[ ]") when the text has any, otherwise its non-blank lines, so a
// criterion wrapped over two lines counts once in a numbered list.
func countCriteria(ac string) int {
	items, lines := 0, 0
	for _, l := range strings.Split(ac, "\n") {
		l = strings.TrimSpace(l)
		if l == "" {
			continue
		}
		lines++
		if isListItem(l) {
			items++
		}
	}
	if items > 0 {
		return items
	}
	return lines
}

func isListItem(l string) bool {
	if strings.HasPrefix(l, "- ") || strings.HasPrefix(l, "* ") || strings.HasPrefix(l, "[ ]") || strings.HasPrefix(l, "[x]") {
		return true
	}
	i := 0
	for i < len(l) && l[i] >= '0' && l[i] <= '9' {
		i++
	}
	return i > 0 && i < len(l) && (l[i] == '.' || l[i] == ')')
}

// metaTestEnv is the metadata key naming the shared test environment a
// ticket runs in (a local compose stack, a kind cluster, a staging
// namespace). Set anywhere in project → epic → story → ticket; the nearest
// level wins.
const metaTestEnv = "test_env"

// taskTestEnvs returns each ticket's effective test_env (project → epic →
// story → ticket metadata, nearest wins), normalized by testEnvValue.
// Tickets with no test_env are left out. Built from rows already loaded, so
// check_plan makes no per-ticket query.
func taskTestEnvs(project domain.Metadata, epics []domain.Epic, stories []domain.Story, tasks []domain.Task) map[int]string {
	epicMeta := make(map[int]domain.Metadata, len(epics))
	for _, e := range epics {
		epicMeta[e.ID] = e.Metadata
	}
	storyMeta := make(map[int]domain.Metadata, len(stories))
	for _, st := range stories {
		storyMeta[st.ID] = st.Metadata
	}
	out := map[int]string{}
	for _, t := range tasks {
		eff := project.Merge(epicMeta[t.EpicID]).Merge(storyMeta[t.StoryID]).Merge(t.Metadata)
		if env := testEnvValue(eff); env != "" {
			out[t.ID] = env
		}
	}
	return out
}

// testEnvValue reads test_env from effective metadata: trimmed and
// lowercased, so "Local-Compose " and "local-compose" are one environment.
// A missing, null, false or blank value is no environment ("").
func testEnvValue(m domain.Metadata) string {
	v, ok := m[metaTestEnv]
	if !ok || v == nil {
		return ""
	}
	if b, isBool := v.(bool); isBool && !b {
		return ""
	}
	return strings.ToLower(strings.TrimSpace(fmt.Sprint(v)))
}

// checkTestEnvs warns about tickets that use a shared test environment
// (test_env metadata) unsafely:
//   - shared_env_parallel: two open tickets share a test_env and neither
//     depends on the other (directly or transitively), so AMP can dispatch
//     both at once and they fight over one environment;
//   - test_without_cleanup: an open ticket with a test_env whose acceptance
//     criteria never say it tears the environment down, so it is left
//     running for the next ticket.
//
// Both are warnings, so the plan stays GO. Completed tickets and person's
// tickets are exempt (isTestEnvCheckExempt).
func checkTestEnvs(r *PlanReport, tasks []domain.Task, envs map[int]string) {
	if len(envs) == 0 {
		return
	}
	if groups := sharedEnvParallel(tasks, envs); len(groups) > 0 {
		var ids []int
		var lines []string
		for _, g := range groups {
			ids = append(ids, g.TaskIDs...)
			lines = append(lines, fmt.Sprintf("test_env %q: %s", g.Env, joinIDs(g.TaskIDs)))
		}
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "shared_env_parallel", Severity: "warn", TaskIDs: ids,
			Message: fmt.Sprintf("Tickets sharing a test environment can run at the same time (no dependency path between them): %s. AMP dispatches them in parallel, and they overwrite or tear down each other's environment.",
				strings.Join(lines, "; ")),
			Fix: "Serialize the tickets that share one environment with amp_set_task_dependencies (each depends_on the previous), or give each its own test_env.",
		})
	}
	var noCleanup []int
	for _, t := range tasks {
		if envs[t.ID] == "" || isTestEnvCheckExempt(t) {
			continue
		}
		if !mentionsTeardown(t.AcceptanceCriteria) {
			noCleanup = append(noCleanup, t.ID)
		}
	}
	if len(noCleanup) > 0 {
		r.Issues = append(r.Issues, PlanIssue{
			Kind: "test_without_cleanup", Severity: "warn", TaskIDs: noCleanup,
			Message: fmt.Sprintf("%s a test_env but no teardown in %s acceptance criteria: %s. The environment is left running, and the next ticket starts on its leftovers.",
				countNoun(len(noCleanup), "ticket uses", "tickets use"), pick(len(noCleanup), "its", "their"), joinIDs(noCleanup)),
			Fix: "Add an acceptance criterion that the ticket tears down everything it started (e.g. `docker ps -a --filter label=amp.ticket=<id>` shows nothing) with amp_update_task.",
		})
	}
}

// isTestEnvCheckExempt reports whether checkTestEnvs skips a ticket: done
// work or a person's ticket.
func isTestEnvCheckExempt(t domain.Task) bool {
	return t.State == domain.TaskStateCompleted || t.IsHuman()
}

// SharedEnvGroup is one test_env and the open tickets on it that some other
// open ticket on it can run alongside (no dependency path either way).
type SharedEnvGroup struct {
	Env     string
	TaskIDs []int
}

// sharedEnvParallel finds, per test_env, the open non-exempt tickets that
// have at least one unordered partner on the same env: neither reaches the
// other through DependencyIDs (followed transitively, through any ticket in
// tasks). Groups are sorted by env, ids ascending.
func sharedEnvParallel(tasks []domain.Task, envs map[int]string) []SharedEnvGroup {
	deps := make(map[int][]int, len(tasks))
	byEnv := map[string][]int{}
	for _, t := range tasks {
		deps[t.ID] = t.DependencyIDs
		if env := envs[t.ID]; env != "" && !isTestEnvCheckExempt(t) {
			byEnv[env] = append(byEnv[env], t.ID)
		}
	}
	ancestors := map[int]map[int]bool{}
	var walk func(id int) map[int]bool
	walk = func(id int) map[int]bool {
		if a, ok := ancestors[id]; ok {
			return a
		}
		a := map[int]bool{}
		ancestors[id] = a // set before recursing: a cycle ends here
		for _, d := range deps[id] {
			a[d] = true
			for x := range walk(d) {
				a[x] = true
			}
		}
		return a
	}
	envNames := make([]string, 0, len(byEnv))
	for env := range byEnv {
		envNames = append(envNames, env)
	}
	sort.Strings(envNames)
	var out []SharedEnvGroup
	for _, env := range envNames {
		ids := byEnv[env]
		sort.Ints(ids)
		hit := map[int]bool{}
		for i := 0; i < len(ids); i++ {
			for j := i + 1; j < len(ids); j++ {
				a, b := ids[i], ids[j]
				if !walk(a)[b] && !walk(b)[a] {
					hit[a], hit[b] = true, true
				}
			}
		}
		if len(hit) == 0 {
			continue
		}
		g := SharedEnvGroup{Env: env}
		for _, id := range ids {
			if hit[id] {
				g.TaskIDs = append(g.TaskIDs, id)
			}
		}
		out = append(out, g)
	}
	return out
}

// teardownRe matches acceptance-criteria wording that the environment is
// cleaned up: teardown, tear down, tear-down, tears down, torn down,
// cleanup, clean up, clean-up, cleaned up.
var teardownRe = regexp.MustCompile(`(?i)\b(tear(s|ing)?[\s-]?down|torn[\s-]down|clean(s|ed|ing)?[\s-]?up)\b`)

// mentionsTeardown reports whether acceptance criteria say the ticket
// tears down or cleans up what it started.
func mentionsTeardown(ac string) bool {
	return teardownRe.MatchString(ac)
}

func longestChain(tasks []domain.Task) int {
	deps := map[int][]int{}
	for _, t := range tasks {
		deps[t.ID] = t.DependencyIDs
	}
	memo := map[int]int{}
	var depth func(id int, seen map[int]bool) int
	depth = func(id int, seen map[int]bool) int {
		if v, ok := memo[id]; ok {
			return v
		}
		if seen[id] { // cycle guard (shouldn't happen)
			return 0
		}
		seen[id] = true
		best := 0
		for _, d := range deps[id] {
			if v := depth(d, seen); v > best {
				best = v
			}
		}
		delete(seen, id)
		memo[id] = best + 1
		return best + 1
	}
	longest := 0
	for _, t := range tasks {
		if v := depth(t.ID, map[int]bool{}); v > longest {
			longest = v
		}
	}
	return longest
}

// ---- Batch creation ----

// mergeTarget resolves one batch spec's merge_for before anything is created,
// and returns the link it means:
//   - target: what it names, for error messages — "ref build", "ticket 42",
//     or "" for no link;
//   - j: the spec index it names when it is a ref in this batch, else -1;
//   - id: the ticket id it names as a ticket (0 when it is a batch ref, whose
//     ticket doesn't exist yet).
//
// A value that is neither a ref in the batch nor a ticket id is an error
// naming what the caller wrote, so a broken link never reaches CreateTask as
// an id of 0 the caller never wrote (AMP #3218).
func mergeTarget(v any, byRef map[string]int) (target string, j, id int, err error) {
	if v == nil {
		return "", -1, 0, nil
	}
	if ref, isStr := v.(string); isStr {
		if ref = strings.TrimSpace(ref); ref != "" {
			if i, inBatch := byRef[ref]; inBatch {
				return "ref " + ref, i, 0, nil
			}
			// Not a ref, so it has to be a ticket id, written "42" or "#42".
			id, err := domain.ParseMergeFor(ref)
			if err != nil || id == 0 {
				return "", -1, 0, fmt.Errorf("merge_for names %q, which is neither a ref in this batch nor a ticket id", ref)
			}
			return fmt.Sprintf("ticket %d", id), -1, id, nil
		}
		return "", -1, 0, nil // empty: no link
	}
	id, err = domain.ParseMergeFor(v)
	if err != nil {
		return "", -1, 0, err
	}
	return fmt.Sprintf("ticket %d", id), -1, id, nil
}

// TaskSpec is one ticket in a batch: Ref names it within the batch, and
// DependsOn lists the refs (or "#id" / id of existing tickets) it waits on.
type TaskSpec struct {
	Ref                string
	StoryID            int
	Name               string
	Description        string
	AcceptanceCriteria string
	Priority           string
	AssignedTo         string
	Owner              string
	DependsOn          []string
	StartAt            *time.Time
	Metadata           domain.Metadata
	Performer          string
	HumanReason        string
	// Ask: a judgment ticket's question and options (input only).
	Ask *domain.Ask
	// DecideBy: a person's ticket's decide-by date (#146).
	DecideBy *time.Time
}

// HumanNeedsOwner refuses a human ticket nobody would do.
const HumanNeedsOwner = "a human ticket needs an owner: the person who does it (owner: their email, or leave it out for yourself)"

// CreatedTask maps a batch ref to the ticket created for it.
type CreatedTask struct {
	Ref          string `json:"ref"`
	ID           int    `json:"id"`
	State        string `json:"state"`
	Dependencies []int  `json:"dependency_ids"`
	// DecisionDoc: its ask rendered its decision doc.
	DecisionDoc bool `json:"decision_doc,omitempty"`
}

// CreateTasks creates a batch of tickets with their dependency graph in one
// go: dependencies may point at other tickets in the batch (by ref) or at
// existing tickets. Everything is checked — unknown refs, other projects,
// cycles — before anything is created, then tickets are created in
// dependency order.
func (s *Service) CreateTasks(ctx context.Context, p authz.Principal, projectID int, specs []TaskSpec) ([]CreatedTask, []string, error) {
	if len(specs) == 0 {
		return nil, nil, authz.BadRequest("tasks is empty")
	}
	if len(specs) > 100 {
		return nil, nil, authz.BadRequest("at most 100 tasks per batch")
	}
	byRef := map[string]int{}
	for i, sp := range specs {
		ref := strings.TrimSpace(sp.Ref)
		if ref == "" {
			return nil, nil, authz.BadRequest("task %d in the batch needs a ref (a short name other tasks can depend on)", i+1)
		}
		if _, dup := byRef[ref]; dup {
			return nil, nil, authz.BadRequest("ref %q is used twice", ref)
		}
		byRef[ref] = i
		specs[i].Ref = ref
		perf, reason, err := domain.NormalizePerformer(sp.Performer, sp.HumanReason)
		if err != nil {
			return nil, nil, authz.BadRequest("%q: %v", ref, err)
		}
		if o := strings.ToLower(strings.TrimSpace(sp.Owner)); perf == domain.PerformerHuman && (o == "none" || o == "unassigned") {
			return nil, nil, authz.BadRequest("%q: %s", ref, HumanNeedsOwner)
		}
		if err := s.checkHumanBrief(p, perf, sp.Description, sp.AcceptanceCriteria, reason, sp.Ask, ref); err != nil {
			return nil, nil, err
		}
		if err := domain.CheckDecideBy(perf, sp.DecideBy); err != nil {
			return nil, nil, authz.BadRequest("%q: %v", ref, err)
		}
		if err := s.checkSuggestedDecideBy(p, nil, sp.DecideBy, false, time.Now()); err != nil {
			return nil, nil, authz.BadRequest("%q: %v", ref, err)
		}
		specs[i].Performer, specs[i].HumanReason = perf, reason
	}

	// Resolve dependencies: batch refs, or existing ticket ids.
	refDeps := make([][]int, len(specs)) // indexes into specs
	idDeps := make([][]int, len(specs))  // existing ticket ids
	var existing []int
	dependedOn := map[int]bool{}
	for i, sp := range specs {
		for _, d := range sp.DependsOn {
			d = strings.TrimSpace(d)
			if j, ok := byRef[d]; ok {
				if j == i {
					return nil, nil, authz.BadRequest("%q can't depend on itself", sp.Ref)
				}
				refDeps[i] = append(refDeps[i], j)
				dependedOn[j] = true
				continue
			}
			var id int
			if _, err := fmt.Sscanf(strings.TrimPrefix(d, "#"), "%d", &id); err != nil || id <= 0 {
				return nil, nil, authz.BadRequest("%q depends on %q, which is neither a ref in this batch nor a ticket id", sp.Ref, d)
			}
			idDeps[i] = append(idDeps[i], id)
			existing = append(existing, id)
		}
	}
	if _, err := s.ValidateDependencies(ctx, projectID, 0, existing); err != nil {
		return nil, nil, err
	}

	// Dependency order (Kahn); anything left over is in a cycle.
	waiting := make([]int, len(specs))
	dependents := make([][]int, len(specs))
	for i := range specs {
		waiting[i] = len(refDeps[i])
		for _, j := range refDeps[i] {
			dependents[j] = append(dependents[j], i)
		}
	}
	var order, queue []int
	for i := range specs {
		if waiting[i] == 0 {
			queue = append(queue, i)
		}
	}
	for len(queue) > 0 {
		i := queue[0]
		queue = queue[1:]
		order = append(order, i)
		for _, k := range dependents[i] {
			if waiting[k]--; waiting[k] == 0 {
				queue = append(queue, k)
			}
		}
	}
	if len(order) != len(specs) {
		var cyc []string
		for i := range specs {
			if waiting[i] > 0 {
				cyc = append(cyc, specs[i].Ref)
			}
		}
		return nil, nil, authz.BadRequest("these tasks depend on each other in a cycle: %s", strings.Join(cyc, ", "))
	}

	// merge_for may name a ref in this batch, so a merge step and the ticket
	// whose PR it tracks can be planned in one call (AMP #3009). Every way a
	// link can be wrong is refused HERE, before the creation loop below: a
	// refusal from inside that loop leaves behind the tickets it already
	// created — a plan half made that the caller has to clean up by hand —
	// and a ref link the loop can't resolve reaches it as ids[j] == 0, which
	// CreateTask then reports as "got 0" (AMP #3218).
	mergeRef := map[int]int{}        // spec index -> spec index of the ticket whose merge it tracks
	mergeID := map[int]int{}         // spec index -> id of the ticket whose merge it tracks, when one exists already
	mergeFrom := map[string]string{} // merge target -> ref of the step already tracking it
	// pos is where each spec sits in the creation order, so a ref link can be
	// checked against the ids that exist when its step is created.
	pos := make([]int, len(specs))
	for p, i := range order {
		pos[i] = p
	}
	for i, sp := range specs {
		target, j, id, err := mergeTarget(sp.Metadata[domain.MetaMergeFor], byRef)
		if err != nil {
			return nil, nil, authz.BadRequest("%q: %v", sp.Ref, err)
		}
		if target == "" {
			continue // no link at all
		}
		if prev, dup := mergeFrom[target]; dup {
			return nil, nil, authz.BadRequest("two steps in this batch track the same merge (%q and %q, both merge_for %s); "+
				"one step per merge", prev, sp.Ref, strings.TrimPrefix(target, "ref "))
		}
		mergeFrom[target] = sp.Ref
		if sp.Performer != domain.PerformerHuman {
			return nil, nil, authz.BadRequest("%q: merge_for belongs on a person's merge step (performer \"human\")", sp.Ref)
		}
		if j < 0 {
			// A ticket id: CreateTask checks it against the project, and a step
			// that doesn't exist yet can't name itself by id.
			mergeID[i] = id
			continue
		}
		if j == i {
			return nil, nil, authz.BadRequest("%q can't track its own merge", sp.Ref)
		}
		if pos[j] > pos[i] {
			return nil, nil, authz.BadRequest("%q: merge_for is the ref %q, whose ticket is created after the step, so there is no ticket "+
				"to link yet; list %q before %q, or make %q depend on %q (a merge step comes after the work it merges)",
				sp.Ref, specs[j].Ref, specs[j].Ref, sp.Ref, sp.Ref, specs[j].Ref)
		}
		mergeRef[i] = j
	}

	ids := make([]int, len(specs))
	out := make([]CreatedTask, len(specs))
	tasks := make([]*domain.Task, len(specs))
	for _, i := range order {
		sp := specs[i]
		deps := append([]int(nil), idDeps[i]...)
		for _, j := range refDeps[i] {
			deps = append(deps, ids[j])
		}
		meta := sp.Metadata
		// Store the link as the ticket id, whatever the caller wrote: a batch
		// ref resolved to the ticket just created, or the id it named. The
		// pre-creation pass refused every link whose target isn't created
		// before its step, so ids[mergeRef[i]] exists here.
		if forID, linked := mergeRef[i]; linked {
			mergeID[i] = ids[forID]
		}
		if forID, linked := mergeID[i]; linked {
			meta = domain.Metadata{domain.MetaMergeFor: forID}
			for k, v := range sp.Metadata {
				if k != domain.MetaMergeFor {
					meta[k] = v
				}
			}
		}
		t, _, err := s.createTask(ctx, p, domain.CreateTaskRequest{
			ProjectID: projectID, StoryID: sp.StoryID, Name: sp.Name, Description: sp.Description,
			AcceptanceCriteria: sp.AcceptanceCriteria, Priority: sp.Priority, AssignedTo: sp.AssignedTo,
			DependencyIDs: deps, StartAt: sp.StartAt, Metadata: meta,
			Performer: sp.Performer, HumanReason: sp.HumanReason, Ask: sp.Ask, DecideBy: sp.DecideBy,
		}, sp.Owner, true)
		if err != nil {
			var made []string
			for _, c := range out {
				if c.ID != 0 {
					made = append(made, fmt.Sprintf("%s=#%d", c.Ref, c.ID))
				}
			}
			return out, nil, fmt.Errorf("creating %q failed (%v); already created: %s", sp.Ref, err, strings.Join(made, ", "))
		}
		ids[i] = t.ID
		out[i] = CreatedTask{Ref: sp.Ref, ID: t.ID, State: string(t.State), Dependencies: t.DependencyIDs}
		tasks[i] = t
	}

	var warnings []string
	// Decision docs last, so each lists the batch tickets that wait on it.
	for i, sp := range specs {
		if sp.Ask == nil {
			continue
		}
		if s.draftDecisionDoc(ctx, p, tasks[i], sp.Ask) {
			out[i].DecisionDoc = true
		} else {
			warnings = append(warnings, fmt.Sprintf("%q: %s", sp.Ref, DecisionDocWarning))
		}
	}
	if len(specs) > 1 {
		var loose []string
		for i, sp := range specs {
			if len(refDeps[i]) == 0 && len(idDeps[i]) == 0 && !dependedOn[i] {
				loose = append(loose, sp.Ref)
			}
		}
		if len(loose) > 0 {
			warnings = append(warnings, fmt.Sprintf("These tasks are not connected to the rest of the batch (no dependencies either way), so they "+
				"can all be dispatched at once: %s. If that's not intended, wire them with amp_set_task_dependencies.", strings.Join(loose, ", ")))
		}
	}
	return out, warnings, nil
}

// ---- Deleting ----
//
// Deleting tickets removes their dependency rows, but tickets elsewhere that
// waited on them hold the dependency in memory and may be blocked on it. So
// every delete finds those dependents first and has them re-read their
// dependencies afterwards.

// DeleteTask deletes a ticket (permission already checked).
func (s *Service) DeleteTask(ctx context.Context, p authz.Principal, t *domain.Task) ([]int, error) {
	dependents, err := s.deleteTickets(ctx, p, t.ProjectID, []int{t.ID}, func() error {
		return s.Repo.DeleteTask(ctx, t.ID)
	}, &actor.MsgDeleteTask{TaskID: t.ID})
	if err == nil {
		// The live "re-read" signal (a task.updated that isn't a ticket): every
		// entry point, REST or MCP, sends it, so open views drop the ticket.
		s.publishDeleted(t.ProjectID, map[string]interface{}{"task_id": t.ID, "deleted": true})
		s.audit(ctx, p, domain.AuditEntry{Action: "task.delete", ProjectID: intRef(t.ProjectID), TargetType: "task", TargetID: idStr(t.ID),
			Summary: fmt.Sprintf("deleted ticket #%d %q", t.ID, t.Name), Details: map[string]any{"story_id": t.StoryID, "state": t.State}})
	}
	return dependents, err
}

// DeleteStory deletes a story and its tickets (permission already checked).
func (s *Service) DeleteStory(ctx context.Context, p authz.Principal, st *domain.Story) error {
	ids, err := s.Repo.TaskIDsInStories(ctx, []int{st.ID})
	if err != nil {
		return err
	}
	_, err = s.deleteTickets(ctx, p, st.ProjectID, ids, func() error {
		if err := s.Repo.TrashGroup(ctx, repository.GroupStory, st.ID, ids, deleterOf(p)); err != nil {
			return err
		}
		return s.Repo.DeleteStory(ctx, st.ID)
	}, &actor.MsgDeleteStory{StoryID: st.ID})
	if err == nil {
		s.publishDeleted(st.ProjectID, map[string]interface{}{"story_id": st.ID, "task_ids": ids, "deleted": true})
		s.audit(ctx, p, domain.AuditEntry{Action: "story.delete", ProjectID: intRef(st.ProjectID), TargetType: "story", TargetID: idStr(st.ID),
			Summary: fmt.Sprintf("deleted story %q and its %d tickets", st.Name, len(ids)), Details: map[string]any{"task_ids": ids}})
	}
	return err
}

// DeleteEpic deletes an epic, its stories, and their tickets (permission
// already checked).
func (s *Service) DeleteEpic(ctx context.Context, p authz.Principal, e *domain.Epic) error {
	ids, err := s.Repo.TaskIDsInEpic(ctx, e.ID)
	if err != nil {
		return err
	}
	_, err = s.deleteTickets(ctx, p, e.ProjectID, ids, func() error {
		if err := s.Repo.TrashGroup(ctx, repository.GroupEpic, e.ID, ids, deleterOf(p)); err != nil {
			return err
		}
		return s.Repo.DeleteEpic(ctx, e.ID)
	}, &actor.MsgDeleteEpic{EpicID: e.ID})
	if err == nil {
		s.publishDeleted(e.ProjectID, map[string]interface{}{"epic_id": e.ID, "task_ids": ids, "deleted": true})
		s.audit(ctx, p, domain.AuditEntry{Action: "epic.delete", ProjectID: intRef(e.ProjectID), TargetType: "epic", TargetID: idStr(e.ID),
			Summary: fmt.Sprintf("deleted epic %q with its stories and %d tickets", e.Name, len(ids)), Details: map[string]any{"task_ids": ids}})
	}
	return err
}

// publishDeleted tells open views something was deleted: a task.updated
// whose payload isn't a ticket. The UI's board store removes a deleted
// ticket ({task_id, deleted}) and re-reads the project for a deleted story
// or epic (lib/boardStore.ts applySignal).
func (s *Service) publishDeleted(projectID int, payload map[string]interface{}) {
	s.Registry.Publish(domain.Event{Type: domain.EventTaskUpdated, ProjectID: projectID, Payload: payload, At: time.Now()})
}

// guardDeletedHumanGates refuses, off the web UI, deleting an open human
// ticket (directly, or with its story or epic): that would remove a person's
// gate without the person. Completed human tickets can still be deleted.
func (s *Service) guardDeletedHumanGates(ctx context.Context, p authz.Principal, projectID int, ids []int) error {
	if p.InUI() {
		return nil
	}
	for _, id := range ids {
		t, err := s.Repo.GetTask(ctx, id)
		if err != nil {
			return err
		}
		if t.IsHuman() && t.State != domain.TaskStateCompleted {
			return authz.UIOnly(fmt.Sprintf("Deleting ticket %d (a person's open ticket)", id), s.TaskURL(projectID, id))
		}
	}
	return nil
}

// deleterOf is who the trash records as deleting something.
func deleterOf(p authz.Principal) *int {
	if !p.HasUser() {
		return nil
	}
	uid := p.UserID
	return &uid
}

// deleteTickets runs a delete, evicts the deleted work from the project's
// actors (msg is a delete message without its reply channel), and updates
// the tickets that depended on what was deleted. It returns those tickets.
func (s *Service) deleteTickets(ctx context.Context, p authz.Principal, projectID int, ids []int, del func() error, msg interface{}) ([]int, error) {
	if err := s.guardDeletedHumanGates(ctx, p, projectID, ids); err != nil {
		return nil, err
	}
	// Off the web UI, a held ticket isn't deleted: it waits for a person (#126).
	if err := s.refuseIfAnyHeld(ctx, p, ids, "task.delete"); err != nil {
		return nil, err
	}
	dependents, err := s.Repo.Dependents(ctx, ids)
	if err != nil {
		return nil, err
	}
	// Keep a copy in the trash so the deletion can be undone.
	if err := s.Repo.TrashTasks(ctx, ids, deleterOf(p)); err != nil {
		return nil, err
	}
	if err := del(); err != nil {
		return nil, err
	}
	pid, err := s.Registry.Get(projectID)
	if err != nil {
		return nil, err
	}
	replyCh := make(chan actor.ReplySimple, 1)
	switch m := msg.(type) {
	case *actor.MsgDeleteTask:
		m.ReplyCh = replyCh
	case *actor.MsgDeleteStory:
		m.ReplyCh = replyCh
	case *actor.MsgDeleteEpic:
		m.ReplyCh = replyCh
	}
	s.Registry.System().Root.Send(pid, msg)
	actor.Await(ctx, replyCh)
	// Deleted tickets wait on nobody (#126).
	if err := s.Repo.ClearTasksHeld(ctx, ids); err != nil {
		slog.Warn("clear held receipts on delete", "task_ids", ids, "err", err)
	}
	s.ReconcileDependents(ctx, projectID, dependents, ids)
	var kept []int
	gone := map[int]bool{}
	for _, id := range ids {
		gone[id] = true
	}
	for _, id := range dependents {
		if !gone[id] {
			kept = append(kept, id)
		}
	}
	return kept, nil
}

// ---- Answering an agent's question ----

// AnswerQuestion answers a question: a ticket an agent blocked with a reason
// because it needs a person. The answer, if any, is posted as a comment first; then
// the ticket goes back to ready, or to waiting if it still depends on
// unfinished work.
func (s *Service) AnswerQuestion(ctx context.Context, p authz.Principal, taskID int, answer string) (*domain.Task, error) {
	return s.AnswerWithOption(ctx, p, taskID, answer, nil, "")
}

// AnswerWithOption answers a ticket's question, choosing one of its options
// when option is set (#130): the answer posted is "Chose: <label>" with any
// note after it, so the agent receives the option itself. Without option
// it's AnswerQuestion.
//
// The caller sends the label it showed with the index: the question may have
// changed since (a new block with other options), and an index alone would
// then choose an option the person never saw. A label that no longer matches
// the stored option is refused with 409.
func (s *Service) AnswerWithOption(ctx context.Context, p authz.Principal, taskID int, answer string, option *int, label string) (*domain.Task, error) {
	t, _, err := s.LoadTask(ctx, p, taskID, authz.TaskWork)
	if err != nil {
		return nil, err
	}
	if option != nil {
		if !openQuestion(t) {
			return nil, authz.BadRequest("ticket %d has no open question: only a ticket blocked with a reason (amp_block_task) can be answered", taskID)
		}
		if t.Question == nil || len(t.Question.Options) == 0 {
			return nil, authz.BadRequest("ticket %d's question has no options to choose from: answer it in words", taskID)
		}
		label = strings.TrimSpace(label)
		if label == "" {
			return nil, authz.BadRequest("option_label is required with option: the label of the option that was chosen, so an answer never lands on a question that changed")
		}
		stored, err := t.Question.Choose(*option)
		if err != nil || !strings.EqualFold(strings.TrimSpace(stored), label) {
			return nil, &authz.Error{Status: 409, Msg: fmt.Sprintf("The question on ticket %d changed since it was shown: %q is no longer one of its options. Reload the ticket and choose again.", taskID, label)}
		}
		answer = domain.ChosenAnswer(stored, answer)
	}
	return s.answer(ctx, p, t, answer)
}

// openQuestion reports whether t is blocked on a question a person answers.
func openQuestion(t *domain.Task) bool {
	return t.State == domain.TaskStateBlocked && t.BlockReason != "" && !strings.HasPrefix(t.BlockReason, "scheduled:")
}

// answerAttribution is how an answer is recorded: by the person in the web
// UI, or "relayed by agent" when it came over MCP or a token (a manager
// passing on what its person said), so nobody mistakes it for the person's
// own click.
func answerAttribution(p authz.Principal) (author, detail string) {
	if p.InUI() {
		return p.Email, "Question answered by " + p.Label() + " in the AMP web UI"
	}
	return p.Label() + " (relayed by agent)", "Question answered for " + p.Label() + ", relayed by agent (" + p.Channel + ")"
}

// answer posts answer on t (already checked) and sends it back to ready.
func (s *Service) answer(ctx context.Context, p authz.Principal, t *domain.Task, answer string) (*domain.Task, error) {
	taskID := t.ID
	if !openQuestion(t) {
		return nil, authz.BadRequest("ticket %d has no open question: only a ticket blocked with a reason (amp_block_task) can be answered", taskID)
	}
	author, detail := answerAttribution(p)
	if answer = strings.TrimSpace(answer); answer != "" {
		added := make(chan actor.ReplyAddComment, 1)
		if err := s.Registry.Send(t.ProjectID, &actor.MsgAddComment{Req: domain.AddCommentRequest{
			TaskID: taskID, Author: author, Body: answer, AuthorUserID: p.UserRef(),
		}, ReplyCh: added}); err != nil {
			return nil, err
		}
		if r := actor.Await(ctx, added); r.Err != nil {
			return nil, r.Err
		}
	}
	set := make(chan actor.ReplySimple, 1)
	if err := s.Registry.Send(t.ProjectID, &actor.MsgSetTaskState{TaskID: taskID, State: domain.TaskStateBacklog, Reason: detail, By: p.UserRef(), ByName: author, ReplyCh: set}); err != nil {
		return nil, err
	}
	if r := actor.Await(ctx, set); r.Err != nil {
		return nil, r.Err
	}
	// A ticket scheduled before it got its question is held by its schedule
	// again: the set to backlog above stopped its timer, and a future start_at
	// must not let it be dispatched early (nor a restart re-schedule it later,
	// so the live board and the board after a restart agree). Read start_at
	// from the actor, not the copy loaded before the call. A start time that
	// has passed leaves it to backlog or its dependencies, as before.
	cur := make(chan actor.ReplyGetTask, 1)
	if err := s.Registry.Send(t.ProjectID, &actor.MsgGetTask{TaskID: taskID, ReplyCh: cur}); err != nil {
		return nil, err
	}
	c := actor.Await(ctx, cur)
	if c.Err != nil {
		return nil, c.Err
	}
	if c.Task != nil && c.Task.StartAt != nil && c.Task.StartAt.After(time.Now()) {
		at := *c.Task.StartAt
		sched := make(chan actor.ReplySimple, 1)
		if err := s.Registry.Send(t.ProjectID, &actor.MsgSetTaskStartAt{TaskID: taskID, StartAt: &at, ReplyCh: sched}); err != nil {
			return nil, err
		}
		if r := actor.Await(ctx, sched); r.Err != nil {
			return nil, r.Err
		}
	}
	// Back to waiting if a dependency is unfinished. A ticket held by its
	// schedule is left alone here; its release checks dependencies when it fires.
	rec := make(chan actor.ReplySimple, 1)
	if err := s.Registry.Send(t.ProjectID, &actor.MsgReconcileDeps{TaskID: taskID, ReplyCh: rec}); err != nil {
		return nil, err
	}
	if r := actor.Await(ctx, rec); r.Err != nil {
		return nil, r.Err
	}
	got := make(chan actor.ReplyGetTask, 1)
	if err := s.Registry.Send(t.ProjectID, &actor.MsgGetTask{TaskID: taskID, ReplyCh: got}); err != nil {
		return nil, err
	}
	r := actor.Await(ctx, got)
	return r.Task, r.Err
}

// ---- Plan approval ----

// Plan approval is per ticket (AMP #2198, option D of #2197). A person in
// the web UI approves specific tickets; each records approved_at and
// approved_by, and a ticket is approved iff approved_at >= planned_at. By
// default a person approves only their own tickets (Task.ApprovesAsOwn);
// approving anyone else's is "on behalf" of its owner: asked for
// explicitly (on_behalf) and allowed to project leads, owners and admins.
// See KB architecture/plan-approval.md, "The approve-plan contract".

// ApproveRequest says which tickets a person approves.
type ApproveRequest struct {
	// TaskIDs are the tickets to approve. nil (missing) means the default:
	// every open ticket awaiting approval that the caller approves as their
	// own, or everyone's when OnBehalf is set. Tickets that are completed
	// or already approved are skipped.
	TaskIDs []int `json:"task_ids"`
	// AsOf, when set, is the newest planned_at the person was shown: only
	// tickets planned at or before it are approved.
	AsOf *time.Time `json:"as_of"`
	// OnBehalf allows approving tickets that aren't the caller's own.
	OnBehalf bool `json:"on_behalf"`
}

// ApprovedTicket is a ticket an approve call approved.
type ApprovedTicket struct {
	TaskID      int  `json:"task_id"`
	OwnerUserID *int `json:"owner_user_id"`
	// OnBehalf: the ticket wasn't the approver's own.
	OnBehalf bool `json:"on_behalf"`
}

// AwaitingTicket is an open ticket still waiting for a person to approve it.
type AwaitingTicket struct {
	TaskID      int  `json:"task_id"`
	OwnerUserID *int `json:"owner_user_id"`
	// Yours: the caller would approve it as their own (Task.ApprovesAsOwn).
	Yours bool `json:"yours"`
}

// ApproveResult is what an approve call did and what still awaits.
type ApproveResult struct {
	// Project is the project after the call; plan_approved_at/by are its
	// last approval (moved only when this call approved something).
	Project *domain.Project `json:"project"`
	// Approved are the tickets this call approved, by id.
	Approved        []int            `json:"approved"`
	ApprovedTickets []ApprovedTicket `json:"approved_tickets"`
	// AwaitingApproval are every open ticket in the project still awaiting
	// approval afterwards, anyone's (as before #2198), and StillAwaiting
	// the same with owners; AwaitingYours the caller's own among them.
	AwaitingApproval []int            `json:"awaiting_approval"`
	StillAwaiting    []AwaitingTicket `json:"still_awaiting"`
	AwaitingYours    []int            `json:"awaiting_yours"`
	// Skipped are requested tickets this call didn't approve, with why.
	Skipped map[string]string `json:"skipped,omitempty"`
	// OnBehalf: at least one approved ticket was someone else's.
	OnBehalf bool `json:"on_behalf"`
}

// ApprovePlan approves the caller's own tickets awaiting approval: the
// default ApproveTickets. MCP's amp_approve_plan calls it only to be
// refused (approval is for a person in the web UI).
func (s *Service) ApprovePlan(ctx context.Context, p authz.Principal, projectID int) (*domain.Project, error) {
	r, err := s.ApproveTickets(ctx, p, projectID, ApproveRequest{})
	if err != nil {
		return nil, err
	}
	return r.Project, nil
}

// ApproveTickets records a person's approval of tickets in the project's
// plan (see ApproveRequest). Only a person in the web UI, with at least
// member access, approves. Approving tickets that aren't the caller's own
// needs req.OnBehalf and lead access or above; otherwise nothing is
// approved (403). Each approved ticket gets a history entry, and the call
// one plan.approve audit row naming the tickets and their owners.
func (s *Service) ApproveTickets(ctx context.Context, p authz.Principal, projectID int, req ApproveRequest) (*ApproveResult, error) {
	lvl, err := s.Authz.RequireProject(ctx, p, projectID, authz.Member)
	if err != nil {
		if authz.StatusOf(err, 0) == 403 {
			s.AuditApproveDenied(ctx, p, projectID, req, nil, err)
		}
		return nil, err
	}
	if err := authz.RequireUI(p, "Plan approval", s.PlanURL(projectID)); err != nil {
		s.AuditApproveDenied(ctx, p, projectID, req, nil, err)
		return nil, err
	}
	tasks, err := s.Repo.ListTasks(ctx, projectID, "")
	if err != nil {
		return nil, err
	}
	byID := make(map[int]*domain.Task, len(tasks))
	for i := range tasks {
		byID[tasks[i].ID] = &tasks[i]
	}
	awaits := func(t *domain.Task) bool { return t.State != domain.TaskStateCompleted && !t.Approved() }

	// Which tickets: the ones asked for, or by default the caller's own
	// awaiting ones (everyone's with on_behalf).
	var picked []*domain.Task
	skipped := map[string]string{}
	if req.TaskIDs != nil {
		seen := map[int]bool{}
		for _, id := range req.TaskIDs {
			t, ok := byID[id]
			if !ok {
				return nil, authz.BadRequest("ticket %d is not in project %d; nothing was approved", id, projectID)
			}
			if seen[id] {
				continue
			}
			seen[id] = true
			switch {
			case t.State == domain.TaskStateCompleted:
				skipped[idStr(id)] = "it is completed"
			case t.Approved():
				skipped[idStr(id)] = "it is already approved"
			default:
				picked = append(picked, t)
			}
		}
	} else {
		for i := range tasks {
			if t := &tasks[i]; awaits(t) && (req.OnBehalf || t.ApprovesAsOwn(p.UserID)) {
				picked = append(picked, t)
			}
		}
	}
	slices.SortFunc(picked, func(a, b *domain.Task) int { return a.ID - b.ID })

	// Someone else's tickets: only on_behalf, and only for a lead or above.
	var others []int
	for _, t := range picked {
		if !t.ApprovesAsOwn(p.UserID) {
			others = append(others, t.ID)
		}
	}
	if len(others) > 0 && !req.OnBehalf {
		err := authz.Forbidden("tickets %v aren't yours (they're owned by, or were planned by, someone else); approving them is "+
			"approving on their owner's behalf: send on_behalf: true (project leads, owners and admins only), or approve only your "+
			"own tickets. Nothing was approved.", others)
		s.AuditApproveDenied(ctx, p, projectID, req, others, err)
		return nil, err
	}
	if len(others) > 0 && lvl < authz.Lead {
		err := authz.Forbidden("approving other people's tickets %v on their behalf needs lead access or above on project %d; "+
			"you can approve your own tickets, and their owners (or a lead) approve theirs. Nothing was approved.", others, projectID)
		s.AuditApproveDenied(ctx, p, projectID, req, others, err)
		return nil, err
	}

	// Approve each through its task actor, which re-checks it as it is now.
	names := map[int]string{}
	ownerLabel := func(t *domain.Task) string {
		who := t.OwnerUserID
		if who == nil {
			who = t.CreatedBy
		}
		if who == nil {
			return "nobody (unassigned)"
		}
		if n, ok := names[*who]; ok {
			return n
		}
		n := fmt.Sprintf("user %d", *who)
		if u, err := s.Repo.GetUserByID(ctx, *who); err == nil && u.Email != "" {
			n = u.Email
		}
		if t.OwnerUserID == nil {
			n += " (unassigned, planned by them)"
		}
		names[*who] = n
		return n
	}
	res := &ApproveResult{Approved: []int{}, ApprovedTickets: []ApprovedTicket{}, AwaitingYours: []int{}}
	owners := map[string]any{}
	onBehalfOf := []any{}
	// A ticket that fails (trashed since the list above, a DB error, no
	// reply in time) is skipped with the reason, not fatal: the tickets
	// already approved stay approved, so the call must still stamp, audit and
	// publish them (AMP #2219). If the request itself ends, the tickets not
	// yet sent aren't tried.
	var stopped error
	for _, t := range picked {
		if stopped = ctx.Err(); stopped != nil {
			skipped[idStr(t.ID)] = fmt.Sprintf("not tried: the request ended first (%v)", stopped)
			continue
		}
		own := t.ApprovesAsOwn(p.UserID)
		msg := &actor.MsgApproveTask{TaskID: t.ID, AsOf: req.AsOf, ExpectOwner: t.OwnerUserID, By: p.UserRef(), ByName: p.Label()}
		if !own {
			msg.OnBehalfOf = ownerLabel(t)
		}
		replyCh := make(chan actor.ReplyApproveTask, 1)
		msg.ReplyCh = replyCh
		if err := s.Registry.Send(projectID, msg); err != nil {
			skipped[idStr(t.ID)] = "couldn't approve it: " + err.Error()
			continue
		}
		reply := actor.Await(ctx, replyCh)
		if reply.Err != nil {
			skipped[idStr(t.ID)] = "couldn't approve it: " + reply.Err.Error()
			continue
		}
		if !reply.Approved {
			skipped[idStr(t.ID)] = reply.Why
			continue
		}
		res.Approved = append(res.Approved, t.ID)
		res.ApprovedTickets = append(res.ApprovedTickets, ApprovedTicket{TaskID: t.ID, OwnerUserID: t.OwnerUserID, OnBehalf: !own})
		owners[idStr(t.ID)] = t.OwnerUserID
		if !own {
			res.OnBehalf = true
			onBehalfOf = append(onBehalfOf, msg.OnBehalfOf)
		}
	}
	if len(skipped) > 0 {
		res.Skipped = skipped
	}

	if stopped == nil {
		stopped = ctx.Err() // ended while awaiting the last reply
	}

	// From here on the approvals are done and must be recorded, even if the
	// request has ended or a read below fails: stamp, audit and publish on a
	// context the caller can't cancel, and report any error only after.
	fin, cancel := context.WithTimeout(context.WithoutCancel(ctx), 30*time.Second)
	defer cancel()
	var failed error
	// The project's "last approved ... by" moves only when something was
	// approved: a click that approved nothing (a stale page) takes no credit.
	if len(res.Approved) > 0 {
		res.Project, err = s.Repo.RecordPlanApproval(fin, projectID, p.UserRef())
	} else {
		res.Project, err = s.Repo.GetProject(fin, projectID)
	}
	if err != nil {
		failed = err
	}
	awaiting, err := s.Repo.TasksAwaitingApproval(fin, projectID)
	if err != nil && failed == nil {
		failed = err
	}
	res.AwaitingApproval, res.StillAwaiting = make([]int, 0, len(awaiting)), make([]AwaitingTicket, 0, len(awaiting))
	for _, a := range awaiting {
		yours := (&domain.Task{OwnerUserID: a.OwnerUserID, CreatedBy: a.CreatedBy}).ApprovesAsOwn(p.UserID)
		res.AwaitingApproval = append(res.AwaitingApproval, a.ID)
		res.StillAwaiting = append(res.StillAwaiting, AwaitingTicket{TaskID: a.ID, OwnerUserID: a.OwnerUserID, Yours: yours})
		if yours {
			res.AwaitingYours = append(res.AwaitingYours, a.ID)
		}
	}

	// Who approved, from where and with what client come from the request
	// (fillAuditContext). The row also says which tickets the approval
	// covered (ids and count, plus the plan's link) and which version of
	// the plan was approved: plan_as_of is the as_of the page sent (the
	// plan as the person saw it), or when not sent, the approval time.
	approvedAt := time.Now().UTC()
	details := map[string]any{
		"channel": p.Channel, "approved": res.Approved, "owners": owners, "approved_by": p.UserRef(),
		"on_behalf": res.OnBehalf, "on_behalf_of": onBehalfOf, "still_awaiting": res.AwaitingApproval,
		"approved_count": len(res.Approved), "plan_url": s.PlanURL(projectID),
		"approved_at": approvedAt.Format(time.RFC3339Nano), "plan_as_of": approvedAt.Format(time.RFC3339Nano),
	}
	if req.AsOf != nil {
		details["as_of"] = req.AsOf.UTC().Format(time.RFC3339Nano)
		details["plan_as_of"] = details["as_of"]
	}
	if req.TaskIDs != nil {
		details["task_ids"] = req.TaskIDs
	}
	if len(skipped) > 0 {
		details["skipped"] = skipped
	}
	if failed != nil {
		details["error"] = failed.Error()
	}
	name := fmt.Sprintf("project %d", projectID)
	if res.Project != nil {
		name = res.Project.Name
	}
	summary := fmt.Sprintf("approved %d ticket(s) in the plan of %s", len(res.Approved), name)
	if res.OnBehalf {
		summary += ", some on their owners' behalf"
	}
	s.audit(fin, p, domain.AuditEntry{Action: "plan.approve", ProjectID: intRef(projectID), TargetType: "project", TargetID: idStr(projectID),
		TargetName: name, Summary: summary, Details: details})
	// Published here, not by the REST or MCP handler, so every way of
	// approving refreshes open My work and Flight plan pages the same way.
	if res.Project != nil {
		s.Registry.Publish(domain.Event{Type: domain.EventProjectUpdated, ProjectID: projectID, Payload: res.Project, At: time.Now()})
	}
	switch {
	case stopped != nil:
		return nil, fmt.Errorf("plan approval stopped early (%w); approved %v before it did, the rest weren't approved", stopped, res.Approved)
	case failed != nil:
		return nil, fmt.Errorf("plan approval: approved %v, then couldn't read the result: %w", res.Approved, failed)
	}
	return res, nil
}

package mcp

import (
	"context"
	"encoding/json"
	"fmt"
	"strings"

	mcpgo "github.com/mark3labs/mcp-go/mcp"
	"github.com/simstech/amp-api/internal/domain"
)

// runProps are the optional fields any tool that ends or reports a run
// accepts: what the run used and where its work went. Report what your
// harness can tell you; leave the rest out.
func runProps() props {
	return props{
		"model":              str("Optional. The LLM model that did the work, e.g. 'openrouter/moonshotai/kimi-k3' or 'claude-opus-5-5'."),
		"input_tokens":       num("Optional. Input (prompt) tokens this run used, if your harness reports them (opencode: amp_session_usage)."),
		"output_tokens":      num("Optional. Output tokens, reasoning included."),
		"cache_read_tokens":  num("Optional. Prompt-cache read tokens."),
		"cache_write_tokens": num("Optional. Prompt-cache write tokens."),
		"cost_usd":           num("Optional. Cost in USD, if your harness reports it."),
		"branch":             str("Optional. The branch the work is on."),
		"commit":             str("Optional. The commit SHA (full, or at least 7 characters)."),
		"pr_url":             str("Optional. The pull request URL."),
		"base_branch":        str("Optional. The branch the work went into: the PR's target, or the branch you merged or pushed it into. On an epic or story with integration_branch metadata, pass that branch here when your PR targets it (or you merged into it): the tickets after yours then don't wait on a merge to main."),
		"pushed":             boolean("Optional. Whether the commit is pushed where teammates can get it."),
		"merged":             boolean("Optional. Whether the work is merged. An agent sets it when it landed its work on a non-default (integration) branch; merged=true with base_branch set to the default branch is held as Merge needed: record a person's default-branch merge with amp_report_merged."),
		"run_note":           str("Optional. One line about the run, e.g. 'closeout only: implementation was committed by the previous run'."),
		"session_id":         str("Optional. The AMP remote-control session this run happened in, if your harness has one: the run then links to that session."),
	}
}

// withRunProps adds the run's props (and any more, e.g. receiptProps) to p.
func withRunProps(p props, more ...props) props {
	for k, v := range runProps() {
		p[k] = v
	}
	for _, m := range more {
		for k, v := range m {
			p[k] = v
		}
	}
	return p
}

func optInt64Ptr(args map[string]interface{}, key string) *int64 {
	if v, ok := args[key]; ok && v != nil {
		if n, ok := v.(float64); ok && n >= 0 {
			i := int64(n)
			return &i
		}
	}
	return nil
}

func optFloatPtr(args map[string]interface{}, key string) *float64 {
	if v, ok := args[key]; ok && v != nil {
		if n, ok := v.(float64); ok && n >= 0 {
			return &n
		}
	}
	return nil
}

func optBoolPtr(args map[string]interface{}, key string) *bool {
	if v, ok := args[key]; ok && v != nil {
		if b, ok := v.(bool); ok {
			return &b
		}
	}
	return nil
}

func runFromArgs(args map[string]interface{}, outcome string) domain.Run {
	return domain.Run{
		Outcome:          outcome,
		AgentID:          strings.TrimSpace(optStr(args, "agent_id", "")),
		Model:            strings.TrimSpace(optStr(args, "model", "")),
		InputTokens:      optInt64Ptr(args, "input_tokens"),
		OutputTokens:     optInt64Ptr(args, "output_tokens"),
		CacheReadTokens:  optInt64Ptr(args, "cache_read_tokens"),
		CacheWriteTokens: optInt64Ptr(args, "cache_write_tokens"),
		CostUSD:          optFloatPtr(args, "cost_usd"),
		Branch:           strings.TrimSpace(optStr(args, "branch", "")),
		Commit:           strings.TrimSpace(optStr(args, "commit", "")),
		PRURL:            strings.TrimSpace(optStr(args, "pr_url", "")),
		BaseBranch:       strings.TrimSpace(optStr(args, "base_branch", "")),
		Pushed:           optBoolPtr(args, "pushed"),
		Merged:           optBoolPtr(args, "merged"),
		Note:             strings.TrimSpace(optStr(args, "run_note", "")),
		SessionID:        strings.TrimSpace(optStr(args, "session_id", "")),
	}
}

// recordRunFromArgs records the run described in args, if it describes
// anything; it is how complete and block carry usage and git details.
func (s *Server) recordRunFromArgs(rctx context.Context, taskID int, args map[string]interface{}, outcome string) (*domain.Run, error) {
	run := runFromArgs(args, outcome)
	if !run.HasDetail() {
		return nil, nil
	}
	r, err := s.svc.RecordRun(rctx, caller(rctx).p, taskID, run)
	if err != nil {
		return nil, err
	}
	return &r, nil
}

func (s *Server) reportRun(rctx context.Context, args map[string]interface{}) (*mcpgo.CallToolResult, error) {
	taskID, err := reqInt(args, "task_id")
	if err != nil {
		return nil, err
	}
	// A run report is the first activity on a dispatched ticket for a plugin
	// that doesn't claim: it starts the ticket (AMP #2801). Not an abandoned
	// run (a run that ended), nor the dispatcher's own report right after
	// dispatching (AMP #2949).
	// Started only once the run is recorded, so a caller the run is refused
	// to doesn't start the ticket either.
	outcome := optStr(args, "outcome", "")
	run, err := s.svc.RecordRun(rctx, caller(rctx).p, taskID, runFromArgs(args, outcome))
	if err != nil {
		return nil, err
	}
	if strings.TrimSpace(outcome) != domain.RunAbandoned {
		s.svc.InferStart(rctx, caller(rctx).p, taskID, "")
	}
	// The run's fields as before, plus next: an additive key on the run
	// object's old shape would be read as a run field by old clients, so the
	// result gains a wrapper only when the ticket is known.
	out := map[string]interface{}{}
	if b, err := json.Marshal(run); err == nil {
		if err := json.Unmarshal(b, &out); err != nil {
			out = map[string]interface{}{}
		}
	}
	if t, err := s.repo.GetTask(context.Background(), taskID); err == nil {
		out["next"] = reportRunNext(t)
	}
	return jsonResult(out)
}

func (s *Server) taskRuns(rctx context.Context, args map[string]interface{}) (*mcpgo.CallToolResult, error) {
	taskID, err := reqInt(args, "task_id")
	if err != nil {
		return nil, err
	}
	runs, err := s.svc.TaskRuns(rctx, caller(rctx).p, taskID)
	if err != nil {
		return nil, err
	}
	var u domain.Usage
	for _, r := range runs {
		u.Add(r)
	}
	return jsonResult(map[string]interface{}{"runs": runs, "usage": u})
}

func (s *Server) trace(rctx context.Context, args map[string]interface{}) (*mcpgo.CallToolResult, error) {
	hits, err := s.svc.Trace(rctx, caller(rctx).p, optStr(args, "commit", ""), optStr(args, "branch", ""), optStr(args, "pr_url", ""))
	if err != nil {
		return nil, err
	}
	return jsonResult(map[string]interface{}{
		"tickets": hits,
		"count":   len(hits),
		"next":    "amp_get_task(task_id, include=[comments,history,runs]) gives each ticket's full story: plan, comments, state changes, runs.",
	})
}

// reportMerged is the MCP form of POST /api/trace/merged: CI reports a
// merge with an amp_ token (tokens reach /mcp, not /api, through Envoy).
// Same rule as the REST endpoint: read access to the project is enough.
func (s *Server) reportMerged(rctx context.Context, args map[string]interface{}) (*mcpgo.CallToolResult, error) {
	pr := optStr(args, "pr_url", "")
	if pr == "" {
		pr = optStr(args, "pr", "") // the REST endpoint's name for it
	}
	p := caller(rctx).p
	recs, err := s.svc.MarkMergedFrom(rctx, p, optStr(args, "commit", ""), optStr(args, "branch", ""), pr,
		strings.TrimSpace(optStr(args, "merge_commit", "")), domain.MergeSourceCI)
	if err != nil {
		return nil, err
	}
	// merged_task_ids is every ticket that matched (as before AMP #2475);
	// already_merged_task_ids are those an earlier report had recorded.
	ids, already := []int{}, []int{}
	for _, r := range recs {
		ids = append(ids, r.TaskID)
		if r.AlreadyRecorded {
			already = append(already, r.TaskID)
		}
	}
	return jsonResult(map[string]interface{}{"merged_task_ids": ids, "count": len(ids), "already_merged_task_ids": already})
}

func (s *Server) listDeleted(rctx context.Context, args map[string]interface{}) (*mcpgo.CallToolResult, error) {
	projectID, err := reqInt(args, "project_id")
	if err != nil {
		return nil, err
	}
	trash, err := s.svc.DeletedTasks(rctx, caller(rctx).p, projectID)
	if err != nil {
		return nil, err
	}
	groups, err := s.svc.DeletedGroups(rctx, caller(rctx).p, projectID)
	if err != nil {
		return nil, err
	}
	return jsonResult(map[string]interface{}{"deleted": trash, "count": len(trash), "deleted_epics_and_stories": groups})
}

func (s *Server) restoreTasks(rctx context.Context, args map[string]interface{}) (*mcpgo.CallToolResult, error) {
	projectID, err := reqInt(args, "project_id")
	if err != nil {
		return nil, err
	}
	ids := optIntSlice(args, "task_ids")
	epics, stories := optIntSlice(args, "epic_ids"), optIntSlice(args, "story_ids")
	if len(ids) == 0 && len(epics) == 0 && len(stories) == 0 {
		return nil, fmt.Errorf("pass task_ids, epic_ids or story_ids")
	}
	out := map[string]interface{}{}
	// Epics and stories first, so tickets restored in the same call have
	// somewhere to go.
	if len(epics) > 0 || len(stories) > 0 {
		groups, err := s.svc.RestoreGroups(rctx, caller(rctx).p, projectID, epics, stories)
		if err != nil {
			return nil, err
		}
		out["groups"] = groups
	}
	if len(ids) > 0 {
		res, err := s.svc.RestoreTasks(rctx, caller(rctx).p, projectID, ids)
		if err != nil {
			return nil, err
		}
		out["results"] = res
	}
	return jsonResult(out)
}

// compactTasks is amp_list_tasks' default, small overview: one line per open
// ticket under its epic (completed ones only when asked), the buckets as
// IDs, and the questions with their text.
func (s *Server) compactTasks(rctx context.Context, projectID int, tasks []domain.Task, ownerMode string, quiet []map[string]interface{}, people, comingUp []PersonWait, withDone bool,
	notStarted, returned []map[string]interface{}) (*mcpgo.CallToolResult, error) {
	epics, err := s.repo.ListEpics(rctx, projectID)
	if err != nil {
		return nil, err
	}
	name := map[int]string{}
	for _, e := range epics {
		name[e.ID] = e.Name
	}
	state := func(t domain.Task) string {
		switch {
		case t.State == domain.TaskStateBlocked && strings.HasPrefix(t.BlockReason, "scheduled:"):
			return "scheduled"
		case t.State == domain.TaskStateBlocked && t.BlockReason != "":
			return "question"
		case t.State == domain.TaskStateBlocked:
			return "waiting"
		case t.State == domain.TaskStateBacklog:
			return "ready"
		}
		return string(t.State)
	}
	type line struct {
		ID      int    `json:"id"`
		Name    string `json:"name"`
		State   string `json:"state"`
		Owner   *int   `json:"owner_user_id,omitempty"`
		Agent   string `json:"assigned_to,omitempty"` // the agent profile that runs it
		Human   string `json:"human,omitempty"`       // a person does it: why
		WaitsOn []int  `json:"waits_on,omitempty"`
		// Phase splits in_progress (AMP #2801): not_started (dispatched, no
		// worker started it) or started. Absent on any other state.
		Phase string `json:"phase,omitempty"`
	}
	// question is one open question: its text, and the options and the
	// recommended one an agent gave with it (#130), so a client (the harness's
	// remote link, #6341) can offer the same one-tap choices as the web UI.
	// Both are absent on a question asked in words only.
	type question struct {
		ID          int                     `json:"id"`
		Name        string                  `json:"name"`
		Question    string                  `json:"question"`
		Options     []domain.QuestionOption `json:"options,omitempty"`
		Recommended *int                    `json:"recommended,omitempty"`
	}
	byEpic := map[string][]line{}
	questions := []question{}
	buckets := map[string][]int{"ready": {}, "in_progress": {}, "question": {}, "waiting": {}, "scheduled": {}, "completed": {}}
	for _, t := range tasks {
		st := state(t)
		if !t.IsHuman() || (st != "ready" && st != "in_progress") {
			buckets[st] = append(buckets[st], t.ID) // a person's to do is in waiting_on_people instead
		}
		if st == "question" {
			q := question{ID: t.ID, Name: t.Name, Question: t.BlockReason}
			if t.Question != nil && len(t.Question.Options) > 0 {
				q.Options, q.Recommended = t.Question.Options, t.Question.Recommended
			}
			questions = append(questions, q)
		}
		if st == "completed" && !withDone {
			continue
		}
		l := line{ID: t.ID, Name: t.Name, State: st, Owner: t.OwnerUserID, Agent: t.AssignedTo, Human: t.HumanReason,
			Phase: domain.PhaseOf(t.State, t.StartedAt)}
		if t.IsHuman() {
			l.Agent = ""
		}
		if st == "waiting" {
			l.WaitsOn = t.BlockedByIDs
		}
		byEpic[name[t.EpicID]] = append(byEpic[name[t.EpicID]], l)
	}
	return jsonResult(map[string]interface{}{
		"ready_to_dispatch": buckets["ready"],
		"in_progress":       buckets["in_progress"],
		"questions":         questions, // answer with amp_answer_question after asking the user
		"waiting":           len(buckets["waiting"]),
		"scheduled":         len(buckets["scheduled"]),
		"completed":         len(buckets["completed"]),
		"quiet":             quiet,
		"not_started":       notStarted, // dispatched, no worker started it: start the worker, or undo the dispatch
		"returned":          returned,   // returned to ready before a worker started it: re-dispatch knowingly or ask the user
		"waiting_on_people": people,     // never dispatch these: tell your user who the work is waiting on, by kind
		"coming_up":         comingUp,   // people's human tickets not actionable yet
		"by_epic":           byEpic,
		"count":             len(tasks),
		"owner_filter":      ownerMode,
	})
}

func (s *Server) listUnmerged(rctx context.Context, args map[string]interface{}) (*mcpgo.CallToolResult, error) {
	projectID, err := reqInt(args, "project_id")
	if err != nil {
		return nil, err
	}
	runs, err := s.svc.UnmergedWork(rctx, caller(rctx).p, projectID)
	if err != nil {
		return nil, err
	}
	// Each run with its ticket's merge_state (additive: the run's own fields
	// are unchanged). Abandoned tickets stay listed: they hold their
	// dependents until reopened or marked not needed.
	ids := make([]int, len(runs))
	for i, r := range runs {
		ids[i] = r.TaskID
	}
	sums, err := s.repo.DepSummaries(rctx, ids)
	if err != nil {
		return nil, err
	}
	type unmerged struct {
		domain.Run
		MergeState string `json:"merge_state"` // needed | abandoned | none (completed before merges were tracked)
	}
	out := make([]unmerged, len(runs))
	for i, r := range runs {
		out[i] = unmerged{Run: r, MergeState: sums[r.TaskID].MergeState}
		if out[i].MergeState == "" {
			out[i].MergeState = domain.MergeNone
		}
	}
	return jsonResult(map[string]interface{}{"waiting_to_merge": out, "count": len(out),
		"note": "Merge needed: completed tickets whose pushed work no run has reported merged. After merging, record it: amp_report_merged, or amp_report_run(task_id, outcome='completed', merged=true, commit=<merge sha>)."})
}

func (s *Server) projectDayReports(rctx context.Context, args map[string]interface{}) (*mcpgo.CallToolResult, error) {
	projectID, err := reqInt(args, "project_id")
	if err != nil {
		return nil, err
	}
	day, rows, err := s.svc.ProjectDayReports(rctx, caller(rctx).p, projectID, optStr(args, "date", ""), optStr(args, "tz", ""))
	if err != nil {
		return nil, err
	}
	missing := []string{}
	for _, r := range rows {
		if r.Report == nil {
			missing = append(missing, r.Email)
		}
	}
	return jsonResult(map[string]interface{}{"day": day, "people": rows, "no_report_yet": missing})
}

func (s *Server) handover(rctx context.Context, args map[string]interface{}) (*mcpgo.CallToolResult, error) {
	projectID, err := reqInt(args, "project_id")
	if err != nil {
		return nil, err
	}
	from, to := optStr(args, "from", ""), optStr(args, "to", "")
	if from == "" || to == "" {
		return nil, fmt.Errorf("from and to are required (user id or email)")
	}
	inProg, _ := args["include_in_progress"].(bool)
	res, err := s.svc.Handover(rctx, caller(rctx).p, projectID, from, to, optIntSlice(args, "task_ids"), inProg, optStr(args, "reason", ""))
	if err != nil {
		return nil, err
	}
	return jsonResult(map[string]interface{}{"results": res})
}

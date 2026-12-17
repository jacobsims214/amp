package service

// Unit tests for check_plan's ticket-scope heuristics (AMP #6101, #6113):
// bundled_concerns, oversized_ticket and missing_files_touched (AMP-V2-6655).
// Pure functions, no database:
//
//	go test ./internal/service -run 'ScopeCheckExempt|LooksBundled|LooksOversized|CountCriteria|CheckTicketScope|FilesTouched'
//
// And its shared test-environment checks (AMP #6122, #6127):
// shared_env_parallel and test_without_cleanup:
//
//	go test ./internal/service -run 'TestEnv|SharedEnvParallel|MentionsTeardown'

import (
	"fmt"
	"slices"
	"strings"
	"testing"

	"github.com/simstech/amp-api/internal/domain"
)

func agentTask(name, ac string) domain.Task {
	return domain.Task{Name: name, AcceptanceCriteria: ac, Performer: domain.PerformerAgent, State: domain.TaskStateBacklog}
}

func TestIsScopeCheckExempt(t *testing.T) {
	human := agentTask("Add login page and fix logout", "")
	human.Performer = domain.PerformerHuman
	done := agentTask("Fix X and add Y", "")
	done.State = domain.TaskStateCompleted

	tests := []struct {
		name string
		task domain.Task
		want bool
	}{
		{"code review prefix", agentTask("Code Review: Fix X and add Y", ""), true},
		{"wave check prefix", agentTask("Wave check: all of wave 2", ""), true},
		{"review and merge", agentTask("Review and merge #12", ""), true},
		{"review & merge mid-name", agentTask("Final pass: review & merge the stack", ""), true},
		{"check lead word", agentTask("Check: full suite", ""), true},
		{"qa lead word", agentTask("QA the entire dashboard", ""), true},
		{"human ticket", human, true},
		{"completed ticket", done, true},
		{"build ticket", agentTask("Add review queue", ""), false},
		{"review only mid-name", agentTask("Fix reviewer assignment", ""), false},
		{"checklist is not check", agentTask("Checklist export for releases", ""), false},
		{"plain agent ticket", agentTask("Implement rate limiter", ""), false},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := isScopeCheckExempt(tc.task); got != tc.want {
				t.Errorf("isScopeCheckExempt(%q) = %v, want %v", tc.task.Name, got, tc.want)
			}
		})
	}
}

func TestLooksBundled(t *testing.T) {
	tests := []struct {
		name string
		want bool
	}{
		// Positives: two actions, or build work paired with its tests.
		{"Fix login redirect and add audit logging", true},
		{"Build + test the harness", true},
		{"Remove legacy flag & update docs", true},
		{"Add webhook retries and tests", true},
		{"Implement rate limiter with unit tests", true},
		{"api: fix token refresh and add metrics", true}, // scope prefix stripped, still two actions
		// Comma lists after the scope label: #6281's name is the regression case.
		{"Test (e2e): history replay, paging and reconnect", true},
		{"ui: add filters, sorting, paging", true},
		{"Add filters, sorting & paging", true},
		{"Update docs, and changelog", true},
		// Negatives.
		{"amp_check_plan: add bundled_concerns and oversized_ticket warnings", false}, // "x: a and b": one action, two nouns
		{"Add pagination and sorting to the tasks list", false},
		{"Add Redis cache with TTL", false},
		{"Tests for bundled_concerns and oversized_ticket check_plan warnings", false},
		{"Write unit tests for login and logout", false},
		{"Verify dispatch with integration tests", false},
		{"Add full-text search", false},
		{"amp_check_plan: add A and B warnings", false},
		{"Retry on 429, 502 and 503 (backoff)", true}, // a bare list still counts
		{"Retry upstream errors (429, 502, 503)", false},
		{"Batch inserts of 1,000 rows", false},
		{"Add caching, keyed by tenant", false}, // one comma, no "and": a clause, not a list
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := looksBundled(agentTask(tc.name, "")); got != tc.want {
				t.Errorf("looksBundled(%q) = %v, want %v", tc.name, got, tc.want)
			}
		})
	}
}

func TestLooksOversized(t *testing.T) {
	five := "1. a\n2. b\n3. c\n4. d\n5. e"
	four := "1. a\n2. b\n3. c\n4. d"
	wrapped := "1. The API returns 200\n   for a valid token.\n2. It returns 401\n   for an expired one.\n3. Tests pass\n   under -race."
	tests := []struct {
		name, task, ac string
		want           bool
	}{
		// Positives.
		{"five criteria", "Add login page", five, true},
		{"full", "Full regression pass of the API", "", true},
		{"all", "Migrate all handlers to chi", "", true},
		{"entire", "Rewrite the entire planner", "", true},
		{"end-to-end", "End-to-end test of dispatch", "", true},
		{"five unnumbered lines", "Add login page", "a\nb\nc\nd\ne", true},
		// Negatives.
		{"full-text is not full", "Add full-text search", "", false},
		{"four criteria at the limit", "Add login page", four, false},
		{"wrapped numbered criteria count once", "Add token check", wrapped, false},
		{"install contains all", "Fix install script", "1. a", false},
		{"fallback contains all", "Remove fallback path", "", false},
		{"no criteria", "Add login page", "", false},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := looksOversized(agentTask(tc.task, tc.ac)); got != tc.want {
				t.Errorf("looksOversized(%q, %q) = %v, want %v", tc.task, tc.ac, got, tc.want)
			}
		})
	}
}

func TestCountCriteria(t *testing.T) {
	tests := []struct {
		name, ac string
		want     int
	}{
		{"empty", "", 0},
		{"blank lines only", "\n  \n", 0},
		{"plain lines", "a\nb\n\nc", 3},
		{"numbered with dot and paren", "1. a\n2) b", 2},
		{"wrapped numbered items count once", "1. first\n   continues here\n2. second\n   continues too", 2},
		{"bullets and checkboxes", "- a\n* b\n[ ] c\n[x] d", 4},
		{"multi-digit number", "10. tenth", 1},
		{"list items win over prose", "Intro line\n- a\n- b", 2},
		{"number without punctuation is prose", "2026 release\nships", 2},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := countCriteria(tc.ac); got != tc.want {
				t.Errorf("countCriteria(%q) = %d, want %d", tc.ac, got, tc.want)
			}
		})
	}
}

func TestCheckTicketScopeSkipsExemptTickets(t *testing.T) {
	bundled := agentTask("Fix X and add Y", "")
	bundled.ID = 1
	oversized := agentTask("Migrate all handlers", "")
	oversized.ID = 2
	review := agentTask("Code Review: fix X and add Y across all handlers", "")
	review.ID = 3
	human := agentTask("Review and merge the entire stack", "")
	human.ID = 4
	human.Performer = domain.PerformerHuman
	clean := agentTask("Add full-text search", "1. works")
	clean.ID = 5
	for _, tk := range []*domain.Task{&bundled, &oversized, &clean} {
		tk.Description = "## Files touched\nsearch.go"
	}

	var r PlanReport
	checkTicketScope(&r, []domain.Task{bundled, oversized, review, human, clean})

	got := map[string][]int{}
	for _, is := range r.Issues {
		got[is.Kind] = is.TaskIDs
		if is.Severity != "warn" {
			t.Errorf("%s severity = %q, want warn", is.Kind, is.Severity)
		}
	}
	if !slices.Equal(got["bundled_concerns"], []int{1}) {
		t.Errorf("bundled_concerns task ids = %v, want [1]", got["bundled_concerns"])
	}
	if !slices.Equal(got["oversized_ticket"], []int{2}) {
		t.Errorf("oversized_ticket task ids = %v, want [2]", got["oversized_ticket"])
	}
	if len(r.Issues) != 2 {
		t.Errorf("got %d issues, want 2: %+v", len(r.Issues), r.Issues)
	}
}

func TestHasFilesTouched(t *testing.T) {
	tests := []struct {
		name, desc string
		want       bool
	}{
		{"markdown heading", "## What to do\nX\n\n## Files touched\nplan.go", true},
		{"bold label", "**Files touched:** plan.go", true},
		{"plain label, other case", "FILES TOUCHED: a.go, b.go", true},
		{"bullet", "- Files touched: a.go", true},
		{"empty", "", false},
		{"mentioned mid-line only", "List the files touched in the PR.", false},
		{"no section", "## What to do\nAdd the endpoint.", false},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := hasFilesTouched(tc.desc); got != tc.want {
				t.Errorf("hasFilesTouched(%q) = %v, want %v", tc.desc, got, tc.want)
			}
		})
	}
}

func TestIsFilesTouchedExempt(t *testing.T) {
	tests := []struct {
		name string
		want bool
	}{
		{"Test (e2e): history replay", true},
		{"Tests for the plan lint", true},
		{"Testing the importer", true},
		{"Design: settings page", true},
		{"Breakdown: billing epic", true},
		{"Revise design for onboarding", true},
		{"Research pgx batching", true},
		{"Spike: websocket fan-out", true},
		{"Testimonials page", false},
		{"Add the history endpoint", false},
		{"Redesign: settings page", false},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := isFilesTouchedExempt(agentTask(tc.name, "")); got != tc.want {
				t.Errorf("isFilesTouchedExempt(%q) = %v, want %v", tc.name, got, tc.want)
			}
		})
	}
}

func TestCheckTicketScopeMissingFilesTouched(t *testing.T) {
	build := agentTask("Add the history endpoint", "1. returns 200")
	build.ID = 1
	build.Description = "## What to do\nAdd GET /history."
	withFiles := agentTask("Add the paging param", "1. pages")
	withFiles.ID = 2
	withFiles.Description = "## What to do\nPage it.\n\n## Files touched\nhistory.go"
	test := agentTask("Test (e2e): history endpoint", "1. passes")
	test.ID = 3
	design := agentTask("Design: history panel", "1. mockup")
	design.ID = 4
	spike := agentTask("Spike: SSE vs websockets", "1. recommendation")
	spike.ID = 5
	research := agentTask("Research pgx batching", "1. findings")
	research.ID = 6
	breakdown := agentTask("Breakdown: history epic", "1. tickets")
	breakdown.ID = 7
	revise := agentTask("Revise design: history panel", "1. mockup v2")
	revise.ID = 8
	review := agentTask("Code Review: history endpoint", "1. reviewed")
	review.ID = 9
	human := agentTask("Deploy history to prod", "")
	human.ID = 10
	human.Performer = domain.PerformerHuman
	done := agentTask("Add the history table", "1. migrated")
	done.ID = 11
	done.State = domain.TaskStateCompleted

	var r PlanReport
	checkTicketScope(&r, []domain.Task{build, withFiles, test, design, spike, research, breakdown, revise, review, human, done})

	if len(r.Issues) != 1 {
		t.Fatalf("got %d issues, want 1: %+v", len(r.Issues), r.Issues)
	}
	is := r.Issues[0]
	if is.Kind != "missing_files_touched" || is.Severity != "warn" {
		t.Errorf("issue = %s/%s, want missing_files_touched/warn", is.Kind, is.Severity)
	}
	if !slices.Equal(is.TaskIDs, []int{1}) {
		t.Errorf("missing_files_touched task ids = %v, want [1]", is.TaskIDs)
	}
	if is.Message == "" || is.Fix == "" {
		t.Errorf("missing_files_touched needs a Message and a Fix: %+v", is)
	}
}

// TestCheckTicketScopeCapsMissingFilesNames: on a project with a long
// backlog of tickets written before the Files touched convention, the
// missing_files_touched Message names only the first maxListedTickets and
// counts the rest, while TaskIDs keeps every id.
func TestCheckTicketScopeCapsMissingFilesNames(t *testing.T) {
	var tasks []domain.Task
	var want []int
	for i := 1; i <= 15; i++ {
		tk := agentTask(fmt.Sprintf("Legacy ticket %02d", i), "1. done")
		tk.ID = i
		tk.Description = "## What to do\nSomething."
		tasks = append(tasks, tk)
		want = append(want, i)
	}

	var r PlanReport
	checkTicketScope(&r, tasks)

	if len(r.Issues) != 1 || r.Issues[0].Kind != "missing_files_touched" {
		t.Fatalf("got %+v, want one missing_files_touched issue", r.Issues)
	}
	is := r.Issues[0]
	if !slices.Equal(is.TaskIDs, want) {
		t.Errorf("task ids = %v, want all 15: %v", is.TaskIDs, want)
	}
	if n := strings.Count(is.Message, "Legacy ticket"); n != 10 {
		t.Errorf("message names %d tickets, want 10: %s", n, is.Message)
	}
	if !strings.Contains(is.Message, "and 5 more") {
		t.Errorf("message should say \"and 5 more\": %s", is.Message)
	}
	if strings.Contains(is.Message, "Legacy ticket 11") {
		t.Errorf("message names a ticket past the cap: %s", is.Message)
	}
}

func TestListSome(t *testing.T) {
	tests := []struct {
		items []string
		max   int
		want  string
	}{
		{nil, 2, ""},
		{[]string{"a", "b"}, 2, "a; b"},
		{[]string{"a", "b", "c"}, 2, "a; b; and 1 more"},
	}
	for _, tt := range tests {
		if got := listSome(tt.items, tt.max); got != tt.want {
			t.Errorf("listSome(%v, %d) = %q, want %q", tt.items, tt.max, got, tt.want)
		}
	}
}

// storyTask is an open agent ticket with an id in a story.
func storyTask(id, story int, name string) domain.Task {
	t := agentTask(name, "1. done")
	t.ID = id
	t.StoryID = story
	return t
}

func TestCheckStoryReview(t *testing.T) {
	builds := []domain.Task{
		storyTask(1, 10, "Add the history endpoint"),
		storyTask(2, 10, "Add the paging param"),
		storyTask(3, 10, "Test (e2e): history endpoint"),
	}
	// Story 20 has one build ticket plus exempt ones: never flagged.
	single := []domain.Task{
		storyTask(4, 20, "Add the export button"),
		storyTask(5, 20, "Design: export dialog"),
	}
	done := storyTask(6, 20, "Add the export endpoint")
	done.State = domain.TaskStateCompleted
	single = append(single, done)

	tests := []struct {
		name    string
		tasks   []domain.Task
		wantIDs []int // nil: no issue
	}{
		{"builds without review are flagged", append(append([]domain.Task{}, builds...), single...), []int{1, 2}},
		{"Code Review clears it", append(append([]domain.Task{}, builds...), storyTask(7, 10, "Code Review: history endpoint")), nil},
		{"Wave check clears it", append(append([]domain.Task{}, builds...), storyTask(7, 10, "Wave check: history")), nil},
		{"review in another story does not", append(append([]domain.Task{}, builds...), storyTask(7, 20, "Code Review: export")), []int{1, 2}},
		{"one build is not flagged", single, nil},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			var r PlanReport
			checkStoryReview(&r, tc.tasks)
			if tc.wantIDs == nil {
				if len(r.Issues) != 0 {
					t.Fatalf("got issues %+v, want none", r.Issues)
				}
				return
			}
			if len(r.Issues) != 1 {
				t.Fatalf("got %d issues, want 1: %+v", len(r.Issues), r.Issues)
			}
			is := r.Issues[0]
			if is.Kind != "story_without_review" || is.Severity != "warn" {
				t.Errorf("issue = %s/%s, want story_without_review/warn", is.Kind, is.Severity)
			}
			if !slices.Equal(is.TaskIDs, tc.wantIDs) {
				t.Errorf("task ids = %v, want %v", is.TaskIDs, tc.wantIDs)
			}
			if is.Message == "" || is.Fix == "" {
				t.Errorf("story_without_review needs a Message and a Fix: %+v", is)
			}
		})
	}
}

func TestCheckStoryTest(t *testing.T) {
	builds := []domain.Task{
		storyTask(1, 10, "Add the history endpoint"),
		storyTask(2, 10, "Add the paging param"),
		storyTask(3, 10, "Code Review: history endpoint"),
	}
	docs := func(id int, name string) domain.Task {
		t := storyTask(id, 30, name)
		t.AssignedTo = "amp:amp-worker-docs"
		return t
	}
	doneTest := storyTask(7, 10, "Test (e2e): history endpoint")
	doneTest.State = domain.TaskStateCompleted

	tests := []struct {
		name    string
		tasks   []domain.Task
		wantIDs []int // nil: no issue
	}{
		{"builds without a test are flagged", builds, []int{1, 2}},
		{"Test ticket clears it", append(append([]domain.Task{}, builds...), storyTask(7, 10, "Test (e2e): history endpoint")), nil},
		{"test word mid-name clears it", append(append([]domain.Task{}, builds...), storyTask(7, 10, "Add unit tests for history")), nil},
		{"completed test still counts", append(append([]domain.Task{}, builds...), doneTest), nil},
		{"test in another story does not", append(append([]domain.Task{}, builds...), storyTask(7, 20, "Test: export")), []int{1, 2}},
		{"docs-only story is exempt", []domain.Task{docs(8, "Document the history API"), docs(9, "Update the README")}, nil},
		{"one code build among docs is flagged", []domain.Task{docs(8, "Document the history API"), storyTask(9, 30, "Add the history CLI")}, []int{8, 9}},
		{"one build is not flagged", []domain.Task{storyTask(4, 20, "Add the export button")}, nil},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			var r PlanReport
			checkStoryTest(&r, tc.tasks)
			if tc.wantIDs == nil {
				if len(r.Issues) != 0 {
					t.Fatalf("got issues %+v, want none", r.Issues)
				}
				return
			}
			if len(r.Issues) != 1 {
				t.Fatalf("got %d issues, want 1: %+v", len(r.Issues), r.Issues)
			}
			is := r.Issues[0]
			if is.Kind != "story_without_test" || is.Severity != "warn" {
				t.Errorf("issue = %s/%s, want story_without_test/warn", is.Kind, is.Severity)
			}
			if !slices.Equal(is.TaskIDs, tc.wantIDs) {
				t.Errorf("task ids = %v, want %v", is.TaskIDs, tc.wantIDs)
			}
			if is.Message == "" || is.Fix == "" {
				t.Errorf("story_without_test needs a Message and a Fix: %+v", is)
			}
		})
	}
}

func TestIsDocsAgent(t *testing.T) {
	for a, want := range map[string]bool{
		"amp:amp-worker-docs": true, "docs": true, "amp-worker-docs": true,
		"amp:amp-worker-backend": false, "": false, "amp:amp-designer": false,
	} {
		if got := isDocsAgent(a); got != want {
			t.Errorf("isDocsAgent(%q) = %v, want %v", a, got, want)
		}
	}
}

// envTask is an open agent ticket with an id, acceptance criteria and the
// tickets it depends on.
func envTask(id int, ac string, deps ...int) domain.Task {
	t := agentTask("Run integration tests", ac)
	t.ID = id
	t.DependencyIDs = deps
	return t
}

func TestSharedEnvParallel(t *testing.T) {
	human := envTask(3, "")
	human.Performer = domain.PerformerHuman
	done := envTask(3, "")
	done.State = domain.TaskStateCompleted

	tests := []struct {
		name  string
		tasks []domain.Task
		envs  map[int]string
		want  []SharedEnvGroup
	}{
		{
			name:  "parallel same env flagged",
			tasks: []domain.Task{envTask(1, ""), envTask(2, "")},
			envs:  map[int]string{1: "compose", 2: "compose"},
			want:  []SharedEnvGroup{{Env: "compose", TaskIDs: []int{1, 2}}},
		},
		{
			name:  "direct dependency serializes",
			tasks: []domain.Task{envTask(1, ""), envTask(2, "", 1)},
			envs:  map[int]string{1: "compose", 2: "compose"},
		},
		{
			name:  "dependency in the other direction serializes",
			tasks: []domain.Task{envTask(1, "", 2), envTask(2, "")},
			envs:  map[int]string{1: "compose", 2: "compose"},
		},
		{
			name:  "transitive dependency through a ticket off the env serializes",
			tasks: []domain.Task{envTask(1, ""), envTask(9, "", 1), envTask(2, "", 9)},
			envs:  map[int]string{1: "compose", 2: "compose"},
		},
		{
			name:  "chain serialized, one ticket left unordered",
			tasks: []domain.Task{envTask(1, ""), envTask(2, "", 1), envTask(3, "", 2), envTask(4, "")},
			envs:  map[int]string{1: "kind", 2: "kind", 3: "kind", 4: "kind"},
			want:  []SharedEnvGroup{{Env: "kind", TaskIDs: []int{1, 2, 3, 4}}},
		},
		{
			name:  "different envs not flagged",
			tasks: []domain.Task{envTask(1, ""), envTask(2, "")},
			envs:  map[int]string{1: "compose", 2: "kind"},
		},
		{
			name:  "ticket without env not flagged",
			tasks: []domain.Task{envTask(1, ""), envTask(2, "")},
			envs:  map[int]string{1: "compose"},
		},
		{
			name:  "person's ticket exempt",
			tasks: []domain.Task{envTask(1, ""), human},
			envs:  map[int]string{1: "compose", 3: "compose"},
		},
		{
			name:  "completed ticket exempt",
			tasks: []domain.Task{envTask(1, ""), done},
			envs:  map[int]string{1: "compose", 3: "compose"},
		},
		{
			name:  "dependency cycle terminates and counts as ordered",
			tasks: []domain.Task{envTask(1, "", 2), envTask(2, "", 1)},
			envs:  map[int]string{1: "compose", 2: "compose"},
		},
		{
			name:  "groups sorted by env",
			tasks: []domain.Task{envTask(1, ""), envTask(2, ""), envTask(3, ""), envTask(4, "")},
			envs:  map[int]string{1: "kind", 2: "kind", 3: "compose", 4: "compose"},
			want: []SharedEnvGroup{
				{Env: "compose", TaskIDs: []int{3, 4}},
				{Env: "kind", TaskIDs: []int{1, 2}},
			},
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			got := sharedEnvParallel(tc.tasks, tc.envs)
			if !slices.EqualFunc(got, tc.want, func(a, b SharedEnvGroup) bool {
				return a.Env == b.Env && slices.Equal(a.TaskIDs, b.TaskIDs)
			}) {
				t.Errorf("sharedEnvParallel = %+v, want %+v", got, tc.want)
			}
		})
	}
}

func TestMentionsTeardown(t *testing.T) {
	tests := []struct {
		ac   string
		want bool
	}{
		{"3. Teardown: docker ps -a shows nothing.", true},
		{"Tear down the compose stack.", true},
		{"Tear-down proven with kubectl get.", true},
		{"The ticket tears down its namespace.", true},
		{"Everything is torn down.", true},
		{"cleanup verified", true},
		{"Clean up the containers.", true},
		{"clean-up done", true},
		{"Resources are cleaned up.", true},
		{"1. Tests pass.\n2. Coverage reported.", false},
		{"Tears are down to zero.", false},
		{"", false},
	}
	for _, tc := range tests {
		if got := mentionsTeardown(tc.ac); got != tc.want {
			t.Errorf("mentionsTeardown(%q) = %v, want %v", tc.ac, got, tc.want)
		}
	}
}

func TestTestEnvValue(t *testing.T) {
	tests := []struct {
		name string
		meta domain.Metadata
		want string
	}{
		{"missing", domain.Metadata{}, ""},
		{"null", domain.Metadata{"test_env": nil}, ""},
		{"false", domain.Metadata{"test_env": false}, ""},
		{"blank", domain.Metadata{"test_env": "  "}, ""},
		{"trimmed and lowercased", domain.Metadata{"test_env": " Local-Compose "}, "local-compose"},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := testEnvValue(tc.meta); got != tc.want {
				t.Errorf("testEnvValue(%v) = %q, want %q", tc.meta, got, tc.want)
			}
		})
	}
}

func TestTaskTestEnvsNearestWins(t *testing.T) {
	project := domain.Metadata{"test_env": "project-env"}
	epics := []domain.Epic{{ID: 10, Metadata: domain.Metadata{"test_env": "Epic-Env"}}, {ID: 11}}
	stories := []domain.Story{{ID: 20, Metadata: domain.Metadata{"test_env": "story-env"}}}
	inEpic := envTask(1, "")
	inEpic.EpicID = 10
	inStory := envTask(2, "")
	inStory.EpicID, inStory.StoryID = 10, 20
	own := envTask(3, "")
	own.EpicID, own.StoryID = 10, 20
	own.Metadata = domain.Metadata{"test_env": "own"}
	cleared := envTask(4, "")
	cleared.EpicID = 10
	cleared.Metadata = domain.Metadata{"test_env": false}
	fromProject := envTask(5, "")
	fromProject.EpicID = 11

	got := taskTestEnvs(project, epics, stories, []domain.Task{inEpic, inStory, own, cleared, fromProject})
	want := map[int]string{1: "epic-env", 2: "story-env", 3: "own", 5: "project-env"}
	if len(got) != len(want) {
		t.Fatalf("taskTestEnvs = %v, want %v", got, want)
	}
	for id, env := range want {
		if got[id] != env {
			t.Errorf("ticket %d test_env = %q, want %q", id, got[id], env)
		}
	}
}

func TestCheckTestEnvs(t *testing.T) {
	const withTeardown = "1. Tests pass.\n2. Tear down the stack: docker ps -a shows nothing."
	const noTeardown = "1. Tests pass."

	t.Run("parallel and missing teardown flagged", func(t *testing.T) {
		// 1 and 2 share compose with no path between them; 2 lacks teardown.
		var r PlanReport
		checkTestEnvs(&r, []domain.Task{envTask(1, withTeardown), envTask(2, noTeardown)},
			map[int]string{1: "compose", 2: "compose"})
		got := map[string][]int{}
		for _, is := range r.Issues {
			got[is.Kind] = is.TaskIDs
			if is.Severity != "warn" {
				t.Errorf("%s severity = %q, want warn", is.Kind, is.Severity)
			}
		}
		if !slices.Equal(got["shared_env_parallel"], []int{1, 2}) {
			t.Errorf("shared_env_parallel task ids = %v, want [1 2]", got["shared_env_parallel"])
		}
		if !slices.Equal(got["test_without_cleanup"], []int{2}) {
			t.Errorf("test_without_cleanup task ids = %v, want [2]", got["test_without_cleanup"])
		}
		if len(r.Issues) != 2 {
			t.Errorf("got %d issues, want 2: %+v", len(r.Issues), r.Issues)
		}
	})

	t.Run("serialized with teardown not flagged", func(t *testing.T) {
		var r PlanReport
		checkTestEnvs(&r, []domain.Task{envTask(1, withTeardown), envTask(9, ""), envTask(2, withTeardown, 9)},
			map[int]string{1: "compose", 2: "compose"})
		// 9 has no test_env, so its missing teardown is never flagged. With
		// 2 -> 9 alone, 2 and 1 are still unordered.
		if len(r.Issues) != 1 || r.Issues[0].Kind != "shared_env_parallel" {
			t.Fatalf("unordered via 9: issues = %+v, want only shared_env_parallel", r.Issues)
		}
		r = PlanReport{}
		checkTestEnvs(&r, []domain.Task{envTask(1, withTeardown), envTask(9, "", 1), envTask(2, withTeardown, 9)},
			map[int]string{1: "compose", 2: "compose"})
		if len(r.Issues) != 0 {
			t.Errorf("serialized transitively with teardown: issues = %+v, want none", r.Issues)
		}
	})

	t.Run("exempt tickets and no envs not flagged", func(t *testing.T) {
		human := envTask(2, noTeardown)
		human.Performer = domain.PerformerHuman
		var r PlanReport
		checkTestEnvs(&r, []domain.Task{envTask(1, withTeardown), human},
			map[int]string{1: "compose", 2: "compose"})
		if len(r.Issues) != 0 {
			t.Errorf("person's ticket: issues = %+v, want none", r.Issues)
		}
		checkTestEnvs(&r, []domain.Task{envTask(1, noTeardown), envTask(2, noTeardown)}, nil)
		if len(r.Issues) != 0 {
			t.Errorf("no test_env: issues = %+v, want none", r.Issues)
		}
	})
}

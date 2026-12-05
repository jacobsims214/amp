package service

// Unit tests for check_plan's ticket-scope heuristics (AMP #6101, #6113):
// bundled_concerns and oversized_ticket. Pure functions, no database:
//
//	go test ./internal/service -run 'ScopeCheckExempt|LooksBundled|LooksOversized|CountCriteria|CheckTicketScope'

import (
	"slices"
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
		// Negatives.
		{"amp_check_plan: add bundled_concerns and oversized_ticket warnings", false}, // "x: a and b": one action, two nouns
		{"Add pagination and sorting to the tasks list", false},
		{"Add Redis cache with TTL", false},
		{"Tests for bundled_concerns and oversized_ticket check_plan warnings", false},
		{"Write unit tests for login and logout", false},
		{"Verify dispatch with integration tests", false},
		{"Add full-text search", false},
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

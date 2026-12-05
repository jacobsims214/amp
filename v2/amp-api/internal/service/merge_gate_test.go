package service

import (
	"testing"

	"github.com/simstech/amp-api/internal/domain"
)

// mergeOutcome is the merge state an agent ticket ends in when it completes
// with run, in a project that requires merges, with integration branch ib.
// It applies the run-dependent rules of mergeGateFor and afterRun
// (internal/service/merge.go) through the same domain predicates they call,
// so it needs no database:
//   - merged=true records the merge (afterRun's first case) and opens no gate
//     (Run.OpensMerge is false);
//   - otherwise a PR or pushed branch gates the ticket (Merge needed) unless
//     it landed on the integration branch (Run.LandsOn).
func mergeOutcome(run domain.Run, ib string) string {
	if run.Merged != nil && *run.Merged {
		return domain.MergeMerged
	}
	if run.OpensMerge() && !run.LandsOn(ib) {
		return domain.MergeNeeded
	}
	return domain.MergeNone
}

// AMP #6115: an agent's merge into a non-default base branch clears Merge
// needed and releases its dependents with no person; work bound for the
// default branch still waits for a person to merge it.
func TestMergeGate_NonDefaultBaseVsDefaultBase(t *testing.T) {
	const ib = "dev/session-2026-12-05"
	yes := true

	tests := []struct {
		name           string
		run            domain.Run
		wantOpensMerge bool
		wantState      string
		wantHeld       bool // dependents still wait (domain.MergeGates)
	}{
		{
			name: "non-default base, merged=true: not needed, dependents unblocked",
			run: domain.Run{AgentID: "amp:amp-worker-backend", Branch: "amp-6115", BaseBranch: ib,
				Commit: "abc1234", Pushed: &yes, Merged: &yes},
			wantOpensMerge: false,
			wantState:      domain.MergeMerged,
			wantHeld:       false,
		},
		{
			name: "non-default base, pushed (no merged flag) onto the integration branch: not needed",
			run: domain.Run{AgentID: "amp:amp-worker-backend", Branch: "amp-6115", BaseBranch: ib,
				Commit: "abc1234", Pushed: &yes},
			wantOpensMerge: true,
			wantState:      domain.MergeNone,
			wantHeld:       false,
		},
		{
			name: "default base (main), agent PR: still needs a person",
			run: domain.Run{AgentID: "amp:amp-worker-backend", Branch: ib, BaseBranch: "main",
				PRURL: "https://github.com/example/amp/pull/1", Pushed: &yes},
			wantOpensMerge: true,
			wantState:      domain.MergeNeeded,
			wantHeld:       true,
		},
		{
			name: "default base (main), agent pushed branch, no base said: still needs a person",
			run: domain.Run{AgentID: "amp:amp-worker-backend", Branch: "amp-6115",
				Commit: "abc1234", Pushed: &yes},
			wantOpensMerge: true,
			wantState:      domain.MergeNeeded,
			wantHeld:       true,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := tt.run.OpensMerge(); got != tt.wantOpensMerge {
				t.Errorf("Run.OpensMerge = %v, want %v", got, tt.wantOpensMerge)
			}
			got := mergeOutcome(tt.run, ib)
			if got != tt.wantState {
				t.Errorf("merge state = %q, want %q", got, tt.wantState)
			}
			if held := domain.MergeGates(got); held != tt.wantHeld {
				t.Errorf("dependents held = %v, want %v", held, tt.wantHeld)
			}
		})
	}
}

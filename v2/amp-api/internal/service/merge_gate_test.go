package service

import (
	"testing"

	"github.com/simstech/amp-api/internal/auth"
	"github.com/simstech/amp-api/internal/authz"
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

// mergeOutcomeBy is mergeOutcome for a run reported by p on a ticket with
// effective metadata md, applying #6195's guard the way the service does:
// an agent's merged=true onto the default branch (agentMergeOnDefaultClaim)
// is not recorded as a merge (afterRun's merged case skips it) and opens a
// merge like a PR does (mergeGateFor), so it waits, Merge needed, unless it
// lands on the integration branch.
func mergeOutcomeBy(p authz.Principal, run domain.Run, ib string, md domain.Metadata) string {
	if agentMergeOnDefaultClaim(p, run, md) {
		if run.LandsOn(ib) {
			return domain.MergeNone
		}
		return domain.MergeNeeded
	}
	return mergeOutcome(run, ib)
}

// AMP #6196: an agent's merged=true onto the repository's default branch
// (main/master, or the default_branch metadata) stays Merge needed; a
// person's merge there, and an agent's merge into a non-default branch,
// still clear it.
func TestMergeGate_AgentMergeOnDefaultBranch(t *testing.T) {
	const ib = "dev/session-2026-12-05"
	yes := true
	agent := authz.Principal{UserID: 7, Agent: true, ViaToken: true, Channel: auth.ChannelMCP}
	person := authz.Principal{UserID: 8, Email: "someone@example.com", Channel: auth.ChannelUI}
	trunk := domain.Metadata{metaDefaultBranch: "trunk"}
	agentRun := func(base string) domain.Run {
		return domain.Run{AgentID: "amp:amp-worker-backend", Branch: "amp-6196", BaseBranch: base,
			Commit: "abc1234", Pushed: &yes, Merged: &yes}
	}

	tests := []struct {
		name      string
		p         authz.Principal
		run       domain.Run
		md        domain.Metadata
		wantClaim bool
		wantState string
		wantHeld  bool // dependents still wait (domain.MergeGates)
	}{
		{
			name: "agent merged=true base=main: Merge needed",
			p:    agent, run: agentRun("main"), md: domain.Metadata{},
			wantClaim: true, wantState: domain.MergeNeeded, wantHeld: true,
		},
		{
			name: "agent merged=true base=master, no metadata: Merge needed",
			p:    agent, run: agentRun("master"), md: nil,
			wantClaim: true, wantState: domain.MergeNeeded, wantHeld: true,
		},
		{
			name: "agent merged=true base=default_branch metadata value: Merge needed",
			p:    agent, run: agentRun("trunk"), md: trunk,
			wantClaim: true, wantState: domain.MergeNeeded, wantHeld: true,
		},
		{
			name: "agent merged=true base=main when default_branch is trunk: main is not the default, merged",
			p:    agent, run: agentRun("main"), md: trunk,
			wantClaim: false, wantState: domain.MergeMerged, wantHeld: false,
		},
		{
			name: "person (web UI) merged=true base=main: merged",
			p:    person, run: agentRun("main"), md: domain.Metadata{},
			wantClaim: false, wantState: domain.MergeMerged, wantHeld: false,
		},
		{
			name: "person's own run (agent_id human) merged=true base=main: merged",
			p:    agent,
			run: domain.Run{AgentID: domain.HumanAgentID, BaseBranch: "main", Commit: "abc1234",
				Pushed: &yes, Merged: &yes},
			md:        domain.Metadata{},
			wantClaim: false, wantState: domain.MergeMerged, wantHeld: false,
		},
		{
			name: "agent merged=true base=dev branch: merged (unchanged)",
			p:    agent, run: agentRun(ib), md: domain.Metadata{},
			wantClaim: false, wantState: domain.MergeMerged, wantHeld: false,
		},
	}
	for _, tt := range tests {
		t.Run(tt.name, func(t *testing.T) {
			if got := agentMergeOnDefaultClaim(tt.p, tt.run, tt.md); got != tt.wantClaim {
				t.Errorf("agentMergeOnDefaultClaim = %v, want %v", got, tt.wantClaim)
			}
			got := mergeOutcomeBy(tt.p, tt.run, ib, tt.md)
			if got != tt.wantState {
				t.Errorf("merge state = %q, want %q", got, tt.wantState)
			}
			if held := domain.MergeGates(got); held != tt.wantHeld {
				t.Errorf("dependents held = %v, want %v", held, tt.wantHeld)
			}
		})
	}
}

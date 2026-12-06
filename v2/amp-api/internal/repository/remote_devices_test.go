package repository

// Harness identities, the harness nonce cache and device requests (protocol
// 7.8.3, 8.5, AMP #6257). Helpers live in agent_tokens_test.go.

import (
	"context"
	"encoding/json"
	"errors"
	"sync"
	"testing"
	"time"

	"github.com/simstech/amp-api/internal/domain"
)

type rcDeviceWorld struct {
	r         *Repo
	owner     int
	other     int
	harness   string
	session   string
	project   int
	projName  string
	ownerMail string
}

func newRCDeviceWorld(t *testing.T) *rcDeviceWorld {
	t.Helper()
	r := kbTestRepo(t)
	w := &rcDeviceWorld{r: r, owner: rcUser(t, r, domain.UserKindHuman), other: rcUser(t, r, domain.UserKindHuman)}
	w.project, w.projName = rcProject(t, r)
	w.harness = "h-" + rcRandHex(8)
	if _, err := r.UpsertRemoteHarness(context.Background(), RemoteHarness{HarnessID: w.harness, UserID: w.owner,
		HarnessPub: "pub-" + w.harness, Host: "amp-agent-1", OS: "linux", Label: "homelab", Mode: "daemon"}); err != nil {
		t.Fatal(err)
	}
	w.session = rcSession(t, r, w.owner, w.project, w.harness, nil)
	if err := r.db.QueryRow(context.Background(), `SELECT email FROM users WHERE id = $1`, w.owner).Scan(&w.ownerMail); err != nil {
		t.Fatal(err)
	}
	return w
}

func (w *rcDeviceWorld) request(t *testing.T, now time.Time) *DeviceRequest {
	t.Helper()
	id := rcRandHex(11)
	ua := "Mozilla/5.0 (iPhone)"
	body, _ := json.Marshal(map[string]any{"type": "device_request", "v": 1, "request_id": id,
		"session_id": w.session, "harness_id": w.harness, "device_id": "dev-" + id})
	d, err := w.r.CreateDeviceRequest(context.Background(), DeviceRequest{RequestID: id, UserID: w.owner,
		HarnessID: w.harness, SessionID: w.session, DeviceID: "dev-" + id, Request: body, Sig: "sig", UserAgent: &ua}, now)
	if err != nil {
		t.Fatalf("create device request: %v", err)
	}
	return d
}

func TestRemoteHarness_Upsert(t *testing.T) {
	w := newRCDeviceWorld(t)
	ctx := context.Background()
	before, _ := w.r.GetRemoteHarness(ctx, w.harness)
	tok, _ := rcAgentToken(t, w.r, w.owner, "c", nil)
	h, err := w.r.UpsertRemoteHarness(ctx, RemoteHarness{HarnessID: w.harness, UserID: w.owner,
		HarnessPub: "pub-" + w.harness, Host: "amp-agent-2", OS: "linux", Label: "renamed", Mode: "interactive", AgentTokenID: &tok.ID})
	if err != nil {
		t.Fatal(err)
	}
	if h.Host != "amp-agent-2" || h.Label != "renamed" || h.Mode != "interactive" || h.AgentTokenID == nil ||
		!h.FirstSeenAt.Equal(before.FirstSeenAt) || h.LastSeenAt.Before(before.LastSeenAt) {
		t.Fatalf("updated = %+v (before %+v)", h, before)
	}
	if _, err := w.r.UpsertRemoteHarness(ctx, RemoteHarness{HarnessID: w.harness, UserID: w.other,
		HarnessPub: "pub-" + w.harness, Mode: "daemon"}); !errors.Is(err, ErrHarnessOwnedElsewhere) {
		t.Fatalf("another owner: %v", err)
	}
	if _, err := w.r.UpsertRemoteHarness(ctx, RemoteHarness{HarnessID: w.harness, UserID: w.owner,
		HarnessPub: "another key", Mode: "daemon"}); !errors.Is(err, ErrHarnessKeyMismatch) {
		t.Fatalf("another key: %v", err)
	}
	if _, err := w.r.UpsertRemoteHarness(ctx, RemoteHarness{HarnessID: "h-bad-" + rcRandHex(4), UserID: w.owner,
		HarnessPub: "p", Mode: "server"}); err == nil {
		t.Fatal("a mode outside the CHECK was stored")
	}
	if got, _ := w.r.GetRemoteHarness(ctx, w.harness); got.UserID != w.owner || got.HarnessPub != "pub-"+w.harness {
		t.Fatalf("owner or key changed: %+v", got)
	}
	if _, err := w.r.GetRemoteHarness(ctx, "h-none"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("unknown harness: %v", err)
	}
	list, err := w.r.ListRemoteHarnesses(ctx, w.owner)
	if err != nil || len(list) != 1 || list[0].HarnessID != w.harness {
		t.Fatalf("list = %+v, %v", list, err)
	}
	if l, _ := w.r.ListRemoteHarnesses(ctx, w.other); len(l) != 0 {
		t.Fatalf("another user's list = %+v", l)
	}
}

func TestRemoteHarness_Nonce(t *testing.T) {
	w := newRCDeviceWorld(t)
	ctx := context.Background()
	now := time.Now()
	nonce := rcRandHex(11)
	// Concurrent first uses: exactly one is fresh.
	var wg sync.WaitGroup
	var mu sync.Mutex
	fresh := 0
	for i := 0; i < 8; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			ok, err := w.r.UseHarnessNonce(ctx, w.harness, nonce, now)
			if err != nil {
				t.Error(err)
			}
			if ok {
				mu.Lock()
				fresh++
				mu.Unlock()
			}
		}()
	}
	wg.Wait()
	if fresh != 1 {
		t.Fatalf("%d fresh uses of one nonce, want 1", fresh)
	}
	// Another harness may use the same nonce; after 120 s it is fresh again.
	if ok, _ := w.r.UseHarnessNonce(ctx, "h-other", nonce, now); !ok {
		t.Fatal("the cache is not per harness")
	}
	if ok, _ := w.r.UseHarnessNonce(ctx, w.harness, nonce, now.Add(119*time.Second)); ok {
		t.Fatal("reused within 120 s")
	}
	if ok, _ := w.r.UseHarnessNonce(ctx, w.harness, nonce, now.Add(HarnessNonceTTL)); !ok {
		t.Fatal("not usable after 120 s")
	}
	if n, err := w.r.SweepHarnessNonces(ctx, now.Add(time.Hour)); err != nil || n < 2 {
		t.Fatalf("sweep = %d, %v", n, err)
	}
}

func TestDeviceRequest_CreateAndRead(t *testing.T) {
	w := newRCDeviceWorld(t)
	ctx := context.Background()
	now := time.Now()
	d := w.request(t, now)
	if d.State != DeviceRequestPending || d.UserID != w.owner || d.HarnessHost != "amp-agent-1" || d.HarnessLabel != "homelab" ||
		d.ProjectID == nil || *d.ProjectID != w.project || d.ProjectName == nil || *d.ProjectName != w.projName ||
		d.UserEmail != w.ownerMail || !d.ExpiresAt.Equal(d.CreatedAt.Add(DeviceRequestTTL)) || d.FinalAt != nil {
		t.Fatalf("created = %+v", d)
	}
	var req map[string]any
	if err := json.Unmarshal(d.Request, &req); err != nil || req["request_id"] != d.RequestID {
		t.Fatalf("request = %s (%v)", d.Request, err)
	}
	// Duplicate id; unknown harness.
	dup := *d
	if _, err := w.r.CreateDeviceRequest(ctx, dup, now); !errors.Is(err, ErrDuplicateDeviceRequest) {
		t.Fatalf("duplicate: %v", err)
	}
	dup.RequestID, dup.HarnessID = rcRandHex(11), "h-none"
	if _, err := w.r.CreateDeviceRequest(ctx, dup, now); !errors.Is(err, ErrNotFound) {
		t.Fatalf("unknown harness: %v", err)
	}
	// Reads are the owner's only.
	if _, err := w.r.GetDeviceRequest(ctx, w.other, d.RequestID); !errors.Is(err, ErrNotFound) {
		t.Fatalf("another user's get: %v", err)
	}
	if l, _ := w.r.ListDeviceRequests(ctx, w.other, true, now); len(l) != 0 {
		t.Fatalf("another user's list: %+v", l)
	}
	pending, err := w.r.ListDeviceRequests(ctx, w.owner, false, now)
	if err != nil || len(pending) != 1 || pending[0].RequestID != d.RequestID {
		t.Fatalf("pending list = %+v, %v", pending, err)
	}
	// An expired pending row is not listed as pending.
	if l, _ := w.r.ListDeviceRequests(ctx, w.owner, false, now.Add(DeviceRequestTTL)); len(l) != 0 {
		t.Fatalf("expired pending listed: %+v", l)
	}
	hl, err := w.r.ListHarnessDeviceRequests(ctx, w.harness, now)
	if err != nil || len(hl) != 1 || hl[0].UserEmail != w.ownerMail {
		t.Fatalf("harness list = %+v, %v", hl, err)
	}
}

func TestDeviceRequest_RateLimits(t *testing.T) {
	w := newRCDeviceWorld(t)
	now := time.Now()
	for i := 0; i < DeviceRequestMaxPendingPerHarness; i++ {
		w.request(t, now)
	}
	d := DeviceRequest{RequestID: rcRandHex(11), UserID: w.owner, HarnessID: w.harness, SessionID: w.session,
		DeviceID: "dev", Request: json.RawMessage(`{}`), Sig: "s"}
	if _, err := w.r.CreateDeviceRequest(context.Background(), d, now); !errors.Is(err, ErrDeviceRequestRateLimited) {
		t.Fatalf("4th pending on one harness: %v", err)
	}
	// Per person per minute, across harnesses.
	w2 := newRCDeviceWorld(t)
	made := 0
	for i := 0; i < 4; i++ {
		h := "h-rl-" + rcRandHex(6)
		if _, err := w2.r.UpsertRemoteHarness(context.Background(), RemoteHarness{HarnessID: h, UserID: w2.owner, HarnessPub: h, Mode: "daemon"}); err != nil {
			t.Fatal(err)
		}
		for j := 0; j < 3; j++ {
			_, err := w2.r.CreateDeviceRequest(context.Background(), DeviceRequest{RequestID: rcRandHex(11), UserID: w2.owner,
				HarnessID: h, SessionID: w2.session, DeviceID: "dev", Request: json.RawMessage(`{}`), Sig: "s"}, now)
			if err == nil {
				made++
			} else if !errors.Is(err, ErrDeviceRequestRateLimited) {
				t.Fatal(err)
			}
		}
	}
	if made != DeviceRequestMaxPerMinute {
		t.Fatalf("made %d requests in a minute, want %d", made, DeviceRequestMaxPerMinute)
	}
}

func TestDeviceRequest_Decide(t *testing.T) {
	w := newRCDeviceWorld(t)
	ctx := context.Background()
	now := time.Now()

	// Approve from the UI; a second decision (either way, either path) is 409.
	a := w.request(t, now)
	if _, err := w.r.DecideDeviceRequest(ctx, w.other, a.RequestID, true, DecidedViaUI, w.other, now); !errors.Is(err, ErrNotFound) {
		t.Fatalf("another user's approve: %v", err)
	}
	got, err := w.r.DecideDeviceRequest(ctx, w.owner, a.RequestID, true, DecidedViaUI, w.owner, now)
	if err != nil || got.State != DeviceRequestApproved || got.DecidedVia == nil || *got.DecidedVia != DecidedViaUI ||
		got.DecidedBy == nil || *got.DecidedBy != w.owner || got.DecidedAt == nil || got.FinalAt != nil {
		t.Fatalf("approve = %+v, %v", got, err)
	}
	_, err = w.r.DecideDeviceRequest(ctx, w.owner, a.RequestID, false, DecidedViaKeyboard, w.owner, now)
	var se *DeviceRequestStateError
	if !errors.As(err, &se) || se.State != DeviceRequestApproved || !errors.Is(err, ErrConflict) {
		t.Fatalf("second decision: %v", err)
	}

	// Deny from the keyboard: final at once, and listed to the harness for 10 minutes.
	d := w.request(t, now)
	got, err = w.r.DecideDeviceRequest(ctx, w.owner, d.RequestID, false, DecidedViaKeyboard, w.owner, now)
	if err != nil || got.State != DeviceRequestDenied || got.FinalAt == nil {
		t.Fatalf("deny = %+v, %v", got, err)
	}
	if _, err := w.r.DecideDeviceRequest(ctx, w.owner, d.RequestID, true, DecidedViaUI, w.owner, now); !errors.As(err, &se) || se.State != DeviceRequestDenied {
		t.Fatalf("approve after deny: %v", err)
	}
	if _, err := w.r.DecideDeviceRequest(ctx, w.owner, d.RequestID, true, "relay", w.owner, now); err == nil {
		t.Fatal("an unknown via was accepted")
	}
	ids := func(at time.Time) map[string]string {
		l, err := w.r.ListHarnessDeviceRequests(ctx, w.harness, at)
		if err != nil {
			t.Fatal(err)
		}
		m := map[string]string{}
		for _, x := range l {
			m[x.RequestID] = x.State
		}
		return m
	}
	if m := ids(now.Add(time.Minute)); m[a.RequestID] != DeviceRequestApproved || m[d.RequestID] != DeviceRequestDenied {
		t.Fatalf("harness list = %v", m)
	}
	if m := ids(now.Add(11 * time.Minute)); m[d.RequestID] != "" {
		t.Fatalf("a denial older than 10 minutes is still listed: %v", m)
	}

	// First decision wins under a race between the UI and the keyboard.
	race := w.request(t, now)
	var wg sync.WaitGroup
	var mu sync.Mutex
	wins := 0
	for i := 0; i < 6; i++ {
		wg.Add(1)
		go func(approve bool) {
			defer wg.Done()
			via := DecidedViaUI
			if !approve {
				via = DecidedViaKeyboard
			}
			_, err := w.r.DecideDeviceRequest(ctx, w.owner, race.RequestID, approve, via, w.owner, now)
			if err == nil {
				mu.Lock()
				wins++
				mu.Unlock()
			} else if !errors.Is(err, ErrConflict) {
				t.Error(err)
			}
		}(i%2 == 0)
	}
	wg.Wait()
	if wins != 1 {
		t.Fatalf("%d decisions won, want 1", wins)
	}
}

func TestDeviceRequest_ExpireCancelResult(t *testing.T) {
	w := newRCDeviceWorld(t)
	ctx := context.Background()
	now := time.Now()

	// Deciding after the 10 minutes: 410, and the row becomes expired.
	late := w.request(t, now)
	if _, err := w.r.DecideDeviceRequest(ctx, w.owner, late.RequestID, true, DecidedViaUI, w.owner, now.Add(DeviceRequestTTL)); !errors.Is(err, ErrDeviceRequestExpired) {
		t.Fatalf("late approve: %v", err)
	}
	if got, _ := w.r.GetDeviceRequest(ctx, w.owner, late.RequestID); got.State != DeviceRequestExpired || got.FinalAt == nil {
		t.Fatalf("late row = %+v", got)
	}
	if _, err := w.r.DecideDeviceRequest(ctx, w.owner, late.RequestID, false, DecidedViaUI, w.owner, now); !errors.Is(err, ErrDeviceRequestExpired) {
		t.Fatalf("deciding an expired row: %v", err)
	}

	// Cancel: pending becomes cancelled; anything else is left alone.
	c := w.request(t, now)
	if err := w.r.CancelDeviceRequest(ctx, w.other, c.RequestID, now); !errors.Is(err, ErrNotFound) {
		t.Fatalf("another user's cancel: %v", err)
	}
	if err := w.r.CancelDeviceRequest(ctx, w.owner, c.RequestID, now); err != nil {
		t.Fatal(err)
	}
	if got, _ := w.r.GetDeviceRequest(ctx, w.owner, c.RequestID); got.State != DeviceRequestCancelled {
		t.Fatalf("cancelled = %s", got.State)
	}
	if err := w.r.CancelDeviceRequest(ctx, w.owner, late.RequestID, now); err != nil {
		t.Fatal(err)
	}
	if got, _ := w.r.GetDeviceRequest(ctx, w.owner, late.RequestID); got.State != DeviceRequestExpired {
		t.Fatalf("cancel changed a final row to %s", got.State)
	}

	// Result: pinned only from approved; failed from pending or approved.
	p := w.request(t, now)
	if _, err := w.r.RecordDeviceRequestResult(ctx, w.owner, p.RequestID, DeviceRequestPinned, nil, now); !errors.Is(err, ErrConflict) {
		t.Fatalf("pin a pending request: %v", err)
	}
	if _, err := w.r.DecideDeviceRequest(ctx, w.owner, p.RequestID, true, DecidedViaUI, w.owner, now); err != nil {
		t.Fatal(err)
	}
	got, err := w.r.RecordDeviceRequestResult(ctx, w.owner, p.RequestID, DeviceRequestPinned, nil, now)
	if err != nil || got.State != DeviceRequestPinned || got.FinalAt == nil {
		t.Fatalf("pinned = %+v, %v", got, err)
	}
	if _, err := w.r.RecordDeviceRequestResult(ctx, w.owner, p.RequestID, DeviceRequestFailed, nil, now); !errors.Is(err, ErrConflict) {
		t.Fatalf("result on a final request: %v", err)
	}
	f := w.request(t, now)
	code := "wrong_harness"
	got, err = w.r.RecordDeviceRequestResult(ctx, w.owner, f.RequestID, DeviceRequestFailed, &code, now)
	if err != nil || got.State != DeviceRequestFailed || got.ResultCode == nil || *got.ResultCode != code {
		t.Fatalf("failed = %+v, %v", got, err)
	}
	if _, err := w.r.RecordDeviceRequestResult(ctx, w.owner, f.RequestID, "accepted", nil, now); err == nil {
		t.Fatal("an unknown result was accepted")
	}
	// An approved request can't be pinned after its 10 minutes.
	ap := w.request(t, now)
	if _, err := w.r.DecideDeviceRequest(ctx, w.owner, ap.RequestID, true, DecidedViaUI, w.owner, now); err != nil {
		t.Fatal(err)
	}
	if _, err := w.r.RecordDeviceRequestResult(ctx, w.owner, ap.RequestID, DeviceRequestPinned, nil, now.Add(DeviceRequestTTL)); !errors.Is(err, ErrDeviceRequestExpired) {
		t.Fatalf("late pin: %v", err)
	}

	// Sweep: overdue pending/approved become expired; final rows older than
	// 7 days are deleted.
	overdue := w.request(t, now)
	approvedOverdue := w.request(t, now)
	if _, err := w.r.DecideDeviceRequest(ctx, w.owner, approvedOverdue.RequestID, true, DecidedViaUI, w.owner, now); err != nil {
		t.Fatal(err)
	}
	expired, _, err := w.r.SweepDeviceRequests(ctx, now.Add(DeviceRequestTTL))
	if err != nil || expired < 2 {
		t.Fatalf("sweep expired %d, %v", expired, err)
	}
	for _, id := range []string{overdue.RequestID, approvedOverdue.RequestID} {
		if got, _ := w.r.GetDeviceRequest(ctx, w.owner, id); got.State != DeviceRequestExpired {
			t.Fatalf("%s = %s after the sweep", id, got.State)
		}
	}
	_, deleted, err := w.r.SweepDeviceRequests(ctx, now.Add(7*24*time.Hour+DeviceRequestTTL+time.Second))
	if err != nil || deleted < 7 {
		t.Fatalf("sweep deleted %d, %v", deleted, err)
	}
	if _, err := w.r.GetDeviceRequest(ctx, w.owner, p.RequestID); !errors.Is(err, ErrNotFound) {
		t.Fatalf("a final row older than 7 days survived: %v", err)
	}
}

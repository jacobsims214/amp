package main

// Remote control v2, relay side (AMP #6256; protocol.md 5.9, 6.6, 8.2, 11,
// 12.6): the #6249 command ops and their buckets and audits, the `commands`
// snapshot slot, history_page delivery, accepted_through after a relay
// restart (#6304), and proven sessions: supersede, the unproven sweep and
// by-harness (#6305).

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/simstech/amp-api/internal/domain"
)

// registerWith registers who's harness with key k and extra registration
// members (mode, label).
func (e *relayEnv) registerWith(t *testing.T, who string, k rcKey, extra map[string]any) *rcSession {
	t.Helper()
	reg := e.registration(k)
	for key, v := range extra {
		reg[key] = v
	}
	st, body, _ := e.do(t, "POST", "/relay/v1/sessions", reg, as(who))
	wantStatus(t, "register", st, body, 201, "")
	return &rcSession{e: e, who: who, harness: k, id: body["session_id"].(string), token: body["connect_token"].(string)}
}

// refresh renews s's connect token with a signed proof and returns the answer.
func (s *rcSession) refresh(t *testing.T) map[string]any {
	t.Helper()
	st, body, _ := s.e.do(t, "POST", "/relay/v1/sessions/"+s.id+"/token", s.e.tokenProof(t, s.harness, s.id), as(s.who))
	wantStatus(t, "token refresh", st, body, 200, "")
	s.token = body["connect_token"].(string)
	return body
}

func commandsBody(n int) map[string]any {
	cmds := make([]any, 0, n)
	for i := 0; i < n; i++ {
		cmds = append(cmds, map[string]any{"name": "usage", "usage": "/usage", "summary": "tokens and cost", "args": "none"})
	}
	return map[string]any{"commands": cmds, "local_only": []any{"connect"}}
}

func chunk(index int, data string) map[string]any {
	return map[string]any{"phase": "chunk", "upload_id": "up-1", "index": index, "data": data}
}

// The #6249 ops are forwarded byte-identical, audited without content, and
// `commands` is kept in the snapshot slot after hello and status.
func TestRelayV2_CommandOpsForwardedAndAudited(t *testing.T) {
	e := newRelayEnv(t, nil)
	s := e.register(t, "alice")
	hc := s.connect(t)
	dev := newRCKey(t)
	s.mustPublish(t, s.hello(t), s.event(t, "status", nil, map[string]any{"busy": false, "devices": []any{}}),
		s.event(t, "commands", nil, commandsBody(2)))
	// After the hello: its empty status.devices unpins every device.
	s.pin(t, dev, e.clock.Now().Add(24*time.Hour))

	// An attaching viewer gets hello, status, then commands as snapshots.
	v := s.watch(t, "")
	v.expect(t, "relay")
	for _, op := range []string{"hello", "status", "commands"} {
		if got := dataOf(t, v.expect(t, "snapshot"))["op"]; got != op {
			t.Fatalf("snapshot %s: got %v", op, got)
		}
	}

	const secret = "SECRET-ARGS-6256"
	seq := int64(100)
	for _, c := range []struct {
		op   string
		body map[string]any
	}{
		{"slash", map[string]any{"name": "compact", "args": "keep the " + secret}},
		{"answer", map[string]any{"question_id": "q-" + secret, "option": nil, "text": "yes " + secret}},
		{"history", map[string]any{"before": nil, "limit": 200}},
		{"history", map[string]any{"before": "c1", "limit": 50}},
		{"attach", map[string]any{"phase": "start", "upload_id": "up-1", "name": secret + ".png", "mime": "image/png",
			"size": 1234, "sha256": strings.Repeat("A", 43)}},
		{"attach", chunk(0, "AAAA")},
		{"attach", map[string]any{"phase": "cancel", "upload_id": "up-1"}},
	} {
		seq++
		cmd := s.command(t, dev, seq, c.op, c.body)
		st, body, _ := s.send(t, cmd)
		wantStatus(t, c.op, st, body, 202, "")
		if got := hc.waitFor(t, "command", ""); got.Data != string(cmd) {
			t.Fatalf("%s forwarded:\n got %s\nwant %s", c.op, got.Data, cmd)
		}
	}

	// Audits: metadata only, never the args, text, question id or file name.
	slash := remoteAudit(t, e.w.s.repo, e.w.org.ID, domain.AuditRemoteSlash, s.id)
	if len(slash) != 1 || slash[0].Details["name"] != "compact" {
		t.Fatalf("remote.slash: %+v", slash)
	}
	answer := remoteAudit(t, e.w.s.repo, e.w.org.ID, domain.AuditRemoteAnswer, s.id)
	if len(answer) != 1 || answer[0].Details["len"] != float64(len("yes "+secret)) {
		t.Fatalf("remote.answer: %+v", answer)
	}
	// Sampled: two history commands within a minute, one row.
	hist := remoteAudit(t, e.w.s.repo, e.w.org.ID, domain.AuditRemoteHistory, s.id)
	if len(hist) != 1 || hist[0].Details["before_present"] != false || hist[0].Details["limit"] != float64(200) {
		t.Fatalf("remote.history: %+v", hist)
	}
	// The upload start is remote.upload {op, size} (AMP #6314), never the
	// name; remote.attach stays the stream being opened, without a size.
	uploads := remoteAudit(t, e.w.s.repo, e.w.org.ID, domain.AuditRemoteUpload, s.id)
	if len(uploads) != 1 || uploads[0].Details["size"] != float64(1234) || uploads[0].Details["op"] != "attach" {
		t.Fatalf("remote.upload for the upload start only: %+v", uploads)
	}
	if _, named := uploads[0].Details["name"]; named {
		t.Fatalf("remote.upload records the file name: %+v", uploads[0])
	}
	for _, a := range remoteAudit(t, e.w.s.repo, e.w.org.ID, domain.AuditRemoteAttach, s.id) {
		if _, ok := a.Details["size"]; ok {
			t.Fatalf("remote.attach carries an upload: %+v", a)
		}
	}
	all, err := e.w.s.repo.ListAudit(context.Background(), domain.AuditFilter{OrgID: e.w.org.ID, Limit: 500})
	if err != nil {
		t.Fatal(err)
	}
	for _, a := range all {
		raw, _ := json.Marshal(a)
		if strings.Contains(string(raw), secret) {
			t.Fatalf("audit row holds command content: %s", raw)
		}
	}

	// A commands event over 64 entries is refused.
	st, body := s.publish(t, s.event(t, "commands", nil, commandsBody(65)))
	wantStatus(t, "65 commands", st, body, 400, "malformed")
}

// Attach chunks: over the 64 KiB command envelope is refused before the
// harness; chunks have their own bucket (300/min, burst 20) that leaves the
// other ops alone.
func TestRelayV2_AttachChunkLimits(t *testing.T) {
	e := newRelayEnv(t, nil)
	s := e.register(t, "alice")
	hc := s.connect(t)
	dev := newRCKey(t)
	s.mustPublish(t, s.hello(t))
	s.pin(t, dev, e.clock.Now().Add(24*time.Hour))

	// A 40 KiB chunk is 54 614 b64u chars: it fits.
	seq := int64(1)
	st, body, _ := s.send(t, s.command(t, dev, seq, "attach", chunk(0, strings.Repeat("A", 54614))))
	wantStatus(t, "a full chunk", st, body, 202, "")
	hc.expect(t, "command")
	// A chunk whose envelope is over 64 KiB never reaches the harness.
	seq++
	st, body, _ = s.send(t, s.command(t, dev, seq, "attach", chunk(1, strings.Repeat("A", 66000))))
	wantStatus(t, "an oversize chunk", st, body, 413, "too_large")
	select {
	case f := <-hc.frames:
		if !f.Comment {
			t.Fatalf("an oversize chunk was forwarded: %.80s", f.Data)
		}
	case <-time.After(200 * time.Millisecond):
	}

	// The burst is 20 chunks (one is spent above).
	for i := 1; i < 20; i++ {
		seq++
		st, body, _ = s.send(t, s.command(t, dev, seq, "attach", chunk(i, "AAAA")))
		wantStatus(t, "chunk in the burst", st, body, 202, "")
		hc.expect(t, "command")
	}
	seq++
	st, body, _ = s.send(t, s.command(t, dev, seq, "attach", chunk(20, "AAAA")))
	wantStatus(t, "the 21st chunk", st, body, 429, "rate_limited")
	// Other ops still go: start, cancel and stop use the other-ops bucket.
	seq++
	st, body, _ = s.send(t, s.command(t, dev, seq, "attach", map[string]any{"phase": "cancel", "upload_id": "up-1"}))
	wantStatus(t, "cancel after the chunk burst", st, body, 202, "")
	seq++
	st, body, _ = s.send(t, s.command(t, dev, seq, "stop", map[string]any{}))
	wantStatus(t, "stop after the chunk burst", st, body, 202, "")
	// The bucket refills at 5 a second.
	e.clock.Add(time.Second)
	seq++
	st, body, _ = s.send(t, s.command(t, dev, seq, "attach", chunk(20, "AAAA")))
	wantStatus(t, "a chunk after a second", st, body, 202, "")
}

// history_page: device_id allowed, fanned out to the viewers attached now,
// never in the ring or the snapshot slot, limited to 512 KiB.
func TestRelayV2_HistoryPage(t *testing.T) {
	e := newRelayEnv(t, nil)
	s := e.register(t, "alice")
	s.connect(t)
	dev := newRCKey(t)
	s.mustPublish(t, s.hello(t)) // seq 1
	v := s.watch(t, "")
	v.expect(t, "relay")
	v.expect(t, "snapshot")
	v.expect(t, "envelope")

	page := map[string]any{"ref": map[string]any{"device_id": dev.id, "seq": 5}, "before": nil, "through_seq": 1,
		"events": []any{}, "cursor": nil, "start_reached": true, "entries": 0, "truncated": false}
	s.mustPublish(t, s.event(t, "history_page", dev.id, page)) // seq 2
	if f := v.expect(t, "envelope"); f.ID != "2" || dataOf(t, f)["op"] != "history_page" {
		t.Fatalf("history_page to the attached viewer: %+v", f)
	}
	// Seqs stay contiguous through it.
	s.mustPublish(t, s.event(t, "chat_event", nil, map[string]any{"type": "notice"})) // seq 3
	v.waitFor(t, "envelope", "notice")

	// A viewer that attaches later gets the ring without it.
	v2 := s.watch(t, "?from_seq=1")
	v2.expect(t, "relay")
	v2.expect(t, "snapshot")
	if f := v2.expect(t, "envelope"); f.ID != "1" {
		t.Fatalf("replay: %+v", f)
	}
	if f := v2.expect(t, "envelope"); f.ID != "3" {
		t.Fatalf("replay after the hole: %+v (history_page must not be buffered)", f)
	}

	// device_id stays refused on other broadcast ops, commands included.
	st, body := s.publish(t, s.event(t, "commands", dev.id, commandsBody(1)))
	wantStatus(t, "device_id on commands", st, body, 400, "malformed")
	s.seq = 3
	// Over 512 KiB.
	big := map[string]any{"ref": map[string]any{"device_id": dev.id, "seq": 6}, "before": nil, "through_seq": nil,
		"events": []any{map[string]any{"type": "notice", "text": strings.Repeat("x", 600<<10)}}, "cursor": nil,
		"start_reached": true, "entries": 1, "truncated": false}
	st, body = s.publish(t, s.event(t, "history_page", dev.id, big))
	wantStatus(t, "history_page over 512 KiB", st, body, 413, "too_large")
}

// accepted_through (#6304): a number while the holder has known it since
// registration, null after a relay restart until the next batch, which is
// taken as the new start whatever its first seq.
func TestRelayV2_AcceptedThroughAfterRestart(t *testing.T) {
	e := newRelayEnv(t, nil)
	s := e.register(t, "alice")
	if got := s.refresh(t)["accepted_through"]; got != float64(0) {
		t.Fatalf("accepted_through before any event: %v", got)
	}
	s.mustPublish(t, s.hello(t), s.event(t, "status", nil, map[string]any{}), s.event(t, "chat_event", nil, map[string]any{}))
	if got := s.refresh(t)["accepted_through"]; got != float64(3) {
		t.Fatalf("accepted_through: %v", got)
	}

	// The relay restarts: its memory of the session is gone.
	if e.rl.Registry().Remove(s.id) == nil {
		t.Fatal("the session wasn't held here")
	}
	body := s.refresh(t)
	if v, ok := body["accepted_through"]; !ok || v != nil {
		t.Fatalf("accepted_through after a restart: %v (want null)", body)
	}
	// A restarted daemon continues above its seq_ceiling.
	s.seq = 999
	st, out := s.publish(t, s.hello(t))
	if st != 200 || out["accepted_through"] != float64(1000) {
		t.Fatalf("the new start: %d %v", st, out)
	}
	if got := s.refresh(t)["accepted_through"]; got != float64(1000) {
		t.Fatalf("accepted_through after the new start: %v", got)
	}
	// Contiguity holds again from there.
	s.seq++
	st, out = s.publish(t, s.event(t, "chat_event", nil, map[string]any{}))
	wantStatus(t, "a gap after the new start", st, out, 409, "seq_gap")
	if out["expected_seq"] != float64(1001) {
		t.Fatalf("seq_gap: %v", out)
	}
}

// Proven sessions (#6305): a daemon's new session supersedes the old one
// only once it has signed an envelope; by-harness answers only proven
// sessions; interactive sessions never supersede.
func TestRelayV2_ProvenSupersedeAndByHarness(t *testing.T) {
	e := newRelayEnv(t, nil)
	k := newRCKey(t)
	byHarness := func(who, query string) (int, map[string]any) {
		st, body, _ := e.do(t, "GET", "/api/sessions/by-harness/"+k.id+query, nil, as(who))
		return st, body
	}

	old := e.registerWith(t, "alice", k, map[string]any{"mode": "daemon", "label": "agent box"})
	st, body := byHarness("alice", "")
	wantStatus(t, "by-harness before any envelope", st, body, 404, "not_found")
	old.mustPublish(t, old.hello(t))
	st, body = byHarness("alice", "")
	if st != 200 || body["session_id"] != old.id {
		t.Fatalf("by-harness after the hello: %d %v", st, body)
	}
	oldView := old.watch(t, "")
	oldView.expect(t, "relay")

	// A new registration with the same key ends nothing by itself.
	nu := e.registerWith(t, "alice", k, map[string]any{"mode": "daemon"})
	if got, _ := e.w.s.repo.GetRemoteSession(context.Background(), old.id); !got.Active() {
		t.Fatal("registration alone superseded the old session")
	}
	if st, body = byHarness("alice", ""); body["session_id"] != old.id {
		t.Fatalf("by-harness with an unproven newer session: %d %v", st, body)
	}
	// Its first signed envelope proves it and supersedes the old one.
	nu.mustPublish(t, nu.hello(t))
	got, err := e.w.s.repo.GetRemoteSession(context.Background(), old.id)
	if err != nil || got.Active() || got.EndReason == nil || *got.EndReason != domain.RemoteEndSuperseded {
		t.Fatalf("old session after the new one proved: %+v %v", got, err)
	}
	oldView.waitFor(t, "relay", `"superseded"`)
	if st, body = byHarness("alice", ""); st != 200 || body["session_id"] != nu.id {
		t.Fatalf("by-harness after supersede: %d %v", st, body)
	}
	if st, body = byHarness("alice", "?project_id="+fmt.Sprint(e.w.s.projectID)); st != 200 || body["session_id"] != nu.id {
		t.Fatalf("by-harness with the project: %d %v", st, body)
	}
	st, body = byHarness("alice", "?project_id=999999")
	wantStatus(t, "by-harness for another project", st, body, 404, "not_found")
	st, body = byHarness("bob", "")
	wantStatus(t, "by-harness for someone else's harness", st, body, 404, "not_found")
	st, body, _ = e.do(t, "GET", "/api/sessions/by-harness/not-a-fingerprint", nil, as("alice"))
	wantStatus(t, "by-harness with a bad id", st, body, 404, "not_found")
	if disable := remoteAudit(t, e.w.s.repo, e.w.org.ID, domain.AuditRemoteDisable, old.id); len(disable) != 1 ||
		disable[0].Details["reason"] != domain.RemoteEndSuperseded {
		t.Fatalf("remote.disable for the superseded session: %+v", disable)
	}

	// The session list shows mode and label.
	st, list, _ := e.do(t, "GET", "/api/sessions", nil, as("alice"))
	wantStatus(t, "list", st, list, 200, "")
	for _, raw := range list["sessions"].([]any) {
		v := raw.(map[string]any)
		if v["session_id"] == old.id && (v["mode"] != "daemon" || v["label"] != "agent box") {
			t.Fatalf("old session's mode and label: %v", v)
		}
		if v["session_id"] == nu.id && (v["mode"] != "daemon" || v["label"] != "") {
			t.Fatalf("new session's mode and label: %v", v)
		}
	}

	// Interactive sessions of one harness (two chats on one laptop) live side
	// by side.
	k2 := newRCKey(t)
	a := e.registerWith(t, "alice", k2, nil)
	b := e.registerWith(t, "alice", k2, map[string]any{"mode": "interactive"})
	a.mustPublish(t, a.hello(t))
	b.mustPublish(t, b.hello(t))
	for _, s := range []*rcSession{a, b} {
		if got, _ := e.w.s.repo.GetRemoteSession(context.Background(), s.id); !got.Active() || got.ProvenAt == nil {
			t.Fatalf("interactive session %s: %+v", s.id, got)
		}
	}

	// Registration members are checked.
	bad := e.registration(newRCKey(t))
	bad["mode"] = "server"
	st, body, _ = e.do(t, "POST", "/relay/v1/sessions", bad, as("alice"))
	wantStatus(t, "an unknown mode", st, body, 400, "malformed")
	bad["mode"], bad["label"] = "daemon", strings.Repeat("l", 65)
	st, body, _ = e.do(t, "POST", "/relay/v1/sessions", bad, as("alice"))
	wantStatus(t, "a label over 64 characters", st, body, 400, "malformed")
}

// A registration that signs nothing within 120 s ends as unproven.
func TestRelayV2_UnprovenSessionsExpire(t *testing.T) {
	e := newRelayEnv(t, nil)
	silent := e.register(t, "alice")
	proven := e.register(t, "alice")
	proven.mustPublish(t, proven.hello(t))

	e.rl.ExpireNow(context.Background())
	if got, _ := e.w.s.repo.GetRemoteSession(context.Background(), silent.id); !got.Active() {
		t.Fatal("ended before 120 s")
	}
	e.clock.Add(domain.RemoteUnprovenAfter + time.Second)
	e.rl.ExpireNow(context.Background())
	got, _ := e.w.s.repo.GetRemoteSession(context.Background(), silent.id)
	if got.Active() || got.EndReason == nil || *got.EndReason != domain.RemoteEndUnproven {
		t.Fatalf("silent session: %+v", got)
	}
	if got, _ := e.w.s.repo.GetRemoteSession(context.Background(), proven.id); !got.Active() {
		t.Fatalf("a proven session ended: %+v", got)
	}
	st, body, _ := e.do(t, "POST", "/relay/v1/sessions/"+silent.id+"/heartbeat", nil, bearer(silent.token))
	if st != 410 || body["reason"] != domain.RemoteEndUnproven {
		t.Fatalf("the unproven session's token: %d %v", st, body)
	}
}

// The unproven sweep is per replica (#6321): during a rolling update a relay
// from before #6251 never proves its sessions, so a new replica ends only the
// unproven sessions it holds, those of a replica gone for 120 s, and those it
// took over once they've had 120 s here to prove themselves.
func TestRelayV2_UnprovenSweepIsPerHolder(t *testing.T) {
	ctx := context.Background()
	a, b := twoRelays(t)
	active := func(id string) bool {
		t.Helper()
		got, err := a.w.s.repo.GetRemoteSession(ctx, id)
		if err != nil {
			t.Fatal(err)
		}
		return got.Active()
	}
	endedUnproven := func(what, id string) {
		t.Helper()
		got, err := a.w.s.repo.GetRemoteSession(ctx, id)
		if err != nil {
			t.Fatal(err)
		}
		if got.Active() || got.EndReason == nil || *got.EndReason != domain.RemoteEndUnproven {
			t.Fatalf("%s: %+v", what, got)
		}
	}

	// A stands in for an old replica: its session never gets proven_at.
	onA := a.register(t, "alice")
	onB := b.register(t, "alice")
	a.clock.Add(domain.RemoteUnprovenAfter + time.Second)
	b.rl.ExpireNow(ctx)
	if !active(onA.id) {
		t.Fatal("B's sweep ended an unproven session A holds")
	}
	endedUnproven("B's own unproven session", onB.id)
	// A running this code still ends its own.
	a.rl.ExpireNow(ctx)
	endedUnproven("A's own unproven session, swept by A", onA.id)

	// A dies. One of its sessions is taken over by B (the harness reconnects
	// there), the other is orphaned.
	taken := a.register(t, "alice")
	orphan := a.register(t, "alice")
	a.crash()
	db, err := pgx.Connect(ctx, os.Getenv("TEST_DATABASE_URL"))
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close(ctx)
	if _, err := db.Exec(ctx, `UPDATE api_nodes SET heartbeat_at = NOW() - interval '1 hour' WHERE id = $1`,
		a.node.ID()); err != nil {
		t.Fatal(err)
	}
	// Both are past 120 s when the harness reaches B.
	b.clock.Add(domain.RemoteUnprovenAfter + time.Second)
	taken.via(b.relayEnv).connect(t)
	if h := holderOf(t, b.relayEnv, taken.id); h != b.node.ID() {
		t.Fatalf("holder after the takeover: %q", h)
	}
	b.rl.ExpireNow(ctx)
	endedUnproven("a session held by a replica gone for 120 s", orphan.id)
	if !active(taken.id) {
		t.Fatal("a session B just took over ended before it had 120 s to prove itself there")
	}
	b.clock.Add(domain.RemoteUnprovenAfter + time.Second)
	b.rl.ExpireNow(ctx)
	endedUnproven("a taken-over session 120 s after the takeover", taken.id)
}

package relay

// The viewer cap (#6413): a full session replaces the attaching person's
// oldest viewer, and never another person's.

import (
	"encoding/json"
	"errors"
	"testing"

	"github.com/simstech/amp-api/internal/domain"
)

func fullLive(t *testing.T, owner int) (*Live, []*stream) {
	t.Helper()
	l := newLive(&domain.RemoteSession{ID: "rs_cap", OwnerUserID: owner})
	var vs []*stream
	l.mu.Lock()
	defer l.mu.Unlock()
	for i := 0; i < MaxViewers; i++ {
		st := newViewerStream(nil, nil)
		l.addViewer(st, owner)
		vs = append(vs, st)
	}
	return l, vs
}

// Under the cap there's nothing to replace.
func TestViewerCap_RoomLeft(t *testing.T) {
	l := newLive(&domain.RemoteSession{ID: "rs_cap", OwnerUserID: 7})
	l.mu.Lock()
	defer l.mu.Unlock()
	for i := 0; i < MaxViewers; i++ {
		if v, err := l.viewerSlot(7); v != nil || err != nil {
			t.Fatalf("attach %d: %v %v", i+1, v, err)
		}
		l.addViewer(newViewerStream(nil, nil), 7)
	}
}

func isClosed(st *stream) bool {
	select {
	case <-st.done:
		return true
	default:
		return false
	}
}

// Same person, 3 open viewers: the 4th attach closes the oldest with a relay
// `replaced` frame and is admitted; the other two stay.
func TestViewerCap_SamePersonReplacesOldest(t *testing.T) {
	const alice = 7
	l, vs := fullLive(t, alice)
	l.mu.Lock()
	victim, err := l.viewerSlot(alice)
	if err != nil || victim != vs[0] {
		l.mu.Unlock()
		t.Fatalf("4th attach: victim %v err %v, want the oldest viewer", victim, err)
	}
	l.replaceViewer(victim)
	fourth := newViewerStream(nil, nil)
	l.addViewer(fourth, alice)
	l.mu.Unlock()

	if !isClosed(vs[0]) {
		t.Fatal("oldest viewer wasn't closed")
	}
	select {
	case f := <-vs[0].ch:
		var body map[string]any
		if err := json.Unmarshal(f.data, &body); err != nil || f.event != "relay" ||
			body["type"] != "replaced" || body["reason"] != ReplacedReason || f.id != 0 {
			t.Fatalf("replaced frame: %s %s (id %d)", f.event, f.data, f.id)
		}
	default:
		t.Fatal("oldest viewer got no replaced frame")
	}
	if n := l.Viewers(); n != MaxViewers {
		t.Fatalf("viewers after replace: %d, want %d", n, MaxViewers)
	}
	l.mu.Lock()
	_, admitted := l.viewers[fourth]
	_, kept1 := l.viewers[vs[1]]
	_, kept2 := l.viewers[vs[2]]
	_, gone := l.viewers[vs[0]]
	next := l.oldestViewerOf(alice)
	l.mu.Unlock()
	if !admitted || !kept1 || !kept2 || gone || isClosed(vs[1]) || isClosed(vs[2]) {
		t.Fatalf("admitted %v kept %v %v oldest still held %v", admitted, kept1, kept2, gone)
	}
	if next != vs[1] {
		t.Fatal("the next replacement isn't the next oldest")
	}
}

// A person with no viewer on a full session has nothing to replace (the
// attach is refused 429 too_many_viewers), and no one's viewer is closed.
func TestViewerCap_OtherPersonAtCapIsRefused(t *testing.T) {
	const alice, bob = 7, 8
	l, vs := fullLive(t, alice)
	l.mu.Lock()
	victim, err := l.viewerSlot(bob)
	l.mu.Unlock()
	if victim != nil {
		t.Fatalf("bob would replace alice's viewer #%d", victim.attachNo)
	}
	var ae *apiError
	if !errors.As(err, &ae) || ae.status != 429 || ae.code != "too_many_viewers" || ae.extra["retry_after_s"] != 10 {
		t.Fatalf("bob at the cap: %v, want 429 too_many_viewers", err)
	}
	for i, v := range vs {
		if isClosed(v) {
			t.Fatalf("alice's viewer %d closed", i)
		}
	}
	if n := l.Viewers(); n != MaxViewers {
		t.Fatalf("viewers: %d", n)
	}
}

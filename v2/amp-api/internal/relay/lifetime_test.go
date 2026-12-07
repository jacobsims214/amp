package relay

// A viewer stream's lifetime (#6415): at the end the relay closes the stream
// plainly (no relay frame, so not `replaced`) and frees its viewer slot.

import (
	"context"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/simstech/amp-api/internal/domain"
)

func TestViewerLifetime_EndsStreamAndFreesSlot(t *testing.T) {
	const life = 150 * time.Millisecond
	cfg := Config{Keepalive: time.Hour, ViewerLifetime: life, ViewerLifetimeJitter: -1}
	cfg.defaults()
	rl := &Relay{cfg: cfg}

	l := newLive(&domain.RemoteSession{ID: "rs_life", OwnerUserID: 7})
	st := newViewerStream(nil, nil)
	l.mu.Lock()
	l.addViewer(st, 7)
	l.mu.Unlock()
	if n := l.Viewers(); n != 1 {
		t.Fatalf("viewers before: %d", n)
	}

	rec := httptest.NewRecorder()
	initial := []frame{relayFrame(map[string]any{"type": "attached"}), {id: 4, event: "envelope", data: []byte(`{"seq":4}`)}}
	start := time.Now()
	done := make(chan struct{})
	go func() {
		rl.serveViewer(context.Background(), rec, l, st, initial)
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(10 * time.Second):
		t.Fatal("stream still open 10 s after a 150 ms lifetime")
	}
	if took := time.Since(start); took < life {
		t.Fatalf("stream ended after %v, before its %v lifetime", took, life)
	}
	if n := l.Viewers(); n != 0 {
		t.Fatalf("viewers after the lifetime: %d, want the slot freed", n)
	}
	if !isClosed(st) {
		t.Fatal("stream not closed")
	}
	body := rec.Body.String()
	if !strings.Contains(body, "id: 4\nevent: envelope\n") || !strings.Contains(body, `"attached"`) {
		t.Fatalf("initial frames missing: %q", body)
	}
	if strings.Contains(body, "replaced") || strings.Contains(body, `"ended"`) {
		t.Fatalf("lifetime end sent a relay frame (the browser wouldn't resume): %q", body)
	}

	// The freed slot is usable: a full session no longer needs a replacement.
	l.mu.Lock()
	defer l.mu.Unlock()
	for i := 0; i < MaxViewers; i++ {
		if v, err := l.viewerSlot(8); v != nil || err != nil {
			t.Fatalf("attach %d after the lifetime: %v %v", i+1, v, err)
		}
		l.addViewer(newViewerStream(nil, nil), 8)
	}
}

// Jitter only ever shortens the lifetime, and never below lifetime-jitter.
func TestViewerLifetime_Jitter(t *testing.T) {
	cfg := Config{ViewerLifetime: 20 * time.Minute}
	cfg.defaults()
	if cfg.ViewerLifetimeJitter != 2*time.Minute {
		t.Fatalf("default jitter %v, want 2m", cfg.ViewerLifetimeJitter)
	}
	rl := &Relay{cfg: cfg}
	for i := 0; i < 200; i++ {
		if d := rl.viewerLifetime(); d > 20*time.Minute || d <= 18*time.Minute {
			t.Fatalf("lifetime %v outside (18m, 20m]", d)
		}
	}
	var zero Config
	zero.defaults()
	if zero.ViewerLifetime != 20*time.Minute {
		t.Fatalf("default lifetime %v, want 20m", zero.ViewerLifetime)
	}
	rl = &Relay{cfg: Config{ViewerLifetime: time.Minute, ViewerLifetimeJitter: -1}}
	if d := rl.viewerLifetime(); d != time.Minute {
		t.Fatalf("no-jitter lifetime %v", d)
	}
}

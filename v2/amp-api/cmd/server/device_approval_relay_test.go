package main

// The relay learns a device pinned through AMP approval (protocol 7.6, 7.8.5;
// AMP #6344). An accepted pair_result with via "amp" has no link pairing
// behind it, so the relay takes the device's key from amp-api's approved
// request (relay_amp_approved_device, as its own least-privilege role) and
// records it in remote_devices: the device's commands then pass the relay's
// early check instead of being refused as unknown_device.

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/simstech/amp-api/internal/repository"
)

func TestDeviceApproval_RelayLearnsAmpApprovedDevice(t *testing.T) {
	d := newDevEnv(t)
	ctx := context.Background()
	s := d.register(t, "alice")
	hc := s.connect(t)
	d.publish(t, "alice", s.harness)
	signedInNow(d)

	askFor := func(dev rcKey) string {
		t.Helper()
		id := rcNonce()
		st, out, _ := d.do(t, "POST", "/api/remote/device-requests",
			deviceRequest(t, s.id, s.harness.id, dev, id, time.Now().UnixMilli()), as("alice"))
		wantStatus(t, "device request", st, out, 201, "")
		hc.waitFor(t, "device_request", id)
		return id
	}
	approve := func(id string) {
		t.Helper()
		st, out, _ := d.do(t, "POST", "/api/remote/device-requests/"+id+"/approve", nil, as("alice"))
		if st != 200 || out["state"] != "approved" {
			t.Fatalf("approve %s: %d %v", id, st, out)
		}
		hc.waitFor(t, "device_request", id)
	}
	// accepted is the harness's signed pair_result for an AMP request (7.8.5).
	accepted := func(devID, requestID string) {
		t.Helper()
		s.mustPublish(t, s.event(t, "pair_result", devID, map[string]any{
			"pairing_id": requestID, "result": "accepted", "code": nil, "tries_left": nil,
			"pinned_until_ms": time.Now().Add(30 * 24 * time.Hour).UnixMilli(), "via": "amp",
		}))
	}
	known := func(dev rcKey) bool {
		t.Helper()
		_, err := d.w.s.repo.GetRemoteDevice(ctx, d.w.alice.User.ID, s.harness.id, dev.id)
		if err != nil && !errors.Is(err, repository.ErrNotFound) {
			t.Fatal(err)
		}
		return err == nil
	}
	seq := int64(0)
	send := func(dev rcKey) (int, map[string]any) {
		t.Helper()
		seq++
		st, body, _ := s.send(t, s.command(t, dev, seq, "history", map[string]any{"limit": 50}))
		return st, body
	}

	dev := newRCKey(t)
	id := askFor(dev)
	approve(id)
	// Before the harness pins it, the relay doesn't know the device.
	st, body := send(dev)
	wantStatus(t, "command before the pin", st, body, 403, "unknown_device")

	// The harness pins it and says so; its …/result (sent in the background)
	// hasn't arrived yet, so this must not depend on it.
	accepted(dev.id, id)
	got, err := d.w.s.repo.GetRemoteDevice(ctx, d.w.alice.User.ID, s.harness.id, dev.id)
	if err != nil || got.DevicePub != dev.pub || got.Name != "Safari on iPhone" || got.RevokedAt != nil ||
		got.ExpiresAt.Before(time.Now().Add(24*time.Hour)) {
		t.Fatalf("AMP-approved device not recorded: %+v %v", got, err)
	}
	st, body = send(dev)
	wantStatus(t, "command after the AMP pin", st, body, 202, "")
	hc.waitFor(t, "command", dev.id)
	// …/result arriving afterwards (state pinned) changes nothing.
	if st, out := d.hv(t, "alice", "POST", "/harness/v1/device-requests/"+id+"/result", pinnedBy(t, s, id)); st != 200 || out["state"] != "pinned" {
		t.Fatalf("result: %d %v", st, out)
	}
	st, body = send(dev)
	wantStatus(t, "command after the result", st, body, 202, "")

	// Nothing is learned without the owner's approval in amp-api: a pending
	// request, a request for another device, an unknown request id, or a
	// pair_result that doesn't say via "amp".
	pendingDev := newRCKey(t)
	pending := askFor(pendingDev)
	accepted(pendingDev.id, pending)
	otherDev, wrongDev := newRCKey(t), newRCKey(t)
	other := askFor(otherDev)
	approve(other)
	accepted(wrongDev.id, other) // names a device the request isn't for
	unknownDev := newRCKey(t)
	accepted(unknownDev.id, rcNonce())
	linkDev := newRCKey(t)
	linkReq := askFor(linkDev)
	approve(linkReq)
	s.mustPublish(t, s.event(t, "pair_result", linkDev.id, map[string]any{
		"pairing_id": linkReq, "result": "accepted", "code": nil, "tries_left": nil,
		"pinned_until_ms": time.Now().Add(time.Hour).UnixMilli(), "via": "link",
	}))
	for name, k := range map[string]rcKey{"pending": pendingDev, "other request's": wrongDev, "unknown request's": unknownDev, "via link": linkDev} {
		if known(k) {
			t.Fatalf("%s device was recorded", name)
		}
		st, body := send(k)
		wantStatus(t, name+" device's command", st, body, 403, "unknown_device")
	}

	// A revoked approval isn't learned again.
	revDev := newRCKey(t)
	rev := askFor(revDev)
	approve(rev)
	if st, body, _ := d.do(t, "DELETE", "/api/sessions/devices/"+revDev.id, nil, as("alice")); st != 200 {
		t.Fatalf("revoke: %d %v", st, body)
	}
	accepted(revDev.id, rev)
	if known(revDev) {
		t.Fatal("a revoked approval was recorded")
	}
}

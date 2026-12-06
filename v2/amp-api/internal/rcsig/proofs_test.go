package rcsig

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"encoding/json"
	"os"
	"path/filepath"
	"slices"
	"testing"
)

func loadVectors(t *testing.T, file string, into any) {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "testdata", "remote-control", file))
	if err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(raw, into); err != nil {
		t.Fatal(err)
	}
}

// device_decision.json (protocol.md 8.5.3, section 16, #6307).
func TestDeviceDecisionVectors(t *testing.T) {
	var f struct {
		SigningInput string `json:"signing_input"`
		Vectors      []struct {
			Name     string
			Body     string
			Expect   string
			Receiver struct {
				NowMS         int64    `json:"now_ms"`
				PathRequestID string   `json:"path_request_id"`
				HarnessID     string   `json:"harness_id"`
				HarnessPub    string   `json:"harness_pub"`
				SeenNonces    []string `json:"seen_nonces"`
			}
		}
	}
	loadVectors(t, "device_decision.json", &f)
	if len(f.Vectors) < 15 || f.SigningInput == "" {
		t.Fatal("no device_decision vectors")
	}
	for _, v := range f.Vectors {
		pub, ok := ParsePub(v.Receiver.HarnessPub)
		if !ok {
			t.Fatalf("%s: bad harness_pub", v.Name)
		}
		seen := v.Receiver.SeenNonces
		got := CheckDeviceDecision([]byte(v.Body), v.Receiver.PathRequestID, DecisionReceiver{
			NowMS: v.Receiver.NowMS, HarnessID: v.Receiver.HarnessID, HarnessPub: pub,
			Seen: func(n string) bool { return slices.Contains(seen, n) },
		})
		if got != v.Expect {
			t.Errorf("%s: got %s, want %s", v.Name, got, v.Expect)
		}
	}
}

func newKey(t *testing.T) (*ecdsa.PrivateKey, string, string) {
	t.Helper()
	priv, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	raw, _ := priv.PublicKey.Bytes()
	return priv, B64u(raw), Fingerprint(raw)
}

func TestHarnessProofRoundTrip(t *testing.T) {
	priv, pub, id := newKey(t)
	proof := map[string]any{"v": int64(1), "alg": Alg, "harness_id": id, "harness_pub": pub, "host": "amp-agent-1",
		"os": "linux", "label": "homelab", "mode": "daemon", "ts": int64(5000), "nonce": "AAAAAAAAAAAAAAAAAAAAAA"}
	signed, err := Sign(priv, PrefixHarness, proof)
	if err != nil {
		t.Fatal(err)
	}
	body := Wrap("proof", signed)
	nonces := map[string]bool{}
	seen := func(n string) bool { s := nonces[n]; nonces[n] = true; return s }
	rx := HarnessProofReceiver{NowMS: 5000, HarnessID: id, Seen: seen}
	if code, p := CheckHarnessProof(body, rx); code != CodeOK || p.Mode != "daemon" || p.Label != "homelab" {
		t.Fatalf("got %s %+v", code, p)
	}
	if code, _ := CheckHarnessProof(body, rx); code != CodeReplayedNonce {
		t.Fatalf("replay: got %s", code)
	}
	ok := HarnessProofReceiver{NowMS: 5000, HarnessID: id}
	cases := []struct {
		name, want string
		body       []byte
		rx         HarnessProofReceiver
	}{
		{"not the path's harness", CodeMalformed, body, HarnessProofReceiver{NowMS: 5000, HarnessID: "x"}},
		{"stale", CodeStaleTS, body, HarnessProofReceiver{NowMS: 70_000, HarnessID: id}},
		{"changed after signing", CodeBadSignature, Wrap("proof", withSig(signed, map[string]any{"label": "other"})), ok},
		{"v 2", CodeUnsupportedVersion, Wrap("proof", withSig(signed, map[string]any{"v": int64(2)})), ok},
		{"bad mode", CodeMalformed, Wrap("proof", withSig(signed, map[string]any{"mode": "x"})), ok},
		{"extra member", CodeMalformed, []byte(`{"proof":{},"x":1}`), ok},
	}
	for _, c := range cases {
		if code, _ := CheckHarnessProof(c.body, c.rx); code != c.want {
			t.Errorf("%s: got %s, want %s", c.name, code, c.want)
		}
	}
}

// withSig is signed with some members changed (the old signature kept).
func withSig(signed map[string]any, over map[string]any) map[string]any {
	out := map[string]any{}
	for k, v := range signed {
		out[k] = v
	}
	for k, v := range over {
		out[k] = v
	}
	return out
}

func TestDeviceRequestRoundTrip(t *testing.T) {
	priv, pub, id := newKey(t)
	_, _, hid := newKey(t)
	req := map[string]any{"type": "device_request", "v": int64(1), "request_id": "BBBBBBBBBBBBBBBBBBBBBB",
		"session_id": "rs_abc", "harness_id": hid, "device_id": id, "device_pub": pub, "device_name": "Safari on iPhone",
		"ts": int64(9000), "nonce": "CCCCCCCCCCCCCCCCCCCCCC"}
	signed, err := Sign(priv, PrefixDeviceRequest, req)
	if err != nil {
		t.Fatal(err)
	}
	sig := signed["sig"].(string)
	body := Canonical(nil, map[string]any{"request": req, "sig": sig})
	code, d := ParseDeviceRequest(body)
	if code != CodeOK || !d.DeviceIDMatches() || !d.SignatureValid() || d.Stale(9000) || !d.Stale(70_000) {
		t.Fatalf("got %s %+v", code, d)
	}
	// The stored request is the canonical object without sig.
	if string(d.Request) != string(Canonical(nil, req)) {
		t.Fatalf("stored request: %s", d.Request)
	}
	// Signed under another prefix: invalid.
	other, _ := Sign(priv, PrefixHarness, req)
	_, d2 := ParseDeviceRequest(Canonical(nil, map[string]any{"request": req, "sig": other["sig"]}))
	if d2.SignatureValid() {
		t.Fatal("domain separation")
	}
	// A different key's fingerprint as device_id.
	_, pub2, _ := newKey(t)
	req2 := withSig(req, map[string]any{"device_pub": pub2})
	_, d3 := ParseDeviceRequest(Canonical(nil, map[string]any{"request": req2, "sig": sig}))
	if d3.DeviceIDMatches() {
		t.Fatal("device_id mismatch not seen")
	}
	for name, b := range map[string]string{
		"extra member": `{"request":{},"sig":"x","y":1}`,
		"not object":   `[]`,
		"float":        `{"request":{"ts":1.5},"sig":"x"}`,
	} {
		if code, _ := ParseDeviceRequest([]byte(b)); code != CodeMalformed {
			t.Errorf("%s: got %s", name, code)
		}
	}
	bad := withSig(req, map[string]any{"type": "pair_request"})
	if code, _ := ParseDeviceRequest(Canonical(nil, map[string]any{"request": bad, "sig": sig})); code != CodeMalformed {
		t.Errorf("type: got %s", code)
	}
	bad = withSig(req, map[string]any{"v": int64(2)})
	if code, _ := ParseDeviceRequest(Canonical(nil, map[string]any{"request": bad, "sig": sig})); code != CodeUnsupportedVersion {
		t.Errorf("v: got %s", code)
	}
}

func TestDecisionProofRoundTrip(t *testing.T) {
	priv, _, id := newKey(t)
	proof := map[string]any{"v": int64(1), "alg": Alg, "request_id": "BBBBBBBBBBBBBBBBBBBBBB", "harness_id": id,
		"decision": "deny", "ts": int64(1000), "nonce": "DDDDDDDDDDDDDDDDDDDDDD"}
	signed, err := Sign(priv, PrefixDeviceDecision, proof)
	if err != nil {
		t.Fatal(err)
	}
	body := Wrap("proof", signed)
	code, d := ParseDecisionProof(body, "BBBBBBBBBBBBBBBBBBBBBB")
	if code != CodeOK || d.Approve() {
		t.Fatalf("got %s", code)
	}
	if c := d.Check(DecisionReceiver{NowMS: 1000, HarnessID: id, HarnessPub: &priv.PublicKey}); c != CodeOK {
		t.Fatalf("check: %s", c)
	}
	other, _, _ := newKey(t)
	if c := d.Check(DecisionReceiver{NowMS: 1000, HarnessID: id, HarnessPub: &other.PublicKey}); c != CodeBadSignature {
		t.Fatalf("other key: %s", c)
	}
	if code, _ := ParseDecisionProof(body, "EEEEEEEEEEEEEEEEEEEEEE"); code != CodeMalformed {
		t.Fatalf("path: %s", code)
	}
}

// device_result.json (protocol.md 8.5.3, section 16, #6322).
func TestDeviceResultVectors(t *testing.T) {
	var f struct {
		SigningInput string `json:"signing_input"`
		Vectors      []struct {
			Name     string
			Body     string
			Expect   string
			Receiver struct {
				NowMS         int64    `json:"now_ms"`
				PathRequestID string   `json:"path_request_id"`
				HarnessID     string   `json:"harness_id"`
				HarnessPub    string   `json:"harness_pub"`
				SeenNonces    []string `json:"seen_nonces"`
			}
		}
	}
	loadVectors(t, "device_result.json", &f)
	if len(f.Vectors) < 20 || f.SigningInput == "" {
		t.Fatal("no device_result vectors")
	}
	for _, v := range f.Vectors {
		pub, ok := ParsePub(v.Receiver.HarnessPub)
		if !ok {
			t.Fatalf("%s: bad harness_pub", v.Name)
		}
		seen := v.Receiver.SeenNonces
		got := CheckDeviceResult([]byte(v.Body), v.Receiver.PathRequestID, DecisionReceiver{
			NowMS: v.Receiver.NowMS, HarnessID: v.Receiver.HarnessID, HarnessPub: pub,
			Seen: func(n string) bool { return slices.Contains(seen, n) },
		})
		if got != v.Expect {
			t.Errorf("%s: got %s, want %s", v.Name, got, v.Expect)
		}
		// signing_input is valid_pinned's, byte for byte.
		if v.Name == "valid_pinned" {
			code, d := ParseResultProof([]byte(v.Body), v.Receiver.PathRequestID)
			if code != CodeOK || string(SigningInput(PrefixDeviceResult, d.value)) != f.SigningInput {
				t.Errorf("valid_pinned signing input differs: %s", code)
			}
		}
	}
}

func TestResultProofRoundTrip(t *testing.T) {
	priv, _, id := newKey(t)
	base := map[string]any{"v": int64(1), "alg": Alg, "request_id": "BBBBBBBBBBBBBBBBBBBBBB", "harness_id": id,
		"result": "failed", "code": "wrong_user", "pinned_until_ms": nil, "ts": int64(1000), "nonce": "DDDDDDDDDDDDDDDDDDDD_D"}
	signed, err := Sign(priv, PrefixDeviceResult, base)
	if err != nil {
		t.Fatal(err)
	}
	body := Wrap("proof", signed)
	code, d := ParseResultProof(body, "BBBBBBBBBBBBBBBBBBBBBB")
	if code != CodeOK || d.Result != "failed" || d.Code == nil || *d.Code != "wrong_user" || d.PinnedUntilMS != nil {
		t.Fatalf("got %s %+v", code, d)
	}
	nonces := map[string]bool{}
	seen := func(n string) bool { s := nonces[n]; nonces[n] = true; return s }
	rx := DecisionReceiver{NowMS: 1000, HarnessID: id, HarnessPub: &priv.PublicKey, Seen: seen}
	if c := d.Check(rx); c != CodeOK {
		t.Fatalf("check: %s", c)
	}
	if c := d.Check(rx); c != CodeReplayedNonce {
		t.Fatalf("replay: %s", c)
	}
	other, _, _ := newKey(t)
	if c := d.Check(DecisionReceiver{NowMS: 1000, HarnessID: id, HarnessPub: &other.PublicKey}); c != CodeBadSignature {
		t.Fatalf("other key: %s", c)
	}
	// A decision proof's signature over the same object doesn't pass as a result.
	asDecision, _ := Sign(priv, PrefixDeviceDecision, base)
	if c := CheckDeviceResult(Wrap("proof", asDecision), "BBBBBBBBBBBBBBBBBBBBBB",
		DecisionReceiver{NowMS: 1000, HarnessID: id, HarnessPub: &priv.PublicKey}); c != CodeBadSignature {
		t.Fatalf("decision prefix: %s", c)
	}
	pinned, _ := Sign(priv, PrefixDeviceResult, withSig(base, map[string]any{"result": "pinned", "code": nil,
		"pinned_until_ms": int64(99)}))
	if code, d := ParseResultProof(Wrap("proof", pinned), "BBBBBBBBBBBBBBBBBBBBBB"); code != CodeOK || d.Code != nil ||
		d.PinnedUntilMS == nil || *d.PinnedUntilMS != 99 {
		t.Fatalf("pinned: %s", code)
	}
	if code, _ := ParseResultProof(body, "EEEEEEEEEEEEEEEEEEEEEE"); code != CodeMalformed {
		t.Fatalf("path: %s", code)
	}
	if code, _ := ParseResultProof([]byte(`{"result":"failed","code":"wrong_user","pinned_until_ms":null}`), "BBBBBBBBBBBBBBBBBBBBBB"); code != CodeMalformed {
		t.Fatalf("bare body: %s", code)
	}
}

package rcsig

// The proofs amp-api checks itself (protocol.md 7.8, 8.5; AMP #6268):
//
//   - the harness identity publish (8.5.1, PUT /harness/v1/harnesses/:id),
//     signed by the harness key under "amp-rc/1 harness\n";
//   - the device request (7.8.2, POST /api/remote/device-requests), signed by
//     the device key under "amp-rc/1 device-request\n";
//   - the keyboard device decision (8.5.3, POST /harness/v1/device-requests/
//     :id/decision), signed by the harness key under
//     "amp-rc/1 device-decision\n" (#6307);
//   - the device request result (8.5.3, POST /harness/v1/device-requests/
//     :id/result), signed by the harness key under "amp-rc/1 device-result\n"
//     (#6322).
//
// Every signature covers prefix ‖ JCS(object without "sig") (3.2). The checks
// run in the normative order of their section and return the first failing
// code (section 9), or CodeOK. Steps that need the database (the request
// exists, the harness is known, the nonce is unused) are the caller's, which
// is why some checks come in two halves.

import (
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"fmt"
	"math/big"
	"regexp"
	"unicode/utf8"
)

// Protocol constants (protocol.md 2, 3).
const (
	Version    = 1
	Alg        = "ES256"
	MaxBody    = 8 << 10 // every 8.5 body
	TSWindowMS = 60_000

	PrefixHarness        = "amp-rc/1 harness\n"
	PrefixDeviceRequest  = "amp-rc/1 device-request\n"
	PrefixDeviceDecision = "amp-rc/1 device-decision\n"
	PrefixDeviceResult   = "amp-rc/1 device-result\n"
)

// Codes (protocol.md 9.1).
const (
	CodeOK                 = "ok"
	CodeTooLarge           = "too_large"
	CodeMalformed          = "malformed"
	CodeUnsupportedVersion = "unsupported_version"
	CodeUnsupportedAlg     = "unsupported_alg"
	CodeWrongHarness       = "wrong_harness"
	CodeBadSignature       = "bad_signature"
	CodeStaleTS            = "stale_ts"
	CodeReplayedNonce      = "replayed_nonce"
)

// Nonce22 matches a nonce or a request_id: 16 bytes, b64u, 22 characters.
var Nonce22 = regexp.MustCompile(`^[A-Za-z0-9_-]{22}$`)

// fpRE matches a fingerprint: b64u of 32 bytes, 43 characters.
var fpRE = regexp.MustCompile(`^[A-Za-z0-9_-]{43}$`)

// ---- keys and signatures ----

// B64uDecode is strict base64url without padding (protocol section 2).
func B64uDecode(s string) ([]byte, error) { return base64.RawURLEncoding.Strict().DecodeString(s) }

// B64u is base64url without padding.
func B64u(b []byte) string { return base64.RawURLEncoding.EncodeToString(b) }

// ParsePub parses a b64u raw uncompressed P-256 point.
func ParsePub(b64 string) (*ecdsa.PublicKey, bool) {
	raw, err := B64uDecode(b64)
	if err != nil || len(raw) != 65 || raw[0] != 0x04 {
		return nil, false
	}
	pub, err := ecdsa.ParseUncompressedPublicKey(elliptic.P256(), raw)
	if err != nil {
		return nil, false
	}
	return pub, true
}

// Fingerprint is fp(raw): b64u of SHA-256 of the raw public key.
func Fingerprint(raw []byte) string {
	sum := sha256.Sum256(raw)
	return base64.RawURLEncoding.EncodeToString(sum[:])
}

// FingerprintOf is fp of a b64u raw key, "" when it isn't one.
func FingerprintOf(pubB64 string) string {
	if _, ok := ParsePub(pubB64); !ok {
		return ""
	}
	raw, _ := B64uDecode(pubB64)
	return Fingerprint(raw)
}

// FingerprintDisplay is the people-facing fingerprint (section 2): the
// first 8 bytes of SHA-256 of the raw key, upper-case hex in groups of 4.
func FingerprintDisplay(pubB64 string) string {
	raw, err := B64uDecode(pubB64)
	if err != nil || len(raw) == 0 {
		return ""
	}
	sum := sha256.Sum256(raw)
	const hexdig = "0123456789ABCDEF"
	out := make([]byte, 0, 19)
	for i := 0; i < 8; i++ {
		if i > 0 && i%2 == 0 {
			out = append(out, '-')
		}
		out = append(out, hexdig[sum[i]>>4], hexdig[sum[i]&0xF])
	}
	return string(out)
}

// VerifyES256 checks a b64u IEEE P1363 (r||s) signature over msg. High-S is
// accepted (WebCrypto doesn't normalize s).
func VerifyES256(pub *ecdsa.PublicKey, msg []byte, sigB64 string) bool {
	sig, err := B64uDecode(sigB64)
	if err != nil || len(sig) != 64 || pub == nil {
		return false
	}
	r := new(big.Int).SetBytes(sig[:32])
	s := new(big.Int).SetBytes(sig[32:])
	sum := sha256.Sum256(msg)
	return ecdsa.Verify(pub, sum[:], r, s)
}

// SigningInput is prefix ‖ JCS(obj without "sig").
func SigningInput(prefix string, obj map[string]any) []byte {
	unsigned := make(map[string]any, len(obj))
	for k, v := range obj {
		if k != "sig" {
			unsigned[k] = v
		}
	}
	return Canonical([]byte(prefix), unsigned)
}

// Sign signs obj (any "sig" is replaced) under prefix and returns obj with
// its "sig". For tests and tools that play the harness or the browser:
// amp-api never signs anything. Values must be nil, bool, int64, string,
// []any or map[string]any.
func Sign(priv *ecdsa.PrivateKey, prefix string, obj map[string]any) (map[string]any, error) {
	sum := sha256.Sum256(SigningInput(prefix, obj))
	r, s, err := ecdsa.Sign(rand.Reader, priv, sum[:])
	if err != nil {
		return nil, fmt.Errorf("sign: %w", err)
	}
	sig := make([]byte, 64)
	r.FillBytes(sig[:32])
	s.FillBytes(sig[32:])
	out := make(map[string]any, len(obj)+1)
	for k, v := range obj {
		out[k] = v
	}
	out["sig"] = base64.RawURLEncoding.EncodeToString(sig)
	return out, nil
}

// Wrap returns {"<member>": obj} as canonical JSON (a request body).
func Wrap(member string, obj map[string]any) []byte {
	return Canonical(nil, map[string]any{member: obj})
}

// ---- shared shape checks ----

// exactly reports whether m has exactly these members.
func exactly(m map[string]any, members []string) bool {
	if len(m) != len(members) {
		return false
	}
	for _, k := range members {
		if _, ok := m[k]; !ok {
			return false
		}
	}
	return true
}

// single parses body as {"<member>": {...}} under the profile.
func single(body []byte, member string) (map[string]any, string) {
	if len(body) > MaxBody {
		return nil, CodeTooLarge
	}
	v, err := ParseStrict(body)
	if err != nil {
		return nil, CodeMalformed
	}
	outer, ok := v.(map[string]any)
	if !ok || len(outer) != 1 {
		return nil, CodeMalformed
	}
	in, ok := outer[member].(map[string]any)
	if !ok {
		return nil, CodeMalformed
	}
	return in, CodeOK
}

func str(m map[string]any, k string) (string, bool) { s, ok := m[k].(string); return s, ok }
func num(m map[string]any, k string) (int64, bool)  { n, ok := m[k].(int64); return n, ok }

// staleTS reports whether ts is outside ±60 s of now.
func staleTS(ts, nowMS int64) bool { d := ts - nowMS; return d > TSWindowMS || d < -TSWindowMS }

// runes reports whether s has lo..hi Unicode scalar values.
func runes(s string, lo, hi int) bool { n := utf8.RuneCountInString(s); return n >= lo && n <= hi }

// ---- 8.5.1 harness identity ----

var harnessProofMembers = []string{"v", "alg", "harness_id", "harness_pub", "host", "os", "label", "mode", "ts", "nonce", "sig"}

// HarnessProof is a parsed identity publish proof.
type HarnessProof struct {
	HarnessID, HarnessPub, Host, OS, Label, Mode string
	TS                                           int64
	Nonce                                        string
}

// HarnessProofReceiver is what the 8.5.1 check needs: the path's harness_id,
// the clock, and the nonce cache (Seen records the nonce when it is fresh;
// nil skips the replay check).
type HarnessProofReceiver struct {
	NowMS     int64
	HarnessID string
	Seen      func(nonce string) bool
}

// CheckHarnessProof checks PUT /harness/v1/harnesses/:id's body in 8.5.1's
// order: malformed, unsupported_version, unsupported_alg, malformed
// (harness_id isn't the path's or fp(harness_pub)), bad_signature, stale_ts,
// replayed_nonce. The ownership and rate checks are the caller's.
func CheckHarnessProof(body []byte, rx HarnessProofReceiver) (string, *HarnessProof) {
	p, code := single(body, "proof")
	if code != CodeOK {
		return code, nil
	}
	if !exactly(p, harnessProofMembers) {
		return CodeMalformed, nil
	}
	v, ok1 := num(p, "v")
	alg, ok2 := str(p, "alg")
	hid, ok3 := str(p, "harness_id")
	hpub, ok4 := str(p, "harness_pub")
	host, ok5 := str(p, "host")
	osName, ok6 := str(p, "os")
	label, ok7 := str(p, "label")
	mode, ok8 := str(p, "mode")
	ts, ok9 := num(p, "ts")
	nonce, ok10 := str(p, "nonce")
	sig, ok11 := str(p, "sig")
	if !(ok1 && ok2 && ok3 && ok4 && ok5 && ok6 && ok7 && ok8 && ok9 && ok10 && ok11) || !Nonce22.MatchString(nonce) ||
		!runes(host, 0, 255) || !runes(osName, 0, 64) || !runes(label, 0, 64) ||
		(mode != "interactive" && mode != "daemon") {
		return CodeMalformed, nil
	}
	switch {
	case v != Version:
		return CodeUnsupportedVersion, nil
	case alg != Alg:
		return CodeUnsupportedAlg, nil
	case hid != rx.HarnessID || FingerprintOf(hpub) != hid:
		return CodeMalformed, nil
	}
	pub, _ := ParsePub(hpub)
	if !VerifyES256(pub, SigningInput(PrefixHarness, p), sig) {
		return CodeBadSignature, nil
	}
	if staleTS(ts, rx.NowMS) {
		return CodeStaleTS, nil
	}
	if rx.Seen != nil && rx.Seen(nonce) {
		return CodeReplayedNonce, nil
	}
	return CodeOK, &HarnessProof{HarnessID: hid, HarnessPub: hpub, Host: host, OS: osName, Label: label, Mode: mode,
		TS: ts, Nonce: nonce}
}

// ---- 7.8.2 / 8.5.2 device request ----

var deviceRequestMembers = []string{"type", "v", "request_id", "session_id", "harness_id", "device_id", "device_pub",
	"device_name", "ts", "nonce"}

// DeviceRequest is a parsed device request (the 10 members of 7.8.2), with
// the signed object as canonical JSON (what amp-api stores and the harness
// verifies again) and its sig.
type DeviceRequest struct {
	RequestID, SessionID, HarnessID, DeviceID, DevicePub, DeviceName string
	TS                                                               int64
	Nonce                                                            string
	Request                                                          []byte // JCS of the 10 members
	Sig                                                              string

	value map[string]any
}

// ParseDeviceRequest is 8.5.2's first check: the profile and exactly the 10
// request members and sig, with their types and formats (malformed;
// too_large over 8 KiB). type must be "device_request" and v 1
// (unsupported_version otherwise).
func ParseDeviceRequest(body []byte) (string, *DeviceRequest) {
	if len(body) > MaxBody {
		return CodeTooLarge, nil
	}
	v, err := ParseStrict(body)
	if err != nil {
		return CodeMalformed, nil
	}
	outer, ok := v.(map[string]any)
	if !ok || !exactly(outer, []string{"request", "sig"}) {
		return CodeMalformed, nil
	}
	req, ok := outer["request"].(map[string]any)
	sig, ok2 := outer["sig"].(string)
	if !ok || !ok2 || !exactly(req, deviceRequestMembers) {
		return CodeMalformed, nil
	}
	typ, ok1 := str(req, "type")
	ver, ok3 := num(req, "v")
	d := &DeviceRequest{Sig: sig, value: req}
	var ok4, ok5, ok6, ok7, ok8, ok9, ok10, ok11 bool
	d.RequestID, ok4 = str(req, "request_id")
	d.SessionID, ok5 = str(req, "session_id")
	d.HarnessID, ok6 = str(req, "harness_id")
	d.DeviceID, ok7 = str(req, "device_id")
	d.DevicePub, ok8 = str(req, "device_pub")
	d.DeviceName, ok9 = str(req, "device_name")
	d.TS, ok10 = num(req, "ts")
	d.Nonce, ok11 = str(req, "nonce")
	if !(ok1 && ok3 && ok4 && ok5 && ok6 && ok7 && ok8 && ok9 && ok10 && ok11) ||
		!Nonce22.MatchString(d.RequestID) || !Nonce22.MatchString(d.Nonce) || !fpRE.MatchString(d.HarnessID) ||
		!fpRE.MatchString(d.DeviceID) || !runes(d.DeviceName, 1, 64) || len(d.SessionID) > 64 || d.SessionID == "" {
		return CodeMalformed, nil
	}
	if typ != "device_request" {
		return CodeMalformed, nil
	}
	if ver != Version {
		return CodeUnsupportedVersion, nil
	}
	d.Request = Canonical(nil, req)
	return CodeOK, d
}

// DeviceIDMatches is fp(device_pub) == device_id (8.5.2: malformed when not).
func (d *DeviceRequest) DeviceIDMatches() bool { return FingerprintOf(d.DevicePub) == d.DeviceID }

// SignatureValid verifies sig with device_pub over "amp-rc/1 device-request\n"
// ‖ JCS(request).
func (d *DeviceRequest) SignatureValid() bool {
	pub, ok := ParsePub(d.DevicePub)
	return ok && VerifyES256(pub, SigningInput(PrefixDeviceRequest, d.value), d.Sig)
}

// Stale reports whether ts is outside ±60 s of now (400 stale_ts).
func (d *DeviceRequest) Stale(nowMS int64) bool { return staleTS(d.TS, nowMS) }

// ---- 8.5.3 keyboard device decision (#6307) ----

var decisionProofMembers = []string{"v", "alg", "request_id", "harness_id", "decision", "ts", "nonce", "sig"}

// DecisionProof is a parsed keyboard decision proof.
type DecisionProof struct {
	RequestID, HarnessID, Decision string
	TS                             int64
	Nonce                          string

	sig   string
	value map[string]any
}

// Approve reports whether the decision is "approve".
func (d *DecisionProof) Approve() bool { return d.Decision == "approve" }

// ParseDecisionProof is the first half of 8.5.3's check, before the request
// is looked up: the profile and exactly the 8 members (malformed),
// unsupported_version, unsupported_alg, and request_id is the path's
// (malformed).
func ParseDecisionProof(body []byte, pathRequestID string) (string, *DecisionProof) {
	p, code := single(body, "proof")
	if code != CodeOK {
		return code, nil
	}
	if !exactly(p, decisionProofMembers) {
		return CodeMalformed, nil
	}
	v, ok1 := num(p, "v")
	alg, ok2 := str(p, "alg")
	d := &DecisionProof{value: p}
	var ok3, ok4, ok5, ok6, ok7, ok8 bool
	d.RequestID, ok3 = str(p, "request_id")
	d.HarnessID, ok4 = str(p, "harness_id")
	d.Decision, ok5 = str(p, "decision")
	d.TS, ok6 = num(p, "ts")
	d.Nonce, ok7 = str(p, "nonce")
	d.sig, ok8 = str(p, "sig")
	if !(ok1 && ok2 && ok3 && ok4 && ok5 && ok6 && ok7 && ok8) || !Nonce22.MatchString(d.Nonce) ||
		(d.Decision != "approve" && d.Decision != "deny") {
		return CodeMalformed, nil
	}
	switch {
	case v != Version:
		return CodeUnsupportedVersion, nil
	case alg != Alg:
		return CodeUnsupportedAlg, nil
	case d.RequestID != pathRequestID:
		return CodeMalformed, nil
	}
	return CodeOK, d
}

// DecisionReceiver is what the second half of 8.5.3's check needs: the
// request's harness_id, that harness's registered key (remote_harnesses
// .harness_pub), the clock and the per-harness nonce cache (Seen records a
// fresh nonce; nil skips the replay check).
type DecisionReceiver struct {
	NowMS      int64
	HarnessID  string
	HarnessPub *ecdsa.PublicKey
	Seen       func(nonce string) bool
}

// Check is the second half of 8.5.3's proof check, after the request was
// found and is the caller's: wrong_harness, bad_signature, stale_ts,
// replayed_nonce.
func (d *DecisionProof) Check(rx DecisionReceiver) string {
	switch {
	case d.HarnessID != rx.HarnessID:
		return CodeWrongHarness
	case !VerifyES256(rx.HarnessPub, SigningInput(PrefixDeviceDecision, d.value), d.sig):
		return CodeBadSignature
	case staleTS(d.TS, rx.NowMS):
		return CodeStaleTS
	case rx.Seen != nil && rx.Seen(d.Nonce):
		return CodeReplayedNonce
	}
	return CodeOK
}

// CheckDeviceDecision runs both halves for a request that exists and is the
// caller's (device_decision.json's receiver): pathRequestID is the path's,
// rx the request's harness and key.
func CheckDeviceDecision(body []byte, pathRequestID string, rx DecisionReceiver) string {
	code, d := ParseDecisionProof(body, pathRequestID)
	if code != CodeOK {
		return code
	}
	return d.Check(rx)
}

// ---- 8.5.3 device request result (#6322) ----

var resultProofMembers = []string{"v", "alg", "request_id", "harness_id", "result", "code", "pinned_until_ms", "ts",
	"nonce", "sig"}

// resultCodeRE is a 9.3 code as the result carries it: 1-64 characters of
// lower-case letters, digits and "_".
var resultCodeRE = regexp.MustCompile(`^[a-z0-9_]{1,64}$`)

// ResultProof is a parsed result proof: the harness reports what it did with
// a request (7.8.5): "pinned" with pinned_until_ms, or "failed" with a code.
type ResultProof struct {
	RequestID, HarnessID, Result string
	Code                         *string // "failed" only
	PinnedUntilMS                *int64  // "pinned" only
	TS                           int64
	Nonce                        string

	sig   string
	value map[string]any
}

// ParseResultProof is the first half of 8.5.3's result check, before the
// request is looked up: the profile and exactly the 10 members, with
// result "pinned" (code null, pinned_until_ms an integer) or "failed" (code a
// 9.3 code, pinned_until_ms null) (malformed), unsupported_version,
// unsupported_alg, and request_id is the path's (malformed).
func ParseResultProof(body []byte, pathRequestID string) (string, *ResultProof) {
	p, code := single(body, "proof")
	if code != CodeOK {
		return code, nil
	}
	if !exactly(p, resultProofMembers) {
		return CodeMalformed, nil
	}
	v, ok1 := num(p, "v")
	alg, ok2 := str(p, "alg")
	d := &ResultProof{value: p}
	var ok3, ok4, ok5, ok6, ok7, ok8 bool
	d.RequestID, ok3 = str(p, "request_id")
	d.HarnessID, ok4 = str(p, "harness_id")
	d.Result, ok5 = str(p, "result")
	d.TS, ok6 = num(p, "ts")
	d.Nonce, ok7 = str(p, "nonce")
	d.sig, ok8 = str(p, "sig")
	if !(ok1 && ok2 && ok3 && ok4 && ok5 && ok6 && ok7 && ok8) || !Nonce22.MatchString(d.Nonce) {
		return CodeMalformed, nil
	}
	switch d.Result {
	case "pinned":
		until, ok := num(p, "pinned_until_ms")
		if p["code"] != nil || !ok || until <= 0 {
			return CodeMalformed, nil
		}
		d.PinnedUntilMS = &until
	case "failed":
		c, ok := str(p, "code")
		if !ok || !resultCodeRE.MatchString(c) || p["pinned_until_ms"] != nil {
			return CodeMalformed, nil
		}
		d.Code = &c
	default:
		return CodeMalformed, nil
	}
	switch {
	case v != Version:
		return CodeUnsupportedVersion, nil
	case alg != Alg:
		return CodeUnsupportedAlg, nil
	case d.RequestID != pathRequestID:
		return CodeMalformed, nil
	}
	return CodeOK, d
}

// Check is the second half of the result check, after the request was found
// and is the caller's: wrong_harness, bad_signature (verified with the
// request's harness key under "amp-rc/1 device-result\n"), stale_ts,
// replayed_nonce. The receiver is the same as for a decision.
func (d *ResultProof) Check(rx DecisionReceiver) string {
	switch {
	case d.HarnessID != rx.HarnessID:
		return CodeWrongHarness
	case !VerifyES256(rx.HarnessPub, SigningInput(PrefixDeviceResult, d.value), d.sig):
		return CodeBadSignature
	case staleTS(d.TS, rx.NowMS):
		return CodeStaleTS
	case rx.Seen != nil && rx.Seen(d.Nonce):
		return CodeReplayedNonce
	}
	return CodeOK
}

// CheckDeviceResult runs both halves for a request that exists and is the
// caller's (device_result.json's receiver).
func CheckDeviceResult(body []byte, pathRequestID string, rx DecisionReceiver) string {
	code, d := ParseResultProof(body, pathRequestID)
	if code != CodeOK {
		return code
	}
	return d.Check(rx)
}

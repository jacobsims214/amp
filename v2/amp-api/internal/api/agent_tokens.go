package api

// Agent tokens (remote-control protocol 8.4.5, AMP #6261): the signed-in
// person's own harness credentials, from the web UI only (Settings → Remote
// control → Agent tokens). Thin over service.CreateAgentToken /
// ListAgentTokens / RevokeAgentToken, which do every check; errors use the
// 8.1 shape ({"error", "code"}).
//
//	POST   /api/agent-tokens      {"name", "expires_in_days"?}  → 201 {"token", "secret"}
//	GET    /api/agent-tokens                                     → {"tokens": [...]}
//	DELETE /api/agent-tokens/{id}                                → {"token_id", "revoked": true, "sessions_ended"}

import (
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"io"
	"mime"
	"net/http"
	"strconv"
	"time"

	"github.com/simstech/amp-api/internal/authz"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/repository"
)

// agentTokenBodyMax is POST /api/agent-tokens' body limit (8.4.5: ≤ 4 KiB).
const agentTokenBodyMax = 4 << 10

func (h *RestHandler) registerAgentTokens(mux *deniedMux) {
	mux.HandleFunc("POST /api/agent-tokens", h.agentTokenCreate)
	mux.HandleFunc("GET /api/agent-tokens", h.agentTokenList)
	mux.HandleFunc("DELETE /api/agent-tokens/{id}", h.agentTokenRevoke)
}

// agentTokenJSON is one token as 8.4.5 shows it: times in epoch ms, never
// the secret or its hash.
type agentTokenJSON struct {
	ID           int                     `json:"id"`
	Name         string                  `json:"name"`
	Prefix       string                  `json:"prefix"`
	Scope        string                  `json:"scope"`
	CreatedAtMs  int64                   `json:"created_at_ms"`
	ExpiresAtMs  *int64                  `json:"expires_at_ms"`
	LastUsedAtMs *int64                  `json:"last_used_at_ms"`
	RevokedAtMs  *int64                  `json:"revoked_at_ms"`
	LiveSessions int                     `json:"live_sessions"`
	Harnesses    []agentTokenHarnessJSON `json:"harnesses"`
}

type agentTokenHarnessJSON struct {
	HarnessID        string `json:"harness_id"`
	HarnessFPDisplay string `json:"harness_fp_display"`
	Host             string `json:"host"`
	Label            string `json:"label"`
}

func msOf(t *time.Time) *int64 {
	if t == nil {
		return nil
	}
	ms := t.UnixMilli()
	return &ms
}

func agentTokenOut(t domain.APIToken, live int, harnesses []repository.AgentTokenHarness) agentTokenJSON {
	out := agentTokenJSON{
		ID: t.ID, Name: t.Name, Prefix: t.Prefix, Scope: t.Scope, CreatedAtMs: t.CreatedAt.UnixMilli(),
		ExpiresAtMs: msOf(t.ExpiresAt), LastUsedAtMs: msOf(t.LastUsedAt), RevokedAtMs: msOf(t.RevokedAt),
		LiveSessions: live, Harnesses: []agentTokenHarnessJSON{},
	}
	for _, hr := range harnesses {
		out.Harnesses = append(out.Harnesses, agentTokenHarnessJSON{
			HarnessID: hr.HarnessID, HarnessFPDisplay: fingerprintDisplay(hr.HarnessPub), Host: hr.Host, Label: hr.Label,
		})
	}
	return out
}

// fingerprintDisplay is a public key's people-facing fingerprint (protocol
// section 2): the first 8 bytes of SHA-256 of the raw key, upper-case hex in
// groups of 4 ("29CA-E6B5-00C2-66CB"). Same as relay.FingerprintDisplay,
// which amp-api doesn't link.
func fingerprintDisplay(pubB64u string) string {
	raw, err := base64.RawURLEncoding.DecodeString(pubB64u)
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

func (h *RestHandler) agentTokenCreate(w http.ResponseWriter, r *http.Request) {
	p, ok := h.principal(w, r)
	if !ok {
		return
	}
	if mt, _, err := mime.ParseMediaType(r.Header.Get("Content-Type")); err != nil || mt != "application/json" {
		jsonErr(w, authz.Coded(415, "unsupported_media_type", "send application/json"), 415)
		return
	}
	var body struct {
		Name          string `json:"name"`
		ExpiresInDays *int   `json:"expires_in_days"`
	}
	raw, err := io.ReadAll(io.LimitReader(r.Body, agentTokenBodyMax+1))
	if err != nil || len(raw) > agentTokenBodyMax {
		jsonErr(w, authz.Coded(400, domain.RemoteCodeMalformed, "the body must be at most 4 KiB of JSON"), 400)
		return
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	if err := dec.Decode(&body); err != nil {
		jsonErr(w, authz.Coded(400, domain.RemoteCodeMalformed, "bad JSON: %v", err), 400)
		return
	}
	res, err := h.svc.CreateAgentToken(r.Context(), p, body.Name, body.ExpiresInDays)
	if err != nil {
		fail(w, err, 500)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(http.StatusCreated)
	json.NewEncoder(w).Encode(map[string]any{ //nolint:errcheck
		"token":  agentTokenOut(res.Token, 0, nil),
		"secret": res.Secret,
	})
}

func (h *RestHandler) agentTokenList(w http.ResponseWriter, r *http.Request) {
	p, ok := h.principal(w, r)
	if !ok {
		return
	}
	toks, err := h.svc.ListAgentTokens(r.Context(), p)
	if err != nil {
		fail(w, err, 500)
		return
	}
	out := make([]agentTokenJSON, 0, len(toks))
	for _, t := range toks {
		out = append(out, agentTokenOut(t.APIToken, t.LiveSessions, t.Harnesses))
	}
	jsonOK(w, map[string]any{"tokens": out})
}

func (h *RestHandler) agentTokenRevoke(w http.ResponseWriter, r *http.Request) {
	p, ok := h.principal(w, r)
	if !ok {
		return
	}
	// A malformed id is a token nobody has: the service still checks the
	// caller first, then answers 404 not_found.
	id, _ := strconv.Atoi(r.PathValue("id"))
	ended, err := h.svc.RevokeAgentToken(r.Context(), p, id)
	if err != nil {
		fail(w, err, 500)
		return
	}
	jsonOK(w, map[string]any{"token_id": id, "revoked": true, "sessions_ended": ended})
}

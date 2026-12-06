package api

// Device approval through AMP (remote-control protocol 7.8, 8.5; AMP #6268).
// Thin over service/remote_devices.go, which does every check; errors use the
// 8.1 shape ({"error", "code"}, plus "state", "now_ms" or "max_auth_age_s"
// where 9.1 says so).
//
// The browser's routes, on the REST listener (a person in the web UI; non-GET
// behind RejectCrossSiteWrites):
//
//	GET    /api/remote/harnesses                              → {"harnesses": [...]}
//	POST   /api/remote/device-requests            (≤ 8 KiB)   → 201 {"request_id", "state", "expires_at_ms"}
//	GET    /api/remote/device-requests?state=pending|all      → {"requests": [...]}
//	GET    /api/remote/device-requests/{id}                   → the request
//	POST   /api/remote/device-requests/{id}/approve           → {"request_id", "state"}
//	POST   /api/remote/device-requests/{id}/deny              → {"request_id", "state"}
//	DELETE /api/remote/device-requests/{id}                   → 204
//
// The harness's routes (HarnessV1Handler), on the MCP listener behind the
// /mcp verifier (an MCP OAuth token or an agent token):
//
//	PUT  /harness/v1/harnesses/{harness_id}                   (≤ 8 KiB) → {"harness_id", "first_seen_at_ms", "last_seen_at_ms"}
//	GET  /harness/v1/harnesses/{harness_id}/device-requests             → {"requests": [...]}
//	POST /harness/v1/device-requests/{id}/decision            (≤ 8 KiB) → {"state"}
//	POST /harness/v1/device-requests/{id}/result                        → {"state"}

import (
	"encoding/json"
	"io"
	"net/http"

	"github.com/simstech/amp-api/internal/authz"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/rcsig"
	"github.com/simstech/amp-api/internal/repository"
)

func (h *RestHandler) registerRemoteDevices(mux *deniedMux) {
	mux.HandleFunc("GET /api/remote/harnesses", h.remoteHarnessList)
	mux.HandleFunc("POST /api/remote/device-requests", h.deviceRequestCreate)
	mux.HandleFunc("GET /api/remote/device-requests", h.deviceRequestList)
	mux.HandleFunc("GET /api/remote/device-requests/{id}", h.deviceRequestGet)
	mux.HandleFunc("POST /api/remote/device-requests/{id}/approve", h.deviceRequestDecide(true))
	mux.HandleFunc("POST /api/remote/device-requests/{id}/deny", h.deviceRequestDecide(false))
	mux.HandleFunc("DELETE /api/remote/device-requests/{id}", h.deviceRequestCancel)
}

// readSmallBody reads at most rcsig.MaxBody bytes; more is 413 too_large.
func readSmallBody(w http.ResponseWriter, r *http.Request) ([]byte, bool) {
	raw, err := io.ReadAll(io.LimitReader(r.Body, rcsig.MaxBody+1))
	if err != nil {
		jsonErr(w, authz.Coded(400, domain.RemoteCodeMalformed, "reading the body failed"), 400)
		return nil, false
	}
	if len(raw) > rcsig.MaxBody {
		jsonErr(w, authz.Coded(413, domain.RemoteCodeTooLarge, "the body must be at most 8 KiB"), 413)
		return nil, false
	}
	return raw, true
}

// ---- JSON shapes ----

type harnessJSON struct {
	HarnessID        string           `json:"harness_id"`
	HarnessPub       string           `json:"harness_pub"`
	HarnessFPDisplay string           `json:"harness_fp_display"`
	Host             string           `json:"host"`
	OS               string           `json:"os"`
	Label            string           `json:"label"`
	Mode             string           `json:"mode"`
	FirstSeenAtMs    int64            `json:"first_seen_at_ms"`
	LastSeenAtMs     int64            `json:"last_seen_at_ms"`
	LiveSession      *liveSessionJSON `json:"live_session"`
}

type liveSessionJSON struct {
	SessionID string         `json:"session_id"`
	Project   map[string]any `json:"project"`
	Online    bool           `json:"online"`
}

// requestMembers are the device request's own members the UI shows.
type requestMembers struct {
	DevicePub  string `json:"device_pub"`
	DeviceName string `json:"device_name"`
}

func members(d repository.DeviceRequest) requestMembers {
	var m requestMembers
	_ = json.Unmarshal(d.Request, &m)
	return m
}

// deviceRequestOut is one request as the browser sees it (8.5.2); detail adds
// decided_via, decided_at_ms and result_code (the single GET, and state=all).
func deviceRequestOut(d repository.DeviceRequest, detail bool) map[string]any {
	m := members(d)
	var project any
	if d.ProjectID != nil {
		name := ""
		if d.ProjectName != nil {
			name = *d.ProjectName
		}
		project = map[string]any{"id": *d.ProjectID, "name": name}
	}
	out := map[string]any{
		"request_id": d.RequestID, "state": d.State,
		"harness":    map[string]any{"harness_id": d.HarnessID, "host": d.HarnessHost, "label": d.HarnessLabel},
		"session_id": d.SessionID, "project": project,
		"device_id": d.DeviceID, "device_fp_display": rcsig.FingerprintDisplay(m.DevicePub), "device_name": m.DeviceName,
		"user_agent": d.UserAgent, "created_at_ms": d.CreatedAt.UnixMilli(), "expires_at_ms": d.ExpiresAt.UnixMilli(),
	}
	if detail {
		out["decided_via"] = d.DecidedVia
		out["decided_at_ms"] = msOf(d.DecidedAt)
		out["result_code"] = d.ResultCode
	}
	return out
}

// harnessRequestOut is one request as the harness reads it (8.5.3): the
// signed request as received, to run 7.8.5 on.
func harnessRequestOut(d repository.DeviceRequest) map[string]any {
	return map[string]any{
		"request_id": d.RequestID, "state": d.State, "user_id": d.UserID, "user_email": d.UserEmail,
		"request": json.RawMessage(d.Request), "sig": d.Sig, "user_agent": d.UserAgent,
		"created_at_ms": d.CreatedAt.UnixMilli(), "expires_at_ms": d.ExpiresAt.UnixMilli(),
		"decided_via": d.DecidedVia, "decided_at_ms": msOf(d.DecidedAt),
	}
}

// ---- the browser's routes ----

func (h *RestHandler) remoteHarnessList(w http.ResponseWriter, r *http.Request) {
	p, ok := h.principal(w, r)
	if !ok {
		return
	}
	hs, err := h.svc.ListRemoteHarnesses(r.Context(), p)
	if err != nil {
		fail(w, err, 500)
		return
	}
	out := make([]harnessJSON, 0, len(hs))
	for _, v := range hs {
		j := harnessJSON{HarnessID: v.HarnessID, HarnessPub: v.HarnessPub, HarnessFPDisplay: rcsig.FingerprintDisplay(v.HarnessPub),
			Host: v.Host, OS: v.OS, Label: v.Label, Mode: v.Mode,
			FirstSeenAtMs: v.FirstSeenAt.UnixMilli(), LastSeenAtMs: v.LastSeenAt.UnixMilli()}
		if v.Live != nil {
			j.LiveSession = &liveSessionJSON{SessionID: v.Live.SessionID, Online: v.Live.Online,
				Project: map[string]any{"id": v.Live.ProjectID, "name": v.Live.ProjectName}}
		}
		out = append(out, j)
	}
	jsonOK(w, map[string]any{"harnesses": out})
}

func (h *RestHandler) deviceRequestCreate(w http.ResponseWriter, r *http.Request) {
	p, ok := h.principal(w, r)
	if !ok {
		return
	}
	raw, ok := readSmallBody(w, r)
	if !ok {
		return
	}
	d, err := h.svc.CreateDeviceRequest(r.Context(), p, raw, r.UserAgent())
	if err != nil {
		fail(w, err, 500)
		return
	}
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusCreated)
	json.NewEncoder(w).Encode(map[string]any{ //nolint:errcheck
		"request_id": d.RequestID, "state": d.State, "expires_at_ms": d.ExpiresAt.UnixMilli(),
	})
}

func (h *RestHandler) deviceRequestList(w http.ResponseWriter, r *http.Request) {
	p, ok := h.principal(w, r)
	if !ok {
		return
	}
	all := false
	switch r.URL.Query().Get("state") {
	case "", repository.DeviceRequestPending:
	case "all":
		all = true
	default:
		jsonErr(w, authz.Coded(400, domain.RemoteCodeMalformed, `state must be "pending" or "all"`), 400)
		return
	}
	list, err := h.svc.ListDeviceRequests(r.Context(), p, all)
	if err != nil {
		fail(w, err, 500)
		return
	}
	out := make([]map[string]any, 0, len(list))
	for _, d := range list {
		out = append(out, deviceRequestOut(d, all))
	}
	jsonOK(w, map[string]any{"requests": out})
}

func (h *RestHandler) deviceRequestGet(w http.ResponseWriter, r *http.Request) {
	p, ok := h.principal(w, r)
	if !ok {
		return
	}
	d, err := h.svc.GetDeviceRequest(r.Context(), p, r.PathValue("id"))
	if err != nil {
		fail(w, err, 500)
		return
	}
	jsonOK(w, deviceRequestOut(*d, true))
}

func (h *RestHandler) deviceRequestDecide(approve bool) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		p, ok := h.principal(w, r)
		if !ok {
			return
		}
		d, err := h.svc.DecideDeviceRequestUI(r.Context(), p, r.PathValue("id"), approve)
		if err != nil {
			fail(w, err, 500)
			return
		}
		jsonOK(w, map[string]any{"request_id": d.RequestID, "state": d.State})
	}
}

func (h *RestHandler) deviceRequestCancel(w http.ResponseWriter, r *http.Request) {
	p, ok := h.principal(w, r)
	if !ok {
		return
	}
	if err := h.svc.CancelDeviceRequest(r.Context(), p, r.PathValue("id")); err != nil {
		fail(w, err, 500)
		return
	}
	w.WriteHeader(http.StatusNoContent)
}

// ---- the harness's routes (/harness/v1/, 8.5.3) ----

// HarnessV1Prefix is where the harness's amp-api routes live, on the MCP
// listener (Envoy routes /harness/ there, #6313).
const HarnessV1Prefix = "/harness/v1/"

// HarnessV1Handler serves /harness/v1/ for the MCP listener, which mounts it
// behind the same verifier as /mcp (MCP OAuth tokens and agent tokens). With
// remote control or auth off every route is 404.
func (h *RestHandler) HarnessV1Handler() http.Handler {
	m := http.NewServeMux()
	m.HandleFunc("PUT /harness/v1/harnesses/{harness_id}", h.harnessPublish)
	m.HandleFunc("GET /harness/v1/harnesses/{harness_id}/device-requests", h.harnessRequests)
	m.HandleFunc("POST /harness/v1/device-requests/{id}/decision", h.harnessDecision)
	m.HandleFunc("POST /harness/v1/device-requests/{id}/result", h.harnessResult)
	m.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		jsonErr(w, authz.Coded(404, domain.RemoteCodeNotFound, "not found"), 404)
	})
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Cache-Control", "no-store")
		m.ServeHTTP(w, r)
	})
}

// harnessCaller is the caller of a /harness/v1/ route; with auth off (the
// local-dev identity) the routes don't exist.
func (h *RestHandler) harnessCaller(w http.ResponseWriter, r *http.Request) (authz.Principal, bool) {
	p, ok := h.principal(w, r)
	if !ok {
		return p, false
	}
	if p.LocalDev() || !p.HasUser() {
		jsonErr(w, authz.Coded(404, domain.RemoteCodeNotFound, "not found"), 404)
		return p, false
	}
	return p, true
}

func (h *RestHandler) harnessPublish(w http.ResponseWriter, r *http.Request) {
	p, ok := h.harnessCaller(w, r)
	if !ok {
		return
	}
	raw, ok := readSmallBody(w, r)
	if !ok {
		return
	}
	hr, err := h.svc.PublishRemoteHarness(r.Context(), p, r.PathValue("harness_id"), raw)
	if err != nil {
		fail(w, err, 500)
		return
	}
	jsonOK(w, map[string]any{"harness_id": hr.HarnessID, "first_seen_at_ms": hr.FirstSeenAt.UnixMilli(),
		"last_seen_at_ms": hr.LastSeenAt.UnixMilli()})
}

func (h *RestHandler) harnessRequests(w http.ResponseWriter, r *http.Request) {
	p, ok := h.harnessCaller(w, r)
	if !ok {
		return
	}
	list, err := h.svc.HarnessDeviceRequests(r.Context(), p, r.PathValue("harness_id"))
	if err != nil {
		fail(w, err, 500)
		return
	}
	out := make([]map[string]any, 0, len(list))
	for _, d := range list {
		out = append(out, harnessRequestOut(d))
	}
	jsonOK(w, map[string]any{"requests": out})
}

func (h *RestHandler) harnessDecision(w http.ResponseWriter, r *http.Request) {
	p, ok := h.harnessCaller(w, r)
	if !ok {
		return
	}
	raw, ok := readSmallBody(w, r)
	if !ok {
		return
	}
	d, err := h.svc.HarnessDecideDeviceRequest(r.Context(), p, r.PathValue("id"), raw)
	if err != nil {
		fail(w, err, 500)
		return
	}
	jsonOK(w, map[string]any{"state": d.State})
}

func (h *RestHandler) harnessResult(w http.ResponseWriter, r *http.Request) {
	p, ok := h.harnessCaller(w, r)
	if !ok {
		return
	}
	raw, ok := readSmallBody(w, r)
	if !ok {
		return
	}
	var body struct {
		Result        string  `json:"result"`
		Code          *string `json:"code"`
		PinnedUntilMs *int64  `json:"pinned_until_ms"`
	}
	if err := json.Unmarshal(raw, &body); err != nil {
		jsonErr(w, authz.Coded(400, domain.RemoteCodeMalformed, "bad JSON: %v", err), 400)
		return
	}
	d, err := h.svc.HarnessDeviceRequestResult(r.Context(), p, r.PathValue("id"), body.Result, body.Code)
	if err != nil {
		fail(w, err, 500)
		return
	}
	jsonOK(w, map[string]any{"state": d.State})
}

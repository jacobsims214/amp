package service

import (
	"context"
	"errors"
	"fmt"
	"net/netip"
	"regexp"
	"strings"
	"time"

	"github.com/simstech/amp-api/internal/auth"
	"github.com/simstech/amp-api/internal/authz"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/repository"
	"github.com/simstech/amp-api/internal/reqctx"
)

// Audit log v2 capture (KB decisions/audit-log-v2.md, ticket #2427): every
// row records who acted (actor type, auth method, token or session id),
// from where (trusted client IP, user agent, client, request and trace id)
// and with what result (outcome, reason).

// maxAuditReason bounds AuditEntry.Reason.
const maxAuditReason = 500

// Why a row has no source_ip (details.ip_reason).
const (
	ipReasonSystem    = "system job: no client request"
	ipReasonNoRequest = "in-process call: no client request reached a listener"
)

// fillAuditContext sets e's v2 fields from the principal and the request
// that reached the listener, leaving any field the caller already set.
func fillAuditContext(ctx context.Context, p authz.Principal, e *domain.AuditEntry) {
	e.SchemaVersion = domain.AuditSchemaVersion
	req := p.Req
	if req == nil {
		req, _ = reqctx.FromContext(ctx)
	}
	if e.ActorType == "" {
		e.ActorType = auditActorType(p, req)
	}
	if e.AuthMethod == "" {
		e.AuthMethod = p.AuthMethod
		if e.AuthMethod == "" {
			e.AuthMethod = "none"
		}
	}
	if e.TokenID == nil && p.TokenID != 0 {
		id := p.TokenID
		e.TokenID = &id
	}
	if e.SessionID == "" {
		e.SessionID = p.SessionID
	}
	if e.OnBehalfOfUserID == nil && p.Agent && p.ManagedBy != nil {
		id := *p.ManagedBy
		e.OnBehalfOfUserID = &id
	}
	if e.Outcome == "" {
		e.Outcome = domain.AuditOutcomeSuccess
	}
	e.Reason = reqctx.Clip(e.Reason, maxAuditReason)
	e.Before, e.After = redact(e.Before), redact(e.After)

	if req != nil {
		if e.SourceIP == "" && req.SourceIP.IsValid() {
			e.SourceIP = req.SourceIP.String()
		}
		if e.UserAgent == "" {
			e.UserAgent = req.UserAgent
		}
		if e.RequestID == "" {
			e.RequestID = req.RequestID
		}
		if e.TraceID == "" {
			e.TraceID = req.TraceID
		}
	}
	if e.Client == "" {
		e.Client = auditClient(e.ActorType, e.AuthMethod, req)
	}

	// Say why there's no address, and keep the raw forwarding chain so the
	// resolution can be checked later.
	setDetail := func(k string, v any) {
		if e.Details == nil {
			e.Details = map[string]any{}
		}
		if _, set := e.Details[k]; !set {
			e.Details[k] = v
		}
	}
	switch {
	case e.SourceIP != "":
	case req != nil && req.IPReason != "":
		setDetail("ip_reason", req.IPReason)
	case e.ActorType == domain.AuditActorSystem:
		setDetail("ip_reason", ipReasonSystem)
	default:
		setDetail("ip_reason", ipReasonNoRequest)
	}
	if req != nil && req.XFF != "" {
		setDetail("xff", req.XFF)
	}
}

// auditActorType classifies who acted: an agent account, a person (or the
// local-dev user), nobody authenticated on a request (anonymous), or AMP
// itself (a background job, no request).
func auditActorType(p authz.Principal, req *reqctx.Info) string {
	switch {
	case p.Agent:
		return domain.AuditActorAgent
	case p.UserID != 0, p.AuthMethod == auth.AuthLocalDev:
		return domain.AuditActorHuman
	case req != nil:
		return domain.AuditActorAnonymous
	}
	return domain.AuditActorSystem
}

// auditClient names the surface a change came through, from the listener,
// how the caller authenticated and (for the harness) its user agent, which
// is client-asserted.
func auditClient(actorType, authMethod string, req *reqctx.Info) string {
	if req == nil {
		if actorType == domain.AuditActorSystem {
			return domain.AuditClientSystem
		}
		return ""
	}
	switch req.Listener {
	case reqctx.ListenerMCP:
		if strings.Contains(strings.ToLower(req.UserAgent), "amp-harness") {
			return domain.AuditClientHarness
		}
		return domain.AuditClientMCP
	case reqctx.ListenerRelay:
		return domain.AuditClientRelay
	case reqctx.ListenerMCPOAuth:
		return domain.AuditClientMCP
	case reqctx.ListenerREST, reqctx.ListenerAuthAdmin:
		switch authMethod {
		case auth.AuthDexSession, auth.AuthLocalDev:
			return domain.AuditClientWeb
		}
		return domain.AuditClientAPI
	}
	return ""
}

// ---- Refusals ----

// deniedWindow is how long auditDenied writes one row per (actor, action,
// target); repeats inside it are counted, not written.
const deniedWindow = 10 * time.Minute

// auditDenied records a refused action. action is the action that was
// attempted ("plan.approve"); the row's action is it with ".denied"
// appended, so a consumer that ignores outcome never reads a refusal as the
// change itself. e carries the target and any details; reason is the
// refusal (err's message, clipped, never secrets). One row per actor,
// action and target is written per 10 minutes: the next one written carries
// how many were skipped in details.suppressed. An anonymous caller is keyed
// by its address block (/64 for IPv6), and anonymous refusals share a
// global cap per action per minute whose excess is written as one summary
// row (DeniedLimiter; #2440).
func (s *Service) auditDenied(ctx context.Context, p authz.Principal, action string, e domain.AuditEntry, err error) {
	// The listener's generic access.denied hook skips a request whose
	// refusal is recorded here (even when the row below is rate-limited).
	req := p.Req
	if req == nil {
		req, _ = reqctx.FromContext(ctx)
	}
	req.MarkDeniedAudited()
	e.Action = deniedAction(action)
	e.Outcome = domain.AuditOutcomeDenied
	if e.Reason == "" && err != nil {
		var ae *authz.Error
		if errors.As(err, &ae) {
			e.Reason = ae.Msg
		} else {
			e.Reason = err.Error()
		}
	}
	anonymous := p.UserID == 0
	block := ""
	if anonymous && req != nil {
		block = anonymousBlock(req.SourceIP)
	}
	key := fmt.Sprintf("%d|%s|%s|%s|%s:%s", p.UserID, p.Email, block, e.Action, e.TargetType, e.TargetID)
	lim, now := s.deniedLimiter(), time.Now()
	write, suppressed := lim.allow(key, now)
	if !write {
		return
	}
	if anonymous && !lim.allowGlobal(e.Action, now, func(n int, start, end time.Time) {
		// No request context: the row stands for many callers, so it
		// carries none of this request's address or ids.
		s.auditDeniedSummary(context.Background(), e.Action, n, start, end)
	}) {
		return
	}
	if suppressed > 0 {
		if e.Details == nil {
			e.Details = map[string]any{}
		}
		e.Details["suppressed"] = suppressed
	}
	s.audit(ctx, p, e)
}

// auditDeniedSummary writes the row standing in for the n anonymous
// refusals of action that the global cap suppressed between start and end.
func (s *Service) auditDeniedSummary(ctx context.Context, action string, n int, start, end time.Time) {
	if n <= 0 {
		return
	}
	s.audit(ctx, authz.Principal{}, domain.AuditEntry{Action: action, Outcome: domain.AuditOutcomeDenied,
		ActorType: domain.AuditActorAnonymous, TargetType: "audit", TargetID: "suppressed",
		Summary: fmt.Sprintf("%d more %s suppressed (over %d a minute from anonymous callers)", n, action, s.deniedLimiter().globalCap),
		Reason:  "rate limit: anonymous refusals over the per-minute cap are counted, not written one by one",
		Details: map[string]any{"suppressed": n, "aggregate": true, "window_start": start.UTC().Format(time.RFC3339),
			"window_end": end.UTC().Format(time.RFC3339), "ip_reason": "aggregate of many callers"}})
}

// deniedAllow is DeniedLimiter.allow on the shared limiter.
func deniedAllow(key string, now time.Time) (write bool, suppressed int) {
	return defaultDenied.allow(key, now)
}

// deniedAction is the action name a refusal is recorded under.
func deniedAction(action string) string {
	if strings.HasSuffix(action, ".denied") || strings.HasSuffix(action, ".fail") || strings.HasSuffix(action, ".refused") {
		return action
	}
	return action + ".denied"
}

// ---- Redaction ----

var secretKey = regexp.MustCompile(`(?i)secret|token|password|passwd|key|authorization|auth_?header|cookie|credential`)

// redactedValue replaces anything redact hides.
const redactedValue = "[redacted]"

// redact returns a copy of m safe to store in before/after: values under
// keys that look secret are replaced, and http(s) URLs keep only scheme and
// host (redactURL). Nested maps and lists
// are walked. nil stays nil.
func redact(m map[string]any) map[string]any {
	if m == nil {
		return nil
	}
	out := make(map[string]any, len(m))
	for k, v := range m {
		if secretKey.MatchString(k) {
			out[k] = redactedValue
			continue
		}
		out[k] = redactValue(v)
	}
	return out
}

func redactValue(v any) any {
	switch t := v.(type) {
	case map[string]any:
		return redact(t)
	case []any:
		cp := make([]any, len(t))
		for i, x := range t {
			cp[i] = redactValue(x)
		}
		return cp
	case string:
		// The same rule as webhook descriptions: keep scheme and host only,
		// since a webhook URL's path or query is often itself a credential.
		if strings.HasPrefix(t, "http://") || strings.HasPrefix(t, "https://") {
			return redactURL(t)
		}
		return t
	}
	return v
}

// ---- amp-relay's entries (#2433) ----

// relayAuditDetails is e's details without the members fillAuditContext adds
// (ip_reason, xff): relay_record_audit accepts only its fixed detail list,
// and the request context travels separately (relayAuditContext).
func relayAuditDetails(d map[string]any) map[string]any {
	if d == nil {
		return nil
	}
	out := make(map[string]any, len(d))
	for k, v := range d {
		if k == "ip_reason" || k == "xff" {
			continue
		}
		out[k] = v
	}
	return out
}

var hexSessionID = regexp.MustCompile(`^[0-9a-f]{1,64}$`)

// relayAuditContext is the request context of an entry amp-relay records,
// in the shape relay_record_audit validates (migration 036): members it
// would refuse are left out rather than failing the entry.
func relayAuditContext(e domain.AuditEntry) *repository.RelayAuditContext {
	rc := &repository.RelayAuditContext{
		UserAgent: reqctx.Clip(e.UserAgent, reqctx.MaxUserAgent),
	}
	if ip, err := netip.ParseAddr(e.SourceIP); err == nil {
		rc.IP = ip.Unmap().String()
	}
	if reqctx.ValidRequestID(e.RequestID) {
		rc.RequestID = e.RequestID
	}
	if e.ActorUserID != nil {
		switch e.AuthMethod {
		case auth.AuthDexSession, auth.AuthOAuthMCP, auth.AuthAgentToken:
			rc.AuthMethod = e.AuthMethod
		}
		if hexSessionID.MatchString(e.SessionID) {
			rc.SessionID = e.SessionID
		}
	}
	return rc
}

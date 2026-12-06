package service

// Agent tokens (remote-control protocol 8.4, AMP #6261): a person's own
// revocable harness credential, `aat_` + b64u(32 random bytes), made in the
// web UI (Settings → Remote control → Agent tokens) and passed to a container
// as AMP_AGENT_TOKEN. Storage is repository/agent_tokens.go (#6257).
//
// Only a person in the web UI makes, lists and revokes their own: never an
// agent account, an API token, another agent token or the auth-off identity
// (8.4.1). Revoking ends the token's live remote sessions with reason
// token_revoked and tells the holding relay replica (8.4.4).

import (
	"context"
	"crypto/rand"
	"encoding/base64"
	"errors"
	"log/slog"
	"strings"
	"time"
	"unicode/utf8"

	"github.com/simstech/amp-api/internal/auth"
	"github.com/simstech/amp-api/internal/authz"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/repository"
)

const (
	// AgentTokenPrefix starts every agent token; an API token starts amp_.
	AgentTokenPrefix = "aat_"
	// AgentTokenNameMax is the longest name, in characters after trimming.
	AgentTokenNameMax = 100
)

// Agent token audit actions (protocol 12.4): create fails closed, revoke is
// best effort.
const (
	AuditAgentTokenCreate = "agent_token.create"
	AuditAgentTokenRevoke = "agent_token.revoke"
)

// NewAgentToken returns a fresh agent token, its SHA-256 (hex, as stored and
// as relay_agent_token_principal is called) and its display prefix (aat_ + 6).
func NewAgentToken() (token, hash, prefix string, err error) {
	b := make([]byte, 32)
	if _, err := rand.Read(b); err != nil {
		return "", "", "", err
	}
	token = AgentTokenPrefix + base64.RawURLEncoding.EncodeToString(b)
	return token, auth.HashAPIToken(token), token[:len(AgentTokenPrefix)+6], nil
}

// NewAgentTokenResult is a created token with its secret, shown once.
type NewAgentTokenResult struct {
	Token  domain.APIToken
	Secret string
}

// requireAgentTokenOwner refuses every caller but a person in the web UI
// acting for themselves (8.4.1, 8.4.5).
func (s *Service) requireAgentTokenOwner(ctx context.Context, p authz.Principal) error {
	switch {
	case p.LocalDev() || !p.HasUser():
		return authz.Coded(403, domain.RemoteCodeNotUIChannel,
			"agent tokens need a signed-in person; this AMP server runs with auth off")
	case p.Agent:
		return authz.Coded(403, domain.RemoteCodeAgentNotAllowed, "agent accounts can't have agent tokens")
	case p.SubmitOnly():
		return p.RequireUnscoped("manage agent tokens")
	case !p.InUI():
		return authz.Coded(403, domain.RemoteCodeNotUIChannel,
			"agent tokens are managed by a person in the AMP web UI (Settings → Remote control), not with a token or over MCP")
	}
	u, err := s.Repo.GetUserByID(ctx, p.UserID)
	if err != nil {
		return err
	}
	if u.Kind != domain.UserKindHuman {
		// A requester (customer) account: relay_agent_token_principal would
		// never accept its token, so don't mint one.
		return authz.Coded(403, domain.RemoteCodeAgentNotAllowed, "only a person's own AMP account can have agent tokens")
	}
	if u.DisabledAt != nil {
		return authz.Forbidden("this account is deactivated")
	}
	return nil
}

// CreateAgentToken makes an agent token for p (8.4.5 POST /api/agent-tokens).
// expiresInDays is 0..365 (0 never expires; nil means the default, 90).
// agent_token.create fails closed: if its audit entry can't be written the
// token is deleted again and the call is 503 audit_unavailable.
func (s *Service) CreateAgentToken(ctx context.Context, p authz.Principal, name string, expiresInDays *int) (*NewAgentTokenResult, error) {
	if err := s.requireAgentTokenOwner(ctx, p); err != nil {
		return nil, err
	}
	name = strings.TrimSpace(name)
	if name == "" || utf8.RuneCountInString(name) > AgentTokenNameMax {
		return nil, authz.Coded(400, domain.RemoteCodeMalformed,
			"name is required, 1..%d characters (say where the token will run)", AgentTokenNameMax)
	}
	days := repository.AgentTokenDefaultDays
	if expiresInDays != nil {
		days = *expiresInDays
	}
	if days < 0 || days > repository.AgentTokenMaxDays {
		return nil, authz.Coded(400, domain.RemoteCodeMalformed,
			"expires_in_days must be 0 (never) to %d", repository.AgentTokenMaxDays)
	}
	secret, hash, prefix, err := NewAgentToken()
	if err != nil {
		return nil, err
	}
	expires := repository.AgentTokenExpiry(time.Now(), days)
	tok, err := s.Repo.CreateAgentToken(ctx, p.UserID, name, hash, prefix, expires)
	if errors.Is(err, repository.ErrAgentTokenLimit) {
		return nil, authz.Coded(409, domain.RemoteCodeTokenLimit,
			"you already have %d live agent tokens; revoke one first", repository.AgentTokenLiveLimit)
	}
	if err != nil {
		return nil, err
	}
	var expiresAt any
	if tok.ExpiresAt != nil {
		expiresAt = tok.ExpiresAt.UTC().Format(time.RFC3339)
	}
	if err := s.writeAudit(ctx, p, domain.AuditEntry{
		Action: AuditAgentTokenCreate, TargetType: "user", TargetID: idStr(p.UserID),
		Summary: "created agent token " + prefix + "… (" + name + ")",
		Details: map[string]any{"token_id": tok.ID, "name": name, "expires_at": expiresAt},
	}); err != nil {
		if derr := s.Repo.DeleteAgentToken(context.WithoutCancel(ctx), p.UserID, tok.ID); derr != nil {
			slog.Error("removing an agent token whose audit failed", "token_id", tok.ID, "err", derr)
		}
		return nil, errAuditUnavailable(AuditAgentTokenCreate)
	}
	return &NewAgentTokenResult{Token: *tok, Secret: secret}, nil
}

// ListAgentTokens is p's agent tokens (8.4.5 GET /api/agent-tokens): live
// ones newest first, then those revoked or expired in the last 30 days.
func (s *Service) ListAgentTokens(ctx context.Context, p authz.Principal) ([]repository.AgentToken, error) {
	if err := s.requireAgentTokenOwner(ctx, p); err != nil {
		return nil, err
	}
	return s.Repo.ListAgentTokens(ctx, p.UserID)
}

// RevokeAgentToken revokes p's agent token id (8.4.5 DELETE
// /api/agent-tokens/:id) and ends its live remote sessions (token_revoked,
// 8.4.4): the rows end in Postgres now, and OnRemoteEnded tells each holding
// relay replica (POST /internal/relay/ctl/end); a replica that misses the
// call finds the ended row in its own 5 s sweep. Revoking a revoked token is
// not an error: it ends whatever is still live (normally nothing). A token
// that isn't p's agent token is 404 not_found.
func (s *Service) RevokeAgentToken(ctx context.Context, p authz.Principal, id int) (sessionsEnded int, err error) {
	if err := s.requireAgentTokenOwner(ctx, p); err != nil {
		return 0, err
	}
	tok, err := s.Repo.GetAgentToken(ctx, p.UserID, id)
	if errors.Is(err, repository.ErrNotFound) {
		return 0, authz.Coded(404, domain.RemoteCodeNotFound, "agent token %d not found", id)
	}
	if err != nil {
		return 0, err
	}
	newly, err := s.Repo.RevokeAgentToken(ctx, p.UserID, id)
	if errors.Is(err, repository.ErrNotFound) {
		return 0, authz.Coded(404, domain.RemoteCodeNotFound, "agent token %d not found", id)
	}
	if err != nil {
		return 0, err
	}
	ended, err := s.endAgentTokenSessions(ctx, p, id)
	if err != nil {
		return 0, err
	}
	if newly {
		s.audit(ctx, p, domain.AuditEntry{
			Action: AuditAgentTokenRevoke, TargetType: "user", TargetID: idStr(p.UserID),
			Summary: "revoked agent token " + tok.Prefix + "… (" + tok.Name + ")",
			Details: map[string]any{"token_id": id, "sessions_ended": len(ended)},
		})
	}
	return len(ended), nil
}

// endAgentTokenSessions ends agent token tokenID's live remote sessions with
// reason token_revoked, audits each as remote.disable and tells the relay.
func (s *Service) endAgentTokenSessions(ctx context.Context, p authz.Principal, tokenID int) ([]domain.RemoteSession, error) {
	ended, err := s.Repo.EndAgentTokenRemoteSessions(ctx, tokenID, domain.RemoteEndTokenRevoked)
	if err != nil {
		return nil, err
	}
	s.remoteEnded(ctx, p, ended, domain.AuditRemoteDisable)
	return ended, nil
}

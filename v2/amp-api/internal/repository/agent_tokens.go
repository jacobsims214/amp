package repository

// Agent tokens (remote-control protocol 8.4, AMP #6257): a person's
// revocable harness credential, `aat_` + 32 random bytes. It is an api_tokens
// row with scope 'agent' (migration 066): only its SHA-256 is stored, the
// secret is shown once at creation, and expiry, last_used_at and revoked_at
// work as for every API token.
//
// Every function here is scoped to the owner: a token that isn't the
// caller's agent token is ErrNotFound, the same as one that doesn't exist
// (8.4.5's deliberate 404).

import (
	"context"
	"errors"
	"fmt"
	"time"

	"github.com/jackc/pgx/v5"
	"github.com/simstech/amp-api/internal/domain"
)

const (
	// AgentTokenLiveLimit is how many live (unrevoked, unexpired) agent
	// tokens one person may hold (8.4.1).
	AgentTokenLiveLimit = 20
	// AgentTokenDefaultDays is the lifetime when the request names none
	// (8.4.1); AgentTokenMaxDays the longest a request may ask for. 0 days
	// means the token never expires.
	AgentTokenDefaultDays = 90
	AgentTokenMaxDays     = 365
)

// ErrAgentTokenLimit is CreateAgentToken's answer when the person already
// holds AgentTokenLiveLimit live agent tokens (409 token_limit).
var ErrAgentTokenLimit = errors.New("agent token limit reached")

// AgentTokenExpiry returns the expiry for a token created at now that lives
// days days: nil for 0 (never). days must already be within 0..365.
func AgentTokenExpiry(now time.Time, days int) *time.Time {
	if days == 0 {
		return nil
	}
	t := now.Add(time.Duration(days) * 24 * time.Hour)
	return &t
}

// AgentTokenHarness is a harness record last published with a token (8.4.5
// `harnesses`), so the owner can tell which container uses which token.
type AgentTokenHarness struct {
	HarnessID  string
	HarnessPub string
	Host       string
	Label      string
}

// AgentToken is one row of the owner's agent token list (8.4.5).
type AgentToken struct {
	domain.APIToken
	// LiveSessions counts the remote sessions started or refreshed with this
	// token that are still live.
	LiveSessions int
	Harnesses    []AgentTokenHarness
}

// Live reports whether the token can still be used at now.
func (t AgentToken) Live(now time.Time) bool {
	return t.RevokedAt == nil && (t.ExpiresAt == nil || t.ExpiresAt.After(now))
}

// CreateAgentToken stores an agent token's hash for userID, who is both its
// owner and its creator (only a person mints their own, 8.4.1). expiresAt is
// nil for a token that never expires (see AgentTokenExpiry). It refuses with
// ErrAgentTokenLimit when the person already holds AgentTokenLiveLimit live
// agent tokens; the count and the insert run under a lock on the user's row,
// so two concurrent creates can't both take the last slot.
func (r *Repo) CreateAgentToken(ctx context.Context, userID int, name, hash, prefix string, expiresAt *time.Time) (*domain.APIToken, error) {
	tx, err := r.db.Begin(ctx)
	if err != nil {
		return nil, err
	}
	defer tx.Rollback(ctx) //nolint:errcheck

	var id int
	if err := tx.QueryRow(ctx, `SELECT id FROM users WHERE id = $1 FOR UPDATE`, userID).Scan(&id); err != nil {
		if errors.Is(err, pgx.ErrNoRows) {
			return nil, fmt.Errorf("user %d: %w", userID, ErrNotFound)
		}
		return nil, err
	}
	var live int
	if err := tx.QueryRow(ctx, `SELECT count(*) FROM api_tokens
		WHERE user_id = $1 AND scope = 'agent' AND revoked_at IS NULL
		  AND (expires_at IS NULL OR expires_at > NOW())`, userID).Scan(&live); err != nil {
		return nil, err
	}
	if live >= AgentTokenLiveLimit {
		return nil, ErrAgentTokenLimit
	}
	t := &domain.APIToken{}
	if err := scanToken(tx.QueryRow(ctx,
		`INSERT INTO api_tokens (user_id, name, token_hash, prefix, scope, scope_team_id, created_by, expires_at)
		 VALUES ($1, $2, $3, $4, 'agent', NULL, $1, $5)
		 RETURNING `+tokenCols,
		userID, name, hash, prefix, expiresAt), t); err != nil {
		return nil, err
	}
	return t, tx.Commit(ctx)
}

// ListAgentTokens returns userID's agent tokens: the live ones first, newest
// first, then those revoked or expired in the last 30 days (8.4.5), newest first.
// Each carries its live session count and the harnesses last published with
// it.
func (r *Repo) ListAgentTokens(ctx context.Context, userID int) ([]AgentToken, error) {
	rows, err := r.db.Query(ctx, `
		SELECT `+prefixed("t", tokenCols)+`,
		       (SELECT count(*) FROM remote_sessions s
		         WHERE s.agent_token_id = t.id AND s.state = 'active')
		  FROM api_tokens t
		 WHERE t.user_id = $1 AND t.scope = 'agent'
		   AND (   (t.revoked_at IS NULL AND (t.expires_at IS NULL OR t.expires_at > NOW()))
		        OR COALESCE(t.revoked_at, t.expires_at) > NOW() - interval '30 days')
		 ORDER BY (t.revoked_at IS NULL AND (t.expires_at IS NULL OR t.expires_at > NOW())) DESC,
		          t.created_at DESC, t.id DESC`, userID)
	if err != nil {
		return nil, err
	}
	out, err := collect(rows, func(row rowScanner, a *AgentToken) error {
		t := &a.APIToken
		return row.Scan(&t.ID, &t.UserID, &t.Name, &t.Prefix, &t.Scope, &t.ScopeTeamID, &t.CreatedBy, &t.CreatedAt,
			&t.ExpiresAt, &t.LastUsedAt, &t.RevokedAt, &a.LiveSessions)
	})
	if err != nil || len(out) == 0 {
		return out, err
	}
	ids := make([]int, len(out))
	byID := make(map[int]int, len(out))
	for i := range out {
		ids[i] = out[i].ID
		byID[out[i].ID] = i
		out[i].Harnesses = []AgentTokenHarness{}
	}
	hrows, err := r.db.Query(ctx, `SELECT agent_token_id, harness_id, harness_pub, host, label
		FROM remote_harnesses WHERE user_id = $1 AND agent_token_id = ANY($2)
		ORDER BY last_seen_at DESC, harness_id`, userID, ids)
	if err != nil {
		return nil, err
	}
	defer hrows.Close()
	for hrows.Next() {
		var tokenID int
		var h AgentTokenHarness
		if err := hrows.Scan(&tokenID, &h.HarnessID, &h.HarnessPub, &h.Host, &h.Label); err != nil {
			return nil, err
		}
		i := byID[tokenID]
		out[i].Harnesses = append(out[i].Harnesses, h)
	}
	return out, hrows.Err()
}

// GetAgentToken returns userID's agent token id, revoked or expired ones
// included. Any other token (another person's, or one of userID's own
// non-agent tokens) is ErrNotFound.
func (r *Repo) GetAgentToken(ctx context.Context, userID, id int) (*domain.APIToken, error) {
	t := &domain.APIToken{}
	err := scanToken(r.db.QueryRow(ctx, `SELECT `+tokenCols+` FROM api_tokens
		WHERE id = $1 AND user_id = $2 AND scope = 'agent'`, id, userID), t)
	if errors.Is(err, pgx.ErrNoRows) {
		return nil, fmt.Errorf("agent token %d: %w", id, ErrNotFound)
	}
	return t, err
}

// RevokeAgentToken revokes userID's agent token id. revoked is true when
// this call revoked it, false when it was revoked already (the endpoint's
// `sessions_ended: 0` case). Any other token is ErrNotFound. Ending the
// token's live sessions is EndAgentTokenRemoteSessions, which the caller
// runs whether or not this call was the one that revoked it.
func (r *Repo) RevokeAgentToken(ctx context.Context, userID, id int) (revoked bool, err error) {
	var newly bool
	err = r.db.QueryRow(ctx, `
		WITH target AS (
			SELECT id, revoked_at IS NULL AS live FROM api_tokens
			 WHERE id = $1 AND user_id = $2 AND scope = 'agent'
			 FOR UPDATE
		), upd AS (
			UPDATE api_tokens a SET revoked_at = NOW()
			  FROM target WHERE a.id = target.id AND target.live
		)
		SELECT live FROM target`, id, userID).Scan(&newly)
	if errors.Is(err, pgx.ErrNoRows) {
		return false, fmt.Errorf("agent token %d: %w", id, ErrNotFound)
	}
	if err != nil {
		return false, err
	}
	return newly, nil
}

// EndAgentTokenRemoteSessions ends (with reason, token_revoked per 8.4.4)
// every live remote session registered or refreshed with agent token
// tokenID, and returns them, so the caller can tell each holder.
func (r *Repo) EndAgentTokenRemoteSessions(ctx context.Context, tokenID int, reason string) ([]domain.RemoteSession, error) {
	return r.endRemoteSessions(ctx, `agent_token_id = $2`, reason, tokenID)
}

// DeleteAgentToken removes userID's agent token id outright. It is only for
// undoing a create whose fail-closed audit entry couldn't be written (the
// secret was never shown); every other way a token stops is revocation.
func (r *Repo) DeleteAgentToken(ctx context.Context, userID, id int) error {
	_, err := r.db.Exec(ctx, `DELETE FROM api_tokens WHERE id = $1 AND user_id = $2 AND scope = 'agent'`, id, userID)
	return err
}

// RelayAgentTokenPrincipal is amp-relay's only way to an agent token
// (protocol 8.4.3): relay_agent_token_principal answers the owner and the
// token's id for a live agent token of an active person, and notes its use
// (at most once a minute). Anything else is ErrNotFound. The relay's role
// can't read api_tokens, so this is the only lookup it makes.
func (r *Repo) RelayAgentTokenPrincipal(ctx context.Context, hash string) (userID, tokenID int, err error) {
	err = r.db.QueryRow(ctx, `SELECT user_id, token_id FROM relay_agent_token_principal($1)`, hash).Scan(&userID, &tokenID)
	if errors.Is(err, pgx.ErrNoRows) {
		return 0, 0, ErrNotFound
	}
	return userID, tokenID, err
}

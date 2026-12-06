// Package auth validates OIDC access/ID tokens issued by Dex, for both the
// REST/SSE API and the MCP endpoint. Envoy does not validate JWTs (there is no
// jwt_authn filter): browser routes are gated by ext_authz/oauth2-proxy, and
// this middleware is what actually verifies bearer tokens — amp-api never
// trusts the edge blindly (see v2/docs/deploy-architecture.md).
//
// Auth is optional at the process level: if OIDC_ISSUER_URL is unset,
// NewVerifier returns a verifier in "disabled" mode so that plain `make
// dev`/docker-compose workflows keep working without a Dex instance.
// Kubernetes deployments always set OIDC_ISSUER_URL.
package auth

import (
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"log/slog"
	"net/http"
	"slices"
	"strconv"
	"strings"
	"sync/atomic"
	"time"

	"github.com/coreos/go-oidc/v3/oidc"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/repository"
)

type ctxKey string

const identityCtxKey ctxKey = "amp-identity"

// Identity is the authenticated principal extracted from a validated token.
type Identity struct {
	Subject string
	Email   string
	Name    string
	User    *domain.User // populated after JIT provisioning
	// LocalDev is set when auth is disabled (no OIDC_ISSUER_URL): the request is
	// the anonymous local-dev user, who is treated as a global admin.
	LocalDev bool
	// APIToken is set when the request authenticated with an AMP API token
	// rather than a Dex-issued token.
	APIToken bool
	// Listener is the label of the verifier that accepted the request
	// ("mcp" or "rest"); empty for in-process callers.
	Listener string
	// Audience and AZP are the verified token's aud and azp claims (empty
	// for API tokens and local dev).
	Audience []string
	AZP      string
	// Channel is how the request reached AMP (see the Channel constants):
	// only ChannelUI is a person in the web UI. Set by Middleware; empty
	// (treated as not the UI) for in-process callers.
	Channel string
	// AuthMethod is how the request authenticated, for the audit log (the
	// AuthMethod constants). Set by Middleware.
	AuthMethod string
	// TokenID is the api_tokens.id of the API token used (never the token).
	TokenID int64
	// TokenScope and TokenScopeTeamID are the API token's scope
	// (domain.TokenScopeFull or domain.TokenScopeSubmit) and, for a
	// submit-only token, the one team it may submit to (AMP #3772). Empty
	// for every other kind of request, which means full: only an API token
	// can carry a narrower scope.
	TokenScope       string
	TokenScopeTeamID *int
	// SessionID identifies the Dex sign-in a JWT belongs to, the same
	// across refreshes when the token has auth_time or a nonce
	// (DexSessionID). Never the token.
	SessionID string
	// AuthTime is the Dex token's auth_time claim (Unix seconds), when Dex
	// sets it: when the person signed in. 0 when absent.
	AuthTime int64
	// SessionStable is true when SessionID names the sign-in itself (from
	// auth_time or a nonce), false when it was derived only from iat and so
	// changes on every refresh. Remote control's recent-sign-in check
	// (protocol 8.5.2, #6308) needs it to trust the auth.login row.
	SessionStable bool
	// ProvisionRefusal is why JIT provisioning left User nil on a valid
	// Dex token (empty when it didn't refuse), so a refusal can say why.
	ProvisionRefusal ProvisionRefusal

	// provisioned is what JIT provisioning changed on this request (a new
	// account, accepted invites), reported to OnEvent once the identity is
	// complete.
	provisioned *repository.Provisioned
}

// ProvisionRefusal is why a sign-in got no AMP user (Identity.ProvisionRefusal).
type ProvisionRefusal string

const (
	// RefusalUnverifiedEmail: the IdP marked the email unverified
	// (email_verified false), so it is never provisioned or linked.
	RefusalUnverifiedEmail ProvisionRefusal = "unverified_email"
	// RefusalDomainNotAllowed: the email's domain may not sign up and it
	// has no invite.
	RefusalDomainNotAllowed ProvisionRefusal = "domain_not_allowed"
	// RefusalNoEmail: the token has no email claim.
	RefusalNoEmail ProvisionRefusal = "no_email"
	// RefusalReservedIdentity: the subject or email is the Local Dev
	// user's, which is reserved for AMP with sign-in off (#124).
	RefusalReservedIdentity ProvisionRefusal = "reserved_identity"
)

// Message says, in plain words, why sign-in left the caller with no AMP
// account and who can fix it ("" for no refusal). It names nobody and
// carries nothing from the token.
func (r ProvisionRefusal) Message() string {
	switch r {
	case RefusalUnverifiedEmail:
		return "Your identity provider reports your email as unverified, so AMP did not create your account; " +
			"ask your IdP admin to verify it."
	case RefusalDomainNotAllowed:
		return "Your email's domain isn't allowed to sign up to AMP and you have no invite, so AMP did not create your account; " +
			"ask an AMP admin to invite you."
	case RefusalNoEmail:
		return "Your identity provider didn't send an email address, so AMP has no account for you; " +
			"ask your IdP admin to include the email claim, then sign in again."
	case RefusalReservedIdentity:
		return "Your sign-in uses the Local Dev identity (local-dev@amp.local), which is reserved for AMP with sign-in off, " +
			"so AMP did not create your account; sign in with another account."
	}
	return ""
}

// Events the verifier reports for the audit log (Verifier.OnEvent). The
// sink (service.RecordAuthEvent) decides what is written: auth.login once
// per Dex session, token.use.new_ip only for an address new to the token.
const (
	// EventLogin: a request authenticated with a Dex token (the sink keeps
	// the first per session).
	EventLogin = "auth.login"
	// EventSignupRefused: a sign-in that JIT provisioning refused (email not
	// verified, or its domain may not sign up). Ident is nil.
	EventSignupRefused = "auth.signup.refused"
	// EventProvisioned: a sign-in created the account and/or accepted
	// pending invites (Provisioned says which).
	EventProvisioned = "auth.provisioned"
	// EventTokenUse: a request authenticated with an AMP API token.
	EventTokenUse = "token.use"
	// EventTokenFail: an AMP API token was presented and rejected (unknown,
	// expired or revoked). TokenPrefix is its first characters, never the
	// token. Ident is nil.
	EventTokenFail = "auth.token.fail"
	// EventDeactivated: a deactivated account's request was refused.
	EventDeactivated = "auth.deactivated"
)

// Event is one authentication event for the audit log.
type Event struct {
	Kind string
	// Ident is who authenticated; nil for EventSignupRefused and
	// EventTokenFail.
	Ident *Identity
	// Subject and Email are the token's claims (for refusals, who tried).
	Subject, Email string
	Reason         string
	// TokenPrefix is an API token's display prefix ("amp_" and 6
	// characters), as shown on the tokens page; never the token.
	TokenPrefix string
	Provisioned *repository.Provisioned
}

// tokenPrefixLen is how much of a rejected API token an event keeps: the
// display prefix NewAPIToken shows people.
const tokenPrefixLen = len(apiTokenPrefix) + 6

// How a request authenticated, recorded as the audit log's auth_method.
const (
	// AuthDexSession: a Dex token from the web UI's oauth2-proxy session.
	AuthDexSession = "dex_session"
	// AuthOAuthMCP: a Dex token obtained by an MCP client's OAuth flow.
	AuthOAuthMCP = "oauth_mcp"
	// AuthAPIToken: an AMP API token (amp_...).
	AuthAPIToken = "api_token"
	// AuthAgentToken: an agent token (aat_..., remote-control protocol 8.4).
	AuthAgentToken = "agent_token"
	// AuthLocalDev: auth is disabled (no OIDC_ISSUER_URL).
	AuthLocalDev = "local_dev"
)

// Channels a request can arrive on. Approvals (a plan, an artifact, a
// person's own ticket) need ChannelUI.
const (
	// ChannelUI: the web UI's session, i.e. a Dex token issued to the UI's
	// oauth2-proxy client (aud contains UIClientID, azp empty or the same)
	// on the REST listener. With auth disabled, anything on REST.
	ChannelUI = "ui"
	// ChannelMCP: anything on the MCP listener.
	ChannelMCP = "mcp"
	// ChannelToken: an AMP API token (amp_...) or an agent token (aat_...),
	// on either listener.
	ChannelToken = "token"
	// ChannelRESTOther: a Dex token on REST that wasn't issued to the UI
	// (e.g. an MCP-audience token).
	ChannelRESTOther = "rest-other"
)

// Verifier validates bearer tokens against Dex's JWKS. Safe for concurrent use.
type Verifier struct {
	inner            *oidc.IDTokenVerifier
	repo             *repository.Repo
	bootstrapAdmins  map[string]bool
	enabled          bool
	allowedAudiences []string
	label            string // which listener this verifier guards, for logs

	// ResourceMetadataURL, when set, is advertised in the WWW-Authenticate
	// header on 401s per RFC 9728 — lets MCP OAuth clients discover the
	// authorization server without out-of-band configuration.
	ResourceMetadataURL string
	// Scope, when set, is advertised as the scope= parameter of the
	// WWW-Authenticate challenge (MCP 2026-07-28 scope selection strategy).
	Scope string

	// uiClientID is the web UI's (oauth2-proxy's) Dex client ID: a REST
	// token whose audience names it is a person in the web UI.
	uiClientID string

	// lookupOnly: see Config.LookupOnly.
	lookupOnly bool

	// localUser is the AMP user behind the local-dev identity when auth is
	// off, once ProvisionLocalDev has run (#124); nil before, or if it
	// failed (the identity then has no AMP user, as before). A pointer to
	// shared storage, so the WithAudiences copies see it too.
	localUser *atomic.Pointer[domain.User]

	// OnEvent, when set, receives authentication events for the audit log
	// (sign-ins, refused sign-ups, new accounts and accepted invites, API
	// token use and failures). It runs on the request path and must be
	// quick; it gets the request's context.
	OnEvent func(ctx context.Context, ev Event)
}

// emit reports ev to OnEvent, if set.
func (v *Verifier) emit(ctx context.Context, ev Event) {
	if v.OnEvent != nil {
		v.OnEvent(ctx, ev)
	}
}

// Config controls verifier construction.
type Config struct {
	IssuerURL string // e.g. https://amp.example.com/dex — empty disables auth
	// DiscoveryURL, when set, is used to actually fetch OIDC discovery/JWKS
	// (e.g. an in-cluster http://dex.amp.svc.cluster.local:5556/dex address),
	// while IssuerURL remains the externally-issued "iss" claim value tokens
	// carry. Avoids amp-api depending on its own public DNS name/TLS trust
	// just to talk to Dex over the loopback network. Defaults to IssuerURL.
	DiscoveryURL   string
	BootstrapAdmin string // comma-separated emails granted admin on first sight
	Repo           *repository.Repo
	// UIClientID is the web UI's oauth2-proxy Dex client ID (UI_CLIENT_ID).
	// Only REST requests carrying a token issued to it count as the web UI
	// (ChannelUI). Empty: no Dex token counts as the UI.
	UIClientID string
	// LookupOnly makes the verifier read-only (amp-relay, #2392): a Dex
	// token's user is looked up by subject, never provisioned or updated
	// (amp-api does that when the person signs in to AMP), and AMP API
	// tokens are refused without being looked up, so the caller's database
	// role needs no write on users and no read of api_tokens.
	LookupOnly bool
}

// NewVerifier builds a Verifier. When cfg.IssuerURL is empty, auth is disabled
// and every request is treated as an anonymous "local-dev" identity.
func NewVerifier(ctx context.Context, cfg Config) (*Verifier, error) {
	admins := map[string]bool{}
	for _, e := range strings.Split(cfg.BootstrapAdmin, ",") {
		e = strings.TrimSpace(strings.ToLower(e))
		if e != "" {
			admins[e] = true
		}
	}

	if cfg.IssuerURL == "" {
		slog.Warn("auth disabled: OIDC_ISSUER_URL not set — all requests treated as anonymous local-dev user")
		return &Verifier{enabled: false, repo: cfg.Repo, bootstrapAdmins: admins, uiClientID: strings.TrimSpace(cfg.UIClientID),
			localUser: new(atomic.Pointer[domain.User])}, nil
	}

	discoveryURL := cfg.DiscoveryURL
	if discoveryURL == "" {
		discoveryURL = cfg.IssuerURL
	}
	// Deliberately NOT using oidc.NewProvider/discovery here: Dex's discovery
	// document self-reports "jwks_uri" using its configured PUBLIC issuer
	// URL regardless of which URL you fetched discovery from, which would
	// send amp-api right back out through the public hostname just to fetch
	// signing keys — a hostname that doesn't resolve inside the cluster.
	// Instead we build the key set directly against the internal JWKS
	// endpoint and verify tokens against the public issuer string ourselves.
	keySet := oidc.NewRemoteKeySet(ctx, strings.TrimSuffix(discoveryURL, "/")+"/keys")
	verifier := oidc.NewVerifier(cfg.IssuerURL, keySet, &oidc.Config{SkipClientIDCheck: true})

	v := &Verifier{inner: verifier, enabled: true, repo: cfg.Repo, bootstrapAdmins: admins, uiClientID: strings.TrimSpace(cfg.UIClientID),
		lookupOnly: cfg.LookupOnly}
	return v, nil
}

// The identity every request has when auth is off.
const (
	LocalDevSubject = repository.LocalDevSubject
	LocalDevEmail   = repository.LocalDevEmail
	LocalDevName    = "Local Dev"
)

// Enabled reports whether auth is on (OIDC_ISSUER_URL is set).
func (v *Verifier) Enabled() bool { return v.enabled }

// ProvisionLocalDev runs once at startup (#124). With auth off it makes the
// local-dev identity a real AMP user, an admin of the Default org, so My
// work, approvals, People & agents and tokens work for it, and returns it.
// With auth on it never creates that user: it deactivates the one an
// auth-off boot left behind (if any), so neither a sign-in nor one of its
// tokens can act as it, and returns nil. Idempotent either way.
func (v *Verifier) ProvisionLocalDev(ctx context.Context) (*domain.User, error) {
	if v.enabled {
		if v.repo == nil || v.lookupOnly {
			return nil, nil
		}
		exists, agents, err := v.repo.DisableLocalDevUser(ctx)
		if err != nil {
			return nil, err
		}
		if exists {
			slog.Info("auth on: the Local Dev user (made while auth was off) is deactivated")
		}
		if agents > 0 {
			slog.Warn("auth on: agent accounts made by the Local Dev user while auth was off are still active, and so are their tokens; "+
				"review them in People & agents and deactivate any you don't want", "agents", agents)
		}
		return nil, nil
	}
	if v.localUser == nil {
		return nil, nil
	}
	if v.repo == nil {
		return nil, errors.New("provision local dev user: no repository")
	}
	u, err := v.repo.ProvisionLocalDevUser(ctx, LocalDevSubject, LocalDevEmail, LocalDevName)
	if err != nil {
		return nil, err
	}
	v.localUser.Store(u)
	return u, nil
}

// WithAudiences returns a copy of v that only accepts tokens whose aud
// claim names one of audiences. The copy shares the underlying key set, so
// one Verifier can back several listeners (e.g. MCP and REST) that each
// accept a different audience. Empty audiences are dropped; with none left
// any audience is accepted.
func (v *Verifier) WithAudiences(label string, audiences ...string) *Verifier {
	c := *v
	c.label = label
	c.allowedAudiences = nil
	for _, a := range audiences {
		if a = strings.TrimSpace(a); a != "" {
			c.allowedAudiences = append(c.allowedAudiences, a)
		}
	}
	return &c
}

// verifyAudience reports whether any of the token's audiences is accepted.
// An empty allow-list accepts everything.
func (v *Verifier) verifyAudience(audience []string) bool {
	if len(v.allowedAudiences) == 0 {
		return true
	}
	for _, a := range v.allowedAudiences {
		for _, aud := range audience {
			if a == aud {
				return true
			}
		}
	}
	return false
}

// Middleware validates the Authorization: Bearer <token> header (when auth is
// enabled), JIT-provisions the user, and stashes the Identity on the request
// context. Unauthenticated/invalid requests get 401 unless auth is disabled.
func (v *Verifier) Middleware(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if !v.enabled {
			ident := &Identity{Subject: LocalDevSubject, Email: LocalDevEmail, Name: LocalDevName, LocalDev: true, Listener: v.label}
			if v.localUser != nil {
				if u := v.localUser.Load(); u != nil {
					cp := *u
					cp.Roles = slices.Clone(u.Roles)
					ident.User = &cp
				}
			}
			ident.Channel = v.channelOf(ident)
			ident.AuthMethod = AuthLocalDev
			r = r.WithContext(context.WithValue(r.Context(), identityCtxKey, ident))
			next.ServeHTTP(w, r)
			return
		}

		authz := r.Header.Get("Authorization")
		const prefix = "Bearer "
		if !strings.HasPrefix(authz, prefix) {
			// RFC 6750 §3.1: no error code when the request carried no credentials.
			v.writeChallenge(w, "", "missing bearer token")
			return
		}
		rawToken := strings.TrimSpace(strings.TrimPrefix(authz, prefix))

		var ident *Identity
		if IsAPIToken(rawToken) || IsAgentToken(rawToken) {
			ident = v.identityFromAPIToken(w, r, rawToken)
		} else {
			ident = v.identityFromJWT(w, r, rawToken)
		}
		if ident == nil {
			return // the response has been written
		}
		ident.Listener = v.label
		ident.Channel = v.channelOf(ident)
		ident.AuthMethod = v.authMethodOf(ident)
		if ident.User != nil && ident.User.DisabledAt != nil {
			slog.Warn("request refused: account deactivated", "listener", v.label, "user_id", ident.User.ID, "email", ident.User.Email)
			v.emit(WithIdentity(r.Context(), ident), Event{Kind: EventDeactivated, Ident: ident, Subject: ident.Subject, Email: ident.Email,
				Reason: "this AMP account is deactivated"})
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusForbidden)
			fmt.Fprint(w, `{"error":"this AMP account is deactivated; ask an AMP admin to reactivate it"}`)
			return
		}

		r = r.WithContext(context.WithValue(r.Context(), identityCtxKey, ident))
		v.reportAuthenticated(r.Context(), ident)
		next.ServeHTTP(w, r)
	})
}

// reportAuthenticated emits the events of a request that authenticated.
func (v *Verifier) reportAuthenticated(ctx context.Context, ident *Identity) {
	if v.OnEvent == nil || ident.User == nil {
		return
	}
	if pv := ident.provisioned; pv != nil && (pv.Created || len(pv.Invites) > 0) {
		v.emit(ctx, Event{Kind: EventProvisioned, Ident: ident, Subject: ident.Subject, Email: ident.Email, Provisioned: pv})
	}
	switch {
	case ident.APIToken:
		v.emit(ctx, Event{Kind: EventTokenUse, Ident: ident, Subject: ident.Subject, Email: ident.Email})
	case ident.SessionID != "":
		v.emit(ctx, Event{Kind: EventLogin, Ident: ident, Subject: ident.Subject, Email: ident.Email})
	}
}

// identityFromJWT verifies a Dex-issued token and JIT-provisions its user.
// On failure it writes the response and returns nil.
func (v *Verifier) identityFromJWT(w http.ResponseWriter, r *http.Request, rawToken string) *Identity {
	if v.inner == nil {
		v.writeUnauthorized(w, "this endpoint only accepts AMP API tokens")
		return nil
	}
	idToken, err := v.inner.Verify(r.Context(), rawToken)
	if err != nil {
		slog.Warn("token verification failed", "err", err)
		v.writeUnauthorized(w, "invalid token")
		return nil
	}

	var claims struct {
		AZP     string `json:"azp"`
		Subject string `json:"sub"`
		Email   string `json:"email"`
		Name    string `json:"name"`
		// EmailVerified is a pointer so an absent claim (Dex's password
		// DB omits it on some versions) isn't read as false.
		EmailVerified *bool `json:"email_verified"`
		// Nonce and AuthTime identify the sign-in a token was issued for:
		// Dex copies the authorization's nonce into every token it
		// refreshes, and newer Dex versions set auth_time (#2440).
		Nonce    string `json:"nonce"`
		AuthTime int64  `json:"auth_time"`
	}
	if err := idToken.Claims(&claims); err != nil {
		http.Error(w, `{"error":"malformed claims"}`, http.StatusUnauthorized)
		return nil
	}
	if !v.verifyAudience(idToken.Audience) {
		// A 401 with the challenge makes MCP clients re-run OAuth and
		// come back with a token issued for this resource.
		slog.Warn("token rejected: audience not accepted",
			"listener", v.label, "aud", idToken.Audience, "accepted", v.allowedAudiences, "subject", claims.Subject)
		v.writeUnauthorized(w, "token audience not valid for this resource")
		return nil
	}

	ident := &Identity{Subject: claims.Subject, Email: claims.Email, Name: claims.Name,
		Audience: append([]string(nil), idToken.Audience...), AZP: claims.AZP,
		SessionID: DexSessionID(claims.Subject, claims.AuthTime, claims.Nonce, idToken.IssuedAt),
		AuthTime:  claims.AuthTime, SessionStable: claims.Subject != "" && (claims.AuthTime > 0 || claims.Nonce != "")}
	if v.repo == nil {
		return ident
	}
	if claims.EmailVerified != nil && !*claims.EmailVerified {
		// An unverified email could be anyone's: never provision or link
		// an AMP user from it (an SSO connector can pass these through).
		slog.Warn("JIT user provisioning refused: email not verified", "subject", claims.Subject, "email", claims.Email)
		v.emit(r.Context(), Event{Kind: EventSignupRefused, Subject: claims.Subject, Email: claims.Email,
			Reason: "email not verified: an unverified email is never provisioned or linked to an AMP user"})
		ident.ProvisionRefusal = RefusalUnverifiedEmail
		return ident
	}
	if v.lookupOnly {
		if claims.Subject == LocalDevSubject || strings.EqualFold(strings.TrimSpace(claims.Email), LocalDevEmail) {
			// Reserved for auth-off mode (#124): never the Local Dev user,
			// even if an auth-off boot left it active.
			slog.Warn("token refused (lookup only): the Local Dev identity is reserved for auth-off mode", "listener", v.label, "subject", claims.Subject)
			ident.ProvisionRefusal = RefusalReservedIdentity
			return ident
		}
		u, err := v.repo.GetUserBySubject(r.Context(), claims.Subject)
		if err != nil {
			// Not yet an AMP user here (or the lookup failed): no user on the
			// identity, which the handlers refuse (authz.FromContext).
			slog.Warn("token's user not found (lookup only: sign in to AMP first)", "listener", v.label, "subject", claims.Subject, "err", err)
			return ident
		}
		ident.User = u
		return ident
	}
	u, pv, err := v.repo.ProvisionUserFromClaims(r.Context(), claims.Subject, claims.Email, claims.Name, v.bootstrapAdmins)
	switch {
	case errors.Is(err, repository.EmptyEmailClaimError):
		// Expected for machine clients (MCP OAuth client-credentials/
		// device-code flows) that don't go through a Dex local login
		// and therefore have no email claim. Not an error — the
		// request is still valid, just no identity to provision.
		slog.Warn("JIT user provisioning skipped (machine client, no email claim)",
			"subject", claims.Subject,
			"remote_addr", r.RemoteAddr,
			"user_agent", r.UserAgent(),
			"request_uri", r.RequestURI,
		)
		ident.ProvisionRefusal = RefusalNoEmail
	case errors.Is(err, repository.ErrReservedIdentity):
		slog.Warn("JIT user provisioning refused: the Local Dev identity is reserved for auth-off mode", "subject", claims.Subject, "email", claims.Email)
		v.emit(r.Context(), Event{Kind: EventSignupRefused, Subject: claims.Subject, Email: claims.Email,
			Reason: "the Local Dev identity (local-dev@amp.local) is reserved for AMP with sign-in off; sign in with another account"})
		ident.ProvisionRefusal = RefusalReservedIdentity
	case errors.Is(err, repository.ErrSignupNotAllowed):
		slog.Warn("JIT user provisioning refused: email domain not allowed", "subject", claims.Subject, "email", claims.Email)
		v.emit(r.Context(), Event{Kind: EventSignupRefused, Subject: claims.Subject, Email: claims.Email,
			Reason: "sign-ups are limited to allowed email domains, and this email has no invite"})
		ident.ProvisionRefusal = RefusalDomainNotAllowed
	case err != nil:
		slog.Error("JIT user provisioning failed",
			"err", err,
			"subject", claims.Subject,
			"email", claims.Email,
			"remote_addr", r.RemoteAddr,
			"user_agent", r.UserAgent(),
			"request_uri", r.RequestURI,
		)
	default:
		ident.User = u
		ident.provisioned = pv
	}
	return ident
}

// identityFromAPIToken looks up an AMP API token (amp_...) or an agent token
// (aat_..., protocol 8.4.3). On failure it writes the response and returns nil.
//
// The prefix and the row's scope must agree: an aat_ token is only ever a
// scope-agent row and an amp_ token never is, so a row can't be used under the
// other prefix's rules. An agent token's owner must be a person (users.kind
// human), as relay_agent_token_principal requires on the relay.
func (v *Verifier) identityFromAPIToken(w http.ResponseWriter, r *http.Request, rawToken string) *Identity {
	if v.repo == nil {
		v.writeUnauthorized(w, "API tokens are not available")
		return nil
	}
	agent := IsAgentToken(rawToken)
	if v.lookupOnly {
		if agent {
			return v.identityFromRelayAgentToken(w, r, rawToken)
		}
		// The relay refuses API tokens anyway (remote control is for a
		// person signed in with amp-harness login, or an agent token);
		// refuse them here, with the relay's code, without reading
		// api_tokens.
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(http.StatusForbidden)
		fmt.Fprint(w, `{"error":"API tokens can't use remote control; sign in with `+"`amp-harness login`"+` or use an agent token","code":"token_not_allowed"}`)
		return nil
	}
	prefix := rawToken[:min(len(rawToken), tokenPrefixLen)]
	var (
		u   *domain.User
		tok *domain.APIToken
		err error
	)
	if agent {
		u, tok, err = v.repo.UserAndTokenForAgentToken(r.Context(), HashAPIToken(rawToken))
	} else {
		u, tok, err = v.repo.UserAndTokenForAPIToken(r.Context(), HashAPIToken(rawToken))
	}
	if err != nil {
		if !errors.Is(err, repository.ErrNotFound) {
			slog.Error("API token lookup failed", "err", err)
		} else {
			v.emit(r.Context(), Event{Kind: EventTokenFail, TokenPrefix: prefix,
				Reason: "invalid, expired, or revoked API token"})
		}
		v.writeUnauthorized(w, "invalid, expired, or revoked API token")
		return nil
	}
	if u.Subject == LocalDevSubject && u.Kind != domain.UserKindAgent {
		// A token the Local Dev user made while auth was off (#124): that
		// user is an admin nobody signs in as, so with auth on its tokens
		// are refused rather than acting as it.
		v.emit(r.Context(), Event{Kind: EventTokenFail, TokenPrefix: prefix,
			Reason: "token of the Local Dev user, made while sign-in was off"})
		v.writeUnauthorized(w, "this token belongs to the Local Dev user, made while sign-in was off; it can't be used with sign-in on")
		return nil
	}
	if agent && u.Kind != domain.UserKindHuman {
		// Only a person's agent token acts for them (8.4.1); the mint
		// refuses everyone else, this is the backstop.
		v.emit(r.Context(), Event{Kind: EventTokenFail, TokenPrefix: prefix,
			Reason: "agent token of an account that isn't a person"})
		v.writeUnauthorized(w, "invalid, expired, or revoked API token")
		return nil
	}
	return &Identity{Subject: u.Subject, Email: u.Email, Name: u.DisplayName, User: u, APIToken: true, TokenID: int64(tok.ID),
		TokenScope: tok.Scope, TokenScopeTeamID: tok.ScopeTeamID}
}

// identityFromRelayAgentToken verifies an agent token on the lookup-only
// verifier (amp-relay), which can't read api_tokens: only the database
// function relay_agent_token_principal can, and it answers one row for a
// live agent token of an active person (and notes its use). No row is
// 401 unauthenticated (protocol 8.4.3).
func (v *Verifier) identityFromRelayAgentToken(w http.ResponseWriter, r *http.Request, rawToken string) *Identity {
	prefix := rawToken[:min(len(rawToken), tokenPrefixLen)]
	userID, tokenID, err := v.repo.RelayAgentTokenPrincipal(r.Context(), HashAPIToken(rawToken))
	if err != nil {
		if !errors.Is(err, repository.ErrNotFound) {
			slog.Error("agent token lookup failed", "listener", v.label, "err", err)
		} else {
			slog.Warn("agent token refused: invalid, expired or revoked", "listener", v.label, "prefix", prefix)
		}
		v.writeChallengeBody(w, "invalid_token", "unauthenticated", "invalid, expired, or revoked agent token")
		return nil
	}
	u, err := v.repo.GetUserByID(r.Context(), userID)
	if err != nil {
		slog.Error("agent token's user lookup failed", "listener", v.label, "user_id", userID, "err", err)
		v.writeChallengeBody(w, "invalid_token", "unauthenticated", "invalid, expired, or revoked agent token")
		return nil
	}
	return &Identity{Subject: u.Subject, Email: u.Email, Name: u.DisplayName, User: u, APIToken: true,
		TokenID: int64(tokenID), TokenScope: domain.TokenScopeAgent}
}

// channelOf decides how a request reached AMP (see the Channel constants).
// Only the REST listener can be the web UI: with auth on, the token must
// have been issued to the UI's own client (its audience names UIClientID
// and azp, if any, is that client too), which only the UI's oauth2-proxy
// can obtain, with a secret no agent holds. With auth off (local dev and
// compose), REST counts as the UI and MCP never does.
func (v *Verifier) channelOf(ident *Identity) string {
	switch {
	case ident.APIToken:
		return ChannelToken
	case v.label != "rest":
		return ChannelMCP
	case ident.LocalDev:
		return ChannelUI
	case v.uiClientID != "" && slices.Contains(ident.Audience, v.uiClientID) && (ident.AZP == "" || ident.AZP == v.uiClientID):
		return ChannelUI
	}
	return ChannelRESTOther
}

// authMethodOf names how ident authenticated, for the audit log. A Dex
// token is the web UI's session when it was issued to the UI (ChannelUI),
// and on a verifier with no listener label (authadmin, whose only route
// sits behind oauth2-proxy); on the MCP listener, or an MCP-audience token
// on REST, it came from an MCP client's OAuth flow.
func (v *Verifier) authMethodOf(ident *Identity) string {
	switch {
	case ident.LocalDev:
		return AuthLocalDev
	case ident.APIToken && ident.TokenScope == domain.TokenScopeAgent:
		return AuthAgentToken
	case ident.APIToken:
		return AuthAPIToken
	case ident.Channel == ChannelUI, v.label == "":
		return AuthDexSession
	}
	return AuthOAuthMCP
}

// DexSessionID derives the id of the sign-in a Dex JWT belongs to, stable
// across token refreshes (#2440, review #2432 L3), from the first of:
//   - auth_time, when Dex sets it (newer versions): when the person signed in;
//   - nonce: Dex copies the authorization request's nonce into every token
//     it refreshes from that sign-in (verified on Dex v2.42.0), and
//     oauth2-proxy sends one when --insecure-oidc-skip-nonce=false (the
//     chart sets it);
//   - iat, as SessionID: then each refreshed token counts as a new session.
//
// oauth2-proxy refreshes the UI's token hourly (--cookie-refresh=1h), so
// without auth_time or a nonce every hour looked like a new sign-in.
func DexSessionID(subject string, authTime int64, nonce string, issuedAt time.Time) string {
	switch {
	case subject == "":
		return ""
	case authTime > 0:
		return sessionHash(subject + "\x00auth_time:" + strconv.FormatInt(authTime, 10))
	case nonce != "":
		return sessionHash(subject + "\x00nonce:" + nonce)
	}
	return SessionID(subject, issuedAt)
}

func sessionHash(s string) string {
	sum := sha256.Sum256([]byte(s))
	return hex.EncodeToString(sum[:16])
}

// SessionID derives a stable, non-reversible id for the Dex session a JWT
// belongs to from its sub and iat: the first 16 bytes of SHA-256, in hex.
// Empty when either is missing. Used for tokens that carry neither
// auth_time nor a nonce (DexSessionID).
func SessionID(subject string, issuedAt time.Time) string {
	if subject == "" || issuedAt.IsZero() {
		return ""
	}
	return sessionHash(subject + "\x00" + strconv.FormatInt(issuedAt.Unix(), 10))
}

// IsUI reports whether the request came from a person in the web UI.
func (i *Identity) IsUI() bool { return i != nil && i.Channel == ChannelUI }

// WithIdentity returns ctx carrying ident, as the middleware would. For
// in-process callers (tests, background jobs) that bypass HTTP.
func WithIdentity(ctx context.Context, ident *Identity) context.Context {
	return context.WithValue(ctx, identityCtxKey, ident)
}

// FromContext retrieves the authenticated Identity, if any.
func FromContext(ctx context.Context) (*Identity, bool) {
	ident, ok := ctx.Value(identityCtxKey).(*Identity)
	return ident, ok
}

// writeUnauthorized writes a 401 for a token that was presented but rejected.
func (v *Verifier) writeUnauthorized(w http.ResponseWriter, reason string) {
	v.writeChallenge(w, "invalid_token", reason)
}

// writeChallenge writes a 401 with an RFC 6750 WWW-Authenticate challenge.
// errCode is omitted when the request carried no credentials at all
// (RFC 6750 §3.1). resource_metadata (RFC 9728) and scope (MCP scope
// selection strategy) let MCP OAuth clients discover the authorization
// server and what to ask it for directly from the failed request.
func (v *Verifier) writeChallenge(w http.ResponseWriter, errCode, reason string) {
	v.writeChallengeBody(w, errCode, "", reason)
}

// writeChallengeBody is writeChallenge with a stable code in the body when
// code isn't empty (amp-relay's error shape, protocol 8.1).
func (v *Verifier) writeChallengeBody(w http.ResponseWriter, errCode, code, reason string) {
	var params []string
	if errCode != "" {
		params = append(params, fmt.Sprintf(`error="%s"`, errCode), fmt.Sprintf(`error_description=%q`, reason))
	}
	if v.ResourceMetadataURL != "" {
		params = append(params, fmt.Sprintf(`resource_metadata="%s"`, v.ResourceMetadataURL))
	}
	if v.Scope != "" {
		params = append(params, fmt.Sprintf(`scope="%s"`, v.Scope))
	}
	challenge := "Bearer"
	if len(params) > 0 {
		challenge += " " + strings.Join(params, ", ")
	}
	w.Header().Set("WWW-Authenticate", challenge)
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(http.StatusUnauthorized)
	if code != "" {
		fmt.Fprintf(w, `{"error":%q,"code":%q}`, reason, code)
		return
	}
	fmt.Fprintf(w, `{"error":%q}`, reason)
}

// HasRole reports whether the identity's provisioned user carries the given role.
func (i *Identity) HasRole(role string) bool {
	if i == nil || i.User == nil {
		return false
	}
	for _, r := range i.User.Roles {
		if r == role {
			return true
		}
	}
	return false
}

// RequireRole wraps a handler, returning 403 unless the caller has the given role.
// The 403 is {"error": "..."} naming the role and who the caller is signed
// in as. Must run after Middleware.
func RequireRole(role string, next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		ident, ok := FromContext(r.Context())
		if !ok || !ident.HasRole(role) {
			// A sentence that names what's missing and who the caller is,
			// never a bare "forbidden" (#124, #69).
			w.Header().Set("Content-Type", "application/json")
			w.Header().Set("X-Content-Type-Options", "nosniff")
			w.WriteHeader(http.StatusForbidden)
			_ = json.NewEncoder(w).Encode(map[string]string{"error": roleRefusal(role, ident)})
			return
		}
		next(w, r)
	}
}

// roleRefusal is RequireRole's message: the role needed, the caller's own
// email (the AMP user's, else the token's email claim), and who can fix
// it. Nothing else from the token, and nobody else's details.
func roleRefusal(role string, ident *Identity) string {
	need := fmt.Sprintf("this needs the AMP %s role", role)
	switch {
	case ident != nil && ident.User != nil && ident.User.Email != "":
		return fmt.Sprintf("%s, which your account (%s) doesn't have; ask an AMP admin to grant it", need, ident.User.Email)
	case ident != nil && ident.User != nil:
		return need + ", which your account doesn't have; ask an AMP admin to grant it"
	case ident != nil && ident.LocalDev:
		// Sign-in is off and startup couldn't make the Local Dev user.
		return need + ", and the Local Dev user couldn't be set up at startup (see amp-api's log); restart amp-api once that's fixed"
	case ident != nil && ident.ProvisionRefusal != "":
		return need + ". " + ident.ProvisionRefusal.Message()
	case ident != nil && ident.Email != "":
		return fmt.Sprintf("%s, and you're signed in as %s, who has no AMP account; ask an AMP admin to invite you, then sign in again", need, ident.Email)
	}
	return need + ", and this request isn't signed in as anyone AMP knows; sign in, then ask an AMP admin to grant it"
}

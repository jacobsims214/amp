package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"net/url"
	"strings"

	mcpgo "github.com/mark3labs/mcp-go/mcp"
	mcpserver "github.com/mark3labs/mcp-go/server"
	"github.com/rs/cors"
	"github.com/simstech/amp-api/internal/auth"
	"github.com/simstech/amp-api/internal/domain"
	"github.com/simstech/amp-api/internal/mcp"
)

// toolsListCacheTTLMs is the cache hint attached to tools/list results under
// MCP 2026-07-28 (SEP-2549). The list is filtered per caller (admin and
// person-only tools are shown only to those who may use them), so it is
// cached privately (CacheScopePrivate), never shared between callers. A
// deploy that changes tools is picked up within this window.
const toolsListCacheTTLMs = 5 * 60 * 1000

// maxMCPRequestBody bounds one request body on the public MCP listener before
// mcp-go buffers it. It is the MCP listener's counterpart to REST's
// maxRequestSubmitBody (internal/api/request_submit.go): the same memory guard,
// sized for the largest payload a tool actually accepts rather than for a
// submission.
//
// The number is domain.MaxArtifactBytes*2, the bound REST's own artifact route
// already uses for the same payload (internal/api/artifacts.go). The largest
// valid JSON-RPC on this listener is amp_publish_artifact: its content is capped
// at domain.MaxArtifactBytes (10 MiB), which is at most ~13.4 MiB as
// content_base64 plus the envelope. Every other tool is far smaller — the
// submission tool's own domain bounds (subject 200 runes, input_brief 20000,
// metadata 50 keys of 1000 characters) top out around 75 KB — so a bound that
// fits a maximum artifact fits every AMP tool. 256 KiB (REST's submission
// bound) would have refused publishing any mockup over a quarter of that size.
//
// It is a bound, not a promise the whole domain range is reachable: a 10 MiB
// text artifact whose every byte needs JSON escaping can still inflate past 2x
// and be refused here. That is the same trade REST's artifact route makes, and
// the refusal is client-fixable (see limitMCPBody) rather than a 5xx.
const maxMCPRequestBody = domain.MaxArtifactBytes * 2

// mcpHTTPConfig is everything the public MCP listener needs beyond the
// MCP server itself.
type mcpHTTPConfig struct {
	// Harness, when set, serves /harness/v1/ (remote-control protocol 8.5.3,
	// AMP #6268) behind the same verifier as /mcp.
	Harness http.Handler
	// PublicURL is the canonical MCP resource URL (RFC 8707/9728), e.g.
	// https://amp.example.com/mcp.
	PublicURL string
	// OAuthURL is the authorization server advertised in protected
	// resource metadata (the amp-mcpoauth broker).
	OAuthURL string
	// Scopes advertised in protected resource metadata and in the
	// WWW-Authenticate challenge.
	Scopes []string
	// AllowedOrigins is the set of browser origins allowed to call the
	// endpoint. Requests without an Origin header (every non-browser MCP
	// client) are always allowed; requests with any other Origin get 403.
	// Empty means "localhost origins only".
	AllowedOrigins []string
}

// newMCPServer builds the MCP protocol server with every AMP tool
// registered. It speaks both the legacy initialize/session protocol
// (2025-11-25 and earlier) and the stateless 2026-07-28 protocol; mcp-go
// picks the era per request.
func newMCPServer(h *mcp.Server) *mcpserver.MCPServer {
	opts := append([]mcpserver.ServerOption{
		mcpserver.WithToolCapabilities(false),
		mcpserver.WithInstructions(mcp.Instructions),
		// The tool list depends on who's asking (admin and person-only tools).
		mcpserver.WithMethodCacheHints(mcpgo.MethodToolsList, toolsListCacheTTLMs, mcpgo.CacheScopePrivate),
	}, h.ServerOptions()...)
	srv := mcpserver.NewMCPServer("amp-api", "2.0.0", opts...)
	h.Register(srv)
	return srv
}

// newMCPHTTPHandler builds the full public MCP listener: protected resource
// metadata, origin validation, CORS, bearer auth, and the Streamable HTTP
// transport. main() and the transport tests share this so the tests
// exercise exactly what ships.
func newMCPHTTPHandler(srv *mcpserver.MCPServer, verifier *auth.Verifier, cfg mcpHTTPConfig) http.Handler {
	streamable := mcpserver.NewStreamableHTTPServer(srv)

	mux := http.NewServeMux()
	mux.HandleFunc("/.well-known/oauth-protected-resource", func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("Content-Type", "application/json")
		_ = json.NewEncoder(w).Encode(map[string]any{
			"resource":                 cfg.PublicURL,
			"authorization_servers":    []string{cfg.OAuthURL},
			"scopes_supported":         cfg.Scopes,
			"bearer_methods_supported": []string{"header"},
			"resource_name":            "AMP",
		})
	})
	mux.Handle("/", verifier.Middleware(limitMCPBody(streamable)))
	if cfg.Harness != nil {
		// Its own body limits (8 KiB); the MCP JSON-RPC limit doesn't apply.
		mux.Handle("/harness/v1/", verifier.Middleware(cfg.Harness))
	}

	c := cors.New(cors.Options{
		AllowOriginFunc: newOriginMatcher(cfg.AllowedOrigins),
		AllowedMethods:  []string{http.MethodGet, http.MethodPost, http.MethodDelete, http.MethodOptions},
		AllowedHeaders: []string{
			"Content-Type", "Accept", "Authorization", "Last-Event-ID",
			// legacy (2025-11-25 and earlier) session header
			"Mcp-Session-Id",
			// 2026-07-28 request metadata headers (SEP-2243)
			"MCP-Protocol-Version", "Mcp-Method", "Mcp-Name",
		},
		ExposedHeaders: []string{"Mcp-Session-Id", "WWW-Authenticate"},
	})
	return originGuard(newOriginMatcher(cfg.AllowedOrigins), c.Handler(mux))
}

// limitMCPBody caps the bytes mcp-go may buffer off the wire. Without it the
// Streamable HTTP transport does io.ReadAll(r.Body) with no limit (mcp-go v1.3.0
// has no request-body-size ServerOption; WithToolResultSizeLimit bounds results,
// not requests), so any AMP credential — including a submit-only scoped token,
// whose scope narrows tools and not bytes — could force an arbitrarily large
// allocation before the JSON-RPC decode.
//
// What a caller sees when the bound trips: mcp-go's own body-read error path
// answers HTTP 400 with a JSON-RPC PARSE_ERROR (-32700) naming the read failure,
// so the refusal is a clean, client-fixable 4xx. handlePost — and so every tool,
// including amp_submit_request — never runs: nothing is invoked, nothing is
// written.
//
// It sits INSIDE the bearer verifier (see newMCPHTTPHandler), so auth is still
// decided first and without reading the body, exactly REST's order.
func limitMCPBody(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		// Only POST carries a request body; GET (the SSE stream) and DELETE do not.
		if r.Method == http.MethodPost && r.Body != nil {
			r2 := *r
			r2.Body = http.MaxBytesReader(w, r.Body, maxMCPRequestBody)
			r = &r2
		}
		next.ServeHTTP(w, r)
	})
}

// originGuard enforces the Streamable HTTP rule that servers MUST validate
// Origin and answer 403 when it is present and not allowed (DNS-rebinding
// protection). CORS alone only stops the browser from reading the
// response; it does not stop the request from executing.
func originGuard(allowed func(string) bool, next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if origin := r.Header.Get("Origin"); origin != "" && !allowed(origin) {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusForbidden)
			fmt.Fprint(w, `{"jsonrpc":"2.0","error":{"code":-32600,"message":"origin not allowed"}}`)
			return
		}
		next.ServeHTTP(w, r)
	})
}

// newOriginMatcher returns a predicate for allowed browser origins. With no
// configured origins only loopback origins (local dev tools such as the MCP
// Inspector) are allowed.
func newOriginMatcher(allowed []string) func(string) bool {
	set := map[string]bool{}
	for _, o := range allowed {
		if o = strings.TrimRight(strings.TrimSpace(o), "/"); o != "" {
			set[strings.ToLower(o)] = true
		}
	}
	return func(origin string) bool {
		if set[strings.ToLower(origin)] {
			return true
		}
		if len(set) > 0 {
			return false
		}
		u, err := url.Parse(origin)
		if err != nil {
			return false
		}
		switch u.Hostname() {
		case "localhost", "127.0.0.1", "::1":
			return true
		}
		return false
	}
}

// splitList splits a comma-separated env value, dropping empty entries.
func splitList(s string) []string {
	var out []string
	for _, p := range strings.Split(s, ",") {
		if p = strings.TrimSpace(p); p != "" {
			out = append(out, p)
		}
	}
	return out
}

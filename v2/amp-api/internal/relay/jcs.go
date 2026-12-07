package relay

// Canonical JSON (protocol.md 3.3) lives in internal/rcsig, which amp-api
// shares (it verifies the 8.5 proofs and doesn't link the relay).

import "github.com/simstech/amp-api/internal/rcsig"

// parseStrict parses one JSON value under the protocol profile
// (rcsig.ParseStrict).
func parseStrict(data []byte) (any, error) { return rcsig.ParseStrict(data) }

// canonical appends the JCS form of v to dst (rcsig.Canonical).
func canonical(dst []byte, v any) []byte { return rcsig.Canonical(dst, v) }

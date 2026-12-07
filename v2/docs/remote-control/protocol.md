# AMP remote control: wire protocol v1 (M1)

**Status:** contract for milestone M1 (epic 165, story 402). Ticket #2369. Written 2026-10-25. Session limits
amended by #2424 (2026-10-26): no idle limit or lifetime by default (section 12.5). The harness's outage cap and
resync added by #2438 (2026-10-26, section 11). History from the harness (snapshot on attach, `history` /
`history_page`) added within v1 by #6245 (2026-12-06, section 6.6). Remote slash commands, answers to ticket
questions, attachments (`commands`, `slash`, `answer`, `attach`) and `stop` stopping a compaction added within v1
by #6249 (2026-12-06, section 5.9). Agent tokens for a harness without a browser login (8.4), device approval in
the AMP web UI (7.8, 8.5) and a daemon that keeps its harness and session identity across restarts (12.6) added
within v1 by #6251 (2026-12-06).
**Implemented by:** the Rust harness (`v2/harness`), the Go relay service amp-relay (`v2/amp-api/cmd/relay`,
its own binary, image and Deployment since #2387; the code is shared in the `v2/amp-api` module) and the
TypeScript web app (`v2/ui`). All three test suites load the shared vectors in
[`v2/testdata/remote-control/`](../../testdata/remote-control/README.md).

**Design sources:** the KB docs `decisions/harness-remote-control.md` (the design; user decisions D1-D3),
`discoveries/remote-control-threat-model.md` (requirements R-M1..R-M16), `discoveries/remote-control-amp-fit.md`
and `discoveries/remote-control-prior-art.md`. The six open questions in the decision doc take its
recommended answers:

1. A prompt sent while the agent is busy is **queued** as a follow-up and runs when the current run ends.
2. AMP keeps **no transcript**, only an in-memory resync buffer.
3. Only the **owner** can watch or drive a session.
4. Remote control is **off by default** at the org level (and the instance level, `relay.enabled: false`).
5. M1 is chat, Stop, tool calls and status. Questions, workers, model switching and the device list come in M2.
6. Push notifications come later (M3).

The key words MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119. Wherever this document disagrees with
the vectors, the vectors were generated from the reference checks in `gen_vectors.py`, so fix whichever one is
wrong and regenerate. Don't special-case either one.

---

## Contents

1. [Overview](#1-overview)
2. [Identifiers and encodings](#2-identifiers-and-encodings)
3. [Cryptography](#3-cryptography)
4. [The envelope](#4-the-envelope)
5. [Commands (browser to harness)](#5-commands-browser-to-harness)
6. [Events (harness to browser)](#6-events-harness-to-browser)
7. [Pairing](#7-pairing)
8. [HTTP API](#8-http-api)
9. [Error and refusal codes](#9-error-and-refusal-codes)
10. [Limits and timeouts](#10-limits-and-timeouts)
11. [Buffering, resume and presence](#11-buffering-resume-and-presence)
12. [Session lifecycle, policy and audit](#12-session-lifecycle-policy-and-audit)
13. [Versioning and compatibility](#13-versioning-and-compatibility)
14. [Sequence diagrams](#14-sequence-diagrams)
15. [Notes for implementers](#15-notes-for-implementers)
16. [Test vectors](#16-test-vectors)

---

## 1. Overview

```mermaid
flowchart LR
  B[Browser / phone<br/>amp-ui /sessions/:id<br/>non-extractable P-256 device key] -- "GET /api/sessions/:id/events (SSE)<br/>POST /api/sessions/:id/commands" --> R
  R[amp-relay<br/>owner authz, registry,<br/>in-memory buffer, audit] -- "GET /relay/v1/sessions/:id/commands (SSE)" --> H
  H[amp-harness on the laptop<br/>P-256 harness key in keychain<br/>verifies commands, signs events] -- "POST /relay/v1/sessions/:id/events" --> R
```

- **Transport:** HTTPS only. Server-sent events (SSE) carry streams, and POST carries sends, on both legs.
  There is no WebSocket and no listening socket on the laptop (R-M1).
- **Two legs:**
  - **Harness leg** `/relay/v1/...`: bearer auth. Envoy runs it with ext_authz off, and amp-relay verifies the
    token itself, with the same MCP-audience verifier amp-api uses for `/mcp`.
  - **Browser leg** `/api/sessions/...`: the normal oauth2-proxy cookie through Envoy ext_authz. Every call
    requires a person in the web UI (`Channel == ui`).
- **amp-api (#6251)** holds what the relay must not be able to forge: agent tokens (8.4), the harnesses' public keys
  and device approvals (7.8, 8.5). The harness reaches it on `/harness/v1/...` with its own credential; the browser
  on `/api/agent-tokens` and `/api/remote/...` with the cookie.
- **End-to-end authentication, not end-to-end encryption.** The browser signs every command with a key that the
  harness pinned during a pairing confirmed at the laptop, or approved by the owner in the AMP web UI (7.8). The harness signs every event with its own key, which
  the browser pinned from the pairing link. The relay can read the traffic, because it is TLS only, but it cannot
  forge, change or replay anything.
- **The relay never stores payloads.** Events live only in a bounded in-memory buffer (section 11). Logs and
  audit rows hold metadata only (D3). The only members of a harness event the relay writes to Postgres are the
  status's `model`, `ticket_id` and `ticket_name` (section 6.3), for the session list (section 8.3).

## 2. Identifiers and encodings

`b64u` means base64url (RFC 4648 section 5) **without padding**. Decoders MUST reject padding characters and
non-canonical trailing bits. In Go that is `base64.RawURLEncoding.Strict()`; in Rust, the `base64` crate's
`URL_SAFE_NO_PAD`; in TS, a strict decoder (`Uint8Array.fromBase64(s, {alphabet: 'base64url', lastChunkHandling: 'strict'})`
or an equivalent check).

| Name | Format | Example / notes |
|---|---|---|
| `session_id` | `rs_` + b64u(16 random bytes): 25 chars, `^rs_[A-Za-z0-9_-]{22}$` | Minted by the relay at registration. Unguessable, but **not** a bearer secret: authz never relies on it. |
| `harness_id` | Fingerprint of the harness public key (below), 43 chars | Stable for one harness install. |
| `device_id` | Fingerprint of the device (browser) public key, 43 chars | Stable for one browser profile on one AMP origin. |
| Fingerprint | b64u(SHA-256(public key raw bytes)), 43 chars | Self-certifying: a receiver MUST check `fp(pub) == id` wherever it learns a key. |
| Display fingerprint | The first 8 bytes of SHA-256(raw pub), upper-case hex, in groups of 4 joined by `-` | `29CA-E6B5-00C2-66CB` (`harness-1` in `keys.json`). For people only. |
| Public key ("raw") | 65-byte uncompressed SEC1 point `0x04 ‖ X ‖ Y`, carried as b64u (87 chars) | WebCrypto `exportKey('raw')`; Go `ecdsa.ParseUncompressedPublicKey` (Go 1.25+); Rust `p256::PublicKey::from_sec1_bytes`. Compressed points MUST be rejected. |
| `nonce` | b64u(16 random bytes), 22 chars | A CSPRNG for every envelope. |
| `seq` | Integer, 1 ≤ seq ≤ 2^53−1 | Section 5.3 (commands) and 6.1 (events). |
| `ts`, `*_ms` | Integer Unix time in **milliseconds** | |
| `*_s` | Integer seconds | |
| Pairing secret | 32 random bytes, b64u (43 chars) | Lives only in the link fragment and in harness memory. |
| `pairing_id` | b64u(SHA-256(`"amp-rc/1 pairing-id\n"` ‖ secret)[0..16]), 22 chars | Lets the relay count tries without knowing the secret. |
| `connect_token` | `rct_` + b64u(32 random bytes) | Opaque. Stored hashed (SHA-256) by the relay. Never logged; log a prefix only. |
| Agent token | `aat_` + b64u(32 random bytes), 47 chars | #6251, 8.4. A bearer secret: stored hashed (SHA-256) by amp-api in `api_tokens`, shown once, never logged (prefix only). |
| `request_id` | b64u(16 random bytes), 22 chars | #6251, 7.8. A device request's id, chosen by the browser; the `pair_result` for it carries it as `pairing_id`. |
| `prompt_id`, `message_id`, `run_id` | Harness-chosen strings ≤ 64 chars, `^[A-Za-z0-9_-]+$` | For example `p_12`, `msg_7`, `run_3`. |
| `client_msg_id` | Browser-chosen, `^[A-Za-z0-9_-]{1,64}$` | Correlates the UI's optimistic message with its `ack`. |

All JSON is UTF-8. Section 3.3 sets the profile every envelope must follow.

## 3. Cryptography

### 3.1 Algorithms

| Use | Algorithm |
|---|---|
| Signatures, both directions | **ECDSA over P-256 with SHA-256**, `alg: "ES256"`. The signature is IEEE P1363 `r ‖ s` (64 bytes, each half big-endian and left-padded to 32 bytes), carried as b64u (86 chars). It is **not** DER. |
| Fingerprints | SHA-256 |
| Pairing MAC | HMAC-SHA256 with a key from HKDF-SHA256 (RFC 5869) |
| Short authentication string (SAS) | HMAC-SHA256 with a key from HKDF-SHA256, reduced to 8 decimal digits |

**Browser key.** A WebCrypto `{name: "ECDSA", namedCurve: "P-256"}` key pair generated with
`extractable: false` and usages `["sign", "verify"]`. The `CryptoKeyPair` is stored in IndexedDB (structured
clone keeps it non-extractable). One device key per browser profile per AMP origin, reused across sessions and
harnesses. The public key is always exportable: `exportKey('raw', publicKey)` gives the 65 bytes.

**Harness key: also ECDSA P-256.** One key per harness install. The private key is kept in the OS keychain
(the keyring crate the harness already uses for OAuth), as the 32-byte scalar or PKCS#8. The reasons:

1. **The browser must verify harness signatures with WebCrypto.** ECDSA P-256 verification is in every
   WebCrypto implementation the AMP UI targets. Ed25519 in WebCrypto is recent (Chrome 137, Firefox 129,
   Safari 17) and absent on older iOS. A pure-JS fallback would add a dependency to the page whose script
   integrity matters most (T-UI-4).
2. **One algorithm everywhere.** All three codebases implement and test a single signature scheme against a
   single vector set. Go needs nothing beyond the standard library (`crypto/ecdsa`, `crypto/elliptic`).
3. **Forward path to E2E (R-L1).** Optional encryption later is ECDH(P-256) + HKDF + AES-256-GCM over the keys
   both sides already pinned. Both keys must be P-256 for that.
4. **Rust support is mature.** Use the RustCrypto `p256` crate (features `ecdsa`, `sha256`): its
   `ecdsa::Signature` is exactly the 64-byte P1363 form, and it verifies high-S signatures (see 3.4). The `ring`
   and `aws-lc-rs` crates already in the tree through rustls also work (`ECDSA_P256_SHA256_FIXED`). `p256` is
   recommended because it imports a raw scalar from the keychain directly and needs no PKCS#8 wrapper.

### 3.2 Domain-separated signing input

The bytes that are signed are a fixed ASCII prefix followed by the JCS canonical form (section 3.3):

| What | Signing input (bytes) |
|---|---|
| Envelope (command or event) | `"amp-rc/1 envelope\n"` ‖ UTF-8(JCS(envelope **without** the `sig` member)) |
| Pairing request | `"amp-rc/1 pair-request\n"` ‖ UTF-8(JCS(request object)) |
| Token refresh proof (8.2) | `"amp-rc/1 token\n"` ‖ UTF-8(JCS(proof **without** the `sig` member)) |
| Device request (7.8.2, #6251) | `"amp-rc/1 device-request\n"` ‖ UTF-8(JCS(request object)) |
| Harness identity proof (8.5.1, #6251) | `"amp-rc/1 harness\n"` ‖ UTF-8(JCS(proof **without** the `sig` member)) |
| Keyboard device decision (8.5.3, #6307) | `"amp-rc/1 device-decision\n"` ‖ UTF-8(JCS(proof **without** the `sig` member)) |
| Device request result (8.5.3, #6322) | `"amp-rc/1 device-result\n"` ‖ UTF-8(JCS(proof **without** the `sig` member)) |

The prefixes end in one LF (0x0A) byte. The signer computes ECDSA-SHA256 over the whole signing input. The
WebCrypto, Go and Rust APIs hash internally, so pass them the signing input, not its hash. Go's `ecdsa.Verify`
takes the hash: `sha256.Sum256(input)`.

Example signing input (from `commands.json`, vector `prompt_valid`, wrapped here for readability):

```
amp-rc/1 envelope
{"alg":"ES256","body":{"client_msg_id":"m-01","text":"run the tests and tell me what fails"},"device_id":"X5Pp2GXb6NEr3Jh05qAy4qnPP9oOBKhSltxS5yIPExs",...,"v":1}
```

### 3.3 Canonical JSON: RFC 8785 (JCS) under the protocol's I-JSON profile

Signatures cover **JCS of the parsed value, never the received bytes.** A receiver parses the wire text,
removes `sig`, canonicalizes and verifies. Every envelope, and every pairing request, MUST satisfy this profile.
A receiver that finds a violation answers `malformed`.

- **Numbers are integers only**, with |n| ≤ 2^53−1. A number token with a fraction or an exponent (`1.0`,
  `1e3`) is malformed, and so are `NaN` and `Infinity`. **So no floats appear anywhere in signed content.**
  Money is an integer count of micro-USD (`cost_usd_micros`), percentages are integers, and arbitrary JSON from
  the model (tool arguments) travels as a **string** (`arguments_json`).
- **No duplicate object keys.**
- **No lone surrogates** in strings or keys.
- **JCS output.** No whitespace. Object members are sorted by their keys' **UTF-16 code units** (not code
  points; the `jcs.json` vector proves the difference). Strings are escaped exactly as ECMAScript's
  `JSON.stringify` escapes them: `\"`, `\\`, `\b`, `\f`, `\n`, `\r`, `\t`, other code points below U+0020 as
  `\u00XX` with **lower-case** hex, and everything else (including U+007F, U+2028, U+2029 and non-ASCII) as raw
  UTF-8. Integers are written in plain decimal.

Per language:

- **TS:** `JSON.parse`, then a recursive canonicalizer: `Object.keys(o).sort()` (the default JS sort is by
  UTF-16 code units, which is exactly right), `JSON.stringify` for strings, and `Number.isSafeInteger` for every
  number. `JSON.parse` can't see duplicate keys or tell `1.0` from `1`. That is acceptable only on the browser,
  which verifies harness events: the harness never emits either, and a relay that injects them changes nothing,
  because each side verifies and uses the same parsed value. The browser MUST still reject non-safe-integer
  numbers and lone surrogates.
- **Go:** **not `encoding/json`.** It escapes U+2028/U+2029 (and `<`, `>`, `&` unless told otherwise), so its
  output is not JCS. Use a JCS library (for example `github.com/gowebpki/jcs`), or write a canonicalizer over a
  `json.Decoder` with `UseNumber()`, rejecting duplicate keys and any `json.Number` containing `.`, `e` or `E`.
- **Rust:** `serde_jcs` over a `serde_json::Value`, or a small canonicalizer. Parse with a duplicate-key check
  (derive structs with `#[serde(deny_unknown_fields)]`, which also rejects duplicate fields) and reject
  `Number::is_f64()`.

### 3.4 Verification rules

- Verify with the public key that is **pinned** for the claimed id: the device pins the harness holds (section 7.7),
  or the harness pin the browser holds. Never verify with a key that came from the relay, except when the key's
  fingerprint equals an id the receiver already trusts.
- A signature that doesn't decode to exactly 64 bytes, or with r or s outside [1, n−1], is `bad_signature`.
- **Accept high-S signatures.** WebCrypto doesn't normalize s, so about half of browser signatures have s > n/2.
  A verifier MUST NOT require low-S. (RustCrypto's `k256` normalizes; `p256` does not. Don't copy secp256k1
  habits.) Replay protection never depends on signature uniqueness: it is `seq` plus `nonce`.
- Sign with a random or hedged nonce in production (WebCrypto always does). The vectors use RFC 6979 only so
  that they are reproducible.

## 4. The envelope

Every command and every event is one JSON object with **exactly** these 11 members. A missing or extra
top-level member makes it `malformed`.

| Field | Type | Command (browser → harness) | Event (harness → browser) |
|---|---|---|---|
| `v` | integer | `1` | `1` |
| `alg` | string | `"ES256"` | `"ES256"` |
| `session_id` | string | The target session | The source session |
| `harness_id` | string | The pinned harness's fingerprint | The signing harness's fingerprint |
| `device_id` | string or null | The signing device's fingerprint | `null` for broadcast events. For `ack`, `refused`, `pair_result` and `history_page`, the `device_id` the result is for. |
| `seq` | integer | Section 5.3 | Section 6.1 |
| `ts` | integer, ms | The sender's clock when signing | The sender's clock when signing |
| `nonce` | string | 16 random bytes, b64u | 16 random bytes, b64u |
| `op` | string | `prompt`, `stop`, `detach` (section 5.1); `history` (6.6), `slash`, `answer`, `attach` (5.9) when advertised | `hello`, `status`, `chat_event`, `ack`, `refused`, `pair_result`, `bye` (section 6.2); `history_page` (6.6); `commands` (5.9.1) |
| `body` | object | Per op, **unknown fields refused** | Per op, **unknown fields ignored** |
| `sig` | string | Signed by the device key | Signed by the harness key |

Example (a prompt as the wire may carry it; member order on the wire doesn't matter):

```json
{
  "v": 1, "alg": "ES256",
  "session_id": "rs_YIL0d-r7J-AHLPpZ00o2bA",
  "harness_id": "KcrmtQDCZstbc69koLwXJWQvwvQbZAufZBMxCffV6DY",
  "device_id": "X5Pp2GXb6NEr3Jh05qAy4qnPP9oOBKhSltxS5yIPExs",
  "seq": 1792948798500, "ts": 1792948798500, "nonce": "dPTjCr8zMqrmOeC3G1VLhA",
  "op": "prompt",
  "body": {"text": "run the tests and tell me what fails", "client_msg_id": "m-01"},
  "sig": "<86 chars>"
}
```

## 5. Commands (browser to harness)

### 5.1 The M1 allowlist (closed)

| `op` | `body` (exactly these members) | Harness action | `ack.result` |
|---|---|---|---|
| `prompt` | `text`: string, 1..49152 UTF-8 bytes, not whitespace-only. `client_msg_id`: string per section 2. | **Idle:** starts a run with `text` as the user turn. **Busy:** appends it to the follow-up queue (section 5.4). The text is **always literal**: a leading `/` is never a slash command (R-M6, T-H-2). The harness tags the turn `[remote: <device name>]` in its local transcript and in the model context (R-M16). | `started` or `queued` |
| `stop` | `{}` | Aborts the running turn, or else a compaction in progress, or else the plan-approval wait, as Esc / `/stop` do (5.9.6, #6249), and **clears the follow-up queue**. Background (launched) workers keep running (AMP #2858); in await mode the turn's workers stop with it. Always allowed while the session is live, never rate limited below 120/min. | `done` |
| `detach` | `{}` | Ends remote control for this session, as `/remote off` does. The local session keeps running. The harness sends `bye {reason: "detached"}` and `DELETE`s the relay session. | `done` |

**Reserved names.** A v1 M1 harness MUST refuse these with `unknown_op`. They are listed so that nobody reuses
them with another meaning: `stop_worker`, `answer` (defined by #6249, 5.9.4), `set_model`, `cancel_queued` (M2); `approve_tool` (only if
an ask path ever exists, R-S9). Anything not in the table above is refused with `unknown_op`. That includes every
local-only action: config, providers and keys, MCP and repo trust, `/server`, `/open`, pairing, timeouts,
policy and plan approval.

A harness that supports more ops later advertises them in `hello.body.ops` (section 6.3). A browser MUST NOT send
an op that the session's latest `hello.ops` doesn't list. The first such op is `history` (#6245, section 6.6.3):
read-only, answered by a `history_page` event instead of an `ack`. Then `slash`, `answer` and `attach` (#6249,
section 5.9), which also add the `attachments` member to `prompt` when `attach` is advertised (5.9.5).

### 5.2 Command results

The relay's `202` only means "forwarded". The harness's verdict arrives on the event stream as an `ack` or a
`refused` event whose `body.ref` is `{device_id, seq}` of the command. The UI SHOULD show "no answer from the
laptop" if neither arrives within 10 s.

### 5.3 `seq` for commands

- The scope is per `(session_id, device_id)`. The harness keeps `last_seq[device_id]` for the session, starting at 0.
- A command is accepted only if `seq > last_seq`. After a successful signature, ts and nonce check, the harness
  sets `last_seq = seq` and records the nonce **before** the op and body checks (section 5.6, step 11). A command
  refused for `unknown_op` or `invalid_body` can therefore never be replayed either.
- **Browser rule:** `seq = max(last_sent + 1, Date.now())`. Clock-based values survive page reloads without
  storage. With several tabs on one device, a collision makes the harness answer `refused {code:
  "seq_not_increasing", last_seq}`. The tab may then re-sign **once** with `seq = last_seq + 1`, a fresh nonce
  and a fresh `ts`. That is a new command, not a replay.

### 5.4 Follow-up queue (open question 1)

- The harness keeps at most **5** queued prompts per session. A 6th is refused with `queue_full`.
- Queued prompts run in order, each as a new run, when the current run ends with any outcome other than one
  caused by `stop`.
- `stop` (remote or local Esc / `/abort`) clears the queue.
- Every change sends a `chat_event` of type `queue` (section 6.4), so every viewer can show "queued (2)".
- A queued prompt is announced as `user_message` only when it starts, so the transcript order is the order of
  execution.
- A prompt typed on the laptop while a run is busy is queued too (AMP #2889), in the TUI's own queue with the
  same rules: at most 5, one new run per run end, in order, and cleared by `stop` / Esc. The TUI shows it as
  "queued #N · runs after this reply" and counts it on the spinner line; it is not part of the `queue` event.
  At a run end the laptop's queue goes first, then this one, one prompt per run end.
- A run ends when the manager's reply ends. Since AMP #2837 the chat launches workers in the background, so a
  turn that dispatched workers ends (and the queue moves on) without waiting for them.

### 5.5 Nonce cache and timestamps

- **Command `ts` window:** |ts − now| ≤ 60 000 ms, measured with the receiver's clock, inclusive.
- The harness keeps every nonce it has accepted for the session for at least **120 s** (twice the window), with
  room for at least 10 000 entries. A nonce older than 120 s may be evicted, because its `ts` can't pass the
  window any more.
- The relay MAY keep its own nonce cache. The harness's cache is the one that matters.

### 5.6 Harness command check (normative order)

Exactly one refusal code results, the first check that fails. The vectors in `commands.json` depend on this order.

1. Size of the received text > 65 536 bytes → `too_large`
2. Not a JSON object under section 3.3, or not exactly the 11 envelope members with the right types → `malformed`
3. `v != 1` → `unsupported_version`
4. `alg != "ES256"` → `unsupported_alg`
5. `session_id` isn't this session → `wrong_session`
6. `harness_id` isn't this harness → `wrong_harness`
7. `device_id` isn't pinned, or its pin belongs to another AMP user → `unknown_device`
8. The pin has expired (`pinned_until_ms <= now`) → `device_expired`
9. The signature fails, using the pinned key → `bad_signature`
10. |ts − now| > 60 000 → `stale_ts`
11. The nonce is in the cache → `replayed_nonce`. Then `seq <= last_seq[device_id]` → `seq_not_increasing`.
    **Then commit:** record the nonce and set `last_seq`.
12. `op` isn't on the allowlist → `unknown_op`
13. `body` doesn't match the op's schema exactly → `invalid_body`
14. The rate limit is exceeded (section 10) → `rate_limited`; a full queue → `queue_full`
15. The op's own state checks, in the order its section lists them: `slash` (5.9.2), `answer` (5.9.4),
    `attach` and `prompt.attachments` (5.9.5), `history` (6.6.3)
16. Accept: act, then send an `ack` (or, for `history`, a `history_page`; for a middle `attach` chunk, nothing).

For codes from step 2 onwards, the harness sends a `refused` event when it could parse `device_id` and `seq`
(`ref` is null otherwise). It writes a local log line with no payload. It MAY rate-limit `refused` events to
one per second per device.

### 5.7 Browser event check (normative order)

1. Size > 1 048 576 bytes → `too_large`
2. Malformed under section 3.3 or the envelope shape → `malformed`
3. `v != 1` → `unsupported_version`. The UI shows "This laptop runs a newer harness; update AMP" and stops
   applying events.
4. `alg != "ES256"` → `unsupported_alg`
5. `session_id` isn't the session being viewed → `wrong_session`
6. `harness_id` isn't the pinned harness's id → `wrong_harness`
7. The signature fails with the pinned harness key → `bad_signature`
8. `seq <= last_applied_seq` → `duplicate`: drop it **silently** (this is normal after a reconnect). One exception,
   the **seq reset** (#6304): a `hello` with `seq <= last_applied_seq` whose envelope `ts` is later than
   `last_applied_ts` (the `ts` of the newest event this page applied). This means the harness's counter went back
   (a daemon that lost its state, 12.6), and without the reset the page would drop everything from then on. The
   browser sets `last_applied_seq = seq - 1` and goes on to step 9. After applying the `hello`, it resyncs as on
   `events_dropped` (section 11): it clears the open run and, when the harness advertises `history`, asks for a
   fresh latest page (6.6.4). The `ts` test keeps a relay from forcing a reset by replaying an old `hello`.
9. Unknown `op` → `ignored_unknown_op`: advance `last_applied_seq` (and `last_applied_ts`) but don't render
10. Apply the event, and set `last_applied_seq = seq` and `last_applied_ts = ts`

**Events have no `ts` window and no nonce check.** A reconnect can legitimately replay buffered events up to
10 minutes old. Replay is prevented by the `session_id` binding and `seq`. Snapshot frames (section 8.4,
`event: snapshot`) go through steps 1-7 only and **don't** move `last_applied_seq`.

A rejection at steps 2-7 is a security event: the UI shows a red "Untrusted data from the relay was dropped"
notice and never renders the payload.

### 5.8 Relay checks on `POST /api/sessions/:id/commands`

The relay is not trusted, but it filters early so that junk never reaches the laptop and refusals get audited.
It MUST check steps 1-10 of section 5.6, using the device keys it learned from `pair_result` events (section 7.6).
It MUST NOT change the command. It forwards the received bytes after `json.Compact` (whitespace removed,
everything else byte-identical) as one SSE `data:` line. It doesn't check `seq` or `nonce`, and it doesn't check
the op body beyond the size limits and the per-op rate limits.

### 5.9 Slash commands, answers and attachments (#6249)

Three command ops and one event op that bring the remote page closer to the TUI (KB
`discoveries/remote-control-tui-input-inventory.md`) and to Claude Code's Remote Control (KB
`discoveries/remote-control-claude-code-remote-control.md`). They are additive within v1 (section 13), exactly like
`history` (6.6): a harness that has them lists `slash`, `answer` and `attach` in `hello.ops`, and a browser MUST
NOT send one the session's latest `hello.ops` doesn't list. With an older harness the page keeps today's
behaviour: a typed `/…` is sent as prompt text, and there are no answers or attachments.

A harness that supports all of them advertises
`"ops": ["prompt", "stop", "detach", "history", "slash", "answer", "attach"]`. Each one is advertised on its own;
a harness MAY ship them one at a time.

#### 5.9.1 The `commands` event: what the browser may run

| `op` | `device_id` | `body` |
|---|---|---|
| `commands` | null | `{commands: [{name, usage, summary, args: "none"\|"optional"\|"required"}], local_only: [name]}` |

- `commands`: the slash commands this harness runs for a remote device, a subset of the remote-safe allowlist
  (5.9.3). `name` is without the `/` (`compact`), `^[a-z][a-z0-9_-]{0,31}$`. `usage` (≤ 80 chars, e.g.
  `/compact [instructions]`) and `summary` (≤ 120 chars) are display text for the browser's `/` menu and its
  `/help`. `args` says whether the command takes an argument remotely.
- `local_only`: the names of the TUI's commands that are local-only (5.9.3), so the browser can say "`/connect`
  works only at the laptop" instead of sending it. Display only: the harness refuses them anyway.
- At most 64 entries in each list. Unknown members are ignored as for every event.
- **When.** The harness sends `commands` right after every `hello` (every connection of the command stream) and
  again whenever the list changes (for example after `/reload`). A harness that advertises `slash` MUST send it.
- **The relay keeps the latest `commands` in the snapshot slot**, next to `hello` and `status` (section 11), and
  sends it in the `snapshot` frame after them (8.3), so an attaching viewer always has it. It is still a normal
  event in the ring too. The browser treats an older `commands` like an older `status` (ignored, section 15).
- A browser MUST NOT send `slash` for a name that isn't in its latest `commands.commands`. It runs `/help` itself
  from the list, and it maps a typed `/stop` or `/abort` to the `stop` op (never `slash`). Anything else that
  starts with `/` and isn't listed: the browser tells the person it is local-only or unknown, and offers to send
  the text as a plain prompt instead (a prompt's text is always literal, 5.1).

#### 5.9.2 The `slash` command

| `op` | `body` (exactly these members) | Harness action | `ack.result` |
|---|---|---|---|
| `slash` | `name`: string per 5.9.1. `args`: string or `null`, ≤ 4096 UTF-8 bytes; for every command but `compact` ≤ 256 bytes with no line break. | Runs the command through the same handler as typed in the TUI (`Shell::command`), within the rules of 5.9.3, with its text output captured instead of drawn in a panel. | `done` (`output` set for commands that print), or `started` for `compact` |

- **The closed set.** The harness runs only commands that are on the remote-safe allowlist **of this document**
  (5.9.3) and in its own `commands` event, with the argument forms the table allows. Adding a command to the TUI
  never makes it remote; adding it here does. Everything else is refused: `local_only` for a command or argument
  form listed as local-only, `unknown_command` for any other name.
- **Output.** A command that prints (the TUI shows a panel or notice) answers with `ack {result: "done", output}`,
  where `output` is the same text as plain text: ≤ 16 KiB (cut on a UTF-8 boundary, ending in `…` when cut),
  redacted before it is cut (R-M11), rendered as untrusted text (R-M10), no ANSI codes. `ack.output` is a member
  added to `ack` within v1 (6.2): `null` for every other ack. The browser shows it only to the device the ack is
  for, under the command it ran.
- **Effects** show up as the usual events for every viewer: `status` (model, ticket, project), `compaction`
  chat events, `worker_status`. The harness also tells every viewer and the TUI what ran: a `chat_event`
  `notice {level: "info", code: "remote_slash", text: "/<name> <args, first 80 chars> (from <device name>)"}`.
- **Busy.** The commands marked "idle only" in 5.9.3 are refused with `busy` while a run or a compaction is in
  progress. The browser may offer to retry after the run ends; the harness never queues a slash command.
- **Failure.** A command that ran but failed (an AMP call refused, a model id that doesn't exist) is still an
  `ack {result: "done"}`, with the TUI's error text as `output`, as typed. `invalid_args` is only for an argument
  the table doesn't allow.

#### 5.9.3 The remote-safe allowlist

Picked from the TUI's 25 commands (`amp-tui/src/slash.rs`, inventory section 5). The test for **remote-safe**:
the command acts on this chat session or reads state, the same as a prompt to the manager could; it doesn't
change who or what is trusted, doesn't touch secrets or the laptop's own config, and doesn't end or swap the
local chat.

| Command | Remote argument forms | Remote effect | Idle only |
|---|---|---|---|
| `compact` | none, or instructions (≤ 4096 bytes, may hold line breaks) | Summarizes older turns as typed: `compaction {active: true, manual: true}` … `{active: false}`. `ack {result: "started"}` | yes |
| `usage` | none | `output`: tokens, cost and compaction info, as `/usage` | no |
| `model` | none; `roles`; `<provider>/<model>` | none: `output` lists the models this chat can switch to (the picker's rows as text). `roles`: `output` lists the role models, read-only. `<provider>/<model>`: switches **this chat's** model, as typed; the next `status` shows it | switch: yes |
| `ticket` | none; `<id>`; `none` | Shows, switches or clears the current ticket; the next `status` shows it | no |
| `project` | none; `<id>` | Shows the project, or switches this chat to it, as typed | no |
| `workers` | none | `output`: the workers panel as text (the chips are `worker_status`) | no |
| `questions` | none | `output`: the open ticket questions as text. Answering is the `answer` op (5.9.4) | no |
| `plan` | none | `output`: plan approval state, epics and stories. Approving stays in the AMP web UI | no |
| `amp` | none | `output`: the AMP connection panel (server, user, MCP health) | no |
| `mcp` | none | `output`: MCP server health. Every action form (restart, enable, trust …) is local-only | no |
| `agents`, `skills` | none; `<name>` | `output`: the info panel as text, read-only | no |
| `reload` | none | Reloads agents, skills, models and MCP config from disk, as typed; then a new `commands` event | yes |

**Local-only** (listed in `commands.local_only`, refused with `local_only`), and why:

| Command / form | Why it stays at the laptop |
|---|---|
| `connect` | Provider keys and secrets: hidden entry at the keyboard only; secrets never cross the relay (R-M11) |
| `remote` (all forms: pair, devices, revoke, off) | Who may drive the session is decided at the laptop or in the AMP web UI, never by a device (R-M2; section 7). `detach` is the device's own way to leave |
| `server` | Switches the AMP origin the remote link itself is bound to |
| `config` (incl. `config thinking`) | The laptop's settings. The thinking display is a per-view choice the browser makes itself |
| `model <role> …` | Writes role models to the harness config (the switch above only changes this chat) |
| `mcp <action> …` | Starts, enables or trusts MCP servers: code that runs on the laptop, and repo trust (5.1) |
| `sessions` | Resumes another saved chat under every viewer; history (6.6) assumes one session file per remote session |
| `quit`, `exit`, `q` | Ends the local chat (and a 24/7 container's daemon). A device leaves with `detach` |
| `open` | Opens a browser on the laptop; the page opens AMP links itself |
| `worker`, `close`, `help`, `?` | TUI views. Worker watching from the page is a separate feature; `help` is drawn by the browser from `commands` |
| `abort`, `stop` | Not commands remotely: the browser sends the `stop` op (5.1, 5.9.6) |

#### 5.9.4 Questions and the `answer` command

**What a device can answer.** Only **ticket questions**: AMP tickets in the chat's project that a worker
blocked with a question (`amp_block_task`), the ones the TUI's `/questions` lists and answers. The harness
answers them in AMP as the session's owner, the same call the TUI's `/questions` makes.

**What stays local-only, and why:**
- **Self-management confirms** (the manager writing agents, skills or MCP config; `amp-core/src/approval.rs`):
  they widen what the agent itself can do, so they need a person at the keyboard who can read the cut detail
  (`v`), with the 750 ms arm window against type-ahead. A device signature is weaker than that today: until the
  per-prompt step-up (R-S3, section 15 "Residual risk") exists, any script on the AMP origin could sign with the
  device key. With no confirmer at the laptop (headless, or nobody answers in 120 s) the write is denied, as now.
- **Pairing y/N** (7.5): a device never approves trust for itself or another device. Decision
  `decisions/remote-control-v2-design-2026-12-06.md` section 3 moves device approval to the AMP web UI, which is
  a web UI action, not an `answer` (section 7.8, #6251).
- **Plan approval and human-ticket approval**: people approve in the AMP web UI, as for the TUI
  (`status.plan_approval` is counts only).
- **The TUI's stop-worker confirm** isn't a question: it confirms the TUI's own key action. A remote
  `stop_worker` stays reserved (5.1).
- **Tool-permission prompts** don't exist: the role policy `ask` is a deny (`approval.rs`), so there is nothing to
  forward.

**The `questions` ChatEvent** (added to 6.4) tells every viewer what is open:

| `type` | Members (besides `type`) |
|---|---|
| `questions` | `items: [{question_id, kind: "ticket_question"\|"local_confirm", answerable: boolean, task_id: integer\|null, title: string\|null, text, options: [{label, consequence: string\|null}], recommended: integer\|null, asked_at_ms: integer\|null}]` |

- A snapshot, like `queue`: sent when the set or the content changes (the harness polls AMP as the TUI's board
  does), and empty (`items: []`) when nothing is open. The latest history page (6.6.4, item 3) carries it when it
  isn't empty.
- `question_id`: harness-chosen, `^[A-Za-z0-9_-]{1,64}$`, opaque to the browser (for example `tq_6249`).
- `ticket_question`: `answerable: true`; `task_id`, `title` (≤ 200 chars) and `text` (≤ 4096 bytes, the
  question) come from AMP; `options` (≤ 4) and `recommended` (0-based) as the worker gave them, else `[]` and
  `null`.
- `local_confirm`: a self-management confirm is waiting at the laptop. `answerable: false`, `task_id`, `title`
  and `recommended` `null`, `options: []`, and a fixed `text` ("The agent is asking to change its own setup.
  Answer at the laptop."): the detail stays local, because it can hold config values. The page shows it as
  "waiting at the laptop" with no buttons, so the person knows why the run is paused.
- Like every ChatEvent, the texts are untrusted (R-M10). The page draws its own buttons from `options`, never
  from the text, and says the question is from a worker on the ticket.

**The command:**

| `op` | `body` (exactly these members) | Harness action | `ack.result` |
|---|---|---|---|
| `answer` | `question_id`: string. `option`: integer or `null`, the 0-based index into the item's `options`. `text`: string or `null`, 1..4096 UTF-8 bytes. At least one of `option` and `text` is non-null. | Answers the question in AMP as the owner: the chosen option as `Chose: <label>`, the text as the answer, or both (the label first). The TUI shows a notice that the device answered. | `done`, once AMP accepted it |

Refusals (added to 9.2), after the checks of 5.6:
- `unknown_question`: no open question has that id (also a ticket that has left the question state).
- `local_only`: the question isn't `answerable` (a `local_confirm`).
- `invalid_body`: an `option` outside `options`, or both members null.
- `answer_failed`: AMP refused the answer or couldn't be reached; `message` says which, without the answer.
  The browser keeps the person's answer so they can send it again.

Each answer is an "other op" (section 10). When AMP accepts it, the next `questions` event drops the item for
every viewer.

#### 5.9.5 Attachments: the `attach` command

A device uploads a file or image to the **harness**, in chunks, through the signed command path; a later prompt
names it. The relay forwards the chunks like any command and never stores, buffers or logs their content (D3):
AMP stays storage-free.

| `op` | `body` (exactly these members, per `phase`) | Harness action | `ack.result` |
|---|---|---|---|
| `attach` | `phase: "start"`, `upload_id`, `name`, `mime`, `size`, `sha256` | Checks the limits and opens the upload | `started` |
| `attach` | `phase: "chunk"`, `upload_id`, `index`, `data` | Appends the chunk; on the last one checks size and hash and completes the upload | none for a middle chunk; `done` for the last one |
| `attach` | `phase: "cancel"`, `upload_id` | Drops the upload (in progress or completed and not yet sent with a prompt) and deletes its file | `done` |

Fields:
- `upload_id`: browser-chosen, `^[A-Za-z0-9_-]{1,64}$`, unique per device for the remote session.
- `name`: the file's name as the person sees it, 1..255 UTF-8 bytes. Display text only (below for the name on disk).
- `mime`: the browser's media type, `^[a-z0-9.+-]+/[a-z0-9.+-]+$`, ≤ 100 chars. A hint: the harness sniffs the
  content itself.
- `size`: integer, 1..10 485 760 (10 MiB).
- `sha256`: b64u(SHA-256 of the whole file), 43 chars.
- `index`: integer, 0-based; chunk `i` holds bytes `[i × 40960, …)`.
- `data`: b64u of the chunk's bytes: **exactly 40 960 bytes** (40 KiB), except the last chunk, which holds the
  rest (1..40 960 bytes). 40 KiB is 54 614 b64u chars, so a chunk command stays under the 64 KiB command
  envelope (5.6 step 1) with room for the other members. A file of 10 MiB is 256 chunks.

Rules:
- **Order.** The browser sends one upload's chunks in order, the next one only after the relay's `202` for the
  previous one (so they reach the harness in order and pass the seq check of 5.3), and at most one upload's
  chunks at a time per device. The harness needs `index` to be exactly the next one; anything else
  (a gap, a repeat, a wrong length) is `bad_chunk`.
- **Acks.** Middle chunks get no `ack`: a 10 MiB upload would otherwise put 256 acks in the relay's 200-event ring
  and push the live chat out of it. The `start` and the last chunk are acked. Any failure is a `refused`, and a
  refused chunk ends the upload: the harness deletes it, later chunks get `unknown_upload`, and the browser
  starts again with a new `upload_id`.
- **Completion.** When the bytes received reach `size`, the harness checks `sha256`: a mismatch is
  `upload_mismatch` (and the upload is dropped); a match makes the upload **ready**, and the last chunk is acked
  `done`.
- **Timeouts.** An upload with no chunk for 120 s is dropped. A ready upload that no prompt names within 1 hour,
  or when the remote session ends, is deleted.
- **Limits** (also in section 10), checked at `start`: `size` ≤ 10 MiB (`upload_too_large`); at most 1 upload in
  progress per device, 8 ready-but-unsent uploads per session and 100 MiB of upload files on disk per remote
  session (`upload_quota`). Rates: `start` and `cancel` are "other ops"; chunks have their own limit of
  **300 a minute per session, burst 20** (about 200 KiB/s; a 10 MiB file in under a minute), relay and harness.
- **Where the harness stores it.** In its own state directory, never in the repo (uploads must never land in a
  commit): `<state>/uploads/<chat session id>/<upload_id>-<safe name>`, the directory 0700, the file 0600, written
  as `<…>.part` and renamed when ready. `<state>` is the harness's state directory (`$XDG_STATE_HOME/amp-harness`,
  `~/.local/state/amp-harness` by default; the agent container's state volume). The safe name is the last path
  component of `name` with every character outside `[A-Za-z0-9._-]` replaced by `_`, no leading `.`, cut to
  100 bytes (`file` when nothing is left). The harness MUST let the agent's file tools read this directory,
  read-only, even where they are otherwise confined to the working directory. A file the model has been told
  about is kept for the chat session's life, and the harness SHOULD delete a chat session's uploads 7 days after
  its last turn.
- **Images.** An upload is an **image** when its sniffed content is PNG, JPEG, GIF or WebP, whatever `mime`
  says; anything else is a file (an SVG is a file).

**Referencing uploads in a prompt.** When `attach` is advertised, `prompt` takes one more member,
`attachments`: an array of 0..4 `upload_id`s of this device's ready uploads. A browser MUST NOT send the member
to a harness that doesn't advertise `attach` (that harness would refuse the body), and a harness that advertises
`attach` accepts `prompt` with or without it. With at least one attachment, `text` may be empty (`""`); without
any, the rules of 5.1 are unchanged. Refusals: `unknown_upload` for an id that isn't a ready upload of this
device (in progress, dropped, already sent, another device's), and the whole prompt is refused, so nothing is
half-sent.
- The prompt **claims** its uploads at once, also when it is queued (5.4): they can't be named again. The
  uploads of a queued prompt that `stop` drops are deleted like unsent ones (1 hour, or the end of the remote
  session).
- **The user turn** the model gets is the prompt's text (with its `[remote: <device>]` tag, 5.1), followed by
  one line per attachment: `[attached: <name> (<mime>, <size> bytes) at <absolute path>]`, the model's way to
  read the file with its tools (as Claude Code passes files as `@` references and saves photos under
  `~/.claude/uploads/`).
- **An image** is also given to the model as an image in the same user turn when the chat's model takes image
  input (the harness's model catalogue says so) and the image is within the provider's image limits (the
  harness MAY scale it down to fit). Otherwise the model gets the path line only, and the harness sends
  `notice {level: "info", code: "attachment_not_shown", text: "<name>: the model got the file's path, not the
  image."}`.
- **On the wire back**, `user_message` gets the member `attachments: [{upload_id, name, mime, size, image:
  boolean}]|null` (added to 6.4 within v1; `null` without attachments, and in history unless the harness can read
  the `[attached: …]` lines back from the session file). `user_message.text` has no `[attached: …]` lines, as it
  has no `[remote: …]` tag; the page draws the attachments from the member, by name, never by loading the file.
  Nothing sends a file's content back to the browser.
- A queued prompt's `queue` item is unchanged; its `preview` is the text.

#### 5.9.6 `stop` also stops a compaction

`stop` (5.1) now does what the local Esc and `/stop` do (inventory section 3; before #6249 it checked only for a
running reply, so a remote stop didn't stop a `/compact`): in this order, it

1. aborts the running reply, if there is one;
2. stops a compaction in progress, manual (`/compact`, local or `slash`) or automatic: the context stays as it was
   before the compaction, and the harness sends `compaction {active: false, manual}` and
   `notice {level: "info", code: null, text: "Compaction stopped."}`;
3. otherwise stops the plan-approval wait;

and in every case clears the follow-up queue. It is still `ack {result: "done"}`, always allowed while the session
is live. A harness that advertises `slash` MUST implement this (a browser offers `/compact` only then); a
harness that doesn't advertise it SHOULD.

## 6. Events (harness to browser)

### 6.1 `seq` for events

- The scope is per session. The first event is `seq = 1`, and each event is exactly the previous seq + 1. The
  harness keeps the counter in memory across reconnects for the session's whole life. A daemon that resumes its
  session after a restart never reuses a seq: it reserves seqs on disk (`seq_ceiling`, 12.6, #6304).
- The relay requires contiguity (section 8.3): a gap gets `409 seq_gap`. A batch that starts at or below the
  relay's `accepted_through` is a retry: the relay skips those envelopes and takes the rest.
- Deltas are **not** snapshots. Unlike `WorkerFeed`, events on the wire are never replaced or renumbered: the
  harness coalesces text and thinking deltas for about 100 ms **before** assigning a seq.
- **A seq is assigned when the event is signed for a batch, not when it is made** (#2438). An event the harness
  drops before that (section 11, "Harness outage cap") never had a seq, so the seqs the relay sees stay
  contiguous and no seq is ever used for two different events. A signed event is kept until the relay accepts it.

### 6.2 Event ops

| `op` | `device_id` | `body` | When |
|---|---|---|---|
| `hello` | null | Section 6.3 | On every connection of the commands stream (first connect and reconnect) |
| `status` | null | The `status` object of section 6.3 | When the status changes, no more than once a second, and at least every 60 s |
| `chat_event` | null | A ChatEvent (section 6.4) | Transcript activity |
| `ack` | The command's device | `{ref: {device_id, seq}, op, result: "started"\|"queued"\|"done", prompt_id: string\|null, queue_position: integer\|null, output: string\|null}` | A command was accepted. `output` (#6249, additive) is a `slash` command's text (5.9.2), else `null` |
| `refused` | The command's device, or null | `{ref: {device_id, seq}\|null, op: string\|null, code, message, last_seq: integer\|null}` | A command was refused (codes in 9.2) |
| `pair_result` | The requesting device | `{pairing_id, result: "accepted"\|"rejected"\|"failed"\|"expired"\|"locked", code: string\|null, tries_left: integer\|null, pinned_until_ms: integer\|null, via: "link"\|"amp"}` | Section 7.5; for a device approved in AMP, 7.8.5 (`pairing_id` = the `request_id`). `via` is #6251's (additive) |
| `bye` | null | `{reason}`. The reasons are in section 12.2. | The harness is ending remote control |
| `history_page` | The requesting device | Section 6.6.6 | The answer to a `history` command (#6245) |
| `commands` | null | Section 5.9.1 | After every `hello`, and when the remote slash list changes (#6249) |

**Field presence in event bodies.** Every member listed is always present. A member typed `X|null` is `null`
when it doesn't apply (never omitted). This keeps the JCS form identical across serde, Go structs and TS. A
browser MUST ignore body members it doesn't know, because later v1 harnesses may add them.

`refused.message` is a short English sentence for people (≤ 200 chars) and never echoes command content.

### 6.3 `hello` and `status`

```json
{
  "harness": {"harness_id": "...", "harness_pub": "<b64u raw>", "host": "jacobs-mbp", "os": "macos", "version": "0.4.0"},
  "user_id": 1001,
  "ops": ["prompt", "stop", "detach"],
  "started_at_ms": 1792945200000,
  "expires_at_ms": null,
  "idle_timeout_s": null,
  "status": {
    "model": "anthropic/claude-opus-5-5",
    "busy": false,
    "context_pct": 37,
    "cost_usd_micros": 1834200,
    "project": {"id": 2, "name": "AMP"},
    "ticket_id": 2369,
    "ticket_name": "RC-M1 amp-relay: sessions list",
    "branch": "remote-m1-2369",
    "queue_len": 0,
    "workers_running": 1,
    "devices": [{"device_id": "...", "name": "Safari on iPhone"}],
    "ticket_state": "in_progress",
    "epic": "Remote control",
    "story": "M1",
    "usage": {"input_tokens": 120340, "output_tokens": 8311, "cache_read_tokens": 901200, "cache_write_tokens": 0},
    "thinking": "high",
    "role": "manager",
    "cwd": "amp",
    "board": {"in_progress": 3, "ready": 5, "question": 1, "scheduled": 0},
    "plan_approval": {"yours": 2, "others": 0},
    "amp_connection": {"state": "connected", "latency_ms": null}
  }
}
```

- `harness.harness_pub` MUST hash to `harness_id`. The browser checks this against its pin; the relay checks it
  against the registered key.
- `status.project` is `{id, name}|null`. `ticket_id` and `branch` are nullable. `ticket_name` (string|null, the
  current ticket's name; added by #2389) is optional within v1: a harness that predates it omits it, and the relay
  then shows the ticket's name from AMP when the ticket is in the session's project.
- **What the relay stores from a status** (#2389). From `hello.body.status` and from each `status` event, the relay
  stores `model`, `ticket_id` and `ticket_name` on the session row (`remote_sessions.model`,
  `current_ticket_id`, `current_ticket_name`) so that `GET /api/sessions` can list them, including for sessions
  that have ended. It stores nothing else from the status, and nothing from any other event. A member that is
  missing, null or of the wrong type is stored as null; `model` and `ticket_name` are trimmed and cut to 200
  bytes; `ticket_name` is kept only with a positive `ticket_id`. A status after the session ended changes
  nothing. `context_pct` is an integer
  0-100, or null. `devices` lists the devices **currently pinned at the harness** for this user. The relay uses it
  to reconcile its device table (section 7.6).
- `host` and `os` are display strings ≤ 64 chars. `os` is one of `macos`, `linux`, `windows`. #6251 adds
  `harness.mode` (`"interactive"` or `"daemon"`) and `harness.label` (≤ 64 chars, `""` when unset), additive (12.6).
- **What the TUI shows besides** (#2388). These members are optional within v1: a harness that predates them
  omits them, and a browser treats a missing member like `null` ("not known"; draw nothing for it). A harness that
  has them always sends every one, `null` when unknown (for example before AMP answered, or without a project).
  They are display facts only: the relay stores none of them (the list above is the whole of what it stores).
  - `ticket_state` (string|null): the current ticket's board state, one of `ready`, `in_progress`, `question`,
    `scheduled`, `waiting`, `done` (the web UI's display states). `epic`, `story` (string|null): its epic and
    story names (≤ 200 chars each, like `ticket_name`).
  - `usage` (`{input_tokens, output_tokens, cache_read_tokens, cache_write_tokens}`|null): the session's token
    totals, as the harness counted them. `cost_usd_micros` above is the matching cost. A browser shows these and
    never sums `message_end` usage itself (that undercounts after a buffer gap). `null` before the first reply.
  - `thinking` (string|null): the thinking level (`off`, `minimal`, `low`, `medium`, `high`, `xhigh`). `role`
    (string|null): the agent role without its prefix (`manager`).
  - `cwd` (string|null): the **last component only** of the session's working directory (`amp`, never
    `/Users/ada/dev/amp`), ≤ 64 chars.
  - `board` (`{in_progress, ready, question, scheduled}`|null): the project board's counts the TUI's status line
    shows (`null` while unknown). `plan_approval` (`{yours, others}`|null): tickets awaiting plan approval, the
    person's own and others'; `null` when the project doesn't require plan approval or it isn't known. These are
    counts only: approving still happens in the AMP web UI, never from this page.
  - `amp_connection` (`{state, latency_ms}`|null): the harness's own connection to AMP, as the TUI header's dot
    says it. `state` is one of `connecting`, `connected`, `slow` (with `latency_ms`, an integer), `degraded`,
    `login_needed`, `disconnected` (the harness keeps retrying). `latency_ms` is `null` except for `slow`. This is
    the harness's MCP connection, independent of the remote link itself.

`hello.expires_at_ms` and `hello.idle_timeout_s` repeat the register answer (8.2): `null` when the org set no
lifetime or no idle limit, the default since #2424; numbers when it did.

### 6.4 ChatEvent (`op: "chat_event"`)

`body.type` selects the shape. All members are always present, and `X|null` members are null when unset. The
rpi source events and today's `RunEvent` (`v2/harness/crates/amp-core/src/events.rs`) map onto these types; the
harness keeps `run --json` unchanged (decision section 9).

| `type` | Members (besides `type`) | Source in the harness |
|---|---|---|
| `user_message` | `prompt_id`, `text`, `origin: "local"\|"remote"`, `device_id: string\|null`, `device_name: string\|null`, `attachments: [{upload_id, name, mime, size, image}]\|null` | The `Shell` starts a run (local or remote prompt). `text` has no `[remote: …]` tag and no `[attached: …]` lines; the UI renders origin and attachments from the fields. `attachments` is #6249's (5.9.5, additive). |
| `run_start` | `run_id`, `prompt_id` | A run starts |
| `message_start` | `message_id`, `model`, `provider` | `AgentEvent::MessageStart` (assistant) |
| `text_delta` | `message_id`, `delta` | `MessageUpdate` / `TextDelta`, coalesced about every 100 ms |
| `thinking_delta` | `message_id`, `delta` | `MessageUpdate` / `ThinkingDelta`, coalesced. The UI folds it by default. |
| `tool_start` | `message_id`, `tool_call_id`, `name`, `arguments_json`, `truncated` | `ToolExecutionStart`. `arguments_json` is the arguments' JSON **text**, cut at ≤ 16 KiB on a UTF-8 boundary; `truncated: true` when it was cut. |
| `tool_end` | `tool_call_id`, `name`, `is_error`, `text`, `truncated`, `full_bytes`, `refused_line: string\|null` | `ToolExecutionEnd`. `text` is cut at ≤ 32 KiB; `full_bytes` is the original size. The UI shows "full output on the laptop" when `truncated`. `refused_line` (#2388): when AMP refused the call because a person must act in the AMP web UI (plan or human-ticket approval), the fixed line the TUI draws for the call's row (`AMP refused: this needs a person in the AMP web UI (below)`); the UI shows it in place of the error, next to the `approval_refused` notice. Otherwise `null`. |
| `message_end` | `message_id`, `stop_reason`, `error: string\|null`, `model`, `provider`, `usage`, `error_summary: string\|null` | `MessageEnd` (assistant). `usage` = `{input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_usd_micros}`, all integers. `cost_usd_micros = round(cost_usd × 1e6)`. `error` is the provider's raw text (the detail); `error_summary` (#2388) is the one sentence the TUI shows for it (`provider_error::summarize`), `null` without an error. |
| `retry` | `attempt`, `max_retries`, `delay_ms`, `error` | `RetryScheduled` (the error text already goes through `provider_error::redact`) |
| `run_end` | `run_id`, `outcome: "completed"\|"aborted"\|"failed"\|"suspended"`, `error: string\|null` | `finish_run` in the shell |
| `notice` | `level: "info"\|"warn"\|"error"`, `code: string\|null`, `text` | Notices the TUI shows: MCP hub changes, approval refusals, repeat guard, "Stopped.", offline. Code `events_dropped` (`warn`) marks a gap: the harness dropped events at this point (section 11, #2438). Code `harness_restarted` (`info`, #6251) marks a daemon restart: events signed before it may be missing (12.6). Code `device_added` (`warn`, #6308) says a device was just pinned through AMP approval (7.8.5); the UI shows it prominently, with a link to the AMP UI's revoke |
| `queue` | `items: [{prompt_id, origin, device_id: string\|null, preview}]` | The follow-up queue changed. `preview` is the first 80 chars. |
| `worker_status` | `workers: [{task_id, name, role, state: "running"\|"done"\|"failed"\|"stopped"\|"blocked", model: string\|null, started_at_ms: integer\|null, ended_at_ms: integer\|null, usage: {…}\|null, context_tokens: integer\|null, context_window: integer\|null, epic: string\|null, story: string\|null, ticket_state: string\|null}]` | A snapshot from `Supervisor::workers()` when the roster changes (also when a worker's tokens change). M1 shows read-only chips. The members after `started_at_ms` are #2388's (below). |
| `questions` | `items: [{question_id, kind, answerable, task_id, title, text, options, recommended, asked_at_ms}]` | #6249, section 5.9.4. The open ticket questions, and a self-management confirm waiting at the laptop; a snapshot, like `queue` |
| `compaction` | `active: boolean`, `manual: boolean` | #2388. The harness started (`active: true`) or finished (`false`) compacting the context; `manual` when the person asked for it, else automatic (the context crossed its threshold). The TUI shows `Auto-compacting…` / `Compacting context…` in its status slot meanwhile; the UI shows the same while the latest compaction is active. |

A browser that receives an unknown `type` ignores it (it may log it in development). It is not an error.

**Members added within v1 (#2388).** `message_end.error_summary`, `tool_end.refused_line`, the `worker_status`
members after `started_at_ms`, and the `compaction` type are additive: a harness that predates them leaves the
members out (and never sends `compaction`), so a browser reads a missing member as `null`. A harness that has them
always sends them (`null` when unset), as for every other member. In `worker_status`:
- `usage` is the worker run's `{input_tokens, output_tokens, cache_read_tokens, cache_write_tokens,
  cost_usd_micros}` (the TUI chip's `48k tok` is the sum of the four token counts, and `$0.04` the cost), `null`
  before its first reply.
- `context_tokens` is the latest response's context size and `context_window` the model's window; the chip's
  `ctx N%` is `context_tokens × 100 / context_window` (`ctx <1%` for a sliver), shown only when both are known.
- `ended_at_ms` is when a finished run ended (`completed after 3m10s`); `null` while it runs.
- `epic`, `story`: the ticket's epic and story names (`Epic › Story`). `ticket_state`: its board state, as
  `status.ticket_state` (section 6.3).

**Redaction (R-M11, T-H-5).** Before signing, the harness MUST replace every known secret value with
`[redacted]` in every string of every event: keychain secrets, provider keys, MCP secret env values, OAuth
tokens. Redaction happens before truncation, so a secret can't be split across the cut. This covers the
`status` body too, and #2388's new text (`message_end.error` and `error_summary`, ticket, epic and story names).

**Rendering (R-M10).** `text`, `delta`, `arguments_json`, tool output, notices, error texts and the status's
names are untrusted. The UI renders
them as text or sanitized Markdown, with no raw HTML, no auto-loaded images, and links shown with their full
URL. Approvals and questions are never drawn from this text.

### 6.5 Size rules

- An event envelope is ≤ 1 MiB (1 048 576 bytes of compact JSON). With the per-field caps above, an envelope
  stays far below this. A harness that would exceed it MUST truncate further, never split an event.
- A `text_delta` or `thinking_delta` carries ≤ 16 KiB per event. A `user_message.text` is ≤ 49 152 bytes.

### 6.6 History: snapshot on attach and older pages (#6245)

The relay's ring (section 11) only covers the last 200 events / 2 MiB / 10 minutes, and nothing from before
`/remote` was turned on. The rest of the chat is on the harness's machine, in its session file. This section lets
a viewer read it **from the harness**, through the signed relay, so AMP stays storage-free (decision
`decisions/remote-control-v2-design-2026-12-06.md` section 1): the relay forwards history but never buffers,
stores or logs it.

It is additive within v1 (section 13): a new command op `history`, advertised in `hello.ops`, and a new event op
`history_page`. A browser MUST NOT send `history` unless the session's latest `hello.ops` lists it; with a harness
that doesn't, it keeps today's behaviour (the ring only).

#### 6.6.1 Where history comes from

- The harness rebuilds history from its **session file** (the locked JSONL of `amp-core/src/session_store.rs`) with
  the replay mapper: `amp_core::chat_event::session_chat_events` / `chat_events_from_session_text`
  (`ChatMapper::replay`). The file holds the whole chat of the local session: what was said before `/remote`
  was turned on, before a `/sessions` resume (the resumed session's earlier turns) and before a compaction
  (the messages that the model's context no longer holds are still in the file). History therefore covers
  the chat **before `/remote`** like the rest. Nothing is read from the relay or AMP.
- The unit of history is a **session-file entry**: one saved message (a user turn, an assistant message, a tool
  result). An entry maps to these ChatEvent types only: `user_message`, `message_start`, `text_delta`,
  `thinking_delta`, `tool_start`, `tool_end`, `message_end`, plus `notice` (only the `history_truncated` code
  below). The latest page (6.6.4) may also carry the live-state types listed there.
- Every rule of section 6.4 applies to history events: every member present, the same field caps (tool
  arguments 16 KiB, tool output 32 KiB, deltas 16 KiB, user text 49 152 bytes), **redaction before
  truncation** (R-M11) and untrusted rendering (R-M10). A secret that was in the file is redacted as if it were
  live.
- **Origin of user turns.** The file stores a remote turn with its `[remote: <device name>]` tag. The harness
  SHOULD strip a leading tag and report `origin: "remote"`, `device_name` from the tag and `device_id: null` (the
  file doesn't keep it); otherwise `origin: "local"`. A browser never derives trust from either.
- **Ids.** History events reuse the live types, so their ids MUST NOT collide with ids live events use. Every
  `message_id`, `prompt_id` and `run_id` that only exists in history is derived from the entry's position in the
  file: `hm_<entry index>` for a message, `hp_<entry index>` for a prompt (decimal index, 0-based, of the entry in
  the session file). `tool_call_id` is the provider's id, which is the same in the file and live. The only
  history events that carry live ids are those of the latest page's open run (6.6.4).

#### 6.6.2 The cursor

- A `cursor` is a harness-chosen opaque string, `^[A-Za-z0-9_-]{1,128}$`, naming a **position between two
  entries** of the session file. The browser never parses it, only sends it back.
- A cursor stays valid for the life of the remote session (the file is append-only for its life). A harness MAY
  encode the entry index (`e_412`); it MUST refuse a cursor it didn't issue in this remote session with
  `bad_cursor`.
- A page covers the newest **whole entries strictly before** its `before` cursor (or before the end of the file,
  for the latest page). An entry is never split across two pages.

#### 6.6.3 The `history` command

| `op` | `body` (exactly these members) | Harness action | Result |
|---|---|---|---|
| `history` | `before`: cursor (6.6.2) or `null`. `limit`: integer, 1..500, the most ChatEvents the page may hold. | `before: null`: the **latest page**, the snapshot on attach (6.6.4). A cursor: the **older page** that ends there (6.6.5). | One `history_page` event for the requesting device, never an `ack`. A failure is a `refused` with `op: "history"`. |

- It goes through the normal command checks (section 5.6, 5.8): only a device paired at the laptop can read
  history, the same as driving the session. A viewer whose device isn't pinned (or whose pin expired) sees the
  ring only.
- Rate: it counts as an "other op" (120/min per session, section 10), and the harness MAY refuse more than
  **20 `history` commands a minute per device** with `rate_limited`.
- Refusal codes (added to 9.2): `bad_cursor` (a cursor this session didn't issue), `history_unavailable` (the
  session file can't be read; `message` says so without a path). There is no session file yet when the chat has
  had no turn: that is an empty latest page (`events: []`, `cursor: null`), not a refusal.
- The 10 s "no answer from the laptop" timer of section 5.2 applies: the `history_page` (or `refused`) is the
  answer. On a timeout the browser MAY send the command again once (a new command, new seq and nonce).

#### 6.6.4 The latest page: snapshot on attach

**When.** A browser that has attached the event stream (8.3), verified the `hello` from the snapshot frame, and
finds `history` in `hello.ops` and its own device paired, sends `history {before: null, limit: 200}` at once.
That is "snapshot on attach": the harness can't see which device attached (the relay's `viewers` count names no
device, and an unsigned trigger from the relay must not make the harness send anything), so the attaching device
asks, signed. The browser sends it again after:
- a page reload or any attach without `Last-Event-ID` / `from_seq` (its state was in memory only);
- a `relay {type: "gap"}` frame (it missed events the ring no longer holds);
- a `notice {code: "events_dropped"}` (section 11; this is the "replay from the laptop's own transcript" that
  section 11 deferred to M2).
A resume with `Last-Event-ID` that gets no `gap` needs no new snapshot.

**Where it sits in the stream.** The harness builds the latest page **at its place in the event stream**: it
reflects exactly the chat as of every `chat_event` whose seq is lower than the `history_page`'s own seq, and
nothing after it. Formally, `body.through_seq` = the page's own `seq − 1`, and applying the page MUST give the
same transcript as applying every `chat_event` up to `through_seq` from the session's start (including the
ones before `/remote`, which never had a seq). The link builds it in its signing loop, between two events, so no
event signed later is in it and no event signed earlier is missing.

What it holds, in chronological order:
1. The newest whole entries of the session file that are **complete** as of `through_seq` (each message saved
   at its end), within the limits of 6.6.6.
2. If a run is in progress at `through_seq`: its `user_message` and `run_start` with their **live**
   `prompt_id` and `run_id`, and for the assistant message that is still streaming, `message_start` with its
   **live** `message_id` followed by its text and thinking so far as deltas, and every `tool_start` whose
   `tool_end` hasn't been sent yet. Live events after the page then continue these ids seamlessly. (The
   harness has this tail from its chat feed; the file only has the run's finished messages.)
3. The current live state, each as its latest value: `queue` (when not empty), `worker_status` (when there are
   chips), `questions` (when not empty, 5.9.4), `compaction {active: true}` (only while one runs).

**How the browser applies it** (5.7 step 10 for this op): events are applied in seq order anyway, so when the
page's seq comes up the browser **replaces the transcript** built from `chat_event`s with seq ≤ `through_seq`
by the page's events, keeps its own optimistic outgoing rows (`client_msg_id`) that have no `ack` yet, and keeps
going with the next seq as usual. There is no separate dedup step: every live event before the page is
superseded by it, every live event after it applies on top. A browser MUST ignore a `history_page` whose
envelope `device_id` isn't its own (another viewer's), apart from advancing `last_applied_seq`.

If `cursor` is not null, the browser shows a "Load earlier" control at the top of the transcript; if it is
null, the page reached the start of the chat (`start_reached: true`) and the browser shows nothing older.

#### 6.6.5 Older pages: "load earlier"

`history {before: <cursor>, limit}` returns the page of whole entries just before that cursor, with a new
`cursor` for the next one (or `null` at the start of the file). Older pages are **static**: they hold only
completed entries (6.6.1 types), their `through_seq` is `null`, and they don't relate to the live seq space. The
browser **prepends** their events above what it shows, in order, and keeps the scroll position. It requests
one older page at a time, on the person's action (the control, or scrolling to the top), never in a loop to fetch
the whole file.

A re-snapshot (a new latest page) replaces everything shown, older pages included: the browser can't compare
opaque cursors, so it drops the older pages and offers "Load earlier" again from the new page's `cursor`.

#### 6.6.6 The `history_page` event and its limits

| `op` | `device_id` | `body` |
|---|---|---|
| `history_page` | The requesting device | `{ref: {device_id, seq}, before: string\|null, through_seq: integer\|null, events: [ChatEvent], cursor: string\|null, start_reached: boolean, entries: integer, truncated: boolean}` |

- `ref`: the `history` command it answers. `before`: that command's `before`, echoed.
- `through_seq`: the latest page's `seq − 1` (6.6.4); `null` on an older page.
- `events`: the ChatEvent bodies (section 6.4 shapes, the 6.6.1 types), chronological. Possibly empty.
- `cursor`: pass it as `before` for the next older page; `null` when the page starts at the first entry of the
  file. `start_reached` is `cursor == null`, sent explicitly.
- `entries`: how many session-file entries the page covers (for logs and tests).
- `truncated`: true when the harness cut something in this page beyond the 6.4 field caps to make it fit
  (below).

Limits (also in section 10):
- **≤ 512 KiB** of compact JSON for the whole envelope, a quarter of the relay's 2 MiB batch, well below the
  1 MiB envelope cap and the 4 MiB viewer queue, so a page never needs its own batch rule and never crowds out
  live events in a batch (the harness sends it as the only envelope of its batch, or with small live events).
- **≤ `limit` ChatEvents and ≤ 500**. The harness stops adding whole entries (going backwards) at the first
  entry that would break either bound.
- **At least one entry** per page when one is left before `before`: an entry that alone exceeds 512 KiB (a
  very long reply) is cut further until it fits: its `tool_end.text` shorter (`truncated: true` on the event),
  its assistant text cut after the last delta that fits and followed by `notice {level: "info", code:
  "history_truncated", text: "This message is too long to show here; the full text is on the laptop."}`.
  The page's `truncated` is then true.
- The latest page counts its live tail (6.6.4 items 2 and 3) against the same bounds; that tail is always
  included whole, and only completed entries are dropped to make room. (Each of its events obeys the 6.4 caps,
  and the live tail of one run is far below 512 KiB in practice; if it isn't, the harness cuts the streaming
  message's earlier deltas first and marks `truncated`.)

The relay's part:
- It accepts `history_page` like any event (section 8.2: signature, contiguous seq, `device_id` non-null), and
  counts its bytes against the session's 2 MiB/s event rate.
- It **never puts a `history_page` in the ring or the snapshot slot**, and never writes it anywhere. It fans
  it out to the session's viewers that are attached when it arrives, and that's all. A viewer that resumes
  later sees a hole in seq at the page, which is fine: browsers drop duplicates by seq and don't require
  contiguity (5.7); a browser that missed its own page asks again. So the ring keeps its role (live resync
  only), and a history read never evicts live events.
- It audits a `history` command as `remote.history` (`{before_present: bool, limit}`, no cursor value), sampled
  like `remote.refused`.

The harness's part: a `history_page` is built only when a `history` command arrives, which means the relay is
reachable, so it doesn't add to an outage backlog. If the outage cap (section 11) drops it anyway, it is not sent
again: the browser's 10 s timer asks again.

#### 6.6.7 Headless and 24/7 harnesses

Nothing here needs a terminal: the session file and the chat feed exist in the headless remote daemon mode of
the agent container (decision doc), so a 24/7 container answers history at any time, including for a phone that
attaches days after the chat started.

## 7. Pairing

### 7.1 The link

```
https://<amp-web-origin>/sessions/<session_id>#p=<pairing_secret>&h=<harness_id>
```

- The harness mints 32 random bytes as the pairing secret and keeps it **only in memory**.
- It builds the link from the AMP web origin it is logged in to, which is the origin of its MCP URL. If the
  `session_url` the relay returned has a different origin, the harness MUST ignore it and use its own origin
  (T-H-1, T-UI-8).
- The TUI prints the link and a QR code that encodes the same string.
- The fragment never reaches a server.
- **Browser:** parse the fragment with `URLSearchParams`, and **immediately** remove it with
  `history.replaceState(null, '', location.pathname)`. Keep the secret in memory only. Never log it, store it
  or send it. The page ignores every other URL parameter (T-UI-8).
- `/remote` prints a fresh link. `/remote pair` (local only) mints a new secret, which replaces any previous
  one.

### 7.2 Derivations

```
secret     = b64u_decode(p)                                  // 32 bytes
pairing_id = b64u( SHA-256("amp-rc/1 pairing-id\n" ‖ secret)[0..16] )
k_mac      = HKDF-SHA256(IKM = secret, salt = UTF-8(session_id), info = "amp-rc/1 pair-mac", L = 32)
k_sas      = HKDF-SHA256(IKM = secret, salt = UTF-8(session_id), info = "amp-rc/1 sas",      L = 32)
pair_input = "amp-rc/1 pair-request\n" ‖ UTF-8(JCS(request))
mac        = b64u( HMAC-SHA256(k_mac, pair_input) )
sig        = b64u( ECDSA-P256-SHA256(device_key, pair_input) )          // P1363
sas        = HMAC-SHA256(k_sas, harness_pub_raw ‖ device_pub_raw)        // 65 + 65 bytes
code       = uint64_big_endian(sas[0..8]) mod 100 000 000, as 8 digits with leading zeros, shown "NNNN-NNNN"
```

In WebCrypto, import the secret with `importKey('raw', secret, 'HKDF', false, ['deriveBits'])` and call
`deriveBits({name: 'HKDF', hash: 'SHA-256', salt, info}, key, 256)`. The vector values are in `pairing.json`.
The SAS binds both public keys and the secret, so a second requester who also saw the link (for example a
shoulder-surfed QR code) gets a different code from the one on the owner's phone.

### 7.3 The request

The browser sends `POST /api/sessions/:id/pair` with:

```json
{
  "request": {
    "type": "pair_request", "v": 1,
    "session_id": "rs_...", "harness_id": "<h from the link>", "pairing_id": "<derived>",
    "device_id": "<fp(device_pub)>", "device_pub": "<b64u raw>",
    "device_name": "Safari on iPhone",
    "ts": 1792948798000, "nonce": "<16 bytes b64u>"
  },
  "mac": "<b64u>",
  "sig": "<b64u>"
}
```

- `request` has exactly these 10 members.
- `device_name` is 1..64 Unicode scalar values, derived by the UI from the user agent ("Safari on iPhone",
  "Chrome on macOS").
- Before sending, the browser checks that `harness_id` equals the `harness_id` that `GET /api/sessions/:id`
  reports. If they differ, the page says "This link doesn't match that laptop" and stops.

### 7.4 Relay handling

1. Run the browser-leg authz (section 8.1).
2. Check `request.session_id` equals the path id.
3. Look up the pairing window that the harness registered with `POST /relay/v1/sessions/:id/pairings`:
   - none, or a different `pairing_id` → `409 pairing_unavailable`
   - expired → `409 pairing_expired`
   - 5 requests already counted against this `pairing_id` → `429 pairing_locked`
4. Count the attempt.
5. Write the audit row `remote.pair` (attempt, metadata only), **fail closed**: if the audit write fails, return
   `503 audit_unavailable` and don't forward the request (R-M12).
6. Forward the request to the harness on the commands stream as `event: pair_request` with data
   `{"request": …, "mac": …, "sig": …, "relay": {"user_id": <verified caller id>, "email": "<verified email>", "user_agent": "<UA header, ≤ 200 chars>"}}`.
   The relay sets the `relay` member from the verified token, never from the client.
7. Answer `202 {"status": "pending", "expires_at_ms": <window expiry>}`. The result arrives as a `pair_result`
   event on the session's event stream, so the browser opens the stream **before** it posts.

### 7.5 Harness check and the local prompt (normative order)

1. Malformed (section 3.3; exactly 10 request members; `mac` and `sig` are b64u) → `malformed`
2. `v != 1` → `unsupported_version`
3. `session_id` isn't this session → `wrong_session`. `harness_id` isn't this harness → `wrong_harness`.
4. `pairing_id` isn't the current, unconsumed secret's id → `unknown_pairing`
5. The secret is older than 5 minutes → `pairing_expired`
6. The secret has no tries left → `pairing_locked`
7. **Count one try** (5 per secret).
8. `relay.user_id` isn't the harness's own AMP user → `wrong_user`
9. `fp(device_pub) != device_id` → `device_id_mismatch`
10. |ts − now| > 60 000 → `stale_ts`
11. The MAC doesn't match (compare in constant time) → `bad_mac`
12. The signature doesn't verify with `device_pub` → `bad_signature`
13. **Prompt locally** in the TUI, never anywhere else:
    `Allow "Safari on iPhone" (jsims@…) to control this session? code 7324-7649 [y/N]`
    - The harness MUST strip C0 and C1 control characters, ESC sequences and bidi controls (U+202A..U+202E,
      U+2066..U+2069) from `device_name`, `email` and `user_agent` before printing them (terminal injection).
    - The prompt times out when the secret expires.
    - A harness with no keyboard (the headless daemon of 12.6) never mints a pairing secret or opens a pairing
      window: its devices are approved in AMP (7.8). The TUI also shows AMP device requests at the keyboard (7.8.4).

Results, sent as `pair_result` with `device_id` = the requester:

| Outcome | `result` | `code` | Secret |
|---|---|---|---|
| A failure at steps 1-6 | `failed` | that code | Unchanged (no try counted) |
| A failure at steps 8-12 | `failed` | that code, with `tries_left` | The try is spent. At 0 tries left, the secret is burned and the result becomes `locked`. Pairing stays locked until a local `/remote pair`. |
| The person answers `y` | `accepted` | null, with `pinned_until_ms` | Consumed |
| The person answers `N` | `rejected` | `rejected` | Consumed |
| No answer before expiry | `expired` | `pairing_expired` | Consumed |

The browser shows the same `code` (computed from its own secret) while it waits. After `accepted` it pins the
harness: it stores `{harness_id, harness_pub, host, pinned_until_ms}` in IndexedDB, but only after checking
`fp(harness_pub) == h` from the link.

### 7.6 What the relay learns

When the relay accepts a `pair_result` event with `result: "accepted"` (it verifies the harness signature like
any event), it upserts `remote_devices(user_id, harness_id, device_id, device_pub, name, pinned_until)`. It uses
this table only for the early checks of section 5.8, never for trust decisions. Where `device_pub` and `name` come
from:

- **Link pairing (7.1-7.5):** from the `pair_request` the relay forwarded for the same `device_id` and
  `pairing_id`.
- **AMP approval (7.8), `via: "amp"`:** the relay forwarded no `pair_request`. It reads them from amp-api's device
  request whose `request_id` is the `pairing_id`, through `relay_amp_approved_device(user_id, harness_id,
  request_id, device_id)` (8.5.4, #6344), which answers only for the session owner's request for this harness and
  this device in state `approved` or `pinned` and not revoked. No answer: no row (logged). The harness's
  `…/result` (8.5.3) is sent in the background and may arrive after the `pair_result`, so the relay doesn't wait
  for `pinned`. It still can't add a device on its own: it needs both the harness-signed `pair_result` and the
  owner's approval in amp-api (7.8.1), and it checks `fp(device_pub) == device_id` before the upsert.
- An accepted `pair_result` matching neither (no pending link pairing with that `pairing_id`, and not `via:
  "amp"`) writes no row. It reconciles the table from
`status.devices` and deletes rows for devices the harness no longer lists. The relay audits `remote.pair.reject`
for `rejected`, `failed` and `locked` results.

### 7.7 Pins (D1: 30 days)

- **Harness pin:** `{device_id, device_pub, name, user_id, paired_at_ms, pinned_until_ms}` per harness install,
  in a 0600 state file such as `<state>/remote-devices.json`. Public keys aren't secret; the harness private
  key stays in the keychain.
- `pinned_until_ms = accepted_at + min(30 days, org device_pin_days)`. An org value of 0 means "re-pair every
  session": the pin lasts until that session ends (the harness keeps it in memory only; with no session lifetime
  its `pinned_until_ms` is `accepted_at + 30 days`).
- A pin works for any later session of the same install, the same user and an unexpired pin, with no new pairing.
- The harness checks pins again on every reconnect.
- **Unpin:** locally with `/remote devices` (M1 only needs "unpin all"; the list is M2), or when the relay sends
  `device_revoked` (section 8.3), or when the pin expires.
- A pin made through AMP approval (7.8) records `via: "amp"` (else `"link"`) and is otherwise the same pin.
- **Browser pin:** `{harness_id, harness_pub, host, pinned_until_ms}`. A session whose `harness_id` is pinned
  and unexpired opens directly. Otherwise the page shows "Pair this device from the laptop" with instructions.
  It MUST NOT trust on first use: a relay-supplied key is never pinned without the link's `h` (T-R-1). Since
  #6251 a key from amp-api's harness record (8.5.1, checked `fp(harness_pub) == harness_id`) may be pinned too,
  once the harness accepts the device's AMP request (7.8.5); a key from the relay never is.

### 7.8 Device approval through AMP (#6251)

Link pairing (7.1-7.5) needs a person at the laptop's keyboard, who sees the link and the code and answers
`y`. A headless or 24/7 harness (12.6) has no such person. Decision `decisions/remote-control-v2-design-2026-12-06.md`
section 3: a new device is approved **by the harness's owner in the AMP web UI**; keyboard approval stays for the
interactive TUI. The signed-envelope model is unchanged: every command is still signed by a pinned device key and
checked by the harness (5.6). What this section adds is a second way for a device key to become pinned.

It is additive within v1 (section 13). Link pairing keeps working exactly as before.

#### 7.8.1 Who vouches for what

| | Link pairing (7.1-7.5) | AMP approval (this section) |
|---|---|---|
| The device learns the harness key from | the link's `h` | amp-api's harness record (8.5.1), published by the harness with a proof of its key |
| The harness learns the device key from | the relay's `pair_request`, bound by the link secret's MAC | amp-api's device request (8.5.2), signed by the device key |
| A person says yes | at the laptop's keyboard, after comparing the SAS code | in the AMP web UI as the owner (`Channel == ui`), after comparing the device's display fingerprint; or at the keyboard (7.8.4) |
| The harness learns the decision from | its own keyboard | amp-api, over the harness's own authenticated connection (8.5.3), never from the relay |

**What AMP approval trusts.** amp-api and the owner's AMP web sign-in: anyone signed in to AMP as the owner, in any
browser, can approve a device for the owner's harnesses. **The relay alone still can't add a device or swap a
key:** the request, the decision and the harness key a browser pins all live in amp-api's tables
(`remote_harnesses`, `remote_device_requests`), which the relay's database role can neither read nor write (it can
only stamp a revoke on approved rows, 8.5.4), and
the harness fetches them from amp-api, not from the relay. The relay only passes an unsigned hint (`event:
device_request`, 8.2) that makes the harness look. A relay that forges, drops or replays hints can delay an
approval, never cause one (T-R-1 still holds). **Approval has exactly two paths:** the owner in the AMP web UI
(`Channel == ui`, 8.5.2), or the harness's own keyboard, whose decision amp-api accepts only with a proof signed by
the harness key (8.5.3). No token alone (an agent token, or the owner's MCP OAuth token) can approve or deny.

Mitigations for the wider trust:
- Both the requesting page and the AMP UI's approval prompt show the **device's display fingerprint** (section 2)
  and its name and user agent. The prompt says "Only approve a device you are holding right now".
- The request is signed by the device key (proof of possession), lives at most 10 minutes, and is audited fail
  closed on creation and on approval (12.4).
- An org can turn AMP approval off (`device_approval: "keyboard"`, 8.3 "Org policy"); a harness can too (`[remote]
  device_approval = "keyboard"` in its config, which only ever narrows the org's setting). Then only link pairing
  pins devices, and a daemon only accepts devices that were pinned before. Orgs that run no headless daemons
  should choose this (section 15, "Residual risk (AMP device approval)").
- **Approve needs a recent sign-in** (#6308, 8.5.2): the owner's AMP sign-in must be at most 12 h old, else `403
  reauth_required` and the UI sends the person to sign in again. A cookie stolen from an older sign-in can't
  approve. Deny isn't gated.
- **Every AMP-approved pin is announced** (#6308): the harness emits a `device_added` notice to the TUI and to
  every viewer (7.8.5), and the AMP UI shows each device approved in AMP in the last 24 h, on every page, with a
  one-click **Revoke** (8.3 `DELETE /api/sessions/devices/:device_id`). An approval the owner didn't make is
  seen, not just audited.
- Pins keep their 30-day limit (7.7). Revoke-all and per-harness unpinning work as before.

The fingerprint check doesn't help when the attacker approves their own device, and the mitigations above narrow
the window and detect the approval; they don't close it. Section 15 records what remains and the planned step-up
(R-S3).

#### 7.8.2 The device request

A device asks from the session page (`/sessions/:id`) when it has no unexpired pin for the session's harness and
didn't come from a link with `#p=`. The page:

1. reads the session (`GET /api/sessions/:id`, relay) for its `harness_id`, then the harness record from amp-api
   (`GET /api/remote/harnesses`, 8.5.1). It continues only if amp-api lists that `harness_id` and
   `fp(harness_pub) == harness_id`; else it says "This laptop hasn't registered with AMP; pair it from the laptop"
   and stops. It does **not** pin yet;
2. loads or creates its device key (3.1) and opens the session's event stream (8.3), so it sees the result;
3. builds and signs the request, and sends it to **amp-api** (`POST /api/remote/device-requests`, 8.5.2):

```json
{
  "request": {
    "type": "device_request", "v": 1,
    "request_id": "<16 random bytes, b64u, 22 chars>",
    "session_id": "rs_...", "harness_id": "<fp>",
    "device_id": "<fp(device_pub)>", "device_pub": "<b64u raw>",
    "device_name": "Safari on iPhone",
    "ts": 1792948798000, "nonce": "<16 bytes b64u>"
  },
  "sig": "<b64u>"
}
```

- `request` has exactly these 10 members, in the profile of 3.3. `device_name` is as in 7.3.
- `sig` is the device key's ES256 signature over `"amp-rc/1 device-request\n"` ‖ JCS(request) (3.2).
- `request_id` is browser-chosen and random. It has the same format as a `pairing_id` (section 2), and the
  harness's `pair_result` for this request carries it as `pairing_id` (7.8.5), so the browser matches it like a
  link pairing.
- The page shows "Waiting for approval in AMP" with the device's display fingerprint and a link to the approval
  prompt (the owner is usually holding this very device), polls `GET /api/remote/device-requests/:request_id`
  every 3 s for `denied`, `expired` or `cancelled`, and waits for the signed `pair_result` on the event stream for
  `accepted`. Leaving the page cancels the request (`DELETE`, best effort).

#### 7.8.3 Where it is held, and its states

amp-api holds the request in Postgres, `remote_device_requests` (8.5.4): the signed request as received, the owner
(`user_id`, from the verified caller, never from the body), the user agent (≤ 200 chars), the state, who decided
and how. Device public keys are not secret; nothing else from the chat is stored (D3 holds).

```
pending ──approve (AMP UI, or keyboard 7.8.4)──▶ approved ──harness pins──▶ pinned
   │  └──deny (AMP UI, or keyboard)──▶ denied                └─harness check fails─▶ failed
   ├──10 min without a decision──▶ expired          approved and not closed within 10 min ──▶ expired
   └──DELETE by the requester──▶ cancelled
```

- First decision wins: `approve` and `deny` are compare-and-set on `pending` (`409 already_decided` with the
  state otherwise), whichever of the AMP UI and the keyboard is first.
- `pinned`, `failed`, `denied`, `expired` and `cancelled` are final. Rows are deleted 7 days after they become final.
- On creation and on every decision, amp-api tells the relay replica that holds the session (`POST
  /internal/relay/ctl/device-request`, cluster token, section 11), which sends `event: device_request` with
  `{"request_id"}` on the harness's command stream. If that fails, the harness's poll (7.8.4) finds it.

#### 7.8.4 Harness side: learning about requests and the keyboard path

- The harness reads its open requests from amp-api: `GET /harness/v1/harnesses/:harness_id/device-requests`
  (8.5.3) when it gets a `device_request` hint, after every connection of its command stream, and every **30 s**
  while it knows of a request that isn't final. It never acts on the hint itself.
- **Interactive TUI:** a `pending` request is also shown at the keyboard, with the same sanitising as 7.5 step 13:
  `Allow "Safari on iPhone" (jsims@…) to control this session? device 29CA-E6B5-00C2-66CB [y/N] (or approve in
  AMP)`. `y` / `N` sends `POST /harness/v1/device-requests/:id/decision` (`approve` / `deny`) with a proof
  signed by the harness key (8.5.3); the harness signs one only for this typed answer, never for a daemon. A `409
  already_decided` means AMP answered first: the harness uses that decision and closes the prompt. A decision
  made in AMP closes the TUI prompt too.
- **Headless daemon (12.6):** no prompt; the harness waits for the AMP decision.
- When the harness's config or the org says `device_approval: "keyboard"`, the harness ignores AMP requests and
  closes them as `failed` with code `amp_approval_disabled` (amp-api already refuses to create them when the
  org's setting says so).

#### 7.8.5 Harness check (normative order)

For an `approved` request (and, before prompting at the keyboard, for a `pending` one: steps 1-7):

1. The request isn't in the profile, or doesn't have exactly the 10 members → `malformed`
2. `type != "device_request"` or `v != 1` → `unsupported_version`
3. `session_id` isn't a live remote session of this harness → `wrong_session`; `harness_id` isn't this harness →
   `wrong_harness`
4. The row's `user_id` (from amp-api) isn't the harness's own AMP user → `wrong_user`
5. `fp(device_pub) != device_id` → `device_id_mismatch`
6. `sig` doesn't verify with `device_pub` → `bad_signature`
7. The `request_id` was already handled by this harness in the last 24 h → `replayed_request`; amp-api's
   `expires_at_ms` has passed → `request_expired`
8. The decision: `approved` → pin; `denied` → reject

Then:

| Outcome | `POST …/result` (8.5.3) | `pair_result` event (`device_id` = the requester) |
|---|---|---|
| Steps 1-7 fail | proof with `result: "failed"`, `code` | `result: "failed"`, that `code` |
| Approved | proof with `result: "pinned"`, `pinned_until_ms` | `result: "accepted"`, `pinned_until_ms` |
| Denied | none (already final) | `result: "rejected"`, `code: "rejected"` |

The pin is the same pin as 7.7 (`via: "amp"` recorded with it, for the local device list); `pinned_until_ms`
follows 7.7. The `pair_result` has `pairing_id` = the `request_id`, `tries_left: null`, and the additive member
`via: "link" | "amp"` (a link pairing's `pair_result` says `"link"`; an older harness omits it). The relay treats
it as any accepted `pair_result` (7.6: it upserts `remote_devices`, taking the device's key and name from the
approved request through `relay_amp_approved_device`, since it forwarded no `pair_request` for it; until #6344 it
wrote no row, and the relay refused every command from an AMP-approved device as `unknown_device`). A harness
MUST send `via: "amp"` on this `pair_result`, or the relay won't learn the device. A harness that is offline when a request is
approved handles it when it reconnects, if it is still within its 10 minutes.

**The `device_added` notice (#6308).** Right after it makes a pin with `via: "amp"` whose request this harness's
own keyboard didn't approve (and after the `pair_result`), the harness emits a `chat_event` `notice` (6.4) with `level: "warn"`, `code: "device_added"` and `text:
"\"<device_name>\" (<display fingerprint>) was approved in AMP. Revoke it in AMP or with /remote devices if this
wasn't you."`. `device_name` is sanitised as in 7.5 step 13; the fingerprint is the device's display fingerprint
(section 2), the same one the AMP prompt showed. It goes to every attached viewer like any event, and the
interactive TUI shows the same line in its transcript (a daemon has no TUI; its viewers and the AMP UI's banner,
8.5.2, are where it is seen). A pin made by link pairing or approved by the keyboard (7.8.4) emits no notice: a
person was at the keyboard. History (6.6) doesn't replay the notice (it isn't a session-file entry); a viewer that
attaches later sees the approval in the AMP UI's list instead.

The browser, on `accepted` for its `request_id`: verifies the envelope with the `harness_pub` from amp-api (step 1
of 7.8.2), then pins `{harness_id, harness_pub, host, pinned_until_ms}` as in 7.5. A browser pin made this way is
as good as one made from a link; the rule of 7.7 becomes: a key is pinned only from a link's `h` **or** from
amp-api's harness record, never from the relay.

## 8. HTTP API

### 8.1 Common rules

- **Errors** keep amp-api's existing shape and add a stable code:
  `{"error": "<human sentence>", "code": "<code from section 9.1>"}`, plus extra members where noted
  (`retry_after_s`, `supported_versions`, `expected_seq`, `accepted_through`). Every `429` also sets a
  `Retry-After` header in seconds.
- **Content types:** requests and responses are `application/json; charset=utf-8`. Streams are
  `text/event-stream` with `Cache-Control: no-store` and `X-Accel-Buffering: no`. A POST with another
  `Content-Type` gets `415 unsupported_media_type`.
- **Harness leg (`/relay/v1/…`).** Envoy routes `/relay/` with ext_authz off. The command stream
  (`…/commands`) has `timeout: 0s`, `idle_timeout: 120s` and `max_stream_duration: 12h`; every other harness call
  has a 30 s timeout (#2399). The 12 h cap is per stream, not per session: a stream Envoy cuts is reopened by the
  harness (or the browser) at once, and the session carries on (#2424).
  - `POST /relay/v1/sessions` and `POST …/token` take the harness's **OAuth access token**: a Dex JWT whose
    audience includes `amp-mcp`, verified as `/mcp` verifies it. `POST …/token` also takes a proof signed by
    the session's harness key (8.2): the OAuth login alone never renews a session's connect token.
  - Since #6251 they also take an **agent token** (`aat_…`, 8.4) in place of the OAuth token: the caller is then
    the token's owner, verified through `relay_agent_token_principal` (8.4.3).
  - Refused: `amp_` API tokens (`403 token_not_allowed`), agent accounts (`users.kind = 'agent'`,
    `403 agent_not_allowed`) and an auth-disabled server (the routes don't exist, so `404`).
  - Every other harness call takes `Authorization: Bearer rct_…`, the connect token, which is bound to one
    session.
- **Browser leg (`/api/sessions…`).** It goes through ext_authz with the cookie. The principal MUST be a person
  in the web UI (`Channel == ui`, not an agent account), else `403 not_ui_channel`. That rules out `amp_` tokens
  and MCP tokens.
  - Non-GET calls pass `RejectCrossSiteWrites`.
  - The event stream (a GET) MUST also refuse `Sec-Fetch-Site: cross-site`, and any `Origin` other than the
    AMP web origin, with `403 cross_site`.
- **Owner only (R-M3).** Every `/api/sessions/:id…` call checks `session.owner_user_id == principal.UserID`,
  taken from the verified token. Someone else's session, or a session that doesn't exist, gets the same
  `404 not_found`, so existence never leaks. An ended session of the caller's own gets `410 session_ended`.
- **Policy gates:**
  - Instance switch off (`relay.enabled: false`): amp-relay isn't deployed and Envoy has no relay route.
    amp-api serves no relay route either way, so `/api/sessions...` is amp-api's plain `404`, and `/relay/...`
    falls through to the web app's catch-all and never reaches a relay. With `relay.enabled: true` and
    amp-relay scaled to 0, Envoy has no upstream: both legs get `503` and remote control is unavailable.
  - Org switch off for the session's project: `403 remote_disabled`.
  - `AMP_HARNESS_DISABLE_REMOTE=1` on the laptop: the harness never calls the relay at all.

### 8.2 Harness leg

#### `POST /relay/v1/sessions`: register (enable)

Request (≤ 8 KiB):

```json
{
  "protocol_versions": [1],
  "harness_id": "<fp>", "harness_pub": "<b64u raw>",
  "host": "jacobs-mbp", "os": "macos", "harness_version": "0.4.0",
  "project_id": 2
}
```

`201 Created`:

```json
{
  "session_id": "rs_…",
  "protocol_version": 1,
  "connect_token": "rct_…", "connect_token_expires_at_ms": 1792949700000,
  "started_at_ms": 1792948800000, "expires_at_ms": null,
  "idle_timeout_s": null, "device_pin_max_days": 30,
  "heartbeat_interval_s": 20, "keepalive_interval_s": 20,
  "session_url": "https://amp.example/sessions/rs_…",
  "limits": {"command_bytes": 65536, "event_bytes": 1048576, "batch_bytes": 2097152, "batch_events": 64,
             "prompts_per_min": 20, "ops_per_min": 120, "viewers": 3, "pairing_tries": 5}
}
```

Optional request members (#6251, 12.6): `mode` (`"interactive"`, the default, or `"daemon"`) and `label` (0..64
chars, display). Registration proves nothing about the harness key: `harness_id` and `harness_pub` are public, and
the credential may be any of the owner's OAuth or agent tokens (#6305). So registering a `daemon` session ends
nothing by itself. The relay supersedes **lazily**: when it accepts the session's first envelope (section 5.7
steps 1-7 with the registered `harness_pub`, normally the `hello`), the session is **proven**, and only then are
the owner's other live sessions of the same `harness_id` and project that started before it ended (reason
`superseded`, 12.6). A session with no accepted envelope 120 s after registration ends with reason `unproven`
(12.2), so registrations that can't sign never pile up against the 5-session limit.

`expires_at_ms` is when the session's lifetime ends and `idle_timeout_s` its idle limit. Both are `null` unless the
project's org set them (section 12.5, #2424): by default a session has no time limit. A harness MUST treat `null`
(and a non-positive number) as "no limit". A harness built before #2424 can't read `null` and fails to turn remote
control on; remote-m1 is unreleased, so update the harness with the relay.

The relay checks:

- `fp(harness_pub) == harness_id` → else `400 malformed`
- the caller can see `project_id` → else `404 not_found`
- the project's org has remote control on → else `403 remote_disabled`
- the protocol versions overlap → else `400 unsupported_version` with `supported_versions`
- ≤ 5 live sessions for this user → else `429 too_many_sessions`
- ≤ 10 registrations a minute for this user → else `429 rate_limited`
- the `remote.enable` audit row is written → else `503 audit_unavailable` (fail closed)

A harness that gets `404` says "Remote control isn't available on this AMP server" (decision section 9). It
says the same when the answer isn't the relay's at all (#2390): any redirect (`3xx`), or a success whose body
isn't a JSON object (the web app's HTML, which is what `/relay/` reaches when the instance switch is off). The
harness never follows redirects on `/relay/` calls, so its tokens are only ever sent to the AMP origin's relay.

#### `POST /relay/v1/sessions/:id/token`: refresh the connect token

Auth: the OAuth access token, as for registration, **and** a proof that the caller holds the session's
harness key (#2390). Many programs hold the person's own OAuth token (Claude Code with the AMP plugin, a manager
on another machine), and the session id is not a secret; without the proof any of them could mint a connect
token, void the harness's own, take over the command stream and read every prompt (review #2381, M1).

Request (≤ 8 KiB, `application/json`), exactly one member:

```json
{"proof": {"v": 1, "alg": "ES256", "session_id": "rs_…", "harness_id": "<fp>",
           "ts": 1792948799500, "nonce": "<22 chars>", "sig": "<86 chars>"}}
```

`sig` is the harness key's ES256 signature over `"amp-rc/1 token\n"` ‖ JCS(proof without `sig`) (section 3.2);
a fresh random `nonce` (16 bytes, b64u) and the current `ts` every time. The relay checks, in this order:

1. the body is in the profile (3.3), has only `proof`, and the proof has exactly the 7 members with the right
   types and a 22-character nonce → else `400 malformed`
2. `v == 1` → else `400 unsupported_version`; `alg == "ES256"` → else `400 unsupported_alg`
3. `session_id` is the path's → else `400 wrong_session`; `harness_id` is the session's registered one → else
   `400 wrong_harness`
4. the signature verifies with the **registered** `harness_pub` (`remote_sessions.harness_pub`) → else
   `403 bad_signature`
5. `ts` within ±60 s → else `400 stale_ts`, whose body also carries the relay's clock, `now_ms`, so the harness
   can tell its person how far off the computer's clock is (#2399)
6. the nonce wasn't used for this session in the last 120 s → else `400 replayed_nonce`. The used nonces are kept
   in Postgres (`remote_proof_nonces`), so a proof used on one relay replica is refused on every other (#2399)

The harness tells its person once (a TUI notice, and a `notice` chat event with code `token_refresh_refused`
for the web page) when a refresh is refused with `stale_ts`, `bad_signature`, `wrong_harness`, `wrong_session`,
`malformed` or an unsupported version: retrying won't help, and remote control stops when the current token
runs out (#2399).

Ownership comes first (someone else's session `404`, an ended one `410`), then the proof, then the org policy
(`403 remote_disabled`). Response `200 {"connect_token", "connect_token_expires_at_ms", "accepted_through"}`;
`accepted_through` (#6251, additive) is the last event seq the relay accepted for the session (0 before any), which
a restarted daemon continues from (12.6). It is a number only when the holder has known the session's
`accepted_through` since the session started on it, either at registration or when the holder accepted a batch
as the session's new start (section 11). Otherwise it is **`null`** (#6304): after a relay restart, a rollout or a
failover, before the holder accepts its first batch. The relay never answers 0 for "unknown", because a
restarted daemon would then reuse seqs that browsers have already applied. With `null`, the holder accepts the
next batch as the new start, whatever its first seq, and the daemon continues above its stored `seq_ceiling`
(12.6). The token lasts
**15 minutes**; the harness refreshes it when two thirds of that has passed. Every other harness call needs the
connect token, so a client without the harness key can't open the command stream, post events, open a pairing
window or end the session. The vectors are in `token.json`.

- An expired token on any harness call → `401 token_expired`.
- Streams that are already open are not cut when their token expires.
- An ended session → `410 session_ended {"reason"}`.

#### `GET /relay/v1/sessions/:id/commands`: the command stream (SSE)

Auth: the connect token. One stream per session: a new stream with a valid token for the session **replaces**
the old one, which gets `event: end` with `{"reason": "replaced"}` and is closed. Only the holder of the
session's connect token can do this; a second registration is a new session.

Frames (the relay never sends `id:`, because commands are never replayed):

| `event:` | `data:` |
|---|---|
| `command` | A browser envelope (section 4), compacted and otherwise byte-identical |
| `pair_request` | Section 7.4 |
| `viewers` | `{"count": n}` (the number of live browser event streams). Sent on every change and right after connect. It drives `REMOTE ON · n devices`. |
| `device_revoked` | `{"device_id": "<fp>"}` or `{"all": true}`. The harness unpins. It is unsigned, but it only reduces access. |
| `end` | `{"reason": "<section 12.2>"}`. Then the stream closes. The harness turns remote off locally. It is unsigned, but it only reduces access. |
| `device_request` | `{"request_id": "<22 chars>"}` (#6251). A device request for this harness was made or decided in AMP. Unsigned: the harness only fetches the requests from amp-api (7.8.4) and never acts on the frame itself. |
| *(comment)* | `: ka` every 20 s |

The harness reconnects when the stream drops, or when it hears nothing for 60 s: backoff 1, 2, 4 … up to 30 s
with ±20% jitter. There is no deadline (#2424): after a sleep, a network loss, a relay restart or rollout, or a
relay outage of any length it keeps trying, and renews its connect token with the signed proof (`POST …/token`)
however long ago the token expired. It stops only when the session has ended (`410`, an `end` frame, the relay's
own `404 not_found`, `403 remote_disabled` on the refresh) or, when the org set them, once the session's
`expires_at_ms` or idle limit has passed. An answer that isn't the relay's (a bare `404`, a `503` from Envoy, the web
app's HTML when the relay is switched off) is a pause, not an end: the session comes back with the relay.

#### `POST /relay/v1/sessions/:id/events`: publish events

Auth: the connect token. Body `{"events": [envelope, …]}`: 1-64 envelopes, ≤ 2 MiB in total, each envelope
≤ 1 MiB. The harness flushes about every 100 ms, or sooner when a batch is full.

The relay checks each envelope in order:

- section 5.7 steps 1-7, with the registered harness key
- `device_id` is null except on `ack`, `refused`, `pair_result` and `history_page` (`commands` is null, like
  `status`)
- the seq is contiguous

Responses:

- `200 {"accepted_through": N}`
- `409 seq_gap {"expected_seq": N, "accepted_through": N-1}`
- `400 malformed | bad_signature | wrong_session {"accepted_through": …, "index": i}`. The relay keeps the
  envelopes before index `i`. The harness treats this as a bug: it ends remote with a local notice.
- `413 too_large`
- `429 rate_limited {"retry_after_s"}`: the session's harness posted more than **2 MiB/s** of event bytes
  (burst 8 MiB, counted by request body). Nothing in the batch was accepted; the harness waits and sends it
  again (#2390).
- `410 session_ended`

The relay appends accepted envelopes to the buffer (section 11) and fans them out to viewers. It keeps the
latest `hello`, `status` and `commands` (#6249, 5.9.1) in the snapshot slot. A `history_page` is the exception: it is fanned out to the
attached viewers only, never buffered (section 6.6.6).

#### `POST /relay/v1/sessions/:id/heartbeat`

Auth: the connect token. Empty body. Sent every 20 s.

- `200 {"viewers": n, "idle_deadline_ms": …|null, "expires_at_ms": …|null}` (`null`: no such limit, #2424)
- `410 session_ended {"reason"}`

The relay marks the harness **offline** after 60 s without a heartbeat, or when the command stream closes,
whichever comes first.

#### `POST /relay/v1/sessions/:id/pairings`: open a pairing window

Auth: the connect token. Body `{"pairing_id": "<22 chars>", "expires_at_ms": <≤ now + 300000>}`. Response
`201 {}`. It replaces any earlier window and resets the try count.

#### `DELETE /relay/v1/sessions/:id`: end (remote off, detach, exit)

Auth: the connect token. Optional body `{"reason": "harness_ended" | "detached" | "idle" | "expired"}`.
Response `204`. The relay ends the session, sends `relay {type: "ended"}` to the viewers, drops the buffer and
audits `remote.disable` (or `remote.expire` for `idle` and `expired`). The harness sends `bye` before
`DELETE` when it can.

**An end the relay missed (#2396).** When `/remote off`, `detach` or the harness exiting can't reach the relay
(no answer, a `5xx`, `429`, or `401` because the connect token lapsed during an outage), remote control is
off on the laptop at once, and the harness SHOULD still tell the relay. Otherwise AMP lists the session as
live and offline until its idle limit, or, with no limits (the default), until someone ends it. The harness records the end locally
(`<state>/remote-pending-ends.json`, mode 0600: the AMP origin, session id, harness id, reason and a
deadline; never a token). It then sends the end in the background while it runs, and again when it next
starts. Sending it is a token refresh signed with the harness key (`POST …/token`, above), then this
`DELETE` with the new token and the original reason. The wire is unchanged.

The harness drops the entry when:

- the relay ends the session (`204`), or says it's over (`410`, or `404`);
- the org switch is off (`403 remote_disabled`): the relay ended the org's sessions itself;
- another `4xx` means it can never succeed (a proof from another key, for example);
- the deadline passes. The deadline is the earlier of the session's idle deadline and its lifetime, because by
  then the relay ends the session by itself; with neither (the default), 30 days after the end (#2424).

An end with reason `idle` or `expired` is never recorded, for the same reason. Only the AMP origin that the
session belongs to is ever sent its end. The relay serves both calls on any replica: a holder that's gone is
taken over (section 11), as `TestRelay_EndAfterOutageWithSignedRefresh` checks.

### 8.3 Browser leg

#### `GET /api/sessions`

The caller's own sessions: the live ones first (newest started first), then the ones that **ended in the last 7
days** (most recently ended first, at most 100). Owner only, like every browser-leg call: nobody else's session
appears, global admins and org owners included.

```json
{"sessions": [{
  "session_id": "rs_…", "harness_id": "…", "harness_fp_display": "29CA-E6B5-00C2-66CB",
  "host": "jacobs-mbp", "os": "macos", "harness_version": "0.4.0",
  "project": {"id": 2, "name": "AMP"}, "online": true, "viewers": 1, "workers_running": 2,
  "started_at_ms": …, "expires_at_ms": null, "last_activity_at_ms": …, "protocol_version": 1,
  "state": "active", "end_reason": null, "ended_at_ms": null,
  "model": "anthropic/claude-opus-5-5",
  "ticket": {"id": 2369, "name": "RC-M1 amp-relay: sessions list"},
  "devices": [{"device_id": "…", "name": "Safari on iPhone", "paired_at_ms": …, "expires_at_ms": …}]
}]}
```

`expires_at_ms` is `null` for a session with no lifetime, the default since #2424 (the UI shows "Never").

The members after `protocol_version` were added by #2389 (additive; a client that predates them ignores them):
- `state` is `active` or `ended`. `end_reason` is the reason of section 12.2 for an ended session, else null, and
  `ended_at_ms` is when it ended, else null. An ended session is always `online: false, viewers: 0`.
- `model` is the last `status.model` the harness sent, or null (section 6.3).
- `ticket` is `{id, name: string|null}` from the last status's `ticket_id` and `ticket_name`, or null when the
  status named no ticket. When the harness sent no name, `name` is the ticket's name in AMP if the ticket is in
  the session's project, else null.
- `devices` lists the browsers paired with this **harness install** (pins are per harness, section 7.7) that are
  neither revoked nor expired: `device_id`, `name`, `paired_at_ms`, `expires_at_ms`. For an ended session it is
  that harness's current pins.

`workers_running` was added by #4898 (additive, in the same spirit as the block above, though it sits beside
`viewers` because it is presence, not stored metadata): the worker count from the harness's last `status`, or 0
for a harness that predates the member or has sent no status yet. The relay keeps it in memory, not on the
session row, so an ended session reports 0 even if it ended with workers running; when the session's holder is
another replica, the presence control call carries it too (section 11). The UI treats 0 as "no workers" and
shows it as a fact on each live row.

#6251 adds (additive) `mode` (`"interactive"` or `"daemon"`), `label` (string, `""` when unset) and `auth`
(`"oauth"` or `"agent_token"`: the credential of the latest register or refresh). A daemon's row links to
`/sessions/h/<harness_id>` (12.6).

`GET /api/sessions/:id/...` on an ended session stays `410 session_ended`; the list is the only place ended
sessions show.

#### `GET /api/sessions/by-harness/:harness_id?project_id=N` (#6251)

`200 {"session_id"}`: the caller's newest live **proven** session of that harness (and project, when given): one
whose first envelope the relay has accepted (`remote_sessions.proven_at` set, 8.2, 12.6, #6305). `404 not_found`
when there is none. An unproven session is never the answer, so a registration that can't sign a `hello` can't
capture the address. The UI route `/sessions/h/:harness_id` uses it (12.6).

#### `GET /api/sessions/:id`

The same object plus `"harness_pub": "<b64u raw>"`. The browser MUST NOT trust `harness_pub` unless its
fingerprint matches a pin or the link's `h`.

#### `GET /api/sessions/:id/events?from_seq=N`: the event stream (SSE)

Envoy route: `timeout: 0s`, `idle_timeout: 120s`, `max_stream_duration: 12h` (#2399). There are at most 3 concurrent streams per session and
20 attaches a minute (`429 rate_limited`). Each attach is audited as `remote.attach`.

**A full session (#6413).** When the session already has 3 streams, a new attach replaces the caller's own
oldest stream: that stream gets `event: relay` with `{"type": "replaced", "reason": "newer_viewer"}` (no `id:`
line) as its last frame and the relay closes it. The new stream is then admitted as usual. The replaced stream
is audited as `remote.detach` with `op: "replaced"`. Only a caller with no stream on the session gets
`429 too_many_viewers`. Because only the owner can open the stream (8.1), every stream on a session is the
owner's, so in practice a full session always replaces. This is what frees the slots held by streams that
nobody reads any more: after a relay or harness hop, a stream can be left open with its keepalives still
succeeding, and it would otherwise hold its slot until the session ends. The cap is per session on the replica
that holds it: every browser call is forwarded to the holder, so all of a session's streams are counted in one
place. A UI that gets `replaced` MUST close its `EventSource` and MUST NOT reconnect by itself. If it reconnects,
it replaces the oldest stream again and the tabs keep replacing each other. It shows "This session is open in
another tab" with an action that attaches again.

**A stream's lifetime (#6415).** The relay ends each stream after at most 20 minutes (18 to 20, at random, so
tabs opened together don't reconnect together; `RELAY_VIEWER_LIFETIME` sets the 20). The end is a plain end of
the response: no `relay` frame, so not `replaced` and not `ended`. The stream's slot is freed at once. The UI
reconnects as for any dropped stream (after about 1 s) and resumes with `from_seq` = its last applied seq + 1
(an `EventSource` would send `Last-Event-ID`), so nothing is lost or shown twice: events queued but not yet
written are still in the buffer and are replayed. This bounds how long a stream left half-open by a proxy or a
relay switchover can hold a slot, even when no other tab attaches to replace it.

**Where the replay starts.** With `Last-Event-ID: L`, events with `seq ≥ L+1`. Otherwise with `from_seq=N`,
events with `seq ≥ N`. With neither, from the oldest buffered event. `Last-Event-ID` wins when both are present.

Frames, in this order:

1. `retry: 3000`
2. `event: relay` with `{"type": "attached", "online": bool, "oldest_seq": n|null, "latest_seq": n|null}`
3. `event: snapshot` with the latest `hello` envelope, then the latest `status` envelope, then the latest
   `commands` envelope (#6249), when the relay has them
4. If the requested start is below `oldest_seq`: `event: relay` with
   `{"type": "gap", "requested_seq": n, "oldest_seq": m}`. The UI shows "Earlier messages aren't available."
5. Buffered events: `id: <seq>`, `event: envelope`, `data: <envelope>`
6. Live events, in the same format
7. `event: relay` with `{"type": "online"}` / `{"type": "offline"}` when presence changes, and with
   `{"type": "ended", "reason": "…"}` just before the relay closes the stream for good, or with
   `{"type": "replaced", "reason": "newer_viewer"}` when a newer attach of the same person replaced this stream
   (#6413, above; don't reconnect)
8. A `: ka` comment every 20 s, until the stream's lifetime ends it with no frame (above; reconnect and resume)

`relay` frames are **unsigned status from AMP**. The UI uses them for the online badge, the gap notice and the
end screen, and never as chat content or as a reason to trust anything. If the browser hears nothing for 60 s,
it closes the `EventSource` and reconnects (`EventSource` alone doesn't notice a silent stream).

#### `POST /api/sessions/:id/commands`

The body is one envelope, ≤ 64 KiB.

- `202 {"status": "forwarded"}`
- `409 harness_offline`: refused immediately, never queued (R-M8)
- `400 malformed | unsupported_version | unsupported_alg | wrong_session | wrong_harness`
- `403 unknown_device | device_expired | bad_signature`
- `400 stale_ts`
- `413 too_large`
- `429 rate_limited`
- `410 session_ended`

Audit: `remote.prompt` (`{len, sha256}` of the text, never the text), `remote.stop`, `remote.detach`, and
`remote.refused` for refusals, sampled at 1 per minute per session and code. #6249 (5.9): `remote.slash`
(`{name}`, never the args), `remote.answer` (`{len}` of the text, never the text or the question id), and
`remote.upload` once per upload, on `start` (`{op: "attach", size}`, never the name or content; chunks and
`cancel` are not audited). It is not `remote.attach`, which is only an event stream being opened (#6314).

Rate limits (#6249): `slash`, `answer`, `attach` `start` and `cancel` count as other ops; `attach` chunks have
their own bucket (section 10). The relay reads `body.phase` for that and nothing else of the body. A chunk command
is ≤ 64 KiB like any other, and the relay keeps nothing of it after forwarding.

#### `POST /api/sessions/:id/pair`

Section 7.4. The body is ≤ 8 KiB. Responses: `202 {"status": "pending", "expires_at_ms"}`, `409
pairing_unavailable | pairing_expired | harness_offline`, `429 pairing_locked`, `503 audit_unavailable`.

#### `POST /api/sessions/:id/disconnect`

The **Disconnect** button. It ends the session (reason `disconnected`) whether or not the harness is online, and
sends `end` to the harness. Response `204`. Audited as `remote.detach`. When the device is paired and the
harness is online, the UI SHOULD first send a signed `detach`, so the harness turns off on authenticated
evidence, and then call this endpoint.

#### `POST /api/sessions/revoke-all`

**Revoke all my remote sessions.**

- It ends every live session of the caller (reason `revoked`) and sends `device_revoked {"all": true}` to each
  harness first.
- It deletes the caller's `remote_devices` rows, and stamps `revoked_at` on the caller's `approved` and `pinned`
  device requests (8.5.4, #6325).
- Response `200 {"ended": n, "devices_revoked": m}`.
- Audited as `remote.device.revoke` and `remote.disable`.

#### `DELETE /api/sessions/devices/:device_id`

Revoke one device (#6308; pulled forward from M2 for the AMP UI's **Revoke** on a recently approved device, 8.5.2).

- It sends `device_revoked {"device_id"}` to every live harness of the caller (through `ctl/device-revoked` for
  sessions held by another replica, section 11) and deletes the caller's `remote_devices` rows for that device.
  Sessions stay up; the harness unpins (7.7), so the device's next command is refused `unknown_device`.
- It stamps `revoked_at`/`revoked_by` on the caller's `approved` and `pinned` device requests for that device
  (8.5.4, #6325), so `GET /api/remote/device-requests?state=all` shows the revoke in every browser. The state stays.
- A harness with no live session gets no `device_revoked`. The deleted rows still make the relay refuse that
  device's commands early (5.8, `unknown_device`) when the harness is back, and the UI says "This laptop is
  offline: revoke again once it's back, or unpin with /remote devices there" so the harness's own pin goes too.
- Response `200 {"devices_revoked": m}` (`0` when the device wasn't paired; not an error).
- Audited as `remote.device.revoke` (`device_id`), best effort.

The full device list (all pins, not only recent AMP approvals) is M2.

#### Org policy (org admins, `Channel == ui`)

`GET /api/orgs/:id/remote-control` and `PUT /api/orgs/:id/remote-control` with

```json
{"enabled": false, "idle_timeout_min": 0, "max_lifetime_hours": 0, "device_pin_days": 30, "device_approval": "amp"}
```

- `device_approval` (#6251): `"amp"` (the default: devices may be approved in the AMP web UI and at the keyboard,
  7.8) or `"keyboard"` (link pairing at the laptop only; amp-api refuses device requests with `403
  amp_approval_disabled`). Left out of a `PUT`, it keeps its value. The org settings page recommends `"keyboard"`
  to orgs that run no headless harnesses, because `"amp"` widens T-UI-4 (section 15, #6308).

- Defaults: `enabled: false`; `idle_timeout_min` 0 (no idle limit) or 5..240, default 0; `max_lifetime_hours` 0
  (no lifetime) or 1..720, default 0; `device_pin_days` 0..30, default 30. Members left out of a `PUT` keep their
  values, so a client that predates `max_lifetime_hours` (#2424) never changes it.
- The idle limit applies to live sessions (the relay's sweep reads it every 30 s). The lifetime is fixed when a
  session registers, so a new value applies to sessions started after it.
- `PUT` audits `remote.policy.set`.
- Served by **amp-api** (not the relay). Turning `enabled` off ends every live session in the org within
  seconds (reason `policy_off`). amp-api ends the sessions in Postgres and tells each session's holding
  amp-relay replica with a control call on its internal `:3003` listener (`POST /internal/relay/ctl/end`,
  cluster token; section 11), which closes the streams. With no relay running there is nothing to close. If
  the call fails, the holder's own sweep finds the ended rows within seconds. Chat payloads never cross
  services this way, and nothing goes through Postgres NOTIFY.

#### Capability flag: `GET /api/me` (additive)

amp-api has no separate UI-config endpoint. The UI boots from `/api/me` (`v2/ui/src/contexts/AuthContext.tsx`),
so the flag is a new member there:

```json
"capabilities": {"remote_control": {"available": true, "org_ids": [3], "reason": null}}
```

- Served by **amp-api**. The instance switch here is `RELAY_ENABLED`, which Helm sets from `relay.enabled`
  (the same value that deploys amp-relay); amp-api uses it only for this flag.
- `available` is true when the instance switch is on, auth is enabled, the caller is a person (not an agent,
  not an API token), and at least one of the caller's orgs has the setting on.
- Otherwise `reason` is one of `"instance_disabled"`, `"auth_disabled"`, `"not_a_person"`, `"no_org_enabled"`.
- The UI shows the Sessions entry points only when `available` is true. An old UI ignores the member; an old
  API lacks it, and the UI treats that as unavailable.

### 8.4 Agent tokens: harness auth without a browser (#6251)

Decision `decisions/remote-control-v2-design-2026-12-06.md` section 2: a container gets a scoped, revocable **agent
token**, made in the AMP web UI and passed as the env var `AMP_AGENT_TOKEN`. No login step runs in the container.
Until now both the relay and the harness refused every `amp_` API token for remote control (8.1); an agent token is
a different credential that they accept.

#### 8.4.1 The token

- Format: `aat_` + b64u(32 random bytes), 47 chars (section 2). The prefix differs from `amp_` on purpose:
  every verifier tells the two apart without a lookup, and a verifier that predates agent tokens sees neither
  `amp_` nor a JWT and refuses it (`401`). Only the SHA-256 is stored, as for API tokens; the UI shows it once.
- Storage: a row in `api_tokens` with `scope = 'agent'`, a third value of the closed scope vocabulary
  (`domain.TokenScopes`; the table's CHECK gains it; `scope_team_id` is null). Expiry, `last_used_at` and
  `revoked_at` work as for every API token.
- **It acts for its owner.** The verified identity is the owner (`users.kind = 'person'`, active), with
  `APIToken: true`, `TokenScope: "agent"`, `TokenID`, `AuthMethod: "agent_token"` and `Channel: "token"`. It is
  never `Channel == ui`, so nothing that needs a person in the web UI (approvals, the browser leg, minting tokens,
  approving or denying devices in the AMP UI, 8.5.2) can be done with it. It does reach `/harness/v1/` (8.4.2), but
  there it can't decide a device request either: the keyboard's decision route (8.5.3) also requires a proof signed
  by the harness key, which the token doesn't carry. Holding an agent token alone never approves or denies a device.
- **Who can make one:** a person, in the web UI (`Channel == ui`), for themselves. Not an agent account, not with
  an API token or another agent token (`RequireUnscoped` refuses a scoped principal), not with auth off.
- Lifetime: `expires_in_days` 0..365, default 90; 0 is "never" (the UI warns). At most 20 live (unrevoked,
  unexpired) agent tokens per person.

#### 8.4.2 Where it is accepted (the scope)

| Surface | Agent token | Notes |
|---|---|---|
| amp-api MCP `/mcp` | **yes**, as the owner | The harness's manager and workers call AMP tools. The owner's authority, except what needs `Channel == ui` |
| amp-api `/harness/v1/...` (8.5.3) | **yes** | Harness identity and device requests; a `…/decision` also needs the harness key's proof (8.5.3) |
| amp-relay `POST /relay/v1/sessions` and `POST …/token` | **yes** | Exactly where an OAuth access token is taken today; every other harness call uses the session's `rct_` connect token |
| amp-api REST `/api/...` | **no**: `403 token.scope_denied` | The harness doesn't use REST. A harness feature that needs a REST route adds it to this table explicitly |
| amp-relay browser leg `/api/sessions/...` | **no**: `403 not_ui_channel` | As for every token |
| `amp_` API tokens anywhere on the harness leg | unchanged: `403 token_not_allowed` | An agent token is the only token remote control accepts |

#### 8.4.3 How amp-api and the relay verify it

- **amp-api** (MCP listener, `/harness/v1/`): the verifier treats `aat_` like `amp_` (hash, look up the row, the
  owner must be active and not the Local Dev user) and also requires `scope = 'agent'` for an `aat_` token and
  `scope != 'agent'` for an `amp_` one, so a row can never be used with the other prefix's rules. The REST
  listener refuses `TokenScope == "agent"` before any handler, in the same middleware layer that confines
  submit-scoped tokens (`mcp/token_scope.go`, `authz/token_scope.go`).
- **amp-relay**: its verifier stays lookup-only and still can't read `api_tokens`. For `aat_` it calls the
  database function `relay_agent_token_principal(token_hash text) RETURNS TABLE (user_id int, token_id int)`,
  `SECURITY DEFINER`, owned by amp-api's role, `EXECUTE` granted to the relay's role only. It returns one row only
  when the token exists, `scope = 'agent'`, isn't revoked or expired, and its owner is an active person; it also
  sets `last_used_at` (at most once a minute). No row → `401 unauthenticated`. With a row, the caller is the owner
  and every other check of register and refresh applies unchanged (the project is visible, the org has remote
  control on, the limits, the proof on refresh).
- The relay records the token on the session (`remote_sessions.agent_token_id`, null for OAuth). On a refresh it
  takes any valid credential of the owner (OAuth or any of their agent tokens; a container that got a new token
  keeps its session) and stores the one used.
- **The harness**: `AMP_AGENT_TOKEN` (must start with `aat_`) is its credential for MCP and for the relay; no OAuth
  login is needed or read. It wins over the credential store and over `AMP_TOKEN` (the harness says so once when
  both are set). `AMP_TOKEN` with an `amp_` token is still refused for remote control. The token is a known secret
  for redaction (6.4, R-M11) and is never logged; a log line names its prefix only (`aat_` + 6 chars).
- **The token never reaches a child process.** `AMP_AGENT_TOKEN` joins the harness's secret env set the same way
  `AMP_TOKEN` does: `secret_env_names` (amp-core `agent.rs`) always includes it, so it is in `Runtime::secret_env`
  (removed from every bash call's environment, `bash_env`), in the stdio MCP strip set (`mcp_stdio::strip_set` /
  `inherited_env`, whatever the server's `inherit`), and in the names no repo MCP server may read
  (`mcp_protected_names`, `McpHub::protect_env`). It can't be exempted: a `[secrets] pass_to_bash` entry naming it (the
  runtime's `pass_env`) is ignored (and the harness says so once, naming the variable, never its value). In addition the
  harness reads it once at start and then removes it from its own process environment, before it starts the async
  runtime, any thread or any child process, so a later spawn that bypasses the filters still can't inherit it. The
  agent-container README (#6292) states that the token is set for the harness only and that tools and MCP servers
  never see it.
  One residual remains on Linux: removing the variable does not change `/proc/<pid>/environ`, which still shows the
  process's initial environment, so a same-user child (a bash call reading `/proc/$PPID/environ`) can still read it.
  Redaction is the backstop: every redactor (the link's and `serve`'s log) knows the token's value, and any `aat_…`
  shape is redacted (`redact.rs`). Passing the token in a file instead doesn't close this (the same user can read the
  file); the fix is to make the harness non-dumpable on Linux (`prctl(PR_SET_DUMPABLE, 0)` at start), which hides
  `/proc/<pid>/environ` from processes without `CAP_SYS_PTRACE`.
  For readers that do have `CAP_SYS_PTRACE` (root in a `--pid=container:` sidecar), the harness also scrubs the
  initial environment block on Linux/glibc (#6356): `/proc/<pid>/environ` is read live from the process's original
  env strings, so before removing the token `take_agent_token` zeroes every variable's value bytes in place (through
  glibc's `environ`) and sets each variable again, which leaves glibc a heap copy. The process's environment is
  unchanged; `/proc/<pid>/environ` shows only `NAME=` entries, so neither the token nor `AMP_TOKEN` nor a model key
  is there. Such a reader can still read the process's memory, where the token necessarily lives; that is accepted
  (Docker drops `CAP_SYS_PTRACE`; never add it to the agent container). Not done on non-glibc Linux (musl) or other
  systems.

#### 8.4.4 Revocation and expiry

- Revoking (8.4.5, or `DELETE /api/tokens/:id`) sets `revoked_at`. At once: MCP calls with it get `401`; the relay's
  function returns no row, so register and refresh get `401 unauthenticated`.
- Within 5 s, amp-api ends every live remote session whose `agent_token_id` is that token, with the reason
  **`token_revoked`** (12.2), the same way as the org switch: it ends the rows in Postgres and tells each holder
  with `POST /internal/relay/ctl/end` (section 11), which sends `end {reason: "token_revoked"}` and closes the
  streams. The connect tokens of those sessions are refused (`410`) on every replica.
- An expired token ends nothing by itself: a live session keeps its connect token until that runs out (15 min),
  then the refresh fails, and the harness says "the agent token has expired" and stops remote control locally
  (no end reaches the relay without a credential; the org idle limit or Disconnect ends the row).
- Deactivating the owner refuses all their tokens, as today, and ends their sessions (`deactivated`).

#### 8.4.5 Endpoints (amp-api REST, `Channel == ui`)

All three are the owner's own; a global admin uses the existing `/api/users/:id/tokens` and `/api/tokens/:id`.
Errors use the 8.1 shape. The UI puts them under Settings → Remote control → Agent tokens.

`POST /api/agent-tokens` (≤ 4 KiB)

```json
{"name": "homelab container", "expires_in_days": 90}
```

- `name`: 1..100 chars after trimming, required ("say where it will run"). `expires_in_days`: 0..365, default 90.
- `201`: `{"token": AgentToken, "secret": "aat_…"}`. `secret` is shown once and never again.
- `400 malformed` (bad JSON, bad name or days), `403 not_ui_channel`, `403 agent_not_allowed`, `409 token_limit`
  (20 live already), `503 audit_unavailable` (fail closed, 12.4).

`GET /api/agent-tokens`

```json
{"tokens": [{
  "id": 41, "name": "homelab container", "prefix": "aat_Xk3p9Q", "scope": "agent",
  "created_at_ms": 1792948800000, "expires_at_ms": 1800724800000, "last_used_at_ms": 1792949100000,
  "revoked_at_ms": null, "live_sessions": 1,
  "harnesses": [{"harness_id": "…", "harness_fp_display": "29CA-E6B5-00C2-66CB", "host": "amp-agent-1", "label": "homelab"}]
}]}
```

- The caller's agent tokens: live ones first (newest first), then those revoked or expired in the last 30 days.
- `harnesses`: the harness records (8.5.1) last published with this token, so the person can tell which container
  uses which token. `live_sessions`: remote sessions whose `agent_token_id` is this token and that are live.

`DELETE /api/agent-tokens/:id`

- `200 {"token_id": 41, "revoked": true, "sessions_ended": 1}`; revoking a revoked token is `200` with
  `sessions_ended: 0`.
- `404 not_found` for a token that isn't the caller's agent token (deliberately the same as one that doesn't exist).

The existing routes, for agent tokens: `POST /api/users/:id/tokens` with `scope: "agent"` is `400` ("make agent
tokens in Settings → Remote control"), so they are only ever minted on the UI channel; `GET /api/users/:id/tokens`
lists them with `scope: "agent"`; `DELETE /api/tokens/:id` revokes one with the same session ends as above.

### 8.5 amp-api: harness identities and device requests (#6251)

Served by **amp-api**, never the relay (that is the point of 7.8.1). Two groups: the browser's, on the REST listener
(cookie, `Channel == ui`, `RejectCrossSiteWrites` on non-GET, owner only with the deliberate `404`), and the
harness's, on the MCP listener under `/harness/v1/` (8.5.3).

#### 8.5.1 Harness identities

The harness publishes its key to amp-api so that a browser can pin it without a link (7.8.2) and so that the owner
can see their harnesses. amp-api keeps one row per `harness_id` (8.5.4).

`PUT /harness/v1/harnesses/:harness_id` (harness, ≤ 8 KiB), exactly one member:

```json
{"proof": {"v": 1, "alg": "ES256", "harness_id": "<fp>", "harness_pub": "<b64u raw>",
           "host": "amp-agent-1", "os": "linux", "label": "homelab", "mode": "daemon",
           "ts": 1792948799500, "nonce": "<22 chars>", "sig": "<86 chars>"}}
```

- `sig` is the harness key's signature over `"amp-rc/1 harness\n"` ‖ JCS(proof without `sig`) (3.2): proof that
  the caller holds the key. `host` and `os` as in 6.3; `label`: 0..64 chars, the person's name for it
  (`AMP_HARNESS_LABEL`, else `""`); `mode`: `"interactive"` or `"daemon"` (12.6).
- Checks, in order: profile and exactly these 11 members → `400 malformed`; `v`, `alg` → `400
  unsupported_version`/`unsupported_alg`; `harness_id` is the path's and `fp(harness_pub) == harness_id` → `400
  malformed`; the signature → `403 bad_signature`; `ts` ±60 s → `400 stale_ts` (with `now_ms`); the nonce unused
  for this harness in 120 s → `400 replayed_nonce`; the `harness_id` isn't already owned by another user → `409
  harness_owned_elsewhere`; ≤ 10 calls a minute per harness → `429 rate_limited`.
- `200 {"harness_id", "first_seen_at_ms", "last_seen_at_ms"}`. It updates `host`, `os`, `label`, `mode`,
  `last_seen_at`, and the agent token used (`agent_token_id`, null with OAuth). The key never changes for an id.
- The harness calls it when a TUI enables `/remote` and when a daemon starts, before it registers or resumes its
  relay session (12.6), and again once a day while running. Best-effort for an interactive TUI (a failure only
  means AMP approval isn't available, which the TUI says once). A daemon needs it for AMP approval and retries it,
  but it never holds up the relay session: against an AMP that doesn't serve `/harness/v1/` yet, or a token amp-api
  refuses, it does what 13.1 says.

`GET /api/remote/harnesses` (browser)

```json
{"harnesses": [{
  "harness_id": "…", "harness_pub": "<b64u raw>", "harness_fp_display": "29CA-E6B5-00C2-66CB",
  "host": "amp-agent-1", "os": "linux", "label": "homelab", "mode": "daemon",
  "first_seen_at_ms": …, "last_seen_at_ms": …,
  "live_session": {"session_id": "rs_…", "project": {"id": 2, "name": "AMP"}, "online": true}
}]}
```

- The caller's harnesses, newest `last_seen_at` first, at most 100. `live_session` is the newest live remote
  session of that harness (amp-api reads `remote_sessions`; `online` is from the row's holder heartbeat, best
  effort), else `null`.
- The browser MAY pin `harness_pub` from here, after checking `fp(harness_pub) == harness_id` (7.8.5).

#### 8.5.2 Device requests: the browser's side

`POST /api/remote/device-requests` (≤ 8 KiB): the body of 7.8.2.

- Checks, in order: profile, exactly the 10 request members and `sig` → `400 malformed`; the session is the
  caller's (`404 not_found` otherwise) and live (`410 session_ended`); `harness_id` is the session's → `400
  wrong_harness`; amp-api has a harness record for it → `409 harness_unknown`; `fp(device_pub) == device_id` →
  `400 malformed`; the signature → `403 bad_signature`; `ts` ±60 s → `400 stale_ts`; `request_id` unused → `409
  duplicate_request`; the org of the session's project allows AMP approval → `403 amp_approval_disabled`; ≤ 3
  pending requests per harness and ≤ 10 new requests a minute per person → `429 rate_limited`; the audit row
  `remote.device.request` → `503 audit_unavailable` (fail closed).
- `201 {"request_id", "state": "pending", "expires_at_ms"}`. amp-api then sends the hint (7.8.3).
- It doesn't require the harness to be online: a daemon that reconnects within the 10 minutes still sees it.

`GET /api/remote/device-requests?state=pending` (the AMP UI's approval prompt)

```json
{"requests": [{
  "request_id": "…", "state": "pending",
  "harness": {"harness_id": "…", "host": "amp-agent-1", "label": "homelab"},
  "session_id": "rs_…", "project": {"id": 2, "name": "AMP"},
  "device_id": "…", "device_fp_display": "X5PP-2GXB-…", "device_name": "Safari on iPhone",
  "user_agent": "Mozilla/5.0 (iPhone; …)", "created_at_ms": …, "expires_at_ms": …
}]}
```

- `state` is `pending` (the default) or `all` (the last 7 days, newest first, at most 100). The UI polls it every
  10 s while it is open, and shows a prompt (a banner on every page, and the Sessions page) for each pending one.
- `device_fp_display`: the display fingerprint (section 2) of `device_pub`; the requesting page shows the same.

`GET /api/remote/device-requests/:request_id`: the same object plus `decided_via` (`"ui"`, `"keyboard"` or
null), `decided_at_ms`, `result_code` (the harness's `failed` code, else null) and `revoked_at_ms` (when the
device was revoked after approval, else null; #6325). `state=all` rows carry the same members. The requesting page
polls it.

`POST /api/remote/device-requests/:request_id/approve` and `…/deny` (empty body)

- `200 {"request_id", "state": "approved" | "denied"}`; `409 already_decided {"state"}`; `410 request_expired`;
  `404 not_found` (not the caller's).
- **Approve requires a recent sign-in (#6308).** After `404` and before the state checks, amp-api finds when the
  caller's AMP sign-in happened, and refuses with `403 reauth_required {"max_auth_age_s": 43200}` when it is more
  than **12 h** ago (a deployment setting, `REMOTE_APPROVE_MAX_AUTH_AGE`, at most 18 h). The sign-in time is, in
  order:
  1. the `auth_time` claim of the caller's Dex ID token, when Dex sets it (newer Dex versions);
  2. otherwise the `created_at` of the `auth.login` audit row for the caller's Dex session id
     (`Identity.SessionID`, `DexSessionID` in `internal/auth`). That id follows the sign-in's nonce across
     oauth2-proxy's hourly refresh (`--cookie-refresh=1h`), and amp-api writes `auth.login` once per sign-in
     (#2440, migration 032), so its row is the sign-in time. Dex v2.42.0, the chart's version, takes this path.
  3. Neither (a session id derived only from `iat`, or no `auth.login` row because that best-effort write was
     lost): `403 reauth_required`. It fails closed; the chart makes oauth2-proxy send a nonce, so this needs a
     misconfiguration.

  A clock comparison only: no new table and no new claim. The UI answers `reauth_required` with "Sign in again
  to approve a device", signs the person out (`/oauth2/sign_out`) and back in, and returns to the prompt; the
  request's 10 minutes are enough. **Deny** isn't gated (it only reduces access), nor is the keyboard path (8.5.3,
  it needs the harness key).
- `GET /api/remote/device-requests?state=all` also feeds the **recently approved** list (#6308; with `state=all`
  each object also carries `decided_via` and `decided_at_ms`, as below): the AMP-wide
  banner shows every request of the caller that became `approved` or `pinned` with `decided_via: "ui"` in the last
  24 h ("Safari on iPhone, X5PP-2GXB-…, approved in AMP 14:02 for homelab"), with a one-click **Revoke** (8.3
  `DELETE /api/sessions/devices/:device_id`), until the person dismisses it. The Sessions page lists the same for 7
  days.
- Approve writes `remote.device.approve` fail closed (`503 audit_unavailable`); deny writes `remote.device.deny`
  best effort. Both send the hint.

`DELETE /api/remote/device-requests/:request_id`: the requester gives up. `pending` becomes `cancelled`; `204`.
Any other state is left as it is (`204`).

#### 8.5.3 Device requests: the harness's side (`/harness/v1/`)

Auth for every `/harness/v1/` call: the harness's own credential, verified exactly as for `/mcp` (8.4.3): a person's
MCP-audience OAuth token or an agent token. `amp_` tokens get `403 token_not_allowed`, agent accounts `403
agent_not_allowed`. The caller must own the harness record (`404 not_found` otherwise). Envoy routes `/harness/`
to amp-api's MCP listener with ext_authz off and a 30 s timeout; amp-api serves it next to `/mcp` behind the
same verifier. With auth disabled the routes don't exist (`404`), as for the relay.

`GET /harness/v1/harnesses/:harness_id/device-requests`

```json
{"requests": [{
  "request_id": "…", "state": "pending" | "approved" | "denied",
  "user_id": 1001, "user_email": "jsims@…",
  "request": {…the 10 members, as received…}, "sig": "<b64u>",
  "user_agent": "…", "created_at_ms": …, "expires_at_ms": …,
  "decided_via": "ui" | "keyboard" | null, "decided_at_ms": …|null
}]}
```

- The requests for this harness that aren't final, plus `denied` ones from the last 10 minutes (so the harness can
  send the `rejected` result), oldest first, at most 20. The harness runs 7.8.5 on each.

`POST /harness/v1/device-requests/:request_id/decision` (≤ 8 KiB): the keyboard's answer (7.8.4), exactly one
member (#6307):

```json
{"proof": {"v": 1, "alg": "ES256", "request_id": "…", "harness_id": "<fp>", "decision": "approve",
           "ts": 1792948799500, "nonce": "<22 chars>", "sig": "<86 chars>"}}
```

- `decision` is `"approve"` or `"deny"`. `sig` is the harness key's signature over `"amp-rc/1 device-decision\n"` ‖
  JCS(proof without `sig`) (3.2). The bearer credential above only says whose request it is; the proof says the
  harness itself decided, so the route can't be driven by a credential alone (8.4.1). The harness signs a proof
  only for an answer typed at its keyboard, after steps 1-7 of 7.8.5 passed on the `pending` request.
- Checks, in order: profile and exactly these 8 members → `400 malformed`; `v`, `alg` → `400
  unsupported_version`/`unsupported_alg`; `request_id` is the path's → `400 malformed`; the request exists and is
  the caller's → `404 not_found`; `harness_id` is the request's `harness_id` → `400 wrong_harness`; the signature,
  verified with `remote_harnesses.harness_pub` of that harness (8.5.4) → `403 bad_signature`; `ts` ±60 s → `400
  stale_ts` (with `now_ms`); the nonce unused for this harness in 120 s (the same per-harness nonce cache as 8.5.1)
  → `400 replayed_nonce`. Only then the state: `409 already_decided {"state"}` if it isn't `pending`, `410
  request_expired` if it has expired.
- `200 {"state"}`. Audited like the UI's, with `via: keyboard`: approve fail closed (`503 audit_unavailable`), deny
  best effort; both send the hint (7.8.3).
- A caller without the harness key (a leaked agent token or MCP OAuth token) gets `403 bad_signature` and can
  neither approve nor deny, so it can't deny every request either (nor fail one: `…/result` needs a proof too,
  #6322). A headless daemon (12.6) never calls this route.

`POST /harness/v1/device-requests/:request_id/result` (≤ 8 KiB): what the harness did with the request (7.8.5),
exactly one member, signed by the harness key (#6322):

```json
{"proof": {"v": 1, "alg": "ES256", "request_id": "…", "harness_id": "<fp>",
           "result": "pinned", "code": null, "pinned_until_ms": 1795540800000,
           "ts": 1792948799500, "nonce": "<22 chars>", "sig": "<86 chars>"}}
```

- `result` is `"pinned"` (with `code: null` and `pinned_until_ms` an integer > 0, the pin's end from 7.7) or
  `"failed"` (with `code` a 9.3 code, 1-64 characters of `[a-z0-9_]`, and `pinned_until_ms: null`). All 10 members
  are always present. `sig` is the harness key's signature over `"amp-rc/1 device-result\n"` ‖ JCS(proof without
  `sig`) (3.2): its own prefix, so a decision proof can't pass as a result or the other way round.
- Checks, in the same order as the decision's: profile and exactly these 10 members, with the `result`/`code`/
  `pinned_until_ms` combinations above → `400 malformed`; `v`, `alg` → `400 unsupported_version`/`unsupported_alg`;
  `request_id` is the path's → `400 malformed`; the request exists and is the caller's → `404 not_found`;
  `harness_id` is the request's `harness_id` → `400 wrong_harness`; the signature, verified with
  `remote_harnesses.harness_pub` of that harness → `403 bad_signature`; `ts` ±60 s → `400 stale_ts` (with `now_ms`);
  the nonce unused for this harness in 120 s (the same per-harness nonce cache as 8.5.1 and the decision) → `400
  replayed_nonce`. Only then the state: `pinned` moves `approved` to `pinned`; `failed` moves `pending` or
  `approved` to `failed` with the code; `409 already_decided {"state"}` if the request is already final (`expired`
  included).
- `200 {"state"}`.
- Why a proof (#6322): `failed` on a `pending` request is in effect a deny. With a bearer credential alone, a leaked
  agent or MCP OAuth token could fail every pending request; with the proof it gets `403 bad_signature`, as on the
  decision route. Unlike the decision, the harness signs a result for a daemon too: no person is involved, it is
  the harness reporting its own 7.8.5 outcome.

#### 8.5.4 Tables (amp-api migration; the relay's role gets no grant on either)

- `remote_harnesses(harness_id text PRIMARY KEY, user_id int NOT NULL REFERENCES users, harness_pub text NOT NULL,
  host text, os text, label text, mode text CHECK (mode IN ('interactive','daemon')), agent_token_id int NULL
  REFERENCES api_tokens, first_seen_at timestamptz, last_seen_at timestamptz)`.
- `remote_device_requests(request_id text PRIMARY KEY, user_id int NOT NULL, harness_id text NOT NULL REFERENCES
  remote_harnesses, session_id text NOT NULL, device_id text NOT NULL, request jsonb NOT NULL, sig text NOT NULL,
  user_agent text, state text NOT NULL CHECK (state IN ('pending','approved','denied','expired','cancelled','pinned','failed')),
  decided_via text NULL, decided_by int NULL, decided_at timestamptz NULL, result_code text NULL,
  created_at timestamptz NOT NULL, expires_at timestamptz NOT NULL)`, with an index on `(harness_id, state)`. A
  sweep moves overdue rows to `expired` and deletes final rows after 7 days. Migration 071 (#6325) adds
  `revoked_at timestamptz NULL` and `revoked_by int NULL`: a device revoke (8.3) stamps them on the owner's
  `approved` and `pinned` rows. The revoke routes are the relay's, so it does that through
  `relay_revoke_device_requests(user_id, device_id)` (`''` = all devices): `SECURITY DEFINER`, `EXECUTE` for the
  relay's role only. It can't add a request or change a state, so the relay can still only reduce access (T-R-1);
  the relay's role still has no grant on either table. Migration 072 (#6344) adds
  `relay_amp_approved_device(user_id, harness_id, request_id, device_id)`, also `SECURITY DEFINER` with `EXECUTE`
  for the relay's role only: it returns the request's `device_pub` and `device_name` when that row is the user's,
  for that harness and device, `approved` or `pinned`, and not revoked; nothing otherwise. It reads one row and
  writes nothing. The relay calls it only for an accepted, harness-signed `pair_result` with `via: "amp"` (7.6).
  amp-relay's schema version (13.1) is raised to 072.
- `remote_sessions` gains `agent_token_id int NULL`, `mode text NOT NULL DEFAULT 'interactive'` and `label text`
  (12.6), written by the relay at register and refresh, and `proven_at timestamptz NULL` (#6305), set by the relay
  when it accepts the session's first envelope (12.6). The migration sets `proven_at = started_at` on existing rows,
  so sessions live at the upgrade are neither ended as `unproven` nor hidden from `by-harness`.
- `api_tokens.scope`'s CHECK gains `'agent'`.

## 9. Error and refusal codes

### 9.1 HTTP (`code` member)

| Status | `code` | Meaning |
|---|---|---|
| 400 | `malformed` | Bad JSON, a profile violation (3.3), a bad shape, or `fp(pub) != id` |
| 400 | `unsupported_version` | No common protocol version (`supported_versions` included) |
| 400 | `unsupported_alg` | `alg` isn't `ES256` |
| 400 | `wrong_session` / `wrong_harness` | The envelope doesn't match the session in the path |
| 400 | `stale_ts` | Outside ±60 s |
| 400 | `replayed_nonce` | A signed proof whose nonce was already used: the token refresh proof (8.2), the harness-identity publish proof (8.5.1), the keyboard device-decision proof or the device-result proof (8.5.3) |
| 401 | `unauthenticated` | No credential, or an invalid one |
| 401 | `token_expired` | The connect token has expired; refresh it |
| 403 | `token_not_allowed` | An `amp_` API token on the harness leg |
| 403 | `agent_not_allowed` | An agent account |
| 403 | `not_ui_channel` | The browser leg was called by something other than a person in the web UI |
| 403 | `cross_site` | A cross-site request, or a foreign Origin |
| 403 | `remote_disabled` | The org setting is off |
| 403 | `unknown_device` / `device_expired` / `bad_signature` | The relay's early command checks (5.8), or a token refresh proof not signed by the session's harness key (8.2) |
| 404 | `not_found` | No such session, or not the caller's (deliberately the same) |
| 409 | `harness_offline` | No live command stream, or the heartbeat is older than 60 s |
| 409 | `seq_gap` | Events aren't contiguous (`expected_seq`) |
| 409 | `pairing_unavailable` / `pairing_expired` | No matching pairing window |
| 410 | `session_ended` | The session has ended (`reason`) |
| 413 | `too_large` | Over the size limit |
| 415 | `unsupported_media_type` | Not JSON |
| 429 | `rate_limited` / `too_many_sessions` / `too_many_viewers` / `pairing_locked` | With `Retry-After` and `retry_after_s` |
| 503 | `audit_unavailable` | A fail-closed audit write failed (enable, pair; #6251: agent token create, device request, device approve) |
| 403 | `token.scope_denied` | #6251: an agent token on amp-api's REST `/api/...` (8.4.2) |
| 403 | `amp_approval_disabled` | #6251: the org allows only keyboard pairing (7.8) |
| 403 | `reauth_required` | #6308: approving a device needs an AMP sign-in at most `max_auth_age_s` old (8.5.2) |
| 409 | `token_limit` | #6251: 20 live agent tokens already |
| 409 | `harness_unknown` / `harness_owned_elsewhere` | #6251: no harness record for a device request; a harness id registered to another person (8.5) |
| 409 | `duplicate_request` / `already_decided` | #6251: a reused `request_id`; a decision on a request that isn't pending |
| 410 | `request_expired` | #6251: the device request's 10 minutes have passed |

### 9.2 Harness command refusals (`refused.code`)

`too_large`, `malformed`, `unsupported_version`, `unsupported_alg`, `wrong_session`, `wrong_harness`,
`unknown_device`, `device_expired`, `bad_signature`, `stale_ts`, `replayed_nonce`, `seq_not_increasing`,
`unknown_op`, `invalid_body`, `rate_limited`, `queue_full`, `internal_error`; for `history` (#6245, 6.6.3):
`bad_cursor`, `history_unavailable`; for `slash` (#6249, 5.9.2): `unknown_command`, `local_only`,
`invalid_args`, `busy`; for `answer` (5.9.4): `unknown_question`, `local_only`, `answer_failed`; for `attach`
and `prompt.attachments` (5.9.5): `upload_too_large`, `upload_quota`, `unknown_upload`, `bad_chunk`,
`upload_mismatch`.

### 9.3 Pairing (`pair_result.code`)

`malformed`, `unsupported_version`, `wrong_session`, `wrong_harness`, `unknown_pairing`, `pairing_expired`,
`pairing_locked`, `wrong_user`, `device_id_mismatch`, `stale_ts`, `bad_mac`, `bad_signature`, `rejected`; for a
device approved in AMP (#6251, 7.8.5): `replayed_request`, `request_expired`, `amp_approval_disabled`.

### 9.4 Browser-side verdicts on events (local only, never sent)

`ok`, `duplicate`, `ignored_unknown_op`, `too_large`, `malformed`, `unsupported_version`, `unsupported_alg`,
`wrong_session`, `wrong_harness`, `bad_signature`.

Clients MUST treat an unknown `code` as a generic failure of that HTTP status. New codes are additive within v1.

## 10. Limits and timeouts

| Item | Value | Enforced by |
|---|---|---|
| Command envelope | ≤ 65 536 bytes | relay, harness |
| Prompt text | 1..49 152 UTF-8 bytes | harness, relay (via the envelope size); the UI checks before sending |
| Event envelope | ≤ 1 048 576 bytes | harness, relay, browser |
| Event batch | ≤ 64 envelopes and ≤ 2 MiB | relay |
| Event bytes per session | 2 MiB/s, burst 8 MiB (`429 rate_limited`) | relay |
| Viewer queue | 512 frames and 4 MiB per viewer; 16 MiB for all the viewers of one person's sessions on one relay replica; 64 MiB for all viewers on one relay replica. A viewer past any of them is dropped and resumes with `Last-Event-ID`. The per-person bound keeps one person's stalled viewers from using up the replica's and getting other people's viewers dropped (#2398) | relay |
| Stream write | 30 s per write; a client that stops reading is dropped | relay |
| `tool_start.arguments_json` / `tool_end.text` / deltas | ≤ 16 KiB / 32 KiB / 16 KiB | harness |
| Register and pair request bodies | ≤ 8 KiB | relay |
| Prompts | 20/min per session, burst 5 | relay and harness |
| Other ops | 120/min per session | relay and harness |
| Registrations | 10/min per user; 5 live sessions per user | relay |
| Viewers | 3 concurrent streams per session; 20 attaches/min | relay |
| Pairing | 5 tries per secret (harness), 5 requests per `pairing_id` (relay); secret TTL 5 min; single use | harness, relay |
| Follow-up queue | 5 prompts | harness |
| Command `ts` window | ±60 s; nonces kept ≥ 120 s | harness (relay checks `ts` too) |
| Command TTL while offline | none: refused immediately (`409 harness_offline`) | relay |
| SSE keepalive | a comment every 20 s, both streams | relay |
| Harness heartbeat | every 20 s; offline after 60 s | harness, relay |
| Silence reconnect | 60 s without bytes | harness, browser |
| Connect token | 15 min; refresh at 10 min | relay |
| Idle timeout | none by default; an org may set 5-240 min without remote activity (#2424) | harness (authoritative), relay (backstop: +60 s) |
| Max lifetime | none by default; an org may set 1-720 h from registration (#2424) | harness, relay |
| Device pin | 30 days (org: 0-30 days) | harness, browser |
| Resync buffer | 200 events or 2 MiB, whichever is smaller; 10 min TTL; in memory only | relay |
| Events held for the relay (outage cap) | 200 events and 2 MiB (signed and unsigned together); the oldest unsigned ones are dropped beyond it; one batch takes at most half | harness (#2438) |
| Missing ack in the UI | 10 s (also for a `history_page`) | browser |
| `history` command | `limit` 1..500 ChatEvents; ≤ 20/min per device (harness MAY refuse more); counts as an "other op" | harness, relay |
| `history_page` event | ≤ 512 KiB envelope; ≤ `limit` and ≤ 500 ChatEvents; at least one whole entry; never buffered by the relay | harness, relay |
| History cursor | `^[A-Za-z0-9_-]{1,128}$`, opaque, valid for the remote session's life | harness |
| `slash` args | ≤ 4096 bytes for `compact`; ≤ 256 bytes, one line, for the others (#6249) | harness |
| `slash` output (`ack.output`) | ≤ 16 KiB plain text | harness |
| `commands` event | ≤ 64 commands and ≤ 64 local-only names; kept in the relay's snapshot slot | harness, relay |
| `answer` text | 1..4096 bytes; ≥ one of `option`, `text` | harness |
| `questions` ChatEvent | `title` ≤ 200 chars, `text` ≤ 4096 bytes, ≤ 4 options | harness |
| Attachment file | ≤ 10 MiB (10 485 760 bytes); images are sniffed PNG/JPEG/GIF/WebP | harness |
| `attach` chunk | exactly 40 960 bytes before b64u (the last one 1..40 960), in order, one in flight per device | browser, harness |
| `attach` chunk rate | 300/min per session, burst 20 (own bucket; `start`/`cancel` are other ops) | relay, harness |
| Uploads | 1 in progress per device; 8 ready-but-unsent per session; 100 MiB on disk per remote session; ≤ 4 per prompt | harness |
| Upload timeouts | 120 s without a chunk drops it; a ready upload no prompt names is deleted after 1 h or at the session's end | harness |
| Agent tokens (#6251) | ≤ 20 live per person; `expires_in_days` 0..365, default 90 (0 = never) | amp-api |
| Device requests (#6251) | pending ≤ 10 min, approved-but-not-pinned ≤ 10 min; ≤ 3 pending per harness; ≤ 10 new a minute per person; final rows kept 7 days | amp-api |
| Device request poll | harness: on a hint, on every command-stream connect, and every 30 s while one isn't final; requesting page: every 3 s; approval UI: every 10 s | harness, browser |
| Harness identity publish | ≤ 10/min per harness; daemon: on start and daily | amp-api |
| Envoy `/harness/` (#6251) | `timeout: 30s`, ext_authz off, to amp-api's MCP listener | Helm |
| Envoy `/relay/` | The command stream: `timeout: 0s`, `idle_timeout: 120s` (`relay.streamIdleTimeout`), `max_stream_duration: 12h` (`relay.maxStreamDuration`, per stream: the harness reopens it); the other calls `timeout: 30s` (`relay.requestTimeout`) | Helm |
| Envoy `/api/sessions/` | `…/events` as the command stream; the other calls `timeout: 30s` | Helm |

**Remote activity**, for the idle timer, is a command the harness accepted or a new viewer attach. Events the
harness sends don't count.

**Keepalives and proxies (#2424).** With no session limit a stream can stay open for days, so every hop must
keep it. The relay writes `: ka` every 20 s on both streams and the harness posts a heartbeat every 20 s, well
inside Envoy's 120 s stream idle timeout (#2399). Keepalives can't help with a proxy that caps a whole request:
whatever runs in front of Envoy is the deployment's choice, and it must not cut a stream that is quiet for less
than 60 s. For example, Traefik v3's entry point `respondingTimeouts.readTimeout` defaults to 60 s and cuts SSE
streams, so a deployment that puts Traefik in front of AMP sets it to 0 (KB how-to/remote-control-local-test.md). When a hop cuts one anyway (Envoy's 12 h
`max_stream_duration`, a proxy restart), the harness and the browser reopen it at once.

## 11. Buffering, resume and presence

- The relay keeps one ring per session: the newest events within **200 events / 2 MiB / 10 minutes**, evicting
  the oldest first. The latest `hello` and `status`, and since #6249 the latest `commands` (5.9.1), are kept
  outside the ring (the snapshot slot).
- **Which service serves what (#2387).** The relay is its own service, **amp-relay** (`cmd/relay`, image
  `amp-relay`, Deployment `amp-relay`), sharing the database and the Go packages with amp-api:

  | Endpoint | Served by |
  |---|---|
  | `/relay/v1/...` (harness leg, all of 8.2) | amp-relay (public `:3002`) |
  | `/api/sessions`, `/api/sessions/...` (browser leg, all of 8.3, incl. `revoke-all`) | amp-relay (public `:3002`) |
  | `/internal/relay/...` (forwarding between relay replicas; `ctl/end`, `ctl/device-revoked`, `ctl/presence`) | amp-relay (internal `:3003`, cluster token) |
  | `GET`/`PUT /api/orgs/:id/remote-control` (org policy) | amp-api |
  | `GET /api/me` `capabilities.remote_control` | amp-api |
  | `/api/agent-tokens` (8.4.5), `/api/remote/harnesses`, `/api/remote/device-requests...` (8.5) | amp-api (REST) |
  | `/harness/v1/...` (8.5.1, 8.5.3) | amp-api (MCP listener, the `/mcp` verifier) |
  | `/api/sessions/by-harness/:harness_id` (12.6) | amp-relay (public `:3002`) |
  | `/internal/relay/ctl/device-request` (7.8.3) | amp-relay (internal `:3003`, cluster token), called by amp-api |
  | migrations, the idle/lifetime sweep | amp-api migrates; amp-relay runs the sweep |

  amp-api serves none of the relay's routes and doesn't link the relay code, so with no amp-relay pod
  running nobody can reach a harness. amp-relay never migrates the database: it waits for amp-api's
  remote control migration. Its replicas join the same replica group (`api_nodes`) as amp-api's, which is
  how relay replicas find a session's holder and how amp-api reaches it, but they never run project actors.
  Each `api_nodes` row records the database role that registered it (`registered_by`, filled by Postgres).
  Row-level security lets the relay's role write only its own rows, and amp-api sends its cluster token only
  to project owners registered by amp-api's role, so a compromised relay can't point an amp-api replica's
  address at itself to receive that token (#2398).
- The ring lives only in the memory of the relay replica that holds the harness connection. It is **never** written to
  Postgres, the logs or traces, and it is dropped when the session ends.
- **Multiple replicas.** The `remote_sessions` row names the replica that holds the session (`holder_node`):
  the replica that registered it, until that one is gone. Every call for a session, on either leg (the
  browser's stream, commands, pairing, disconnect; the harness's command stream, events, heartbeat, pairing
  window, `DELETE`), is served on the holder. A call that lands on another replica is proxied over the
  internal `:3003` listener with `X-AMP-Cluster-Token`, in the same way as project actors: SSE streams are
  proxied as they flow, and a request is sent again only when it certainly wasn't delivered (the connection
  failed, or the target answered that it doesn't hold the session). The Postgres NOTIFY relay is never used
  for events.
  - Ends started on another replica (the org switch, revoke-all, the idle/lifetime sweep) reach the holder by
    a control call, which closes its streams; revoke-all's `device_revoked` and the presence shown by
    `GET /api/sessions` come from the holder the same way. The holder also checks its sessions against
    Postgres every few seconds, as a backstop.
  - The per-session limits (prompt and op rates, viewers, attaches, pairing tries) are enforced on the holder,
    which sees all of the session's traffic, so they hold across replicas. The registration limit is also
    checked against the sessions started in the last minute in Postgres.
  - After an end, every replica answers the connect token with `410` and the reason (Postgres keeps the
    ended session's token hash).
  - A proxied call carries no caller credentials (#2390): the `Cookie` (the oauth2-proxy session), the
    headers ext_authz passes upstream and, on the browser leg, `Authorization` are removed. The holder trusts
    only the verified-principal header, and only behind the cluster token. The harness leg keeps
    `Authorization`: its connect token is checked again on the holder.
- **Failover.** A replica takes a session over only when the holder's cluster heartbeat is older than the
  cluster TTL (10 s; at once after a graceful shutdown). Until the harness reconnects, the session is offline
  there: viewers attach with `online: false` and commands get `409 harness_offline`. The harness reconnects to
  whichever replica it reaches, which passes it to the new holder. That replica has an empty buffer and doesn't know the
  session's `accepted_through`: until it accepts a batch it answers a token refresh with `accepted_through: null`
  (8.2, #6304), and it accepts the harness's next batch as the new start, whatever its first seq, and a viewer that asked to resume from an earlier seq
  gets a `gap` frame. A replica that was judged gone and comes back releases such sessions: their streams
  close without an `end`, and the harness and viewers reconnect to the new holder.
- **Browser reconnect.** It reconnects with `Last-Event-ID` (`EventSource` does that itself), or with `from_seq`
  after a manual reopen. It drops duplicates by seq.
- **Harness outage cap and resync (#2438).** While the relay is out of reach (an outage, a sleep, the relay
  switched off) and the chat keeps going, the harness holds the events it hasn't delivered, but **at most 200
  events and 2 MiB** together, the same as the relay's buffer: holding more would only be replayed past what a
  viewer can resume from. It keeps them unsigned until it batches them (6.1); one batch takes at most half the
  limit, so the other half keeps the newest events while that batch waits. Past the limit it drops the
  **oldest** unsigned events. When it next signs a batch after a drop, it first sends a `chat_event`
  `notice {level: "warn", code: "events_dropped", text}` at the place of the gap (the text says how many were
  dropped), then the newest events it kept (the transcript tail). Once the relay has accepted that notice (so it
  is reachable again), the harness sends a fresh snapshot: a `hello` (with the current `status`) and a `queue`
  chat event with the follow-up queue as it is now. The page resyncs from the notice, that snapshot and what
  follows, instead of a replay of the whole outage:
  - On `events_dropped` the browser treats everything before it as possibly incomplete: it clears the current
    run, compaction and live thinking, and shows a tool call still without a result as "result not
    available" (its result may still arrive in the tail). It shows the notice. The `hello`/`status` and `queue`
    that follow restore the status bar and the queue; events from the tail apply as usual (a delta whose
    `message_start` was dropped starts its message there, as after a buffer gap).
  - The same notice and snapshot follow when the harness's own chat feed dropped events before the link read
    them.
  - The wire is unchanged (a `notice` code within v1). A browser from before #2438 shows the notice and
    resyncs its status bar from the `hello`; only the clearing of the run is new.
- **Replay from the laptop's own transcript** (when the buffer can't cover a gap) is section 6.6 (#6245): after a
  `gap` frame or an `events_dropped` notice, a browser whose harness advertises `history` asks for a fresh
  latest page, which the harness rebuilds from its session file. The ring's role is unchanged, and a
  `history_page` never enters it.
- **Presence.** The harness is online while its command stream is open **and** a heartbeat has arrived within
  60 s. Viewers get `relay {online|offline}`, and offline sessions refuse commands.

## 12. Session lifecycle, policy and audit

### 12.1 States

`active` (online or offline), then `ended` (with a reason). An ended session never comes back: `/remote` on the
laptop registers a new session, and the device pins still apply.

### 12.2 End reasons (`bye.reason`, `end.reason`, `relay ended.reason`, `410` `reason`)

| Reason | Trigger |
|---|---|
| `harness_ended` | `/remote off`, harness exit, or `DELETE` without a reason |
| `detached` | A signed `detach` command |
| `disconnected` | The browser's Disconnect endpoint |
| `revoked` | Revoke-all |
| `access_lost` | The owner can no longer see the session's project: removed from its team or org, the team unlinked, an admin role removed (#2455; `revoked` before) |
| `deactivated` | The owner's AMP account was deactivated (#2455; `revoked` before) |
| `policy_off` | The org or instance switch was turned off |
| `idle` | The org's idle limit without remote activity (only when the org set one, #2424) |
| `expired` | The org's lifetime since registration (only when the org set one, #2424) |
| `replaced` | Command stream only: a newer stream of the same session took over (not a session end) |
| `token_revoked` | #6251: the agent token the session was registered or last refreshed with was revoked (8.4.4) |
| `superseded` | #6251: the same daemon registered a new session and that session proved the harness key (its first envelope accepted, 12.6, #6305) |
| `unproven` | #6305: no envelope was accepted within 120 s of registration (8.2) |
| `killed` | Reserved for the M2 admin kill |

Every path ends in under 5 s. The relay closes all of the session's streams (R-M7).

The harness and the session page show each reason in its own words. A client that meets a reason it doesn't know
(an older harness or page against a newer AMP) says the session ended and names the reason; it never retries.

### 12.3 Re-checks

- On every reconnect, the harness re-reads the local disable switch, re-checks its own idle and lifetime
  deadlines when the org set them (after sleep they may have passed, and then it ends locally), refreshes the
  token (the relay re-checks org policy) and reloads its pins.
- The relay re-checks org policy on register, on token refresh and on policy change.
- **Deactivating a person** (`POST /api/users/:id/deactivate`) ends all of their live sessions with reason
  `deactivated`, audited as `remote.disable`; amp-api tells the holder as for the org switch, so the streams close
  at once. The connect token of a deactivated owner is refused (`401`) on every replica even if that end
  didn't happen (#2390).
- **Losing access to the project** ends the session the same way (reason `access_lost`, audited as
  `remote.disable` with no actor when the relay finds it): amp-api checks right after a team member, a team, a
  project's team link, an org member or a global admin role is removed; the relay checks again on every token
  refresh (`410 session_ended`) and in its 30 s sweep, for access lost any other way (#2399).

### 12.4 Audit (D3: metadata only)

Every audit row has `project_id`, `actor_user_id` and `details = {session_id, device_id|null, key_fp|null,
harness_host, op}`. **No prompt text, tool output or secrets.**

| Action | When | Failure mode |
|---|---|---|
| `remote.enable` | Register | **Fail closed** (`503`) |
| `remote.disable` | `DELETE`, disconnect, revoke-all, policy off | Best effort |
| `remote.expire` | Idle or max lifetime | Best effort |
| `remote.pair` | Pair request forwarded | **Fail closed** (`503`) |
| `remote.pair.reject` | A `pair_result` of `rejected`, `failed` or `locked` | Best effort |
| `remote.device.revoke` | Revoke-all; per device (#6308, `DELETE /api/sessions/devices/:device_id`) | Best effort |
| `remote.attach` / `remote.detach` | Event stream opened (only that) / Disconnect or `detach`, or an event stream replaced by a newer one (`op: "replaced"`, #6413) | Best effort |
| `remote.prompt` | Forwarded prompt (`{len, sha256}`) | Best effort |
| `remote.stop` | Forwarded stop | Best effort |
| `remote.refused` | Relay refusal (sampled) | Best effort |
| `remote.policy.set` | Org PUT | Best effort |
| `remote.slash` | Forwarded `slash` (`{name}`, #6249) | Best effort |
| `remote.answer` | Forwarded `answer` (`{len}`) | Best effort |
| `remote.history` | Forwarded `history` (`{before_present, limit}`, sampled, 6.6.6) | Best effort |
| `remote.upload` | Forwarded `attach` `start` (`{size}`, never the name; #6314) | Best effort |
| `agent_token.create` / `agent_token.revoke` | #6251, amp-api: `{token_id, name, expires_at}` / `{token_id, sessions_ended}` | **Fail closed** (`503`) / best effort |
| `remote.device.request` | #6251, amp-api: a device request created (`{request_id, harness_id, device_id}`) | **Fail closed** (`503`) |
| `remote.device.approve` / `remote.device.deny` | #6251, amp-api: `{request_id, via: ui\|keyboard}` | **Fail closed** / best effort |

amp-relay writes these rows only through the database function `relay_record_audit` (#2399): it accepts only the
actions above that the relay records (not `remote.policy.set` or `remote.kill`), about a session the actor owns,
with the detail members above (`len`, `sha256`, `reason`, `code`, `channel`, `devices`, `sessions` too) as
short scalars, and fills the email, org, project, target and summary itself. The relay's database role can't
insert into `audit_log` or the webhook outbox. amp-api's webhook dispatcher takes the relay's rows from
`relay_audit_outbox` and renders and signs their deliveries from the stored row. #6249's `remote.slash`,
`remote.answer` and `remote.history` (with the detail members `name`, `size`, `limit` and `before_present`) are
accepted since migration 067; `remote.upload` since 070 (#6314). `name` is `remote.slash`'s command name only: no
row records a file name. An upload start was `remote.attach` with `size` before 070; that action now means only an
event stream opened, and the relay's required schema version (13.1 step 2) is 070.

The #6251 rows are written by amp-api with its own audit insert, not through `relay_record_audit`. `remote.enable`
records `auth: "agent_token"` and `token_id` when the session registered with one (the function's accepted detail
members gain `auth` and `token_id`), and amp-api's ends for `token_revoked` are `remote.disable`.

The harness also keeps a local log of remote ops (op, device, time, result), with no payloads.

### 12.5 What ends a session (#2424)

User decision, 2026-10-26: "I want the remote session to live, reconnect automatically and keep itself alive until
a user disconnects it." So by default a session has **no idle limit and no lifetime**. It ends only on:

- `/remote off` or quitting the chat on the laptop (`harness_ended`), or a signed `detach` (`detached`);
- **Disconnect** on the session page (`disconnected`), or **Revoke all** on Sessions (`revoked`);
- the org switch turned off (`policy_off`), the owner deactivated (`deactivated`) or losing access to the project (`access_lost`);
- an org admin's opt-in idle limit (`idle`) or lifetime (`expired`), when set (8.3 "Org policy").

The **relay's kill switch** (amp-relay scaled to 0, or `relay.enabled: false`) is a pause, not an end: the session
stays `active`, the harness keeps trying (8.2) and the page shows "Laptop offline", and both resume when the relay
is back. Sleep, network loss, a relay restart or rollout, and a relay outage of any length are the same.

**Harness restart.** (The interactive TUI; a daemon resumes its session, 12.6.) The harness has no chat resume: a
chat started again is a new chat, with remote control off until `/remote` (R-M2: it is turned on per session by a
local action). A chat that exits normally ends its
session. A chat that is killed, or a reboot, leaves its session `active` and offline in AMP's list. Each running
session holds a locked record in `<state>/remote-live/<session_id>.json` (0600; the AMP origin, session id and
harness id, never a token); the OS drops the lock when the process dies. The next `/remote` on that computer
ends every session whose record nobody holds (for the same AMP origin) with a signed token refresh and
`DELETE` (reason `harness_ended`), the same way as an end the relay missed (8.2), and then registers the new
session. Until then the left-behind session stays listed, and Disconnect on the web page ends it. Devices paired
before the restart keep working without pairing again, because pins belong to the harness install (7.7).

**What mitigates a forgotten session** (threat model T-H-6, which the idle limit used to cover):

- the `REMOTE ON` badge in the TUI footer, always visible while remote control is on;
- the session list on `/sessions` (live sessions, online or offline) with Disconnect, and **Revoke all**;
- the org switch, which ends every session in the org within seconds, and deactivation or lost access;
- device trust of at most 30 days (`device_pin_days`): an unpaired or expired device can't drive the session;
- every command is signed by a device the owner paired on the laptop (R-M4, R-M5), so a live session is useless to
  anyone else;
- an org that wants the old behaviour sets an idle limit and a lifetime.

### 12.6 A daemon keeps its identity across restarts (#6251)

The agent container runs amp-harness in a **headless remote daemon mode** (decision doc): no terminal, configured by
env, remote control on from the start. Its start, with `AMP_AGENT_TOKEN` set by the owner (8.4), is the local action
that turns remote control on (R-M2): no `/remote` is typed. A daemon restarts (an image update, a crash, a node
drain), and the people watching it must find it again without a new link. Three things stay stable.

**1. The harness identity.** `harness_id` is the fingerprint of the harness key (section 2), so it is stable for as
long as the key is. A daemon MUST keep its key, its pins (`remote-devices.json`) and its state directory on
persistent storage: the file credential store (`AMP_CREDENTIAL_STORE=file`; there is no keychain in the container)
under `$XDG_CONFIG_HOME/amp-harness/`, and `<state>` under `$XDG_STATE_HOME/amp-harness/`, both on the container's
volume (the container ticket names the paths). A daemon whose key is gone mints a new one: that is a new harness,
whose devices must be approved again (7.8); AMP still lists the old record until it is forgotten. The daemon
publishes its identity to amp-api on every start (8.5.1, `mode: "daemon"`).

**2. The remote session.** A daemon keeps one remote session and resumes it after a restart instead of
registering a new one:

- It keeps `<state>/remote-daemon.json` (0600): `{origin, project_id, session_id, harness_id, chat_session,
  accepted_through, seq_ceiling}`, where `chat_session` names its local chat session file, `accepted_through` is
  the last event seq the relay accepted and `seq_ceiling` is the highest event seq the daemon may sign (next
  bullet). Never a token. It rewrites the file (atomically) when these change; it may lag `accepted_through` by a
  few seconds, but never `seq_ceiling`.
- **The event seq never goes back (#6304).** The relay keeps `accepted_through` only in the holder's memory
  (section 11), so after a relay restart, a rollout or a failover it no longer knows it. A restarted daemon must
  not then start again at 1: every attached browser has applied seqs up to its `last_applied_seq` and would drop
  everything at or below it as `duplicate` (5.7 step 8), the `harness_restarted` notice included. So the daemon
  reserves its event seqs in blocks:
  - It never signs an event whose `seq` is above `seq_ceiling`. Before it signs one, it first raises
    `seq_ceiling` to that `seq + 999` (a block of 1000) and writes the record durably and atomically (temp file,
    fsync, rename, fsync the directory). A new session starts with `seq_ceiling = 0`, so its first event raises
    it to 1000. If the write fails, the daemon signs nothing past the old ceiling: the events wait unsigned
    (they count toward section 11's outage cap) and it retries the write.
  - Every seq any browser has applied was signed by some process of this daemon, so it is `<= seq_ceiling` as
    stored on disk.
  - A record without `seq_ceiling` (written before #6304) is not resumed: the daemon registers a new session
    (as when the session is gone, below).
- **On start**, with a record for the same origin, project and `harness_id`: it refreshes the session's connect
  token with the signed proof (`POST /relay/v1/sessions/:id/token`, 8.2), which works however long ago the last
  token expired as long as the session is live. The refresh answer carries the additive member
  **`accepted_through`**: the relay's last accepted seq for the session (0 before any event), or **`null`** when
  the holder doesn't know it (8.2). The daemon picks its next event seq like this:
  - a number `N`: it continues at `N + 1`. Seqs above `N` that the old process signed were never accepted, so no
    browser saw them, and the relay's contiguity check (6.1) holds. `N` above the stored `seq_ceiling` can't
    happen with a conforming daemon; if it does, the daemon continues at `N + 1` anyway and raises the ceiling
    before signing.
  - `null`: it continues at **`seq_ceiling + 1`** (the stored value; it raises the ceiling before signing, as
    above). That is above every seq a browser can have applied. The holder accepts that batch as the session's new
    start, as after a failover (section 11). Browsers don't need contiguity (5.7), and a viewer resuming from an
    earlier seq gets a `gap` frame.

  It then opens the command stream and sends `hello`, `status`, `commands` (5.9.1)
  and a `chat_event` `notice {level: "info", code: "harness_restarted", text: "The agent restarted."}`. Before it
  opens the command stream it reloads the per-device `last_seq` of the session (next bullet); the nonce cache
  starts empty.
- **Command state survives the restart.** The daemon keeps `<state>/remote-daemon-seq.json` (0600):
  `{session_id, last_seq: {<device_id>: <seq>}}`. At the commit of 5.6 step 11 it writes the new `last_seq`
  durably and atomically (write a temp file, fsync, rename, fsync the directory) and only then continues with
  step 12; so the value is on disk before any command is acted on, refused for `unknown_op` / `invalid_body` /
  later steps, or acknowledged. If the write fails, the command is not acted on and is refused with
  `internal_error` (9.2). On start, with a `remote-daemon.json` record it resumes, the daemon loads this file;
  a file for another `session_id`, or none, means every device starts at 0 (a new session's commands carry the
  new `session_id` and fail step 5 in any other session). When the daemon drops its session record it deletes
  this file too. Every command the old process accepted at step 11 has `seq <= last_seq[device_id]`, so a relay
  that replays it into the new process gets `seq_not_increasing`, whatever the browser's or the daemon's clock
  says. The nonce cache needs no persistence: within one session, a reused nonce on an accepted command is
  already caught by `seq`. A command signed before the restart that the old process never received (the relay
  held it) can still be accepted once, if it arrives within the ±60 s window of 5.5; that is the same delay the
  relay can impose without a restart, not a replay. There is no rule comparing a command's `ts` with the moment
  the process started: the only `ts` check is 5.5's ±60 s window, so a browser whose clock is within that window
  is never refused after a restart. A device's next command is signed with `seq = max(last_sent + 1,
  Date.now())` (5.3), which is above anything it sent before, so it passes; a tab whose `last_sent` was lost and
  whose clock is behind gets `seq_not_increasing` with `last_seq` and re-signs once (5.3).
- Events it had signed but the relay hadn't accepted before the restart are lost; the `harness_restarted` notice
  marks the place. A browser treats it like `events_dropped` (section 11): it clears the open run and asks for a
  fresh latest history page (6.6.4), which the daemon builds from the same chat session file.
- **When the session is gone** (`410`, the relay's `404`, `403 remote_disabled` that later clears): the daemon drops
  the record and registers a new session (`POST /relay/v1/sessions` with `mode: "daemon"`, 8.2), and writes the new
  record. **Supersede needs the harness key (#6305).** Registration carries only public values (`harness_id`,
  `harness_pub`) and a credential many programs hold (the owner's OAuth token, any of their agent tokens), so it
  ends nothing. The relay supersedes when the new session is **proven**: when it accepts the session's first
  envelope, which it verifies with the registered `harness_pub` (5.7 steps 1-7; registration already checked
  `fp(harness_pub) == harness_id`). In one transaction it sets `remote_sessions.proven_at` (compare-and-set from
  null, so it happens once, on whichever replica holds the session) and ends every other live session of the same
  owner, the same `harness_id` and the same project that started before this one, with the reason
  **`superseded`** (12.2). A daemon therefore shows as one live session, and a registration that can't sign never
  ends the real one; it ends itself with reason `unproven` after 120 s (8.2). A daemon posts its `hello` right
  after registering, so the old session ends within seconds of the new one coming up.
- **Chat continuity.** The daemon reopens the same local chat session (`chat_session`) after a restart, so history
  (6.6) continues across restarts and across new remote sessions. A new chat session is started only when the file
  is missing or unreadable (the daemon says so in a notice).
- The `remote-live/` lock records of 12.5 carry `mode`; an interactive `/remote` on the same computer never ends a
  record whose `mode` is `daemon` (the daemon resumes it itself).

**3. A stable address for viewers.**

- **Same session:** after a restart the session id is unchanged. The page shows "Agent offline" while the daemon is
  down and goes back online on its `hello`; the pins on both sides still apply. Nothing to re-find.
- **New session:** `GET /api/sessions/by-harness/:harness_id?project_id=N` (relay, browser leg, owner only) answers
  `200 {"session_id": "rs_…"}` with the owner's newest live **proven** session of that harness (and project, when
  given), or `404 not_found`. Unproven sessions are skipped (#6305), so a fake registration never becomes the
  address. The UI route **`/sessions/h/:harness_id`** calls it and then loads `/sessions/<session_id>` with a
  full page load (the key gate of section 15). The Sessions page and the agent-token list (8.4.5) link to this
  address for daemon harnesses, and a session page that gets `relay {type: "ended", reason: "superseded"}` offers
  "Open the agent's new session" through it. Device pins belong to the harness install (7.7), so a device paired
  before the restart drives the new session without pairing again; a browser pin is per `harness_id` too.

**What changes on the wire** (all additive within v1, section 13):
- `POST /relay/v1/sessions` takes optional `mode` (`"interactive"`, the default, or `"daemon"`) and `label` (0..64
  chars); the relay stores them on the session row (8.5.4) and lists them (8.3 `GET /api/sessions`: `mode`, `label`,
  and `auth`: `"oauth"` or `"agent_token"`).
- `POST …/token` answers `accepted_through` (`null` when the holder doesn't know it, #6304).
- `hello.harness` gains `mode` and `label`.
- The end reasons `superseded`, `token_revoked` and `unproven` (12.2), the notice code `harness_restarted`.
- `superseded` and `by-harness` act only on proven sessions (`remote_sessions.proven_at`, #6305).

An interactive TUI keeps the behaviour of 12.5 (a new remote session per `/remote`, `mode: "interactive"`); it
publishes its identity too (8.5.1), so AMP approval works for it.

## 13. Versioning and compatibility

- **The envelope's `v` is the protocol major version.** This document is `v: 1`. A receiver MUST refuse any
  other major version: `unsupported_version` as a refusal, an HTTP 400 or a browser verdict. The UI shows a clear
  "update" message. Nothing is ever half-applied.
- **Additive within v1** (no bump):
  - new event ops (browsers ignore them, 5.7 step 9)
  - new ChatEvent `type`s (ignored)
  - new members in event bodies (ignored)
  - new HTTP response members
  - new error codes (treated generically)
  - new command ops, **only** when the harness advertises them in `hello.ops`
  - a new member in an existing command's body, **only** under an advertised op that defines it: `prompt`'s
    `attachments` exists only when `attach` is in `hello.ops` (#6249, 5.9.5), so a harness that predates it
    never receives it
- #6251's additions are all of these kinds: the `pair_result.via`, `hello.harness.mode`/`label` and token-refresh
  `accepted_through` members (a number, or `null` when the holder doesn't know it, #6304), the register members `mode`/`label` (a relay that predates them ignores them), the
  `device_request` stream frame (a harness ignores an unknown frame), new end reasons (12.2: unknown reasons are
  shown, never retried), new signing domains for new messages, and new amp-api routes. An older relay refuses an
  `aat_` token (`401`), so a daemon needs a relay with #6251. The deploy order, and what a new harness does against
  an AMP or relay without #6251, are in 13.1.
- **Breaking** (needs `v: 2`): any change to the signing input, canonicalization, the envelope members, the
  meaning of an existing field, or the strictness of command bodies.
- **Harness leg URL versioning:** `/relay/v1/`. A future `/relay/v2/` may live alongside it. Register negotiates
  with `protocol_versions`.
- **E2E later (R-L1)** is negotiated as a feature: the harness sets a flag in `hello`, and E2E traffic uses a new
  op whose body carries ciphertext under keys from ECDH over the pinned P-256 keys. It's invisible to clients
  that don't negotiate it.
- **Backward compatibility (decision section 9):**
  - Old harness with new AMP: nothing changes.
  - New harness with old AMP: `404`, and the harness says "not available".
  - #2424 made `expires_at_ms` and `idle_timeout_s` nullable (no limit). A harness from before it can't parse the
    `null` and fails to turn remote control on. M1 is unreleased (remote-m1), so this was amended within v1;
    update the harness together with amp-relay. A harness from after it reads the old numbers as before.
  - Instance off: `404`. Org off: `403 remote_disabled`.
  - `RunEvent` and `run --json` are unchanged. DB changes are new tables and a new org setting only.

### 13.1 Rolling out #6249/#6251

**How prod deploys (constraint).** ArgoCD renders the chart from `main` HEAD and syncs it as soon as a change is
merged, but the amp-api, amp-relay and UI images run whatever `global.imageTag` (one Helm parameter for all of
them) someone last set by hand (`argocd app set amp -p global.imageTag=sha-…`). So a chart change goes live at
merge, while new images go live only at the next manual bump, possibly hours later. On 2026-12-06 that order
caused an outage: the chart shipped before its image. The harness ships separately, from a `harness-v*` tag
(`harness-release.yml`). The agent container image is built by `.github/workflows/agent-container.yml`, which
compiles amp-harness from source at the commit it builds, so its images appear on merges to `main` independently of
any harness release (step 6). The order below accounts for all of that.

**Order:**

1. **The amp-api image, with the migrations** (the bump to the release's `sha-…` tag). amp-api migrates on start,
   so the migrations and the code that uses them arrive together. The release applies seven migrations, 066-072:
   - `066_agent_tokens_device_requests`: the #6251 tables (8.4, 8.5.4) and `relay_agent_token_principal` (8.4.3);
     `remote_sessions.mode`/`label`/`proven_at` (backfilled) and `api_tokens.scope` `'agent'` (8.5.4).
   - `067_remote_relay_v2`: the relay's proven-session indexes, and `relay_record_audit` accepts the #6249 actions
     `remote.slash` (`name`), `remote.answer` and `remote.history` (12.4).
   - `068_relay_agent_token_audit`: `relay_record_audit` accepts the detail members `auth`/`token_id` (12.4).
   - `069_remote_device_approval_policy`: the org setting `orgs.remote_device_approval` (7.8.1); amp-api only.
   - `070_relay_upload_audit`: `relay_record_audit` accepts `remote.upload` (`size`, never a file name; 12.4).
   - `071_device_request_revoked`: `remote_device_requests.revoked_at`/`revoked_by` and
     `relay_revoke_device_requests` (8.5.2, 8.5.4; #6325).
   - `072_relay_amp_approved_device`: `relay_amp_approved_device`, which lets the relay learn a device pinned
     through AMP approval (7.8.5, 8.5.4; #6344).

   Every one MUST be additive: the function keeps accepting everything it accepted before, and nothing an older amp-api or
   amp-relay reads or calls is dropped or renamed. Rolling the tag back then needs no down-migration.
2. **amp-relay, in the same bump.** `remote.enable` fails closed (12.4). A new relay that passes `auth`/`token_id`
   (or a #6249 action) to a `relay_record_audit` that predates the migration would get `503 audit_unavailable`
   on every registration, OAuth ones included. So amp-relay MUST NOT become ready until the schema includes
   the newest migration it depends on: it has a compiled-in minimum migration version, `relay.SchemaVersion`
   (`v2/amp-api/internal/relay/schema.go`), which this release sets to `072_relay_amp_approved_device`, and its
   readiness check fails while the database is below it. One shared tag is therefore safe in either start order. If relay pods
   start before amp-api has migrated, they stay unready, and the old relay pods keep serving (rolling update)
   until amp-api finishes. No per-component tag is needed.
3. **The UI, in the same bump.** Its new screens call only amp-api (`/api/agent-tokens`, `/api/remote/...`) and the
   relay. While step 4 isn't live, a daemon can't publish its identity, so a device request for it gets `409
   harness_unknown`, and the UI says AMP approval isn't available for that harness yet. Link pairing works.
4. **The Helm/Envoy `/harness/` route (8.5.3, section 10 table), only after steps 1-3 are live.** It MUST NOT
   reach `main` in a form ArgoCD applies before the images run. Either it lands in a follow-up PR merged after the
   bump, or it sits behind a chart switch that is off in `values-production.yaml` and turned on after the bump (the
   Helm ticket picks the switch's name). Until then `/harness/` falls through to the web app (ext_authz, the HTML
   catch-all or a sign-in redirect). The harness treats that as "not available" (below), so nothing breaks; only
   AMP device approval waits for this step. Any other chart change in #6249/#6251 that needs the new images
   (new env, new ports, new routes) follows the same rule.
5. **The harness release** (`harness-v*` tag), once steps 1-4 are live in prod. A released harness still has to
   handle older servers (below), because people run it against any AMP.
6. **The agent container image** (#6287/#6292), last. `.github/workflows/agent-container.yml` builds
   `ghcr.io/<owner>/amp/agent` for linux/amd64 and linux/arm64, compiling amp-harness from source at the commit it
   builds (not from a released binary), and pushes one multi-arch manifest:
   - `sha-<7>` on **every push to `main`** that touches `v2/harness/**`, `v2/agent-container/**` or the workflow
     itself, so merging this release to `main` already publishes an agent image, before steps 1-5 are live;
   - `sha-<7>` and `<version>` on every `harness-v*` tag (`harness-v0.4.0` -> `0.4.0`), with no path filter;
   - on a manual `workflow_dispatch` run.

   Pull requests build both platforms without pushing. So this step is not "build the image" but "deploy it": run
   the agent container only from the `<version>` tag of the step 5 release (or a `sha-…` at or after it), and only
   once steps 1-5 are live. A `sha-…` image published at merge is not a release to run against prod.

For a rollback, reverse the order: turn off or revert the chart route (step 4), then roll the tag back. The
migration stays.

**A new harness against an AMP without #6251.** These rules hold for an interactive TUI and for a daemon. The
daemon keeps running in every case: it never exits or crash-loops over a missing server feature.

- **`/harness/v1/` isn't there.** Any of these on a `/harness/v1/` call means "this AMP doesn't serve agent
  tokens / device approval yet": `404`; any `3xx` (the harness never follows a redirect on `/harness/` calls, the
  same rule as `/relay/` (#2390), so its token is only sent to amp-api); or any answer whose body isn't a JSON
  object, whatever the status (the web app's HTML catch-all, a sign-in page, an oauth2-proxy `401`/`403` text
  body). Only an amp-api JSON error (`{"error", "code"}`, 8.1) is amp-api's own answer.
  - The harness logs one clear line, once per process and again only when the state changes: "AMP at
    `<origin>` is too old for agent tokens / device approval (no /harness/v1): AMP approval of new devices is
    off; paired devices still work". The TUI shows it once. A daemon writes it to its log.
  - AMP approval (7.8) is off, but nothing else is. The daemon still registers or resumes its relay session
    (12.6), and its existing pins (`remote-devices.json`) keep working. Link pairing (7.1-7.5) and keyboard approval
    still work wherever a keyboard exists.
  - It retries the identity publish slowly: every 10 minutes with ±20% jitter (inside the 10/min limit), instead of
    the daily cadence, until it gets a `200`. After that it goes back to daily and AMP approval turns on. No
    restart is needed.
- **The relay refuses the agent token.** An older relay doesn't know `aat_`. It tries the token as an OAuth JWT
  and answers `401 unauthenticated`, the same code a current relay gives a revoked, expired or unknown token
  (8.4.3). The harness tells the two apart by what amp-api said to the same token on the identity publish
  (8.5.1), which a daemon makes before it registers anyway (a TUI makes it when `/remote` is enabled):
  - **amp-api accepts the token (`200`), the relay `401`s it:** "the relay at `<origin>` is too old for agent
    tokens (needs #6251)". The harness keeps retrying registration slowly (every 10 minutes, ±20% jitter),
    because this is the transient state inside step 2 or a relay rollback. Nothing else changes.
  - **amp-api also refuses it (an amp-api JSON `401`):** "AMP refused the agent token (revoked, expired or
    mistyped): set a new AMP_AGENT_TOKEN". Remote control stays off, and a daemon doesn't retry with that token
    (8.4.4). It keeps running its local work, logs the line once an hour, and recovers on a restart with a new
    token.
  - **`/harness/v1/` isn't there** (the first bullet): this AMP predates #6251, so its relay doesn't know `aat_`
    either (or step 4 isn't live and the token really was refused; the harness can't tell, and doesn't ask `/mcp`,
    whose older verifier refuses `aat_` too). It logs "AMP at `<origin>` is too old for agent tokens, or the
    token was revoked: check it under Agent tokens in AMP" and retries both calls with the slow backoff.
  - **amp-api's `5xx`, or no answer:** the harness can't tell yet. It logs "can't reach AMP to check the agent
    token" and retries both calls with the slow backoff.
  - The harness logs the token only by its prefix (`aat_` + 6 chars, 8.4.3), in every line above.
- **The relay itself isn't there** (`404`, `3xx`, non-JSON on `/relay/`): unchanged, "Remote control isn't
  available on this AMP server" (8.2). A daemon logs it once and retries registration on the same slow backoff.

## 14. Sequence diagrams

### 14.1 Enable

```mermaid
sequenceDiagram
  autonumber
  actor U as Person at laptop
  participant H as amp-harness
  participant R as amp-relay
  participant DB as Postgres
  U->>H: /remote
  H->>H: check AMP_HARNESS_DISABLE_REMOTE, real OAuth login (not amp_ token), TLS or loopback
  H->>H: load or create the P-256 harness key (keychain), harness_id = fp(pub)
  H->>R: POST /relay/v1/sessions {protocol_versions, harness_id, harness_pub, host, project_id} (Bearer OAuth)
  R->>R: verify token (aud amp-mcp, person, not amp_), org policy, limits
  R->>DB: insert remote_sessions, audit remote.enable (fail closed)
  R-->>H: 201 {session_id, connect_token, expires_at_ms, idle_timeout_s, ...}
  H->>R: GET /relay/v1/sessions/:id/commands (SSE, Bearer rct_)
  R-->>H: event: viewers {count: 0}
  H->>R: POST .../events [hello seq 1]
  H->>H: mint pairing secret, POST .../pairings {pairing_id, expires_at_ms}
  H-->>U: REMOTE ON · 0 devices, link + QR (#p=secret&h=harness_id)
  loop every 20 s
    H->>R: POST .../heartbeat
    R-->>H: ": ka" on the command stream
  end
```

### 14.2 Pair

```mermaid
sequenceDiagram
  autonumber
  actor U as Person
  participant B as Browser (phone)
  participant R as amp-relay
  participant H as amp-harness
  U->>B: open link / scan QR
  B->>B: read #p and #h, then history.replaceState (drop the fragment)
  B->>R: GET /api/sessions/:id (cookie, Channel ui, owner)
  R-->>B: {harness_id, harness_pub, host, online}
  B->>B: harness_id == h ? fp(harness_pub) == h ?
  B->>B: load or create the non-extractable P-256 device key (IndexedDB)
  B->>R: GET /api/sessions/:id/events (SSE)
  B->>B: derive pairing_id, k_mac, k_sas, build request, mac + sig, show code 7324-7649
  B->>R: POST /api/sessions/:id/pair {request, mac, sig}
  R->>R: owner check, pairing window, tries < 5, audit remote.pair (fail closed)
  R->>H: event: pair_request {request, mac, sig, relay:{user_id, email, user_agent}}
  R-->>B: 202 pending
  H->>H: checks 7.5 (pairing_id, user, fp, ts, MAC, sig)
  H-->>U: Allow "Safari on iPhone" (jsims@...)? code 7324-7649 [y/N]
  U->>H: y
  H->>H: pin {device_id, device_pub, user_id, pinned_until = now + 30 d}, consume secret
  H->>R: POST .../events [pair_result accepted (device_id = B), status]
  R->>R: verify, upsert remote_devices
  R-->>B: event: envelope pair_result accepted
  B->>B: verify with harness_pub (fp == h), pin harness 30 d
```

### 14.3 Chat (with a queued follow-up)

```mermaid
sequenceDiagram
  autonumber
  participant B as Browser
  participant R as Relay
  participant H as Harness
  B->>B: envelope{op: prompt, seq = max(last+1, now), ts, nonce}, sign (device key)
  B->>R: POST /api/sessions/:id/commands
  R->>R: 5.8 checks (size, shape, session, device known, sig, ts, rate)
  R->>H: event: command (compacted, unchanged)
  R-->>B: 202 forwarded
  H->>H: 5.6 checks, commit nonce + seq
  H->>R: events [ack started, chat_event user_message(origin remote), run_start, message_start]
  R-->>B: event: envelope ...
  loop streaming (about every 100 ms)
    H->>R: events [text_delta / thinking_delta / tool_start / tool_end]
    R-->>B: event: envelope ...
  end
  B->>R: POST commands {op: prompt} (while busy)
  R->>H: event: command
  H->>R: events [ack queued (position 1), chat_event queue]
  H->>R: events [message_end(usage), run_end completed]
  H->>R: events [user_message (queued prompt), run_start, ...]
```

### 14.3a Attach with history (#6245)

```mermaid
sequenceDiagram
  autonumber
  participant B as Browser
  participant R as Relay
  participant H as Harness
  B->>R: GET /api/sessions/:id/events (no Last-Event-ID: a reload or a first open)
  R-->>B: attached, snapshot(hello{ops: [..., history]}, status), ring events 941..990
  B->>B: render the ring as today
  B->>R: POST commands {op: history, body: {before: null, limit: 200}}
  R->>H: event: command
  H->>H: 5.6 checks; at its place in the stream (after seq 995) rebuild the latest page from the session file + the open run's tail
  H->>R: events [history_page seq 996 {through_seq: 995, cursor: "e_412", ...}]
  R-->>B: event: envelope history_page (fanned out, not buffered)
  B->>B: replace the transcript up to 995 with the page; show "Load earlier"
  H->>R: events [text_delta seq 997 (live message_id, continues the page's open message)]
  R-->>B: event: envelope ...
  B->>R: POST commands {op: history, body: {before: "e_412", limit: 200}} (the person scrolls up)
  H->>R: events [history_page {through_seq: null, cursor: "e_201", ...}]
  B->>B: prepend, keep the scroll position
```

### 14.3b Slash command, answer and attachment (#6249)

```mermaid
sequenceDiagram
  autonumber
  participant B as Browser
  participant R as Relay
  participant H as Harness
  R-->>B: snapshot(hello{ops: [..., slash, answer, attach]}, status, commands{commands, local_only})
  B->>R: POST commands {op: slash, body: {name: "usage", args: null}}
  R->>H: event: command
  H->>H: 5.6 checks; "usage" is on the allowlist and in commands; run it, capture the text
  H->>R: events [chat_event notice{code: remote_slash}, ack done {output: "..."}]
  R-->>B: event: envelope ... (the page shows the output under the command)
  H->>R: events [chat_event questions{items: [{question_id: "tq_6249", answerable: true, options}]}]
  B->>R: POST commands {op: answer, body: {question_id: "tq_6249", option: 0, text: null}}
  H->>H: answer in AMP as the owner ("Chose: <label>")
  H->>R: events [ack done, chat_event questions{items: []}]
  B->>R: POST commands {op: attach, body: {phase: start, upload_id: "u1", name, mime, size, sha256}}
  H->>R: events [ack started]
  loop chunks 0..n-1, each after the previous one's 202
    B->>R: POST commands {op: attach, body: {phase: chunk, upload_id: "u1", index, data}}
    R->>H: event: command (middle chunks get no ack)
  end
  H->>H: size and sha256 match, the file is ready in <state>/uploads/...
  H->>R: events [ack done (the last chunk)]
  B->>R: POST commands {op: prompt, body: {text: "what is this?", client_msg_id, attachments: ["u1"]}}
  H->>R: events [ack started, user_message{attachments: [{upload_id: "u1", image: true}]}, run_start, ...]
```

### 14.4 Stop

```mermaid
sequenceDiagram
  autonumber
  participant B as Browser
  participant R as Relay
  participant H as Harness
  B->>R: POST commands {op: stop, body: {}}
  R->>H: event: command
  H->>H: verify, abort the manager reply (launched workers keep running, AMP #2858), clear the queue
  H->>R: events [ack done, chat_event queue{items: []}, notice "Stopped.", run_end aborted, status busy=false]
  R-->>B: event: envelope ...
  Note over B,H: A local Esc / /abort sends the same events, so every viewer sees the stop.
  Note over B,H: With no reply running, stop stops a compaction instead (5.9.6) and sends compaction{active: false} and the notice Compaction stopped.
```

### 14.5 Reconnect (laptop sleep, network loss, browser reload)

```mermaid
sequenceDiagram
  autonumber
  participant B as Browser
  participant R as Relay
  participant H as Harness
  Note over H: laptop sleeps
  R->>R: no heartbeat for 60 s, so offline
  R-->>B: event: relay {type: offline}
  B->>R: POST commands
  R-->>B: 409 harness_offline (never queued)
  Note over H: laptop wakes
  H->>H: org limits set and passed? then end locally + DELETE (none by default, #2424). Else re-check the switch and pins
  H->>R: POST .../token (OAuth + signed proof, even hours after the token expired), the relay re-checks policy
  H->>R: GET .../commands (SSE, new stream replaces the old)
  H->>R: POST events [hello (seq continues)]
  R-->>B: event: relay {type: online}, event: envelope hello
  Note over B: page reload or network drop on the phone
  B->>R: GET /api/sessions/:id/events (Last-Event-ID: 57)
  R-->>B: attached, snapshot(hello, status), [gap if 58 was evicted], events 58..
  B->>B: drop seq <= last applied
```

### 14.6 Expire and other endings

```mermaid
sequenceDiagram
  autonumber
  participant B as Browser
  participant R as Relay
  participant H as Harness
  alt the org's opt-in idle limit or lifetime (harness clock; none by default, #2424)
    H->>R: POST events [bye {reason: idle|expired}]
    H->>R: DELETE /relay/v1/sessions/:id {reason}
    R->>R: audit remote.expire, drop the buffer
  else Disconnect or revoke-all in the web app
    B->>R: POST /api/sessions/:id/disconnect (or /api/sessions/revoke-all)
    R->>H: event: device_revoked (revoke-all), then event: end {reason}
    R->>R: audit remote.disable / remote.device.revoke
  else org switch off
    R->>H: event: end {reason: policy_off}
  end
  R-->>B: event: relay {type: ended, reason}, the stream closes
  H->>H: REMOTE OFF, the local session continues
  Note over R: relay backstop (org limits only): idle + 60 s or expires_at, it ends the session itself
```

### 14.7 Daemon with an agent token, device approved in AMP, restart (#6251)

```mermaid
sequenceDiagram
  autonumber
  actor O as Owner (AMP web UI)
  participant B as Browser (phone)
  participant A as amp-api
  participant R as amp-relay
  participant H as amp-harness daemon
  O->>A: POST /api/agent-tokens {name, expires_in_days} (cookie, Channel ui)
  A-->>O: 201 {token, secret: aat_…} (shown once, set as AMP_AGENT_TOKEN)
  H->>A: PUT /harness/v1/harnesses/:hid {proof signed by the harness key} (Bearer aat_)
  H->>R: POST /relay/v1/sessions {…, mode: daemon} (Bearer aat_)
  R->>R: relay_agent_token_principal(hash) → owner, policy, limits (no supersede yet: not proven)
  R-->>H: 201 {session_id, connect_token}
  H->>R: GET …/commands, POST events [hello, status, commands]
  R->>R: hello verifies with the registered harness_pub → proven_at, end older sessions of hid (superseded)
  B->>R: GET /api/sessions/:id (or /sessions/h/:hid)
  B->>A: GET /api/remote/harnesses (harness_pub, fp == hid)
  B->>R: GET /api/sessions/:id/events (SSE)
  B->>A: POST /api/remote/device-requests {request signed by the device key}
  A->>R: ctl/device-request → event: device_request {request_id} (unsigned hint)
  H->>A: GET /harness/v1/harnesses/:hid/device-requests (pending)
  O->>A: POST /api/remote/device-requests/:rid/approve (shows the device fingerprint)
  A->>R: ctl/device-request → event: device_request {request_id}
  H->>A: GET …/device-requests (approved)
  H->>H: 7.8.5 checks, pin the device (30 d)
  H->>A: POST /harness/v1/device-requests/:rid/result {pinned}
  H->>R: POST events [pair_result accepted (pairing_id = rid, via amp), status]
  R-->>B: event: envelope pair_result
  B->>B: verify with harness_pub from amp-api, pin the harness
  Note over H: the container restarts
  H->>A: PUT /harness/v1/harnesses/:hid
  H->>R: POST …/token {proof} (Bearer aat_)
  R-->>H: 200 {connect_token, accepted_through: 812}
  H->>H: reload remote-daemon-seq.json (per-device last_seq, 12.6)
  Note over H,R: had the relay restarted too, it answers accepted_through: null and the daemon starts at seq_ceiling + 1 (12.6)
  H->>R: GET …/commands, POST events [hello seq 813, status, commands, notice harness_restarted]
  R-->>B: relay online, envelopes
  B->>R: POST commands {op: history, before: null}
```

## 15. Notes for implementers

**All teams**
- Run the vectors in CI (section 16). A mismatch is a contract bug: fix it and regenerate. Never edit a
  vector by hand.
- Never log envelopes, bodies, connect tokens, pairing secrets or keys. Log op, sizes, ids and codes.

**Go (amp-api module: amp-api and amp-relay)**
- **`Principal.Channel` / `InUI()` (epic 162) are on `main` but not on `remote-m1`**, which was cut from
  `harness-m4`. Before the browser leg can enforce `Channel == ui`, `main` has to be merged into `remote-m1`
  (the manager's call), or the relay ticket has to depend on that merge. Don't re-implement it differently.
- The REST listener (`:3001`) wraps everything in `authExceptHealth(restVerifier, …)`, whose audiences are the
  oauth2-proxy ones. The `/relay/v1/` routes need a **different** auth path: the MCP-audience verifier for
  register and token refresh, and the connect-token check for the rest. They must not sit behind
  `restVerifier`. `RejectCrossSiteWrites` is harmless there (the harness sends no `Origin`).
- Use a JCS implementation, not `encoding/json`, for canonical bytes. Parse with `UseNumber()` and reject
  duplicate keys and non-integer numbers.
- Signatures: `ecdsa.ParseUncompressedPublicKey(elliptic.P256(), raw)` (Go 1.25) and
  `ecdsa.Verify(pub, sha256(input), r, s)` with r and s taken from the 64 bytes. `VerifyASN1` is the wrong
  function, because it expects DER.
- Store the forwarded command as `json.RawMessage` after `json.Compact`, so no SSE `data:` line contains a raw
  newline.
- The existing error helper `jsonErr` writes only `{"error"}`. Add the `code` member for these routes without
  changing the helper's behaviour for other routes.
- Rate-limit `refused` audit rows; audit `remote.enable` and `remote.pair` fail closed (the audit insert is
  best effort everywhere else today).
- #6251: `auth.IsAPIToken` stays `amp_`-only; add an `aat_` check next to it and route both through
  `identityFromAPIToken` with the prefix-must-match-scope rule (8.4.3). The relay's lookup-only verifier keeps
  refusing `amp_` without a read and calls `relay_agent_token_principal` for `aat_`. The relay's database role gets
  `EXECUTE` on that function and **no** grant on `api_tokens`, `remote_harnesses` or `remote_device_requests`.
  `/harness/v1/` sits on the MCP listener's mux behind the same `verifier.Middleware` as `/mcp`, outside the
  streamable handler.

**Rust (harness)**
- Add `p256 = { version = "0.13", features = ["ecdsa", "sha256"] }` (or use ring/aws-lc-rs with the FIXED
  signature format). Don't add low-S normalization on verify.
- Command bodies: `#[serde(deny_unknown_fields)]` structs per op. The envelope: a struct with exactly 11
  fields, `deny_unknown_fields`, and `device_id: Option<String>` (serialized as `null`, never skipped).
  Canonicalize from a `serde_json::Value` parsed from the same text, reject `is_f64()` numbers, and check that
  every integer fits ±(2^53−1).
- The amp-core tee emitter turns rpi `AgentEvent`s into ChatEvents (section 6.4). Coalesce deltas **before**
  assigning a seq. Never replace an event that has been sent (unlike `WorkerFeed`).
- Remote `slash` commands (5.9) are checked against this document's allowlist in the harness (a fixed list in
  the code, not derived from `slash.rs`), and their output is captured as text, never drawn in a TUI panel.
- Remote prompt text goes to the agent as a user turn, **never** through `Shell::submit`'s slash-command
  routing.
- Sanitize `device_name`, `email` and `user_agent` before printing them in the y/N prompt (section 7.5), and in
  the AMP device-request prompt (7.8.4).
- #6251: `AMP_AGENT_TOKEN` replaces the OAuth login for MCP and the relay (8.4.3); the precondition that refuses
  `AMP_TOKEN` stays. The daemon keeps `remote-daemon.json` and `remote-daemon-seq.json` (12.6) and runs 7.8.5 on
  every fetched request; it never acts on a `device_request` frame's content.
- `AMP_AGENT_TOKEN` is in `secret_env_names` next to `amp_mcp::ENV_TOKEN`, so bash, stdio MCP servers and repo MCP
  servers never get it (8.4.3), and `pass_to_bash` (`pass_env`) can't hand it out. `main` reads it and calls
  `std::env::remove_var` (an `unsafe` call in edition 2024) before building the tokio runtime or spawning anything.
  Test: a bash call and a stdio MCP server started with it set in the parent see it unset.
- `cost_usd_micros = (cost_usd * 1e6).round() as i64`.

**TypeScript (amp-ui)**
- Device key: `crypto.subtle.generateKey({name: 'ECDSA', namedCurve: 'P-256'}, false, ['sign', 'verify'])`,
  stored as the `CryptoKeyPair` in IndexedDB. `subtle.sign({name: 'ECDSA', hash: 'SHA-256'}, …)` already
  returns P1363 `r‖s`.
- The canonicalizer is a few lines (section 3.3). Use `Object.keys().sort()`, not `localeCompare`.
- Treat every `relay` frame as unsigned status. Pin only from the link's `h`, an existing pin, or amp-api's
  harness record after an accepted AMP request (7.8.5), never from the relay.
- #6251: the device-request page and the AMP-wide approval prompt both show the device's display fingerprint;
  approve is a deliberate click on the prompt, never automatic. The agent-token secret is shown once with a copy
  button and never stored by the UI.
- `EventSource` doesn't notice silence: reopen it after 60 s without a keepalive.
- Strict CSP on `/sessions/:id` (no inline script, `connect-src 'self'`, no `unsafe-eval`). Render with the
  sanitizing Markdown component, without raw HTML or images.
- Baseline CSP on every other page (#2393): `script-src 'self'`, `object-src 'none'`, `base-uri 'none'`,
  `frame-ancestors 'none'`, same-origin connect. The device key can be used by any script on the AMP origin,
  so script injected on `/board` must not run either. Both policies live in `ui/src/remote/csp.ts`; nginx and
  `vite preview` serve them, and `csp.test.ts` keeps them in step.
- The strict policy only covers a **full load** of `/sessions/…`. Links to a session page are plain `<a href>`,
  never a router `<Link>`/`navigate()` (a test fails on one). The device key's private operations
  (`ensureDevice`, `signCommand`, `signPairRequest`, `pinHarness`) refuse unless the document was loaded at
  `/sessions/…` and is still there (`ui/src/remote/keyGate.ts`).
- Snapshots (`hello`/`status`) older than the one shown are ignored, and so are older `status` events, so a
  relay can't roll the status bar back with a replayed but genuine envelope.
- **Residual risk (T-UI-4/T-UI-5).** The key gate covers AMP's own code path, not the origin: the key is
  non-extractable, but script that does run on any AMP page can open the same IndexedDB store and sign with it.
  The baseline CSP is what keeps such script from running. The real fix is a step-up for prompts (R-S3:
  WebAuthn user verification per prompt or per short window, so a signature needs the person's presence),
  planned for a later milestone. Serving the session page from its own origin would also isolate the key.
- **Residual risk (AMP device approval, #6251/#6308): T-UI-4 is wider with `device_approval: "amp"`.** The key
  gate guards the existing device key, not the making of a new one. With AMP approval on (the org default, 8.3),
  a stolen AMP session cookie, or script injected on **any** AMP page, can generate a fresh WebCrypto key, post a
  device request (8.5.2) and approve it, and so gain command execution on every live harness of the owner,
  interactive TUIs included, with nobody at the laptop. Before #6251 the same attacker needed a device key that a
  person had already paired at the keyboard. The user's decision keeps AMP approval (decision doc section 3), so
  the spec narrows and exposes this rather than removing it:
  - the fingerprint comparison doesn't help (the attacker approves their own device) and the fail-closed audit
    row tells nobody, so they aren't counted as mitigations here;
  - approve needs a sign-in at most 12 h old (8.5.2): a cookie from an older sign-in can't approve, but a cookie
    or an injected script inside a fresh sign-in still can;
  - every AMP-approved pin raises a `device_added` notice in the TUI and to every viewer (7.8.5), and the AMP UI
    shows it for 24 h with a one-click revoke (8.5.2, 8.3), so an approval the owner didn't make is seen and can
    be undone. Commands sent before the revoke have run;
  - **Planned (R-S3):** WebAuthn user verification on approve (a step-up that needs the person's presence, not
    just their cookie), which closes the injected-script and stolen-cookie cases. Not in epic 258.
  - **Recommendation:** an org that runs no headless or 24/7 harnesses (12.6) should set `device_approval:
    "keyboard"` (8.3 "Org policy"), which removes this path entirely; link pairing then needs a person at the
    laptop, as before #6251. A harness can narrow it for itself in `[remote] device_approval`.

## 16. Test vectors

The vectors are in `v2/testdata/remote-control/`. `gen_vectors.py` generates them (Python 3 standard library
only, deterministic). The `README.md` there shows how to load them from Rust, Go and TS.

| File | What it covers |
|---|---|
| `keys.json` | The five test key pairs (labelled test-only), raw public keys and fingerprints |
| `jcs.json` | Canonicalization cases (UTF-16 key order, escapes, U+2028, integers) and profile rejections |
| `fingerprints.json` | `fp` and the display fingerprint |
| `commands.json` | Valid prompt, stop and detach (including high-S and an ASCII-escaped wire), and every refusal of 5.6 with the receiver state |
| `events.json` | Valid hello, deltas, tool_start, message_end, ack, refused and pair_result, plus duplicate, bad signature, fake harness, wrong session, unknown op and unsupported version |
| `pairing.json` | Link, `pairing_id`, `k_mac`, `k_sas`, MAC, signature and SAS code, plus the pairing rejection cases |
| `token.json` | Token refresh proofs (8.2): valid (incl. high-S), and every refusal of the relay's proof check |
| `device_decision.json` | #6307, to be generated with amp-api's 8.5.3: keyboard device-decision proofs, valid `approve` and `deny` (incl. high-S), and every refusal of 8.5.3's proof check (malformed, `request_id` not the path's, `wrong_harness`, signed by another harness's key, `stale_ts`, `replayed_nonce`) |
| `device_result.json` | #6322: device-result proofs (8.5.3): valid `pinned` and `failed` (incl. high-S and `amp_approval_disabled`), every refusal of the proof check (the old unsigned body, bad `result`/`code`/`pinned_until_ms` combinations, `request_id` not the path's, `wrong_harness`, another harness's key, the device-decision prefix, a pinned proof changed to failed, `stale_ts`, `replayed_nonce`), and `signing_input`: valid_pinned's exact bytes for a harness's signer test |

Each vector's `receiver` holds the state the check needs (`now_ms`, pins, `last_seq`, seen nonces). Signing is
tested as a round trip, because production ECDSA is randomized. Verification, canonical bytes, fingerprints and
pairing derivations are tested byte for byte.

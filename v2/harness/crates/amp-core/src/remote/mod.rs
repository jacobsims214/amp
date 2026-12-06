//! Remote control, the harness side (#2373): `v2/docs/remote-control/protocol.md`.
//!
//! - [`jcs`]: canonical JSON and the strict parser (section 3.3).
//! - [`crypto`]: base64url, fingerprints, ECDSA P-256 (P1363, high-S accepted), HKDF/HMAC, the
//!   harness key in the keychain (or a 0600 file).
//! - [`envelope`]: the envelope, signed events, and the command check in section 5.6's order.
//! - [`pairing`]: the pairing secret, link, derivations, the section 7.5 check and device pins.
//! - [`redact`]: secret redaction before signing.
//! - [`policy`]: the local off switches and the server/login checks.
//! - [`relay`]: the relay's harness-leg HTTP API.
//! - [`token`]: the token refresh proof signed with the harness key (section 8.2).
//! - [`pending`]: session ends the relay hasn't heard yet, sent when it's back (#2396).
//! - [`live`]: running sessions' records, and the ones a killed chat left behind (#2424).
//! - [`history`]: the latest history page, the snapshot a paired browser asks for on attach (6.6).
//! - [`outbox`]: the events waiting for the relay, capped, with a gap notice and resync (#2438).
//! - [`uploads`]: remote attachments in the harness state dir (5.9.5, #6274).
//! - [`device_approval`]: device approval through AMP, the harness side (7.8, 8.5, #6276).
//! - [`daemon`]: a daemon's session record, seq ceiling and command state across restarts (12.6).
//! - [`link`]: [`link::RemoteLink`], the outbound link the chat turns on with `/remote`.
//! - `mock_relay` (feature `mock-relay`): an in-process relay for end-to-end tests.

pub mod crypto;
pub mod daemon;
pub mod device_approval;
pub mod envelope;
pub mod history;
pub mod jcs;
pub mod link;
pub mod live;
#[cfg(feature = "mock-relay")]
pub mod mock_relay;
pub mod outbox;
pub mod pairing;
pub mod pending;
pub mod policy;
pub mod redact;
pub mod relay;
pub mod token;
pub mod uploads;

pub use link::{
    AmpConnection, AttachedStart, BoardCounts, DAEMON_PAIRING, Enabled, FixedToken, HostStatus,
    LinkTuning, LocalEvent, PairingPrompt, RemoteDeps, RemoteError, RemoteHost, RemoteLink,
    RemoteOn, RemoteSetup, RemoteState, SessionTokens, SlashOutcome, TokenSource, cwd_basename,
    no_remote_commands, remote_commands,
};
pub use outbox::{OutboxLimits, OutboxStats};

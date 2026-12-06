//! #6278 (protocol.md 8.4.3, 13.1): the remote link with an agent token (`AMP_AGENT_TOKEN`,
//! `aat_…`). The token is the credential for the relay's register and for amp-api's
//! `/harness/v1/`, and when the relay answers it `401`, amp-api's answer to the same token on the
//! identity publish tells an old relay from a refused token from an AMP without `/harness/v1/`.
//!
//! Run with `cargo test -p amp-core --features mock-relay --test remote_agent_token`.

#![cfg(feature = "mock-relay")]

use std::{sync::Arc, time::Duration};

use amp_core::{
    chat_event::PromptOrigin,
    manager_feed::ManagerFeed,
    remote::{
        FixedToken, HostStatus, LinkTuning, RemoteDeps, RemoteHost, RemoteLink, RemoteSetup,
        crypto::KeyStore,
        mock_relay::{MockOptions, MockRelay},
        redact::Redactor,
    },
};
use futures::future::BoxFuture;

const WAIT: Duration = Duration::from_secs(20);
const USER: i64 = 1001;
const AGENT: &str = "aat_agentTokenForTests6278xxxxxxxxxxxxxxxxxxxx";

struct Host;

impl RemoteHost for Host {
    fn start_prompt(&self, _: String, _: String, _: PromptOrigin) -> BoxFuture<'static, bool> {
        Box::pin(async { false })
    }
    fn stop(&self) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
    fn status(&self) -> HostStatus {
        HostStatus::default()
    }
}

fn tuning() -> LinkTuning {
    LinkTuning {
        batch_every: Duration::from_millis(30),
        silence: Duration::from_secs(5),
        backoff_base: Duration::from_millis(100),
        backoff_max: Duration::from_millis(400),
        status_min: Duration::from_millis(200),
        status_max: Duration::from_secs(60),
        tick: Duration::from_millis(50),
        bye_wait: Duration::from_secs(3),
        refused_every: Duration::ZERO,
        end_retry: Duration::from_millis(200),
        outbox: Default::default(),
    }
}

/// A link with `token` on a mock that accepts `accepted`.
async fn rig(accepted: &str, token: &str, old_relay: bool) -> (MockRelay, RemoteLink) {
    let feed = ManagerFeed::new();
    let _flusher = feed.spawn_flusher();
    let mock = MockRelay::start(MockOptions {
        oauth_token: accepted.into(),
        old_relay,
        ..MockOptions::default()
    })
    .await;
    let link = RemoteLink::new(RemoteDeps {
        setup: RemoteSetup {
            api_base: mock.base.clone(),
            web_origin: "https://amp.example.test".into(),
            ca_file: None,
            project_id: Some(2),
            host: "test-host".into(),
            os: "linux".into(),
            version: "0.0.0-test".into(),
        },
        tokens: Arc::new(FixedToken(token.into(), USER)),
        host: Arc::new(Host),
        feed,
        keys: KeyStore::memory(),
        pins: None,
        action_log: None,
        pending_ends: None,
        redactor: Redactor::new(),
        switches: Arc::new(|| Ok(())),
        tuning: tuning(),
    });
    (mock, link)
}

fn no_secret(text: &str) {
    assert!(!text.contains(AGENT), "the token's value is in: {text}");
    assert!(
        !text.contains("revokedTokenForTests"),
        "the token's value is in: {text}"
    );
}

/// The agent token registers with the relay and publishes the identity to `/harness/v1/` (the
/// mock takes nothing else).
#[tokio::test]
async fn the_agent_token_registers_and_publishes() {
    let (mock, link) = rig(AGENT, AGENT, false).await;
    link.enable().await.expect("enable with the agent token");
    let hello = mock
        .wait_event(WAIT, |e| e["op"] == "hello")
        .await
        .expect("hello");
    let hid = hello["harness_id"].as_str().unwrap().to_owned();
    assert!(
        mock.wait_until(WAIT, |m| m.harness_record(&hid).is_some())
            .await,
        "the identity is published with the agent token"
    );
    link.disable().await;
}

/// An old relay `401`s the token while amp-api accepts it: the relay is too old.
#[tokio::test]
async fn an_old_relay_is_told_apart_from_a_refused_token() {
    let (mock, link) = rig(AGENT, AGENT, true).await;
    let Err(err) = link.enable().await else {
        panic!("the enable must be refused")
    };
    let err = err.message;
    assert!(
        err.contains("relay") && err.contains("too old for agent tokens"),
        "{err}"
    );
    assert!(err.contains("aat_agentT…"), "named by its prefix: {err}");
    no_secret(&err);
    assert!(
        mock.requests().iter().any(|r| r == "register"),
        "{:?}",
        mock.requests()
    );
}

/// Both the relay and amp-api refuse the token (revoked, expired or mistyped).
#[tokio::test]
async fn a_refused_agent_token_says_to_set_a_new_one() {
    let (_mock, link) = rig(
        AGENT,
        "aat_revokedTokenForTests6278xxxxxxxxxxxxxxxxx",
        false,
    )
    .await;
    let Err(err) = link.enable().await else {
        panic!("the enable must be refused")
    };
    let err = err.message;
    assert!(
        err.contains("AMP refused the agent token") && err.contains("AMP_AGENT_TOKEN"),
        "{err}"
    );
    no_secret(&err);
}

/// An AMP without `/harness/v1/`: too old, or the token was revoked (the harness can't tell).
#[tokio::test]
async fn an_amp_without_harness_v1_is_too_old_or_revoked() {
    let (mock, link) = rig(
        AGENT,
        "aat_revokedTokenForTests6278xxxxxxxxxxxxxxxxx",
        false,
    )
    .await;
    mock.set_harness_v1_gone(true);
    let Err(err) = link.enable().await else {
        panic!("the enable must be refused")
    };
    let err = err.message;
    assert!(
        err.contains("too old for agent tokens, or the token") && err.contains("revoked"),
        "{err}"
    );
    no_secret(&err);
}

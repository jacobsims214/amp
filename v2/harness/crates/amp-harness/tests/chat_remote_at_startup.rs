//! #6280 (like Claude Code's `remoteControlAtStartup`): the interactive chat turns remote control
//! on by itself when the person's config.toml has `[remote] at_startup = true`; nobody types
//! `/remote`. On a real pty, with only `AMP_AGENT_TOKEN` (no stored login). One loopback origin
//! serves the mock AMP at `/mcp` (it takes only the agent token) and the mock relay (it registers
//! only the agent token); plain http to loopback is allowed by the dev override. Dirs under
//! cargo's target tmp dir (never /tmp: D13).
#![cfg(unix)]

mod common;

use std::{
    fs::File,
    io::Read,
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};

use amp_core::remote::mock_relay::{MockOptions, MockRelay};
use common::{MockAmp, pty_command, workdir, xdg_env};
use nix::{pty::Winsize, pty::openpty};

const AGENT: &str = "aat_chatAgentToken6280xxxxxxxxxxxxxxxxxxxxxxxx";

const CONFIG: &str = r#"
[providers.faux]
api = "faux"
[providers.faux.models."faux-1"]

[roles.manager]
model = "faux/faux-1"

[remote]
at_startup = true
"#;

/// The chat on a pty, killed when dropped.
struct Chat {
    child: std::process::Child,
    seen: Arc<Mutex<Vec<u8>>>,
    _master: File,
}

impl Drop for Chat {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start(dir: &std::path::Path, base: &str, env: &[(&str, &str)]) -> Chat {
    let size = Winsize {
        ws_row: 40,
        ws_col: 120,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let pty = openpty(Some(&size), None).expect("openpty");
    let stdio = || Stdio::from(pty.slave.try_clone().unwrap());
    let child = pty_command()
        .args(["--no-session", "--no-setup"])
        .current_dir(dir.join("project"))
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .envs(xdg_env(&dir.join("home")))
        .env("AMP_CREDENTIAL_STORE", "file")
        .env("AMP_HARNESS_KEYCHAIN_SERVICE", "amp-harness-test")
        .env("AMP_HARNESS_REMOTE_INSECURE_LOOPBACK", "1")
        .env("AMP_HARNESS_HOST_NAME", "chat-test")
        .env("AMP_AGENT_TOKEN", AGENT)
        .env("AMP_MCP_URL", format!("{base}/mcp"))
        .env("AMP_HARNESS_CEILING_DIR", dir)
        .env("TERM", "xterm-256color")
        .envs(env.iter().copied())
        .env_remove("AMP_HARNESS_DISABLE_REMOTE")
        .env_remove("AMP_HARNESS_MANAGED_CONFIG")
        .env_remove("AMP_TOKEN")
        .env_remove("AMP_CA_FILE")
        .env_remove("AMP_WEB_URL")
        .env_remove("AMP_MCP_PROTOCOL")
        .env_remove("AMP_HARNESS_PROFILE")
        .env_remove("AMP_HARNESS_MOUSE")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("RUST_LOG")
        .stdin(stdio())
        .stdout(stdio())
        .stderr(stdio())
        .spawn()
        .expect("spawn amp-harness");
    drop(pty.slave);
    let master = File::from(pty.master);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut reader = master.try_clone().unwrap();
    let sink = seen.clone();
    std::thread::spawn(move || {
        let mut buf = [0u8; 8192];
        while let Ok(n) = reader.read(&mut buf) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap().extend_from_slice(&buf[..n]);
        }
    });
    Chat {
        child,
        seen,
        _master: master,
    }
}

async fn rig(name: &str) -> (MockRelay, String, std::path::PathBuf) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let relay = MockRelay::serve(
        MockOptions {
            oauth_token: AGENT.into(),
            ..MockOptions::default()
        },
        listener,
        common::app(&MockAmp::new(), Some(AGENT)),
    );
    let dir = workdir(name, Some(2));
    let config = dir.join("home/.config/amp-harness");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), CONFIG).unwrap();
    (relay, base, dir)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_chat_turns_remote_on_at_start_with_the_config_key() {
    let (relay, base, dir) = rig("chat-remote-at-startup").await;
    let chat = start(&dir, &base, &[]);
    let hello = relay
        .wait_event(Duration::from_secs(60), |e| e["op"] == "hello")
        .await;
    let Some(hello) = hello else {
        panic!(
            "the chat never registered with the relay; screen bytes:\n{}",
            String::from_utf8_lossy(&chat.seen.lock().unwrap())
        );
    };
    let hid = hello["harness_id"].as_str().unwrap().to_owned();
    assert!(
        relay
            .wait_until(Duration::from_secs(20), |m| m
                .harness_record(&hid)
                .is_some())
            .await,
        "the identity is published with the agent token"
    );
    drop(chat);
}

/// The environment wins over the file: `AMP_HARNESS_REMOTE_AT_STARTUP=0` keeps it off, so the
/// relay hears nothing while the chat runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_env_turns_it_off_over_the_config_key() {
    let (relay, base, dir) = rig("chat-remote-at-startup-off").await;
    let chat = start(&dir, &base, &[("AMP_HARNESS_REMOTE_AT_STARTUP", "0")]);
    // Long enough for the chat to start and (wrongly) register, as the test above does in ~2 s.
    let hello = relay
        .wait_event(Duration::from_secs(8), |e| e["op"] == "hello")
        .await;
    assert!(
        !chat.seen.lock().unwrap().is_empty(),
        "the chat drew nothing: it never started"
    );
    assert!(hello.is_none(), "registered although the env said 0");
    drop(chat);
}

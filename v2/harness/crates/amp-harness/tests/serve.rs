//! AMP #6259: `amp-harness serve` runs the manager chat with no terminal: stdin is `/dev/null`
//! (not a TTY, at EOF at once), stdout a pipe. It starts, logs JSON lines, stays running, and a
//! SIGTERM stops it cleanly (exit 0, `stopped` logged). Remote control is switched off by
//! `AMP_HARNESS_DISABLE_REMOTE=1` here, which the daemon logs and survives. Offline: the mock
//! AMP and the faux provider. Dirs under cargo's target tmp dir (never /tmp: D13).

mod common;

use std::{
    process::Stdio,
    time::{Duration, Instant},
};

use amp_core::remote::mock_relay::{MockOptions, MockRelay};
use common::{MockAmp, spawn, workdir, xdg_env};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, BufReader};

const FAUX_CONFIG: &str = r#"
[providers.faux]
api = "faux"
[providers.faux.models."faux-1"]

[roles.manager]
model = "faux/faux-1"
"#;

/// Reads stdout lines until one matches `want` or `timeout` passes.
async fn read_until(
    lines: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    seen: &mut Vec<Value>,
    timeout: Duration,
    want: impl Fn(&Value) -> bool,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        match tokio::time::timeout(left, lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                let v: Value = serde_json::from_str(&line)
                    .unwrap_or_else(|e| panic!("stdout line is not JSON ({e}): {line}"));
                let hit = want(&v);
                seen.push(v);
                if hit {
                    return true;
                }
            }
            Ok(Ok(None)) | Ok(Err(_)) | Err(_) => return false,
        }
    }
}

/// #6284: `amp-harness serve --health` run as a container HEALTHCHECK would, with the daemon's
/// environment (its state dir). Returns its one JSON line and whether it exited 0.
fn health(home: &std::path::Path) -> (Value, bool) {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_amp-harness"))
        .args(["serve", "--health"])
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .envs(xdg_env(home))
        .env("AMP_CREDENTIAL_STORE", "file")
        .env("AMP_HARNESS_KEYCHAIN_SERVICE", "amp-harness-test")
        .env_remove("AMP_TOKEN")
        .env_remove("AMP_AGENT_TOKEN")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .output()
        .expect("run serve --health");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let line = stdout.lines().last().unwrap_or_else(|| {
        panic!(
            "serve --health printed nothing; stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        )
    });
    let v: Value = serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line}"));
    assert_eq!(v["type"], "health", "{v}");
    assert_eq!(v["healthy"], out.status.success(), "{v}");
    (v, out.status.success())
}

/// Sends SIGTERM to `pid` and returns when it was sent.
fn sigterm(pid: u32) -> Instant {
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    Instant::now()
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_starts_without_a_tty_stays_running_and_stops_on_sigterm() {
    let amp = spawn(MockAmp::new(), None).await;
    let dir = workdir("serve-no-tty", Some(2));
    let config = dir.join("home/.config/amp-harness");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), FAUX_CONFIG).unwrap();
    // #6284: no daemon has run here yet.
    let (before, ok) = health(&dir.join("home"));
    assert_eq!(before["status"], "missing", "{before}");
    assert!(!ok);

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_amp-harness"))
        .arg("serve")
        .current_dir(dir.join("project"))
        .env("AMP_HARNESS_STOP_TIMEOUT", "6")
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .envs(xdg_env(&dir.join("home")))
        .env("AMP_CREDENTIAL_STORE", "file")
        .env("AMP_HARNESS_KEYCHAIN_SERVICE", "amp-harness-test")
        .env("AMP_HARNESS_DISABLE_REMOTE", "1")
        .env("AMP_MCP_URL", &amp.url)
        .env("AMP_HARNESS_CEILING_DIR", &dir)
        .env_remove("AMP_TOKEN")
        .env_remove("AMP_CA_FILE")
        .env_remove("AMP_WEB_URL")
        .env_remove("AMP_HARNESS_PROFILE")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn amp-harness serve");
    let pid = child.id().expect("pid");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut seen = Vec::new();

    let ready = read_until(&mut lines, &mut seen, Duration::from_secs(60), |v| {
        v["type"] == "serve" && v["event"] == "ready"
    })
    .await;
    if !ready {
        let _ = child.start_kill();
        let out = child.wait_with_output().await.unwrap();
        panic!(
            "no ready line; stdout so far: {seen:#?}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let first = &seen[0];
    assert_eq!(first["event"], "starting", "{seen:#?}");
    assert_eq!(first["mode"], "daemon");
    let ready = seen.last().unwrap();
    assert_eq!(ready["mode"], "daemon");
    assert_eq!(ready["project_id"], 2);
    assert_eq!(ready["amp"], "connected");
    assert_eq!(ready["remote"]["available"], false, "{ready}");
    assert!(
        ready["remote"]["reason"]
            .as_str()
            .is_some_and(|r| !r.is_empty()),
        "{ready}"
    );
    assert!(
        ready["state_dir"]
            .as_str()
            .is_some_and(|s| s.starts_with(dir.join("home/.local/state").to_str().unwrap())),
        "{ready}"
    );

    // Stays running with stdin at EOF and nobody at a keyboard.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "serve exited on its own; stdout: {seen:#?}"
    );

    // #6284: remote control is switched off here, so the health check says so (and fails:
    // nothing can reach this daemon).
    let (h, ok) = health(&dir.join("home"));
    assert_eq!(h["status"], "disabled", "{h}");
    assert_eq!(h["phase"], "ready", "{h}");
    assert_eq!(h["pid"], pid, "{h}");
    assert!(!ok);

    // SIGTERM stops it cleanly, exit 0, within the bound it was given (6 s).
    let sent = sigterm(pid);
    let stopped = read_until(&mut lines, &mut seen, Duration::from_secs(30), |v| {
        v["type"] == "serve" && v["event"] == "stopped"
    })
    .await;
    assert!(stopped, "no stopped line: {seen:#?}");
    let stopping = seen
        .iter()
        .find(|v| v["event"] == "stopping" && v["signal"] == "SIGTERM")
        .unwrap_or_else(|| panic!("{seen:#?}"));
    assert_eq!(stopping["timeout_s"], 6.0, "{stopping}");
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("serve exited within 30 s of SIGTERM")
        .unwrap();
    let took = sent.elapsed();
    assert!(status.success(), "exit {status:?}");
    assert!(took < Duration::from_secs(6), "took {took:?}: {seen:#?}");
    assert_eq!(seen.last().unwrap()["timed_out"], false, "{seen:#?}");
    let (after, ok) = health(&dir.join("home"));
    assert_eq!(after["status"], "stopped", "{after}");
    assert!(!ok);
}

/// #6280 (protocol 8.4.3, 12.6): a daemon with only `AMP_AGENT_TOKEN` (no stored login, no
/// `AMP_TOKEN`: HOME is fresh, nobody ran `login`) turns remote control on by itself at start. One loopback origin serves the mock
/// AMP at `/mcp` (it takes only the agent token as its bearer) and the mock relay (it registers
/// only the agent token); plain http to loopback is allowed by the dev override.
#[tokio::test(flavor = "multi_thread")]
async fn serve_links_remote_at_start_with_only_an_agent_token() {
    const AGENT: &str = "aat_serveAgentToken6280xxxxxxxxxxxxxxxxxxxxxxx";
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
    let dir = workdir("serve-agent-token", Some(2));
    let config = dir.join("home/.config/amp-harness");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), FAUX_CONFIG).unwrap();

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_amp-harness"))
        .arg("serve")
        .arg("--no-session")
        .current_dir(dir.join("project"))
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .envs(xdg_env(&dir.join("home")))
        .env("AMP_CREDENTIAL_STORE", "file")
        .env("AMP_HARNESS_KEYCHAIN_SERVICE", "amp-harness-test")
        .env("AMP_HARNESS_REMOTE_INSECURE_LOOPBACK", "1")
        .env("AMP_HARNESS_HOST_NAME", "serve-test")
        .env("AMP_AGENT_TOKEN", AGENT)
        .env("AMP_MCP_URL", format!("{base}/mcp"))
        .env("AMP_HARNESS_CEILING_DIR", &dir)
        .env_remove("AMP_HARNESS_DISABLE_REMOTE")
        .env_remove("AMP_HARNESS_MANAGED_CONFIG")
        .env_remove("AMP_TOKEN")
        .env_remove("AMP_CA_FILE")
        .env_remove("AMP_WEB_URL")
        .env_remove("AMP_HARNESS_PROFILE")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn amp-harness serve");
    let pid = child.id().expect("pid");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut seen = Vec::new();

    let on = read_until(&mut lines, &mut seen, Duration::from_secs(60), |v| {
        v["type"] == "remote" && v["state"] == "on"
    })
    .await;
    if !on {
        let _ = child.start_kill();
        let out = child.wait_with_output().await.unwrap();
        panic!(
            "remote never on; stdout so far: {seen:#?}\nstderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let ready = seen
        .iter()
        .find(|v| v["type"] == "serve" && v["event"] == "ready")
        .expect("ready before remote on");
    assert_eq!(ready["amp"], "connected", "{ready}");
    assert_eq!(ready["remote"]["available"], true, "{ready}");
    // No `/remote` was typed: the daemon registered by itself, with the agent token.
    let hello = relay
        .wait_event(Duration::from_secs(20), |e| e["op"] == "hello")
        .await
        .expect("the harness said hello to the relay");
    let hid = hello["harness_id"].as_str().unwrap().to_owned();
    assert!(
        relay
            .wait_until(Duration::from_secs(20), |m| m
                .harness_record(&hid)
                .is_some())
            .await,
        "the identity is published with the agent token"
    );
    // The token never reaches the log.
    let log = serde_json::to_string(&seen).unwrap();
    assert!(!log.contains(AGENT), "{log}");

    // #6284: linked, so healthy (the status file follows within a tick of the link going on).
    let deadline = Instant::now() + Duration::from_secs(10);
    let (h, ok) = loop {
        let (h, ok) = health(&dir.join("home"));
        if ok || Instant::now() > deadline {
            break (h, ok);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert!(ok, "{h}");
    assert_eq!(h["status"], "linked", "{h}");
    assert!(
        h["session_id"].as_str().is_some_and(|s| !s.is_empty()),
        "{h}"
    );
    assert!(!h.to_string().contains(AGENT), "{h}");
    let file = std::fs::read_to_string(h["file"].as_str().unwrap()).unwrap();
    assert!(!file.contains(AGENT), "{file}");

    let sent = sigterm(pid);
    let stopped = read_until(&mut lines, &mut seen, Duration::from_secs(30), |v| {
        v["type"] == "serve" && v["event"] == "stopped"
    })
    .await;
    assert!(stopped, "no stopped line: {seen:#?}");
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("serve exited within 30 s of SIGTERM")
        .unwrap();
    assert!(status.success(), "exit {status:?}");
    // Within the default bound, which a container's stop grace is sized to.
    let took = sent.elapsed();
    assert!(took < Duration::from_secs(25), "took {took:?}");
    let (after, ok) = health(&dir.join("home"));
    assert_eq!(after["status"], "stopped", "{after}");
    assert!(!ok);
}

/// Starts `amp-harness serve` in `dir` with only the agent token, against the loopback origin
/// `base` (mock AMP at `/mcp`, mock relay at `/relay/`).
fn serve_with_agent_token(dir: &std::path::Path, base: &str, token: &str) -> tokio::process::Child {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_amp-harness"))
        .arg("serve")
        .current_dir(dir.join("project"))
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("home/.config"))
        .envs(xdg_env(&dir.join("home")))
        .env("AMP_CREDENTIAL_STORE", "file")
        .env("AMP_HARNESS_KEYCHAIN_SERVICE", "amp-harness-test")
        .env("AMP_HARNESS_REMOTE_INSECURE_LOOPBACK", "1")
        .env("AMP_HARNESS_HOST_NAME", "serve-test")
        .env("AMP_AGENT_TOKEN", token)
        .env("AMP_MCP_URL", format!("{base}/mcp"))
        .env("AMP_HARNESS_CEILING_DIR", dir)
        .env_remove("AMP_HARNESS_DISABLE_REMOTE")
        .env_remove("AMP_HARNESS_MANAGED_CONFIG")
        .env_remove("AMP_TOKEN")
        .env_remove("AMP_CA_FILE")
        .env_remove("AMP_WEB_URL")
        .env_remove("AMP_HARNESS_PROFILE")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENROUTER_API_KEY")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn amp-harness serve")
}

/// One run of the daemon: until remote control is on, then SIGTERM and a clean exit. Returns its
/// log lines.
async fn one_run(
    dir: &std::path::Path,
    base: &str,
    token: &str,
    relay: &MockRelay,
    at_on: impl AsyncFnOnce(&[Value]),
) -> Vec<Value> {
    let mut child = serve_with_agent_token(dir, base, token);
    let pid = child.id().expect("pid");
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut seen = Vec::new();
    let on = read_until(&mut lines, &mut seen, Duration::from_secs(60), |v| {
        v["type"] == "remote" && v["state"] == "on"
    })
    .await;
    if !on {
        let _ = child.start_kill();
        let out = child.wait_with_output().await.unwrap();
        panic!(
            "remote never on; stdout so far: {seen:#?}\nstderr: {}\nrelay: {:?}",
            String::from_utf8_lossy(&out.stderr),
            relay.requests()
        );
    }
    at_on(&seen).await;
    let killed = std::process::Command::new("kill")
        .args(["-TERM", &pid.to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let stopped = read_until(&mut lines, &mut seen, Duration::from_secs(30), |v| {
        v["type"] == "serve" && v["event"] == "stopped"
    })
    .await;
    assert!(stopped, "no stopped line: {seen:#?}");
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("serve exited within 30 s of SIGTERM")
        .unwrap();
    assert!(status.success(), "exit {status:?}");
    seen
}

fn line<'a>(seen: &'a [Value], ty: &str, event_or_state: &str) -> &'a Value {
    seen.iter()
        .find(|v| v["type"] == ty && (v["event"] == event_or_state || v["state"] == event_or_state))
        .unwrap_or_else(|| panic!("no {ty} {event_or_state} line: {seen:#?}"))
}

/// #6282 (protocol 12.6): a restarted daemon resumes the same remote session (no new
/// registration, viewers keep their address) and reopens the same chat session file, so the
/// history continues. A SIGTERM never ends the session on the relay.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_daemon_resumes_the_same_session_and_history() {
    const AGENT: &str = "aat_serveRestart6282xxxxxxxxxxxxxxxxxxxxxxxxx";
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
    let dir = workdir("serve-restart", Some(2));
    let config = dir.join("home/.config/amp-harness");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), FAUX_CONFIG).unwrap();
    let state = dir.join("home/.local/state/amp-harness");

    // First run: registers, records the session, and stops without ending it.
    let first = one_run(&dir, &base, AGENT, &relay, async |_: &[Value]| {
        relay
            .wait_event(Duration::from_secs(20), |e| e["op"] == "hello")
            .await
            .expect("hello");
    })
    .await;
    let sid = line(&first, "remote", "on")["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let file = line(&first, "serve", "ready")["session_file"]
        .as_str()
        .expect("a chat session file")
        .to_owned();
    assert_eq!(relay.session_mode(&sid).as_deref(), Some("daemon"));
    assert_eq!(relay.ended_of(&sid), None, "a stop never ends the session");
    assert!(
        !relay.requests().iter().any(|r| r == "delete"),
        "{:?}",
        relay.requests()
    );
    let record: Value =
        serde_json::from_slice(&std::fs::read(state.join("remote-daemon.json")).unwrap()).unwrap();
    assert_eq!(record["session_id"], sid, "{record}");
    assert_eq!(record["chat_session"], file.as_str(), "{record}");
    assert_eq!(record["project_id"], 2);
    assert!(record["seq_ceiling"].as_i64().unwrap() >= 999, "{record}");
    assert!(record.get("connect_token").is_none(), "never a token");
    let history = std::fs::read(&file).expect("the chat session file");
    assert!(!history.is_empty());
    let accepted = relay.events().last().unwrap()["seq"].as_i64().unwrap();

    // Second run: the same session and the same chat file.
    let second = one_run(&dir, &base, AGENT, &relay, async |_: &[Value]| {
        relay
            .wait_event(Duration::from_secs(20), |e| {
                e["op"] == "chat_event"
                    && e["body"]["type"] == "notice"
                    && e["body"]["code"] == "harness_restarted"
            })
            .await
            .expect("harness_restarted");
    })
    .await;
    assert_eq!(line(&second, "remote", "on")["session_id"], sid.as_str());
    let ready = line(&second, "serve", "ready");
    assert_eq!(ready["session_file"], file.as_str(), "{ready}");
    assert_eq!(ready["chat_session_resumed"], true, "{ready}");
    assert_eq!(
        relay.requests().iter().filter(|r| *r == "register").count(),
        1,
        "resumed, not registered again: {:?}",
        relay.requests()
    );
    // The relay knew accepted_through: the seqs continue without a hole.
    let next = relay
        .events()
        .iter()
        .filter_map(|e| e["seq"].as_i64())
        .find(|s| *s > accepted);
    assert_eq!(next, Some(accepted + 1));
    // The history is the same file, continued.
    let after = std::fs::read(&file).unwrap();
    assert!(after.starts_with(&history), "the chat history continues");
    assert_eq!(relay.ended_of(&sid), None);
}

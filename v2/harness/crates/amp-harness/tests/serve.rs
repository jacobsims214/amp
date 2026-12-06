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

#[tokio::test(flavor = "multi_thread")]
async fn serve_starts_without_a_tty_stays_running_and_stops_on_sigterm() {
    let amp = spawn(MockAmp::new(), None).await;
    let dir = workdir("serve-no-tty", Some(2));
    let config = dir.join("home/.config/amp-harness");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(config.join("config.toml"), FAUX_CONFIG).unwrap();

    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_amp-harness"))
        .arg("serve")
        .current_dir(dir.join("project"))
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

    // SIGTERM stops it cleanly.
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
    assert!(
        seen.iter()
            .any(|v| v["event"] == "stopping" && v["signal"] == "SIGTERM"),
        "{seen:#?}"
    );
    let status = tokio::time::timeout(Duration::from_secs(30), child.wait())
        .await
        .expect("serve exited within 30 s of SIGTERM")
        .unwrap();
    assert!(status.success(), "exit {status:?}");
}

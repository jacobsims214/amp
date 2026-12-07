//! When remote control may start (protocol.md sections 8.1 and 12.3, R-M2, R-M14).
//!
//! **Off switches** (any one wins; nothing here can turn remote control on):
//! - `AMP_HARNESS_DISABLE_REMOTE=1` (or `true`/`yes`/`on`);
//! - a managed config file with `[remote] enabled = false`: the system file
//!   (`/Library/Application Support/amp-harness/managed.toml` on macOS,
//!   `/etc/amp-harness/managed.toml` elsewhere, `%ProgramData%\amp-harness\managed.toml` on
//!   Windows) and, in addition (never instead), `AMP_HARNESS_MANAGED_CONFIG`;
//! - the person's config.toml `[remote] enabled = false`;
//! - the repo's `.amp/harness/config.toml` `[remote] enabled = false` (a repo can only turn it
//!   off: `true` there is ignored).
//!
//! **On at start** (AMP #6280, like Claude Code's `remoteControlAtStartup`): the interactive chat
//! turns remote control on by itself when `AMP_HARNESS_REMOTE_AT_STARTUP` is on, or else the
//! person's config.toml has `[remote] at_startup = true` ([`resolve_at_startup`]; default off).
//! Only the person's own settings count: a repo's config can't turn it on. It is a `/remote` like
//! any other, so every off switch above still wins. `amp-harness serve` always turns it on.
//!
//! **The server**: the relay is the AMP server the harness is logged in to (the origin of its MCP
//! URL), never a URL from a repo or a link. It must be `https`, except plain `http` to a loopback
//! host with the dev override `AMP_HARNESS_REMOTE_INSECURE_LOOPBACK=1`, which prints a warning.
//! The login must be a person's OAuth login or their agent token (`AMP_AGENT_TOKEN`, `aat_…`,
//! protocol.md 8.4.3): an `amp_` API token (`AMP_TOKEN`) is refused, and no login at all means an
//! auth-off AMP or a logged-out harness, refused too.

use std::path::{Path, PathBuf};

pub const ENV_DISABLE: &str = "AMP_HARNESS_DISABLE_REMOTE";
pub const ENV_MANAGED_CONFIG: &str = "AMP_HARNESS_MANAGED_CONFIG";
pub const ENV_INSECURE_LOOPBACK: &str = "AMP_HARNESS_REMOTE_INSECURE_LOOPBACK";
/// Turns remote control on when the interactive chat starts (`[remote] at_startup`, #6280).
pub const ENV_AT_STARTUP: &str = "AMP_HARNESS_REMOTE_AT_STARTUP";
/// The settings `[remote]` takes.
pub const REMOTE_KEYS: &[&str] = &["enabled", "at_startup", "device_approval"];

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// The system-wide managed config file of this OS.
pub fn system_managed_path() -> PathBuf {
    if cfg!(target_os = "macos") {
        PathBuf::from("/Library/Application Support/amp-harness/managed.toml")
    } else if cfg!(target_os = "windows") {
        let base = std::env::var_os("ProgramData").unwrap_or_else(|| "C:\\ProgramData".into());
        PathBuf::from(base).join("amp-harness").join("managed.toml")
    } else {
        PathBuf::from("/etc/amp-harness/managed.toml")
    }
}

/// Whether `[remote] enabled = false` is in the TOML file at `path` (missing file: no).
/// A file that exists but doesn't parse counts as off: a broken managed file must not open
/// remote control.
pub fn file_disables(path: &Path) -> Result<bool, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("read {}: {e}", path.display())),
    };
    let table: toml::Table =
        toml::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))?;
    Ok(table
        .get("remote")
        .and_then(|r| r.get("enabled"))
        .and_then(toml::Value::as_bool)
        == Some(false))
}

/// Where the local switches are read from.
#[derive(Debug, Clone, Default)]
pub struct LocalSwitches {
    /// Managed files (the system one plus `AMP_HARNESS_MANAGED_CONFIG`).
    pub managed: Vec<PathBuf>,
    /// The person's config.toml.
    pub user: Option<PathBuf>,
    /// The repo's `.amp/harness/config.toml`.
    pub repo: Option<PathBuf>,
}

impl LocalSwitches {
    /// The managed files for `env`, plus the given user and repo files.
    pub fn new(
        env: &dyn Fn(&str) -> Option<String>,
        user: Option<PathBuf>,
        repo: Option<PathBuf>,
    ) -> Self {
        let mut managed = vec![system_managed_path()];
        if let Some(p) = env(ENV_MANAGED_CONFIG).filter(|p| !p.trim().is_empty()) {
            managed.push(PathBuf::from(p));
        }
        Self {
            managed,
            user,
            repo,
        }
    }

    /// `Err(why)` when a switch turns remote control off. Re-read on every enable and reconnect.
    pub fn check(&self, env: &dyn Fn(&str) -> Option<String>) -> Result<(), String> {
        if env(ENV_DISABLE).is_some_and(|v| truthy(&v)) {
            return Err(format!(
                "remote control is turned off on this computer ({ENV_DISABLE})"
            ));
        }
        for path in &self.managed {
            match file_disables(path) {
                Ok(false) => {}
                Ok(true) => {
                    return Err(format!(
                        "remote control is turned off by your organization's managed settings ({})",
                        path.display()
                    ));
                }
                Err(e) => {
                    return Err(format!(
                        "remote control is off: the managed settings can't be read ({e})"
                    ));
                }
            }
        }
        for (path, whose) in [
            (&self.user, "your config"),
            (&self.repo, "this repo's config"),
        ] {
            if let Some(path) = path
                && file_disables(path).unwrap_or(false)
            {
                return Err(format!(
                    "remote control is turned off in {whose} ({}: [remote] enabled = false)",
                    path.display()
                ));
            }
        }
        Ok(())
    }
}

/// How the harness is logged in to AMP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginKind {
    /// A person's OAuth login (stored by `amp-harness login`).
    OAuth,
    /// `AMP_TOKEN` (an `amp_` API token).
    StaticToken,
    /// `AMP_AGENT_TOKEN` (an `aat_` agent token, 8.4.3): no login needed.
    AgentToken,
    /// No credentials: an auth-off AMP, or not logged in.
    None,
}

fn is_loopback(url: &reqwest::Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    host == "localhost"
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// What [`check_server`] allows: the relay's base (the MCP URL's origin) and a warning to show
/// when the dev override is in use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerOk {
    pub api_base: String,
    pub warning: Option<String>,
}

/// Checks the AMP server and the login (R-M14, T-H-1, T-H-8).
pub fn check_server(
    mcp_url: &str,
    login: LoginKind,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ServerOk, String> {
    match login {
        LoginKind::OAuth | LoginKind::AgentToken => {}
        LoginKind::StaticToken => {
            return Err(
                "remote control needs your own AMP login: an API token (AMP_TOKEN, amp_…) can't \
                 enable it. Unset AMP_TOKEN and run `amp-harness login`."
                    .to_owned(),
            );
        }
        LoginKind::None => {
            return Err(
                "remote control needs your AMP login, and isn't available on an AMP server with \
                 sign-in turned off. Run `amp-harness login`."
                    .to_owned(),
            );
        }
    }
    let url = reqwest::Url::parse(mcp_url.trim())
        .map_err(|_| "the AMP server address is not a URL".to_owned())?;
    let origin = url.origin().ascii_serialization();
    match url.scheme() {
        "https" => Ok(ServerOk {
            api_base: origin,
            warning: None,
        }),
        "http" if is_loopback(&url) => {
            if env(ENV_INSECURE_LOOPBACK).is_some_and(|v| truthy(&v)) {
                Ok(ServerOk {
                    api_base: origin.clone(),
                    warning: Some(format!(
                        "WARNING: remote control over plain http to {origin} \
                         ({ENV_INSECURE_LOOPBACK}=1). For local testing only: never use this \
                         with a real AMP."
                    )),
                })
            } else {
                Err(format!(
                    "remote control needs https; {origin} is plain http (for local testing on \
                     this computer only, set {ENV_INSECURE_LOOPBACK}=1)"
                ))
            }
        }
        "http" => Err(format!(
            "remote control needs https; refusing plain http to {origin}"
        )),
        other => Err(format!("remote control can't use a {other}: AMP address")),
    }
}

/// An OAuth access token or an agent token (`aat_…`), never an `amp_` API token (the relay
/// refuses it too).
pub fn check_token(token: &str) -> Result<(), String> {
    if token.trim().starts_with("amp_") {
        return Err("remote control can't use an amp_ API token; run `amp-harness login`".into());
    }
    if token.trim().is_empty() {
        return Err("no AMP login; run `amp-harness login`".into());
    }
    Ok(())
}

fn on_off(v: &str) -> Result<bool, String> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        other => Err(format!("unknown value `{other}`: use true or false")),
    }
}

/// `[remote]` in a parsed config file, checked: a table of [`REMOTE_KEYS`]; `enabled` and
/// `at_startup` booleans, `device_approval` `"amp"` or `"keyboard"` (#6324). `None` when the file
/// has no `[remote]`.
pub fn remote_table(doc: &toml::Table) -> Result<Option<&toml::Table>, String> {
    let Some(remote) = doc.get("remote") else {
        return Ok(None);
    };
    let Some(table) = remote.as_table() else {
        return Err("[remote] must be a table".to_owned());
    };
    for (k, v) in table {
        if !REMOTE_KEYS.contains(&k.as_str()) {
            return Err(format!(
                "[remote] {k}: unknown setting (use {})",
                REMOTE_KEYS.join(", ")
            ));
        }
        if k == "device_approval" {
            if !matches!(v.as_str().map(str::trim), Some("amp" | "keyboard")) {
                return Err(format!("[remote] {k}: must be \"amp\" or \"keyboard\""));
            }
        } else if !v.is_bool() {
            return Err(format!("[remote] {k}: must be true or false"));
        }
    }
    Ok(Some(table))
}

/// `[remote] at_startup` in a parsed config file (default false).
pub fn remote_at_startup(doc: &toml::Table) -> Result<bool, String> {
    Ok(remote_table(doc)?
        .and_then(|t| t.get("at_startup"))
        .and_then(toml::Value::as_bool)
        .unwrap_or(false))
}

/// Whether the interactive chat turns remote control on at start (#6280): [`ENV_AT_STARTUP`]
/// (`1`/`0`, `true`/`false`, `on`/`off`), then the person's config.toml `[remote] at_startup`,
/// else off. `user_config` is the person's config.toml text, never a repo's: a repo can't turn
/// remote control on.
pub fn resolve_at_startup(
    env: &dyn Fn(&str) -> Option<String>,
    user_config: Option<&str>,
) -> Result<bool, String> {
    if let Some(v) = env(ENV_AT_STARTUP).filter(|v| !v.trim().is_empty()) {
        return on_off(&v).map_err(|e| format!("{ENV_AT_STARTUP}: {e}"));
    }
    let Some(text) = user_config else {
        return Ok(false);
    };
    let doc: toml::Table = toml::from_str(text).map_err(|e| format!("config.toml: {e}"))?;
    remote_at_startup(&doc)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: std::collections::HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |k| map.get(k).cloned()
    }

    #[test]
    fn server_and_login_checks() {
        let none = env_of(&[]);
        assert!(check_server("https://amp.example/mcp", LoginKind::OAuth, &none).is_ok());
        assert!(check_server("https://amp.example/mcp", LoginKind::StaticToken, &none).is_err());
        assert!(check_server("https://amp.example/mcp", LoginKind::None, &none).is_err());
        assert!(check_server("http://amp.example/mcp", LoginKind::OAuth, &none).is_err());
        assert!(check_server("http://127.0.0.1:9/mcp", LoginKind::OAuth, &none).is_err());
        let dev = env_of(&[(ENV_INSECURE_LOOPBACK, "1")]);
        let ok = check_server("http://127.0.0.1:9/mcp", LoginKind::OAuth, &dev).unwrap();
        assert_eq!(ok.api_base, "http://127.0.0.1:9");
        assert!(ok.warning.unwrap().contains("WARNING"));
        // The override never allows a non-loopback host.
        assert!(check_server("http://10.0.0.5/mcp", LoginKind::OAuth, &dev).is_err());
        assert!(check_token("amp_abc").is_err());
        assert!(check_token("eyJhbGciOi").is_ok());
        // #6278: an agent token is a credential remote control accepts.
        assert!(check_server("https://amp.example/mcp", LoginKind::AgentToken, &none).is_ok());
        assert!(check_token("aat_abc").is_ok());
    }

    #[test]
    fn switches_only_turn_it_off() {
        let dir = std::env::temp_dir().join(format!("amp-rc-policy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let on = dir.join("on.toml");
        let off = dir.join("off.toml");
        std::fs::write(&on, "[remote]\nenabled = true\n").unwrap();
        std::fs::write(&off, "[remote]\nenabled = false\n").unwrap();
        let none = env_of(&[]);
        let s = |managed: Vec<PathBuf>, user: Option<&Path>, repo: Option<&Path>| LocalSwitches {
            managed,
            user: user.map(Path::to_path_buf),
            repo: repo.map(Path::to_path_buf),
        };
        assert!(s(vec![], Some(&on), Some(&on)).check(&none).is_ok());
        assert!(s(vec![], None, Some(&off)).check(&none).is_err());
        assert!(s(vec![], Some(&off), Some(&on)).check(&none).is_err());
        assert!(s(vec![off.clone()], Some(&on), None).check(&none).is_err());
        let disabled = env_of(&[(ENV_DISABLE, "1")]);
        assert!(s(vec![], None, None).check(&disabled).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn at_startup_is_off_unless_the_env_or_the_persons_config_turns_it_on() {
        let none = env_of(&[]);
        assert_eq!(resolve_at_startup(&none, None), Ok(false));
        assert_eq!(
            resolve_at_startup(&none, Some("[tui]\nmouse = true\n")),
            Ok(false)
        );
        assert_eq!(
            resolve_at_startup(&none, Some("[remote]\nat_startup = true\n")),
            Ok(true)
        );
        assert_eq!(
            resolve_at_startup(
                &none,
                Some("[remote]\nenabled = true\nat_startup = false\n")
            ),
            Ok(false)
        );
        // The env wins over the file, both ways.
        let on = env_of(&[(ENV_AT_STARTUP, "on")]);
        assert_eq!(resolve_at_startup(&on, None), Ok(true));
        let off = env_of(&[(ENV_AT_STARTUP, "0")]);
        assert_eq!(
            resolve_at_startup(&off, Some("[remote]\nat_startup = true\n")),
            Ok(false)
        );
        // Bad values are errors that name the setting.
        let bad = env_of(&[(ENV_AT_STARTUP, "maybe")]);
        assert!(
            resolve_at_startup(&bad, None)
                .unwrap_err()
                .contains(ENV_AT_STARTUP)
        );
        assert!(
            resolve_at_startup(&none, Some("[remote]\nat_startup = \"yes\"\n"))
                .unwrap_err()
                .contains("[remote] at_startup")
        );
        assert_eq!(
            resolve_at_startup(
                &none,
                Some("[remote]\ndevice_approval = \"keyboard\"\nat_startup = true\n")
            ),
            Ok(true)
        );
        assert!(
            resolve_at_startup(&none, Some("[remote]\nat_start = true\n"))
                .unwrap_err()
                .contains("unknown setting")
        );
        assert!(resolve_at_startup(&none, Some("remote = 1\n")).is_err());
    }
}

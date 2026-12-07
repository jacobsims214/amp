//! The chat's remote link (#2373, protocol.md): built from the session the chat runs, so the
//! relay is always the AMP server the harness is logged in to (the MCP URL's origin), never a URL
//! from a repo or a link. `/remote` (#2376) turns it on with [`amp_core::remote::RemoteLink::enable`].
//!
//! - Login: the person's OAuth login from the credential store (keychain or file), or their agent
//!   token (`AMP_AGENT_TOKEN`, `aat_…`, protocol.md 8.4.3, #6278), which wins and needs no login.
//!   `AMP_TOKEN` (an `amp_` API token) and no login at all (an auth-off AMP) are refused.
//! - Transport: `https`; plain `http` only to loopback with `AMP_HARNESS_REMOTE_INSECURE_LOOPBACK=1`
//!   (warned).
//! - Off switches (re-read on every enable and reconnect): `AMP_HARNESS_DISABLE_REMOTE=1`, the
//!   managed file's, the user config's and the repo config's `[remote] enabled = false`.
//! - State: the harness key in the keychain (or `remote-harness-key.json` 0600 when logins are in
//!   a file), pins in `<state>/remote-devices.json`, the local action log in
//!   `<state>/remote-actions.log` (metadata only), session ends the relay hasn't heard yet in
//!   `<state>/remote-pending-ends.json` (#2396), and one locked record per running session in
//!   `<state>/remote-live/` so the next `/remote` ends a session a killed chat left behind (#2424).
//! - Lifetime: none unless the org set an idle limit or a maximum lifetime (#2424); the link
//!   reconnects and renews its token for as long as it takes.
//! - Redaction: provider keys and secret headers, secret-looking environment values, the login's
//!   tokens.

use std::{path::PathBuf, sync::Arc};

use amp_core::remote::{
    LinkTuning, RemoteDeps, RemoteHost, RemoteLink, RemoteSetup, TokenSource,
    crypto::KeyStore,
    policy::{self, LocalSwitches, LoginKind},
    redact::Redactor,
};
use amp_mcp::{AmpMcpClient, Auth, CredentialBackend, Settings};
use futures::future::BoxFuture;

use amp_core::{agent::Runtime, manager_feed::ManagerFeed};

/// The harness's AMP login, for the relay.
struct HarnessLogin {
    settings: Settings,
    mcp: Arc<AmpMcpClient>,
}

impl TokenSource for HarnessLogin {
    fn oauth_token(&self) -> BoxFuture<'static, Result<String, String>> {
        let settings = self.settings.clone();
        Box::pin(async move {
            if let Auth::Static { token, .. } = &settings.auth
                && settings.auth.is_agent_token()
            {
                return Ok(token.expose().to_owned());
            }
            if matches!(settings.auth, Auth::Static { .. }) {
                return Err(
                    policy::check_server(&settings.url, LoginKind::StaticToken, &|_| None)
                        .err()
                        .unwrap_or_default(),
                );
            }
            let backend = CredentialBackend::resolve().map_err(|e| e.to_string())?;
            amp_mcp::oauth::access_token(&settings.url, settings.ca_file.as_deref(), &backend)
                .await
                .map_err(|e| match e {
                    amp_mcp::McpError::AuthRequired { .. } => {
                        "remote control needs your AMP login; run `amp-harness login`".to_owned()
                    }
                    other => format!("your AMP login could not be used: {other}"),
                })
        })
    }

    fn user_id(&self) -> BoxFuture<'static, Result<i64, String>> {
        let mcp = Arc::clone(&self.mcp);
        let settings = self.settings.clone();
        let agent_token = settings.auth.is_agent_token();
        Box::pin(async move {
            let me = crate::whoami::fetch(&mcp)
                .await
                .map_err(|e| whoami_error_text(&settings.url, &settings.auth, &e))?;
            if me.account.as_deref() == Some("agent") {
                return Err("remote control is for people: this login is an agent account".into());
            }
            // An agent token is a token too (`via_api_token`), and the one remote control takes.
            if me.via_api_token && !agent_token {
                return Err(
                    "remote control can't use an amp_ API token; run `amp-harness login`".into(),
                );
            }
            me.user_id
                .ok_or_else(|| "AMP did not say who you are (amp_whoami)".to_owned())
        })
    }
}

/// Why `/remote` couldn't ask AMP who you are. AMP refusing the agent token (a 401 on
/// `AMP_AGENT_TOKEN`, e.g. once it was revoked) gets `amp-harness whoami`'s own words (#6345),
/// not MCP's "AMP login required ... set AMP_TOKEN", which can't help: remote control refuses
/// `AMP_TOKEN` and a daemon can't log in. `serve` retries that reason slowly
/// ([`AGENT_TOKEN_REFUSED_MARK`]).
pub(crate) fn whoami_error_text(
    url: &str,
    auth: &Auth,
    e: &amp_core::tools::ToolCallError,
) -> String {
    match e {
        amp_core::tools::ToolCallError::Mcp(e) if auth.is_agent_token() && e.is_auth_required() => {
            crate::conn::connect_message(url, Some(auth), e)
        }
        e => format!("who you are in AMP (amp_whoami): {e}"),
    }
}

/// The part of [`whoami_error_text`]'s refused-agent-token text `serve` recognises.
pub(crate) const AGENT_TOKEN_REFUSED_MARK: &str = "refused the token in AMP_AGENT_TOKEN";

fn host_name() -> String {
    std::env::var("AMP_HARNESS_HOST_NAME")
        .ok()
        .or_else(|| {
            std::process::Command::new("hostname")
                .arg("-s")
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| String::from_utf8(o.stdout).ok())
        })
        .map(|s| s.trim().chars().take(64).collect::<String>())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "laptop".to_owned())
}

fn os_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    }
}

/// The login kind `settings` give, without asking AMP.
async fn login_kind(settings: &Settings) -> LoginKind {
    if settings.auth.is_agent_token() {
        return LoginKind::AgentToken;
    }
    if matches!(settings.auth, Auth::Static { .. }) {
        return LoginKind::StaticToken;
    }
    match CredentialBackend::resolve() {
        Ok(backend) => match amp_mcp::oauth::has_login(&settings.url, &backend).await {
            Ok(true) => LoginKind::OAuth,
            _ => LoginKind::None,
        },
        Err(_) => LoginKind::None,
    }
}

/// The shell's [`RemoteHost`] with the session file the chat writes now (#6258): the source of
/// the history a paired browser reads (protocol 6.6.1). `file` is the handle a `/sessions`
/// resume updates, so history follows the conversation being continued.
///
/// `policy` is the chat's tool policy (`BuiltAgent::policy`): the link's uploads directory
/// becomes its uploads fence's own directory (#6332), so the chat can read what it is told was
/// attached, with or without a session file.
pub struct WithSessionFile {
    pub host: Arc<dyn RemoteHost>,
    pub file: Arc<std::sync::Mutex<Option<PathBuf>>>,
    pub policy: Option<Arc<amp_core::policy::ToolPolicy>>,
}

impl RemoteHost for WithSessionFile {
    fn start_prompt(
        &self,
        prompt_id: String,
        text: String,
        origin: amp_core::chat_event::PromptOrigin,
    ) -> BoxFuture<'static, bool> {
        self.host.start_prompt(prompt_id, text, origin)
    }

    fn stop(&self) -> BoxFuture<'static, ()> {
        self.host.stop()
    }

    fn status(&self) -> amp_core::remote::HostStatus {
        self.host.status()
    }

    fn session_file(&self) -> Option<PathBuf> {
        self.file.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn uploads_dir(&self, root: &std::path::Path, own: &std::path::Path) {
        if let Some(policy) = &self.policy {
            policy.set_uploads(root, Some(own.to_path_buf()));
        }
        self.host.uploads_dir(root, own);
    }

    fn commands(&self) -> amp_core::remote::envelope::CommandsBody {
        self.host.commands()
    }

    fn run_slash(
        &self,
        name: String,
        args: Option<String>,
        device_name: String,
    ) -> BoxFuture<'static, amp_core::remote::SlashOutcome> {
        self.host.run_slash(name, args, device_name)
    }

    fn answer(
        &self,
        task_id: i64,
        answer: String,
        device_name: String,
    ) -> BoxFuture<'static, Result<(), String>> {
        self.host.answer(task_id, answer, device_name)
    }

    fn start_prompt_with_attachments(
        &self,
        prompt_id: String,
        text: String,
        origin: amp_core::chat_event::PromptOrigin,
        attachments: Vec<amp_core::remote::uploads::PromptAttachment>,
    ) -> BoxFuture<'static, amp_core::remote::AttachedStart> {
        self.host
            .start_prompt_with_attachments(prompt_id, text, origin, attachments)
    }
}

/// Keychain accounts of MCP servers' secrets (`mcp:[repo:<id>:]<server>:…`).
const MCP_ACCOUNT_PREFIX: &str = "mcp:";

/// The MCP secret values to redact: `cached` keychain values, and the values of the variables
/// `names` (secret variable names the runtime knows) in `env`. Never logged.
fn mcp_secret_values(
    cached: Vec<String>,
    names: impl IntoIterator<Item = String>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    cached
        .into_iter()
        .chain(names.into_iter().filter_map(|n| env(&n)))
        .filter(|v| !v.trim().is_empty())
        .collect()
}

/// The chat's remote link, or why remote control can't be used here (shown by `/remote`).
/// `Ok` carries the dev-override warning to show, if any. Nothing is sent until `enable`.
pub async fn build(
    rt: &Arc<Runtime>,
    feed: &Arc<ManagerFeed>,
    project_id: Option<i64>,
    settings: &Settings,
    host: Arc<dyn RemoteHost>,
) -> Result<(RemoteLink, Option<String>), String> {
    let env = |k: &str| std::env::var(k).ok();
    let paths = rt.paths.clone();
    let switches = LocalSwitches::new(
        &env,
        paths.user_file.clone(),
        paths.repo_dir.as_ref().map(|d| d.join("config.toml")),
    );
    switches.check(&env)?;
    let server = policy::check_server(&settings.url, login_kind(settings).await, &env)?;
    let redactor = Redactor::new();
    redactor.add_env(std::env::vars());
    // The agent token left the environment at start (8.4.3); it is a known secret all the same.
    if let Auth::Static { token, .. } = &settings.auth {
        redactor.add_values([token.expose().to_owned()]);
    }
    {
        let rt = Arc::clone(rt);
        redactor.add_source(Arc::new(move || {
            amp_core::providers::secret_values(
                &rt.current_models(),
                &amp_core::providers::SystemKeys::from_env(),
            )
        }));
    }
    // #2391 (M4): MCP servers' secrets too: the keychain values the harness has read for them
    // (`secret_env`, `secret_headers`, OAuth client secrets; from the cache, so no new keychain
    // read) and the values of every variable a server reads a secret from (`bearer_env`,
    // `${env:..}`), whatever its name.
    {
        let rt = Arc::clone(rt);
        redactor.add_source(Arc::new(move || {
            mcp_secret_values(
                amp_mcp::keychain_cached_secrets(&amp_mcp::keychain_service(), MCP_ACCOUNT_PREFIX),
                rt.secret_env()
                    .into_iter()
                    .chain(rt.pass_env.iter().cloned()),
                &|k| std::env::var(k).ok(),
            )
        }));
    }
    // #2391 (M5): read the sources again when a key is stored (`/connect`, `mcp secret`), a
    // secret is read for a server that just started, or the config is reloaded.
    {
        let rt = Arc::clone(rt);
        redactor.set_epoch(Arc::new(move || {
            rt.secrets_generation()
                .wrapping_add(amp_mcp::keychain_generation())
        }));
    }
    // `[remote] device_approval` (7.8.4): the managed files and the person's config; any one
    // saying "keyboard" wins. A repo config can't set it (repo_config.rs).
    let device_approval = amp_core::remote::device_approval::DeviceApproval::from_files(
        switches
            .managed
            .iter()
            .chain(switches.user.as_ref())
            .map(|p| p.as_path()),
    );
    let keys = KeyStore::resolve()?;
    let state: PathBuf = rt.state_dir.clone();
    let link = RemoteLink::new(RemoteDeps {
        setup: RemoteSetup {
            api_base: server.api_base,
            web_origin: amp_mcp::url_origin(settings.web_url.as_deref().unwrap_or(&settings.url)),
            ca_file: settings.ca_file.clone(),
            project_id,
            host: host_name(),
            os: os_name().to_owned(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
        },
        tokens: Arc::new(HarnessLogin {
            settings: settings.clone(),
            mcp: Arc::clone(&rt.mcp),
        }),
        host,
        feed: Arc::clone(feed),
        keys,
        pins: Some(state.join(amp_core::remote::pairing::PIN_FILE)),
        action_log: Some(state.join("remote-actions.log")),
        pending_ends: Some(state.join(amp_core::remote::pending::PENDING_ENDS_FILE)),
        redactor,
        switches: Arc::new(move || switches.check(&|k: &str| std::env::var(k).ok())),
        tuning: LinkTuning::default(),
    });
    link.set_device_approval(device_approval);
    Ok((link, server.warning))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Test-only: the `/remote` reason for a 401 while asking AMP who you are, with `auth`.
    pub(crate) fn refused_whoami_text(auth: &Auth) -> String {
        let e = amp_core::tools::ToolCallError::Mcp(amp_mcp::McpError::AuthRequired {
            challenge: None,
        });
        whoami_error_text("https://amp.example/mcp", auth, &e)
    }

    pub(crate) fn agent_token_auth() -> Auth {
        Auth::Static {
            token: amp_mcp::StaticToken::new("aat_abcdef0123456789xxxxxxxxxxxxxxxxxxxx").unwrap(),
            env: amp_mcp::ENV_AGENT_TOKEN.to_owned(),
        }
    }

    /// #6345: AMP refusing the agent token gets whoami's words, never "AMP login required ...
    /// set AMP_TOKEN"; other credentials and other failures keep the generic text.
    #[test]
    fn a_refused_agent_token_says_so() {
        let text = refused_whoami_text(&agent_token_auth());
        assert!(text.contains(AGENT_TOKEN_REFUSED_MARK), "{text}");
        assert!(
            text.contains("Set a new token in AMP_AGENT_TOKEN"),
            "{text}"
        );
        assert!(!text.contains("AMP login required"), "{text}");
        assert!(!text.contains("aat_abcdef0123"), "the token leaked: {text}");

        let other = Auth::Static {
            token: amp_mcp::StaticToken::new("amp_0123456789").unwrap(),
            env: amp_mcp::ENV_TOKEN.to_owned(),
        };
        assert!(
            refused_whoami_text(&other).starts_with("who you are in AMP (amp_whoami): "),
            "{}",
            refused_whoami_text(&other)
        );
        let closed = amp_core::tools::ToolCallError::Mcp(amp_mcp::McpError::Closed);
        assert_eq!(
            whoami_error_text("https://amp.example/mcp", &agent_token_auth(), &closed),
            "who you are in AMP (amp_whoami): MCP connection is closed"
        );
    }

    /// M4: an MCP server's keychain secret and a secret read from a variable whose name doesn't
    /// look secret are both redacted.
    #[test]
    fn mcp_secrets_reach_the_redactor() {
        let redactor = Redactor::new();
        redactor.add_env([("BRAVE_SEARCH".to_owned(), "env-value-brave-0001".to_owned())]);
        let env = |k: &str| (k == "BRAVE_SEARCH").then(|| "env-value-brave-0001".to_owned());
        redactor.add_source(Arc::new(move || {
            mcp_secret_values(
                vec!["keychain-mcp-header-0002".to_owned(), "  ".to_owned()],
                ["BRAVE_SEARCH".to_owned(), "UNSET_VAR".to_owned()],
                &env,
            )
        }));
        assert_eq!(
            redactor.redact("tool said keychain-mcp-header-0002 and env-value-brave-0001"),
            "tool said [redacted] and [redacted]"
        );
    }
}

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::prelude::BASE64_URL_SAFE_NO_PAD;
use rig_agent::AgentBuilder;
use rig_core::completion::{Effort, OnUnsupported, Reasoning};
use rig_core::http_client::{
    DynHttpClient, Error as HttpError, Exchange, HeaderMap, HeaderValue, HttpMiddleware,
    Result as HttpResult, StatusCode,
};
use rig_core::operation::Completion;
use rig_core::providers::chatgpt;
use rig_core::providers::gemini::GeminiConfig;
use rig_core::providers::openai::{OpenAIConfig, wire::DEEPSEEK};
use rig_core::tool::{Tool, ToolContext, args_schema};
use rig_core::wasm_compat::WasmBoxedFuture;
use rig_core::{DynModel, Model};
use rig_reqwest::ReqwestClient;
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};

use crate::config::{AgentConfig, ModelRouteConfig, WorkerModelConfig, expand_tilde};

use super::gemini_live::{GeminiLiveWs, LiveSessions};

const TOKEN_EXPIRY_SKEW_SECS: i64 = 120;
const DEVICE_CODE_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/usercode";
const DEVICE_TOKEN_URL: &str = "https://auth.openai.com/api/accounts/deviceauth/token";
const DEVICE_VERIFY_URL: &str = "https://auth.openai.com/codex/device";
const DEVICE_CALLBACK_URI: &str = "https://auth.openai.com/deviceauth/callback";

#[derive(Debug, Clone)]
pub struct ResolvedCodexAuth {
    pub access_token: String,
    pub id_token: Option<String>,
    pub account_id: Option<String>,
    pub expires_at_epoch: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct OAuthRefreshResponse {
    access_token: String,
    refresh_token: Option<String>,
    id_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DeviceCodeInitResponse {
    device_auth_id: String,
    #[serde(alias = "usercode")]
    user_code: String,
    interval: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct DeviceTokenPollResponse {
    authorization_code: String,
    code_verifier: String,
}

/// Cross-process RAII advisory file lock (`flock(LOCK_EX)`) so even concurrent processes
/// (`aumn-agent serve` + `probe-llm` / `replay`) serialize single-use refresh token rotation.
struct CrossProcessLockGuard {
    file: File,
}

impl CrossProcessLockGuard {
    async fn acquire(lock_path: PathBuf) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = lock_path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)?;
            }
            #[cfg(unix)]
            let file = {
                use std::os::unix::fs::OpenOptionsExt;
                std::fs::OpenOptions::new()
                    .create(true)
                    .read(true)
                    .write(true)
                    .truncate(false)
                    .mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW)
                    .open(&lock_path)
                    .with_context(|| format!("failed to open lockfile {}", lock_path.display()))?
            };
            #[cfg(not(unix))]
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)?;

            #[cfg(unix)]
            {
                use std::os::unix::io::AsRawFd;
                let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
                if rc != 0 {
                    return Err(std::io::Error::last_os_error())
                        .context("flock(LOCK_EX) failed on codex_auth lockfile");
                }
            }
            Ok(Self { file })
        })
        .await
        .context("join error acquiring codex_auth flock")?
    }
}

impl Drop for CrossProcessLockGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            unsafe {
                let _ = libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
            }
        }
    }
}

/// Dedicated OAuth credential manager for `aumn-agent` (default `~/.aumn/agent/codex_auth.json`).
///
/// Coordinates refreshes across BOTH async tasks (`tokio::sync::Mutex`) AND OS processes
/// (`flock(LOCK_EX)` on `<auth_path>.lock`), ensuring a single refresher at all times.
#[derive(Clone)]
pub struct CodexAuthManager {
    auth_path: PathBuf,
    oauth_token_url: String,
    oauth_client_id: String,
    allow_refresh: bool,
    http: reqwest::Client,
    cache: Arc<RwLock<Option<ResolvedCodexAuth>>>,
    refresh_lock: Arc<Mutex<()>>,
    force_refresh: Arc<AtomicBool>,
}

impl CodexAuthManager {
    pub fn new(
        auth_path: impl Into<PathBuf>,
        oauth_token_url: impl Into<String>,
        oauth_client_id: impl Into<String>,
        allow_refresh: bool,
    ) -> Self {
        let auth_path = expand_tilde(&auth_path.into());
        let oauth_token_url = oauth_token_url.into();
        let mut http_builder = reqwest::Client::builder().timeout(Duration::from_secs(20));
        if is_loopback_endpoint(&oauth_token_url) {
            http_builder = http_builder.no_proxy();
        }
        let http = http_builder.build().unwrap_or_default();
        Self {
            auth_path,
            oauth_token_url,
            oauth_client_id: oauth_client_id.into(),
            allow_refresh,
            http,
            cache: Arc::new(RwLock::new(None)),
            refresh_lock: Arc::new(Mutex::new(())),
            force_refresh: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn auth_path(&self) -> &Path {
        &self.auth_path
    }

    pub(crate) fn credentials_configured(&self) -> bool {
        let is_current = |access: &str| {
            extract_jwt_exp(access).is_none_or(|expiry| jiff::Timestamp::now().as_second() < expiry)
        };
        if let Ok(access) =
            std::env::var("CHATGPT_ACCESS_TOKEN").or_else(|_| std::env::var("CODEX_ACCESS_TOKEN"))
            && !access.trim().is_empty()
        {
            return is_current(&access);
        }
        let Ok(doc) = self.read_auth_json() else {
            return false;
        };
        let token = |name| json_str(&doc, &["tokens", name]).or_else(|| json_str(&doc, &[name]));
        token("access_token").as_deref().is_some_and(is_current)
            || (self.allow_refresh && token("refresh_token").is_some())
    }

    pub fn invalidate(&self) {
        self.force_refresh.store(true, Ordering::SeqCst);
    }

    /// Exports an ephemeral access-token-only `CODEX_HOME` directory (with an empty `refresh_token`
    /// so no real refresh secret is ever exposed) compatible with `codex-cli >= 0.174` `auth.json`
    /// deserialization (`auth_mode = "chatgpt"`, valid JWT `id_token`, `access_token`,
    /// `refresh_token = ""`, `account_id`, `last_refresh`), so child `codex exec` runs never rotate
    /// tokens or touch `~/.codex/auth.json`!
    pub async fn prepare_ephemeral_codex_home(&self, base_dir: &Path) -> Result<PathBuf> {
        let creds = self.valid_credentials().await?;
        let home_dir = base_dir.join("acp_codex_home");
        let eph_auth = home_dir.join("auth.json");
        validate_auth_path_isolation(&eph_auth)?;
        let id_token = creds
            .id_token
            .as_deref()
            .filter(|tok| decode_jwt_payload(tok).is_some())
            .map(ToString::to_string)
            .or_else(|| decode_jwt_payload(&creds.access_token).map(|_| creds.access_token.clone()))
            .unwrap_or_else(|| {
                synthesize_minimal_id_jwt(creds.account_id.as_deref(), creds.expires_at_epoch)
            });
        let doc = serde_json::json!({
            "auth_mode": "chatgpt",
            "OPENAI_API_KEY": serde_json::Value::Null,
            "tokens": {
                "id_token": id_token,
                "access_token": creds.access_token,
                "refresh_token": "",
                "account_id": creds.account_id,
            },
            "last_refresh": jiff::Timestamp::now().to_string(),
        });
        atomic_write_json_0600(&eph_auth, &doc)?;
        Ok(home_dir)
    }

    /// Runs OpenAI's official Device Code OAuth flow to create an independent session in `self.auth_path`,
    /// completely decoupled from interactive `~/.codex/auth.json`.
    pub async fn login_device_flow(&self) -> Result<ResolvedCodexAuth> {
        validate_auth_path_isolation(&self.auth_path)?;
        let init_resp = self
            .http
            .post(DEVICE_CODE_URL)
            .json(&serde_json::json!({ "client_id": self.oauth_client_id }))
            .send()
            .await
            .context("failed to request ChatGPT device code")?;

        if !init_resp.status().is_success() {
            let status = init_resp.status();
            let text = init_resp.text().await.unwrap_or_default();
            bail!("device code init failed ({status}): {text}");
        }
        let device: DeviceCodeInitResponse = init_resp.json().await?;
        let poll_secs = device
            .interval
            .as_ref()
            .and_then(|v| {
                v.as_u64()
                    .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
            })
            .unwrap_or(5)
            .max(2);

        println!("============================================================");
        println!("  aumn-agent Dedicated ChatGPT Subscription Login");
        println!("  1) Open:  {DEVICE_VERIFY_URL}");
        println!("  2) Enter: {}", device.user_code);
        println!(
            "  Credentials will be saved to isolated store: {}",
            self.auth_path.display()
        );
        println!("============================================================");

        let deadline = std::time::Instant::now() + Duration::from_secs(15 * 60);
        let code_pair = loop {
            if std::time::Instant::now() >= deadline {
                bail!("timed out waiting for device code authorization");
            }
            tokio::time::sleep(Duration::from_secs(poll_secs)).await;

            let poll_resp = self
                .http
                .post(DEVICE_TOKEN_URL)
                .json(&serde_json::json!({
                    "device_auth_id": device.device_auth_id,
                    "user_code": device.user_code,
                }))
                .send()
                .await?;

            let status = poll_resp.status();
            if status.as_u16() == 403 || status.as_u16() == 404 {
                continue;
            }
            if !status.is_success() {
                let body = poll_resp.text().await.unwrap_or_default();
                bail!("device authorization failed ({status}): {body}");
            }
            break poll_resp.json::<DeviceTokenPollResponse>().await?;
        };

        let token_resp = self
            .http
            .post(&self.oauth_token_url)
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", self.oauth_client_id.as_str()),
                ("code", code_pair.authorization_code.as_str()),
                ("code_verifier", code_pair.code_verifier.as_str()),
                ("redirect_uri", DEVICE_CALLBACK_URI),
            ])
            .send()
            .await
            .context("failed exchanging device authorization code")?;

        if !token_resp.status().is_success() {
            let status = token_resp.status();
            let body = token_resp.text().await.unwrap_or_default();
            bail!("OAuth code exchange failed ({status}): {body}");
        }
        let tokens: OAuthRefreshResponse = token_resp.json().await?;

        let lock_path = self.lockfile_path();
        let _flock = CrossProcessLockGuard::acquire(lock_path).await?;
        let base_doc = serde_json::json!({ "auth_mode": "chatgpt" });
        let resolved = self.persist_refreshed(base_doc, tokens, None)?;
        *self.cache.write().await = Some(resolved.clone());
        println!(
            "Successfully saved isolated ChatGPT subscription session to {}",
            self.auth_path.display()
        );
        Ok(resolved)
    }

    fn lockfile_path(&self) -> PathBuf {
        let mut os = self.auth_path.as_os_str().to_os_string();
        os.push(".lock");
        PathBuf::from(os)
    }

    pub async fn valid_credentials(&self) -> Result<ResolvedCodexAuth> {
        if let Ok(env_token) =
            std::env::var("CHATGPT_ACCESS_TOKEN").or_else(|_| std::env::var("CODEX_ACCESS_TOKEN"))
            && !env_token.trim().is_empty()
        {
            let id_token = std::env::var("CHATGPT_ID_TOKEN")
                .or_else(|_| std::env::var("CODEX_ID_TOKEN"))
                .ok()
                .filter(|s| !s.trim().is_empty());
            let account_id = std::env::var("CHATGPT_ACCOUNT_ID")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| id_token.as_deref().and_then(extract_jwt_account_id))
                .or_else(|| extract_jwt_account_id(&env_token));
            return Ok(ResolvedCodexAuth {
                expires_at_epoch: extract_jwt_exp(&env_token),
                access_token: env_token,
                id_token,
                account_id,
            });
        }

        if !self.force_refresh.load(Ordering::SeqCst)
            && let Some(cached) = self.cache.read().await.clone()
            && !is_expired(cached.expires_at_epoch)
        {
            return Ok(cached);
        }

        let _in_proc_guard = self.refresh_lock.lock().await;
        validate_auth_path_isolation(&self.auth_path)?;
        let _cross_proc_guard = CrossProcessLockGuard::acquire(self.lockfile_path()).await?;
        let forced = self.force_refresh.swap(false, Ordering::SeqCst);

        // Re-read disk AFTER acquiring both in-process and cross-process locks!
        let raw_doc = self.read_auth_json()?;
        let disk_access = json_str(&raw_doc, &["tokens", "access_token"])
            .or_else(|| json_str(&raw_doc, &["access_token"]));
        let disk_refresh = json_str(&raw_doc, &["tokens", "refresh_token"])
            .or_else(|| json_str(&raw_doc, &["refresh_token"]));
        let disk_id_token = json_str(&raw_doc, &["tokens", "id_token"])
            .or_else(|| json_str(&raw_doc, &["id_token"]));
        let disk_account_id = json_str(&raw_doc, &["tokens", "account_id"])
            .or_else(|| json_str(&raw_doc, &["account_id"]))
            .or_else(|| disk_id_token.as_deref().and_then(extract_jwt_account_id))
            .or_else(|| disk_access.as_deref().and_then(extract_jwt_account_id));

        if !forced && let Some(access) = disk_access.clone() {
            let exp = extract_jwt_exp(&access);
            if !is_expired(exp) {
                let resolved = ResolvedCodexAuth {
                    access_token: access,
                    id_token: disk_id_token,
                    account_id: disk_account_id,
                    expires_at_epoch: exp,
                };
                *self.cache.write().await = Some(resolved.clone());
                return Ok(resolved);
            }
        }

        if !self.allow_refresh {
            if let Some(access) = disk_access {
                let exp = extract_jwt_exp(&access);
                if exp.is_none_or(|e| jiff::Timestamp::now().as_second() < e) {
                    return Ok(ResolvedCodexAuth {
                        access_token: access,
                        id_token: disk_id_token,
                        account_id: disk_account_id,
                        expires_at_epoch: exp,
                    });
                }
            }
            bail!(
                "access_token in {} is expired and `allow_token_refresh = false` for this process; \
                 let `aumn-agent serve` refresh it or run `aumn-agent auth refresh`",
                self.auth_path.display()
            );
        }

        let Some(refresh_token) = disk_refresh.clone() else {
            if let Some(access) = disk_access {
                let resolved = ResolvedCodexAuth {
                    expires_at_epoch: extract_jwt_exp(&access),
                    access_token: access,
                    id_token: disk_id_token,
                    account_id: disk_account_id,
                };
                *self.cache.write().await = Some(resolved.clone());
                return Ok(resolved);
            }
            bail!(
                "no valid access_token or refresh_token in {}; run `aumn-agent auth login` first",
                self.auth_path.display()
            );
        };

        debug!(
            path = %self.auth_path.display(),
            "refreshing dedicated ChatGPT OAuth access token under exclusive flock"
        );
        let refreshed = self.exchange_refresh_token(&refresh_token).await?;
        let resolved = self.persist_refreshed(raw_doc, refreshed, disk_account_id)?;
        *self.cache.write().await = Some(resolved.clone());
        info!(path = %self.auth_path.display(), "rotated dedicated ChatGPT OAuth token");
        Ok(resolved)
    }

    fn read_auth_json(&self) -> Result<serde_json::Value> {
        validate_auth_path_isolation(&self.auth_path)?;
        let raw = std::fs::read_to_string(&self.auth_path).with_context(|| {
            format!(
                "failed to read dedicated Codex credentials at {} (run `aumn-agent auth login`)",
                self.auth_path.display()
            )
        })?;
        serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in {}", self.auth_path.display()))
    }

    async fn exchange_refresh_token(&self, refresh_token: &str) -> Result<OAuthRefreshResponse> {
        let resp = self
            .http
            .post(&self.oauth_token_url)
            .json(&serde_json::json!({
                "client_id": self.oauth_client_id,
                "grant_type": "refresh_token",
                "refresh_token": refresh_token,
            }))
            .send()
            .await
            .context("failed to reach OpenAI OAuth token endpoint")?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            bail!("OpenAI OAuth token refresh failed ({status}): {body}");
        }
        resp.json::<OAuthRefreshResponse>()
            .await
            .context("failed to decode OpenAI OAuth token response")
    }

    fn persist_refreshed(
        &self,
        mut doc: serde_json::Value,
        refreshed: OAuthRefreshResponse,
        fallback_account_id: Option<String>,
    ) -> Result<ResolvedCodexAuth> {
        let exp = extract_jwt_exp(&refreshed.access_token);
        let account_id = refreshed
            .id_token
            .as_deref()
            .and_then(extract_jwt_account_id)
            .or_else(|| extract_jwt_account_id(&refreshed.access_token))
            .or(fallback_account_id);

        if let Some(root) = doc.as_object_mut() {
            root.insert(
                "last_refresh".to_string(),
                serde_json::Value::String(jiff::Timestamp::now().to_string()),
            );
            let tokens_entry = root
                .entry("tokens")
                .or_insert_with(|| serde_json::json!({}));
            if let Some(tokens) = tokens_entry.as_object_mut() {
                tokens.insert(
                    "access_token".to_string(),
                    serde_json::Value::String(refreshed.access_token.clone()),
                );
                if let Some(rt) = &refreshed.refresh_token {
                    tokens.insert(
                        "refresh_token".to_string(),
                        serde_json::Value::String(rt.clone()),
                    );
                }
                if let Some(id_tok) = &refreshed.id_token {
                    tokens.insert(
                        "id_token".to_string(),
                        serde_json::Value::String(id_tok.clone()),
                    );
                }
                if let Some(acc) = &account_id {
                    tokens.insert(
                        "account_id".to_string(),
                        serde_json::Value::String(acc.clone()),
                    );
                }
            }
        }

        let persisted_id_token = refreshed
            .id_token
            .clone()
            .or_else(|| json_str(&doc, &["tokens", "id_token"]))
            .or_else(|| json_str(&doc, &["id_token"]));

        validate_auth_path_isolation(&self.auth_path)?;
        atomic_write_json_0600(&self.auth_path, &doc)?;

        Ok(ResolvedCodexAuth {
            access_token: refreshed.access_token,
            id_token: persisted_id_token,
            account_id,
            expires_at_epoch: exp,
        })
    }
}

pub(crate) fn validate_auth_path_isolation(candidate: &Path) -> Result<()> {
    ensure_distinct_auth_paths(candidate, &expand_tilde(Path::new("~/.codex/auth.json")))?;
    if let Some(home) = std::env::var_os("CODEX_HOME").filter(|home| !home.is_empty()) {
        ensure_distinct_auth_paths(candidate, &PathBuf::from(home).join("auth.json"))?;
    }
    Ok(())
}

fn ensure_distinct_auth_paths(candidate: &Path, interactive: &Path) -> Result<()> {
    fn resolve(path: &Path) -> Result<PathBuf> {
        match path.canonicalize() {
            Ok(abs) => Ok(abs),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let path = std::path::absolute(path)?;
                let Some(name) = path.file_name() else {
                    return Ok(path);
                };
                Ok(resolve(path.parent().context("missing auth path parent")?)?.join(name))
            }
            Err(err) => Err(err.into()),
        }
    }

    let resolved = resolve(candidate)?;
    let protected = resolve(interactive)?;
    ensure!(
        resolved != protected,
        "Codex auth must use a dedicated store separate from ~/.codex/auth.json"
    );
    if let Ok(meta) = std::fs::symlink_metadata(candidate) {
        ensure!(meta.is_file(), "Codex auth path must be a regular file");
        #[cfg(unix)]
        if let Ok(interactive_meta) = std::fs::metadata(interactive) {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                meta.dev() != interactive_meta.dev() || meta.ino() != interactive_meta.ino(),
                "Codex auth must use a dedicated store separate from ~/.codex/auth.json"
            );
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod auth_path_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn rejects_interactive_path_and_aliases() -> Result<()> {
        let tmp = tempfile::TempDir::new()?;
        let interactive = tmp.path().join(".codex");
        fs::create_dir(&interactive)?;
        let protected = interactive.join("auth.json");
        let dir_alias = tmp.path().join("alias");
        symlink(&interactive, &dir_alias)?;
        for candidate in [&protected, &dir_alias.join("auth.json")] {
            assert!(ensure_distinct_auth_paths(candidate, &protected).is_err());
        }
        fs::write(&protected, "interactive")?;
        let file_alias = tmp.path().join("file_alias");
        fs::hard_link(&protected, &file_alias)?;
        assert!(ensure_distinct_auth_paths(&file_alias, &protected).is_err());
        let isolated = tmp.path().join("data/codex_auth.json");
        ensure_distinct_auth_paths(&isolated, &protected)?;
        Ok(())
    }

    #[tokio::test]
    async fn ephemeral_codex_home_is_accepted_by_real_codex_cli_without_exposing_refresh_token()
    -> Result<()> {
        let tmp = tempfile::TempDir::new()?;
        let auth_path = tmp.path().join("dedicated_codex_auth.json");
        let exp = jiff::Timestamp::now().as_second() + 3600;
        let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
        let payload = BASE64_URL_SAFE_NO_PAD.encode(serde_json::to_vec(&serde_json::json!({
            "exp": exp,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_real_cli_check"
            }
        }))?);
        let jwt = format!("{header}.{payload}.sig");
        fs::write(
            &auth_path,
            serde_json::to_string_pretty(&serde_json::json!({
                "auth_mode": "chatgpt",
                "tokens": {
                    "access_token": jwt,
                    "refresh_token": "rt_secret_parent_only",
                    "account_id": "acct_real_cli_check"
                }
            }))?,
        )?;

        let mgr = CodexAuthManager::new(
            auth_path,
            "http://127.0.0.1:1/oauth/token",
            "app_EMoamEEZ73f0CkXaXp7hrann",
            false,
        );
        let eph_home = mgr.prepare_ephemeral_codex_home(tmp.path()).await?;
        let raw_eph = fs::read_to_string(eph_home.join("auth.json"))?;
        assert!(
            !raw_eph.contains("rt_secret_parent_only"),
            "ephemeral auth.json must never leak parent refresh_token"
        );
        let parsed: serde_json::Value = serde_json::from_str(&raw_eph)?;
        assert_eq!(parsed["tokens"]["refresh_token"].as_str(), Some(""));
        assert!(parsed["tokens"]["id_token"].as_str().is_some());

        match std::process::Command::new("codex")
            .args(["login", "status"])
            .env("CODEX_HOME", &eph_home)
            .env_remove("OPENAI_API_KEY")
            .output()
        {
            Ok(output) => {
                let combined = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr)
                );
                assert!(
                    output.status.success(),
                    "real `codex login status` rejected exported auth.json ({}): {combined}",
                    output.status
                );
                assert!(
                    combined.contains("ChatGPT"),
                    "unexpected `codex login status` output: {combined}"
                );
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        Ok(())
    }
}

pub fn atomic_write_json_0600(path: &Path, value: &serde_json::Value) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    // NamedTempFile creates private (0600 on Unix) files with unique names.
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer_pretty(&mut tmp, value)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    Ok(())
}

fn json_str(doc: &serde_json::Value, path: &[&str]) -> Option<String> {
    let mut cur = doc;
    for key in path {
        cur = cur.get(*key)?;
    }
    cur.as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn is_expired(expires_at_epoch: Option<i64>) -> bool {
    let Some(exp) = expires_at_epoch else {
        return false;
    };
    let now = jiff::Timestamp::now().as_second();
    now + TOKEN_EXPIRY_SKEW_SECS >= exp
}

fn synthesize_minimal_id_jwt(account_id: Option<&str>, expires_at_epoch: Option<i64>) -> String {
    let header = BASE64_URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let exp = expires_at_epoch.unwrap_or_else(|| jiff::Timestamp::now().as_second() + 3600);
    let payload_val = serde_json::json!({
        "exp": exp,
        "https://api.openai.com/auth": {
            "chatgpt_account_id": account_id.unwrap_or("chatgpt_ephemeral")
        }
    });
    let payload = BASE64_URL_SAFE_NO_PAD
        .encode(serde_json::to_vec(&payload_val).unwrap_or_else(|_| b"{}".to_vec()));
    format!("{header}.{payload}.sig")
}

pub fn decode_jwt_payload(jwt: &str) -> Option<serde_json::Value> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload_b64 = parts.next()?;
    let bytes = BASE64_URL_SAFE_NO_PAD
        .decode(payload_b64.trim_end_matches('='))
        .ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn extract_jwt_exp(jwt: &str) -> Option<i64> {
    decode_jwt_payload(jwt)?.get("exp")?.as_i64()
}

pub fn extract_jwt_account_id(jwt: &str) -> Option<String> {
    let payload = decode_jwt_payload(jwt)?;
    payload
        .get("https://api.openai.com/auth")
        .and_then(|v| v.get("chatgpt_account_id"))
        .and_then(|v| v.as_str())
        .or_else(|| payload.get("chatgpt_account_id").and_then(|v| v.as_str()))
        .map(ToString::to_string)
}

pub struct CodexOAuthMiddleware {
    auth: CodexAuthManager,
}

impl CodexOAuthMiddleware {
    pub fn new(auth: CodexAuthManager) -> Self {
        Self { auth }
    }
}

impl HttpMiddleware for CodexOAuthMiddleware {
    fn before_request_headers<'a>(
        &'a self,
        _exchange: Exchange<'a>,
        headers: &'a mut HeaderMap,
    ) -> WasmBoxedFuture<'a, HttpResult<()>> {
        Box::pin(async move {
            let creds = self
                .auth
                .valid_credentials()
                .await
                .map_err(|e| HttpError::permanent(anyhow!("{e:#}")))?;

            let bearer = HeaderValue::from_str(&format!("Bearer {}", creds.access_token))
                .map_err(|e| HttpError::permanent(anyhow!("invalid bearer header: {e}")))?;
            headers.insert("authorization", bearer);

            if let Some(account_id) = creds.account_id
                && let Ok(val) = HeaderValue::from_str(&account_id)
            {
                headers.insert("ChatGPT-Account-Id", val);
            }
            Ok(())
        })
    }

    fn after_response<'a>(
        &'a self,
        _exchange: Exchange<'a>,
        status: StatusCode,
        _headers: &'a HeaderMap,
    ) -> WasmBoxedFuture<'a, HttpResult<()>> {
        Box::pin(async move {
            if status == StatusCode::UNAUTHORIZED {
                warn!("received 401 from Codex backend; invalidating cached OAuth token");
                self.auth.invalidate();
            }
            Ok(())
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ProviderKind {
    Gemini,
    CodexOAuth,
    DeepSeek,
    OpenAi,
    Disabled,
    Unknown,
}

pub(crate) fn classify_provider(raw: &str) -> ProviderKind {
    let normalized = raw.trim();
    if normalized.eq_ignore_ascii_case("gemini")
        || normalized.eq_ignore_ascii_case("ai_studio")
        || normalized.eq_ignore_ascii_case("ai_studio_gemini")
    {
        ProviderKind::Gemini
    } else if normalized.eq_ignore_ascii_case("codex_oauth")
        || normalized.eq_ignore_ascii_case("chatgpt")
        || normalized.eq_ignore_ascii_case("codex")
    {
        ProviderKind::CodexOAuth
    } else if normalized.eq_ignore_ascii_case("deepseek") {
        ProviderKind::DeepSeek
    } else if normalized.eq_ignore_ascii_case("openai")
        || normalized.eq_ignore_ascii_case("openai_chat")
        || normalized.eq_ignore_ascii_case("openai_compatible")
    {
        ProviderKind::OpenAi
    } else if normalized.eq_ignore_ascii_case("disabled")
        || normalized.eq_ignore_ascii_case("none")
        || normalized.eq_ignore_ascii_case("off")
    {
        ProviderKind::Disabled
    } else {
        ProviderKind::Unknown
    }
}

pub fn normalize_codex_base_url(endpoint: &str) -> String {
    let trimmed = endpoint.trim_end_matches('/');
    trimmed
        .strip_suffix("/responses")
        .unwrap_or(trimmed)
        .to_string()
}

pub(crate) fn is_loopback_endpoint(raw: &str) -> bool {
    let Ok(url) = reqwest::Url::parse(raw.trim()) else {
        return false;
    };
    let Some(host) = url.host_str() else {
        return false;
    };
    if host.eq_ignore_ascii_case("localhost") {
        return true;
    }
    let unbracketed = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    unbracketed
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
}

#[derive(Clone)]
pub struct ModelRegistry {
    cfg: AgentConfig,
    codex_auth: CodexAuthManager,
    http: ReqwestClient,
    http_loopback: ReqwestClient,
    main_reasoning: Option<Reasoning>,
    live_sessions: LiveSessions,
}

pub(crate) fn uses_main_route(provider: &str) -> bool {
    provider.trim().eq_ignore_ascii_case("main")
}

impl ModelRegistry {
    pub fn new(cfg: AgentConfig) -> Self {
        let codex_auth = CodexAuthManager::new(
            cfg.models.worker.codex_auth_path.clone(),
            cfg.models.worker.oauth_token_url.clone(),
            cfg.models.worker.oauth_client_id.clone(),
            cfg.models.worker.allow_token_refresh,
        );
        let make_http_builder = || {
            reqwest::Client::builder()
                .pool_idle_timeout(Duration::from_secs(90))
                .tcp_keepalive(Duration::from_secs(30))
                .connect_timeout(Duration::from_secs(10))
                .redirect(reqwest::redirect::Policy::none())
        };
        let http = make_http_builder()
            .build()
            .map(ReqwestClient::from)
            .unwrap_or_default();
        let http_loopback = make_http_builder()
            .no_proxy()
            .build()
            .map(ReqwestClient::from)
            .unwrap_or_default();
        let main_reasoning = cfg
            .models
            .main
            .reasoning_effort
            .as_deref()
            .and_then(|effort| {
                let reasoning = parse_reasoning_effort(effort);
                if reasoning.is_none() {
                    warn!("unrecognized models.main.reasoning_effort, using provider default");
                }
                reasoning
            });
        Self {
            cfg,
            codex_auth,
            http,
            http_loopback,
            main_reasoning,
            live_sessions: LiveSessions::default(),
        }
    }

    pub fn codex_auth(&self) -> &CodexAuthManager {
        &self.codex_auth
    }

    pub fn build_ai_studio_gemini(
        &self,
        api_key: Option<&str>,
        base_url: &str,
        model_name: &str,
    ) -> Result<DynModel<Completion>> {
        let model = model_name.trim();
        ensure!(!model.is_empty(), "Gemini model name must not be empty");
        let config = Self::gemini_config(api_key, base_url)?;
        let http = self.model_http_for(&config.base_url);
        Ok(config.connect(http).completion(model).erase())
    }

    fn model_http_for(&self, target_base_url: &str) -> DynHttpClient {
        if is_loopback_endpoint(target_base_url) {
            DynHttpClient::new(self.http_loopback.clone())
        } else {
            DynHttpClient::new(self.http.clone())
        }
    }

    fn gemini_config(api_key: Option<&str>, base_url: &str) -> Result<GeminiConfig> {
        let resolved_key = api_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                std::env::var("GEMINI_API_KEY")
                    .or_else(|_| std::env::var("GOOGLE_API_KEY"))
                    .ok()
                    .filter(|s| !s.trim().is_empty())
            })
            .ok_or_else(|| {
                anyhow!("missing Google AI Studio API key: set GEMINI_API_KEY in environment")
            })?;

        let mut gemini_cfg = GeminiConfig::new(resolved_key);
        let trimmed_base = base_url.trim();
        if !trimmed_base.is_empty() {
            gemini_cfg = gemini_cfg.with_base_url(trimmed_base);
        } else if let Ok(env_base) = std::env::var("GEMINI_BASE_URL")
            && !env_base.trim().is_empty()
        {
            gemini_cfg = gemini_cfg.with_base_url(env_base.trim());
        }
        Ok(gemini_cfg)
    }

    pub fn build_codex_oauth(&self, model_name: &str) -> Result<DynModel<Completion>> {
        self.build_codex_oauth_with(&self.cfg.models.worker, model_name)
    }

    pub fn build_codex_oauth_with(
        &self,
        worker_cfg: &WorkerModelConfig,
        model_name: &str,
    ) -> Result<DynModel<Completion>> {
        let model = model_name.trim();
        ensure!(!model.is_empty(), "Codex model name must not be empty");
        let mut openai_cfg =
            OpenAIConfig::with_key(&chatgpt::DIALECT, "codex-oauth-managed-by-middleware");
        openai_cfg.instructions = None;
        openai_cfg.base_url = normalize_codex_base_url(&worker_cfg.codex_endpoint);

        let http = self
            .model_http_for(&openai_cfg.base_url)
            .with_middleware(CodexOAuthMiddleware::new(self.codex_auth.clone()));
        Ok(openai_cfg.connect(http).responses(model).erase())
    }

    pub fn main_model(&self) -> Result<DynModel<Completion>> {
        self.route_model(&self.cfg.models.main)
    }

    fn implicit_deepseek_fallback(&self) -> Option<&ModelRouteConfig> {
        self.cfg.models.main_fallback.as_ref().filter(|fb| {
            classify_provider(&fb.provider) == ProviderKind::DeepSeek
                && !self.cfg.models.aliases.contains_key("deepseek")
        })
    }

    pub(crate) fn foreground_aliases(&self) -> impl Iterator<Item = &str> {
        self.cfg
            .models
            .aliases
            .iter()
            .filter(|(name, route)| {
                valid_model_alias(name)
                    && classify_provider(&route.provider) != ProviderKind::Disabled
            })
            .map(|(name, _)| name.as_str())
            .chain(self.implicit_deepseek_fallback().map(|_| "deepseek"))
    }

    pub(crate) fn foreground_alias(&self, name: &str) -> Option<&ModelRouteConfig> {
        if !valid_model_alias(name) {
            return None;
        }
        self.cfg
            .models
            .aliases
            .get(name)
            .filter(|route| classify_provider(&route.provider) != ProviderKind::Disabled)
            .or_else(|| {
                (name == "deepseek")
                    .then(|| self.implicit_deepseek_fallback())
                    .flatten()
            })
    }

    pub(crate) fn foreground_route(&self, alias: Option<&str>) -> &ModelRouteConfig {
        alias
            .and_then(|name| self.foreground_alias(name))
            .unwrap_or(&self.cfg.models.main)
    }

    pub(crate) fn foreground_model(&self, alias: Option<&str>) -> Result<DynModel<Completion>> {
        self.route_model(self.foreground_route(alias))
    }

    pub(crate) fn foreground_reasoning(&self, alias: Option<&str>) -> Option<Reasoning> {
        if let Some(route) = alias.and_then(|name| self.foreground_alias(name)) {
            route
                .reasoning_effort
                .as_deref()
                .and_then(parse_reasoning_effort)
        } else {
            self.main_reasoning()
        }
    }

    pub fn build_deepseek(
        &self,
        api_key: Option<&str>,
        base_url: &str,
        model_name: &str,
    ) -> Result<DynModel<Completion>> {
        let resolved_key = api_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                std::env::var("DEEPSEEK_API_KEY")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| {
                anyhow!(
                    "missing DeepSeek API key: set DEEPSEEK_API_KEY or AUMN_MAIN_FALLBACK_API_KEY"
                )
            })?;
        let mut config = OpenAIConfig::with_key(&DEEPSEEK, resolved_key);
        let trimmed_base = base_url.trim();
        if !trimmed_base.is_empty() && trimmed_base != "https://generativelanguage.googleapis.com" {
            config = config.with_base_url(trimmed_base);
        } else if let Ok(env_base) = std::env::var("DEEPSEEK_BASE_URL")
            && !env_base.trim().is_empty()
        {
            config = config.with_base_url(env_base.trim());
        }
        let model = if model_name.trim().is_empty() {
            "deepseek-chat"
        } else {
            model_name.trim()
        };
        let http = self.model_http_for(&config.base_url);
        Ok(config.connect(http).chat(model).erase())
    }

    pub fn build_openai_chat(
        &self,
        api_key: Option<&str>,
        base_url: &str,
        model_name: &str,
    ) -> Result<DynModel<Completion>> {
        let model = model_name.trim();
        ensure!(
            !model.is_empty(),
            "OpenAI-compatible model name must not be empty"
        );
        let resolved_key = api_key
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .or_else(|| {
                std::env::var("OPENAI_API_KEY")
                    .ok()
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
            })
            .ok_or_else(|| anyhow!("missing OpenAI-compatible API key"))?;
        let mut config = OpenAIConfig::new(resolved_key);
        let trimmed_base = base_url.trim();
        if !trimmed_base.is_empty() && trimmed_base != "https://generativelanguage.googleapis.com" {
            config = config.with_base_url(trimmed_base);
        } else if let Ok(env_base) = std::env::var("OPENAI_BASE_URL")
            && !env_base.trim().is_empty()
        {
            config = config.with_base_url(env_base.trim());
        }
        let http = self.model_http_for(&config.base_url);
        Ok(config.connect(http).chat(model).erase())
    }

    pub(crate) fn effective_advisor_route(&self) -> Option<ModelRouteConfig> {
        let mut route = match &self.cfg.models.advisor {
            Some(explicit) if classify_provider(&explicit.provider) == ProviderKind::Disabled => {
                return None;
            }
            Some(explicit) => explicit.clone(),
            None => crate::config::ModelsConfig::default_advisor_route(),
        };
        if route
            .api_key
            .as_deref()
            .is_none_or(|key| key.trim().is_empty())
            && let Ok(key) = std::env::var("AUMN_ADVISOR_API_KEY")
            && !key.trim().is_empty()
        {
            route.api_key = Some(key);
        }
        Some(route)
    }

    pub fn is_advisor_available(&self) -> bool {
        let Some(route) = self.effective_advisor_route() else {
            return false;
        };
        if classify_provider(&route.provider) == ProviderKind::CodexOAuth
            && !self.codex_auth.credentials_configured()
        {
            return false;
        }
        self.route_model(&route).is_ok()
    }

    pub fn advisor_model(
        &self,
    ) -> Result<(ModelRouteConfig, DynModel<Completion>, Option<Reasoning>)> {
        let route = self
            .effective_advisor_route()
            .ok_or_else(|| anyhow!("models.advisor is disabled"))?;
        let reasoning = route.reasoning_effort.as_deref().and_then(|effort| {
            let parsed = parse_reasoning_effort(effort);
            if parsed.is_none() {
                warn!("unrecognized models.advisor.reasoning_effort, using provider default");
            }
            parsed
        });
        let model = self.route_model(&route)?;
        Ok((route, model, reasoning))
    }

    pub fn main_fallback_model(&self) -> Option<Result<DynModel<Completion>>> {
        let configured = self.cfg.models.main_fallback.as_ref()?;
        let kind = classify_provider(&configured.provider);
        if kind == ProviderKind::Disabled {
            return None;
        }
        let mut route = configured.clone();
        if route
            .api_key
            .as_deref()
            .is_none_or(|key| key.trim().is_empty())
            && let Ok(key) = std::env::var("AUMN_MAIN_FALLBACK_API_KEY")
            && !key.trim().is_empty()
        {
            route.api_key = Some(key);
        }
        Some(match kind {
            ProviderKind::CodexOAuth | ProviderKind::DeepSeek | ProviderKind::OpenAi => {
                self.route_model(&route)
            }
            ProviderKind::Gemini
                if route
                    .api_key
                    .as_deref()
                    .is_some_and(|key| !key.trim().is_empty()) =>
            {
                self.route_model(&route)
            }
            ProviderKind::Gemini => Err(anyhow!(
                "missing fallback API key: set AUMN_MAIN_FALLBACK_API_KEY"
            )),
            ProviderKind::Disabled | ProviderKind::Unknown => {
                Err(anyhow!("unknown models.main_fallback.provider"))
            }
        })
    }

    pub fn main_reasoning(&self) -> Option<Reasoning> {
        self.main_reasoning
    }

    pub(crate) fn main_fallback_generation(&self) -> Option<(f64, Option<Reasoning>)> {
        let route = self.cfg.models.main_fallback.as_ref()?;
        if classify_provider(&route.provider) == ProviderKind::Disabled {
            return None;
        }
        let reasoning = route.reasoning_effort.as_deref().and_then(|effort| {
            let reasoning = parse_reasoning_effort(effort);
            if reasoning.is_none() {
                warn!("unrecognized models.main_fallback.reasoning_effort, using provider default");
            }
            reasoning
        });
        Some((route.temperature, reasoning))
    }

    fn inherited_gemini_main_route(&self) -> (Option<&str>, &str) {
        if classify_provider(&self.cfg.models.main.provider) == ProviderKind::Gemini {
            (
                self.cfg.models.main.api_key.as_deref(),
                self.cfg.models.main.api_base_url.as_str(),
            )
        } else {
            (None, "")
        }
    }

    pub(crate) fn worker_uses_main_route(&self) -> bool {
        uses_main_route(&self.cfg.models.worker.provider)
    }

    pub fn worker_model(&self) -> Result<DynModel<Completion>> {
        if uses_main_route(&self.cfg.models.worker.provider) {
            return self.main_model();
        }
        let (gemini_key, gemini_base) = self.inherited_gemini_main_route();
        match classify_provider(&self.cfg.models.worker.provider) {
            ProviderKind::Gemini => {
                self.build_ai_studio_gemini(gemini_key, gemini_base, &self.cfg.models.worker.model)
            }
            ProviderKind::CodexOAuth => self.build_codex_oauth(&self.cfg.models.worker.model),
            ProviderKind::DeepSeek => self.build_deepseek(None, "", &self.cfg.models.worker.model),
            ProviderKind::OpenAi => self.build_openai_chat(None, "", &self.cfg.models.worker.model),
            ProviderKind::Disabled | ProviderKind::Unknown => {
                Err(anyhow!("unknown models.worker.provider"))
            }
        }
    }

    pub fn patrol_model(&self) -> Result<DynModel<Completion>> {
        if uses_main_route(&self.cfg.models.patrol.provider) {
            return self.main_model();
        }
        let (gemini_key, gemini_base) = self.inherited_gemini_main_route();
        match classify_provider(&self.cfg.models.patrol.provider) {
            ProviderKind::Gemini => {
                self.build_ai_studio_gemini(gemini_key, gemini_base, &self.cfg.models.patrol.model)
            }
            ProviderKind::CodexOAuth => self.build_codex_oauth(&self.cfg.models.patrol.model),
            ProviderKind::DeepSeek => self.build_deepseek(None, "", &self.cfg.models.patrol.model),
            ProviderKind::OpenAi => self.build_openai_chat(None, "", &self.cfg.models.patrol.model),
            ProviderKind::Disabled | ProviderKind::Unknown => {
                Err(anyhow!("unknown models.patrol.provider"))
            }
        }
    }

    pub fn research_reasoning(&self) -> Option<Reasoning> {
        self.cfg
            .models
            .research
            .reasoning_effort
            .as_deref()
            .and_then(|effort| {
                let parsed = parse_reasoning_effort(effort);
                if parsed.is_none() {
                    warn!("unrecognized models.research.reasoning_effort, using provider default");
                }
                parsed
            })
    }

    pub fn research_route_label(&self) -> String {
        let res = &self.cfg.models.research;
        if res.is_inherit() {
            if uses_main_route(&self.cfg.models.worker.provider) {
                let model = if res.model.trim().is_empty() {
                    &self.cfg.models.main.model
                } else {
                    &res.model
                };
                return format!("inherit(main: {} / {model})", self.cfg.models.main.provider);
            }
            let worker_kind = classify_provider(&self.cfg.models.worker.provider);
            let worker_ready = (worker_kind != ProviderKind::CodexOAuth
                || self.codex_auth.credentials_configured())
                && self.worker_model().is_ok();
            if worker_ready {
                let model = if res.model.trim().is_empty() {
                    self.cfg.models.worker.model.as_str()
                } else {
                    res.model.trim()
                };
                format!("inherit(worker: {} / {model})", self.cfg.models.worker.provider)
            } else {
                let model = if res.model.trim().is_empty() {
                    self.cfg.models.main.model.as_str()
                } else {
                    res.model.trim()
                };
                format!("inherit(main: {} / {model})", self.cfg.models.main.provider)
            }
        } else {
            let model = if res.model.trim().is_empty() {
                match classify_provider(&res.provider) {
                    ProviderKind::CodexOAuth => "gpt-6.2-sol",
                    ProviderKind::Gemini => "gemini-3.8-flash",
                    ProviderKind::DeepSeek => "deepseek-chat",
                    _ => "(default)",
                }
            } else {
                res.model.trim()
            };
            format!("{} / {model}", res.provider.trim())
        }
    }

    pub fn is_research_model_ready(&self) -> bool {
        let res = &self.cfg.models.research;
        if !res.is_inherit() && classify_provider(&res.provider) == ProviderKind::CodexOAuth {
            return self.codex_auth.credentials_configured() && self.research_model().is_ok();
        }
        self.research_model().is_ok()
    }

    pub fn research_model(&self) -> Result<DynModel<Completion>> {
        let res = &self.cfg.models.research;
        let (gemini_key, gemini_base) = self.inherited_gemini_main_route();
        let env_res_key = std::env::var("AUMN_RESEARCH_API_KEY")
            .ok()
            .filter(|s| !s.trim().is_empty());

        if res.is_inherit() {
            let worker_kind = classify_provider(&self.cfg.models.worker.provider);
            let custom_model = res.model.trim();
            if uses_main_route(&self.cfg.models.worker.provider)
                && !custom_model.is_empty()
            {
                let mut route = self.cfg.models.main.clone();
                route.model = custom_model.into();
                return self.route_model(&route);
            }
            if worker_kind != ProviderKind::CodexOAuth || self.codex_auth.credentials_configured() {
                let candidate = if custom_model.is_empty() {
                    self.worker_model()
                } else {
                    match worker_kind {
                        ProviderKind::Gemini => {
                            self.build_ai_studio_gemini(gemini_key, gemini_base, custom_model)
                        }
                        ProviderKind::CodexOAuth => self.build_codex_oauth(custom_model),
                        ProviderKind::DeepSeek => self.build_deepseek(None, "", custom_model),
                        ProviderKind::OpenAi => self.build_openai_chat(None, "", custom_model),
                        ProviderKind::Disabled | ProviderKind::Unknown => {
                            Err(anyhow!("unknown models.worker.provider"))
                        }
                    }
                };
                if let Ok(model) = candidate {
                    return Ok(model);
                }
            }
            if let Ok(main) = self.main_model() {
                return Ok(main);
            }
            if let Some(Ok(fb)) = self.main_fallback_model() {
                return Ok(fb);
            }
            return self.main_model();
        }

        let explicit_key = res
            .api_key
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(env_res_key.as_deref());
        let explicit_base = res.api_base_url.trim();
        match classify_provider(&res.provider) {
            ProviderKind::CodexOAuth => {
                ensure!(
                    self.codex_auth.credentials_configured(),
                    "missing Codex OAuth credentials for models.research (run `aumn-agent auth login`)"
                );
                let model = if res.model.trim().is_empty() {
                    if self.cfg.models.worker.model.trim().is_empty() {
                        "gpt-6.2-sol"
                    } else {
                        self.cfg.models.worker.model.trim()
                    }
                } else {
                    res.model.trim()
                };
                self.build_codex_oauth(model)
            }
            ProviderKind::Gemini => {
                let key = explicit_key.or(gemini_key);
                let base = if explicit_base.is_empty() {
                    gemini_base
                } else {
                    explicit_base
                };
                let model = if res.model.trim().is_empty() {
                    if classify_provider(&self.cfg.models.main.provider) == ProviderKind::Gemini
                        && !self.cfg.models.main.model.trim().is_empty()
                    {
                        self.cfg.models.main.model.trim()
                    } else {
                        "gemini-3.8-flash"
                    }
                } else {
                    res.model.trim()
                };
                self.build_ai_studio_gemini(key, base, model)
            }
            ProviderKind::DeepSeek => {
                let model = if res.model.trim().is_empty() {
                    "deepseek-chat"
                } else {
                    res.model.trim()
                };
                self.build_deepseek(explicit_key, explicit_base, model)
            }
            ProviderKind::OpenAi => {
                self.build_openai_chat(explicit_key, explicit_base, res.model.trim())
            }
            ProviderKind::Disabled => Err(anyhow!("models.research is disabled")),
            ProviderKind::Unknown => Err(anyhow!("unknown models.research.provider")),
        }
    }

    fn route_model(&self, route: &ModelRouteConfig) -> Result<DynModel<Completion>> {
        match classify_provider(&route.provider) {
            ProviderKind::CodexOAuth => {
                ensure!(
                    self.codex_auth.credentials_configured(),
                    "missing Codex OAuth credentials (run `aumn-agent auth login`)"
                );
                self.build_codex_oauth(&route.model)
            }
            ProviderKind::DeepSeek => {
                self.build_deepseek(route.api_key.as_deref(), &route.api_base_url, &route.model)
            }
            ProviderKind::OpenAi => {
                self.build_openai_chat(route.api_key.as_deref(), &route.api_base_url, &route.model)
            }
            ProviderKind::Gemini
                if route
                    .transport
                    .trim()
                    .eq_ignore_ascii_case("gemini_live_ws") =>
            {
                let model = route.model.trim();
                ensure!(!model.is_empty(), "Gemini model name must not be empty");
                let config = Self::gemini_config(route.api_key.as_deref(), &route.api_base_url)?;
                let base = config.base_url.clone();
                let rest = config.connect(self.model_http_for(&base)).completion(model);
                let transport = GeminiLiveWs::new(
                    rest.transport,
                    &base,
                    route.gemini_live_ws_url.as_deref(),
                    self.live_sessions.clone(),
                );
                Ok(Model::new(rest.wire, transport).erase())
            }
            ProviderKind::Gemini => self.build_ai_studio_gemini(
                route.api_key.as_deref(),
                &route.api_base_url,
                &route.model,
            ),
            ProviderKind::Disabled => Err(anyhow!("model route is disabled")),
            ProviderKind::Unknown => Err(anyhow!("unknown model provider")),
        }
    }
}

pub(crate) fn valid_model_alias(name: &str) -> bool {
    !name.is_empty()
        && name != "default"
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

pub(crate) const REASONING_OPTIONS: &[(&str, Reasoning)] = &[
    ("off", Reasoning::Off),
    ("minimal", Reasoning::Effort(Effort::Minimal)),
    ("low", Reasoning::Effort(Effort::Low)),
    ("medium", Reasoning::Effort(Effort::Medium)),
    ("high", Reasoning::Effort(Effort::High)),
    ("xhigh", Reasoning::Effort(Effort::XHigh)),
    ("max", Reasoning::Effort(Effort::Max)),
];

pub fn parse_reasoning_effort(value: &str) -> Option<Reasoning> {
    REASONING_OPTIONS.iter().find_map(|(name, reasoning)| {
        name.eq_ignore_ascii_case(value.trim())
            .then_some(*reasoning)
    })
}

// ---- Phase 0 Probe Tool (`cargo run -- probe-llm`) ----

#[derive(Debug, Deserialize, JsonSchema)]
struct ProbeClockArgs {
    timezone: String,
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct ProbeToolError(String);

struct ProbeClockTool;

impl Tool for ProbeClockTool {
    const NAME: &'static str = "probe_host_clock";
    type Args = ProbeClockArgs;
    type Output = serde_json::Value;
    type Error = ProbeToolError;

    fn description(&self) -> String {
        "Returns current host timestamp and probe verification nonce for the requested timezone."
            .to_string()
    }

    fn parameters(&self) -> serde_json::Value {
        args_schema::<Self::Args>()
    }

    async fn call(
        &self,
        _context: &mut ToolContext,
        args: Self::Args,
    ) -> std::result::Result<Self::Output, Self::Error> {
        let tz = jiff::tz::TimeZone::get(&args.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
        let zoned = jiff::Timestamp::now().to_zoned(tz);
        Ok(serde_json::json!({
            "timezone": args.timezone,
            "local_time": zoned.to_string(),
            "probe_nonce": "AUMN-PROBE-OK-42"
        }))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeTarget {
    All,
    Gemini,
    Codex,
}

pub async fn run_llm_probe(cfg: &AgentConfig, target: ProbeTarget) -> Result<()> {
    let registry = ModelRegistry::new(cfg.clone());

    if matches!(target, ProbeTarget::All | ProbeTarget::Gemini) {
        println!(
            "==> [Phase 0.2] Probing Google AI Studio Gemini ({} @ {})...",
            cfg.models.main.model, cfg.models.main.api_base_url
        );
        let model = registry.build_ai_studio_gemini(
            cfg.models.main.api_key.as_deref(),
            &cfg.models.main.api_base_url,
            &cfg.models.main.model,
        )?;
        let reply = execute_single_probe(model, "ai_studio_gemini").await?;
        println!("    AI Studio Gemini OK -> {reply}");
    }

    if matches!(target, ProbeTarget::All | ProbeTarget::Codex) {
        println!(
            "==> [Phase 0.3] Probing ChatGPT Pro 20x Subscription OAuth ({}, store={})...",
            cfg.models.worker.model,
            cfg.models.worker.codex_auth_path.display()
        );
        let model = registry.build_codex_oauth(&cfg.models.worker.model)?;
        let reply = execute_single_probe(model, "codex_oauth").await?;
        println!("    Codex Subscription OAuth OK -> {reply}");
    }

    Ok(())
}

pub async fn execute_single_probe(model: DynModel<Completion>, label: &str) -> Result<String> {
    let agent = AgentBuilder::new(model)
        .name(format!("probe-{label}"))
        .preamble(
            "你是 aumn-agent 通道探针。必须先调用一次 `probe_host_clock` 工具（timezone 传 Asia/Shanghai），\
             然后用一句话原样包含工具返回的 `probe_nonce` 和当前时间回答，不要说多余套话。",
        )
        .on_unsupported(OnUnsupported::Ignore)
        .default_max_turns(3)
        .tool(ProbeClockTool)
        .build();

    let resp = agent
        .prompt("请执行通道连通性与工具回调自检。")
        .max_turns(3)
        .run()
        .await
        .with_context(|| format!("probe failed on {label}"))?;

    Ok(resp.output().trim().to_string())
}

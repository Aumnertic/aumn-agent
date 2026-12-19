use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};
use toml_edit::{Array, DocumentMut, Item, Table, value};

use super::TelegramChannel;
use crate::config::{TelegramConfig, telegram_allowed_user_ids_from_env};
use crate::store::{InboundUpdateRecord, Store, now_ms};

const CODE_LIFETIME_MS: i64 = 5 * 60 * 1000;

/// Redeem a code from **local** input against the daemon's database and config.
pub fn confirm_pairing(
    store: &Store,
    cfg: &TelegramConfig,
    path: &Path,
    code: &str,
) -> Result<i64> {
    let path = config_target(path)?;
    let bot_key = bot_key(cfg, &path)?;
    let code = code.trim().to_ascii_lowercase();
    ensure!(
        code.len() == 16 && code.bytes().all(|b| b.is_ascii_hexdigit()),
        "配对码应为 16 位十六进制字符。"
    );
    store.redeem_telegram_pairing_code(
        &bot_key,
        &code_hash(&bot_key, &code),
        |user_id, fallback| append_allowed_user(&path, user_id, fallback),
    )
}

impl TelegramChannel {
    pub(super) async fn issue_pairing_code(&self, rec: &InboundUpdateRecord) -> Result<()> {
        let Some(path) = &self.config_path else {
            return Ok(());
        };
        let expires_at_ms = rec.created_at_ms + CODE_LIFETIME_MS;
        if expires_at_ms <= now_ms() {
            return Ok(());
        }
        let bot_key = bot_key(&self.cfg, &config_target(path)?)?;
        // A retry derives the same code, without keeping usable codes in SQLite.
        let mut mac = Hmac::<Sha256>::new_from_slice(token(&self.cfg)?.as_bytes())
            .expect("HMAC accepts any key length");
        mac.update(b"telegram pairing code v1");
        mac.update(bot_key.as_bytes());
        mac.update(&rec.update_id.to_be_bytes());
        mac.update(rec.user_id.as_bytes());
        let mut code = format!("{:x}", mac.finalize().into_bytes());
        code.truncate(16);
        if self.store.issue_telegram_pairing_code(
            rec,
            &bot_key,
            &code_hash(&bot_key, &code),
            expires_at_ms,
            &telegram_allowed_user_ids_from_env(),
        )? {
            let text = format!(
                "配对码 {code}，5 分钟内有效。请在本地运行 aumn-agent telegram pair 并输入此码。"
            );
            tokio::time::timeout(
                std::time::Duration::from_secs(8),
                self.send_text_parts(&rec.chat_id, &text, None, false),
            )
            .await??;
        }
        Ok(())
    }
}

fn config_target(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound && !path.is_symlink() => Ok(path),
        Err(err) => Err(err).with_context(|| format!("resolve {}", path.display())),
    }
}

fn bot_key(cfg: &TelegramConfig, config: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    hash.update(token(cfg)?);
    hash.update([0]);
    hash.update(config.as_os_str().as_encoded_bytes());
    Ok(format!("{:x}", hash.finalize()))
}

fn token(cfg: &TelegramConfig) -> Result<&str> {
    ensure!(cfg.enabled, "Telegram is disabled in this config");
    cfg.bot_token
        .as_deref()
        .filter(|t| !t.trim().is_empty())
        .context("TELEGRAM_BOT_TOKEN is not configured")
}

fn code_hash(bot_key: &str, code: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(bot_key);
    hash.update(code);
    format!("{:x}", hash.finalize())
}

fn append_allowed_user(path: &Path, user_id: i64, env_ids: Vec<i64>) -> Result<()> {
    let (original, exists) = match fs::read_to_string(path) {
        Ok(raw) => (raw, true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
        Err(err) => return Err(err).with_context(|| format!("read {}", path.display())),
    };
    let mut doc = original
        .parse::<DocumentMut>()
        .map_err(|_| anyhow::anyhow!("invalid TOML at {}", path.display()))?;
    let channels = doc
        .entry("channels")
        .or_insert_with(|| Item::Table(Table::new()));
    let telegram = channels
        .as_table_like_mut()
        .context("channels must be a TOML table")?
        .entry("telegram")
        .or_insert_with(|| Item::Table(Table::new()));
    let telegram_table = telegram
        .as_table_like_mut()
        .context("channels.telegram must be a TOML table")?;
    {
        let ids = telegram_table
            .entry("allowed_user_ids")
            .or_insert_with(|| value(Array::new()))
            .as_array_mut()
            .context("channels.telegram.allowed_user_ids must be an array")?;
        ensure!(
            ids.iter().all(|id| id.is_integer()),
            "Telegram allowlist must contain numeric user IDs"
        );
        if ids.is_empty() {
            for id in env_ids {
                ids.push(id);
            }
        }
        if !ids.iter().any(|id| id.as_integer() == Some(user_id)) {
            ids.push(user_id);
        }
    }
    let has_default_chat = match telegram_table.get("default_chat_id") {
        None => false,
        Some(item) => {
            let s = item
                .as_str()
                .context("channels.telegram.default_chat_id must be a string")?;
            !s.trim().is_empty()
        }
    };
    if !has_default_chat && user_id > 0 {
        telegram_table.insert("default_chat_id", value(user_id.to_string()));
    }
    let parent = path
        .parent()
        .context("config path must have a parent directory")?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    if exists {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;

            // cp -p copies the POSIX ownership, modes and ACL to the replacement.
            let status = std::process::Command::new("cp")
                .arg("-p")
                .arg(path)
                .arg(temp.path())
                .output()
                .context("copy config ownership and permissions")?;
            let source = fs::metadata(path)?;
            let copied = temp.as_file().metadata()?;
            ensure!(
                status.status.success()
                    && source.uid() == copied.uid()
                    && source.gid() == copied.gid()
                    && source.mode() == copied.mode(),
                "could not preserve config ownership and permissions for {}",
                path.display()
            );
            temp.as_file().set_len(0)?;
        }
        #[cfg(not(unix))]
        temp.as_file()
            .set_permissions(fs::metadata(path)?.permissions())?;
    }
    temp.write_all(doc.to_string().as_bytes())?;
    temp.as_file().sync_all()?;
    let unchanged = match fs::read_to_string(path) {
        Ok(current) => exists && current == original,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => !exists,
        Err(err) => return Err(err).with_context(|| format!("recheck {}", path.display())),
    };
    ensure!(unchanged, "配对期间配置文件发生更改，请重新输入配对码。");
    temp.persist(path)
        .with_context(|| format!("write Telegram allowlist to {}", path.display()))?;
    #[cfg(unix)]
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pairing_populates_default_chat_id_when_missing_or_blank_and_preserves_existing() -> Result<()>
    {
        let tmp = tempfile::tempdir()?;
        let cfg_path = tmp.path().join("agent.toml");

        // 1) Missing default_chat_id: first pairing writes default_chat_id = "10001".
        append_allowed_user(&cfg_path, 10001, Vec::new())?;
        let parsed = crate::config::AgentConfig::load(Some(&cfg_path))?;
        assert_eq!(parsed.channels.telegram.allowed_user_ids, vec![10001]);
        assert_eq!(parsed.channels.telegram.default_chat_id, "10001");

        // 2) Second pairing keeps default_chat_id = "10001" while appending 20002.
        append_allowed_user(&cfg_path, 20002, Vec::new())?;
        let parsed = crate::config::AgentConfig::load(Some(&cfg_path))?;
        assert_eq!(
            parsed.channels.telegram.allowed_user_ids,
            vec![10001, 20002]
        );
        assert_eq!(parsed.channels.telegram.default_chat_id, "10001");

        // 3) Blank default_chat_id = "   " is replaced by the paired user_id.
        let blank_path = tmp.path().join("blank.toml");
        fs::write(
            &blank_path,
            "[channels.telegram]\nallowed_user_ids = []\ndefault_chat_id = \"   \"\n",
        )?;
        append_allowed_user(&blank_path, 30003, Vec::new())?;
        let parsed = crate::config::AgentConfig::load(Some(&blank_path))?;
        assert_eq!(parsed.channels.telegram.allowed_user_ids, vec![30003]);
        assert_eq!(parsed.channels.telegram.default_chat_id, "30003");
        Ok(())
    }

    #[test]
    fn resolve_default_chat_is_deterministic_regardless_of_recent_inbound_messages() -> Result<()> {
        let store = Store::open_in_memory()?;
        store.enqueue_inbound_update(&InboundUpdateRecord {
            channel: "telegram".into(),
            update_id: 99,
            kind: "message".into(),
            chat_id: "999999".into(),
            user_id: "999999".into(),
            callback_id: None,
            payload_text: "hello from second user".into(),
            status: "done".into(),
            created_at_ms: now_ms(),
            updated_at_ms: now_ms(),
        })?;
        let cfg = TelegramConfig {
            enabled: true,
            bot_token: Some("tok".into()),
            allowed_user_ids: vec![-100, 111111, 999999],
            default_chat_id: String::new(),
            ..TelegramConfig::default()
        };
        let tg = TelegramChannel::new(cfg, store);
        use crate::channels::Channel;
        assert_eq!(tg.default_chat_id().as_deref(), Some("111111"));
        Ok(())
    }
}

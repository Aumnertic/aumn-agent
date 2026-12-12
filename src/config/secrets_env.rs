use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};

pub const MASKED_SECRET: &str = "********";

pub const CANONICAL_SECRET_KEYS: &[(&str, &str)] = &[
    ("GEMINI_API_KEY", "Google AI Studio / Gemini API 密钥"),
    ("DEEPSEEK_API_KEY", "DeepSeek API 密钥（也可自动启用备用模型）"),
    ("OPENAI_API_KEY", "OpenAI / 兼容接口 API 密钥"),
    ("TELEGRAM_BOT_TOKEN", "Telegram Bot 凭据 Token"),
    ("AUMN_HUB_TOKEN", "aumn-hub 收件箱访问 Token"),
    ("AUMN_CAL_AGENT_TOKEN", "aumn-cal 日历与待办 Agent Token"),
    ("TAVILY_API_KEY", "Tavily 联网检索 API 密钥"),
    ("AUMN_MAIN_FALLBACK_API_KEY", "主模型备用路由专用 API 密钥"),
    ("AUMN_ADVISOR_API_KEY", "顾问模型 (ask_advisor) 专用 API 密钥"),
    ("AUMN_RESEARCH_API_KEY", "主动研究 Agent (models.research) 专用 API 密钥"),
    (
        "CHATGPT_ACCESS_TOKEN",
        "ChatGPT / Codex 订阅 Access Token（可选覆盖）",
    ),
    ("CHATGPT_ACCOUNT_ID", "ChatGPT 账号 ID（配合 Access Token）"),
    ("ONEBOT_ACCESS_TOKEN", "OneBot v11 通道 Access Token"),
];

pub fn canonical_secret_description(key: &str) -> Option<&'static str> {
    CANONICAL_SECRET_KEYS
        .iter()
        .find_map(|(k, desc)| (*k == key).then_some(*desc))
}

pub fn is_canonical_secret_key(key: &str) -> bool {
    canonical_secret_description(key).is_some()
}

pub fn is_secret_env_key(key: &str) -> bool {
    if is_canonical_secret_key(key) {
        return true;
    }
    let upper = key.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "GOOGLE_API_KEY"
            | "AUMN_CAL_TOKEN"
            | "CODEX_ACCESS_TOKEN"
            | "AUMN_ONEBOT_TOKEN"
            | "PASS"
            | "PGPASS"
    ) || upper.contains("KEY")
        || upper.contains("TOKEN")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.contains("PASSWD")
        || upper.ends_with("_PASS")
        || upper.ends_with("-PASS")
        || upper.contains("CREDENTIAL")
        || upper.contains("AUTH")
        || upper.contains("COOKIE")
        || upper.contains("BEARER")
        || upper.contains("PRIVATE")
        || upper.contains("SIGNATURE")
}

pub fn mask_secret_value(raw: &str, reveal: bool) -> String {
    if reveal || raw.is_empty() {
        raw.to_string()
    } else {
        MASKED_SECRET.to_string()
    }
}

pub fn validate_env_key_name(key: &str) -> Result<()> {
    ensure!(!key.is_empty(), "环境变量名不能为空");
    ensure!(
        !key.contains('\0') && !key.contains('\r') && !key.contains('\n'),
        "环境变量名包含非法控制字符"
    );
    ensure!(key != "export", "环境变量名不能为保留字 `export`");
    let mut bytes = key.bytes();
    let first = bytes.next().unwrap();
    ensure!(
        first.is_ascii_alphabetic() || first == b'_',
        "无效的环境变量名 `{key}`（必须以 ASCII 字母或下划线开头，且仅包含字母、数字和下划线）"
    );
    ensure!(
        bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_'),
        "无效的环境变量名 `{key}`（仅允许 ASCII 字母、数字和下划线）"
    );
    Ok(())
}

pub fn validate_env_value(value: &str) -> Result<()> {
    ensure!(
        !value.contains('\0') && !value.contains('\r') && !value.contains('\n'),
        "密钥或环境变量值不能包含 NUL 或换行控制字符"
    );
    Ok(())
}

/// Format a value so `dotenvy::from_read_iter` round-trips it byte-for-byte without
/// triggering `$VAR` expansion, `#` inline comment truncation, or whitespace stripping.
pub fn format_dotenv_value(value: &str) -> String {
    let is_simple = !value.is_empty()
        && value.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'@')
        });
    if is_simple {
        return value.to_string();
    }
    let mut out = String::with_capacity(value.len() + 8);
    out.push('"');
    for ch in value.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '$' => out.push_str("\\$"),
            other => out.push(other),
        }
    }
    out.push('"');
    out
}

#[derive(Debug, Clone)]
enum EnvLine {
    /// Blank line or `# ...` comment line preserved verbatim.
    Raw(String),
    /// Key-value assignment line.
    Entry {
        key: String,
        value: String,
        /// Original raw line preserved verbatim until modified.
        raw_line: Option<String>,
        /// Optional trailing inline comment (e.g. ` # note`) preserved across edits.
        inline_comment: Option<String>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct SecretsEnvDoc {
    lines: Vec<EnvLine>,
    disk_raw_text: Option<String>,
    existed_on_disk: bool,
    dirty: bool,
}

impl SecretsEnvDoc {
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(raw) => {
                let mut doc = Self::parse(&raw)
                    .map_err(|_| anyhow!("无法解析密钥文件 {}（请检查 dotenv 语法）", path.display()))?;
                doc.disk_raw_text = Some(raw);
                doc.existed_on_disk = true;
                Ok(doc)
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("读取 {} 失败", path.display())),
        }
    }

    pub fn parse(raw: &str) -> Result<Self> {
        ensure!(!raw.contains('\0'), "secrets.env 包含非法 NUL 字节");
        let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
        let parsed_pairs = dotenvy::from_read_iter(stripped.as_bytes())
            .collect::<std::result::Result<Vec<(String, String)>, _>>()
            .map_err(|_| anyhow!("dotenv 格式无效"))?;

        let mut pair_iter = parsed_pairs.into_iter();
        let mut lines = Vec::new();
        for raw_line in stripped.split('\n') {
            let clean_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let trimmed = clean_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                lines.push(EnvLine::Raw(clean_line.to_string()));
                continue;
            }
            let (key, value) = pair_iter
                .next()
                .ok_or_else(|| anyhow!("dotenv 行解析数量不匹配"))?;
            let inline_comment = extract_unquoted_inline_comment(clean_line);
            lines.push(EnvLine::Entry {
                key,
                value,
                raw_line: Some(clean_line.to_string()),
                inline_comment,
            });
        }
        // Remove trailing phantom empty line produced by trailing '\n' in split('\n')
        if stripped.ends_with('\n')
            && matches!(lines.last(), Some(EnvLine::Raw(s)) if s.is_empty())
        {
            lines.pop();
        }
        ensure!(pair_iter.next().is_none(), "dotenv 多行条目不受支持");

        Ok(Self {
            lines,
            disk_raw_text: None,
            existed_on_disk: false,
            dirty: false,
        })
    }

    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    pub fn existed_on_disk(&self) -> bool {
        self.existed_on_disk
    }

    pub fn verify_unchanged_on_disk(&self, path: &Path) -> Result<()> {
        match fs::read_to_string(path) {
            Ok(current) => match &self.disk_raw_text {
                Some(orig) if *orig == current => Ok(()),
                _ => bail!(
                    "磁盘上的密钥文件 {} 在编辑期间已被其他进程修改，请退出后重新打开以避免覆盖外部变更",
                    path.display()
                ),
            },
            Err(err) if err.kind() == ErrorKind::NotFound => {
                if self.existed_on_disk {
                    bail!(
                        "磁盘上的密钥文件 {} 在编辑期间已被外部移除，请重新打开后再试",
                        path.display()
                    );
                }
                Ok(())
            }
            Err(err) => Err(err).with_context(|| format!("检查 {} 状态失败", path.display())),
        }
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        // Match runtime `load_profile_environment()`: first non-empty entry wins (falling back to
        // first entry if all occurrences are empty).
        let mut first_any = None;
        for line in &self.lines {
            if let EnvLine::Entry { key: k, value, .. } = line
                && k == key
            {
                if !value.is_empty() {
                    return Some(value.as_str());
                }
                if first_any.is_none() {
                    first_any = Some(value.as_str());
                }
            }
        }
        first_any
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn entries(&self) -> Vec<(&str, &str)> {
        let mut seen = BTreeMap::<&str, usize>::new();
        let mut ordered: Vec<(&str, &str)> = Vec::new();
        for line in &self.lines {
            if let EnvLine::Entry { key, value, .. } = line {
                if let Some(&idx) = seen.get(key.as_str()) {
                    if ordered[idx].1.is_empty() && !value.is_empty() {
                        ordered[idx] = (key.as_str(), value.as_str());
                    }
                } else {
                    seen.insert(key.as_str(), ordered.len());
                    ordered.push((key.as_str(), value.as_str()));
                }
            }
        }
        ordered
    }

    pub fn to_map(&self) -> BTreeMap<String, String> {
        let mut map = BTreeMap::new();
        for (k, v) in self.entries() {
            map.insert(k.to_string(), v.to_string());
        }
        map
    }

    pub fn set(&mut self, key: &str, value: &str) -> Result<()> {
        validate_env_key_name(key)?;
        validate_env_value(value)?;

        let mut updated_first = false;
        let mut to_remove = Vec::new();
        for (idx, line) in self.lines.iter_mut().enumerate() {
            if let EnvLine::Entry {
                key: existing_key,
                value: existing_val,
                raw_line,
                ..
            } = line
                && existing_key == key
            {
                if !updated_first {
                    if existing_val != value {
                        *existing_val = value.to_string();
                        *raw_line = None;
                        self.dirty = true;
                    }
                    updated_first = true;
                } else {
                    to_remove.push(idx);
                    self.dirty = true;
                }
            }
        }
        for idx in to_remove.into_iter().rev() {
            self.lines.remove(idx);
        }
        if !updated_first {
            self.lines.push(EnvLine::Entry {
                key: key.to_string(),
                value: value.to_string(),
                raw_line: None,
                inline_comment: None,
            });
            self.dirty = true;
        }
        Ok(())
    }

    pub fn unset(&mut self, key: &str) -> bool {
        let before = self.lines.len();
        self.lines.retain(|line| {
            !matches!(line, EnvLine::Entry { key: existing_key, .. } if existing_key == key)
        });
        let removed = self.lines.len() != before;
        if removed {
            self.dirty = true;
        }
        removed
    }

    pub fn render_unverified(&self) -> String {
        if self.lines.is_empty() {
            return String::new();
        }
        let mut out = String::new();
        for line in &self.lines {
            match line {
                EnvLine::Raw(raw) => {
                    out.push_str(raw);
                    out.push('\n');
                }
                EnvLine::Entry {
                    key,
                    value,
                    raw_line: Some(raw),
                    ..
                } => {
                    let _ = (key, value);
                    out.push_str(raw);
                    out.push('\n');
                }
                EnvLine::Entry {
                    key,
                    value,
                    raw_line: None,
                    inline_comment,
                } => {
                    out.push_str(key);
                    out.push('=');
                    out.push_str(&format_dotenv_value(value));
                    if let Some(comment) = inline_comment {
                        out.push_str(comment);
                    }
                    out.push('\n');
                }
            }
        }
        out
    }

    /// Serialize and verify that `dotenvy::from_read_iter` round-trips every key/value byte-for-byte.
    pub fn to_verified_string(&self) -> Result<String> {
        let rendered = self.render_unverified();
        ensure!(!rendered.contains('\0'), "secrets.env 包含非法 NUL 字节");
        let round_tripped = dotenvy::from_read_iter(rendered.as_bytes())
            .collect::<std::result::Result<Vec<(String, String)>, _>>()
            .map_err(|_| anyhow!("生成的 secrets.env 未能通过 dotenvy 语法校验"))?;

        let expected: Vec<(String, String)> = self
            .lines
            .iter()
            .filter_map(|line| match line {
                EnvLine::Entry { key, value, .. } => Some((key.clone(), value.clone())),
                EnvLine::Raw(_) => None,
            })
            .collect();

        if round_tripped.len() != expected.len() {
            bail!("secrets.env 往返校验失败：条目数量不一致");
        }
        for ((rk, rv), (ek, ev)) in round_tripped.iter().zip(expected.iter()) {
            if rk != ek || rv.as_bytes() != ev.as_bytes() {
                bail!("密钥 `{ek}` 的 dotenvy 往返编码校验失败");
            }
        }
        Ok(rendered)
    }

    pub fn save_atomic_0600(&mut self, path: &Path) -> Result<()> {
        let rendered = self.to_verified_string()?;
        atomic_write_0600(path, rendered.as_bytes())?;
        self.disk_raw_text = Some(rendered);
        self.existed_on_disk = true;
        self.dirty = false;
        Ok(())
    }
}

pub fn atomic_write_0600(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            !meta.file_type().is_symlink(),
            "拒绝写入符号链接文件 {}",
            path.display()
        );
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.exists() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)
            .with_context(|| format!("创建目录 {} 失败", parent.display()))?;
    }
    let mut tmp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("在 {} 下创建临时文件失败", parent.display()))?;
    tmp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))
        .with_context(|| format!("设置 {} 权限 0600 失败", path.display()))?;
    tmp.write_all(bytes)
        .with_context(|| format!("写入临时文件 {} 失败", path.display()))?;
    tmp.as_file()
        .sync_all()
        .with_context(|| format!("同步临时文件 {} 失败", path.display()))?;
    tmp.persist(path)
        .map_err(|e| e.error)
        .with_context(|| format!("原子替换 {} 失败", path.display()))?;
    if let Ok(dir_file) = fs::File::open(parent) {
        let _ = dir_file.sync_all();
    }
    Ok(())
}

/// Extract trailing unquoted ` # comment` from a raw `.env` assignment line so inline comments
/// survive value updates.
fn extract_unquoted_inline_comment(line: &str) -> Option<String> {
    let eq_pos = line.find('=')?;
    let after_eq = &line[eq_pos + 1..];
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut prev_ws_start: Option<usize> = None;
    let mut just_closed_quote = false;

    for (rel_idx, ch) in after_eq.char_indices() {
        if escaped {
            escaped = false;
            prev_ws_start = None;
            just_closed_quote = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
                just_closed_quote = true;
            }
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
                just_closed_quote = true;
            }
            continue;
        }
        match ch {
            '\\' => {
                escaped = true;
                prev_ws_start = None;
                just_closed_quote = false;
            }
            '\'' => {
                in_single = true;
                prev_ws_start = None;
                just_closed_quote = false;
            }
            '"' => {
                in_double = true;
                prev_ws_start = None;
                just_closed_quote = false;
            }
            ' ' | '\t' => {
                if prev_ws_start.is_none() {
                    prev_ws_start = Some(rel_idx);
                }
                just_closed_quote = false;
            }
            '#' => {
                if let Some(ws_start) = prev_ws_start {
                    return Some(after_eq[ws_start..].to_string());
                }
                if rel_idx == 0 || just_closed_quote {
                    return Some(format!(" {}", &after_eq[rel_idx..]));
                }
                prev_ws_start = None;
                just_closed_quote = false;
            }
            _ => {
                prev_ws_start = None;
                just_closed_quote = false;
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_comments_order_and_round_trips_tricky_values() -> Result<()> {
        let initial = "\
# Header comment
GEMINI_API_KEY=old-gemini # inline note

# Middle comment
CHATGPT_ACCESS_TOKEN='test$only'
CUSTOM_KEY=keep_me
";
        let mut doc = SecretsEnvDoc::parse(initial)?;
        assert_eq!(doc.get("GEMINI_API_KEY"), Some("old-gemini"));
        assert_eq!(doc.get("CHATGPT_ACCESS_TOKEN"), Some("test$only"));

        let tricky = r#"pa$$w0rd!#123 'quoted' "double" \slash"#;
        doc.set("GEMINI_API_KEY", tricky)?;
        doc.set("NEW_SECRET", "  leading and $HOME #trailing  ")?;

        let rendered = doc.to_verified_string()?;
        assert!(rendered.contains("# Header comment\n"));
        assert!(rendered.contains("# inline note\n"));
        assert!(rendered.contains("# Middle comment\n"));
        // Untouched entry preserved verbatim with single quotes
        assert!(rendered.contains("CHATGPT_ACCESS_TOKEN='test$only'\n"));

        let reparsed = SecretsEnvDoc::parse(&rendered)?;
        assert_eq!(reparsed.get("GEMINI_API_KEY"), Some(tricky));
        assert_eq!(reparsed.get("CHATGPT_ACCESS_TOKEN"), Some("test$only"));
        assert_eq!(reparsed.get("CUSTOM_KEY"), Some("keep_me"));
        assert_eq!(
            reparsed.get("NEW_SECRET"),
            Some("  leading and $HOME #trailing  ")
        );
        let keys: Vec<&str> = reparsed.entries().into_iter().map(|(k, _)| k).collect();
        assert_eq!(
            keys,
            vec![
                "GEMINI_API_KEY",
                "CHATGPT_ACCESS_TOKEN",
                "CUSTOM_KEY",
                "NEW_SECRET"
            ]
        );
        Ok(())
    }

    #[test]
    fn rejects_invalid_keys_and_control_chars() {
        let mut doc = SecretsEnvDoc::default();
        assert!(doc.set("", "val").is_err());
        assert!(doc.set("123_BAD", "val").is_err());
        assert!(doc.set("BAD-KEY", "val").is_err());
        assert!(doc.set("export", "val").is_err());
        assert!(doc.set("GOOD_KEY", "bad\nline").is_err());
        assert!(doc.set("GOOD_KEY", "bad\rline").is_err());
        assert!(doc.set("GOOD_KEY", "bad\0nul").is_err());
    }
}

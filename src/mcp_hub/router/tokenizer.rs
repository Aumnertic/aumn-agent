//! Domain-Aware Identifier, Multilingual CJK, and `tool_search` Query Analyzer.
//! Splits `snake_case`, `camelCase`, `PascalCase`, `HTTPSClient`, `kebab-case`,
//! and CJK ideograph bigrams, applies technical-acronym-preserving stemming,
//! expands developer/agent synonyms, and parses `+mandatory`, `-exclude`,
//! `server:id`, and `select:a,b` query directives.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Structural field zone from which an indexed token originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FieldZone {
    NameAlias,
    ServerNamespace,
    Tag,
    ParameterName,
    Description,
}

impl FieldZone {
    pub const fn default_weight(self) -> f64 {
        match self {
            Self::NameAlias => 4.5,
            Self::Tag => 2.8,
            Self::ServerNamespace => 2.2,
            Self::ParameterName => 2.0,
            Self::Description => 1.0,
        }
    }
}

/// Parsed representation of a Claude-Code-style `tool_search` query string.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedToolQuery {
    pub raw_query: String,
    /// Direct activation directive `select:tool_a,tool_b`.
    pub direct_select_aliases: Vec<String>,
    /// Optional server filter `server:github`.
    pub server_filters: BTreeSet<String>,
    /// Terms prefixed with `+` that MUST appear in matching documents.
    pub mandatory_terms: Vec<String>,
    /// Terms prefixed with `-` that MUST NOT appear in matching documents.
    pub excluded_terms: BTreeSet<String>,
    /// Primary stemmed query terms.
    pub primary_terms: Vec<String>,
    /// Synonym-expanded query terms (weighted lower than primary terms).
    pub expanded_synonyms: Vec<String>,
    /// Read-only filter (`mode:readonly` or `readonly:true`).
    pub require_read_only: bool,
}

impl ParsedToolQuery {
    pub fn is_direct_select_only(&self) -> bool {
        !self.direct_select_aliases.is_empty()
            && self.primary_terms.is_empty()
            && self.mandatory_terms.is_empty()
    }
}

const ENGLISH_STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "has", "in", "into", "is",
    "it", "its", "of", "on", "or", "that", "the", "their", "this", "to", "use", "used", "using",
    "via", "with", "tool", "tools", "mcp",
];

const PROTECTED_SHORT_TOKENS: &[&str] = &[
    "ai", "ci", "cd", "cp", "db", "fs", "gh", "go", "id", "io", "ip", "js", "kv", "ls", "ml",
    "mv", "os", "pr", "py", "qa", "rm", "rs", "sh", "ts", "ui", "ux", "vm",
];

/// Splits mixed-convention developer identifiers (`listPullRequests`,
/// `parse_HTTPResponse_v2`, `mcp__github__get-issue`, `中文检索`) into lowercase
/// atomic subwords and CJK character unigrams + bigrams.
pub fn split_identifier_and_text(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut ascii_word = String::new();
    let mut cjk_run: Vec<char> = Vec::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if !buf.is_empty() {
            out.extend(split_camel_and_acronym(buf));
            buf.clear();
        }
    };
    let flush_cjk = |run: &mut Vec<char>, out: &mut Vec<String>| {
        if run.is_empty() {
            return;
        }
        for &ch in run.iter() {
            out.push(ch.to_string());
        }
        for window in run.windows(2) {
            let mut bigram = String::with_capacity(8);
            bigram.push(window[0]);
            bigram.push(window[1]);
            out.push(bigram);
        }
        run.clear();
    };

    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut tokens);
            ascii_word.push(ch);
        } else if is_cjk_ideograph(ch) {
            flush_ascii(&mut ascii_word, &mut tokens);
            cjk_run.push(ch);
        } else if ch.is_alphanumeric() {
            flush_cjk(&mut cjk_run, &mut tokens);
            ascii_word.extend(ch.to_lowercase());
        } else {
            flush_ascii(&mut ascii_word, &mut tokens);
            flush_cjk(&mut cjk_run, &mut tokens);
        }
    }
    flush_ascii(&mut ascii_word, &mut tokens);
    flush_cjk(&mut cjk_run, &mut tokens);
    tokens
}

fn split_camel_and_acronym(word: &str) -> Vec<String> {
    let chars: Vec<char> = word.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut start = 0usize;

    for i in 1..chars.len() {
        let prev = chars[i - 1];
        let curr = chars[i];
        let next_is_lower = chars.get(i + 1).is_some_and(|c| c.is_ascii_lowercase());

        let lower_to_upper = prev.is_ascii_lowercase() && curr.is_ascii_uppercase();
        let acronym_to_word =
            prev.is_ascii_uppercase() && curr.is_ascii_uppercase() && next_is_lower;
        let alpha_to_digit =
            (prev.is_ascii_alphabetic() && curr.is_ascii_digit()) && i.saturating_sub(start) >= 3;

        if lower_to_upper || acronym_to_word || alpha_to_digit {
            let sub: String = chars[start..i].iter().collect();
            parts.push(sub.to_ascii_lowercase());
            start = i;
        }
    }
    let tail: String = chars[start..].iter().collect();
    parts.push(tail.to_ascii_lowercase());
    parts
}

fn is_cjk_ideograph(ch: char) -> bool {
    let u = u32::from(ch);
    (0x4E00..=0x9FFF).contains(&u)
        || (0x3400..=0x4DBF).contains(&u)
        || (0x3040..=0x30FF).contains(&u)
        || (0xAC00..=0xD7AF).contains(&u)
}

/// Lightweight deterministic English suffix stemmer tailored to software & tool
/// schemas while leaving short technical acronyms intact.
pub fn stem_token(raw: &str) -> String {
    let lower = raw.trim().to_lowercase();
    if lower.len() <= 3 || !lower.is_ascii() {
        return lower;
    }
    if lower.bytes().any(|b| b.is_ascii_digit()) {
        return lower;
    }

    if let Some(prefix) = lower.strip_suffix("ies")
        && prefix.len() >= 2
    {
        return format!("{prefix}y");
    }
    if let Some(prefix) = lower.strip_suffix("ing")
        && prefix.len() >= 3
    {
        let trimmed = collapse_double_consonant(prefix);
        return trimmed.to_owned();
    }
    if let Some(prefix) = lower.strip_suffix("ments")
        && prefix.len() >= 3
    {
        return prefix.to_owned();
    }
    if let Some(prefix) = lower.strip_suffix("ment")
        && prefix.len() >= 3
    {
        return prefix.to_owned();
    }
    if let Some(prefix) = lower.strip_suffix("tions")
        && prefix.len() >= 3
    {
        return format!("{prefix}te");
    }
    if let Some(prefix) = lower.strip_suffix("tion")
        && prefix.len() >= 3
    {
        return format!("{prefix}te");
    }
    if let Some(prefix) = lower.strip_suffix("ed")
        && prefix.len() >= 3
    {
        return collapse_double_consonant(prefix).to_owned();
    }
    if let Some(prefix) = lower.strip_suffix("es")
        && prefix.len() >= 3
        && (prefix.ends_with("sh")
            || prefix.ends_with("ch")
            || prefix.ends_with('x')
            || prefix.ends_with('s')
            || prefix.ends_with('z'))
    {
        return prefix.to_owned();
    }
    if matches!(lower.as_str(), "kubernetes" | "postgres" | "series" | "status") {
        return lower;
    }
    if let Some(prefix) = lower.strip_suffix('s')
        && prefix.len() >= 3
        && !prefix.ends_with('s')
        && !prefix.ends_with("us")
        && !prefix.ends_with("is")
    {
        return prefix.to_owned();
    }
    lower
}

fn collapse_double_consonant(s: &str) -> &str {
    let bytes = s.as_bytes();
    if bytes.len() >= 3 {
        let last = bytes[bytes.len() - 1];
        let prev = bytes[bytes.len() - 2];
        if last == prev && !matches!(last, b'a' | b'e' | b'i' | b'o' | b'u' | b'l' | b's' | b'z') {
            return &s[..s.len() - 1];
        }
    }
    s
}

pub fn is_stopword(token: &str) -> bool {
    if token.is_empty() {
        return true;
    }
    if token.is_ascii()
        && token.len() < 2
        && !token.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if token.len() == 2
        && token.is_ascii()
        && !PROTECTED_SHORT_TOKENS.contains(&token)
        && !token.bytes().any(|b| b.is_ascii_digit())
    {
        return ENGLISH_STOPWORDS.binary_search(&token).is_ok();
    }
    ENGLISH_STOPWORDS.contains(&token)
}

/// Generates padded character 3-grams (`$ab`, `abc`, `bc$`) for typo-tolerant
/// fuzzy identifier matching.
pub fn char_trigrams(text: &str) -> BTreeSet<String> {
    let clean: String = text
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    if clean.is_empty() {
        return BTreeSet::new();
    }
    let padded = format!("${clean}$");
    let chars: Vec<char> = padded.chars().collect();
    let mut set = BTreeSet::new();
    if chars.len() < 3 {
        set.insert(padded);
        return set;
    }
    for win in chars.windows(3) {
        let mut gram = String::with_capacity(6);
        for &c in win {
            gram.push(c);
        }
        set.insert(gram);
    }
    set
}

/// Domain thesaurus mapping equivalent developer/productivity concepts so a
/// query like `"k8s pr mail"` matches `"kubernetes"`, `"pull_request"`, `"inbox"`.
#[derive(Debug, Clone)]
pub struct ToolQueryAnalyzer {
    synonyms: BTreeMap<String, Vec<String>>,
}

impl Default for ToolQueryAnalyzer {
    fn default() -> Self {
        let mut analyzer = Self {
            synonyms: BTreeMap::new(),
        };
        analyzer.install_default_thesaurus();
        analyzer
    }
}

impl ToolQueryAnalyzer {
    pub fn add_equivalence_group(&mut self, words: &[&str]) {
        let stemmed: Vec<String> = words
            .iter()
            .flat_map(|w| split_identifier_and_text(w))
            .map(|t| stem_token(&t))
            .filter(|t| !t.is_empty())
            .collect();
        for src in &stemmed {
            let entry = self.synonyms.entry(src.clone()).or_default();
            for dst in &stemmed {
                if dst != src && !entry.contains(dst) {
                    entry.push(dst.clone());
                }
            }
        }
    }

    pub fn synonyms_for(&self, stemmed_term: &str) -> &[String] {
        self.synonyms
            .get(stemmed_term)
            .map_or(&[], Vec::as_slice)
    }

    /// Tokenizes and stems arbitrary text for indexing inside a specific zone.
    pub fn analyze_for_index(&self, text: &str, keep_stopwords: bool) -> Vec<String> {
        split_identifier_and_text(text)
            .into_iter()
            .filter(|raw| keep_stopwords || !is_stopword(raw))
            .map(|raw| stem_token(&raw))
            .filter(|stemmed| !stemmed.is_empty())
            .collect()
    }

    /// Parses a `tool_search` query string supporting:
    /// - `select:tool_a,tool_b`
    /// - `server:github`
    /// - `mode:readonly` / `readonly:true`
    /// - `+mandatory_keyword`
    /// - `-excluded_keyword`
    /// - free-form natural language & CJK terms with synonym expansion
    pub fn parse_query(&self, raw_query: &str) -> ParsedToolQuery {
        let trimmed = raw_query.trim();
        let mut out = ParsedToolQuery {
            raw_query: trimmed.to_owned(),
            ..ParsedToolQuery::default()
        };
        if trimmed.is_empty() {
            return out;
        }

        if let Some(rest) = trimmed.strip_prefix("select:") {
            for item in rest.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                out.direct_select_aliases.push(item.to_owned());
            }
            return out;
        }

        let mut primary_seen = BTreeSet::new();
        for chunk in trimmed.split_whitespace() {
            if let Some(sel) = chunk.strip_prefix("select:") {
                for item in sel.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    out.direct_select_aliases.push(item.to_owned());
                }
                continue;
            }
            if let Some(srv) = chunk.strip_prefix("server:") {
                if !srv.is_empty() {
                    out.server_filters.insert(srv.to_lowercase());
                }
                continue;
            }
            if chunk == "mode:readonly" || chunk == "readonly:true" {
                out.require_read_only = true;
                continue;
            }
            if let Some(req_raw) = chunk.strip_prefix('+') {
                for sub in self.analyze_for_index(req_raw, true) {
                    if !out.mandatory_terms.contains(&sub) {
                        out.mandatory_terms.push(sub.clone());
                    }
                    if primary_seen.insert(sub.clone()) {
                        out.primary_terms.push(sub);
                    }
                }
                continue;
            }
            if let Some(exc_raw) = chunk.strip_prefix('-') {
                for sub in self.analyze_for_index(exc_raw, true) {
                    out.excluded_terms.insert(sub);
                }
                continue;
            }

            for sub in self.analyze_for_index(chunk, false) {
                if primary_seen.insert(sub.clone()) {
                    out.primary_terms.push(sub);
                }
            }
        }

        let mut syn_seen = BTreeSet::new();
        for term in &out.primary_terms {
            if let Some(syns) = self.synonyms.get(term) {
                for s in syns {
                    if !primary_seen.contains(s)
                        && !out.excluded_terms.contains(s)
                        && syn_seen.insert(s.clone())
                    {
                        out.expanded_synonyms.push(s.clone());
                    }
                }
            }
        }
        out
    }

    fn install_default_thesaurus(&mut self) {
        let groups: &[&[&str]] = &[
            &["pr", "pull", "merge"],
            &["repo", "repository", "git"],
            &["mail", "email", "inbox", "smtp"],
            &["cal", "calendar", "schedule", "event", "meeting"],
            &["db", "database", "sql", "postgres", "sqlite", "query"],
            &["k8s", "kubernetes", "pod", "cluster", "kubectl"],
            &["issue", "ticket", "bug", "workitem"],
            &["fs", "file", "filesystem", "directory", "folder"],
            &["doc", "document", "markdown", "note", "wiki"],
            &["deploy", "release", "rollout", "publish"],
            &["auth", "authentication", "credential", "token", "secret"],
            &["msg", "message", "chat", "slack", "telegram"],
            &["exec", "execute", "run", "shell", "command"],
            &["search", "find", "lookup", "discover"],
        ];
        for grp in groups {
            self.add_equivalence_group(grp);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_mixed_identifiers_cjk_and_parses_claude_code_directives() {
        let parts = split_identifier_and_text("mcp__github__listPullRequestsV2_日程管理");
        assert!(parts.contains(&"github".to_owned()));
        assert!(parts.contains(&"pull".to_owned()));
        assert!(parts.contains(&"requests".to_owned()));
        assert!(parts.contains(&"日程".to_owned()));

        let analyzer = ToolQueryAnalyzer::default();
        let q = analyzer.parse_query("+k8s -delete server:prod deploy pods");
        assert!(q.server_filters.contains("prod"));
        assert!(q.mandatory_terms.contains(&"k8s".to_owned()));
        assert!(q.excluded_terms.contains(&stem_token("delete")));
        assert!(q.expanded_synonyms.contains(&"kubernetes".to_owned()));

        let direct = analyzer.parse_query("select:github_get_pr,slack_post_message");
        assert!(direct.is_direct_select_only());
        assert_eq!(direct.direct_select_aliases.len(), 2);
    }
}

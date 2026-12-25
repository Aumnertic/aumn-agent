use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::code_intel::lexer::{SourceScanner, TokenKind};
use crate::code_intel::types::Language;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateSeverity {
    Blocker,
    Warning,
    Advisory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateRuleId {
    LeftoverConflictMarkers,
    UnbalancedDelimiters,
    HardcodedSecretSuspect,
    TodoOrUnimplementedStub,
    DebugPrintOrBreakpoint,
    OversizedSourceFile,
    MixedLineEndings,
}

impl GateRuleId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LeftoverConflictMarkers => "leftover_conflict_markers",
            Self::UnbalancedDelimiters => "unbalanced_delimiters",
            Self::HardcodedSecretSuspect => "hardcoded_secret_suspect",
            Self::TodoOrUnimplementedStub => "todo_or_unimplemented_stub",
            Self::DebugPrintOrBreakpoint => "debug_print_or_breakpoint",
            Self::OversizedSourceFile => "oversized_source_file",
            Self::MixedLineEndings => "mixed_line_endings",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateFinding {
    pub rule: GateRuleId,
    pub severity: GateSeverity,
    pub file_path: String,
    pub line: Option<usize>,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityGateConfig {
    pub max_file_lines: usize,
    pub block_on_todo_stubs: bool,
    pub block_on_secrets: bool,
    pub check_delimiter_balance: bool,
    pub warn_on_debug_prints: bool,
}

impl Default for QualityGateConfig {
    fn default() -> Self {
        Self {
            max_file_lines: 4_500,
            block_on_todo_stubs: false,
            block_on_secrets: true,
            check_delimiter_balance: true,
            warn_on_debug_prints: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct QualityGateReport {
    pub passed: bool,
    pub blocker_count: usize,
    pub warning_count: usize,
    pub advisory_count: usize,
    pub findings: Vec<GateFinding>,
}

/// Token-aware pre-commit hygiene, syntax delimiter, stub, and secret scanner.
#[derive(Debug, Clone, Default)]
pub struct PreCommitGate {
    config: QualityGateConfig,
}

impl PreCommitGate {
    pub fn new(config: QualityGateConfig) -> Self {
        Self { config }
    }

    pub fn evaluate_files(&self, files: &BTreeMap<String, String>) -> QualityGateReport {
        let mut findings = Vec::new();
        for (path, content) in files {
            self.scan_single_file(path, content, &mut findings);
        }

        findings.sort_by(|a, b| {
            a.severity
                .cmp(&b.severity)
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.line.cmp(&b.line))
        });

        let blocker_count = findings
            .iter()
            .filter(|f| f.severity == GateSeverity::Blocker)
            .count();
        let warning_count = findings
            .iter()
            .filter(|f| f.severity == GateSeverity::Warning)
            .count();
        let advisory_count = findings
            .iter()
            .filter(|f| f.severity == GateSeverity::Advisory)
            .count();

        QualityGateReport {
            passed: blocker_count == 0,
            blocker_count,
            warning_count,
            advisory_count,
            findings,
        }
    }

    pub fn scan_single_file(
        &self,
        file_path: &str,
        content: &str,
        findings: &mut Vec<GateFinding>,
    ) {
        let language = Language::from_path_and_content(Path::new(file_path), content);

        // 1. Mixed CRLF / LF line-ending check.
        let crlf_lines = content.matches("\r\n").count();
        let total_lf = content.matches('\n').count();
        if crlf_lines > 0 && crlf_lines < total_lf {
            findings.push(GateFinding {
                rule: GateRuleId::MixedLineEndings,
                severity: GateSeverity::Warning,
                file_path: file_path.to_string(),
                line: None,
                message: format!(
                    "mixed CRLF ({crlf_lines}) and LF ({}) line endings detected",
                    total_lf - crlf_lines
                ),
            });
        }

        // 2. Line-level conflict markers, oversized file check, and structured secret prefixes.
        let mut line_count = 0usize;
        for (idx, raw_line) in content.lines().enumerate() {
            line_count = idx + 1;
            let lnum = idx + 1;
            let trimmed_end = raw_line.trim_end_matches('\r');

            if is_conflict_marker_line(trimmed_end) {
                findings.push(GateFinding {
                    rule: GateRuleId::LeftoverConflictMarkers,
                    severity: GateSeverity::Blocker,
                    file_path: file_path.to_string(),
                    line: Some(lnum),
                    message: "unresolved Git merge conflict marker found".to_string(),
                });
            }

            if let Some(secret_kind) = detect_secret_signature(trimmed_end) {
                let sev = if self.config.block_on_secrets {
                    GateSeverity::Blocker
                } else {
                    GateSeverity::Warning
                };
                findings.push(GateFinding {
                    rule: GateRuleId::HardcodedSecretSuspect,
                    severity: sev,
                    file_path: file_path.to_string(),
                    line: Some(lnum),
                    message: format!("potential hardcoded credential detected ({secret_kind})"),
                });
            }
        }

        if line_count > self.config.max_file_lines {
            findings.push(GateFinding {
                rule: GateRuleId::OversizedSourceFile,
                severity: GateSeverity::Warning,
                file_path: file_path.to_string(),
                line: Some(line_count),
                message: format!(
                    "file length ({line_count} lines) exceeds guideline ({} lines)",
                    self.config.max_file_lines
                ),
            });
        }

        if !language.is_code_language() {
            return;
        }

        // 3. Lexical token scan: ignores occurrences inside strings and comments!
        let tokens = SourceScanner::tokenize_all(content, language);

        if self.config.check_delimiter_balance {
            check_token_delimiter_balance(file_path, &tokens, findings);
        }

        for i in 0..tokens.len() {
            let tok = &tokens[i];
            if tok.kind != TokenKind::Ident {
                continue;
            }

            // Rust `todo!(...)`, `unimplemented!(...)`, `dbg!(...)`
            if language == Language::Rust
                && tokens.get(i + 1).is_some_and(|n| n.kind == TokenKind::Bang)
            {
                if matches!(tok.text.as_str(), "todo" | "unimplemented") {
                    let sev = if self.config.block_on_todo_stubs {
                        GateSeverity::Blocker
                    } else {
                        GateSeverity::Warning
                    };
                    findings.push(GateFinding {
                        rule: GateRuleId::TodoOrUnimplementedStub,
                        severity: sev,
                        file_path: file_path.to_string(),
                        line: Some(tok.line),
                        message: format!("unfinished `{}` macro stub in production code", tok.text),
                    });
                } else if self.config.warn_on_debug_prints && tok.text == "dbg" {
                    findings.push(GateFinding {
                        rule: GateRuleId::DebugPrintOrBreakpoint,
                        severity: GateSeverity::Warning,
                        file_path: file_path.to_string(),
                        line: Some(tok.line),
                        message: "leftover `dbg!()` debug macro invocation".to_string(),
                    });
                }
            }

            // Python `breakpoint()` or `pdb.set_trace()`
            if language == Language::Python && self.config.warn_on_debug_prints {
                if tok.text == "breakpoint"
                    && tokens.get(i + 1).is_some_and(|n| n.kind == TokenKind::LParen)
                {
                    findings.push(GateFinding {
                        rule: GateRuleId::DebugPrintOrBreakpoint,
                        severity: GateSeverity::Blocker,
                        file_path: file_path.to_string(),
                        line: Some(tok.line),
                        message: "interactive `breakpoint()` left in Python source".to_string(),
                    });
                } else if tok.text == "set_trace"
                    && i >= 2
                    && tokens[i - 1].kind == TokenKind::Dot
                    && matches!(tokens[i - 2].text.as_str(), "pdb" | "ipdb")
                {
                    findings.push(GateFinding {
                        rule: GateRuleId::DebugPrintOrBreakpoint,
                        severity: GateSeverity::Blocker,
                        file_path: file_path.to_string(),
                        line: Some(tok.line),
                        message: "interactive debugger `set_trace()` left in Python source"
                            .to_string(),
                    });
                }
            }

            // JS/TS `debugger` statement
            if matches!(language, Language::TypeScript | Language::JavaScript)
                && tok.text == "debugger"
            {
                findings.push(GateFinding {
                    rule: GateRuleId::DebugPrintOrBreakpoint,
                    severity: GateSeverity::Blocker,
                    file_path: file_path.to_string(),
                    line: Some(tok.line),
                    message: "`debugger` statement left in TypeScript/JavaScript source".to_string(),
                });
            }
        }
    }
}

fn is_conflict_marker_line(line: &str) -> bool {
    (line.starts_with("<<<<<<< ") && line.len() > 8)
        || line == "======="
        || (line.starts_with("||||||| ") && line.len() > 8)
        || (line.starts_with(">>>>>>> ") && line.len() > 8)
}

fn detect_secret_signature(line: &str) -> Option<&'static str> {
    if line.contains("-----BEGIN RSA PRIVATE KEY-----")
        || line.contains("-----BEGIN EC PRIVATE KEY-----")
        || line.contains("-----BEGIN OPENSSH PRIVATE KEY-----")
        || line.contains("-----BEGIN PRIVATE KEY-----")
    {
        return Some("PEM private key");
    }

    for token in line.split(|c: char| {
        c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '=' | ':' | ',' | ';' | '(' | ')')
    }) {
        if token.len() < 20 {
            continue;
        }
        if token.starts_with("ghp_") || token.starts_with("github_pat_") {
            return Some("GitHub personal access token");
        }
        if token.starts_with("AKIA") && token.len() == 20 && token.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()) {
            return Some("AWS access key ID");
        }
        if token.starts_with("sk-ant-") || (token.starts_with("sk-") && token.len() >= 36 && !token.contains("test") && !token.contains("example")) {
            return Some("API secret key");
        }
        if token.starts_with("xoxb-") || token.starts_with("xoxp-") {
            return Some("Slack API token");
        }
    }
    None
}

fn check_token_delimiter_balance(
    file_path: &str,
    tokens: &[crate::code_intel::lexer::LexToken],
    findings: &mut Vec<GateFinding>,
) {
    let mut stack: Vec<(TokenKind, usize)> = Vec::new();
    for tok in tokens {
        match tok.kind {
            TokenKind::LBrace | TokenKind::LParen | TokenKind::LBracket => {
                stack.push((tok.kind, tok.line));
            }
            TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket => {
                let expected_open = match tok.kind {
                    TokenKind::RBrace => TokenKind::LBrace,
                    TokenKind::RParen => TokenKind::LParen,
                    _ => TokenKind::LBracket,
                };
                match stack.pop() {
                    Some((open_k, open_line)) if open_k != expected_open => {
                        findings.push(GateFinding {
                            rule: GateRuleId::UnbalancedDelimiters,
                            severity: GateSeverity::Blocker,
                            file_path: file_path.to_string(),
                            line: Some(tok.line),
                            message: format!(
                                "mismatched closing delimiter `{}` (unclosed delimiter opened at line {open_line})",
                                tok.text
                            ),
                        });
                        return;
                    }
                    None => {
                        findings.push(GateFinding {
                            rule: GateRuleId::UnbalancedDelimiters,
                            severity: GateSeverity::Blocker,
                            file_path: file_path.to_string(),
                            line: Some(tok.line),
                            message: format!("unexpected closing delimiter `{}` with empty stack", tok.text),
                        });
                        return;
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    if let Some((_, open_line)) = stack.last() {
        findings.push(GateFinding {
            rule: GateRuleId::UnbalancedDelimiters,
            severity: GateSeverity::Blocker,
            file_path: file_path.to_string(),
            line: Some(*open_line),
            message: format!("unclosed delimiter opened at line {open_line}"),
        });
    }
}

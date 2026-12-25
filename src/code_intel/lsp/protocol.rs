use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::code_intel::types::LineIndex;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    Number(u64),
    String(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: RpcId,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcErrorObj {
    pub code: i64,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    pub id: Option<RpcId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<JsonRpcErrorObj>,
}

/// 0-indexed LSP line and UTF-16 code-unit character offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

impl LspPosition {
    pub const fn new(line: u32, character: u32) -> Self {
        Self { line, character }
    }

    /// Converts 1-indexed `(line, utf8_char_col)` in `source` into 0-indexed LSP `(line, utf16_col)`.
    pub fn from_one_indexed_utf8(
        line_1: usize,
        col_1: usize,
        index: &LineIndex,
        source: &str,
    ) -> Self {
        let line_0 = line_1.saturating_sub(1);
        let Some(line_str) = index.line_text(line_1, source) else {
            return Self::new(line_0 as u32, col_1.saturating_sub(1) as u32);
        };
        let target_chars = col_1.saturating_sub(1);
        let utf16_units: usize = line_str
            .chars()
            .take(target_chars)
            .map(char::len_utf16)
            .sum();
        Self::new(line_0 as u32, utf16_units as u32)
    }

    /// Converts 0-indexed LSP `(line, utf16_col)` back to 1-indexed `(line, utf8_char_col)`.
    pub fn to_one_indexed_utf8(self, index: &LineIndex, source: &str) -> (usize, usize) {
        let line_1 = self.line as usize + 1;
        let Some(line_str) = index.line_text(line_1, source) else {
            return (line_1, self.character as usize + 1);
        };
        let mut utf16_acc = 0usize;
        let mut char_count = 0usize;
        let target = self.character as usize;
        for ch in line_str.chars() {
            if utf16_acc >= target {
                break;
            }
            utf16_acc += ch.len_utf16();
            char_count += 1;
        }
        (line_1, char_count + 1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspLocation {
    pub uri: String,
    pub range: LspRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspLocationLink {
    pub origin_selection_range: Option<LspRange>,
    pub target_uri: String,
    pub target_range: LspRange,
    pub target_selection_range: LspRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GotoDefinitionResponse {
    Single(LspLocation),
    Array(Vec<LspLocation>),
    Links(Vec<LspLocationLink>),
}

impl GotoDefinitionResponse {
    pub fn into_locations(self) -> Vec<LspLocation> {
        match self {
            Self::Single(loc) => vec![loc],
            Self::Array(locs) => locs,
            Self::Links(links) => links
                .into_iter()
                .map(|l| LspLocation {
                    uri: l.target_uri,
                    range: l.target_selection_range,
                })
                .collect(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LspDiagnosticSeverity {
    Error = 1,
    Warning = 2,
    Information = 3,
    Hint = 4,
}

impl LspDiagnosticSeverity {
    pub fn from_u64(val: u64) -> Self {
        match val {
            1 => Self::Error,
            2 => Self::Warning,
            3 => Self::Information,
            _ => Self::Hint,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspDiagnostic {
    pub range: LspRange,
    #[serde(default)]
    pub severity: Option<u64>,
    #[serde(default)]
    pub code: Option<Value>,
    #[serde(default)]
    pub source: Option<String>,
    pub message: String,
}

impl LspDiagnostic {
    pub fn code_string(&self) -> Option<String> {
        match &self.code {
            Some(Value::String(s)) => Some(s.clone()),
            Some(Value::Number(n)) => Some(n.to_string()),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublishDiagnosticsParams {
    pub uri: String,
    #[serde(default)]
    pub version: Option<i64>,
    pub diagnostics: Vec<LspDiagnostic>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarkupContent {
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MarkedStringItem {
    Plain(String),
    LanguageBlock { language: String, value: String },
}

impl MarkedStringItem {
    pub fn into_markdown(self) -> String {
        match self {
            Self::Plain(s) => s,
            Self::LanguageBlock { language, value } => format!("```{language}\n{value}\n```"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum HoverContents {
    Markup(MarkupContent),
    SingleMarked(MarkedStringItem),
    ArrayMarked(Vec<MarkedStringItem>),
}

impl HoverContents {
    pub fn to_markdown(&self) -> String {
        match self {
            Self::Markup(m) => m.value.clone(),
            Self::SingleMarked(item) => item.clone().into_markdown(),
            Self::ArrayMarked(items) => items
                .iter()
                .cloned()
                .map(MarkedStringItem::into_markdown)
                .collect::<Vec<_>>()
                .join("\n\n"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LspHover {
    pub contents: HoverContents,
    #[serde(default)]
    pub range: Option<LspRange>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspDocumentSymbol {
    pub name: String,
    #[serde(default)]
    pub detail: Option<String>,
    pub kind: u64,
    pub range: LspRange,
    pub selection_range: LspRange,
    #[serde(default)]
    pub children: Vec<LspDocumentSymbol>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspSymbolInformation {
    pub name: String,
    pub kind: u64,
    pub location: LspLocation,
    #[serde(default)]
    pub container_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DocumentSymbolResponse {
    Hierarchical(Vec<LspDocumentSymbol>),
    Flat(Vec<LspSymbolInformation>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspTextEdit {
    pub range: LspRange,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspWorkspaceEdit {
    #[serde(default)]
    pub changes: HashMap<String, Vec<LspTextEdit>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspCodeAction {
    pub title: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub diagnostics: Vec<LspDiagnostic>,
    #[serde(default)]
    pub is_preferred: Option<bool>,
    #[serde(default)]
    pub edit: Option<LspWorkspaceEdit>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LspCommand {
    pub title: String,
    pub command: String,
    #[serde(default)]
    pub arguments: Vec<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CodeActionOrCommand {
    Action(LspCodeAction),
    Command(LspCommand),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InitializeResult {
    pub capabilities: Value,
    #[serde(default)]
    pub server_info: Option<Value>,
}

/// Converts a filesystem path into a RFC 8089 `file://` URI with percent-encoding.
pub fn file_path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 12);
    encoded.push_str("file://");
    if !raw.starts_with('/') {
        encoded.push('/');
    }
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            encoded.push(byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(&mut encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// Decodes a `file://` URI back into a local [`PathBuf`].
pub fn uri_to_file_path(uri: &str) -> Option<PathBuf> {
    let body = uri.strip_prefix("file://")?;
    let bytes = body.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex_str, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok().map(PathBuf::from)
}

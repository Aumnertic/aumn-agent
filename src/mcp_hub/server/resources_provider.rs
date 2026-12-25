//! MCP Resource & RFC-6570 URI Template catalog, bidirectional URI variable
//! extractor/expander, and per-session `resources/subscribe` manager.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use crate::mcp_hub::protocol::{ContentAnnotations, CursorCodec, JsonRpcError, now_rfc3339};

/// Direct MCP resource descriptor returned inside `resources/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceDescriptor {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ContentAnnotations>,
}

/// RFC-6570 parameterized resource template returned inside
/// `resources/templates/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResourceTemplateDescriptor {
    pub uri_template: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ContentAnnotations>,
}

/// Concrete resource content item returned inside `resources/read`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResourceContentItem {
    Text {
        uri: String,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        text: String,
    },
    Blob {
        uri: String,
        #[serde(rename = "mimeType", default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        blob: String,
    },
}

impl ResourceContentItem {
    pub fn text(uri: impl Into<String>, mime_type: Option<&str>, text: impl Into<String>) -> Self {
        Self::Text {
            uri: uri.into(),
            mime_type: mime_type.map(str::to_owned),
            text: text.into(),
        }
    }

    pub fn binary(uri: impl Into<String>, mime_type: Option<&str>, bytes: &[u8]) -> Self {
        Self::Blob {
            uri: uri.into(),
            mime_type: mime_type.map(str::to_owned),
            blob: STANDARD.encode(bytes),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListResourcesParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourcesResult {
    pub resources: Vec<ResourceDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListResourceTemplatesResult {
    pub resource_templates: Vec<ResourceTemplateDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResourceParams {
    pub uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadResourceResult {
    pub contents: Vec<ResourceContentItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubscribeResourceParams {
    pub uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnsubscribeResourceParams {
    pub uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceUpdatedNotificationParams {
    pub uri: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TemplateToken {
    Literal(String),
    SimpleVar(String),
    ReservedPathVar(String),
    QueryVars(Vec<String>),
}

/// RFC-6570 Level 1-3 URI Template compiler capable of both matching incoming
/// URIs (extracting percent-decoded variables) and expanding variable maps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UriTemplate {
    raw: String,
    tokens: Vec<TemplateToken>,
    specificity_score: usize,
}

impl UriTemplate {
    pub fn parse(raw: &str) -> Result<Self, JsonRpcError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !trimmed.contains("://") {
            return Err(JsonRpcError::invalid_params(format!(
                "URI template `{raw}` must include a scheme (`scheme://...`)"
            )));
        }

        let mut tokens = Vec::new();
        let mut literal_buf = String::new();
        let mut specificity_score = 0usize;
        let mut chars = trimmed.chars().peekable();

        while let Some(ch) = chars.next() {
            if ch == '{' {
                if !literal_buf.is_empty() {
                    specificity_score += literal_buf.len() * 4;
                    tokens.push(TemplateToken::Literal(std::mem::take(&mut literal_buf)));
                }
                let mut expr = String::new();
                let mut closed = false;
                for inner in chars.by_ref() {
                    if inner == '}' {
                        closed = true;
                        break;
                    }
                    expr.push(inner);
                }
                if !closed || expr.is_empty() {
                    return Err(JsonRpcError::invalid_params(format!(
                        "unclosed or empty `{}` expression in URI template `{raw}`",
                        expr
                    )));
                }

                if let Some(rest) = expr.strip_prefix('+') {
                    validate_var_ident(rest, raw)?;
                    specificity_score += 1;
                    tokens.push(TemplateToken::ReservedPathVar(rest.to_owned()));
                } else if let Some(rest) = expr.strip_prefix('?') {
                    let mut qvars = Vec::new();
                    for part in rest.split(',') {
                        validate_var_ident(part, raw)?;
                        qvars.push(part.to_owned());
                    }
                    tokens.push(TemplateToken::QueryVars(qvars));
                } else {
                    validate_var_ident(&expr, raw)?;
                    specificity_score += 2;
                    tokens.push(TemplateToken::SimpleVar(expr));
                }
            } else {
                literal_buf.push(ch);
            }
        }

        if !literal_buf.is_empty() {
            specificity_score += literal_buf.len() * 4;
            tokens.push(TemplateToken::Literal(literal_buf));
        }

        Ok(Self {
            raw: trimmed.to_owned(),
            tokens,
            specificity_score,
        })
    }

    pub fn as_str(&self) -> &str {
        &self.raw
    }

    pub fn specificity(&self) -> usize {
        self.specificity_score
    }

    pub fn variable_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        for tok in &self.tokens {
            match tok {
                TemplateToken::Literal(_) => {}
                TemplateToken::SimpleVar(v) | TemplateToken::ReservedPathVar(v) => {
                    names.push(v.clone());
                }
                TemplateToken::QueryVars(vs) => names.extend(vs.iter().cloned()),
            }
        }
        names
    }

    /// Expands the URI template using `vars`.
    pub fn expand(&self, vars: &BTreeMap<String, String>) -> String {
        let mut out = String::new();
        for tok in &self.tokens {
            match tok {
                TemplateToken::Literal(lit) => out.push_str(lit),
                TemplateToken::SimpleVar(name) => {
                    if let Some(v) = vars.get(name) {
                        out.push_str(&percent_encode_segment(v, false));
                    }
                }
                TemplateToken::ReservedPathVar(name) => {
                    if let Some(v) = vars.get(name) {
                        out.push_str(&percent_encode_segment(v, true));
                    }
                }
                TemplateToken::QueryVars(qnames) => {
                    let mut pairs = Vec::new();
                    for q in qnames {
                        if let Some(v) = vars.get(q) {
                            pairs.push(format!("{q}={}", percent_encode_segment(v, false)));
                        }
                    }
                    if !pairs.is_empty() {
                        out.push('?');
                        out.push_str(&pairs.join("&"));
                    }
                }
            }
        }
        out
    }

    /// Attempts to match `uri` against this template, returning extracted
    /// variable bindings on success.
    pub fn match_uri(&self, uri: &str) -> Option<BTreeMap<String, String>> {
        let (path_part, query_part) = match uri.split_once('?') {
            Some((p, q)) => (p, Some(q)),
            None => (uri, None),
        };

        let mut path_tokens = Vec::new();
        let mut allowed_query: Option<&[String]> = None;
        for tok in &self.tokens {
            if let TemplateToken::QueryVars(qs) = tok {
                allowed_query = Some(qs.as_slice());
            } else {
                path_tokens.push(tok);
            }
        }

        let mut extracted = BTreeMap::new();
        if !match_path_tokens(&path_tokens, path_part, &mut extracted) {
            return None;
        }

        if let Some(raw_q) = query_part {
            let allowed = allowed_query?;
            for kv in raw_q.split('&').filter(|s| !s.is_empty()) {
                let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
                if !allowed.iter().any(|a| a == k) {
                    return None;
                }
                extracted.insert(k.to_owned(), percent_decode(v));
            }
        }
        Some(extracted)
    }
}

fn validate_var_ident(ident: &str, raw_template: &str) -> Result<(), JsonRpcError> {
    if ident.is_empty()
        || !ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return Err(JsonRpcError::invalid_params(format!(
            "invalid variable `{ident}` in URI template `{raw_template}`"
        )));
    }
    Ok(())
}

fn match_path_tokens(
    tokens: &[&TemplateToken],
    remaining: &str,
    out: &mut BTreeMap<String, String>,
) -> bool {
    let Some((first, rest)) = tokens.split_first() else {
        return remaining.is_empty();
    };

    match first {
        TemplateToken::Literal(lit) => {
            let Some(after) = remaining.strip_prefix(lit.as_str()) else {
                return false;
            };
            match_path_tokens(rest, after, out)
        }
        TemplateToken::SimpleVar(name) => {
            let max_end = remaining.find('/').unwrap_or(remaining.len());
            if max_end == 0 {
                return false;
            }
            if let Some(TemplateToken::Literal(next_lit)) = rest.first() {
                let segment = &remaining[..max_end];
                for (idx, _) in segment.match_indices(next_lit.as_str()) {
                    if idx == 0 {
                        continue;
                    }
                    let captured = percent_decode(&segment[..idx]);
                    let mut branch = out.clone();
                    branch.insert(name.clone(), captured);
                    if match_path_tokens(rest, &remaining[idx..], &mut branch) {
                        *out = branch;
                        return true;
                    }
                }
            }
            let captured = percent_decode(&remaining[..max_end]);
            out.insert(name.clone(), captured);
            match_path_tokens(rest, &remaining[max_end..], out)
        }
        TemplateToken::ReservedPathVar(name) => {
            if remaining.is_empty() {
                return false;
            }
            if rest.is_empty() {
                out.insert(name.clone(), percent_decode(remaining));
                return true;
            }
            for (idx, _) in remaining.char_indices() {
                if idx == 0 {
                    continue;
                }
                let mut branch = out.clone();
                branch.insert(name.clone(), percent_decode(&remaining[..idx]));
                if match_path_tokens(rest, &remaining[idx..], &mut branch) {
                    *out = branch;
                    return true;
                }
            }
            false
        }
        TemplateToken::QueryVars(_) => match_path_tokens(rest, remaining, out),
    }
}

fn percent_encode_segment(input: &str, allow_slash: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        let unreserved = b.is_ascii_alphanumeric()
            || matches!(b, b'-' | b'.' | b'_' | b'~')
            || (allow_slash && b == b'/');
        if unreserved {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            decoded.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Async reader trait for templated or dynamic MCP resources.
#[async_trait]
pub trait McpResourceHandler: Send + Sync {
    async fn read(
        &self,
        uri: &str,
        variables: &BTreeMap<String, String>,
    ) -> Result<Vec<ResourceContentItem>, JsonRpcError>;
}

struct StaticResourceRecord {
    descriptor: ResourceDescriptor,
    content: ResourceContentItem,
}

struct TemplateResourceRecord {
    descriptor: ResourceTemplateDescriptor,
    compiled: UriTemplate,
    handler: Arc<dyn McpResourceHandler>,
}

#[derive(Debug, Default)]
struct SubscriptionMaps {
    by_session: BTreeMap<String, BTreeSet<String>>,
    by_uri: BTreeMap<String, BTreeSet<String>>,
}

/// Tracks active `resources/subscribe` subscriptions per client session so
/// `notifications/resources/updated` fans out exclusively to interested peers.
#[derive(Clone, Debug)]
pub struct SubscriptionManager {
    inner: Arc<StdMutex<SubscriptionMaps>>,
    max_per_session: usize,
}

impl Default for SubscriptionManager {
    fn default() -> Self {
        Self::new(256)
    }
}

impl SubscriptionManager {
    pub fn new(max_per_session: usize) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(SubscriptionMaps::default())),
            max_per_session: max_per_session.max(1),
        }
    }

    pub fn subscribe(&self, session_id: &str, uri: &str) -> Result<bool, JsonRpcError> {
        let trimmed = uri.trim();
        if trimmed.is_empty() {
            return Err(JsonRpcError::invalid_params("subscription URI cannot be empty"));
        }
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let current_count = guard
            .by_session
            .get(session_id)
            .map_or(0, BTreeSet::len);
        let already_subscribed = guard
            .by_session
            .get(session_id)
            .is_some_and(|s| s.contains(trimmed));
        if !already_subscribed && current_count >= self.max_per_session {
            return Err(JsonRpcError::rate_limited(format!(
                "session exceeded maximum resource subscriptions ({})",
                self.max_per_session
            )));
        }

        let newly_added = guard
            .by_session
            .entry(session_id.to_owned())
            .or_default()
            .insert(trimmed.to_owned());
        guard
            .by_uri
            .entry(trimmed.to_owned())
            .or_default()
            .insert(session_id.to_owned());
        Ok(newly_added)
    }

    pub fn unsubscribe(&self, session_id: &str, uri: &str) -> bool {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = guard
            .by_session
            .get_mut(session_id)
            .is_some_and(|set| set.remove(uri));
        if let Some(subscribers) = guard.by_uri.get_mut(uri) {
            subscribers.remove(session_id);
            if subscribers.is_empty() {
                guard.by_uri.remove(uri);
            }
        }
        removed
    }

    pub fn clear_session(&self, session_id: &str) {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(uris) = guard.by_session.remove(session_id) {
            for uri in uris {
                if let Some(subs) = guard.by_uri.get_mut(&uri) {
                    subs.remove(session_id);
                    if subs.is_empty() {
                        guard.by_uri.remove(&uri);
                    }
                }
            }
        }
    }

    pub fn subscribers_for_uri(&self, uri: &str) -> Vec<String> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .by_uri
            .get(uri)
            .map(|set| set.iter().cloned().collect())
            .unwrap_or_default()
    }
}

struct DynamicNoteResource;

#[async_trait]
impl McpResourceHandler for DynamicNoteResource {
    async fn read(
        &self,
        uri: &str,
        variables: &BTreeMap<String, String>,
    ) -> Result<Vec<ResourceContentItem>, JsonRpcError> {
        let topic = variables
            .get("topic")
            .cloned()
            .unwrap_or_else(|| "general".to_owned());
        let format = variables
            .get("format")
            .cloned()
            .unwrap_or_else(|| "markdown".to_owned());
        let body = if format == "json" {
            serde_json::json!({
                "topic": topic,
                "generated_at": now_rfc3339(),
                "summary": format!("Aumn-Agent knowledge note for `{topic}`")
            })
            .to_string()
        } else {
            format!(
                "# Aumn Note: {topic}\n\nGenerated at: {}\nURI: `{uri}`\n",
                now_rfc3339()
            )
        };
        let mime = if format == "json" {
            "application/json"
        } else {
            "text/markdown"
        };
        Ok(vec![ResourceContentItem::text(uri, Some(mime), body)])
    }
}

/// Thread-safe MCP resource and URI template catalog.
#[derive(Clone)]
pub struct ResourcesCatalog {
    direct: Arc<StdRwLock<BTreeMap<String, StaticResourceRecord>>>,
    templates: Arc<StdRwLock<BTreeMap<String, TemplateResourceRecord>>>,
    generation: Arc<AtomicU64>,
    page_size: usize,
}

impl std::fmt::Debug for ResourcesCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourcesCatalog")
            .field("generation", &self.generation())
            .finish()
    }
}

impl Default for ResourcesCatalog {
    fn default() -> Self {
        Self::with_builtins(50)
    }
}

impl ResourcesCatalog {
    pub fn empty(page_size: usize) -> Self {
        Self {
            direct: Arc::new(StdRwLock::new(BTreeMap::new())),
            templates: Arc::new(StdRwLock::new(BTreeMap::new())),
            generation: Arc::new(AtomicU64::new(1)),
            page_size: page_size.clamp(1, 500),
        }
    }

    pub fn with_builtins(page_size: usize) -> Self {
        let cat = Self::empty(page_size);
        cat.install_builtins();
        cat
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    pub fn upsert_text_resource(
        &self,
        uri: impl Into<String>,
        name: impl Into<String>,
        description: Option<String>,
        mime_type: Option<String>,
        text: impl Into<String>,
    ) {
        let uri_str = uri.into();
        let text_str = text.into();
        let byte_len = text_str.len() as u64;
        let descriptor = ResourceDescriptor {
            uri: uri_str.clone(),
            name: name.into(),
            title: None,
            description,
            mime_type: mime_type.clone(),
            size: Some(byte_len),
            annotations: None,
        };
        let content = ResourceContentItem::Text {
            uri: uri_str.clone(),
            mime_type,
            text: text_str,
        };
        let mut guard = self
            .direct
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(uri_str, StaticResourceRecord { descriptor, content });
        self.generation.fetch_add(1, Ordering::Relaxed);
    }

    pub fn remove_direct_resource(&self, uri: &str) -> bool {
        let removed = self
            .direct
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(uri)
            .is_some();
        if removed {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        removed
    }

    pub fn register_template(
        &self,
        descriptor: ResourceTemplateDescriptor,
        handler: Arc<dyn McpResourceHandler>,
    ) -> Result<(), JsonRpcError> {
        let compiled = UriTemplate::parse(&descriptor.uri_template)?;
        let key = descriptor.uri_template.clone();
        let mut guard = self
            .templates
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            key,
            TemplateResourceRecord {
                descriptor,
                compiled,
                handler,
            },
        );
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    pub fn known_resource_uris(&self) -> Vec<String> {
        self.direct
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    pub fn list_resources(
        &self,
        params: &ListResourcesParams,
        codec: &CursorCodec,
    ) -> Result<ListResourcesResult, JsonRpcError> {
        let offset = if let Some(raw) = &params.cursor {
            codec.decode(raw, "resources/list")?.0
        } else {
            0
        };
        let current_gen = self.generation();
        let guard = self
            .direct
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let resources: Vec<ResourceDescriptor> = guard
            .values()
            .skip(offset)
            .take(self.page_size)
            .map(|r| r.descriptor.clone())
            .collect();
        let next_offset = offset + resources.len();
        let next_cursor = if next_offset < guard.len() {
            Some(codec.encode("resources/list", next_offset, current_gen))
        } else {
            None
        };
        Ok(ListResourcesResult {
            resources,
            next_cursor,
        })
    }

    pub fn list_templates(
        &self,
        params: &ListResourcesParams,
        codec: &CursorCodec,
    ) -> Result<ListResourceTemplatesResult, JsonRpcError> {
        let offset = if let Some(raw) = &params.cursor {
            codec.decode(raw, "resources/templates/list")?.0
        } else {
            0
        };
        let current_gen = self.generation();
        let guard = self
            .templates
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let resource_templates: Vec<ResourceTemplateDescriptor> = guard
            .values()
            .skip(offset)
            .take(self.page_size)
            .map(|r| r.descriptor.clone())
            .collect();
        let next_offset = offset + resource_templates.len();
        let next_cursor = if next_offset < guard.len() {
            Some(codec.encode("resources/templates/list", next_offset, current_gen))
        } else {
            None
        };
        Ok(ListResourceTemplatesResult {
            resource_templates,
            next_cursor,
        })
    }

    pub async fn read_resource(&self, uri: &str) -> Result<ReadResourceResult, JsonRpcError> {
        if let Some(direct_item) = {
            let guard = self
                .direct
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get(uri).map(|rec| rec.content.clone())
        } {
            return Ok(ReadResourceResult {
                contents: vec![direct_item],
            });
        }

        let matched_template = {
            let guard = self
                .templates
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut candidates: Vec<(usize, Arc<dyn McpResourceHandler>, BTreeMap<String, String>)> =
                Vec::new();
            for rec in guard.values() {
                if let Some(vars) = rec.compiled.match_uri(uri) {
                    candidates.push((rec.compiled.specificity(), Arc::clone(&rec.handler), vars));
                }
            }
            candidates.sort_by(|a, b| b.0.cmp(&a.0));
            candidates.into_iter().next()
        };

        if let Some((_score, handler, vars)) = matched_template {
            let contents = handler.read(uri, &vars).await?;
            return Ok(ReadResourceResult { contents });
        }

        Err(JsonRpcError::resource_not_found(uri))
    }

    fn install_builtins(&self) {
        self.upsert_text_resource(
            "aumn://system/manifest",
            "aumn-system-manifest",
            Some("Aumn-Agent MCP Server Host runtime manifest".to_owned()),
            Some("application/json".to_owned()),
            serde_json::json!({
                "service": "aumn-agent",
                "subsystem": "mcp_hub",
                "transports": ["stdio", "streamable-http", "sse"]
            })
            .to_string(),
        );

        let _ = self.register_template(
            ResourceTemplateDescriptor {
                uri_template: "aumn://notes/{topic}{?format}".to_owned(),
                name: "aumn-topic-note".to_owned(),
                title: Some("Aumn Topic Note".to_owned()),
                description: Some("Parameterized topic note rendered as markdown or JSON.".into()),
                mime_type: Some("text/markdown".to_owned()),
                annotations: None,
            },
            Arc::new(DynamicNoteResource),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn uri_template_matching_expansion_and_resource_reading() {
        let tpl = UriTemplate::parse("aumn://repos/{owner}/{+path}{?ref,limit}").unwrap();
        let vars = tpl
            .match_uri("aumn://repos/Aumnertic/src/mcp_hub/mod.rs?ref=main&limit=20")
            .unwrap();
        assert_eq!(vars.get("owner").unwrap(), "Aumnertic");
        assert_eq!(vars.get("path").unwrap(), "src/mcp_hub/mod.rs");
        assert_eq!(vars.get("ref").unwrap(), "main");

        let expanded = tpl.expand(&vars);
        assert_eq!(
            expanded,
            "aumn://repos/Aumnertic/src/mcp_hub/mod.rs?ref=main&limit=20"
        );

        let cat = ResourcesCatalog::with_builtins(20);
        let res = cat
            .read_resource("aumn://notes/architecture?format=json")
            .await
            .unwrap();
        assert_eq!(res.contents.len(), 1);
    }
}

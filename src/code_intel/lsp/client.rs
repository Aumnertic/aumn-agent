use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::Mutex;

use crate::code_intel::lsp::protocol::{
    CodeActionOrCommand, DocumentSymbolResponse, GotoDefinitionResponse, InitializeResult,
    LspDiagnostic, LspHover, LspLocation, LspPosition, LspRange, LspSymbolInformation,
    file_path_to_uri,
};
use crate::code_intel::lsp::transport::LspTransport;
use crate::code_intel::types::{CodeIntelError, CodeIntelResult, Language, LineIndex};

/// High-level async Language Server Protocol 3.17 client with document version tracking.
pub struct LspClient {
    transport: LspTransport,
    open_versions: Mutex<HashMap<String, i64>>,
    server_capabilities: Mutex<Option<Value>>,
}

impl LspClient {
    pub fn new(transport: LspTransport) -> Self {
        Self {
            transport,
            open_versions: Mutex::new(HashMap::new()),
            server_capabilities: Mutex::new(None),
        }
    }

    pub fn spawn_stdio(
        program: &str,
        args: &[String],
        working_dir: &Path,
        env_overrides: &[(String, String)],
        request_timeout: Duration,
    ) -> CodeIntelResult<Self> {
        let transport = LspTransport::spawn_stdio(
            program,
            args,
            working_dir,
            env_overrides,
            request_timeout,
        )?;
        Ok(Self::new(transport))
    }

    pub fn transport(&self) -> &LspTransport {
        &self.transport
    }

    pub async fn server_capabilities(&self) -> Option<Value> {
        self.server_capabilities.lock().await.clone()
    }

    /// Performs the LSP `initialize` handshake followed by the `initialized` notification.
    pub async fn initialize(
        &self,
        workspace_root: &Path,
        initialization_options: Option<Value>,
    ) -> CodeIntelResult<InitializeResult> {
        let root_uri = file_path_to_uri(workspace_root);
        let folder_name = workspace_root
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("workspace");

        let params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "clientInfo": {
                "name": "aumn-agent-code-intel",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "workspaceFolders": [{
                "uri": root_uri,
                "name": folder_name,
            }],
            "initializationOptions": initialization_options.unwrap_or(Value::Null),
            "capabilities": {
                "textDocument": {
                    "synchronization": {
                        "didSave": true,
                        "dynamicRegistration": false
                    },
                    "definition": { "linkSupport": true },
                    "references": { "dynamicRegistration": false },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    "codeAction": {
                        "codeActionLiteralSupport": {
                            "codeActionKind": {
                                "valueSet": ["quickfix", "refactor", "source"]
                            }
                        }
                    },
                    "publishDiagnostics": { "relatedInformation": true }
                },
                "workspace": {
                    "workspaceFolders": true,
                    "configuration": true,
                    "symbol": { "dynamicRegistration": false }
                }
            }
        });

        let raw_res = self.transport.request("initialize", params).await?;
        let parsed: InitializeResult = serde_json::from_value(raw_res).map_err(|e| {
            CodeIntelError::Lsp(format!("failed decoding `initialize` response: {e}"))
        })?;
        *self.server_capabilities.lock().await = Some(parsed.capabilities.clone());
        self.transport.notify("initialized", json!({})).await?;
        Ok(parsed)
    }

    /// Sends `textDocument/didOpen` (or upgrades to `didChange` if already open).
    pub async fn did_open(
        &self,
        file_path: &Path,
        language: Language,
        text: &str,
    ) -> CodeIntelResult<String> {
        let uri = file_path_to_uri(file_path);
        let mut versions = self.open_versions.lock().await;
        if versions.contains_key(&uri) {
            drop(versions);
            self.did_change_full(file_path, text).await?;
            return Ok(uri);
        }
        versions.insert(uri.clone(), 1);
        drop(versions);

        self.transport
            .notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language.as_str(),
                        "version": 1,
                        "text": text,
                    }
                }),
            )
            .await?;
        Ok(uri)
    }

    /// Sends full-document `textDocument/didChange` incrementing the tracked document version.
    pub async fn did_change_full(&self, file_path: &Path, new_text: &str) -> CodeIntelResult<i64> {
        let uri = file_path_to_uri(file_path);
        let next_ver = {
            let mut versions = self.open_versions.lock().await;
            let entry = versions.entry(uri.clone()).or_insert(0);
            *entry += 1;
            *entry
        };
        self.transport
            .notify(
                "textDocument/didChange",
                json!({
                    "textDocument": {
                        "uri": uri,
                        "version": next_ver,
                    },
                    "contentChanges": [{ "text": new_text }]
                }),
            )
            .await?;
        Ok(next_ver)
    }

    pub async fn did_save(&self, file_path: &Path, text: Option<&str>) -> CodeIntelResult<()> {
        let uri = file_path_to_uri(file_path);
        let mut payload = json!({ "textDocument": { "uri": uri } });
        if let Some(t) = text {
            payload["text"] = Value::String(t.to_string());
        }
        self.transport.notify("textDocument/didSave", payload).await
    }

    pub async fn did_close(&self, file_path: &Path) -> CodeIntelResult<()> {
        let uri = file_path_to_uri(file_path);
        self.open_versions.lock().await.remove(&uri);
        self.transport
            .notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri } }),
            )
            .await
    }

    /// Queries `textDocument/definition` converting 1-indexed UTF-8 `(line, col)` to UTF-16 LSP coordinates.
    pub async fn goto_definition(
        &self,
        file_path: &Path,
        line_1: usize,
        col_1: usize,
        source: &str,
    ) -> CodeIntelResult<Vec<LspLocation>> {
        let uri = file_path_to_uri(file_path);
        let index = LineIndex::new(source);
        let pos = LspPosition::from_one_indexed_utf8(line_1, col_1, &index, source);

        let val = self
            .transport
            .request(
                "textDocument/definition",
                json!({
                    "textDocument": { "uri": uri },
                    "position": pos,
                }),
            )
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        let parsed: GotoDefinitionResponse = serde_json::from_value(val).map_err(|e| {
            CodeIntelError::Lsp(format!("failed decoding `textDocument/definition`: {e}"))
        })?;
        Ok(parsed.into_locations())
    }

    /// Queries `textDocument/references` at 1-indexed UTF-8 `(line, col)`.
    pub async fn find_references(
        &self,
        file_path: &Path,
        line_1: usize,
        col_1: usize,
        source: &str,
        include_declaration: bool,
    ) -> CodeIntelResult<Vec<LspLocation>> {
        let uri = file_path_to_uri(file_path);
        let index = LineIndex::new(source);
        let pos = LspPosition::from_one_indexed_utf8(line_1, col_1, &index, source);

        let val = self
            .transport
            .request(
                "textDocument/references",
                json!({
                    "textDocument": { "uri": uri },
                    "position": pos,
                    "context": { "includeDeclaration": include_declaration }
                }),
            )
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        serde_json::from_value(val)
            .map_err(|e| CodeIntelError::Lsp(format!("failed decoding `references`: {e}")))
    }

    /// Queries `textDocument/hover` returning normalized Markdown hover text if available.
    pub async fn hover(
        &self,
        file_path: &Path,
        line_1: usize,
        col_1: usize,
        source: &str,
    ) -> CodeIntelResult<Option<LspHover>> {
        let uri = file_path_to_uri(file_path);
        let index = LineIndex::new(source);
        let pos = LspPosition::from_one_indexed_utf8(line_1, col_1, &index, source);

        let val = self
            .transport
            .request(
                "textDocument/hover",
                json!({
                    "textDocument": { "uri": uri },
                    "position": pos,
                }),
            )
            .await?;
        if val.is_null() {
            return Ok(None);
        }
        let parsed: LspHover = serde_json::from_value(val)
            .map_err(|e| CodeIntelError::Lsp(format!("failed decoding `hover`: {e}")))?;
        Ok(Some(parsed))
    }

    /// Queries `textDocument/documentSymbol` returning either hierarchical or flat symbols.
    pub async fn document_symbols(
        &self,
        file_path: &Path,
    ) -> CodeIntelResult<Option<DocumentSymbolResponse>> {
        let uri = file_path_to_uri(file_path);
        let val = self
            .transport
            .request(
                "textDocument/documentSymbol",
                json!({ "textDocument": { "uri": uri } }),
            )
            .await?;
        if val.is_null() {
            return Ok(None);
        }
        let parsed: DocumentSymbolResponse = serde_json::from_value(val).map_err(|e| {
            CodeIntelError::Lsp(format!("failed decoding `documentSymbol` response: {e}"))
        })?;
        Ok(Some(parsed))
    }

    /// Queries `workspace/symbol` searching across workspace-wide symbols matching `query`.
    pub async fn workspace_symbols(&self, query: &str) -> CodeIntelResult<Vec<LspSymbolInformation>> {
        let val = self
            .transport
            .request("workspace/symbol", json!({ "query": query }))
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        serde_json::from_value(val)
            .map_err(|e| CodeIntelError::Lsp(format!("failed decoding `workspace/symbol`: {e}")))
    }

    /// Queries `textDocument/codeAction` for quickfixes and refactorings overlapping `range`.
    pub async fn code_actions(
        &self,
        file_path: &Path,
        range: LspRange,
        diagnostics: &[LspDiagnostic],
    ) -> CodeIntelResult<Vec<CodeActionOrCommand>> {
        let uri = file_path_to_uri(file_path);
        let val = self
            .transport
            .request(
                "textDocument/codeAction",
                json!({
                    "textDocument": { "uri": uri },
                    "range": range,
                    "context": {
                        "diagnostics": diagnostics,
                    }
                }),
            )
            .await?;
        if val.is_null() {
            return Ok(Vec::new());
        }
        serde_json::from_value(val)
            .map_err(|e| CodeIntelError::Lsp(format!("failed decoding `codeAction`: {e}")))
    }

    /// Returns cached `textDocument/publishDiagnostics` pushed by the server for `file_path`.
    pub async fn published_diagnostics(&self, file_path: &Path) -> Vec<LspDiagnostic> {
        let uri = file_path_to_uri(file_path);
        self.transport.cached_diagnostics(&uri).await
    }

    /// Waits until a `textDocument/publishDiagnostics` notification arrives for `file_path`.
    pub async fn wait_for_diagnostics(
        &self,
        file_path: &Path,
        wait_timeout: Duration,
    ) -> CodeIntelResult<Vec<LspDiagnostic>> {
        let target_uri = file_path_to_uri(file_path);
        let mut rx = self.transport.subscribe_notifications();
        let wait_fut = async {
            loop {
                match rx.recv().await {
                    Ok(notif) if notif.method == "textDocument/publishDiagnostics" => {
                        let matches_uri = notif
                            .params
                            .as_ref()
                            .and_then(|p| p.get("uri"))
                            .and_then(Value::as_str)
                            .is_some_and(|u| u == target_uri);
                        if matches_uri {
                            return Ok(self.transport.cached_diagnostics(&target_uri).await);
                        }
                    }
                    Ok(_) => {}
                    Err(_) => {
                        return Err(CodeIntelError::Lsp(
                            "notification channel closed while awaiting publishDiagnostics"
                                .to_string(),
                        ));
                    }
                }
            }
        };
        tokio::time::timeout(wait_timeout, wait_fut)
            .await
            .map_err(|_| {
                CodeIntelError::Lsp(format!(
                    "timed out waiting {:?} for publishDiagnostics on `{target_uri}`",
                    wait_timeout
                ))
            })?
    }

    /// Cleanly shuts down the LSP session (`shutdown` RPC + `exit` notification + child termination).
    pub async fn shutdown(&self) -> CodeIntelResult<()> {
        let _ = self.transport.request("shutdown", Value::Null).await;
        let _ = self.transport.notify("exit", Value::Null).await;
        self.transport.terminate_child().await;
        Ok(())
    }
}

use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, oneshot};

use crate::code_intel::lsp::framing::{read_lsp_frame, write_lsp_frame};
use crate::code_intel::lsp::protocol::{
    JsonRpcNotification, LspDiagnostic, PublishDiagnosticsParams, RpcId,
};
use crate::code_intel::types::{CodeIntelError, CodeIntelResult};

type PendingMap = HashMap<u64, oneshot::Sender<CodeIntelResult<Value>>>;

/// Full-duplex async JSON-RPC 2.0 multiplexer over LSP stdio or duplex streams.
pub struct LspTransport {
    outbound_tx: mpsc::Sender<Value>,
    next_id: AtomicU64,
    pending: Arc<Mutex<PendingMap>>,
    notifications_tx: broadcast::Sender<JsonRpcNotification>,
    diagnostics_cache: Arc<RwLock<HashMap<String, Vec<LspDiagnostic>>>>,
    child_proc: Mutex<Option<Child>>,
    request_timeout: Duration,
}

impl LspTransport {
    /// Spawns a child language server binary over `stdin`/`stdout` pipes.
    pub fn spawn_stdio(
        program: &str,
        args: &[String],
        working_dir: &Path,
        env_overrides: &[(String, String)],
        request_timeout: Duration,
    ) -> CodeIntelResult<Self> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(working_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        for (k, v) in env_overrides {
            cmd.env(k, v);
        }

        let mut child = cmd.spawn().map_err(|e| {
            CodeIntelError::Lsp(format!("failed spawning LSP server `{program}`: {e}"))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| CodeIntelError::Lsp("failed capturing LSP child stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| CodeIntelError::Lsp("failed capturing LSP child stdout".to_string()))?;

        let transport = Self::from_streams(stdout, stdin, request_timeout);
        *transport
            .child_proc
            .try_lock()
            .expect("fresh mutex unlocked") = Some(child);
        Ok(transport)
    }

    /// Constructs a multiplexer over arbitrary async read/write streams (e.g. `tokio::io::duplex` in tests).
    pub fn from_streams<R, W>(reader: R, mut writer: W, request_timeout: Duration) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Value>(256);
        let (notifications_tx, _) = broadcast::channel::<JsonRpcNotification>(256);
        let pending: Arc<Mutex<PendingMap>> = Arc::new(Mutex::new(HashMap::new()));
        let diagnostics_cache: Arc<RwLock<HashMap<String, Vec<LspDiagnostic>>>> =
            Arc::new(RwLock::new(HashMap::new()));

        // Writer background task
        tokio::spawn(async move {
            while let Some(msg) = outbound_rx.recv().await {
                if write_lsp_frame(&mut writer, &msg).await.is_err() {
                    break;
                }
            }
        });

        // Reader & dispatcher background task
        let pending_reader = Arc::clone(&pending);
        let notif_sender = notifications_tx.clone();
        let diag_store = Arc::clone(&diagnostics_cache);
        let reply_tx = outbound_tx.clone();

        tokio::spawn(async move {
            let mut buf_reader = BufReader::new(reader);
            while let Ok(Some(frame)) = read_lsp_frame(&mut buf_reader).await {
                dispatch_incoming_frame(
                    frame,
                    &pending_reader,
                    &notif_sender,
                    &diag_store,
                    &reply_tx,
                )
                .await;
            }
            // Fail any in-flight requests cleanly when transport closes.
            let mut guard = pending_reader.lock().await;
            for (_, tx) in guard.drain() {
                let _ = tx.send(Err(CodeIntelError::Lsp(
                    "LSP transport closed before response arrived".to_string(),
                )));
            }
        });

        Self {
            outbound_tx,
            next_id: AtomicU64::new(1),
            pending,
            notifications_tx,
            diagnostics_cache,
            child_proc: Mutex::new(None),
            request_timeout,
        }
    }

    pub fn subscribe_notifications(&self) -> broadcast::Receiver<JsonRpcNotification> {
        self.notifications_tx.subscribe()
    }

    pub async fn cached_diagnostics(&self, uri: &str) -> Vec<LspDiagnostic> {
        self.diagnostics_cache
            .read()
            .await
            .get(uri)
            .cloned()
            .unwrap_or_default()
    }

    pub async fn all_cached_diagnostics(&self) -> HashMap<String, Vec<LspDiagnostic>> {
        self.diagnostics_cache.read().await.clone()
    }

    /// Sends a JSON-RPC 2.0 request and awaits its correlated response within `self.request_timeout`.
    pub async fn request(&self, method: &str, params: Value) -> CodeIntelResult<Value> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });

        if let Err(e) = self.outbound_tx.send(payload).await {
            self.pending.lock().await.remove(&id);
            return Err(CodeIntelError::Lsp(format!(
                "LSP writer channel closed sending `{method}`: {e}"
            )));
        }

        match tokio::time::timeout(self.request_timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(CodeIntelError::Lsp(format!(
                "LSP response channel dropped for `{method}` (id={id})"
            ))),
            Err(_) => {
                self.pending.lock().await.remove(&id);
                Err(CodeIntelError::Lsp(format!(
                    "LSP request `{method}` (id={id}) timed out after {:?}",
                    self.request_timeout
                )))
            }
        }
    }

    /// Sends a fire-and-forget JSON-RPC 2.0 notification.
    pub async fn notify(&self, method: &str, params: Value) -> CodeIntelResult<()> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        self.outbound_tx.send(payload).await.map_err(|e| {
            CodeIntelError::Lsp(format!(
                "LSP writer channel closed sending notification `{method}`: {e}"
            ))
        })
    }

    pub async fn terminate_child(&self) {
        if let Some(mut child) = self.child_proc.lock().await.take() {
            let _ = child.kill().await;
        }
    }
}

async fn dispatch_incoming_frame(
    frame: Value,
    pending: &Arc<Mutex<PendingMap>>,
    notif_sender: &broadcast::Sender<JsonRpcNotification>,
    diag_store: &Arc<RwLock<HashMap<String, Vec<LspDiagnostic>>>>,
    reply_tx: &mpsc::Sender<Value>,
) {
    let has_method = frame.get("method").and_then(Value::as_str).is_some();
    let has_id = frame.get("id").is_some() && !frame.get("id").unwrap().is_null();

    if !has_method && has_id {
        // Response to an outbound client request.
        if let Some(req_id) = extract_numeric_id(&frame["id"])
            && let Some(waiter) = pending.lock().await.remove(&req_id)
        {
            if let Some(err_obj) = frame.get("error")
                && !err_obj.is_null()
            {
                let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
                let msg = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown LSP error");
                let _ = waiter.send(Err(CodeIntelError::Lsp(format!(
                    "JSON-RPC error {code}: {msg}"
                ))));
            } else {
                let result = frame.get("result").cloned().unwrap_or(Value::Null);
                let _ = waiter.send(Ok(result));
            }
        }
        return;
    }

    if has_method && has_id {
        // Server-to-client RPC request (e.g. `workspace/configuration`, `client/registerCapability`).
        let method = frame["method"].as_str().unwrap_or("");
        let raw_id = frame["id"].clone();
        let result = match method {
            "workspace/configuration" => {
                let items_len = frame
                    .get("params")
                    .and_then(|p| p.get("items"))
                    .and_then(Value::as_array)
                    .map_or(1, Vec::len);
                Value::Array(vec![Value::Null; items_len])
            }
            "workspace/workspaceFolders" => json!([]),
            _ => Value::Null,
        };
        let _ = reply_tx
            .send(json!({
                "jsonrpc": "2.0",
                "id": raw_id,
                "result": result,
            }))
            .await;
        return;
    }

    if let Some(method) = frame.get("method").and_then(Value::as_str) {
        let params = frame.get("params").cloned();
        if method == "textDocument/publishDiagnostics"
            && let Some(p_val) = params.clone()
            && let Ok(parsed) = serde_json::from_value::<PublishDiagnosticsParams>(p_val)
        {
            diag_store
                .write()
                .await
                .insert(parsed.uri, parsed.diagnostics);
        }
        let _ = notif_sender.send(JsonRpcNotification {
            jsonrpc: "2.0".to_string(),
            method: method.to_string(),
            params,
        });
    }
}

fn extract_numeric_id(val: &Value) -> Option<u64> {
    match serde_json::from_value::<RpcId>(val.clone()).ok()? {
        RpcId::Number(n) => Some(n),
        RpcId::String(s) => s.parse::<u64>().ok(),
    }
}

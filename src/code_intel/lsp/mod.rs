//! Async Language Server Protocol (LSP 3.17) JSON-RPC 2.0 Client & Polyglot Compiler Diagnostics Engine.
//!
//! Provides Content-Length framed async JSON-RPC 2.0 transport, document-versioned `LspClient`
//! (`initialize`, `didOpen`/`didChange`, `definition`, `references`, `hover`, `documentSymbol`,
//! `workspace/symbol`, `codeAction`, `publishDiagnostics`), and structured compiler/test parsers
//! for `cargo`/`rustc`, `pytest`, `go test`, `tsc`, and `eslint`.

pub mod client;
pub mod diag_model;
pub mod framing;
pub mod parse_cargo;
pub mod parse_pytest_go;
pub mod parse_ts_eslint;
pub mod protocol;
pub mod transport;

pub use client::LspClient;
pub use diag_model::{
    BuildCheckReport, DiagLevel, DiagTool, ParsedTestFailure, ReplacementEdit, StructuredDiagnostic,
};
pub use framing::{MAX_LSP_FRAME_BYTES, read_lsp_frame, write_lsp_frame};
pub use parse_cargo::parse_cargo_output;
pub use parse_pytest_go::{parse_go_test_output, parse_pytest_output};
pub use parse_ts_eslint::{parse_eslint_output, parse_tsc_output, strip_ansi_escapes};
pub use protocol::{
    CodeActionOrCommand, DocumentSymbolResponse, GotoDefinitionResponse, HoverContents,
    InitializeResult, JsonRpcErrorObj, JsonRpcNotification, JsonRpcRequest, JsonRpcResponse,
    LspCodeAction, LspCommand, LspDiagnostic, LspDiagnosticSeverity, LspDocumentSymbol, LspHover,
    LspLocation, LspLocationLink, LspPosition, LspRange, LspSymbolInformation, LspTextEdit,
    LspWorkspaceEdit, MarkedStringItem, MarkupContent, PublishDiagnosticsParams, RpcId,
    file_path_to_uri, uri_to_file_path,
};
pub use transport::LspTransport;

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use serde_json::{Value, json};
    use tokio::io::BufReader;

    use super::*;
    use crate::code_intel::types::{Language, LineIndex};

    #[test]
    fn test_utf16_position_and_file_uri_roundtrip() {
        let src = "let emoji = \"🚀\";\nfn target() {}\n";
        let idx = LineIndex::new(src);
        // `🚀` is 1 Unicode scalar char (4 UTF-8 bytes, 2 UTF-16 surrogate code units).
        // Closing quote `"` is at 1-indexed char col 15, which is 0-indexed UTF-16 col 15 (13 ASCII + 2 UTF-16 units).
        let pos = LspPosition::from_one_indexed_utf8(1, 15, &idx, src);
        assert_eq!(pos, LspPosition::new(0, 15));
        assert_eq!(pos.to_one_indexed_utf8(&idx, src), (1, 15));

        let path = Path::new("/tmp/my workspace/src/main.rs");
        let uri = file_path_to_uri(path);
        assert_eq!(uri, "file:///tmp/my%20workspace/src/main.rs");
        assert_eq!(uri_to_file_path(&uri).as_deref(), Some(path));
    }

    #[tokio::test]
    async fn test_async_lsp_client_full_rpc_and_publish_diagnostics_over_duplex() {
        let (client_stream, server_stream) = tokio::io::duplex(65_536);
        let (c_read, c_write) = tokio::io::split(client_stream);
        let (s_read, mut s_write) = tokio::io::split(server_stream);

        // Spawn an in-process mock LSP 3.17 server over the duplex stream.
        let server_task = tokio::spawn(async move {
            let mut reader = BufReader::new(s_read);
            while let Ok(Some(msg)) = read_lsp_frame(&mut reader).await {
                let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
                let id = msg.get("id").cloned();

                match method {
                    "initialize" => {
                        write_lsp_frame(
                            &mut s_write,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "capabilities": {
                                        "hoverProvider": true,
                                        "definitionProvider": true,
                                        "referencesProvider": true,
                                        "documentSymbolProvider": true,
                                        "workspaceSymbolProvider": true,
                                        "codeActionProvider": true
                                    }
                                }
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "textDocument/didOpen" => {
                        let uri = msg["params"]["textDocument"]["uri"].as_str().unwrap();
                        // Push an async publishDiagnostics notification to the client!
                        write_lsp_frame(
                            &mut s_write,
                            &json!({
                                "jsonrpc": "2.0",
                                "method": "textDocument/publishDiagnostics",
                                "params": {
                                    "uri": uri,
                                    "diagnostics": [{
                                        "range": {
                                            "start": { "line": 1, "character": 4 },
                                            "end": { "line": 1, "character": 9 }
                                        },
                                        "severity": 1,
                                        "code": "E0425",
                                        "message": "cannot find value `ghost` in this scope"
                                    }]
                                }
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "textDocument/definition" => {
                        write_lsp_frame(
                            &mut s_write,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "uri": "file:///workspace/src/lib.rs",
                                    "range": {
                                        "start": { "line": 0, "character": 0 },
                                        "end": { "line": 0, "character": 10 }
                                    }
                                }
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "textDocument/references" => {
                        write_lsp_frame(
                            &mut s_write,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": [{
                                    "uri": "file:///workspace/src/lib.rs",
                                    "range": {
                                        "start": { "line": 3, "character": 4 },
                                        "end": { "line": 3, "character": 10 }
                                    }
                                }]
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "textDocument/hover" => {
                        write_lsp_frame(
                            &mut s_write,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "contents": {
                                        "kind": "markdown",
                                        "value": "```rust\npub fn compute() -> usize\n```"
                                    }
                                }
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "textDocument/documentSymbol" => {
                        write_lsp_frame(
                            &mut s_write,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": [{
                                    "name": "compute",
                                    "kind": 12,
                                    "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 2, "character": 1 } },
                                    "selectionRange": { "start": { "line": 0, "character": 7 }, "end": { "line": 0, "character": 14 } }
                                }]
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "workspace/symbol" => {
                        write_lsp_frame(
                            &mut s_write,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": [{
                                    "name": "GlobalEngine",
                                    "kind": 23,
                                    "location": {
                                        "uri": "file:///workspace/src/engine.rs",
                                        "range": { "start": { "line": 5, "character": 0 }, "end": { "line": 9, "character": 1 } }
                                    }
                                }]
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "textDocument/codeAction" => {
                        write_lsp_frame(
                            &mut s_write,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": [{
                                    "title": "Import `crate::ghost`",
                                    "kind": "quickfix",
                                    "isPreferred": true
                                }]
                            }),
                        )
                        .await
                        .unwrap();
                    }
                    "shutdown" => {
                        write_lsp_frame(
                            &mut s_write,
                            &json!({ "jsonrpc": "2.0", "id": id, "result": null }),
                        )
                        .await
                        .unwrap();
                    }
                    "exit" => break,
                    _ => {}
                }
            }
        });

        let transport = LspTransport::from_streams(c_read, c_write, Duration::from_secs(5));
        let client = LspClient::new(transport);

        let init = client
            .initialize(Path::new("/workspace"), None)
            .await
            .unwrap();
        assert_eq!(init.capabilities["hoverProvider"], json!(true));

        let file = Path::new("/workspace/src/lib.rs");
        let code = "pub fn compute() -> usize {\n    ghost\n}\n";
        let diags = client_wait_helper(&client, file, code).await;
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].code_string().as_deref(), Some("E0425"));

        let defs = client.goto_definition(file, 1, 8, code).await.unwrap();
        assert_eq!(defs.len(), 1);

        let refs = client.find_references(file, 1, 8, code, true).await.unwrap();
        assert_eq!(refs.len(), 1);

        let hover = client.hover(file, 1, 8, code).await.unwrap().unwrap();
        assert!(hover.contents.to_markdown().contains("pub fn compute()"));

        let doc_syms = client.document_symbols(file).await.unwrap().unwrap();
        assert!(matches!(doc_syms, DocumentSymbolResponse::Hierarchical(v) if v[0].name == "compute"));

        let ws_syms = client.workspace_symbols("Global").await.unwrap();
        assert_eq!(ws_syms[0].name, "GlobalEngine");

        let actions = client
            .code_actions(file, LspRange::default(), &diags)
            .await
            .unwrap();
        assert!(matches!(&actions[0], CodeActionOrCommand::Action(a) if a.title.contains("Import")));

        client.shutdown().await.unwrap();
        server_task.await.unwrap();
    }

    async fn client_wait_helper(
        client: &LspClient,
        file: &Path,
        code: &str,
    ) -> Vec<LspDiagnostic> {
        let mut rx = client.transport().subscribe_notifications();
        client.did_open(file, Language::Rust, code).await.unwrap();
        while let Ok(notif) = rx.recv().await {
            if notif.method == "textDocument/publishDiagnostics" {
                break;
            }
        }
        client.published_diagnostics(file).await
    }

    #[test]
    fn test_polyglot_compiler_and_test_diagnostic_parsers() {
        let cargo_ndjson = r#"{"reason":"compiler-message","message":{"message":"mismatched types","code":{"code":"E0308"},"level":"error","spans":[{"file_name":"src/lib.rs","line_start":14,"line_end":14,"column_start":12,"column_end":17,"is_primary":true,"label":"expected `usize`, found `&str`"}],"children":[{"message":"try parsing the string","level":"help","spans":[{"file_name":"src/lib.rs","line_start":14,"line_end":14,"column_start":12,"column_end":17,"suggested_replacement":"\"42\".parse().unwrap()","suggestion_applicability":"MachineApplicable"}]}]}}
---- engine::tests::test_retry stdout ----
thread 'engine::tests::test_retry' panicked at src/engine.rs:88:9:
assertion `left == right` failed
test result: FAILED. 9 passed; 1 failed; 0 ignored
"#;
        let cargo_rep = parse_cargo_output(cargo_ndjson);
        assert_eq!(cargo_rep.error_count(), 1);
        assert_eq!(cargo_rep.diagnostics[0].code.as_deref(), Some("E0308"));
        assert_eq!(cargo_rep.diagnostics[0].suggestions.len(), 1);
        assert_eq!(cargo_rep.passed_tests, 9);
        assert_eq!(cargo_rep.failed_tests, 1);
        assert_eq!(cargo_rep.test_failures[0].line, Some(88));

        let pytest_out = "\
============================= FAILURES =============================
___________________________ test_token_budget ______________________
tests/test_map.py:33: in test_token_budget
    assert tokens <= 100
E   AssertionError: assert 142 <= 100
===================== 1 failed, 7 passed in 0.18s ==================
";
        let py_rep = parse_pytest_output(pytest_out);
        assert_eq!(py_rep.passed_tests, 7);
        assert_eq!(py_rep.failed_tests, 1);
        assert_eq!(py_rep.test_failures[0].test_name, "test_token_budget");
        assert_eq!(
            py_rep.test_failures[0].file_path.as_deref(),
            Some("tests/test_map.py")
        );

        let go_out = r#"{"Action":"output","Package":"acme/pkg","Test":"TestCache","Output":"    cache_test.go:51: stale entry\n"}
{"Action":"fail","Package":"acme/pkg","Test":"TestCache","Elapsed":0.02}
{"Action":"pass","Package":"acme/pkg","Test":"TestHit","Elapsed":0.01}
pkg/broken.go:19:6: undefined: NewPool
"#;
        let go_rep = parse_go_test_output(go_out);
        assert_eq!(go_rep.passed_tests, 1);
        assert_eq!(go_rep.failed_tests, 1);
        assert_eq!(go_rep.test_failures[0].line, Some(51));
        assert_eq!(go_rep.error_count(), 1);

        let tsc_out = "src/view.tsx(22,15): error TS2339: Property 'missing' does not exist on type 'Props'.\n  Check component signature.\n";
        let tsc_rep = parse_tsc_output(tsc_out);
        assert_eq!(tsc_rep.error_count(), 1);
        assert_eq!(tsc_rep.diagnostics[0].code.as_deref(), Some("TS2339"));
        assert_eq!(tsc_rep.diagnostics[0].notes.len(), 1);

        let eslint_json = r#"[{"filePath":"/app/src/index.ts","messages":[{"ruleId":"no-debugger","severity":2,"message":"Unexpected 'debugger' statement.","line":8,"column":3,"fix":{"range":[100,109],"text":""}}]}]"#;
        let eslint_rep = parse_eslint_output(eslint_json);
        assert_eq!(eslint_rep.error_count(), 1);
        assert_eq!(
            eslint_rep.diagnostics[0].code.as_deref(),
            Some("no-debugger")
        );
        assert_eq!(eslint_rep.diagnostics[0].suggestions.len(), 1);
    }
}

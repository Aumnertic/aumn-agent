use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::code_intel::types::{CodeIntelError, CodeIntelResult};

/// Hard upper bound (32 MiB) on single LSP JSON-RPC payload size to guard against malformed headers.
pub const MAX_LSP_FRAME_BYTES: usize = 32 * 1024 * 1024;

/// Reads a single `Content-Length: N\r\n\r\n<JSON>` frame from an async buffered reader.
/// Returns `Ok(None)` on clean EOF before any header bytes are read.
pub async fn read_lsp_frame<R>(reader: &mut R) -> CodeIntelResult<Option<Value>>
where
    R: AsyncBufRead + Unpin,
{
    let mut content_length: Option<usize> = None;
    let mut saw_any_header_line = false;
    let mut line_buf = String::new();

    loop {
        line_buf.clear();
        let n = reader
            .read_line(&mut line_buf)
            .await
            .map_err(|e| CodeIntelError::Lsp(format!("failed reading LSP header line: {e}")))?;

        if n == 0 {
            if !saw_any_header_line && content_length.is_none() {
                return Ok(None);
            }
            return Err(CodeIntelError::Lsp(
                "unexpected EOF inside LSP frame headers".to_string(),
            ));
        }

        let trimmed = line_buf.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if content_length.is_some() {
                break;
            }
            // Ignore leading blank lines between frames.
            continue;
        }

        saw_any_header_line = true;
        if let Some((name, val)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("Content-Length") {
                let parsed = val.trim().parse::<usize>().map_err(|_| {
                    CodeIntelError::Lsp(format!("invalid Content-Length value: `{}`", val.trim()))
                })?;
                if parsed > MAX_LSP_FRAME_BYTES {
                    return Err(CodeIntelError::Lsp(format!(
                        "LSP frame size {parsed} exceeds maximum {MAX_LSP_FRAME_BYTES} bytes"
                    )));
                }
                content_length = Some(parsed);
            }
        }
    }

    let len = content_length.ok_or_else(|| {
        CodeIntelError::Lsp("missing Content-Length header in LSP frame".to_string())
    })?;

    let mut payload = vec![0u8; len];
    reader
        .read_exact(&mut payload)
        .await
        .map_err(|e| CodeIntelError::Lsp(format!("failed reading {len}-byte LSP body: {e}")))?;

    let parsed: Value = serde_json::from_slice(&payload).map_err(|e| {
        CodeIntelError::Lsp(format!("invalid JSON in LSP frame payload: {e}"))
    })?;
    Ok(Some(parsed))
}

/// Serializes `message` as JSON and writes a `Content-Length` framed LSP packet to `writer`.
pub async fn write_lsp_frame<W>(writer: &mut W, message: &Value) -> CodeIntelResult<()>
where
    W: AsyncWrite + Unpin,
{
    let body = serde_json::to_vec(message)
        .map_err(|e| CodeIntelError::Lsp(format!("failed serializing LSP JSON message: {e}")))?;
    if body.len() > MAX_LSP_FRAME_BYTES {
        return Err(CodeIntelError::Lsp(format!(
            "outbound LSP payload ({} bytes) exceeds limit",
            body.len()
        )));
    }
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer
        .write_all(header.as_bytes())
        .await
        .map_err(|e| CodeIntelError::Lsp(format!("failed writing LSP frame header: {e}")))?;
    writer
        .write_all(&body)
        .await
        .map_err(|e| CodeIntelError::Lsp(format!("failed writing LSP frame body: {e}")))?;
    writer
        .flush()
        .await
        .map_err(|e| CodeIntelError::Lsp(format!("failed flushing LSP transport stream: {e}")))?;
    Ok(())
}

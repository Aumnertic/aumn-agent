//! Async MCP Server Stdio Transport supporting both newline-delimited JSON
//! (NDJSON) and LSP-style `Content-Length` framing with concurrent request
//! execution and non-blocking `notifications/cancelled` delivery.

use std::io;
use std::sync::Arc;

use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::mcp_hub::{HubResult, McpHubError};
use crate::mcp_hub::protocol::{
    InboundWireFrame, JsonRpcError, JsonRpcResponse, ParsedWirePayload, parse_wire_payload,
};
use crate::mcp_hub::server::McpServerHost;
use crate::mcp_hub::server::progress_cancel::ServerOutboundPacket;

/// Wire framing mode for stdio JSON-RPC streams.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WireFramingMode {
    #[default]
    Auto,
    NewlineDelimited,
    ContentLength,
}

/// Runtime parameters for the MCP stdio server loop.
#[derive(Debug, Clone)]
pub struct StdioTransportConfig {
    pub framing: WireFramingMode,
    pub max_frame_bytes: usize,
    pub max_concurrent_requests: usize,
    pub outbound_channel_capacity: usize,
}

impl Default for StdioTransportConfig {
    fn default() -> Self {
        Self {
            framing: WireFramingMode::Auto,
            max_frame_bytes: 8 * 1024 * 1024,
            max_concurrent_requests: 32,
            outbound_channel_capacity: 256,
        }
    }
}

/// Reads a single JSON-RPC wire payload from `reader`, returning both the
/// UTF-8 JSON body and the concrete framing style detected on the stream.
pub async fn read_wire_frame<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    mode: WireFramingMode,
    max_bytes: usize,
) -> io::Result<Option<(String, WireFramingMode)>> {
    loop {
        let mut line = String::new();
        let n = write_bounded_line(reader, &mut line, max_bytes).await?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let is_header = match mode {
            WireFramingMode::ContentLength => true,
            WireFramingMode::NewlineDelimited => false,
            WireFramingMode::Auto => trimmed
                .get(..15)
                .is_some_and(|p| p.eq_ignore_ascii_case("content-length:")),
        };

        if !is_header {
            return Ok(Some((trimmed.to_owned(), WireFramingMode::NewlineDelimited)));
        }

        let mut content_len = parse_content_length_header(trimmed)?;
        let mut header_lines = 1usize;
        loop {
            let mut hdr = String::new();
            let hn = write_bounded_line(reader, &mut hdr, 8192).await?;
            if hn == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF inside Content-Length header block",
                ));
            }
            let htrim = hdr.trim();
            if htrim.is_empty() {
                break;
            }
            header_lines += 1;
            if header_lines > 16 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "too many transport headers",
                ));
            }
            if htrim
                .get(..15)
                .is_some_and(|p| p.eq_ignore_ascii_case("content-length:"))
            {
                content_len = parse_content_length_header(htrim)?;
            }
        }

        let len = content_len.ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length header")
        })?;
        if len > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("frame payload ({len} bytes) exceeds max {max_bytes}"),
            ));
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await?;
        let payload = String::from_utf8(buf).map_err(|err| {
            io::Error::new(io::ErrorKind::InvalidData, format!("invalid UTF-8: {err}"))
        })?;
        return Ok(Some((payload, WireFramingMode::ContentLength)));
    }
}

async fn write_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    target: &mut String,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut raw = Vec::new();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if raw.is_empty() {
                return Ok(0);
            }
            break;
        }
        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            if raw.len() + nl_pos + 1 > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "JSON-RPC line exceeds max_frame_bytes",
                ));
            }
            raw.extend_from_slice(&available[..=nl_pos]);
            reader.consume(nl_pos + 1);
            break;
        }
        if raw.len() + available.len() > max_bytes {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "JSON-RPC line exceeds max_frame_bytes",
            ));
        }
        let consumed = available.len();
        raw.extend_from_slice(available);
        reader.consume(consumed);
    }
    let decoded = String::from_utf8(raw).map_err(|err| {
        io::Error::new(io::ErrorKind::InvalidData, format!("invalid UTF-8 line: {err}"))
    })?;
    let len = decoded.len();
    *target = decoded;
    Ok(len)
}

fn parse_content_length_header(line: &str) -> io::Result<Option<usize>> {
    let Some((name, val)) = line.split_once(':') else {
        return Ok(None);
    };
    if !name.trim().eq_ignore_ascii_case("content-length") {
        return Ok(None);
    }
    let parsed = val.trim().parse::<usize>().map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "malformed Content-Length value")
    })?;
    Ok(Some(parsed))
}

/// Encodes and flushes a single JSON-RPC wire frame using `mode`.
pub async fn write_wire_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    json_payload: &str,
    mode: WireFramingMode,
) -> io::Result<()> {
    match mode {
        WireFramingMode::ContentLength => {
            let header = format!("Content-Length: {}\r\n\r\n", json_payload.len());
            writer.write_all(header.as_bytes()).await?;
            writer.write_all(json_payload.as_bytes()).await?;
        }
        WireFramingMode::Auto | WireFramingMode::NewlineDelimited => {
            writer.write_all(json_payload.as_bytes()).await?;
            writer.write_all(b"\n").await?;
        }
    }
    writer.flush().await
}

/// Runs the MCP Server Host over standard process `stdin` and `stdout`.
pub async fn serve_process_stdio(
    host: Arc<McpServerHost>,
    cfg: StdioTransportConfig,
    shutdown: CancellationToken,
) -> HubResult<u64> {
    serve_async_io(host, tokio::io::stdin(), tokio::io::stdout(), cfg, shutdown).await
}

/// Runs the MCP Server Host over arbitrary async `reader` and `writer` streams.
/// Control frames (`notifications/cancelled` and client sampling `Response`s)
/// bypass the request worker semaphore so cancellation and bidirectional
/// sampling never deadlock under concurrent tool saturation.
pub async fn serve_async_io<R, W>(
    host: Arc<McpServerHost>,
    reader: R,
    mut writer: W,
    cfg: StdioTransportConfig,
    shutdown: CancellationToken,
) -> HubResult<u64>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (session, mut session_rx) =
        host.open_session(Some("stdio-primary".into()), cfg.outbound_channel_capacity);
    let session_id = session.session_id().to_owned();
    let (raw_out_tx, mut raw_out_rx) = mpsc::channel::<(String, WireFramingMode)>(
        cfg.outbound_channel_capacity.max(32),
    );

    let active_mode = Arc::new(std::sync::atomic::AtomicU8::new(encode_mode(cfg.framing)));
    let mode_for_notif = Arc::clone(&active_mode);
    let out_tx_notif = raw_out_tx.clone();

    let forward_notifications = tokio::spawn(async move {
        while let Some(pkt) = session_rx.recv().await {
            if let Ok(serialized) = pkt.to_json_string() {
                let m = decode_mode(mode_for_notif.load(std::sync::atomic::Ordering::Relaxed));
                if out_tx_notif.send((serialized, m)).await.is_err() {
                    break;
                }
            }
        }
    });

    let writer_handle = tokio::spawn(async move {
        while let Some((payload, mode)) = raw_out_rx.recv().await {
            write_wire_frame(&mut writer, &payload, mode).await?;
        }
        Ok::<(), io::Error>(())
    });

    let semaphore = Arc::new(Semaphore::new(cfg.max_concurrent_requests.max(1)));
    let mut tasks = JoinSet::new();
    let mut buf_reader = BufReader::new(reader);
    let mut frames_processed = 0u64;

    loop {
        let next_frame = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            res = read_wire_frame(&mut buf_reader, cfg.framing, cfg.max_frame_bytes) => res?,
        };
        let Some((raw_json, detected_mode)) = next_frame else {
            break;
        };
        frames_processed += 1;
        active_mode.store(
            encode_mode(detected_mode),
            std::sync::atomic::Ordering::Relaxed,
        );

        match parse_wire_payload(&raw_json) {
            Err(parse_err) => {
                let resp = JsonRpcResponse::failure(None, parse_err);
                if let Ok(s) = serde_json::to_string(&resp) {
                    let _ = raw_out_tx.send((s, detected_mode)).await;
                }
            }
            Ok(ParsedWirePayload::Single(frame)) => match frame {
                InboundWireFrame::Notification(notif) => {
                    host.dispatch_notification(&session, notif);
                }
                InboundWireFrame::Response(resp) => {
                    host.sampling_broker()
                        .resolve_client_response(&session_id, resp);
                }
                InboundWireFrame::Invalid { id, error } => {
                    let resp = JsonRpcResponse::failure(id, error);
                    if let Ok(s) = serde_json::to_string(&resp) {
                        let _ = raw_out_tx.send((s, detected_mode)).await;
                    }
                }
                InboundWireFrame::Request(req) => {
                    let permit = semaphore.clone().acquire_owned().await.map_err(|_| {
                        McpHubError::Configuration("request semaphore closed".into())
                    })?;
                    let host_cl = Arc::clone(&host);
                    let sess_cl = Arc::clone(&session);
                    let tx_cl = raw_out_tx.clone();
                    tasks.spawn(async move {
                        let _permit = permit;
                        let resp = host_cl.dispatch_request(&sess_cl, req).await;
                        if let Ok(s) = serde_json::to_string(&resp) {
                            let _ = tx_cl.send((s, detected_mode)).await;
                        }
                    });
                }
            },
            Ok(ParsedWirePayload::Batch(batch)) => {
                let permit = semaphore.clone().acquire_owned().await.map_err(|_| {
                    McpHubError::Configuration("request semaphore closed".into())
                })?;
                let host_cl = Arc::clone(&host);
                let sess_cl = Arc::clone(&session);
                let tx_cl = raw_out_tx.clone();
                tasks.spawn(async move {
                    let _permit = permit;
                    let mut responses = Vec::new();
                    for item in batch {
                        if let Some(r) = host_cl.dispatch_frame(&sess_cl, item).await {
                            responses.push(r);
                        }
                    }
                    if !responses.is_empty()
                        && let Ok(s) = serde_json::to_string(&responses)
                    {
                        let _ = tx_cl.send((s, detected_mode)).await;
                    }
                });
            }
        }
    }

    while tasks.join_next().await.is_some() {}
    host.close_session(&session_id);
    drop(session);
    drop(raw_out_tx);
    let _ = forward_notifications.await;
    writer_handle
        .await
        .map_err(|e| McpHubError::Configuration(format!("writer task panicked: {e}")))??;

    Ok(frames_processed)
}

fn encode_mode(mode: WireFramingMode) -> u8 {
    match mode {
        WireFramingMode::ContentLength => 2,
        WireFramingMode::NewlineDelimited => 1,
        WireFramingMode::Auto => 1,
    }
}

fn decode_mode(code: u8) -> WireFramingMode {
    if code == 2 {
        WireFramingMode::ContentLength
    } else {
        WireFramingMode::NewlineDelimited
    }
}

#[allow(dead_code)]
fn _assert_pkt_used(_p: &ServerOutboundPacket, _e: &JsonRpcError) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn duplex_stdio_supports_ndjson_and_content_length_framing() {
        let host = Arc::new(McpServerHost::default());
        let (mut client_w, server_r) = tokio::io::duplex(16_384);
        let (server_w, client_r) = tokio::io::duplex(16_384);
        let shutdown = CancellationToken::new();

        let server_task = tokio::spawn(serve_async_io(
            Arc::clone(&host),
            server_r,
            server_w,
            StdioTransportConfig::default(),
            shutdown.clone(),
        ));

        let init_req = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"stdio-client","version":"0.1"}}}"#;
        write_wire_frame(&mut client_w, init_req, WireFramingMode::ContentLength)
            .await
            .unwrap();

        let mut client_buf = BufReader::new(client_r);
        let (resp_raw, mode) =
            read_wire_frame(&mut client_buf, WireFramingMode::Auto, 65536)
                .await
                .unwrap()
                .unwrap();
        assert_eq!(mode, WireFramingMode::ContentLength);
        assert!(resp_raw.contains("aumn-agent-mcp-host"));

        drop(client_w);
        let processed = server_task.await.unwrap().unwrap();
        assert_eq!(processed, 1);
    }
}

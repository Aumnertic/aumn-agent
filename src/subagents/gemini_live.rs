use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use rig_core::driver::{Exchange, Opened, Opening, Transport};
use rig_core::http_client::{DynHttpClient, HeaderValue, NoBody, Request};
use rig_core::providers::gemini::completion::GenerateContent;
use rig_core::wire::{Body, Encoded, WireFrame};
use rig_core::ws_client::{
    BoxedWebSocketConnection, ConnectOptions, Frame, WebSocketClientExt, websocket_url,
};
use rig_tungstenite::TungsteniteClient;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tracing::warn;

const LIVE_PATH: &str =
    "/ws/google.ai.generativelanguage.v1beta.GenerativeService.BidiGenerateContent";
const SETUP_TIMEOUT: Duration = Duration::from_secs(3);
const TURN_TIMEOUT: Duration = Duration::from_secs(20);
const API_KEY: &str = "x-goog-api-key";
const MAX_TURN_BYTES: usize = 4 * 1024 * 1024;

/// A small cache of reusable sessions, published only after a complete response.
#[derive(Clone, Default)]
pub(super) struct LiveSessions(Arc<Mutex<Vec<LiveSession>>>);

/// Reuses Rig's GenerateContent wire and decoder. Only the way the encoded
/// request travels changes, so a fallback preserves its entire REST payload.
#[derive(Clone)]
pub(super) struct GeminiLiveWs {
    rest: DynHttpClient,
    url: Option<String>,
    sessions: LiveSessions,
}

impl GeminiLiveWs {
    pub(super) fn new(
        rest: DynHttpClient,
        base_url: &str,
        ws_override: Option<&str>,
        sessions: LiveSessions,
    ) -> Self {
        let url = ws_override
            .map(str::to_owned)
            .or_else(|| websocket_url(base_url, LIVE_PATH).ok())
            .and_then(|value| reqwest::Url::parse(&value).ok())
            .filter(|url| {
                matches!(url.scheme(), "ws" | "wss")
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && url.username().is_empty()
                    && url.password().is_none()
            })
            .map(|url| url.to_string());
        Self {
            rest,
            url,
            sessions,
        }
    }

    async fn complete(&self, request: &Encoded) -> Result<Value> {
        let url = self.url.as_deref().context("invalid Live endpoint")?;
        let Body::Bytes(body) = request.request.body() else {
            bail!("unsupported Live request body");
        };
        let body: Value = serde_json::from_slice(body)?;
        ensure!(
            body.get("cachedContent").is_none_or(Value::is_null),
            "Live does not accept this cache handle"
        );
        let history = body["contents"]
            .as_array()
            .context("Live request lacks contents")?;
        ensure!(
            !history.is_empty()
                && (body["generationConfig"].is_null() || body["generationConfig"].is_object()),
            "invalid Live request"
        );
        let path = request.request.uri().path();
        let (model, _) = path
            .rsplit_once("/models/")
            .and_then(|(_, route)| route.split_once(':'))
            .context("Live request lacks a model")?;
        let mut setup = json!({"model": format!("models/{model}")});
        for key in ["systemInstruction", "tools", "generationConfig"] {
            if let Some(value) = body.get(key).filter(|value| !value.is_null()) {
                setup[key] = value.clone();
            }
        }
        if setup["generationConfig"]["responseModalities"].is_null() {
            setup["generationConfig"]["responseModalities"] = json!(["TEXT"]);
        }

        let key = request
            .request
            .headers()
            .get(API_KEY)
            .context("missing Live authentication")?;
        let mut cache = self.sessions.0.lock().await;
        let matching = cache.iter().position(|session| {
            session.setup == setup
                && session.key == key
                && history.len() > session.history.len()
                && history.starts_with(&session.history)
        });
        let mut session = if let Some(index) = matching {
            cache.remove(index)
        } else {
            tokio::time::timeout(SETUP_TIMEOUT, LiveSession::open(url, key, setup)).await??
        };

        let delta = &history[session.history.len()..];
        let message = if session.pending.is_empty() {
            json!({"clientContent": {"turns": delta, "turnComplete": true}})
        } else {
            session.tool_response(delta)?
        };
        let reply = tokio::time::timeout(TURN_TIMEOUT, session.turn(message, model)).await??;
        session.history.clone_from(history);
        session
            .history
            .push(reply["candidates"][0]["content"].clone());
        // Keep a separate warm slot for a report or a second chat. The exact
        // setup and history match prevents context from crossing sessions.
        cache.push(session);
        if cache.len() > 2 {
            cache.remove(0);
        }
        Ok(reply)
    }
}

impl Transport<GenerateContent> for GeminiLiveWs {
    fn send(&self, payload: Encoded, exchange: Exchange) -> Opening<WireFrame> {
        let transport = self.clone();
        Opening::new(async move {
            let response =
                tokio::time::timeout(SETUP_TIMEOUT + TURN_TIMEOUT, transport.complete(&payload))
                    .await;
            if let Ok(Ok(reply)) = response {
                let frame = WireFrame::Bytes(reply.to_string().into_bytes());
                return Ok(Opened::new(futures::stream::iter([Ok(frame)])));
            }
            // Upgrade responses and errors can contain server-controlled data.
            warn!("Gemini Live request failed, falling back to GenerateContent");
            <DynHttpClient as Transport<GenerateContent>>::send(&transport.rest, payload, exchange)
                .await
        })
    }
}

struct LiveSession {
    socket: BoxedWebSocketConnection,
    setup: Value,
    key: HeaderValue,
    history: Vec<Value>,
    pending: Vec<LiveCall>,
}

struct LiveCall {
    name: String,
    id: String,
}

impl LiveSession {
    async fn open(url: &str, key: &HeaderValue, setup: Value) -> Result<Self> {
        let mut key = key.clone();
        key.set_sensitive(true);
        let request = Request::builder()
            .uri(url)
            .header(API_KEY, key.clone())
            .body(NoBody)?;
        let mut socket = TungsteniteClient::new()
            .connect(
                request,
                ConnectOptions::new().with_timeout(Some(SETUP_TIMEOUT)),
            )
            .await?;
        socket
            .send(Frame::Text(json!({"setup": setup}).to_string()))
            .await?;
        let mut remaining = MAX_TURN_BYTES;
        loop {
            let reply = next_message(&mut socket, &mut remaining).await?;
            if reply
                .get("setupComplete")
                .is_some_and(|value| !value.is_null())
            {
                break;
            }
        }
        Ok(Self {
            socket,
            setup,
            key,
            history: Vec::new(),
            pending: Vec::new(),
        })
    }

    fn tool_response(&self, delta: &[Value]) -> Result<Value> {
        let [turn] = delta else {
            bail!("missing Live tool response turn");
        };
        let parts = turn["parts"]
            .as_array()
            .context("missing Live tool response parts")?;
        let mut seen = Vec::new();
        let mut responses = Vec::new();
        for part in parts {
            let mut response = part["functionResponse"]
                .as_object()
                .cloned()
                .context("expected a Live function response")?;
            let name = response
                .get("name")
                .and_then(Value::as_str)
                .context("missing tool name")?;
            let id = response.get("id").and_then(Value::as_str);
            let mut matches = self
                .pending
                .iter()
                .filter(|call| call.name == name && id.is_none_or(|id| id == call.id));
            let call = matches
                .next()
                .context("Live tool response references an unknown call")?;
            ensure!(
                matches.next().is_none() && !seen.contains(&call.id),
                "ambiguous Live tool response"
            );
            seen.push(call.id.clone());
            response.insert("id".into(), json!(call.id));
            responses.push(response);
        }
        ensure!(
            seen.len() == self.pending.len(),
            "incomplete Live tool response"
        );
        Ok(json!({"toolResponse": {"functionResponses": responses}}))
    }

    async fn turn(&mut self, message: Value, model: &str) -> Result<Value> {
        self.socket.send(Frame::Text(message.to_string())).await?;
        self.pending.clear();
        let mut parts = Vec::new();
        let mut usage = None;
        let mut remaining = MAX_TURN_BYTES;
        loop {
            let mut event = next_message(&mut self.socket, &mut remaining).await?;
            if let Some(metadata) = event.get_mut("usageMetadata") {
                usage = Some(metadata.take());
            }
            let server = &mut event["serverContent"];
            ensure!(server["interrupted"] != true, "Live turn was interrupted");
            if let Some(items) = server
                .pointer_mut("/modelTurn/parts")
                .and_then(Value::as_array_mut)
            {
                for item in items.drain(..) {
                    append_part(&mut parts, item);
                }
            }
            if let Some(calls) = event
                .pointer("/toolCall/functionCalls")
                .and_then(Value::as_array)
            {
                for call in calls {
                    let name = call["name"]
                        .as_str()
                        .filter(|name| !name.is_empty())
                        .context("missing Live tool name")?;
                    let id = call["id"]
                        .as_str()
                        .filter(|id| !id.is_empty())
                        .context("missing Live tool ID")?;
                    self.pending.push(LiveCall {
                        name: name.into(),
                        id: id.into(),
                    });
                    let part = json!({"functionCall": call});
                    if !parts.contains(&part) {
                        parts.push(part);
                    }
                }
                break;
            }
            if event["serverContent"]["turnComplete"] == true {
                break;
            }
        }
        ensure!(
            parts
                .iter()
                .any(|part| (part["text"].is_string() && part["thought"] != true)
                    || part["functionCall"].is_object()),
            "Live turn produced no supported response"
        );
        let mut reply = json!({
            "modelVersion": model,
            "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": "STOP"}],
        });
        if let Some(usage) = usage {
            reply["usageMetadata"] = usage;
        }
        Ok(reply)
    }
}

fn append_part(parts: &mut Vec<Value>, part: Value) {
    let only_text = |value: &Value| {
        value.as_object().is_some_and(|object| object.len() == 1) && value["text"].is_string()
    };
    if only_text(&part)
        && let Some(previous) = parts.last_mut().filter(|previous| only_text(previous))
    {
        let joined = format!(
            "{}{}",
            previous["text"].as_str().unwrap_or_default(),
            part["text"].as_str().unwrap_or_default()
        );
        previous["text"] = Value::String(joined);
    } else {
        parts.push(part);
    }
}

async fn next_message(
    socket: &mut BoxedWebSocketConnection,
    remaining: &mut usize,
) -> Result<Value> {
    loop {
        let data = match socket.recv().await? {
            Some(Frame::Text(text)) => bytes::Bytes::from(text),
            Some(Frame::Binary(bytes)) => bytes,
            Some(Frame::Ping(bytes)) => {
                socket.send(Frame::Pong(bytes)).await?;
                continue;
            }
            Some(Frame::Pong(_)) => continue,
            Some(Frame::Close(_)) | None => bail!("Live transport closed"),
        };
        *remaining = remaining
            .checked_sub(data.len())
            .context("Live reply exceeded its size limit")?;
        let value: Value = serde_json::from_slice(&data)?;
        ensure!(
            value.is_object() && value.get("error").is_none() && value.get("goAway").is_none(),
            "Live server rejected or closed the session"
        );
        return Ok(value);
    }
}

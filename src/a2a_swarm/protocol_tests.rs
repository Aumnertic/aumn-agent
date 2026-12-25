//! End-to-end unit and live TCP loopback integration tests for the Google A2A protocol server,
//! client, SSE streaming, state machine, SQLite store, JWT/API-key auth, and HMAC push webhooks.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

use crate::a2a_swarm::{
    A2aClient, A2aError, A2aErrorCode, A2aResult, A2aServer, A2aStreamEvent, A2aTaskEmitter,
    A2aTaskHandler, AgentCapabilities, AgentCard, AgentCardDirectory, AgentSkill, ApiKeyLocation,
    Artifact, AuthVerifier, ClientCredentials, FileContent, HmacJwtClaims, HmacJwtCodec,
    HmacWebhookSigner, Message, MessageRole, MessageSendConfiguration, Part,
    PushNotificationConfig, RegisteredAuthenticator, SecurityScheme, SqliteTaskStore, Task,
    TaskSendParams, TaskState, TaskStateMachine, TaskStore, TaskStoreExt, WebhookPayloadEnvelope,
    WebhookReplayGuard,
};

struct DemoStreamingHandler;

#[async_trait]
impl A2aTaskHandler for DemoStreamingHandler {
    async fn handle_task(
        &self,
        message: Message,
        _params: TaskSendParams,
        emitter: A2aTaskEmitter,
    ) -> A2aResult<()> {
        let prompt = message.combined_text();
        emitter
            .emit_status(
                TaskState::Working,
                Some(Message::agent_text("processing request")),
            )
            .await?;

        if prompt.contains("NEED_INPUT") {
            emitter
                .emit_status(
                    TaskState::InputRequired,
                    Some(Message::agent_text("please clarify target branch")),
                )
                .await?;
            return Ok(());
        }

        if prompt.contains("SLOW_CANCEL") {
            for _ in 0..40 {
                if emitter.is_canceled() {
                    return Ok(());
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        }

        let art_id = "artifact-report-1";
        emitter
            .emit_artifact_chunk(Artifact::stream_chunk(
                art_id,
                Some("analysis.md".to_owned()),
                0,
                vec![Part::text("# Analysis\n")],
                false,
                false,
            ))
            .await?;
        emitter
            .emit_artifact_chunk(Artifact::stream_chunk(
                art_id,
                None,
                0,
                vec![Part::text(format!("Handled: {prompt}"))],
                true,
                true,
            ))
            .await?;

        emitter
            .emit_status(
                TaskState::Completed,
                Some(Message::agent_text("task completed")),
            )
            .await?;
        Ok(())
    }
}

fn sample_agent_card(url: &str) -> AgentCard {
    let skill = AgentSkill::builder(
        "rust-audit",
        "Rust Security & Architecture Audit",
        "Analyzes Rust workspaces and emits structured findings",
    )
    .tags(["rust", "security", "audit"])
    .examples(["Audit src/lib.rs for unsafe blocks"])
    .build();

    AgentCard::builder("AumnRustAuditor", "Autonomous Rust A2A Agent", url, "1.0.0")
        .provider("Aumnertic", "https://github.com/Aumnertic/aumn-agent")
        .capabilities(AgentCapabilities::full())
        .skill(skill)
        .authenticated_extended_card(true)
        .build()
        .expect("valid sample AgentCard")
}

#[test]
fn agent_card_validation_mime_negotiation_and_directory_ttl() {
    let card = sample_agent_card("http://127.0.0.1:8080");
    assert!(card.accepts_input_mime("text/plain; charset=utf-8", None));
    assert!(!card.accepts_input_mime("image/png", None));

    let negotiated = card
        .negotiate_output_modes(&["text/*".to_owned()], Some("rust-audit"))
        .expect("wildcard text/* matches text/plain");
    assert_eq!(negotiated, vec!["text/*".to_owned()]);

    let mut dir = AgentCardDirectory::new(5_000);
    dir.upsert_at(card.clone(), 1_000).expect("upsert card");
    assert_eq!(
        dir.find_by_capabilities(&["rust".to_owned()], true, 3_000)
            .len(),
        1
    );
    assert!(dir.get_at("http://127.0.0.1:8080/", 7_000).is_none());
    assert_eq!(dir.purge_expired(7_000), 1);
}

#[test]
fn task_state_machine_and_sqlite_persistence_enforces_transitions() {
    let store = SqliteTaskStore::open_in_memory().expect("in-memory sqlite");
    let file_part = Part::file(FileContent::from_bytes(
        b"fn main() {}",
        Some("main.rs".to_owned()),
        Some("text/x-rust".to_owned()),
    ));
    let data_part =
        Part::data_from(&serde_json::json!({"priority": "high"})).expect("valid data part");
    let msg = Message::with_parts(
        MessageRole::User,
        vec![Part::text("inspect file"), file_part, data_part],
    );

    let initial = Task::new_submitted(Some("t-100".to_owned()), Some("ctx-1".to_owned()), msg, None);
    store.save_task(&initial).expect("save task");

    store
        .mutate_task("t-100", |sm: &mut TaskStateMachine| {
            sm.transition(TaskState::Working, None, Some("started".to_owned()))?;
            sm.transition(
                TaskState::InputRequired,
                Some(Message::agent_text("need flag")),
                None,
            )?;
            sm.append_message(Message::user_text("--all-targets"))?;
            sm.transition(TaskState::Working, None, Some("resumed".to_owned()))?;
            sm.apply_artifact_chunk(Artifact::text("out.txt", "ok", 0))?;
            sm.transition(TaskState::Completed, None, None)?;
            Ok(())
        })
        .expect("valid multi-turn lifecycle");

    let cancel_err = store
        .mutate_task("t-100", |sm| sm.cancel(None))
        .expect_err("completed task must reject cancel");
    assert_eq!(cancel_err.code(), A2aErrorCode::TASK_NOT_CANCELABLE);

    let loaded = store
        .load_task("t-100")
        .expect("load ok")
        .expect("task exists");
    assert_eq!(loaded.status.state, TaskState::Completed);
    assert_eq!(loaded.artifacts.len(), 1);
    assert_eq!(loaded.state_transition_history.len(), 5);
    assert_eq!(loaded.projected_view(Some(1), false).history.len(), 1);
}

#[tokio::test]
async fn full_server_client_discovery_unary_sse_and_cancel_roundtrip() {
    let card = sample_agent_card("http://127.0.0.1:0");
    let store = Arc::new(SqliteTaskStore::open_in_memory().expect("sqlite store"));
    let server = A2aServer::new(card, Arc::new(DemoStreamingHandler)).with_store(store);
    let handle = server.spawn("127.0.0.1:0").await.expect("spawn server");
    let base_url = handle.base_url();

    let client = A2aClient::new().expect("build client");
    let discovered = client
        .discover_agent_card(&base_url)
        .await
        .expect("discover /.well-known/agent.json");
    assert_eq!(discovered.name, "AumnRustAuditor");
    assert_eq!(discovered.url, base_url);

    // 1. Multi-turn `input-required` -> `completed` via unary `tasks/send`.
    let paused = client
        .send_task(&base_url, &TaskSendParams::new(Message::user_text("NEED_INPUT")))
        .await
        .expect("unary send NEED_INPUT");
    assert_eq!(paused.status.state, TaskState::InputRequired);

    let mut followup = TaskSendParams::new(Message::user_text("branch=main"));
    followup.id = Some(paused.id.clone());
    followup.context_id = Some(paused.context_id.clone());
    let resumed = client
        .send_task(&base_url, &followup)
        .await
        .expect("resume paused task");
    assert_eq!(resumed.status.state, TaskState::Completed);
    assert_eq!(
        resumed.artifacts[0].concatenated_text(),
        "# Analysis\nHandled: branch=main"
    );

    // 2. Live SSE streaming via `tasks/sendSubscribe` with incremental artifact reassembly.
    let sub = client
        .send_subscribe(
            &base_url,
            &TaskSendParams::new(Message::user_text("stream cargo audit")),
        )
        .await
        .expect("open SSE stream");
    let (events, assembler) = sub.drain_and_assemble().await.expect("drain SSE events");
    assert!(events.len() >= 4);
    assert!(matches!(
        events.last(),
        Some(A2aStreamEvent::StatusUpdate(ev)) if ev.status.state == TaskState::Completed && ev.is_final
    ));
    let assembled = assembler.into_artifacts();
    assert_eq!(assembled.len(), 1);
    assert_eq!(
        assembled[0].concatenated_text(),
        "# Analysis\nHandled: stream cargo audit"
    );

    // 3. Non-blocking submit + `tasks/cancel` + `tasks/get`.
    let mut slow_params = TaskSendParams::new(Message::user_text("SLOW_CANCEL"));
    slow_params.configuration = Some(MessageSendConfiguration {
        blocking: Some(false),
        ..Default::default()
    });
    let submitted = client
        .send_task(&base_url, &slow_params)
        .await
        .expect("non-blocking send");
    tokio::time::sleep(Duration::from_millis(40)).await;
    let canceled = client
        .cancel_task(
            &base_url,
            &submitted.id,
            Some("user aborted".to_owned()),
        )
        .await
        .expect("cancel active task");
    assert_eq!(canceled.status.state, TaskState::Canceled);

    let fetched = client
        .get_task(&base_url, &submitted.id, Some(2))
        .await
        .expect("get canceled task");
    assert_eq!(fetched.status.state, TaskState::Canceled);

    handle.shutdown().await;
}

#[tokio::test]
async fn jwt_bearer_auth_scope_enforcement_and_hmac_webhook_delivery() {
    // Start a tiny local HTTP webhook receiver capturing the first signed delivery.
    let hook_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind webhook receiver");
    let hook_addr = hook_listener.local_addr().expect("hook local addr");
    let (tx, rx) = oneshot::channel::<(HashMap<String, String>, Vec<u8>)>();

    tokio::spawn(async move {
        if let Ok((stream, _)) = hook_listener.accept().await {
            let mut reader = BufReader::new(stream);
            let mut req_line = String::new();
            let _ = reader.read_line(&mut req_line).await;
            let mut headers = HashMap::new();
            loop {
                let mut line = String::new();
                let n = reader.read_line(&mut line).await.unwrap_or(0);
                if n == 0 || line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
                }
            }
            let len: usize = headers
                .get("content-length")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let mut body = vec![0_u8; len];
            let _ = reader.read_exact(&mut body).await;
            let mut sock = reader.into_inner();
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await;
            let _ = tx.send((headers, body));
        }
    });

    let jwt_secret = b"super-secret-swarm-hs256-key";
    let codec = HmacJwtCodec::new(jwt_secret)
        .with_expected_issuer("aumn-coordinator")
        .with_expected_audience("aumn-auditor");

    let mut api_keys = HashMap::new();
    api_keys.insert(
        "k-readonly".to_owned(),
        (
            "observer".to_owned(),
            HashSet::from(["a2a:read".to_owned()]),
        ),
    );

    let auth = AuthVerifier::permissive()
        .with_scheme(
            "jwt",
            RegisteredAuthenticator::JwtBearer(codec.clone()),
            Some(vec!["a2a:invoke".to_owned()]),
        )
        .with_scheme(
            "apikey",
            RegisteredAuthenticator::ApiKey {
                name: "X-A2A-Key".to_owned(),
                location: ApiKeyLocation::Header,
                valid_keys: api_keys,
            },
            Some(vec!["a2a:read".to_owned()]),
        )
        .require_method_scopes("tasks/send", vec!["a2a:invoke".to_owned()]);

    let card = AgentCard::builder(
        "SecuredAuditor",
        "JWT-protected A2A agent",
        "http://127.0.0.1:0",
        "1.0.0",
    )
    .capabilities(AgentCapabilities::full())
    .security_scheme(
        "jwt",
        SecurityScheme::bearer_jwt(None),
        Some(vec!["a2a:invoke".to_owned()]),
    )
    .security_scheme(
        "apikey",
        SecurityScheme::api_key_header("X-A2A-Key"),
        Some(vec!["a2a:read".to_owned()]),
    )
    .build()
    .expect("valid secured card");

    let handle = A2aServer::new(card, Arc::new(DemoStreamingHandler))
        .with_auth(auth)
        .spawn("127.0.0.1:0")
        .await
        .expect("spawn secured server");
    let base_url = handle.base_url();

    // Unauthenticated call must fail with AuthenticationRequired.
    let unauth_client = A2aClient::new().expect("client");
    let err = unauth_client
        .send_task(&base_url, &TaskSendParams::new(Message::user_text("hi")))
        .await
        .expect_err("unauthenticated request must be rejected");
    assert!(matches!(err, A2aError::AuthenticationRequired(_)));

    // Read-only API key must fail `tasks/send` method scope check with AuthorizationDenied.
    let ro_client = unauth_client.with_credentials(ClientCredentials::ApiKeyHeader {
        header_name: "X-A2A-Key".to_owned(),
        api_key: "k-readonly".to_owned(),
    });
    let scope_err = ro_client
        .send_task(&base_url, &TaskSendParams::new(Message::user_text("hi")))
        .await
        .expect_err("read-only key must fail tasks/send");
    assert!(matches!(scope_err, A2aError::AuthorizationDenied(_)));

    // Valid HS256 JWT with `a2a:invoke` succeeds and delivers HMAC-signed push webhook!
    let claims = HmacJwtClaims::new_for_ttl(
        "orchestrator-1",
        &["a2a:invoke", "a2a:read"],
        300,
        Some("aumn-coordinator".to_owned()),
        Some("aumn-auditor".to_owned()),
    );
    let jwt = codec.encode(&claims).expect("encode jwt");
    let authed_client = unauth_client.with_credentials(ClientCredentials::Bearer(jwt));

    let webhook_secret = "whsec-test-hmac-256";
    let mut send_params = TaskSendParams::new(Message::user_text("run with webhook"));
    send_params.configuration = Some(MessageSendConfiguration {
        push_notification_config: Some(PushNotificationConfig::with_hmac(
            format!("http://{hook_addr}/hook"),
            webhook_secret,
        )),
        ..Default::default()
    });

    let completed = authed_client
        .send_task(&base_url, &send_params)
        .await
        .expect("authenticated send_task");
    assert_eq!(completed.status.state, TaskState::Completed);

    let (hook_headers, hook_body) = tokio::time::timeout(Duration::from_secs(2), rx)
        .await
        .expect("webhook arrived in time")
        .expect("webhook oneshot");
    let sig = hook_headers
        .get("x-a2a-signature")
        .expect("signature header");
    let ts = hook_headers
        .get("x-a2a-timestamp")
        .expect("timestamp header");
    let delivery_id = hook_headers
        .get("x-a2a-delivery-id")
        .expect("delivery id header");

    let signer = HmacWebhookSigner::new(webhook_secret);
    signer
        .verify(sig, ts, delivery_id, &hook_body)
        .expect("HMAC-SHA256 webhook signature verified");

    let mut replay_guard = WebhookReplayGuard::new(32);
    replay_guard
        .check_and_record(delivery_id, 100_000, 60_000)
        .expect("first delivery accepted");
    assert!(
        replay_guard
            .check_and_record(delivery_id, 100_500, 60_000)
            .is_err()
    );

    let envelope: WebhookPayloadEnvelope =
        serde_json::from_slice(&hook_body).expect("valid webhook envelope");
    assert_eq!(envelope.task_id, completed.id);

    handle.shutdown().await;
}

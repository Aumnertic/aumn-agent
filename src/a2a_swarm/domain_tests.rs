//! Unit tests for PR 1 Google A2A domain types: `AgentCard`, MIME negotiation, `Message` /
//! `ArtifactAssembler`, `TaskStateMachine` & `SqliteTaskStore`, JSON-RPC 2.0 envelopes,
//! `HmacJwtCodec` & `AuthVerifier`, and `HmacWebhookSigner` & `WebhookReplayGuard`.

use std::collections::{HashMap, HashSet};

use crate::a2a_swarm::{
    A2aErrorCode, A2aStreamEvent, AgentCapabilities, AgentCard, AgentCardDirectory, AgentSkill,
    ApiKeyLocation, Artifact, ArtifactAssembler, AuthVerifier, FileContent, HmacJwtClaims,
    HmacJwtCodec, HmacWebhookSigner, InMemoryTaskStore, JsonRpcId, JsonRpcRequest, JsonRpcResponse,
    Message, MessageRole, Part, PushNotificationConfig, RegisteredAuthenticator, SecurityScheme,
    SqliteTaskStore, Task, TaskSendParams, TaskState, TaskStateMachine, TaskStatus,
    TaskStatusUpdateEvent, TaskStore, TaskStoreExt, WebhookRegistrationStore, WebhookReplayGuard,
};

fn build_demo_card(url: &str) -> AgentCard {
    let skill = AgentSkill::builder(
        "rust-audit",
        "Rust Security Audit",
        "Static and architectural analysis for Rust workspaces",
    )
    .tags(["rust", "security", "audit"])
    .examples(["Audit src/lib.rs for unsafe code"])
    .build();

    AgentCard::builder("AumnRustAuditor", "Autonomous Rust A2A Agent", url, "1.0.0")
        .provider("Aumnertic", "https://github.com/Aumnertic/aumn-agent")
        .capabilities(AgentCapabilities::full())
        .skill(skill)
        .security_scheme(
            "jwt",
            SecurityScheme::bearer_jwt(Some("HS256 Swarm Token".to_owned())),
            Some(vec!["a2a:invoke".to_owned()]),
        )
        .authenticated_extended_card(true)
        .build()
        .expect("valid AgentCard")
}

#[test]
fn agent_card_validation_mime_negotiation_and_directory_ttl() {
    let card = build_demo_card("https://agents.example.com/a2a");
    assert!(card.accepts_input_mime("text/plain; charset=utf-8", None));
    assert!(card.accepts_input_mime("application/json", Some("rust-audit")));
    assert!(!card.accepts_input_mime("image/png", None));

    let negotiated = card
        .negotiate_output_modes(&["text/*".to_owned()], Some("rust-audit"))
        .expect("wildcard text/* matches text/plain");
    assert_eq!(negotiated, vec!["text/*".to_owned()]);
    assert!(
        card.negotiate_output_modes(&["audio/mpeg".to_owned()], None)
            .is_err()
    );

    let mut dir = AgentCardDirectory::new(5_000);
    dir.upsert_at(card, 1_000).expect("upsert card");
    assert_eq!(
        dir.find_by_capabilities(&["rust".to_owned(), "security".to_owned()], true, 3_500)
            .len(),
        1
    );
    assert!(
        dir.get_at("https://agents.example.com/a2a/", 7_000)
            .is_none()
    );
    assert_eq!(dir.purge_expired(7_000), 1);
}

#[test]
fn multipart_message_and_streaming_artifact_assembler_coalesce_chunks() {
    let inline_file = FileContent::from_bytes(
        b"pub fn add(a: i32, b: i32) -> i32 { a + b }",
        Some("math.rs".to_owned()),
        Some("text/x-rust".to_owned()),
    );
    inline_file.validate().expect("valid inline base64");
    assert_eq!(
        inline_file.decode_inline_bytes().unwrap().unwrap().len(),
        43
    );

    let data_part =
        Part::data_from(&serde_json::json!({"severity": "high", "files": 3})).expect("data part");
    let msg = Message::with_parts(
        MessageRole::User,
        vec![
            Part::text("Line 1"),
            Part::file(inline_file),
            data_part,
            Part::text("Line 2"),
        ],
    );
    msg.validate().expect("valid message");
    assert_eq!(msg.combined_text(), "Line 1\nLine 2");

    let mut assembler = ArtifactAssembler::new();
    assembler
        .apply_chunk(Artifact::stream_chunk(
            "art-1",
            Some("report.md".to_owned()),
            0,
            vec![Part::text("# Report\n")],
            false,
            false,
        ))
        .expect("chunk 1");
    assert!(!assembler.all_completed());

    assembler
        .apply_chunk(Artifact::stream_chunk(
            "art-1",
            None,
            0,
            vec![Part::text("All checks passed.")],
            true,
            true,
        ))
        .expect("chunk 2");
    assert!(assembler.all_completed());
    assert_eq!(assembler.chunk_count(0), 2);

    // Trailing chunk after lastChunk=true must be rejected.
    assert!(
        assembler
            .apply_chunk(Artifact::stream_chunk(
                "art-1",
                None,
                0,
                vec![Part::text("extra")],
                true,
                true,
            ))
            .is_err()
    );

    let final_artifacts = assembler.into_artifacts();
    assert_eq!(final_artifacts.len(), 1);
    assert_eq!(
        final_artifacts[0].concatenated_text(),
        "# Report\nAll checks passed."
    );
    assert_eq!(final_artifacts[0].content_sha256_hex().len(), 64);
}

#[test]
fn task_state_machine_and_sqlite_and_memory_stores_enforce_invariants() {
    let sqlite_store = SqliteTaskStore::open_in_memory().expect("sqlite in-memory");
    let mem_store = InMemoryTaskStore::new();

    let task = Task::new_submitted(
        Some("task-42".to_owned()),
        Some("ctx-alpha".to_owned()),
        Message::user_text("Audit Cargo.toml"),
        None,
    );
    sqlite_store.save_task(&task).expect("sqlite save");
    mem_store.save_task(&task).expect("memory save");

    sqlite_store
        .mutate_task("task-42", |sm: &mut TaskStateMachine| {
            sm.transition(TaskState::Working, None, Some("started".to_owned()))?;
            sm.transition(
                TaskState::InputRequired,
                Some(Message::agent_text("Confirm target edition?")),
                None,
            )?;
            sm.append_message(Message::user_text("Rust 2024"))?;
            sm.transition(TaskState::Working, None, Some("resumed".to_owned()))?;
            sm.apply_artifact_chunk(Artifact::text("verdict.txt", "clean", 0))?;
            sm.transition(TaskState::Completed, None, None)?;
            Ok(())
        })
        .expect("legal transitions succeed");

    let err = sqlite_store
        .mutate_task("task-42", |sm| sm.cancel(Some("too late".to_owned())))
        .expect_err("cannot cancel completed task");
    assert_eq!(err.code(), A2aErrorCode::TASK_NOT_CANCELABLE);

    let loaded = sqlite_store
        .load_task("task-42")
        .expect("load ok")
        .expect("present");
    assert_eq!(loaded.status.state, TaskState::Completed);
    assert_eq!(loaded.state_transition_history.len(), 5);
    assert_eq!(loaded.projected_view(Some(1), false).history.len(), 1);
    assert_eq!(
        sqlite_store.list_by_context("ctx-alpha").unwrap().len(),
        1
    );
    assert_eq!(mem_store.len(), 1);
}

#[test]
fn jsonrpc_envelopes_hs256_jwt_auth_and_hmac_webhook_verification() {
    let send_params = TaskSendParams::new(Message::user_text("hello a2a"));
    let req = JsonRpcRequest::new(7_i64, "tasks/send", &send_params).expect("build rpc req");
    req.validate_envelope().expect("valid envelope");
    let decoded: TaskSendParams = req.parse_params().expect("parse params");
    assert_eq!(decoded.message.combined_text(), "hello a2a");

    let resp = JsonRpcResponse::success(JsonRpcId::Num(7), &decoded.message).expect("rpc ok");
    let msg_back: Message = resp.into_result().expect("unwrap result");
    assert_eq!(msg_back.combined_text(), "hello a2a");

    // HS256 JWT + API Key AuthVerifier
    let codec = HmacJwtCodec::new(b"test-hs256-signing-secret")
        .with_expected_issuer("swarm-coord")
        .with_expected_audience("worker-a2a");
    let claims = HmacJwtClaims {
        sub: "agent-01".to_owned(),
        iss: Some("swarm-coord".to_owned()),
        aud: Some("worker-a2a".to_owned()),
        exp: 20_000,
        nbf: Some(10_000),
        iat: 10_000,
        scope: "a2a:read a2a:write".to_owned(),
    };
    let token = codec.encode(&claims).expect("sign jwt");
    let verified_claims = codec.verify_at(&token, 15_000).expect("verify jwt");
    assert_eq!(verified_claims.sub, "agent-01");
    assert!(codec.verify_at(&token, 25_000).is_err());

    let mut valid_keys = HashMap::new();
    valid_keys.insert(
        "secret-api-key".to_owned(),
        (
            "cli-caller".to_owned(),
            HashSet::from(["a2a:read".to_owned()]),
        ),
    );
    let verifier = AuthVerifier::permissive()
        .with_scheme(
            "apikey",
            RegisteredAuthenticator::ApiKey {
                name: "x-api-key".to_owned(),
                location: ApiKeyLocation::Header,
                valid_keys,
            },
            Some(vec!["a2a:read".to_owned()]),
        )
        .require_method_scopes("tasks/cancel", vec!["a2a:admin".to_owned()]);

    let mut headers = HashMap::new();
    headers.insert("x-api-key".to_owned(), "secret-api-key".to_owned());
    let principal = verifier
        .verify_request(&headers, &HashMap::new(), Some("tasks/get"))
        .expect("tasks/get permitted");
    assert_eq!(principal.subject, "cli-caller");
    assert!(
        verifier
            .verify_request(&headers, &HashMap::new(), Some("tasks/cancel"))
            .is_err()
    );

    // HMAC-SHA256 webhook signature + replay guard + registration store
    let reg_store = WebhookRegistrationStore::new();
    reg_store
        .set(
            "task-42",
            PushNotificationConfig::with_hmac("https://hooks.example.com/a2a", "whsec-123"),
        )
        .expect("register webhook");
    assert!(reg_store.get("task-42").unwrap().is_some());

    let ev = A2aStreamEvent::StatusUpdate(TaskStatusUpdateEvent {
        task_id: "task-42".to_owned(),
        context_id: "ctx-alpha".to_owned(),
        status: TaskStatus::new(TaskState::Completed, None),
        is_final: true,
        metadata: None,
    });
    let body = serde_json::to_vec(&ev).expect("serialize event");
    let signer = HmacWebhookSigner::new("whsec-123");
    let sig = signer.sign(500_000, "deliv-1", &body).expect("hmac sign");
    signer
        .verify_at(&sig, "500000", "deliv-1", &body, 505_000, 30_000)
        .expect("signature valid within window");
    assert!(
        signer
            .verify_at(&sig, "500000", "deliv-1", &body, 600_000, 30_000)
            .is_err()
    );

    let mut guard = WebhookReplayGuard::new(32);
    guard.check_and_record("deliv-1", 500_000, 60_000).unwrap();
    assert!(guard.check_and_record("deliv-1", 510_000, 60_000).is_err());
}

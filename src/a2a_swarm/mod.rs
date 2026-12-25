//! Google Agent2Agent (A2A) Protocol, Multi-Agent Swarm Mesh & Consensus Runtime.
//!
//! Modules:
//! - [`agent_card`]: `AgentCard` (`/.well-known/agent.json`), skills, security schemes, MIME negotiation, and TTL directory.
//! - [`message`]: Multi-part `Message` (`text`, `file`, `data`), `Artifact`, and streaming `ArtifactAssembler`.
//! - [`task`]: `Task` finite state machine (`submitted`, `working`, `input-required`, `auth-required`, `completed`, `canceled`, `failed`, `rejected`), `InMemoryTaskStore`, and `SqliteTaskStore`.
//! - [`jsonrpc`]: Typed JSON-RPC 2.0 envelopes and Google A2A method parameters & stream events.
//! - [`auth`]: API key, Basic, and `HS256` JWT Bearer authentication + scope enforcement.
//! - [`webhook`]: Push notification webhook registry, HMAC-SHA256 signing & replay verification, and retry dispatcher.
//! - [`server`]: Pure-Tokio (`TcpListener`) HTTP/1.1 + JSON-RPC + SSE (`text/event-stream`) server.
//! - [`client`]: `reqwest`-backed `A2aClient` with discovery, unary RPC, and live SSE streaming.
//! - [`topology`]: Multi-agent orchestration topologies (`HandoffRouter`, `SupervisorOrchestrator`, `CrewPipeline`, `GroupChatManager`, `BlackboardWorkspace`, `ContractNetCoordinator`, `SwarmMeshBus`, `RoleCrew`, `SwarmCheckpointStore`).
//! - [`consensus`]: Mixture-of-Agents (`MoaEngine`), `SelfConsistencyClusterer`, Dung/DF-QuAD `ClaimRebuttalTree`, `AdversarialDebateArena`, Bradley-Terry `RubricJudgePanel`, Condorcet/Schulze/Borda/IRV `VotingEngine`, and Dawid-Skene EM truth inference.
//! - [`governance`]: Hierarchical `QuotaTree`, Tarjan wait-for deadlock & ping-pong `CycleDetector`, `VectorClock`/`HybridLogicalClock`, `LwwElementSet`/`OrSet`/`RgaSequence` CRDT scratchpads, Bayesian `ReputationRouter`, and Phi-Accrual/Bulkhead/Hedged fault tolerance.

#![forbid(unsafe_code)]

pub mod agent_card;
pub mod auth;
pub mod client;
pub mod consensus;
pub mod error;
pub mod governance;
pub mod jsonrpc;
pub mod message;
pub mod server;
pub mod task;
pub mod topology;
pub mod webhook;

#[cfg(test)]
mod domain_tests;
#[cfg(test)]
mod protocol_tests;

pub use agent_card::{
    AgentCapabilities, AgentCard, AgentCardBuilder, AgentCardDirectory, AgentExtension,
    AgentInterface, AgentProvider, AgentSkill, AgentSkillBuilder, ApiKeyLocation, OAuthFlows,
    SecurityScheme, WELL_KNOWN_AGENT_CARD_ALT_PATH, WELL_KNOWN_AGENT_CARD_PATH,
};
pub use auth::{
    AuthPrincipal, AuthVerifier, ClientCredentials, HmacJwtClaims, HmacJwtCodec,
    RegisteredAuthenticator,
};
pub use client::{A2aClient, A2aClientConfig, A2aSseSubscription};
pub use error::{A2aError, A2aErrorCode, A2aResult, JsonRpcErrorObject};
pub use jsonrpc::{
    A2aStreamEvent, JsonRpcId, JsonRpcRequest, JsonRpcResponse, MessageSendConfiguration,
    TaskArtifactUpdateEvent, TaskIdParams, TaskQueryParams, TaskSendParams, TaskStatusUpdateEvent,
};
pub use message::{Artifact, ArtifactAssembler, FileContent, Message, MessageRole, Part};
pub use server::{
    A2aServer, A2aServerConfig, A2aServerHandle, A2aTaskEmitter, A2aTaskHandler,
};
pub use task::{
    InMemoryTaskStore, SqliteTaskStore, StateTransitionRecord, Task, TaskState, TaskStateMachine,
    TaskStatus, TaskStore, TaskStoreExt,
};
pub use webhook::{
    DeadLetterWebhookEvent, HmacWebhookSigner, PushNotificationAuthenticationInfo,
    PushNotificationConfig, TaskPushNotificationConfig, WebhookDispatcher,
    WebhookDispatcherConfig, WebhookPayloadEnvelope, WebhookRegistrationStore, WebhookReplayGuard,
};

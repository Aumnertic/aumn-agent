//! Google Agent2Agent (A2A) Protocol, Multi-Agent Swarm Mesh & Consensus Runtime.
//!
//! Core protocol domain, discovery, security, state machine, persistence, and webhook verification:
//! - [`agent_card`]: `AgentCard` (`/.well-known/agent.json`), skills, security schemes, MIME negotiation, and TTL directory.
//! - [`message`]: Multi-part `Message` (`text`, `file`, `data`), `Artifact`, and streaming `ArtifactAssembler`.
//! - [`task`]: `Task` finite state machine (`submitted`, `working`, `input-required`, `auth-required`, `completed`, `canceled`, `failed`, `rejected`), `InMemoryTaskStore`, and `SqliteTaskStore`.
//! - [`jsonrpc`]: Typed JSON-RPC 2.0 envelopes and Google A2A method parameters & stream events.
//! - [`auth`]: API key, Basic, and `HS256` JWT Bearer authentication + scope enforcement.
//! - [`webhook`]: Push notification webhook registry, HMAC-SHA256 signing & replay verification, and retry dispatcher.

#![forbid(unsafe_code)]

pub mod agent_card;
pub mod auth;
pub mod error;
pub mod jsonrpc;
pub mod message;
pub mod task;
pub mod webhook;

#[cfg(test)]
mod domain_tests;

pub use agent_card::{
    AgentCapabilities, AgentCard, AgentCardBuilder, AgentCardDirectory, AgentExtension,
    AgentInterface, AgentProvider, AgentSkill, AgentSkillBuilder, ApiKeyLocation, OAuthFlows,
    SecurityScheme, WELL_KNOWN_AGENT_CARD_ALT_PATH, WELL_KNOWN_AGENT_CARD_PATH,
};
pub use auth::{
    AuthPrincipal, AuthVerifier, ClientCredentials, HmacJwtClaims, HmacJwtCodec,
    RegisteredAuthenticator,
};
pub use error::{A2aError, A2aErrorCode, A2aResult, JsonRpcErrorObject};
pub use jsonrpc::{
    A2aStreamEvent, JsonRpcId, JsonRpcRequest, JsonRpcResponse, MessageSendConfiguration,
    TaskArtifactUpdateEvent, TaskIdParams, TaskQueryParams, TaskSendParams, TaskStatusUpdateEvent,
};
pub use message::{Artifact, ArtifactAssembler, FileContent, Message, MessageRole, Part};
pub use task::{
    InMemoryTaskStore, SqliteTaskStore, StateTransitionRecord, Task, TaskState, TaskStateMachine,
    TaskStatus, TaskStore, TaskStoreExt,
};
pub use webhook::{
    DeadLetterWebhookEvent, HmacWebhookSigner, PushNotificationAuthenticationInfo,
    PushNotificationConfig, TaskPushNotificationConfig, WebhookDispatcher,
    WebhookDispatcherConfig, WebhookPayloadEnvelope, WebhookRegistrationStore, WebhookReplayGuard,
};

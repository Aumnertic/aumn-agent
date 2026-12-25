//! Aumnertic Trilogy Closed-Loop Federation (`aumn-agent` <-> `aumn-cal` <-> `aumn-hub`).
//!
//! Unites real-time inbox streams, autonomous calendar intent compilation, pre-meeting executive
//! dossiers, interactive conflict/reschedule negotiation, post-meeting action distribution,
//! 3-way cross-repository drift healing, smart focus/DND notification gating, unified briefings,
//! and 12 `rig_core::tool::Tool` Agent Tools.

#![forbid(unsafe_code)]

pub mod inbox_to_cal;
pub mod meeting_loop;
pub mod reconciler;
pub mod transport;

pub use inbox_to_cal::{HubToCalCompiler, HubToCalCompilerConfig};
pub use meeting_loop::{MeetingLifecycleConfig, MeetingLifecycleEngine};
pub use reconciler::{
    TRILOGY_AGENT_TOOL_NAMES, TrilogyBriefingEdition, TrilogyDaemonConfig, TrilogyFederationDaemon,
    UnifiedTrilogyBriefing, register_trilogy_tools,
};
pub use transport::{
    CausalLineageLedger, CausalTraceContext, FederationCircuitMatrix, FederationCursorStore,
    FederationOutboxStore, TrilogyDualClient, TrilogyEntityUri, TrilogyServiceId,
    TrilogyStreamMultiplexer, TrilogyTransportConfig, UnifiedTrilogyEvent,
};

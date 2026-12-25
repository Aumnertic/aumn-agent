//! Aumnertic Trilogy Closed-Loop Federation (`aumn-agent` <-> `aumn-cal` <-> `aumn-hub`).
//!
//! Unites real-time inbox streams, autonomous calendar intent compilation, pre-meeting executive
//! dossiers, interactive conflict/reschedule negotiation, post-meeting action distribution,
//! 3-way cross-repository drift healing, smart focus/DND notification gating, and unified briefings.

#![forbid(unsafe_code)]

pub mod inbox_to_cal;
pub mod meeting_loop;
pub mod transport;

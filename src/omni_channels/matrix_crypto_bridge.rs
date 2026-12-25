use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::card_ast::constant_time_eq;
use super::error::{OmniError, OmniResult, PlatformId};
use super::matrix_wire::MatrixRoomEvent;

type HmacSha256 = Hmac<Sha256>;

/// Wire content of a Matrix `m.room.encrypted` timeline event (`m.megolm.v1.aes-sha2` or bridge).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixEncryptedContent {
    pub algorithm: String,
    pub sender_key: String,
    pub session_id: String,
    pub ciphertext: String,
    #[serde(default)]
    pub device_id: Option<String>,
}

/// Decrypted clear-text payload embedded inside an E2EE room event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecryptedMatrixPayload {
    pub room_id: String,
    #[serde(rename = "type")]
    pub inner_event_type: String,
    pub content: Value,
    pub message_index: u64,
}

/// Pluggable encrypted-envelope bridge trait enabling Matrix E2EE rooms (via companion crypto
/// sidecar or pre-shared authenticated Megolm-bridge session keys).
pub trait MatrixCryptoBridge: Send + Sync {
    fn register_room_encryption(&self, room_id: &str, algorithm: &str);
    fn is_room_encrypted(&self, room_id: &str) -> bool;
    fn decrypt_event(
        &self,
        room_id: &str,
        raw_event: &MatrixRoomEvent,
    ) -> OmniResult<MatrixRoomEvent>;
    fn encrypt_outbound(
        &self,
        room_id: &str,
        inner_event_type: &str,
        inner_content: &Value,
    ) -> OmniResult<Value>;
}

#[derive(Debug, Clone)]
struct InboundSessionKey {
    raw_key: [u8; 32],
    trusted_sender_key: Option<String>,
    seen_indices: HashSet<u64>,
}

#[derive(Debug, Clone)]
struct OutboundRoomSession {
    session_id: String,
    sender_key: String,
    device_id: String,
    raw_key: [u8; 32],
    next_index: u64,
}

#[derive(Default)]
struct BridgeState {
    encrypted_rooms: HashMap<String, String>,
    inbound_sessions: HashMap<(String, String), InboundSessionKey>,
    outbound_sessions: HashMap<String, OutboundRoomSession>,
    quarantined_sender_keys: HashSet<String>,
}

/// Authenticated SHA-256 CTR + HMAC-SHA256 encrypted-envelope bridge with monotonic `message_index`
/// replay protection and sender-device quarantine controls.
pub struct AuthenticatedMatrixEnvelopeBridge {
    device_id: String,
    sender_key: String,
    master_bridge_secret: [u8; 32],
    state: Mutex<BridgeState>,
}

impl AuthenticatedMatrixEnvelopeBridge {
    pub const BRIDGE_ALGORITHM: &'static str = "m.megolm.v1.aes-sha2";

    pub fn new(
        device_id: impl Into<String>,
        sender_key: impl Into<String>,
        bridge_secret: impl AsRef<[u8]>,
    ) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"omni-matrix-bridge-master-v1:");
        hasher.update(bridge_secret.as_ref());
        let master: [u8; 32] = hasher.finalize().into();

        Self {
            device_id: device_id.into(),
            sender_key: sender_key.into(),
            master_bridge_secret: master,
            state: Mutex::new(BridgeState::default()),
        }
    }

    /// Provision or import a shared inbound/outbound room session key (`room_id`, `session_id`).
    pub fn import_room_session_key(
        &self,
        room_id: &str,
        session_id: &str,
        key_material: &[u8],
        trusted_sender_key: Option<String>,
    ) {
        let mut hasher = Sha256::new();
        hasher.update(b"omni-matrix-room-session-v1:");
        hasher.update(room_id.as_bytes());
        hasher.update(b":");
        hasher.update(session_id.as_bytes());
        hasher.update(b":");
        hasher.update(key_material);
        let derived: [u8; 32] = hasher.finalize().into();

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .encrypted_rooms
            .insert(room_id.to_string(), Self::BRIDGE_ALGORITHM.to_string());
        guard.inbound_sessions.insert(
            (room_id.to_string(), session_id.to_string()),
            InboundSessionKey {
                raw_key: derived,
                trusted_sender_key,
                seen_indices: HashSet::new(),
            },
        );
        guard
            .outbound_sessions
            .entry(room_id.to_string())
            .or_insert_with(|| OutboundRoomSession {
                session_id: session_id.to_string(),
                sender_key: self.sender_key.clone(),
                device_id: self.device_id.clone(),
                raw_key: derived,
                next_index: 0,
            });
    }

    pub fn quarantine_sender_key(&self, sender_key: impl Into<String>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.quarantined_sender_keys.insert(sender_key.into());
    }

    fn derive_fallback_session_key(&self, room_id: &str, session_id: &str) -> [u8; 32] {
        let mut mac = HmacSha256::new_from_slice(&self.master_bridge_secret)
            .expect("HMAC accepts 32-byte master key");
        mac.update(room_id.as_bytes());
        mac.update(b"|");
        mac.update(session_id.as_bytes());
        mac.finalize().into_bytes().into()
    }
}

impl MatrixCryptoBridge for AuthenticatedMatrixEnvelopeBridge {
    fn register_room_encryption(&self, room_id: &str, algorithm: &str) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .encrypted_rooms
            .insert(room_id.to_string(), algorithm.to_string());
    }

    fn is_room_encrypted(&self, room_id: &str) -> bool {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.encrypted_rooms.contains_key(room_id)
    }

    fn decrypt_event(
        &self,
        room_id: &str,
        raw_event: &MatrixRoomEvent,
    ) -> OmniResult<MatrixRoomEvent> {
        if raw_event.event_type != "m.room.encrypted" {
            return Ok(raw_event.clone());
        }

        let wire: MatrixEncryptedContent =
            serde_json::from_value(raw_event.content.clone()).map_err(|e| {
                OmniError::MalformedWirePayload {
                    platform: PlatformId::Matrix,
                    reason: format!("invalid m.room.encrypted fields: {e}"),
                }
            })?;

        let raw_blob = STANDARD_NO_PAD
            .decode(wire.ciphertext.trim_end_matches('='))
            .map_err(|e| OmniError::MalformedWirePayload {
                platform: PlatformId::Matrix,
                reason: format!("invalid base64 Matrix ciphertext: {e}"),
            })?;

        // Wire envelope format: `[16-byte nonce][8-byte big-endian index][N-byte ciphertext][32-byte HMAC-SHA256]`
        if raw_blob.len() < 16 + 8 + 32 {
            return Err(OmniError::SignatureMismatch {
                platform: PlatformId::Matrix,
                detail: "Matrix encrypted envelope shorter than minimum authenticated header+MAC".into(),
            });
        }

        let nonce = &raw_blob[..16];
        let msg_index = u64::from_be_bytes(raw_blob[16..24].try_into().unwrap_or([0u8; 8]));
        let tag_start = raw_blob.len() - 32;
        let cipher_slice = &raw_blob[24..tag_start];
        let provided_mac = &raw_blob[tag_start..];

        let session_key = {
            let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.quarantined_sender_keys.contains(&wire.sender_key) {
                return Err(OmniError::AuthFailure {
                    platform: PlatformId::Matrix,
                    reason: format!("sender_key '{}' is quarantined", wire.sender_key),
                    token_expired: false,
                });
            }
            if let Some(sess) = guard
                .inbound_sessions
                .get(&(room_id.to_string(), wire.session_id.clone()))
            {
                if let Some(expected_sk) = &sess.trusted_sender_key
                    && expected_sk != &wire.sender_key
                {
                    return Err(OmniError::SignatureMismatch {
                        platform: PlatformId::Matrix,
                        detail: "Matrix session sender_key mismatch".into(),
                    });
                }
                sess.raw_key
            } else {
                drop(guard);
                self.derive_fallback_session_key(room_id, &wire.session_id)
            }
        };

        let expected_mac = compute_envelope_mac(&session_key, room_id, &wire.session_id, &raw_blob[..tag_start]);
        if !constant_time_eq(provided_mac, &expected_mac) {
            return Err(OmniError::SignatureMismatch {
                platform: PlatformId::Matrix,
                detail: "Matrix encrypted envelope HMAC authentication failed".into(),
            });
        }

        // Enforce monotonic / single-use `(room_id, session_id, msg_index)` replay protection.
        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .inbound_sessions
                .entry((room_id.to_string(), wire.session_id.clone()))
                .or_insert_with(|| InboundSessionKey {
                    raw_key: session_key,
                    trusted_sender_key: Some(wire.sender_key.clone()),
                    seen_indices: HashSet::new(),
                });
            if !entry.seen_indices.insert(msg_index) {
                return Err(OmniError::ReplayRejected {
                    platform: PlatformId::Matrix,
                    skew_seconds: 0,
                    event_id: raw_event.event_id.clone(),
                });
            }
        }

        let plain_bytes = xor_sha256_ctr_stream(&session_key, nonce, msg_index, cipher_slice);
        let decoded: DecryptedMatrixPayload =
            serde_json::from_slice(&plain_bytes).map_err(|e| OmniError::MalformedWirePayload {
                platform: PlatformId::Matrix,
                reason: format!("decrypted Matrix inner JSON invalid: {e}"),
            })?;

        if decoded.room_id != room_id {
            return Err(OmniError::SignatureMismatch {
                platform: PlatformId::Matrix,
                detail: format!(
                    "decrypted inner room_id '{}' does not match outer room '{room_id}'",
                    decoded.room_id
                ),
            });
        }

        let mut clear_event = raw_event.clone();
        clear_event.event_type = decoded.inner_event_type;
        clear_event.content = decoded.content;
        Ok(clear_event)
    }

    fn encrypt_outbound(
        &self,
        room_id: &str,
        inner_event_type: &str,
        inner_content: &Value,
    ) -> OmniResult<Value> {
        let (session_id, sender_key, device_id, raw_key, msg_index) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.outbound_sessions.contains_key(room_id) {
                let default_sid = format!("sess:{}:{room_id}", self.device_id);
                let derived = self.derive_fallback_session_key(room_id, &default_sid);
                guard.outbound_sessions.insert(
                    room_id.to_string(),
                    OutboundRoomSession {
                        session_id: default_sid,
                        sender_key: self.sender_key.clone(),
                        device_id: self.device_id.clone(),
                        raw_key: derived,
                        next_index: 0,
                    },
                );
            }
            let out = guard.outbound_sessions.get_mut(room_id).expect("inserted above");
            let idx = out.next_index;
            out.next_index = out.next_index.saturating_add(1);
            (
                out.session_id.clone(),
                out.sender_key.clone(),
                out.device_id.clone(),
                out.raw_key,
                idx,
            )
        };

        let payload = DecryptedMatrixPayload {
            room_id: room_id.to_string(),
            inner_event_type: inner_event_type.to_string(),
            content: inner_content.clone(),
            message_index: msg_index,
        };
        let plain_bytes = serde_json::to_vec(&payload)?;

        // Deterministic unique 16-byte nonce derived from session key, index, and plaintext digest.
        let mut nonce_hasher = Sha256::new();
        nonce_hasher.update(b"omni-matrix-nonce-v1:");
        nonce_hasher.update(raw_key);
        nonce_hasher.update(msg_index.to_be_bytes());
        nonce_hasher.update(&plain_bytes);
        let nonce_full = nonce_hasher.finalize();
        let nonce = &nonce_full[..16];

        let cipher_bytes = xor_sha256_ctr_stream(&raw_key, nonce, msg_index, &plain_bytes);
        let mut blob = Vec::with_capacity(16 + 8 + cipher_bytes.len() + 32);
        blob.extend_from_slice(nonce);
        blob.extend_from_slice(&msg_index.to_be_bytes());
        blob.extend_from_slice(&cipher_bytes);

        let mac = compute_envelope_mac(&raw_key, room_id, &session_id, &blob);
        blob.extend_from_slice(&mac);

        Ok(json!({
            "algorithm": Self::BRIDGE_ALGORITHM,
            "sender_key": sender_key,
            "device_id": device_id,
            "session_id": session_id,
            "ciphertext": STANDARD_NO_PAD.encode(&blob),
        }))
    }
}

fn compute_envelope_mac(key: &[u8; 32], room_id: &str, session_id: &str, header_and_ct: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("32-byte key valid for HMAC");
    mac.update(b"omni-matrix-auth-v1:");
    mac.update(room_id.as_bytes());
    mac.update(b"|");
    mac.update(session_id.as_bytes());
    mac.update(b"|");
    mac.update(header_and_ct);
    mac.finalize().into_bytes().into()
}

fn xor_sha256_ctr_stream(key: &[u8; 32], nonce: &[u8], msg_index: u64, input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    for (block_counter, chunk) in input.chunks(32).enumerate() {
        let mut mac = HmacSha256::new_from_slice(key).expect("32-byte key valid for HMAC");
        mac.update(b"omni-matrix-ctr-v1:");
        mac.update(nonce);
        mac.update(&msg_index.to_be_bytes());
        mac.update(&(block_counter as u64).to_be_bytes());
        let keystream = mac.finalize().into_bytes();
        for (b, k) in chunk.iter().zip(keystream.iter()) {
            out.push(b ^ k);
        }
    }
    out
}

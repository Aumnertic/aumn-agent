use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::card_ast::{ButtonStyle, CardAccentColor, CardButton, KeyValueItem, UniversalCard};
use super::envelope::SenderProfile;
use super::error::{OmniError, OmniResult, PlatformId};
use super::identity_graph::{ChannelAccountBinding, IdentityGraphStore, OmniPrincipal};

type HmacSha256 = Hmac<Sha256>;

/// Challenge token issued on an authenticated origin channel (e.g. Slack) to pair a secondary
/// channel account (e.g. Telegram or Feishu) onto the same `OmniPrincipal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingChallengeTicket {
    pub challenge_id: String,
    /// Human-typeable formatted code (`OMNI-XXXX-YYYY`) never persisted in cleartext on disk.
    pub formatted_code: String,
    pub principal_id: String,
    pub origin_platform: PlatformId,
    pub expected_target_platform: Option<PlatformId>,
    pub expires_at_ms: i64,
    pub require_origin_confirmation: bool,
}

#[derive(Debug, Clone)]
struct StoredChallenge {
    code_hmac_hex: String,
    principal_id: String,
    origin_platform: PlatformId,
    expected_target_platform: Option<PlatformId>,
    expires_at_ms: i64,
    failed_attempts: u8,
    require_origin_confirmation: bool,
    redeemed: bool,
}

/// Pending mutual-confirmation request waiting for the primary channel owner to click Confirm.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingMutualApproval {
    pub approval_nonce: String,
    pub principal_id: String,
    pub candidate_sender: SenderProfile,
    pub candidate_dm_container_id: Option<String>,
    pub expires_at_ms: i64,
}

/// Result of redeeming a cross-channel pairing code from the secondary platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PairingRedeemOutcome {
    /// Account immediately linked (and any provisional guest principal merged).
    Linked {
        principal: OmniPrincipal,
        binding: ChannelAccountBinding,
        merged_bindings: usize,
    },
    /// Secondary account verified the code; awaiting final 1-click confirmation card on origin channel.
    AwaitingOriginConfirmation {
        approval_nonce: String,
        confirmation_card: UniversalCard,
    },
}

/// Challenge-response cross-channel account pairing state machine with HMAC-SHA256 code hashing,
/// brute-force attempt lockouts, TTL expiration, and optional 2-way interactive card confirmation.
pub struct AccountPairingController {
    identity_graph: Arc<IdentityGraphStore>,
    hmac_secret: Vec<u8>,
    challenge_ttl_ms: i64,
    max_failed_attempts: u8,
    challenges_by_id: Mutex<HashMap<String, StoredChallenge>>,
    pending_mutual: Mutex<HashMap<String, PendingMutualApproval>>,
}

impl AccountPairingController {
    const SAFE_ALPHABET: &'static [u8] = b"23456789ABCDEFGHJKLMNPQRSTUVWXYZ";

    pub fn new(
        identity_graph: Arc<IdentityGraphStore>,
        hmac_secret: impl AsRef<[u8]>,
        challenge_ttl_ms: i64,
    ) -> Self {
        Self {
            identity_graph,
            hmac_secret: hmac_secret.as_ref().to_vec(),
            challenge_ttl_ms: challenge_ttl_ms.max(60_000),
            max_failed_attempts: 3,
            challenges_by_id: Mutex::new(HashMap::new()),
            pending_mutual: Mutex::new(HashMap::new()),
        }
    }

    /// Issue a fresh single-use pairing code (`OMNI-XXXX-YYYY`) for `principal_id`.
    pub fn issue_challenge(
        &self,
        principal_id: &str,
        origin_platform: PlatformId,
        expected_target_platform: Option<PlatformId>,
        require_origin_confirmation: bool,
        now_ms: i64,
    ) -> OmniResult<PairingChallengeTicket> {
        if self.identity_graph.get_principal(principal_id)?.is_none() {
            return Err(OmniError::IdentityPairing {
                reason: format!("unknown principal_id '{principal_id}'"),
            });
        }

        let challenge_id = Uuid::new_v4().simple().to_string();
        let raw_code = self.derive_human_code(&challenge_id, principal_id, now_ms);
        let formatted = format!("OMNI-{}-{}", &raw_code[..4], &raw_code[4..8]);
        let normalized = Self::normalize_code(&formatted);
        let code_hmac_hex = self.hash_normalized_code(&normalized);
        let expires_at_ms = now_ms.saturating_add(self.challenge_ttl_ms);

        let mut guard = self.challenges_by_id.lock().unwrap_or_else(|e| e.into_inner());
        Self::gc_expired_challenges(&mut guard, now_ms);
        guard.insert(
            challenge_id.clone(),
            StoredChallenge {
                code_hmac_hex,
                principal_id: principal_id.to_string(),
                origin_platform,
                expected_target_platform,
                expires_at_ms,
                failed_attempts: 0,
                require_origin_confirmation,
                redeemed: false,
            },
        );

        Ok(PairingChallengeTicket {
            challenge_id,
            formatted_code: formatted,
            principal_id: principal_id.to_string(),
            origin_platform,
            expected_target_platform,
            expires_at_ms,
            require_origin_confirmation,
        })
    }

    /// Redeem a pairing code submitted from `candidate_sender` on the target channel.
    pub fn redeem_challenge(
        &self,
        submitted_code: &str,
        candidate_sender: &SenderProfile,
        candidate_dm_container_id: Option<&str>,
        now_ms: i64,
    ) -> OmniResult<PairingRedeemOutcome> {
        let normalized = Self::normalize_code(submitted_code);
        if normalized.len() < 8 {
            return Err(OmniError::IdentityPairing {
                reason: "invalid pairing code format (expected OMNI-XXXX-YYYY)".into(),
            });
        }
        let submitted_hash = self.hash_normalized_code(&normalized);

        let matched = {
            let mut guard = self.challenges_by_id.lock().unwrap_or_else(|e| e.into_inner());
            Self::gc_expired_challenges(&mut guard, now_ms);

            let found_key = guard
                .iter()
                .find(|(_, ch)| {
                    !ch.redeemed
                        && super::card_ast::constant_time_eq(
                            ch.code_hmac_hex.as_bytes(),
                            submitted_hash.as_bytes(),
                        )
                })
                .map(|(k, _)| k.clone());

            let Some(cid) = found_key else {
                // Increment failed_attempts across active challenges for targeted platform to thwart brute-force.
                for ch in guard.values_mut() {
                    if ch.expected_target_platform.is_none_or(|p| p == candidate_sender.platform) {
                        ch.failed_attempts = ch.failed_attempts.saturating_add(1);
                        if ch.failed_attempts >= self.max_failed_attempts {
                            ch.redeemed = true;
                        }
                    }
                }
                return Err(OmniError::IdentityPairing {
                    reason: "pairing code invalid, expired, or locked out".into(),
                });
            };

            let entry = guard.get_mut(&cid).expect("located key");
            if let Some(expected_plat) = entry.expected_target_platform
                && expected_plat != candidate_sender.platform
            {
                entry.failed_attempts = entry.failed_attempts.saturating_add(1);
                return Err(OmniError::IdentityPairing {
                    reason: format!(
                        "pairing code is restricted to platform '{expected_plat}', got '{}'",
                        candidate_sender.platform
                    ),
                });
            }
            if entry.origin_platform == candidate_sender.platform {
                // Allow same-platform secondary workspace pairing, otherwise proceed normally.
            }
            entry.redeemed = true;
            entry.clone()
        };

        if matched.require_origin_confirmation {
            let nonce = format!("pair_ack_{}", Uuid::new_v4().simple());
            let pending = PendingMutualApproval {
                approval_nonce: nonce.clone(),
                principal_id: matched.principal_id.clone(),
                candidate_sender: candidate_sender.clone(),
                candidate_dm_container_id: candidate_dm_container_id.map(ToOwned::to_owned),
                expires_at_ms: now_ms.saturating_add(self.challenge_ttl_ms),
            };
            let card = Self::build_mutual_confirmation_card(&pending);
            self.pending_mutual
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(nonce.clone(), pending);
            return Ok(PairingRedeemOutcome::AwaitingOriginConfirmation {
                approval_nonce: nonce,
                confirmation_card: card,
            });
        }

        self.finalize_link(
            &matched.principal_id,
            candidate_sender,
            candidate_dm_container_id,
            now_ms,
        )
    }

    /// Complete or reject a 2-way mutual confirmation prompt clicked on the origin channel.
    pub fn resolve_origin_confirmation(
        &self,
        caller_principal_id: &str,
        approval_nonce: &str,
        approved: bool,
        now_ms: i64,
    ) -> OmniResult<Option<ChannelAccountBinding>> {
        let pending = self
            .pending_mutual
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(approval_nonce)
            .ok_or_else(|| OmniError::IdentityPairing {
                reason: "pairing confirmation nonce not found or already resolved".into(),
            })?;

        if now_ms > pending.expires_at_ms {
            return Err(OmniError::IdentityPairing {
                reason: "pairing confirmation expired".into(),
            });
        }
        if pending.principal_id != caller_principal_id {
            return Err(OmniError::IdentityPairing {
                reason: "caller principal does not own this pairing request".into(),
            });
        }
        if !approved {
            return Ok(None);
        }

        match self.finalize_link(
            &pending.principal_id,
            &pending.candidate_sender,
            pending.candidate_dm_container_id.as_deref(),
            now_ms,
        )? {
            PairingRedeemOutcome::Linked { binding, .. } => Ok(Some(binding)),
            PairingRedeemOutcome::AwaitingOriginConfirmation { .. } => Ok(None),
        }
    }

    fn finalize_link(
        &self,
        canonical_principal_id: &str,
        candidate_sender: &SenderProfile,
        candidate_dm_container_id: Option<&str>,
        now_ms: i64,
    ) -> OmniResult<PairingRedeemOutcome> {
        let prior_provisional = self.identity_graph.resolve_sender(candidate_sender)?;
        let binding = self.identity_graph.bind_account(
            canonical_principal_id,
            candidate_sender.platform,
            candidate_sender.tenant_or_workspace_id.as_deref(),
            &candidate_sender.platform_user_id,
            candidate_dm_container_id,
            now_ms,
        )?;

        let mut merged_bindings = 0;
        if let Some(old_prin) = prior_provisional
            && old_prin.principal_id != canonical_principal_id
        {
            merged_bindings = self
                .identity_graph
                .merge_principals(&old_prin.principal_id, canonical_principal_id)?;
        }

        let principal = self
            .identity_graph
            .get_principal(canonical_principal_id)?
            .ok_or_else(|| OmniError::IdentityPairing {
                reason: "canonical principal disappeared during pairing".into(),
            })?;

        Ok(PairingRedeemOutcome::Linked {
            principal,
            binding,
            merged_bindings,
        })
    }

    fn build_mutual_confirmation_card(pending: &PendingMutualApproval) -> UniversalCard {
        UniversalCard::builder(format!("pairing:{}", pending.approval_nonce))
            .header_with_badge(
                "Confirm Cross-Channel Account Pairing",
                Some(format!("Target platform: {}", pending.candidate_sender.platform)),
                CardAccentColor::AccentPurple,
                "IDENTITY LINK",
                CardAccentColor::AccentPurple,
            )
            .key_values(
                vec![
                    KeyValueItem::new("Platform", pending.candidate_sender.platform.as_str()),
                    KeyValueItem::new("Account", pending.candidate_sender.best_label()),
                    KeyValueItem::new("User ID", &pending.candidate_sender.platform_user_id),
                ],
                true,
            )
            .buttons(vec![
                CardButton::callback("confirm_pair", "Confirm Pairing", ButtonStyle::Success)
                    .with_param("nonce", &pending.approval_nonce),
                CardButton::callback("reject_pair", "Reject", ButtonStyle::Danger)
                    .with_param("nonce", &pending.approval_nonce),
            ])
            .build()
    }

    fn derive_human_code(&self, challenge_id: &str, principal_id: &str, now_ms: i64) -> String {
        let mut mac = HmacSha256::new_from_slice(&self.hmac_secret)
            .expect("HMAC accepts arbitrary key lengths");
        mac.update(b"omni-pair-challenge-v1:");
        mac.update(challenge_id.as_bytes());
        mac.update(principal_id.as_bytes());
        mac.update(&now_ms.to_be_bytes());
        let bytes = mac.finalize().into_bytes();
        let mut code = String::with_capacity(8);
        for &b in &bytes[..8] {
            let ch = Self::SAFE_ALPHABET[(b as usize) % Self::SAFE_ALPHABET.len()] as char;
            code.push(ch);
        }
        code
    }

    fn normalize_code(raw: &str) -> String {
        let stripped: String = raw
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_uppercase())
            .collect();
        stripped.strip_prefix("OMNI").unwrap_or(&stripped).to_string()
    }

    fn hash_normalized_code(&self, norm: &str) -> String {
        let mut hasher = Sha256::new();
        hasher.update(&self.hmac_secret);
        hasher.update(b":pair-code:");
        hasher.update(norm.as_bytes());
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        hex
    }

    fn gc_expired_challenges(map: &mut HashMap<String, StoredChallenge>, now_ms: i64) {
        map.retain(|_, ch| !ch.redeemed && ch.expires_at_ms > now_ms);
    }
}

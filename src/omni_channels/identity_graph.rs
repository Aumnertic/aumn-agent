use std::sync::Arc;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::envelope::SenderProfile;
use super::error::{OmniError, OmniResult, PlatformId};
use super::sqlite_schema::OmniPersistenceStore;

/// Role-based authority tier assigned to a unified `OmniPrincipal`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalRole {
    Guest,
    Member,
    Operator,
    Owner,
}

impl PrincipalRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Guest => "guest",
            Self::Member => "member",
            Self::Operator => "operator",
            Self::Owner => "owner",
        }
    }

    pub fn from_str_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "owner" => Self::Owner,
            "operator" => Self::Operator,
            "member" => Self::Member,
            _ => Self::Guest,
        }
    }

    /// Check whether this principal role is authorized to approve a tool execution of `risk_level`.
    pub fn can_approve_risk(self, risk_level: ToolRiskTier) -> bool {
        match risk_level {
            ToolRiskTier::ReadOnly => self >= Self::Guest,
            ToolRiskTier::WorkspaceWrite => self >= Self::Member,
            ToolRiskTier::ExternalSideEffect => self >= Self::Operator,
            ToolRiskTier::PrivilegedSystem => self >= Self::Owner,
        }
    }
}

/// Risk classification of a gated tool invocation requiring human-in-the-loop approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRiskTier {
    ReadOnly,
    WorkspaceWrite,
    ExternalSideEffect,
    PrivilegedSystem,
}

/// Unified person/actor node across Slack, Telegram, Discord, Matrix, Feishu, DingTalk, and WeCom.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmniPrincipal {
    pub principal_id: String,
    pub display_name: String,
    pub role: PrincipalRole,
    pub timezone_iana: String,
    pub preferred_locale: Option<String>,
    pub created_at_ms: i64,
}

/// Verified binding between a platform-specific user account and a canonical `OmniPrincipal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelAccountBinding {
    pub platform: PlatformId,
    pub tenant_id: String,
    pub platform_user_id: String,
    pub principal_id: String,
    pub dm_container_id: Option<String>,
    pub verified_at_ms: i64,
    pub revoked: bool,
}

impl ChannelAccountBinding {
    pub fn normalize_tenant(tenant: Option<&str>) -> String {
        tenant.filter(|s| !s.trim().is_empty()).unwrap_or("_").to_string()
    }
}

/// Durable Cross-Channel Identity Graph resolving platform accounts to unified `OmniPrincipal`s.
pub struct IdentityGraphStore {
    store: Arc<OmniPersistenceStore>,
}

impl IdentityGraphStore {
    pub fn new(store: Arc<OmniPersistenceStore>) -> Self {
        Self { store }
    }

    pub fn create_principal(
        &self,
        display_name: impl Into<String>,
        role: PrincipalRole,
        timezone_iana: impl Into<String>,
        now_ms: i64,
    ) -> OmniResult<OmniPrincipal> {
        let principal = OmniPrincipal {
            principal_id: format!("prin_{}", Uuid::new_v4().simple()),
            display_name: display_name.into(),
            role,
            timezone_iana: timezone_iana.into(),
            preferred_locale: None,
            created_at_ms: now_ms,
        };
        self.store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO omni_principals
                 (principal_id, display_name, role, timezone_iana, preferred_locale, created_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    principal.principal_id,
                    principal.display_name,
                    principal.role.as_str(),
                    principal.timezone_iana,
                    principal.preferred_locale,
                    principal.created_at_ms,
                ],
            )?;
            Ok(())
        })?;
        Ok(principal)
    }

    pub fn get_principal(&self, principal_id: &str) -> OmniResult<Option<OmniPrincipal>> {
        self.store.with_conn(|conn| {
            conn.query_row(
                "SELECT principal_id, display_name, role, timezone_iana, preferred_locale, created_at_ms
                 FROM omni_principals WHERE principal_id = ?1",
                params![principal_id],
                |row| {
                    let role_str: String = row.get(2)?;
                    Ok(OmniPrincipal {
                        principal_id: row.get(0)?,
                        display_name: row.get(1)?,
                        role: PrincipalRole::from_str_lossy(&role_str),
                        timezone_iana: row.get(3)?,
                        preferred_locale: row.get(4)?,
                        created_at_ms: row.get(5)?,
                    })
                },
            )
            .optional()
            .map_err(OmniError::from)
        })
    }

    pub fn update_principal_timezone(&self, principal_id: &str, tz_iana: &str) -> OmniResult<()> {
        if jiff::tz::TimeZone::get(tz_iana).is_err() {
            return Err(OmniError::IdentityPairing {
                reason: format!("unknown IANA timezone '{tz_iana}'"),
            });
        }
        self.store.with_conn(|conn| {
            conn.execute(
                "UPDATE omni_principals SET timezone_iana = ?1 WHERE principal_id = ?2",
                params![tz_iana, principal_id],
            )?;
            Ok(())
        })
    }

    pub fn update_principal_role(&self, principal_id: &str, role: PrincipalRole) -> OmniResult<()> {
        self.store.with_conn(|conn| {
            conn.execute(
                "UPDATE omni_principals SET role = ?1 WHERE principal_id = ?2",
                params![role.as_str(), principal_id],
            )?;
            Ok(())
        })
    }

    /// Bind a platform account to `principal_id` (upserting DM container coordinates if re-verified).
    pub fn bind_account(
        &self,
        principal_id: &str,
        platform: PlatformId,
        tenant_id: Option<&str>,
        platform_user_id: &str,
        dm_container_id: Option<&str>,
        now_ms: i64,
    ) -> OmniResult<ChannelAccountBinding> {
        let norm_tenant = ChannelAccountBinding::normalize_tenant(tenant_id);
        self.store.with_conn(|conn| {
            conn.execute(
                "INSERT INTO omni_account_bindings
                 (platform, tenant_id, platform_user_id, principal_id, dm_container_id, verified_at_ms, revoked)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0)
                 ON CONFLICT(platform, tenant_id, platform_user_id) DO UPDATE SET
                    principal_id = excluded.principal_id,
                    dm_container_id = COALESCE(excluded.dm_container_id, omni_account_bindings.dm_container_id),
                    verified_at_ms = excluded.verified_at_ms,
                    revoked = 0",
                params![
                    platform.as_str(),
                    norm_tenant,
                    platform_user_id,
                    principal_id,
                    dm_container_id,
                    now_ms,
                ],
            )?;
            Ok(())
        })?;

        Ok(ChannelAccountBinding {
            platform,
            tenant_id: norm_tenant,
            platform_user_id: platform_user_id.to_string(),
            principal_id: principal_id.to_string(),
            dm_container_id: dm_container_id.map(ToOwned::to_owned),
            verified_at_ms: now_ms,
            revoked: false,
        })
    }

    /// Resolve a `SenderProfile` to an existing `OmniPrincipal`, if bound and non-revoked.
    pub fn resolve_sender(&self, sender: &SenderProfile) -> OmniResult<Option<OmniPrincipal>> {
        let norm_tenant =
            ChannelAccountBinding::normalize_tenant(sender.tenant_or_workspace_id.as_deref());
        let pid_opt: Option<String> = self.store.with_conn(|conn| {
            conn.query_row(
                "SELECT principal_id FROM omni_account_bindings
                 WHERE platform = ?1 AND (tenant_id = ?2 OR tenant_id = '_')
                   AND platform_user_id = ?3 AND revoked = 0
                 ORDER BY CASE WHEN tenant_id = ?2 THEN 0 ELSE 1 END
                 LIMIT 1",
                params![sender.platform.as_str(), norm_tenant, sender.platform_user_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(OmniError::from)
        })?;
        match pid_opt {
            Some(pid) => self.get_principal(&pid),
            None => Ok(None),
        }
    }

    /// Resolve an inbound sender or provision a provisional `Guest` / `Member` principal automatically.
    pub fn resolve_or_provision_sender(
        &self,
        sender: &SenderProfile,
        dm_container_id: Option<&str>,
        default_role: PrincipalRole,
        now_ms: i64,
    ) -> OmniResult<OmniPrincipal> {
        if let Some(existing) = self.resolve_sender(sender)? {
            if let Some(dm_cid) = dm_container_id {
                let _ = self.bind_account(
                    &existing.principal_id,
                    sender.platform,
                    sender.tenant_or_workspace_id.as_deref(),
                    &sender.platform_user_id,
                    Some(dm_cid),
                    now_ms,
                );
            }
            return Ok(existing);
        }
        let principal = self.create_principal(sender.best_label(), default_role, "UTC", now_ms)?;
        self.bind_account(
            &principal.principal_id,
            sender.platform,
            sender.tenant_or_workspace_id.as_deref(),
            &sender.platform_user_id,
            dm_container_id,
            now_ms,
        )?;
        Ok(principal)
    }

    /// List all active (non-revoked) platform bindings linked to `principal_id`.
    pub fn list_bindings_for_principal(
        &self,
        principal_id: &str,
    ) -> OmniResult<Vec<ChannelAccountBinding>> {
        self.store.with_conn(|conn| {
            let mut stmt = conn.prepare(
                "SELECT platform, tenant_id, platform_user_id, principal_id, dm_container_id, verified_at_ms, revoked
                 FROM omni_account_bindings
                 WHERE principal_id = ?1 AND revoked = 0
                 ORDER BY verified_at_ms ASC",
            )?;
            let rows = stmt.query_map(params![principal_id], |row| {
                let plat_str: String = row.get(0)?;
                Ok(ChannelAccountBinding {
                    platform: PlatformId::from_slug(&plat_str).unwrap_or(PlatformId::PlainText),
                    tenant_id: row.get(1)?,
                    platform_user_id: row.get(2)?,
                    principal_id: row.get(3)?,
                    dm_container_id: row.get(4)?,
                    verified_at_ms: row.get(5)?,
                    revoked: row.get::<_, i64>(6)? != 0,
                })
            })?;
            let mut list = Vec::new();
            for r in rows {
                list.push(r?);
            }
            Ok(list)
        })
    }

    /// Revoke a compromised or retired platform binding without deleting audit history.
    pub fn revoke_binding(
        &self,
        platform: PlatformId,
        tenant_id: Option<&str>,
        platform_user_id: &str,
    ) -> OmniResult<bool> {
        let norm_tenant = ChannelAccountBinding::normalize_tenant(tenant_id);
        self.store.with_conn(|conn| {
            let updated = conn.execute(
                "UPDATE omni_account_bindings SET revoked = 1
                 WHERE platform = ?1 AND tenant_id = ?2 AND platform_user_id = ?3",
                params![platform.as_str(), norm_tenant, platform_user_id],
            )?;
            Ok(updated > 0)
        })
    }

    /// Merge all bindings from `provisional_principal_id` into `canonical_principal_id`
    /// when two previously separate channel accounts complete cross-channel pairing.
    pub fn merge_principals(
        &self,
        provisional_principal_id: &str,
        canonical_principal_id: &str,
    ) -> OmniResult<usize> {
        if provisional_principal_id == canonical_principal_id {
            return Ok(0);
        }
        self.store.with_tx(|tx| {
            let moved = tx
                .execute(
                    "UPDATE omni_account_bindings
                     SET principal_id = ?1
                     WHERE principal_id = ?2",
                    params![canonical_principal_id, provisional_principal_id],
                )
                .map_err(OmniError::from)?;
            tx.execute(
                "DELETE FROM omni_principals WHERE principal_id = ?1",
                params![provisional_principal_id],
            )
            .map_err(OmniError::from)?;
            Ok(moved)
        })
    }
}

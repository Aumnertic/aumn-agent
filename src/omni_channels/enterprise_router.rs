use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use super::dingtalk_adapter::{DingTalkAdapter, DingTalkAdapterConfig};
use super::envelope::InboundEvent;
use super::error::{OmniError, OmniResult, PlatformId};
use super::feishu_adapter::{FeishuAdapter, FeishuAdapterConfig};
use super::generic_webhook_adapter::{GenericWebhookAdapter, GenericWebhookConfig};
use super::protocol_supervisor::ProtocolAdapterSupervisor;
use super::wecom_adapter::{WeComAdapter, WeComAdapterConfig};

/// Canonical webhook mount paths for Enterprise Asia & Generic Webhook integrations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnterpriseRouteLayout {
    pub feishu_path: String,
    pub dingtalk_path: String,
    pub wecom_path: String,
    pub generic_webhook_path: String,
}

impl Default for EnterpriseRouteLayout {
    fn default() -> Self {
        Self {
            feishu_path: "/webhooks/feishu".into(),
            dingtalk_path: "/webhooks/dingtalk".into(),
            wecom_path: "/webhooks/wecom".into(),
            generic_webhook_path: "/webhooks/generic".into(),
        }
    }
}

/// Unified declarative configuration bundle for Enterprise Asia & Generic Webhook adapters.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EnterpriseGatewayProfile {
    pub routes: EnterpriseRouteLayout,
    pub feishu: Option<FeishuAdapterConfig>,
    pub dingtalk: Option<DingTalkAdapterConfig>,
    pub wecom: Option<WeComAdapterConfig>,
    pub generic_webhook: Option<GenericWebhookConfig>,
}

/// Redacted diagnostic summary suitable for `doctor` / status endpoints without leaking secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedactedEnterpriseDescriptor {
    pub platform: PlatformId,
    pub route_path: String,
    pub principal_id: String,
    pub endpoint_base: String,
    pub secret_fingerprint: String,
}

/// Instantiated adapter handles assembled from an `EnterpriseGatewayProfile`.
pub struct EnterpriseAdapterBundle {
    pub feishu: Option<Arc<FeishuAdapter>>,
    pub dingtalk: Option<Arc<DingTalkAdapter>>,
    pub wecom: Option<Arc<WeComAdapter>>,
    pub generic_webhook: Option<Arc<GenericWebhookAdapter>>,
}

impl EnterpriseGatewayProfile {
    pub fn enabled_platforms(&self) -> Vec<PlatformId> {
        let mut out = Vec::new();
        if self.feishu.is_some() {
            out.push(PlatformId::Feishu);
        }
        if self.dingtalk.is_some() {
            out.push(PlatformId::DingTalk);
        }
        if self.wecom.is_some() {
            out.push(PlatformId::WeCom);
        }
        if self.generic_webhook.is_some() {
            out.push(PlatformId::GenericWebhook);
        }
        out
    }

    /// Validate that all configured webhook mount paths are distinct and well-formed.
    pub fn validate_routes(&self) -> OmniResult<()> {
        let mut used: BTreeMap<String, PlatformId> = BTreeMap::new();
        let candidates = [
            (self.feishu.is_some(), &self.routes.feishu_path, PlatformId::Feishu),
            (self.dingtalk.is_some(), &self.routes.dingtalk_path, PlatformId::DingTalk),
            (self.wecom.is_some(), &self.routes.wecom_path, PlatformId::WeCom),
            (
                self.generic_webhook.is_some(),
                &self.routes.generic_webhook_path,
                PlatformId::GenericWebhook,
            ),
        ];

        for (enabled, raw_path, platform) in candidates {
            if !enabled {
                continue;
            }
            let norm = raw_path.trim().trim_end_matches('/').to_string();
            if !norm.starts_with('/') || norm.len() < 2 {
                return Err(OmniError::Configuration {
                    platform,
                    reason: format!("webhook route '{raw_path}' must start with '/'"),
                });
            }
            if let Some(prev) = used.insert(norm.clone(), platform) {
                return Err(OmniError::Configuration {
                    platform,
                    reason: format!("duplicate webhook route '{norm}' collides with [{prev}]"),
                });
            }
        }
        Ok(())
    }

    /// Produce secret-redacted inspection summaries for operational diagnostics.
    pub fn redacted_diagnostics(&self) -> Vec<RedactedEnterpriseDescriptor> {
        let mut list = Vec::new();
        if let Some(fs) = &self.feishu {
            list.push(RedactedEnterpriseDescriptor {
                platform: PlatformId::Feishu,
                route_path: self.routes.feishu_path.clone(),
                principal_id: fs.app_id.clone(),
                endpoint_base: fs.effective_base_url().to_string(),
                secret_fingerprint: mask_secret(&fs.app_secret),
            });
        }
        if let Some(dt) = &self.dingtalk {
            list.push(RedactedEnterpriseDescriptor {
                platform: PlatformId::DingTalk,
                route_path: self.routes.dingtalk_path.clone(),
                principal_id: dt.robot_code.clone(),
                endpoint_base: dt.openapi_base_url.clone(),
                secret_fingerprint: mask_secret(&dt.client_secret),
            });
        }
        if let Some(wc) = &self.wecom {
            list.push(RedactedEnterpriseDescriptor {
                platform: PlatformId::WeCom,
                route_path: self.routes.wecom_path.clone(),
                principal_id: format!("{}:agent:{}", wc.corp_id, wc.agent_id),
                endpoint_base: wc.api_base_url.clone(),
                secret_fingerprint: mask_secret(&wc.corp_secret),
            });
        }
        if let Some(gw) = &self.generic_webhook {
            list.push(RedactedEnterpriseDescriptor {
                platform: PlatformId::GenericWebhook,
                route_path: self.routes.generic_webhook_path.clone(),
                principal_id: format!("{:?}", gw.signature_scheme),
                endpoint_base: gw
                    .outbound_callback_url
                    .clone()
                    .unwrap_or_else(|| "poll_outbox_only".into()),
                secret_fingerprint: mask_secret(&gw.shared_secret),
            });
        }
        list
    }

    /// Build all enabled Enterprise Asia & Generic Webhook adapters and mount them onto `supervisor`.
    pub fn build_and_mount(
        &self,
        supervisor: &mut ProtocolAdapterSupervisor,
        inbound_tx: Option<mpsc::Sender<InboundEvent>>,
    ) -> OmniResult<EnterpriseAdapterBundle> {
        self.validate_routes()?;

        let feishu = match &self.feishu {
            Some(cfg) => {
                let ad = Arc::new(FeishuAdapter::new(cfg.clone(), inbound_tx.clone())?);
                supervisor.register_webhook_adapter(self.routes.feishu_path.clone(), ad.clone());
                Some(ad)
            }
            None => None,
        };

        let dingtalk = match &self.dingtalk {
            Some(cfg) => {
                let ad = Arc::new(DingTalkAdapter::new(cfg.clone(), inbound_tx.clone())?);
                supervisor.register_webhook_adapter(self.routes.dingtalk_path.clone(), ad.clone());
                Some(ad)
            }
            None => None,
        };

        let wecom = match &self.wecom {
            Some(cfg) => {
                let ad = Arc::new(WeComAdapter::new(cfg.clone(), inbound_tx.clone())?);
                supervisor.register_webhook_adapter(self.routes.wecom_path.clone(), ad.clone());
                Some(ad)
            }
            None => None,
        };

        let generic_webhook = match &self.generic_webhook {
            Some(cfg) => {
                let ad = Arc::new(GenericWebhookAdapter::new(cfg.clone(), inbound_tx)?);
                supervisor
                    .register_webhook_adapter(self.routes.generic_webhook_path.clone(), ad.clone());
                Some(ad)
            }
            None => None,
        };

        Ok(EnterpriseAdapterBundle {
            feishu,
            dingtalk,
            wecom,
            generic_webhook,
        })
    }
}

fn mask_secret(raw: &str) -> String {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count == 0 {
        return "<empty>".into();
    }
    if count <= 6 {
        return "******".into();
    }
    let prefix: String = trimmed.chars().take(2).collect();
    let suffix: String = trimmed
        .chars()
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{prefix}***{suffix} (len={count})")
}

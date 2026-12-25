use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::envelope::{DeliveryReceipt, InboundEvent, OutboundAction};
use super::error::{OmniResult, PlatformId};
use super::matrix_adapter::MatrixAdapter;
use super::slack_adapter::current_epoch_ms;
use super::webhook_http::{WebhookEndpointHandler, WebhookIngressServer};
use super::{OmniChannelAdapter, OmniGatewayBus};

/// Runtime health snapshot of a registered protocol adapter inside `ProtocolAdapterSupervisor`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterHealthSnapshot {
    pub platform: PlatformId,
    pub healthy: bool,
    pub last_checked_ms: i64,
    pub last_error: Option<String>,
    pub webhook_path: Option<String>,
}

/// Multi-adapter supervisor wiring Slack & Discord HTTP webhook endpoints, Matrix `/sync`
/// long-polling background workers, health probing, and unified `OmniGatewayBus` ingress/egress.
pub struct ProtocolAdapterSupervisor {
    bus: Arc<OmniGatewayBus>,
    webhook_server: WebhookIngressServer,
    webhook_paths: BTreeMap<PlatformId, String>,
    matrix_pollers: Vec<Arc<MatrixAdapter>>,
    health_cache: Mutex<BTreeMap<PlatformId, AdapterHealthSnapshot>>,
    cancel: CancellationToken,
}

impl ProtocolAdapterSupervisor {
    pub fn new(max_webhook_body_bytes: usize) -> Self {
        Self {
            bus: Arc::new(OmniGatewayBus::new()),
            webhook_server: WebhookIngressServer::new(max_webhook_body_bytes),
            webhook_paths: BTreeMap::new(),
            matrix_pollers: Vec::new(),
            health_cache: Mutex::new(BTreeMap::new()),
            cancel: CancellationToken::new(),
        }
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    pub fn gateway_bus(&self) -> &Arc<OmniGatewayBus> {
        &self.bus
    }

    /// Register a webhook-driven adapter (Slack, Discord, Feishu, DingTalk, WeCom, GenericWebhook).
    pub fn register_webhook_adapter<A>(&mut self, route_path: impl Into<String>, adapter: Arc<A>)
    where
        A: OmniChannelAdapter + WebhookEndpointHandler + 'static,
    {
        let path = route_path.into();
        let platform = OmniChannelAdapter::platform(adapter.as_ref());
        if let Some(bus_mut) = Arc::get_mut(&mut self.bus) {
            bus_mut.register_adapter(adapter.clone());
        }
        self.webhook_server.register_route(path.clone(), adapter);
        self.webhook_paths.insert(platform, path.clone());
        self.health_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                platform,
                AdapterHealthSnapshot {
                    platform,
                    healthy: true,
                    last_checked_ms: current_epoch_ms(),
                    last_error: None,
                    webhook_path: Some(path),
                },
            );
    }

    /// Register a long-polling Matrix adapter managed under the supervisor's cancellation token.
    pub fn register_matrix_poller(&mut self, adapter: Arc<MatrixAdapter>) {
        if let Some(bus_mut) = Arc::get_mut(&mut self.bus) {
            bus_mut.register_adapter(adapter.clone());
        }
        self.matrix_pollers.push(adapter);
        self.health_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                PlatformId::Matrix,
                AdapterHealthSnapshot {
                    platform: PlatformId::Matrix,
                    healthy: true,
                    last_checked_ms: current_epoch_ms(),
                    last_error: None,
                    webhook_path: None,
                },
            );
    }

    /// Start the shared HTTP/1.1 webhook listener and spawn all Matrix `/sync` workers.
    pub async fn start_listeners(&mut self, bind_addr: SocketAddr) -> std::io::Result<SocketAddr> {
        let server = std::mem::replace(&mut self.webhook_server, WebhookIngressServer::default());
        let bound = Arc::new(server)
            .bind_and_serve(bind_addr, self.cancel.clone())
            .await?;

        for matrix in &self.matrix_pollers {
            let poller = Arc::clone(matrix);
            let token = self.cancel.clone();
            tokio::spawn(async move {
                poller.run_sync_loop(token).await;
            });
        }
        Ok(bound)
    }

    /// Drain raw inbound channel events through `OmniGatewayBus` deduplication & thread lineage.
    pub fn spawn_inbound_pump(
        &self,
        mut raw_rx: mpsc::Receiver<InboundEvent>,
        deduped_tx: mpsc::Sender<(InboundEvent, String)>,
    ) {
        let bus = Arc::clone(&self.bus);
        let token = self.cancel.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    _ = token.cancelled() => break,
                    maybe_ev = raw_rx.recv() => {
                        let Some(ev) = maybe_ev else { break };
                        if let Ok(Some(accepted)) = bus.ingest_inbound(ev, current_epoch_ms()) {
                            let _ = deduped_tx.send(accepted).await;
                        }
                    }
                }
            }
        });
    }

    pub async fn dispatch(&self, action: OutboundAction) -> OmniResult<DeliveryReceipt> {
        self.bus.dispatch_outbound(action).await
    }

    /// Probe registered adapters and update cached health snapshots.
    pub async fn probe_all_health(&self) -> Vec<AdapterHealthSnapshot> {
        let platforms: Vec<PlatformId> = self
            .health_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect();

        let mut snapshots = Vec::with_capacity(platforms.len());
        for platform in platforms {
            let now = current_epoch_ms();
            let res = match self.bus.adapter(platform) {
                Some(ad) => ad.health_check().await,
                None => Ok(()),
            };
            let snap = AdapterHealthSnapshot {
                platform,
                healthy: res.is_ok(),
                last_checked_ms: now,
                last_error: res.err().map(|e| e.to_string()),
                webhook_path: self.webhook_paths.get(&platform).cloned(),
            };
            self.health_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(platform, snap.clone());
            snapshots.push(snap);
        }
        snapshots
    }

    pub fn shutdown(&self) {
        self.cancel.cancel();
    }
}

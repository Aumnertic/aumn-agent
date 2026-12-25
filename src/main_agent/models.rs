use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, ensure};
use rig_agent::completion::PromptError;
use rig_agent::run::ModelTurn;
use rig_agent::run::prepare::PreparedRequest;
use rig_core::{DynModel, completion::Reasoning, operation::Completion};
use rig_core::{completion::ToolDefinition, error::ProviderError};
use tokio::time::Instant;
use tracing::warn;

use crate::subagents::providers::ModelRegistry;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const PRIMARY_COOLDOWN: Duration = Duration::from_secs(30);

#[derive(Debug, thiserror::Error)]
#[error("no main conversation model is available")]
pub(crate) struct ModelsUnavailable;

#[derive(Default)]
pub(super) struct PrimaryAvailability(Mutex<Option<Instant>>);

#[derive(Debug, PartialEq, Eq)]
enum PrimaryAttempt {
    Normal,
    Probe,
}

impl PrimaryAvailability {
    fn cooling_down(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|until| Instant::now() < until)
    }

    fn try_primary(&self, fallback_available: bool) -> Option<PrimaryAttempt> {
        if !fallback_available {
            return Some(PrimaryAttempt::Normal);
        }
        let mut next_probe = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        match *next_probe {
            None => Some(PrimaryAttempt::Normal),
            Some(until) if now < until => None,
            Some(_) => {
                // The first regular request after cooldown is the health check.
                *next_probe = Some(now + CALL_TIMEOUT);
                Some(PrimaryAttempt::Probe)
            }
        }
    }

    fn record(&self, healthy: bool) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) =
            (!healthy).then(|| Instant::now() + PRIMARY_COOLDOWN);
    }
}

type Model = DynModel<Completion>;

pub(super) struct TurnModels<'a> {
    primary: Option<Model>,
    fallback: Option<Model>,
    fallback_generation: Option<(f64, Option<Reasoning>)>,
    fallback_configured: bool,
    primary_availability: &'a PrimaryAvailability,
    using_fallback: bool,
    primary_rejected: BTreeSet<&'static str>,
    backup_rejected: BTreeSet<&'static str>,
}

impl<'a> TurnModels<'a> {
    pub fn new(
        registry: &ModelRegistry,
        primary_availability: &'a PrimaryAvailability,
        alias: Option<&str>,
    ) -> Result<Self> {
        let fallback = registry.main_fallback_model();
        let fallback_configured = fallback.is_some();
        let fallback = fallback.and_then(|model| match model {
            Ok(model) => Some(model),
            Err(_) => {
                warn!("could not configure models.main_fallback");
                None
            }
        });
        let primary = match registry.foreground_model(alias) {
            Ok(model) => Some(model),
            Err(error) if !fallback_configured => return Err(error),
            Err(_) => {
                warn!(?alias, "could not configure primary conversation model");
                None
            }
        };
        ensure!(primary.is_some() || fallback.is_some(), ModelsUnavailable);
        Ok(Self {
            primary,
            fallback,
            fallback_generation: registry.main_fallback_generation(),
            fallback_configured,
            primary_availability,
            using_fallback: false,
            primary_rejected: BTreeSet::new(),
            backup_rejected: BTreeSet::new(),
        })
    }

    pub fn builder_model(&self) -> &Model {
        self.primary.as_ref().or(self.fallback.as_ref()).unwrap()
    }

    pub fn summary_model(&self) -> &Model {
        if self.primary_availability.cooling_down()
            && let Some(fallback) = &self.fallback
        {
            return fallback;
        }
        self.builder_model()
    }

    pub fn fallback_configured(&self) -> bool {
        self.fallback_configured
    }

    pub fn using_fallback(&self) -> bool {
        self.using_fallback
    }

    pub fn current_model(&self) -> &Model {
        if self.using_fallback {
            self.fallback.as_ref().unwrap()
        } else {
            self.builder_model()
        }
    }

    pub fn rejected_media(&self) -> &BTreeSet<&'static str> {
        if self.using_fallback {
            &self.backup_rejected
        } else {
            &self.primary_rejected
        }
    }

    pub async fn call(
        &mut self,
        prepare: impl Fn(&Model, &BTreeSet<&'static str>) -> Result<PreparedRequest, Box<ProviderError>>,
    ) -> Result<(ModelTurn, Vec<Arc<ToolDefinition>>)> {
        let mut request_rejection = None;
        if !self.using_fallback
            && let Some(primary) = &self.primary
            && let Some(attempt) = self
                .primary_availability
                .try_primary(self.fallback.is_some())
        {
            match Self::call_once(primary, &prepare, &mut self.primary_rejected).await {
                Ok(response) => {
                    self.primary_availability.record(true);
                    return Ok(response);
                }
                Err(error) if attempt == PrimaryAttempt::Probe && is_request_rejection(&error) => {
                    // The service is reachable. Let the backup handle this request if it can,
                    // otherwise surface the rejection without keeping the chat queue blocked.
                    self.primary_availability.record(true);
                    request_rejection = Some(error);
                }
                Err(error)
                    if attempt == PrimaryAttempt::Probe
                        || (self.fallback_configured && error.is_retryable()) =>
                {
                    self.primary_availability.record(false);
                    warn!(status = ?error.provider_response_status(), "primary conversation model unavailable");
                }
                Err(error) => return Err(PromptError::Provider(*error).into()),
            }
        }

        if let Some(fallback) = &self.fallback {
            self.using_fallback = true;
            let prepare_fallback = |model: &Model, rejected: &BTreeSet<&'static str>| {
                let mut request = prepare(model, rejected)?;
                if let Some((temperature, reasoning)) = self.fallback_generation {
                    request.request.temperature = Some(temperature);
                    request.request.options.reasoning = reasoning;
                }
                Ok(request)
            };
            match Self::call_once(fallback, &prepare_fallback, &mut self.backup_rejected).await {
                Ok(response) => return Ok(response),
                Err(error) if is_request_rejection(&error) => {
                    return Err(PromptError::Provider(*error).into());
                }
                Err(error) => {
                    warn!(status = ?error.provider_response_status(), "fallback conversation model unavailable");
                }
            }
        }
        if let Some(error) = request_rejection {
            return Err(PromptError::Provider(*error).into());
        }
        Err(ModelsUnavailable.into())
    }

    async fn call_once(
        model: &Model,
        prepare: &impl Fn(
            &Model,
            &BTreeSet<&'static str>,
        ) -> Result<PreparedRequest, Box<ProviderError>>,
        rejected: &mut BTreeSet<&'static str>,
    ) -> Result<(ModelTurn, Vec<Arc<ToolDefinition>>), Box<ProviderError>> {
        let attempt = async {
            loop {
                let PreparedRequest {
                    request, policy, ..
                } = prepare(model, rejected)?;
                let mut sent = BTreeSet::new();
                for msg in &request.chat_history {
                    if let rig_core::message::Message::User { content } = msg.as_ref() {
                        sent.extend(
                            content
                                .iter()
                                .filter_map(crate::channels::attachments::modality),
                        );
                    }
                }
                let tools = request.tools.clone();
                match model.call(request).await {
                    Ok(response) => return Ok((ModelTurn::from_policy(&response, policy), tools)),
                    Err(err) if !sent.is_empty() && is_request_rejection(&err) => {
                        let body = err
                            .provider_response_body()
                            .unwrap_or_default()
                            .to_ascii_lowercase();
                        let named: Vec<_> =
                            sent.iter().copied().filter(|m| body.contains(m)).collect();
                        let generic = err
                            .provider_response_status()
                            .is_some_and(|s| matches!(s.as_u16(), 413 | 415))
                            || ["modality", "modalities", "mime", "media"]
                                .iter()
                                .any(|s| body.contains(s));
                        if named.is_empty() && !generic {
                            return Err(Box::new(err));
                        }
                        let old = rejected.len();
                        if named.is_empty() {
                            rejected.extend(sent);
                        } else {
                            rejected.extend(named);
                        }
                        if old == rejected.len() {
                            return Err(Box::new(err));
                        }
                    }
                    Err(err) => return Err(Box::new(err)),
                }
            }
        };
        tokio::time::timeout(CALL_TIMEOUT, attempt)
            .await
            .map_err(|_| ProviderError::Stalled(CALL_TIMEOUT))?
    }
}

fn is_request_rejection(error: &ProviderError) -> bool {
    error
        .provider_response_status()
        .is_some_and(|status| matches!(status.as_u16(), 400 | 413 | 414 | 415 | 422))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::post};
    use rig_agent::{AgentBuilder, run::prepare::prepare_request};
    use rig_core::completion::Message;
    use serde_json::json;
    use tokio::net::TcpListener;

    use crate::config::{AgentConfig, ModelRouteConfig};

    #[test]
    fn primary_is_tried_once_after_cooldown_and_returns_after_a_successful_probe() {
        let availability = PrimaryAvailability::default();
        assert_eq!(availability.try_primary(true), Some(PrimaryAttempt::Normal));
        availability.record(false);
        assert_eq!(availability.try_primary(true), None);
        *availability.0.lock().unwrap() = Some(Instant::now());
        assert_eq!(availability.try_primary(true), Some(PrimaryAttempt::Probe));
        assert_eq!(availability.try_primary(true), None);
        availability.record(true);
        assert_eq!(availability.try_primary(true), Some(PrimaryAttempt::Normal));
    }

    #[tokio::test]
    async fn a_permanent_probe_rejection_uses_a_working_fallback_or_returns_an_error() -> Result<()>
    {
        async fn provider(
            reject: Arc<AtomicBool>,
            requests: Arc<Mutex<Vec<serde_json::Value>>>,
        ) -> Result<String> {
            let app = Router::new().route("/v1beta/models/{model}", post(
                move |Json(body): Json<serde_json::Value>| {
                    let reject = Arc::clone(&reject);
                    requests.lock().unwrap().push(body);
                    async move {
                    if reject.load(Ordering::Relaxed) {
                        return (StatusCode::BAD_REQUEST, "context too long").into_response();
                    }
                    Json(json!({"candidates":[{"content":{"role":"model","parts":[{"text":"ok"}]},
                        "finishReason":"STOP"}]})).into_response()
                    }
                },
            ));
            let socket = TcpListener::bind("127.0.0.1:0").await?;
            let addr = socket.local_addr()?;
            tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
            Ok(format!("http://{addr}"))
        }
        let reject_backup = Arc::new(AtomicBool::new(true));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let mut cfg = AgentConfig::default();
        cfg.models.main.api_base_url =
            provider(Arc::new(AtomicBool::new(true)), Arc::default()).await?;
        cfg.models.main.api_key = Some("fixture-main".into());
        cfg.models.main_fallback = Some(ModelRouteConfig {
            api_base_url: provider(Arc::clone(&reject_backup), Arc::clone(&requests)).await?,
            api_key: Some("fixture-backup".into()),
            temperature: 0.8,
            reasoning_effort: Some("high".into()),
            ..ModelRouteConfig::default()
        });
        let registry = ModelRegistry::new(cfg);
        let availability = PrimaryAvailability(Mutex::new(Some(Instant::now())));
        let mut models = TurnModels::new(&registry, &availability, None)?;
        let spec = AgentBuilder::new(models.builder_model().clone())
            .temperature(0.4)
            .reasoning(rig_core::completion::Effort::Low)
            .build()
            .run_spec();
        let prepare = |model: &Model, _: &BTreeSet<&'static str>| {
            prepare_request(
                &spec,
                &model.capabilities().completion,
                Message::user("fixture"),
                &[],
                Vec::new(),
                None,
                None,
            )
            .map_err(Box::new)
        };
        let error = models
            .call(prepare)
            .await
            .expect_err("both routes reject this request");
        assert_eq!(
            error
                .downcast_ref::<PromptError>()
                .and_then(PromptError::provider_response_status),
            Some(StatusCode::BAD_REQUEST)
        );
        assert!(!availability.cooling_down());

        availability.record(false);
        let mut models = TurnModels::new(&registry, &availability, None)?;
        let error = models
            .call(prepare)
            .await
            .expect_err("fallback rejected during cooldown");
        assert_eq!(
            error
                .downcast_ref::<PromptError>()
                .and_then(PromptError::provider_response_status),
            Some(StatusCode::BAD_REQUEST)
        );
        reject_backup.store(false, Ordering::Relaxed);
        let mut models = TurnModels::new(&registry, &availability, None)?;
        models.call(prepare).await?;
        assert!(models.using_fallback());
        let requests = requests.lock().unwrap();
        let generation = &requests.last().unwrap()["generationConfig"];
        assert_eq!(generation["temperature"], 0.8);
        assert_eq!(generation["thinkingConfig"]["thinkingLevel"], "high");
        Ok(())
    }
}

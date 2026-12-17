//! Startup-only model fallback, with concrete provider pinning after the first response.

use std::sync::{
    Arc, RwLock,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use async_trait::async_trait;
use cocoa::persistence::SqliteStore;
use cocoa_core::model::{
    ModelError, ModelProvider, ModelRequest, ModelResponse, RequestAccounting, RequestTokenBudget,
    SummaryRequest,
};
use cocoa_llm::{ExecutionMode, Provider, ProviderKind, ProviderOptions, SpeedMode};
use tokio_util::sync::CancellationToken;

use crate::config::{ConfigError, ResolvedAlias};

pub(crate) struct StartupModel {
    choices: Vec<Arc<Choice>>,
    active_override: RwLock<Option<SpeedOverride>>,
    selected: AtomicUsize,
    pinned: AtomicBool,
    request_bytes: usize,
    store: Option<SqliteStore>,
    admission: tokio::sync::Mutex<()>,
    session_id: String,
}

struct Choice {
    settings: ResolvedAlias,
    provider: Provider,
}

struct SpeedOverride {
    candidate: usize,
    choice: Arc<Choice>,
}

impl StartupModel {
    /// Prepare the selected model and eligible fallbacks without making inference calls.
    /// Missing credentials skip only the affected choice, never its credential source.
    ///
    /// # Errors
    /// Reject an empty list or a list whose providers cannot initialize.
    pub fn new(
        candidates: Vec<ResolvedAlias>,
        session_id: &str,
        request_bytes: usize,
        store: Option<SqliteStore>,
    ) -> Result<Self, ConfigError> {
        let mut choices = Vec::with_capacity(candidates.len());
        let mut last_error = ConfigError::AliasChoices;
        for mut settings in candidates {
            let prepared = (|| {
                settings.api_key = settings.resolve_api_key()?;
                prepare(&settings, session_id)
            })();
            match prepared {
                Ok(provider) => choices.push(Arc::new(Choice { settings, provider })),
                Err(error) => last_error = error,
            }
        }
        if choices.is_empty() {
            return Err(last_error);
        }
        Ok(Self {
            choices,
            active_override: RwLock::new(None),
            selected: AtomicUsize::new(0),
            pinned: AtomicBool::new(false),
            request_bytes,
            store,
            admission: tokio::sync::Mutex::new(()),
            session_id: session_id.into(),
        })
    }

    /// Snapshot the active caller profile, including any selected startup fallback.
    pub(crate) fn current_settings(&self) -> ResolvedAlias {
        self.current().settings.clone()
    }

    /// Restore an already durable speed before exposing a resumed provider.
    pub(crate) fn restore_speed(&mut self, speed: Option<SpeedMode>) -> Result<(), ConfigError> {
        if let Some(choice) = self.prepare_speed(speed)? {
            *self
                .active_override
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(choice);
        }
        Ok(())
    }

    /// Swap the active profile between turns. Previously acquired choices are immutable.
    pub(crate) async fn set_speed(
        &self,
        speed: Option<SpeedMode>,
    ) -> Result<(), crate::session::CommandError> {
        let _admission = self.admission.try_lock().map_err(|_| ConfigError::Busy)?;
        if let Some(choice) = self.prepare_speed(speed)? {
            if let Some(store) = &self.store {
                let settings = &self.choices[choice.candidate].settings;
                store
                    .set_root_speed(
                        settings.effective_settings()?,
                        protocol(settings.kind),
                        speed,
                    )
                    .await?;
            }
            *self
                .active_override
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(choice);
        }
        Ok(())
    }

    fn prepare_speed(
        &self,
        speed: Option<SpeedMode>,
    ) -> Result<Option<SpeedOverride>, ConfigError> {
        let candidate = self.selected.load(Ordering::Acquire);
        let mut settings = self.choice(candidate).settings.clone();
        if settings.speed == speed {
            return Ok(None);
        }
        settings.speed = speed;
        let provider = prepare(&settings, &self.session_id)?;
        Ok(Some(SpeedOverride {
            candidate,
            choice: Arc::new(Choice { settings, provider }),
        }))
    }

    fn current(&self) -> Arc<Choice> {
        self.choice(self.selected.load(Ordering::Acquire))
    }

    fn choice(&self, candidate: usize) -> Arc<Choice> {
        self.active_override
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .filter(|active| active.candidate == candidate)
            .map_or_else(
                || self.choices[candidate].clone(),
                |active| active.choice.clone(),
            )
    }

    fn pin(&self) -> Result<(), ModelError> {
        let Some(store) = &self.store else {
            return Ok(());
        };
        let choice = self.current();
        let settings = &choice.settings;
        let profile = self.choices[self.selected.load(Ordering::Acquire)]
            .settings
            .effective_settings()
            .map_err(|_| ModelError::Protocol {
                message: "cannot pin startup model settings".into(),
            })?;
        store
            .select_initial_model(profile, protocol(settings.kind), settings.speed)
            .map_err(|_| ModelError::Protocol {
                message: "cannot pin startup model settings".into(),
            })
    }
}

#[async_trait]
impl ModelProvider for StartupModel {
    async fn summarize_accounted(
        &self,
        request: SummaryRequest,
        context: &ModelRequest,
        input_bytes: usize,
        cancellation: CancellationToken,
        accounting: RequestAccounting,
    ) -> Result<String, ModelError> {
        self.current()
            .provider
            .summarize_accounted(request, context, input_bytes, cancellation, accounting)
            .await
    }

    fn request_bytes(&self, request: &ModelRequest) -> Result<Option<usize>, ModelError> {
        self.current().provider.request_bytes(request)
    }

    fn request_token_budget(
        &self,
        request: &ModelRequest,
    ) -> Result<Option<RequestTokenBudget>, ModelError> {
        self.current().provider.request_token_budget(request)
    }

    async fn summarize(
        &self,
        request: SummaryRequest,
        cancellation: CancellationToken,
    ) -> Result<String, ModelError> {
        self.current()
            .provider
            .summarize(request, cancellation)
            .await
    }

    async fn summarize_with_context(
        &self,
        request: SummaryRequest,
        context: &ModelRequest,
        input_bytes: usize,
        cancellation: CancellationToken,
    ) -> Result<String, ModelError> {
        self.current()
            .provider
            .summarize_with_context(request, context, input_bytes, cancellation)
            .await
    }

    async fn respond(
        &self,
        request: ModelRequest,
        cancellation: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        self.respond_accounted(request, cancellation, RequestAccounting::default())
            .await
    }

    async fn respond_accounted(
        &self,
        request: ModelRequest,
        cancellation: CancellationToken,
        accounting: RequestAccounting,
    ) -> Result<ModelResponse, ModelError> {
        let _admission = self
            .admission
            .try_lock()
            .map_err(|_| ModelError::Transport {
                message: "concurrent model request".into(),
            })?;
        let startup = !self.pinned.swap(true, Ordering::AcqRel);
        if !startup {
            let result = self
                .current()
                .provider
                .respond_accounted(request, cancellation, accounting)
                .await;
            if result.is_ok() {
                self.pin()?;
            }
            return result;
        }
        for _ in 0..self.choices.len() {
            if cancellation.is_cancelled() {
                return Err(ModelError::Cancelled);
            }
            let choice = self.current();
            if choice
                .provider
                .request_bytes(&request)?
                .is_some_and(|bytes| bytes > self.request_bytes)
            {
                return Err(ModelError::Protocol {
                    message: "startup model exceeds the encoded request budget".into(),
                });
            }
            let result = choice
                .provider
                .respond_accounted(request.clone(), cancellation.clone(), accounting.clone())
                .await;
            let selected = self.selected.load(Ordering::Acquire);
            if matches!(result, Err(ModelError::Rejected { .. }))
                && startup
                && selected + 1 < self.choices.len()
                && !cancellation.is_cancelled()
            {
                self.selected.store(selected + 1, Ordering::Release);
                continue;
            }
            if result.is_ok() {
                self.pin()?;
            }
            return result;
        }
        unreachable!("a bounded attempt either selects its next choice or returns")
    }
}

fn protocol(kind: ProviderKind) -> &'static str {
    if kind == ProviderKind::Anthropic {
        "anthropic-messages-v1"
    } else if kind.is_chat_completions() {
        "chat-completions-v1"
    } else {
        "openai-responses-v1"
    }
}

fn prepare(settings: &ResolvedAlias, session_id: &str) -> Result<Provider, ConfigError> {
    let credentials = settings.subscription_credentials()?;
    let options = ProviderOptions {
        kind: settings.kind,
        endpoint: settings.endpoint.clone(),
        model: settings.model.clone(),
        api_key: settings.api_key.clone(),
        execution: ExecutionMode::Enabled,
        thinking_level: settings.thinking_level,
        speed: settings.speed,
        session_id: session_id.into(),
    };
    let mut provider = match credentials {
        Some(credentials) => Provider::chatgpt(options, credentials),
        None => Provider::with_transport(options, crate::inference_transport()),
    }
    .map_err(ConfigError::AliasOptions)?;
    provider
        .set_model_limits(settings.model_limits)
        .map_err(ConfigError::AliasOptions)?;
    if settings.reasoning_summary {
        provider
            .enable_reasoning_summary()
            .map_err(ConfigError::AliasOptions)?;
    }
    Ok(provider)
}

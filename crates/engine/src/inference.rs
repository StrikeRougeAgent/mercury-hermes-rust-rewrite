//! Profile-owned structured completion and embeddings for stock plugins.

use crate::{
    Config, accounts,
    credentials::{EndpointStore, scope_for},
    fallback::{Chain, ProviderRoutingPolicy, RequiredCapabilities, routes as fallback_routes},
    models::{GenerationOptions, NativeRoute},
    portal,
    provider::{self, Provider},
    settings::ProfileSettings,
    usage::tokens::{Meter, Usage},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{collections::HashSet, path::{Path, PathBuf}};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ModelIdentity {
    pub provider: String,
    pub model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wire: Option<crate::cliproxyapi::Wire>,
}

/// A selected provider and its group, carried together through inference.
#[derive(Clone, PartialEq, Eq, Default)]
pub struct ProviderRoute {
    pub config: Config,
    pub group: Option<String>,
    pub endpoint_id: Option<String>,
    pub wire: Option<crate::cliproxyapi::Wire>,
    /// The saved native route (OpenCode Go protocol and catalog metadata), when known.
    pub native: NativeRoute,
    /// The conversation's OpenCode session, when this route belongs to a chat turn.
    pub session_id: String,
}

impl ProviderRoute {
    pub fn new(config: Config, group: Option<String>) -> Self {
        Self {
            config,
            group,
            endpoint_id: None,
            wire: None,
            native: NativeRoute::default(),
            session_id: String::new(),
        }
    }
    pub fn with_wire(mut self, wire: Option<crate::cliproxyapi::Wire>) -> Self { self.wire = wire; self }
    pub fn with_native(mut self, native: NativeRoute) -> Self { self.native = native; self }
    pub fn with_session(mut self, session_id: String) -> Self { self.session_id = session_id; self }
}

/// Fingerprint the actual effective destination without exposing routing or credential material.
pub(crate) fn effective_identity(provider: &Provider) -> ModelIdentity {
    let config = provider.config();
    let group = provider.options().provider_group.clone();
    let wire = provider.wire();
    let selected = config.cliproxyapi.as_deref()
        .and_then(|settings| settings.selected_route(&config.model, group.as_deref()))
        .and_then(|selection| selection.base_url.as_deref());
    let mut scope = scope_for(&config.base_url, config.kind).unwrap_or_else(|_| "unavailable".into());
    if group.is_some() || selected.is_some() {
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        digest.update(provider.endpoint().as_str().as_bytes());
        digest.update(&[0]);
        digest.update(group.as_deref().unwrap_or("").as_bytes());
        digest.update(&[0]);
        if let Some(wire) = wire { digest.update(wire.as_str().as_bytes()); }
        let suffix: String = digest.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
        scope = format!("{scope}#{suffix}");
    }
    if let Some(member) = &provider.pool_member {
        // Attribute to a saved account without storing its display name or key.
        let digest = ring::digest::digest(&ring::digest::SHA256, member.id.as_bytes());
        let suffix: String = digest.as_ref()[..12].iter().map(|b| format!("{b:02x}")).collect();
        scope.push_str(&format!("#pool-{suffix}"));
    }
    ModelIdentity { provider: scope, model: config.model.trim().to_owned(), group, wire }
}

/// A Mercury-owned provider and authentication selection for one inference route.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InferenceTarget {
    Chat,
    Endpoint(String),
    Account(String),
}

impl InferenceTarget {
    pub fn parse(key: &str) -> Result<Self> {
        if key == "chat" {
            return Ok(Self::Chat);
        }
        if key.starts_with("cpa-") {
            validate_endpoint_id(key)?;
            return Ok(Self::Endpoint(key.into()));
        }
        if let Some(id) = key.strip_prefix("endpoint:") {
            validate_endpoint_id(id)?;
            return Ok(Self::Endpoint(key.into()));
        }
        if let Some(id) = key.strip_prefix("account:") {
            account_endpoint(id)?;
            return Ok(Self::Account(id.into()));
        }
        anyhow::bail!("Invalid Mercury inference target")
    }

    pub fn key(&self) -> String {
        match self {
            Self::Chat => "chat".into(),
            Self::Endpoint(id) if id.starts_with("endpoint:") || id.starts_with("cpa-") => id.clone(),
            Self::Endpoint(id) => format!("endpoint:{id}"),
            Self::Account(id) => format!("account:{id}"),
        }
    }

    pub fn resolve(&self, home: &Path, chat: Option<&ProviderRoute>, model: Option<&str>) -> Result<ProviderRoute> {
        let route = self.resolve_selection(home, chat, model)?;
        route.config.validate()?;
        Ok(route)
    }

    /// Resolve an endpoint and group for model discovery before a model is selected.
    /// The returned route must still be fully validated before inference.
    pub fn resolve_catalog(&self, home: &Path, chat: Option<&ProviderRoute>) -> Result<ProviderRoute> {
        self.resolve_selection(home, chat, None)
    }

    fn resolve_selection(&self, home: &Path, chat: Option<&ProviderRoute>, model: Option<&str>) -> Result<ProviderRoute> {
        let mut route = match self {
            Self::Chat => chat.cloned().context("Select an explicit embedding endpoint")?,
            Self::Endpoint(id) => {
                validate_endpoint_id(id)?;
                let name = if id.starts_with("endpoint:") { id.clone() }
                    else if id.contains(':') { format!("endpoint:{id}") } else { id.clone() };
                let store = EndpointStore::open(&home.join("providers"))?;
                let (id, config, group) = store.model_route(&name)?;
                let mut route = ProviderRoute::new(config, group)
                    .with_native(store.native_route(&id)?.unwrap_or_default());
                route.endpoint_id = Some(id);
                route
            }
            Self::Account(id) => {
                let (base_url, default_model) = account_endpoint(id)?;
                ProviderRoute::new(Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None,
                    base_url: base_url.into(), model: default_model.into(), api_key: String::new() }, None)
            }
        };
        route.config.base_url = scope_for(&route.config.base_url, route.config.kind)?;
        if model.is_some_and(|selected| selected.trim() != route.config.model.trim()) {
            route.wire = None;
        }
        route.config.model = model.unwrap_or(&route.config.model).trim().to_owned();
        Ok(route)
    }


}

fn validate_endpoint_id(id: &str) -> Result<()> {
    ensure!(
        !id.trim().is_empty() && !id.chars().any(char::is_control),
        "Invalid Mercury endpoint ID"
    );
    Ok(())
}

fn account_endpoint(id: &str) -> Result<(&'static str, &'static str)> {
    if id == "nous" {
        return Ok((portal::INFERENCE, portal::AUTO_MODEL));
    }
    let account = accounts::provider(id)
        .filter(|account| {
            accounts::for_base_url(account.base_url).is_some_and(|managed| managed.id == id)
        })
        .context("Mercury does not provide managed inference for this account")?;
    Ok((account.base_url, account.default_model))
}

struct TaskProvider {
    provider: Provider,
    identity: ModelIdentity,
}

impl TaskProvider {
    async fn open(mut config: Config, options: GenerationOptions) -> Result<Self> {
        // Portal can use separate inference origins and resolve an automatic model.
        // Pin the effective route, keeping its managed credential out of the binding.
        let identity = if portal::is_portal(&config.base_url) && config.api_key.is_empty() {
            let resolved = Provider::resolve_config(config.clone()).await?;
            config.model.clone_from(&resolved.model);
            model_identity(&resolved)?
        } else {
            model_identity(&config)?
        };
        let provider = Provider::new_with_options(config, options)?;
        Ok(Self { provider, identity })
    }

    async fn refreshed(&self) -> Result<Option<Provider>> {
        match self.refreshed_checked().await {
            Ok(provider) => Ok(provider),
            Err(RefreshError::Auth(error) | RefreshError::RouteChanged(error)) => Err(error),
        }
    }

    async fn refreshed_checked(&self) -> std::result::Result<Option<Provider>, RefreshError> {
        let provider = self
            .provider
            .resolve_for_inference()
            .await
            .map_err(RefreshError::Auth)?;
        if let Some(provider) = &provider {
            let current = model_identity(provider.config()).map_err(RefreshError::RouteChanged)?;
            if current != self.identity {
                return Err(RefreshError::RouteChanged(anyhow::anyhow!(
                    "The Mercury provider route changed after it was bound"
                )));
            }
        }
        Ok(provider)
    }
}

enum RefreshError {
    Auth(anyhow::Error),
    RouteChanged(anyhow::Error),
}

fn model_identity(config: &Config) -> Result<ModelIdentity> {
    Ok(ModelIdentity {
        provider: scope_for(&config.base_url, config.kind)?,
        model: config.model.trim().to_owned(),
        group: None,
        wire: None,
    })
}

/// A single local function and the limits of its structured continuation.
pub struct StructuredTool<'a> {
    pub name: &'a str,
    pub schema: &'a Value,
    pub max_results: usize,
    pub max_input_bytes: usize,
}

pub struct CompletionInference {
    task: TaskProvider,
    home: PathBuf,
    allow_fallback: bool,
    primary: Config,
    options: GenerationOptions,
    routing: ProviderRoutingPolicy,
}

macro_rules! run_structured {
    ($self:expr, $tools:expr, $may_fallback:expr, |$provider:ident| $call:expr) => { async {
        let (active_identity, first_error) = match $self.task.refreshed_checked().await {
            Ok(refreshed) => {
                let active = refreshed.as_ref().unwrap_or(&$self.task.provider);
                let first = {
                    let $provider = active;
                    $call
                };
                match first {
                    Ok(value) => return Ok((value, effective_identity(active))),
                    Err(error) if !$may_fallback || !provider::can_fallback(&error) => return Err(error),
                    Err(error) => (active.route_identity(), error),
                }
            }
            Err(RefreshError::RouteChanged(error)) => return Err(error),
            Err(RefreshError::Auth(error)) => ($self.task.provider.route_identity(), error),
        };
        let Some(mut chain) = $self.fallback_chain($tools) else {
            return Err(first_error);
        };
        let mut tried = HashSet::from([active_identity]);
        let mut last_error = first_error;
        while let Some(next) = chain.next(&$self.home, &mut tried).await {
            if next.validate_structured_options().is_err() {
                continue;
            }
            let attempt = {
                let $provider = &next;
                $call
            };
            match attempt {
                Ok(value) => return Ok((value, effective_identity(&next))),
                Err(err) if $may_fallback && provider::can_fallback(&err) => last_error = err,
                Err(err) => return Err(err),
            }
        }
        Err(chain.exhaustion_error(last_error))
    }.await };
}

impl CompletionInference {
    pub async fn open(
        home: &Path,
        chat: &Config,
        target: &InferenceTarget,
        model: Option<&str>,
        reasoning_effort: Option<&str>,
    ) -> Result<Self> {
        Self::open_route(home, &ProviderRoute::new(chat.clone(), None), target, model, reasoning_effort).await
    }

    pub async fn open_route(
        home: &Path, chat: &ProviderRoute, target: &InferenceTarget,
        model: Option<&str>, reasoning_effort: Option<&str>,
    ) -> Result<Self> {
        let options = GenerationOptions { reasoning_effort: reasoning_effort.map(str::to_owned), ..Default::default() };
        Self::with_route_options(home, chat, target, model, options).await
    }

    pub(crate) async fn with_route_options(
        home: &Path, chat: &ProviderRoute, target: &InferenceTarget, model: Option<&str>,
        mut options: GenerationOptions,
    ) -> Result<Self> {
        let route = target.resolve(home, Some(chat), model)?;
        options.provider_group = route.group;
        options.fill_native_route(&route.native);
        if options.session_id.is_empty() {
            options.session_id.clone_from(&route.session_id);
        }
        let settings = ProfileSettings::load(home).unwrap_or_default();
        let routing = settings.provider_routing.unwrap_or_default();
        let config = route.config;
        let wire = route.wire;
        options.reasoning_object =
            reqwest::Url::parse(&config.base_url)?.host_str() == Some("openrouter.ai");
        options.openrouter_provider = routing.openrouter_provider_json(&config.model);
        options.validate()?;
        let primary = config.clone();
        let saved_options = options.clone();
        let mut task = TaskProvider::open(config, options).await?;
        task.provider = task.provider.with_model_route().await?.override_wire(wire)?;
        if task.provider.config().kind == crate::ProviderKind::CliProxyApi {
            task.identity = effective_identity(&task.provider);
        }
        task.provider.validate_structured_options()?;
        Ok(Self {
            task,
            home: home.to_path_buf(),
            allow_fallback: *target == InferenceTarget::Chat,
            primary,
            options: saved_options,
            routing,
        })
    }

    pub fn route(&self) -> &ModelIdentity {
        &self.task.identity
    }

    /// Whether the selected configuration supplied its own key before provider resolution.
    pub fn has_explicit_key(&self) -> bool {
        !self.primary.api_key.trim().is_empty()
    }

    pub fn classification(&self) -> crate::fallback::RouteClassification {
        self.task.provider.classify()
    }

    /// Check whether the saved endpoint still resolves to this completion's configuration.
    pub fn matches_saved_endpoint(
        &self,
        home: &Path,
        id: &str,
        model: Option<&str>,
    ) -> Result<bool> {
        let current = InferenceTarget::Endpoint(id.to_owned()).resolve(home, None, model)?;
        Ok(&current.config == self.task.provider.config() && current.group == self.task.provider.options().provider_group)
    }

    fn fallback_chain(&self, tools: bool) -> Option<Chain> {
        if !self.allow_fallback {
            return None;
        }
        let settings = ProfileSettings::load(&self.home).unwrap_or_default();
        let routes = fallback_routes(&self.home, &settings, false);
        if routes.is_empty() {
            return None;
        }
        let routing = settings.provider_routing.unwrap_or_else(|| self.routing.clone());
        let required = RequiredCapabilities {
            tools,
            images: false,
            pdf: false,
            audio: false,
            reasoning: self.options.requires_reasoning(),
            structured_output: true,
        };
        Some(
            Chain::new(self.primary.clone(), self.options.clone(), routes)
                .with_policy(routing)
                .with_required(required),
        )
    }

    pub async fn complete_json(
        &self,
        system: &str,
        input: &str,
        name: &str,
        schema: &Value,
    ) -> Result<Value> {
        self.complete_json_with_route(system, input, name, schema).await.map(|(value, _)| value)
    }

    /// `complete_json` that also adds what each provider reply reported to `meter`. The meter
    /// keeps its figure when the answer is rejected or this future is dropped.
    pub async fn complete_json_metered(
        &self,
        system: &str,
        input: &str,
        name: &str,
        schema: &Value,
        meter: &Meter,
    ) -> Result<Value> {
        run_structured!(self, false, true, |provider| {
            provider.complete_json(system, input, name, schema, meter).await
        }).map(|(value, _)| value)
    }

    /// The price of `usage` on the selected route in millionths of a US dollar. `None` unless the
    /// profile's `prompt_cache_prices` names this exact endpoint and model.
    pub fn estimate_micros(&self, usage: &Usage) -> Option<u64> {
        let settings = ProfileSettings::load(&self.home).ok()?;
        settings
            .prompt_cache_prices
            .iter()
            .find(|price| price.names(self.task.provider.config()))
            .map(|price| price.cost(*usage))
    }

    pub(crate) async fn complete_json_with_route(
        &self,
        system: &str,
        input: &str,
        name: &str,
        schema: &Value,
    ) -> Result<(Value, ModelIdentity)> {
        run_structured!(self, false, true, |provider| {
            provider.complete_json(system, input, name, schema, &Meter::default()).await
        })
    }

    pub async fn complete_json_with_tool(
        &self,
        system: &str,
        input: &str,
        name: &str,
        schema: &Value,
        tool: StructuredTool<'_>,
        run: &mut dyn FnMut(Value) -> Result<Value>,
    ) -> Result<Value> {
        let tool_invoked = std::sync::atomic::AtomicBool::new(false);
        let mut tracked = |args: Value| {
            tool_invoked.store(true, std::sync::atomic::Ordering::Relaxed);
            run(args)
        };
        run_structured!(self, true, !tool_invoked.load(std::sync::atomic::Ordering::Relaxed), |provider| {
            provider
                .complete_json_with_tool(system, input, name, schema, StructuredTool { ..tool }, &mut tracked)
                .await
        }).map(|(value, _)| value)
    }
}

pub struct EmbeddingInference {
    task: TaskProvider,
    embedding_url: reqwest::Url,
    dimensions: u32,
}

impl EmbeddingInference {
    pub async fn open(
        home: &Path,
        target: &InferenceTarget,
        model: Option<&str>,
        dimensions: u32,
    ) -> Result<Self> {
        ensure!(dimensions > 0, "Embedding dimensions must be positive");
        let route = target.resolve(home, None, model)?;
        let config = route.config;
        ensure!(
            !portal::is_portal(&config.base_url) || config.model != portal::AUTO_MODEL,
            "Select an explicit Nous embedding model"
        );
        let options = GenerationOptions { provider_group: route.group, ..Default::default() };
        let mut task = TaskProvider::open(config, options).await?;
        let embedding_url = task.provider.embedding_url()?;
        // Preserve the legacy identity for unchanged routes while separating selected
        // groups and per-model destinations. Only a digest of the route is persisted.
        let group = task.provider.options().provider_group.as_deref();
        let selected = task.provider.config().cliproxyapi.as_deref()
            .and_then(|settings| settings.selected_route(&task.provider.config().model, group))
            .and_then(|route| route.base_url.as_deref());
        if group.is_some() || selected.is_some() {
            let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
            digest.update(embedding_url.as_str().as_bytes());
            digest.update(&[0]);
            digest.update(group.unwrap_or("").as_bytes());
            let suffix: String = digest.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
            task.identity.provider = format!("{}#{}", task.identity.provider, suffix);
        }
        Ok(Self {
            task,
            embedding_url,
            dimensions,
        })
    }

    pub fn route(&self) -> &ModelIdentity {
        &self.task.identity
    }

    pub fn dimensions(&self) -> u32 {
        self.dimensions
    }

    pub async fn embed(
        &self,
        inputs: &[String],
        max_response_bytes: usize,
    ) -> Result<Vec<Vec<f32>>> {
        if inputs.is_empty() {
            return Ok(Vec::new());
        }
        if let Some(provider) = self.task.refreshed().await? {
            let url = provider.embedding_url()?;
            return provider
                .embed(&url, self.dimensions, inputs, max_response_bytes)
                .await;
        }
        self.task
            .provider
            .embed(
                &self.embedding_url,
                self.dimensions,
                inputs,
                max_response_bytes,
            )
            .await
    }
}

#[cfg(test)]
mod tests;

//! CLIProxyAPI discovery and inference routes. Catalog I/O always uses the proxy client key.
mod catalog;
mod command;
mod configuration;
mod management;
mod persisted;
mod quota;
mod status;
mod storage;
#[cfg(test)]
mod tests;

use anyhow::{Context, Result};
use futures_util::future::BoxFuture;
use hermes_engine::{
    Config, ProviderKind,
    cliproxyapi::{CliproxyApiOptions, GroupOverride, Wire, root, url, valid_group},
    models::{Model, ModelMetadata as Metadata, ModelRoute, ProviderCatalog, read_catalog, register_cliproxyapi},
};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    sync::{Arc, LazyLock, Mutex, Once},
    time::{Duration, Instant},
};
use tokio::sync::Mutex as AsyncMutex;

const CATALOG_TTL: Duration = Duration::from_secs(30);
const CATALOG_TIMEOUT: Duration = Duration::from_secs(5);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(28);
const RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_CACHED_ENDPOINTS: usize = 16;

struct CliProxyApi;

pub fn register() {
    register_cliproxyapi(&CliProxyApi);
}

impl ProviderCatalog for CliProxyApi {
    fn cached(&self, config: &Config) -> Option<Vec<Model>> {
        cached_catalog(config)
    }

    fn discover<'a>(
        &self,
        config: &'a Config,
        client: &'a Client,
        refresh: bool,
    ) -> BoxFuture<'a, Result<Vec<Model>>> {
        Box::pin(discover(config, client, refresh))
    }

    fn route<'a>(
        &self,
        config: &'a Config,
        client: &'a Client,
        group: Option<&'a str>,
    ) -> BoxFuture<'a, ModelRoute> {
        Box::pin(resolve_route(config, client, group))
    }

    fn context_length(&self, config: &Config) -> Option<u64> {
        context_length(config)
    }

    fn identity(&self, config: &Config) -> Option<[u8; 32]> {
        identity(config)
    }

    fn group_label<'a>(&self, group: &'a str) -> &'a str {
        group_label(group)
    }

    fn report<'a>(
        &self,
        config: &'a Config,
        client: &'a Client,
        group: Option<&'a str>,
        detail: bool,
        live: bool,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(status::report(config, client, group, detail, live))
    }

    fn command<'a>(
        &self,
        root: &'a std::path::Path,
        config: Config,
        args: &'a str,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(command::run(root, config, args))
    }

    fn command_enabled(&self, profile: &std::path::Path) -> bool {
        configuration::status_enabled(profile)
    }

    fn fallbacks(&self, profile: &std::path::Path) -> hermes_engine::fallback::ImportedFallbacks {
        configuration::fallbacks(profile)
    }

    fn endpoints(
        &self,
        profile: &std::path::Path,
    ) -> Vec<hermes_engine::models::ConfiguredEndpoint> {
        configuration::endpoints(profile)
    }

    fn credential_variables(&self, profile: &std::path::Path) -> Vec<String> {
        configuration::credential_variables(profile)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Protocol {
    OpenAi,
    Anthropic,
    Responses,
}

impl From<Wire> for Protocol {
    fn from(wire: Wire) -> Self {
        match wire {
            Wire::ChatCompletions => Self::OpenAi,
            Wire::AnthropicMessages => Self::Anthropic,
            Wire::CodexResponses => Self::Responses,
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
pub(crate) struct Route {
    pub protocol: Protocol,
    pub metadata: Metadata,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub group_metadata: BTreeMap<String, Metadata>,
}

fn owner_group(model_id: &str, owner: Option<&str>) -> String {
    // CLIProxyAPI namespaces Devin models and can prepend the credential prefix.
    // Its owned_by field still identifies the model vendor.
    let devin = |id: &str| {
        id.strip_prefix("devin/")
            .is_some_and(|model| !model.is_empty())
    };
    if devin(model_id) || model_id.split_once('/').is_some_and(|(_, id)| devin(id)) {
        return "devin".into();
    }
    let owner = owner.unwrap_or_default().trim().to_ascii_lowercase();
    match owner.as_str() {
        "anthropic" => "claude".into(),
        "openai" => "codex".into(),
        "google" => "gemini".into(),
        "moonshot" => "kimi".into(),
        _ => provider_group(&owner).unwrap_or_else(|| "other".into()),
    }
}

fn provider_group(raw: &str) -> Option<String> {
    let raw = raw.trim().to_ascii_lowercase();
    let alias = match raw.as_str() {
        "kimi-ai" | "kimi.ai" | "kimi.com" => "kimi",
        "x-ai" | "grok" => "xai",
        "muse" => "meta",
        value => value,
    };
    let words: Vec<_> = alias
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let group = words.join("-");
    valid_group(&group).then_some(group)
}

pub fn group_label(group: &str) -> &str {
    match group {
        "claude" => "Claude",
        "codex" => "Codex",
        "gemini" => "Gemini",
        "xai" => "xAI",
        "meta" => "Meta",
        "kimi" => "Kimi",
        "kiro" => "Kiro",
        "antigravity" => "Antigravity",
        "devin" => "Devin",
        "openai-compatible" => "OpenAI-compatible",
        "other" => "Other",
        _ => group,
    }
}

fn native_protocol(group: &str) -> Option<Protocol> {
    match group {
        "claude" | "kimi" | "kiro" => Some(Protocol::Anthropic),
        "codex" | "xai" | "meta" => Some(Protocol::Responses),
        _ => None,
    }
}

fn protocol(group: &str, custom: Option<&GroupOverride>) -> Option<Protocol> {
    custom
        .and_then(|group| group.api_mode)
        .map(Into::into)
        .or_else(|| native_protocol(group))
        .or_else(|| {
            custom
                .is_none_or(|group| group.models.is_empty())
                .then_some(Protocol::OpenAi)
        })
}

fn wide_protocol(groups: &BTreeSet<&str>, settings: &CliproxyApiOptions) -> Protocol {
    let mut protocols = groups
        .iter()
        .filter_map(|group| protocol(group, settings.groups.get(*group)));
    let first = protocols.next().unwrap_or(Protocol::OpenAi);
    if protocols.all(|other| other == first) {
        first
    } else {
        Protocol::OpenAi
    }
}

fn key_digest(key: &str) -> [u8; 32] {
    let digest = ring::digest::digest(&ring::digest::SHA256, key.as_bytes());
    digest.as_ref().try_into().expect("SHA-256 digest")
}

#[derive(Clone)]
struct CatalogKey {
    root: Url,
    credentials_and_options: [u8; 32],
    route_digest: [u8; 32],
    legacy_digest: [u8; 32],
    source_digest: [u8; 32],
    legacy_source_digest: [u8; 32],
    management_binding: Option<[u8; 32]>,
    borrowed_management: bool,
}

impl PartialEq for CatalogKey {
    fn eq(&self, other: &Self) -> bool {
        self.root == other.root && self.credentials_and_options == other.credentials_and_options
    }
}

fn uses_configured_management_root(settings: &CliproxyApiOptions, root: &Url) -> bool {
    settings.imported.as_ref().and_then(|profile| profile.source_base.as_deref())
        .is_none_or(|configured| configured == root.as_str())
}

fn management_key_for<'a>(settings: &'a CliproxyApiOptions, root: &Url) -> &'a str {
    if uses_configured_management_root(settings, root) {
        settings.management_api_key.trim()
    } else {
        ""
    }
}

impl CatalogKey {
    fn new(config: &Config, endpoint: Url) -> Result<Self> {
        let mut digest = ring::digest::Context::new(&ring::digest::SHA256);
        digest.update(config.api_key.trim().as_bytes());
        digest.update(&[0]);
        let mut legacy = digest.clone();
        let mut source = digest.clone();
        let source_digest = finish_digest(source.clone());
        let mut management_binding = None;
        let mut borrowed_management = false;
        if let Some(settings) = &config.cliproxyapi {
            let mut settings = settings.as_ref().clone();
            if !uses_configured_management_root(&settings, &endpoint) {
                settings.management_api_key.clear();
                settings.management_binding = None;
            }
            legacy.update(&serde_json::to_vec(&settings)?);
            settings.management_api_key = settings.management_api_key.trim().to_owned();
            source.update(settings.management_api_key.as_bytes());
            if let Some(billing) = &mut settings.billing {
                billing.base_url = root(&billing.base_url)?.to_string();
                billing.api_key = billing.api_key.trim().to_owned();
            }
            settings.groups.retain(|_, group| {
                group.display_name.clear();
                group.billing_api_key = group.billing_api_key.trim().to_owned();
                *group != GroupOverride::default()
            });
            if !settings.management_api_key.is_empty() || settings.billing.is_some() || !settings.groups.is_empty() {
                digest.update(&serde_json::to_vec(&settings)?);
            }
            if let Some(binding) = settings.management_binding {
                let mut scoped = ring::digest::Context::new(&ring::digest::SHA256);
                scoped.update(&source_digest);
                scoped.update(&binding);
                management_binding = Some(finish_digest(scoped));
                borrowed_management = settings.management_api_key.is_empty();
                digest.update(b"\0management-binding\0");
                digest.update(&binding);
                legacy = digest.clone();
            }
            if let Some(profile) = &settings.imported
                && !profile.group_key_envs.is_empty()
            {
                digest.update(b"\0billing-bindings\0");
                digest.update(&serde_json::to_vec(&profile.group_key_envs.keys().collect::<Vec<_>>())?);
                legacy = digest.clone();
            }
        }
        if let Some(selection) = config.cliproxyapi.as_deref()
            .and_then(|settings| settings.imported.as_ref())
            .and_then(|profile| profile.selected.as_ref())
            .filter(|route| route.wire.is_some() || route.base_url.is_some())
        {
            digest.update(b"\0explicit-route\0");
            digest.update(&serde_json::to_vec(&(
                &selection.model, &selection.group, selection.wire, &selection.base_url,
            ))?);
            legacy = digest.clone();
        }
        let route_digest = finish_digest(digest.clone());
        if let Some(settings) = &config.cliproxyapi
            && !settings.metadata.is_empty()
        {
            digest.update(b"\0model-metadata\0");
            digest.update(&serde_json::to_vec(&settings.metadata)?);
            legacy = digest.clone();
        }
        Ok(Self {
            root: endpoint,
            credentials_and_options: finish_digest(digest),
            route_digest,
            legacy_digest: finish_digest(legacy),
            source_digest,
            legacy_source_digest: finish_digest(source),
            management_binding,
            borrowed_management,
        })
    }
}

fn finish_digest(digest: ring::digest::Context) -> [u8; 32] {
    digest.finish().as_ref().try_into().expect("SHA-256 digest")
}

#[derive(Clone, Serialize, Deserialize)]
struct SourceCatalog {
    fetched_at: i64,
    models: Vec<Model>,
    public: HashMap<String, Metadata>,
}

struct Snapshot {
    loaded: Instant,
    fetched_at: i64,
    restored: bool,
    extended: bool,
    models: Arc<[Model]>,
    routes: HashMap<String, Route>,
    billing: catalog::BillingLists,
}

#[derive(Default)]
struct State {
    snapshot: Option<Arc<Snapshot>>,
    retry_at: Option<Instant>,
}

struct Cache {
    seed: Once,
    state: Mutex<State>,
    refresh: Arc<AsyncMutex<()>>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            seed: Once::new(),
            state: Mutex::new(State::default()),
            refresh: Arc::new(AsyncMutex::new(())),
        }
    }
}

static CATALOGS: LazyLock<Mutex<VecDeque<(CatalogKey, Arc<Cache>)>>> =
    LazyLock::new(Default::default);
static DEFAULT_SETTINGS: LazyLock<CliproxyApiOptions> = LazyLock::new(Default::default);

#[derive(Clone)]
struct Source {
    root: Url,
    client: Client,
    config: Config,
}

impl Source {
    fn new(config: &Config, client: &Client) -> Result<Self> {
        Ok(Self {
            root: root(&config.base_url)?,
            client: client.clone(),
            config: config.clone(),
        })
    }

    fn settings(&self) -> &CliproxyApiOptions {
        self.config
            .cliproxyapi
            .as_deref()
            .unwrap_or(&DEFAULT_SETTINGS)
    }

    async fn load(
        &self,
        key: &CatalogKey,
        previous: Option<&Snapshot>,
        extended: bool,
    ) -> Result<(Snapshot, Option<SourceCatalog>)> {
        let settings = self.settings();
        let client_key = settings.source_client_key(&self.config.api_key)?;
        let request = catalog::request(&self.client, url(&self.root, "/v1/models"), client_key)
            .timeout(CATALOG_TIMEOUT);
        let models = read_catalog(request, |id, owner| Some(owner_group(id, owner))).await?;
        let known = models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<HashSet<_>>();
        let management_key = management_key_for(settings, &self.root);
        let last_billing = previous
            .map(|snapshot| snapshot.billing.clone())
            .unwrap_or_default();
        let (metadata, management, billing, registry) = if models.is_empty() {
            (HashMap::new(), management::Management::default(), last_billing, None)
        } else if extended {
            let (metadata, management, billing, registry) = tokio::join!(
                catalog::metadata(&self.client, &self.root, client_key, &known),
                management::refresh(&self.client, &self.root, management_key, key.management_binding),
                catalog::billing_lists(&self.client, settings, last_billing),
                catalog::registry::load(settings),
            );
            (metadata, management, billing?, registry)
        } else {
            let management = management::cached(&self.root, management_key, key.management_binding).await;
            (HashMap::new(), management, last_billing, catalog::registry::cached())
        };
        let source = extended.then(|| SourceCatalog {
            fetched_at: chrono::Utc::now().timestamp_millis(),
            models: models.clone(),
            public: metadata.clone(),
        });
        Ok((
            snapshot(models, metadata, management, billing, settings, registry.as_deref(), extended)?,
            source,
        ))
    }
}

fn snapshot(
    models: Vec<Model>,
    mut public: HashMap<String, Metadata>,
    management: management::Management,
    billing: catalog::BillingLists,
    settings: &CliproxyApiOptions,
    registry: Option<&serde_json::Value>,
    extended: bool,
) -> Result<Snapshot> {
    let mut actual = HashMap::<&str, BTreeSet<&str>>::new();
    for (group, members) in &management.members {
        for model in members {
            actual.entry(model).or_default().insert(group);
        }
    }
    let overrides: Vec<_> = settings
        .groups
        .iter()
        .filter(|(_, group)| !group.models.is_empty())
        .map(|(name, group)| Ok((name.as_str(), catalog::group_patterns(group)?)))
        .collect::<Result<_>>()?;
    let mut routes = HashMap::with_capacity(models.len());
    let mut catalog = Vec::with_capacity(models.len());
    for mut model in models {
        let mut groups = actual
            .get(model.id.as_str())
            .cloned()
            .unwrap_or_else(|| model.provider_groups.iter().map(String::as_str).collect());
        for (group, patterns) in &overrides {
            groups.remove(group);
            if patterns.iter().any(|pattern| pattern.matches(&model.id)) {
                groups.insert(group);
            }
        }
        let protocol = wide_protocol(&groups, settings);
        let memberships: Vec<String> = groups.into_iter().map(str::to_owned).collect();
        let definition = management.definitions.get(&model.id).or_else(|| {
            model
                .id
                .split_once('/')
                .and_then(|(_, base)| management.definitions.get(base))
        });
        let mut disclosed = Metadata::from(&model);
        if let Some(public) = public.remove(&model.id) {
            disclosed.merge(public);
        }
        if let Some(definition) = definition {
            disclosed.merge(definition.clone());
        }
        let defaults = catalog::registry::project(&model.id, &disclosed, settings.metadata.get(""), registry);
        for group in &memberships {
            let preference = settings.metadata.get(group);
            if preference.is_some() || settings.metadata.contains_key("") {
                let metadata = catalog::registry::project(&model.id, &disclosed, preference, registry);
                if metadata != defaults {
                    model.group_metadata.insert(group.clone(), metadata);
                }
            }
        }
        let group_metadata = model.group_metadata.clone();
        defaults.apply(&mut model);
        model.provider_groups = memberships;
        routes.insert(model.id.clone(), Route { protocol, metadata: defaults, group_metadata });
        catalog.push(model);
    }
    Ok(Snapshot {
        loaded: Instant::now(),
        fetched_at: chrono::Utc::now().timestamp_millis(),
        restored: false,
        extended,
        models: filter_billed(catalog, &billing, settings).into(),
        routes,
        billing,
    })
}

fn filter_billed(
    mut models: Vec<Model>,
    billing: &catalog::BillingLists,
    settings: &CliproxyApiOptions,
) -> Vec<Model> {
    if settings.billing.is_none() {
        return models;
    }
    let available = |group| {
        settings.billing_key(group).map(|key| billing.get(&key_digest(key)))
    };
    let default = available(None);
    let group_billing: HashMap<_, _> = settings
        .groups
        .keys()
        .map(|group| (group.as_str(), available(Some(group.as_str()))))
        .collect();
    models.retain_mut(|model| {
        let id = &model.id;
        model.provider_groups.retain(|group| {
            group_billing
                .get(group.as_str())
                .copied()
                .unwrap_or(default)
                .is_some_and(|sold| sold.is_none_or(|sold| sold.contains(id)))
        });
        model.group_metadata.retain(|group, _| model.provider_groups.contains(group));
        model.group_only = !default.is_some_and(|sold| sold.is_none_or(|sold| sold.contains(id)));
        !model.group_only || !model.provider_groups.is_empty()
    });
    models
}

fn discard_catalogs(root: &Url, only_borrowed_management: bool) {
    CATALOGS.lock().expect("CLIProxyAPI catalogs").retain(|(key, _)| {
        key.root != *root || (only_borrowed_management && !key.borrowed_management)
    });
}

fn cache_for(key: &CatalogKey) -> Arc<Cache> {
    let mut catalogs = CATALOGS.lock().expect("CLIProxyAPI catalogs");
    if let Some(index) = catalogs.iter().position(|(entry, _)| entry == key) {
        let entry = catalogs.remove(index).expect("catalog is present");
        let cache = entry.1.clone();
        catalogs.push_back(entry);
        return cache;
    }
    if catalogs.len() >= MAX_CACHED_ENDPOINTS {
        catalogs.pop_front();
    }
    let cache = Arc::new(Cache::default());
    catalogs.push_back((key.clone(), cache.clone()));
    cache
}

fn cached_catalog(config: &Config) -> Option<Vec<Model>> {
    if config.kind != ProviderKind::CliProxyApi {
        return None;
    }
    if let Some(settings) = &config.cliproxyapi {
        settings.validate(&config.api_key).ok()?;
        settings.source_client_key(&config.api_key).ok()?;
    }
    let key = CatalogKey::new(config, root(&config.base_url).ok()?).ok()?;
    let cache = cache_for(&key);
    cache.seed(&key, config);
    cache
        .snapshot()
        .filter(|snapshot| snapshot.extended)
        .map(|snapshot| snapshot.models.to_vec())
}

fn restore_source(key: &CatalogKey, config: &Config) -> Result<Option<Snapshot>> {
    let settings = config.cliproxyapi.as_deref().unwrap_or(&DEFAULT_SETTINGS);
    if let Some(source) = persisted::load_source(key)? {
        let billing = catalog::cached_billing(settings).unwrap_or_default();
        let management = management::cached_projection(
            &key.root,
            management_key_for(settings, &key.root),
            key.management_binding,
        ).unwrap_or_default();
        let mut restored = snapshot(
            source.models,
            source.public,
            management,
            billing,
            settings,
            catalog::registry::cached().as_deref(),
            true,
        )?;
        restored.loaded = persisted::loaded_at(source.fetched_at);
        restored.fetched_at = source.fetched_at;
        restored.restored = true;
        return Ok(Some(restored));
    }

    // Earlier builds stored complete unbilled catalogs under a route-specific key.
    // An exact match for the same source, management key and group rules can be reused.
    if key.borrowed_management || management::rejected(&key.root, settings.management_api_key.trim()) {
        return Ok(None);
    }
    let Some(_) = settings.billing else {
        return Ok(None);
    };
    let mut direct = settings.clone();
    direct.billing = None;
    for group in direct.groups.values_mut() {
        group.billing_api_key.clear();
    }
    let direct = Config {
        cliproxyapi: Some(Arc::new(direct)),
        ..config.clone()
    };
    let direct_key = CatalogKey::new(&direct, key.root.clone())?;
    let Some(mut restored) = persisted::load(&direct_key)? else {
        return Ok(None);
    };
    let billing = catalog::cached_billing(settings).unwrap_or_default();
    restored.models = filter_billed(restored.models.to_vec(), &billing, settings).into();
    restored.billing = billing;
    Ok(Some(restored))
}

impl Cache {
    fn seed(&self, key: &CatalogKey, config: &Config) {
        self.seed.call_once(|| {
            let settings = config.cliproxyapi.as_deref().unwrap_or(&DEFAULT_SETTINGS);
            let exact = if key.borrowed_management
                || management::rejected(&key.root, settings.management_api_key.trim())
            {
                None
            } else {
                persisted::load(key).ok().flatten()
            };
            let source = restore_source(key, config).ok().flatten();
            let snapshot = match (exact, source) {
                (Some(exact), Some(source)) if source.fetched_at > exact.fetched_at => Some(source),
                (Some(exact), _) => Some(exact),
                (None, source) => source,
            };
            if let Some(snapshot) = snapshot {
                let mut state = self.state.lock().expect("CLIProxyAPI catalog state");
                state.retry_at = Some(snapshot.loaded + CATALOG_TTL);
                state.snapshot = Some(Arc::new(snapshot));
            }
        });
    }

    async fn open(source: &Source) -> Result<(Arc<Self>, CatalogKey)> {
        let key = CatalogKey::new(&source.config, source.root.clone())?;
        let cache = cache_for(&key);
        if !cache.seed.is_completed() {
            let (cache, key, config) = (cache.clone(), key.clone(), source.config.clone());
            tokio::task::spawn_blocking(move || cache.seed(&key, &config)).await?;
        }
        Ok((cache, key))
    }

    fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.state
            .lock()
            .expect("CLIProxyAPI catalog state")
            .snapshot
            .clone()
    }

    fn fresh_catalog(&self, force: bool, requested: Instant) -> Option<Arc<Snapshot>> {
        let state = self.state.lock().expect("CLIProxyAPI catalog state");
        state
            .snapshot
            .as_ref()
            .filter(|snapshot| {
                snapshot.extended
                    && if force {
                        !snapshot.restored && snapshot.loaded >= requested
                    } else {
                        state.retry_at.is_some_and(|retry| requested < retry)
                    }
            })
            .cloned()
    }

    fn route(&self, model: &str) -> (Option<Route>, bool) {
        let state = self.state.lock().expect("CLIProxyAPI catalog state");
        let route = state
            .snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.routes.get(model).cloned());
        let due = state
            .retry_at
            .is_none_or(|deadline| Instant::now() >= deadline);
        (route, due)
    }

    async fn fetch(
        &self,
        source: &Source,
        key: &CatalogKey,
        extended: bool,
    ) -> Result<Arc<Snapshot>> {
        let started = chrono::Utc::now().timestamp_millis();
        let previous = self.snapshot();
        let timeout = if extended {
            DISCOVERY_TIMEOUT
        } else {
            CATALOG_TIMEOUT
        };
        let result = tokio::time::timeout(timeout, source.load(key, previous.as_deref(), extended))
            .await
            .context("CLIProxyAPI model discovery timed out")
            .and_then(|result| result);
        let (snapshot, source_catalog) = match result {
            Ok((mut snapshot, source_catalog)) => {
                let mut state = self.state.lock().expect("CLIProxyAPI catalog state");
                snapshot.fetched_at = started;
                let snapshot = Arc::new(snapshot);
                state.snapshot = Some(snapshot.clone());
                state.retry_at = Some(Instant::now() + CATALOG_TTL);
                (snapshot, source_catalog)
            }
            Err(error) => {
                self.state
                    .lock()
                    .expect("CLIProxyAPI catalog state")
                    .retry_at = Some(Instant::now() + RETRY_DELAY);
                return Err(error);
            }
        };
        if extended {
            let (key, snapshot) = (key.clone(), snapshot.clone());
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(mut source) = source_catalog {
                    source.fetched_at = started;
                    let _ = persisted::save_source(&key, source);
                }
                persisted::save(&key, &snapshot, started)
            })
            .await;
        }
        Ok(snapshot)
    }
}

async fn discover(config: &Config, client: &Client, refresh: bool) -> Result<Vec<Model>> {
    let source = Source::new(config, client)?;
    let requested = Instant::now();
    let (cache, key) = Cache::open(&source).await?;
    if !refresh && let Some(snapshot) = cache.fresh_catalog(false, requested) {
        return Ok(snapshot.models.to_vec());
    }
    let _refresh = cache.refresh.lock().await;
    if let Some(snapshot) = cache.fresh_catalog(refresh, requested) {
        return Ok(snapshot.models.to_vec());
    }
    Ok(cache.fetch(&source, &key, true).await?.models.to_vec())
}

fn refresh_background(cache: &Arc<Cache>, source: Source, key: CatalogKey) {
    if let Ok(guard) = cache.refresh.clone().try_lock_owned() {
        let cache = cache.clone();
        tokio::spawn(async move {
            let _guard = guard;
            let _ = cache.fetch(&source, &key, true).await;
        });
    }
}

async fn infer(source: Source, model: &str) -> Result<Option<Route>> {
    let (cache, key) = Cache::open(&source).await?;
    let (route, due) = cache.route(model);
    if !due {
        return Ok(route);
    }
    if cache.snapshot().is_some() {
        refresh_background(&cache, source, key);
        return Ok(route);
    }
    // Keep first inference on a bounded plain lookup. Metadata and management share
    // the model picker's refresh, with a background refresh for gateway-only usage.
    let guard = match cache.refresh.try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            if let Some(snapshot) = cache.snapshot() {
                return Ok(snapshot.routes.get(model).cloned());
            }
            // A concurrent extended refresh may be waiting for management or billing.
            // A public-only read supplies the first turn without publishing over that refresh.
            let plain = tokio::time::timeout(CATALOG_TIMEOUT, source.load(&key, None, false))
                .await.ok().and_then(Result::ok);
            return Ok(cache.snapshot().map_or_else(
                || plain.and_then(|(snapshot, _)| snapshot.routes.get(model).cloned()),
                |snapshot| snapshot.routes.get(model).cloned(),
            ));
        }
    };
    let (route, due) = cache.route(model);
    let route = if due {
        cache
            .fetch(&source, &key, false)
            .await
            .ok()
            .and_then(|snapshot| snapshot.routes.get(model).cloned())
            .or(route)
    } else {
        route
    };
    drop(guard);
    if source.config.cliproxyapi.is_some()
        && cache.snapshot().is_some_and(|snapshot| !snapshot.extended)
    {
        refresh_background(&cache, source, key);
    }
    Ok(route)
}

async fn resolve_route(config: &Config, client: &Client, group: Option<&str>) -> ModelRoute {
    let mut route = match Source::new(config, client) {
        Ok(source) => infer(source, config.model.trim()).await.ok().flatten(),
        Err(_) => None,
    }
    .unwrap_or(Route {
        protocol: Protocol::OpenAi,
        metadata: Metadata::default(),
        group_metadata: BTreeMap::new(),
    });
    if let Some(group) = group {
        let overrides = config
            .cliproxyapi
            .as_ref()
            .and_then(|settings| settings.groups.get(group));
        route.protocol = protocol(group, overrides).unwrap_or(Protocol::OpenAi);
        if let Some(metadata) = route.group_metadata.remove(group) {
            route.metadata = metadata;
        }
    }
    ModelRoute {
        wire: match route.protocol {
            Protocol::OpenAi => Wire::ChatCompletions,
            Protocol::Anthropic => Wire::AnthropicMessages,
            Protocol::Responses => Wire::CodexResponses,
        },
        max_output_tokens: route.metadata.max_output_tokens,
        context_length: route.metadata.context_length,
        reasoning_efforts: route.metadata.efforts().to_vec(),
    }
}

/// Fingerprint of credential and routing scope for a CLIProxyAPI catalog.
pub fn identity(config: &Config) -> Option<[u8; 32]> {
    if config.kind != ProviderKind::CliProxyApi {
        return None;
    }
    Some(
        CatalogKey::new(config, root(&config.base_url).ok()?)
            .ok()?
            .route_digest,
    )
}

pub(crate) fn context_length(config: &Config) -> Option<u64> {
    if config.kind != ProviderKind::CliProxyApi {
        return None;
    }
    let key = CatalogKey::new(config, root(&config.base_url).ok()?).ok()?;
    let cache = cache_for(&key);
    cache.route(config.model.trim()).0?.metadata.context_length
}

//! Profile-level methods of the published gateway contract, over the native library.
//! Most reads need a native session. Changes need the private local client.
use super::*;
use hermes_engine::{bot_desktop, cron, free_tier::{self, FreeTier}, plugins, settings::ProfileSettings, skill_catalog, tools};

pub(super) const METHODS: &[&str] = &[
    "agents.list",
    "command.complete",
    "command.resolve",
    "complete.path",
    "config.get",
    "config.set",
    "config.show",
    "cron.manage",
    "display.install",
    "display.lease.acquire",
    "display.lease.release",
    "display.start",
    "display.status",
    "display.stop",
    "display.thumbnail",
    "free_tier.ack_notice",
    "free_tier.challenge_result",
    "free_tier.provision",
    "free_tier.status",
    "i18n.languages",
    "inbox.list",
    "inbox.read",
    "insights.get",
    "llm.oneshot",
    "mcp.servers.list",
    "model.options",
    "onboarding.state",
    "plugins.list",
    "profiles.create",
    "profiles.describe",
    "profiles.list",
    "projects.create",
    "projects.for_cwd",
    "projects.get",
    "projects.list",
    "projects.set_active",
    "projects.update",
    "reload.mcp",
    "rollback.diff",
    "rollback.list",
    "rollback.restore",
    "session.archive",
    "session.compress",
    "session.context.refresh",
    "session.context_breakdown",
    "session.delete",
    "session.most_recent",
    "session.search",
    "session.search.rebuild",
    "session.usage",
    "setup.runtime_check",
    "setup.status",
    "skill.curator.configure",
    "skill.curator.consolidate",
    "skill.curator.pause",
    "skill.curator.pin",
    "skill.curator.restore",
    "skill.curator.resume",
    "skill.curator.status",
    "skill.learning.graph",
    "skill.protect",
    "skill.review.approve",
    "skill.review.get",
    "skill.review.list",
    "skill.review.reject",
    "skill.rollback",
    "skills.reload",
    "system.battery",
    "tools.list",
    "tools.show",
    "toolsets.list",
];

/// Methods reserved for the private profile client.
const PRIVATE: &[&str] = &[
    "session.search.rebuild",
    "profiles.create", "projects.create", "projects.set_active", "projects.update", "rollback.restore",
    "session.archive", "session.context.refresh", "session.delete", "llm.oneshot", "complete.path", "rollback.diff", "config.set",
    "skill.curator.configure", "skill.curator.consolidate", "skill.curator.pause", "skill.curator.pin", "skill.curator.restore",
    "skill.curator.resume", "skill.curator.status", "skill.learning.graph",
    "free_tier.provision", "free_tier.ack_notice", "free_tier.challenge_result",
    "display.install", "display.lease.acquire", "display.lease.release", "display.start", "display.stop", "display.thumbnail",
    "skill.protect", "skill.review.approve", "skill.review.get", "skill.review.list", "skill.review.reject", "skill.rollback",
];

/// Settings keys a member peer may read, mirroring the `config.show` member filter.
const MEMBER_CONFIG_KEYS: &[&str] = &[
    "memory_provider", "checkpoints_enabled", "redact_secrets", "auto_archive", "auto_archive_days",
];

fn config_key(params: &Value) -> std::result::Result<String, RpcError> {
    let key = optional_string(params, "key")?.or(optional_string(params, "path")?);
    let key = key.map(str::trim).filter(|key| !key.is_empty())
        .ok_or_else(|| RpcError::invalid("key is required"))?;
    if key.split('.').any(|segment| segment.trim().is_empty()) {
        return Err(RpcError::invalid(format!("Invalid config key {key}")));
    }
    Ok(key.to_owned())
}

fn config_value<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    let mut current = root;
    for segment in key.split('.') {
        current = match current {
            Value::Object(fields) => fields.get(segment)?,
            Value::Array(items) => items.get(segment.parse::<usize>().ok()?)?,
            _ => return None,
        };
    }
    Some(current)
}

fn require_idle_context(view: &View) -> std::result::Result<(), RpcError> {
    if view.running || view.authority.receipts.iter().any(|receipt| receipt.status != "terminal") {
        return Err(RpcError::fenced(
            "session_busy", "Finish or settle outstanding turns before changing the session context", view,
        ));
    }
    Ok(())
}

/// Languages with a translation in the desktop app.
const LANGUAGES: &[(&str, &str)] = &[("en", "English")];

impl Shared {
    fn desktop(&self) -> bot_desktop::Desktop { bot_desktop::Desktop::new(self.library.root(), self.profile_name.clone()) }

    /// What the free tier needs to know about this profile: a Nous sign-in, or another provider.
    fn free_tier_install(&self) -> free_tier::Install {
        let provider = self.provider();
        let portal = hermes_engine::portal::is_portal(&provider.base_url);
        free_tier::Install {
            signed_in: hermes_engine::portal::is_available(),
            provider_configured: !portal || !provider.api_key.is_empty(),
        }
    }
}

fn display_status(desktop: &bot_desktop::Desktop, private: bool) -> Value {
    let mut status = desktop.status();
    if !private {
        status.pid = None;
        status.display = None;
        status.socket = None;
    }
    let mut status = serde_json::to_value(status).unwrap_or_default();
    status["lease"] = bot_desktop::lease::public_view(&bot_desktop::lease::get(desktop.home()));
    status
}

#[cfg(unix)]
fn thumbnail(desktop: &bot_desktop::Desktop) -> Result<Option<Vec<u8>>> { desktop.thumbnail() }
#[cfg(not(unix))]
fn thumbnail(_: &bot_desktop::Desktop) -> Result<Option<Vec<u8>>> { Ok(None) }

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T> + Send + 'static) -> std::result::Result<T, RpcError> {
    tokio::task::spawn_blocking(work).await.map_err(RpcError::internal)?.map_err(RpcError::internal)
}

fn plugin_records(root: &Path) -> Result<Vec<(plugins::Installed, plugins::ProvenanceStatus)>> {
    Ok(plugins::installed(root)?.into_iter().map(|plugin| {
        let status = plugins::provenance_status(root, &plugin);
        (plugin, status)
    }).collect())
}

pub(super) async fn model_choices(config: hermes_engine::Config) -> (Vec<String>, Option<String>) {
    match listed_models(config.clone(), false).await {
        Ok(models) => (models.into_iter().filter(|model| !model.group_only).map(|model| model.id).collect(), None),
        Err(error) => (vec![config.model], Some(format!("{error:#}"))),
    }
}

async fn listed_models(config: hermes_engine::Config, refresh: bool) -> Result<Vec<hermes_engine::models::Model>> {
    hermes_engine::models::list_catalog(config, refresh).await
}

fn epoch(stamp: &str) -> f64 {
    chrono::DateTime::parse_from_rfc3339(stamp).map_or(0.0, |at| at.timestamp_millis() as f64 / 1000.0)
}

fn project(value: &hermes_library::Project) -> Value {
    let slug: String = value.name.to_lowercase().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    json!({"id":value.id, "slug":slug, "name":value.name, "primary_path":value.path, "archived":false, "created_at":0,
        "folders":[{"path":value.path}]})
}

/// Rough tokens, as the engine counts them.
fn tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

impl Shared {
    async fn model_catalog_options(&self, params: &Value, peer: &Peer) -> RpcResult {
        use futures_util::{StreamExt, stream};
        let member = peer.member.is_some();
        let refresh = params["refresh"].as_bool().unwrap_or(false);
        let current = self.profile_model();
        let default_model = current.config.model.clone();
        let current = provider_catalog::Entry { id: "current".into(), name: String::new(), config: current.config };
        let root = self.library.root().to_owned();
        let mut entries = vec![current];
        if peer.local_native && !member {
            entries.extend(blocking(move || provider_catalog::entries(&root)).await?);
        }
        let mut selected_group = None;
        let endpoint_ids: std::collections::HashSet<_> = entries.iter().map(|entry| entry.id.clone()).collect();
        if let Some(selected) = optional_string(params, "provider")? {
            if member && !matches!(selected, "" | "current") {
                return Err(RpcError::unsupported("Only the current provider is available"));
            }
            let route = self.select_model_provider(selected, peer.local_native && !member)?;
            selected_group = route.group;
            let is_current = selected.is_empty() || matches!(selected, "current" | "cpa-current")
                || selected.starts_with("cpa-current-") || selected == provider_label(&entries[0].config);
            let id = route.endpoint.as_ref().filter(|_| !is_current)
                .and_then(|endpoint| endpoint.id.as_deref()).unwrap_or("current");
            entries.retain(|entry| entry.id == id);
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(32);
        let selection = selected_group.as_deref();
        let endpoint_ids = &endpoint_ids;
        let mut providers: Vec<_> = stream::iter(entries.into_iter().enumerate()).map(|(index, entry)| async move {
            let config = entry.config;
            let current = entry.id == "current";
            let discovery = tokio::time::timeout_at(deadline, listed_models(config.clone(), refresh)).await;
            let (catalog, warning, authenticated) = match discovery {
                Ok(Ok(catalog)) => (Some(catalog), None, Some(true)),
                result => {
                    let error = match result {
                        Ok(Err(error)) => format!("{error:#}"),
                        Err(_) => "Model discovery timed out".into(),
                        Ok(Ok(_)) => unreachable!(),
                    };
                    let cached = config.clone();
                    let models = tokio::task::spawn_blocking(move || hermes_engine::models::cached_catalog(&cached)).await.ok().flatten();
                    let refused = ["HTTP 401", "HTTP 403"].iter().any(|status| error.contains(status));
                    (models, Some(error), refused.then_some(false))
                }
            };
            let listed: Vec<_> = catalog.as_ref().map_or_else(
                || (!config.model.is_empty()).then_some(config.model.as_str()).into_iter().collect(),
                |models| models.iter().filter(|model| match selection {
                    Some(group) => model.provider_groups.iter().any(|id| id == group),
                    None => !model.group_only,
                }).map(|model| model.id.as_str()).collect(),
            );
            let name = if member {
                "Current provider".into()
            } else if !entry.name.is_empty() && !config.contains_credential(&entry.name) {
                entry.name
            } else if config.kind == hermes_engine::ProviderKind::CliProxyApi {
                "CLIProxyAPI".into()
            } else {
                config.base_url.clone()
            };
            let mut validation = config.clone();
            if validation.model.is_empty() {
                validation.model = "catalog".into();
            }
            let validation = validation.validate_model_route(selection);
            let warning = warning.or_else(|| validation.as_ref().err().map(ToString::to_string));
            let warning = warning.map(|warning| if member { "Model discovery is unavailable".into() } else { warning });
            let authenticated = if validation.is_ok() { authenticated } else { Some(false) };
            let mut provider = json!({
                "slug":entry.id,"name":name,"total_models":listed.len(),"models":listed,
                "is_current":current,"api_url":(!member).then_some(&config.base_url),"authenticated":authenticated,"warning":warning,
            });
            if !member && config.kind == hermes_engine::ProviderKind::CliProxyApi {
                let mut groups = std::collections::BTreeMap::<_, Vec<_>>::new();
                for model in catalog.iter().flatten() {
                    for group in &model.provider_groups {
                        groups.entry(group.as_str()).or_default().push(&model.id);
                    }
                }
                let slug = if current { "cpa-current" } else { &entry.id };
                provider["groups"] = json!(groups.into_iter().map(|(group, models)| {
                    let name = config.cliproxyapi.as_ref().map_or_else(
                        || hermes_engine::models::provider_group_label(group),
                        |settings| settings.group_label(group),
                    );
                    let alias = format!("{slug}-{group}");
                    let provider = if current || !endpoint_ids.contains(&alias) {
                        alias
                    } else {
                        format!("endpoint:{}:{group}", entry.id)
                    };
                    json!({"slug":group,"provider":provider,"name":name,"models":models})
                }).collect::<Vec<_>>());
                let details = catalog.into_iter().flatten().filter(|model| {
                    selection.is_none_or(|group| model.provider_groups.iter().any(|id| id == group))
                }).map(|model| model.for_provider_group(selection)).collect::<Vec<_>>();
                provider["model_details"] = json!(details);
            }
            (index, provider)
        }).buffer_unordered(8).collect().await;
        providers.sort_by_key(|(index, _)| *index);
        let mut aliases = std::collections::BTreeMap::<String, usize>::new();
        for (_, provider) in &providers {
            for group in provider["groups"].as_array().into_iter().flatten() {
                if let Some(alias) = group["provider"].as_str() {
                    *aliases.entry(alias.to_owned()).or_default() += 1;
                }
            }
        }
        for (_, provider) in &mut providers {
            let id = provider["slug"].as_str().unwrap_or_default().to_owned();
            if id == "current" {
                continue;
            }
            for group in provider["groups"].as_array_mut().into_iter().flatten() {
                if group["provider"].as_str().is_some_and(|alias| aliases.get(alias).copied().unwrap_or_default() > 1)
                    && let Some(group_id) = group["slug"].as_str()
                {
                    group["provider"] = json!(format!("endpoint:{id}:{group_id}"));
                }
            }
        }
        Ok(json!({"providers":providers.into_iter().map(|(_, provider)| provider).collect::<Vec<_>>(),
            "model":default_model,"provider":"current"}))
    }

    pub(super) async fn profile_method(self: &Arc<Self>, method: &str, params: &Value, peer: &Peer) -> RpcResult {
        let unknown = || RpcError::new(-32601, "method_not_found", format!("Method not implemented by the Rust gateway: {method}"));
        // Clients on any connection read -32601 as a missing method, so the name is checked before access.
        if !METHODS.contains(&method) {
            return Err(unknown());
        }
        // Stock Desktop probes readiness on its legacy connection before opening a chat.
        let startup_read = matches!(method, "onboarding.state" | "setup.runtime_check" | "setup.status");
        if !peer.canonical && !startup_read {
            return Err(RpcError::unsupported("A native session is required"));
        }
        let changes = method == "cron.manage" && params["action"].as_str().is_some_and(|action| action != "list");
        if !peer.local_native
            && (changes || PRIVATE.contains(&method))
            && !(peer.member.is_some() && matches!(method, "session.archive" | "session.delete" | "llm.oneshot"))
        {
            return Err(RpcError::new(4403, "permission_denied", "This needs the private profile client"));
        }
        let library = self.library.clone();
        match method {
            "session.search" => {
                use hermes_engine::history_search::{Query, Role};
                let text = required_string(params, "query")?.to_owned();
                let roles = match params.get("roles") {
                    None => vec![Role::User, Role::Assistant],
                    Some(Value::Array(values)) if !(1..=3).contains(&values.len()) => {
                        return Err(RpcError::invalid("roles must contain one to three entries"));
                    }
                    Some(Value::Array(values)) => values.iter().map(|value| match value.as_str() {
                        Some("user") => Ok(Role::User),
                        Some("assistant") => Ok(Role::Assistant),
                        Some("tool") => Ok(Role::Tool),
                        _ => Err(RpcError::invalid("roles must contain user, assistant, or tool")),
                    }).collect::<Result<Vec<_>, _>>()?,
                    Some(_) => return Err(RpcError::invalid("roles must be an array")),
                };
                let number = |name: &str, default: usize| -> Result<usize, RpcError> {
                    match params.get(name) {
                        None => Ok(default),
                        Some(value) => value.as_u64().and_then(|n| usize::try_from(n).ok())
                            .ok_or_else(|| RpcError::invalid(format!("{name} must be a nonnegative integer"))),
                    }
                };
                let query = Query { text, roles, limit: number("limit", 20)?, offset: number("offset", 0)? };
                query.validate().map_err(|error| RpcError::invalid(error.to_string()))?;
                let archive = match optional_string(params, "archive")? {
                    None | Some("active") => hermes_library::ArchiveFilter::Active,
                    Some("archived") => hermes_library::ArchiveFilter::Archived,
                    Some("all") => hermes_library::ArchiveFilter::All,
                    Some(_) => return Err(RpcError::invalid("archive must be active, archived, or all")),
                };
                let filter = hermes_library::SessionQuery {
                    project_id: optional_string(params, "project_id")?.map(str::to_owned),
                    archive,
                    ..Default::default()
                };
                let page = tokio::task::spawn_blocking(move || library.search_history(&filter, &query))
                    .await
                    .map_err(|_| RpcError::internal("History search failed"))?
                    .map_err(|error| {
                        if error.is::<hermes_library::UnknownSearchProject>() {
                            RpcError::invalid("Project is not in this profile")
                        } else {
                            RpcError::internal("History search failed")
                        }
                    })?;
                Ok(json!(page))
            }
            "session.search.rebuild" => {
                if params.as_object().is_none_or(|object| object.keys().any(|key| !matches!(key.as_str(), "profile" | "profile_id" | "ref"))) {
                    return Err(RpcError::invalid("Rebuild accepts only profile scope"));
                }
                let indexed_messages = tokio::task::spawn_blocking(move || library.rebuild_history_search())
                    .await
                    .map_err(|_| RpcError::internal("History search rebuild failed"))?
                    .map_err(|_| RpcError::internal("History search rebuild failed"))?;
                Ok(json!({"indexed_messages":indexed_messages}))
            }
            "session.archive" => {
                let id = optional_string(params, "session_id")?.or(optional_string(params, "session_key")?).ok_or_else(|| RpcError::invalid("session_id is required"))?;
                let archived = params["archived"].as_bool().unwrap_or(true);
                self.catalog_edit("catalog.session.set", &json!({"session_id":id,"archived":archived}), peer).await?;
                Ok(json!({"archived":archived,"session_key":id}))
            }
            "session.delete" => {
                let id = required_string(params, "session_id")?;
                // The library deletes only archived chats, so memory providers see both steps.
                if self.library.session(id).is_ok_and(|summary| !summary.archived) {
                    self.catalog_edit("catalog.session.set", &json!({"session_id":id,"archived":true}), peer).await?;
                }
                self.catalog_edit("catalog.session.delete", &json!({"session_id":id}), peer).await?;
                Ok(json!({"deleted":id}))
            }
            "session.most_recent" => {
                let sessions = blocking(move || library.sessions(None)).await?;
                let latest = sessions.into_iter().filter(|s| !s.archived && s.bot.is_none() && peer.member.is_none_or(|actor| self.member_views_session(&actor, s))).max_by(|a, b| a.recency().cmp(b.recency()))
                    .ok_or_else(|| RpcError::new(4004, "not_found", "There are no conversations"))?;
                Ok(json!({"session_id":latest.id,"title":latest.title,"started_at":epoch(&latest.created_at),"source":"rust"}))
            }
            "session.compress" => self.compress_session(params, peer).await,
            "session.context.refresh" => self.refresh_session_context(params, peer).await,
            "session.usage" | "session.context_breakdown" => {
                let session = self.resolve(params).await?;
                let config = lock(&session.config).clone();
                let model = &config.model;
                let history = lock(&session.view).history.clone();
                let summarized = history.active_summary().map_or(0, |summary| summary.through);
                let summary = history.active_summary().map_or(0, |summary| tokens(summary.text.len()));
                let (mut messages, mut results) = (0, 0);
                for turn in &history.turns[summarized..] {
                    messages += tokens(turn.prompt.len() + turn.context.len());
                    for entry in &turn.entries {
                        match entry {
                            Entry::User { text } | Entry::Assistant { text, .. } => messages += tokens(text.len()),
                            Entry::Tool { result, .. } => results += tokens(result.len()),
                        }
                    }
                }
                let definitions = tokens(serde_json::to_string(&tools::tool_specs()).unwrap_or_default().len());
                let used = messages + results + summary + definitions;
                let window = hermes_engine::endpoint_window(&config);
                let percent = used * 100 / window.max(1);
                if method == "session.usage" {
                    // Each model response is saved as an assistant entry; a summary counts its compressions.
                    let calls = history.turns.iter().flat_map(|turn| &turn.entries).filter(|entry| matches!(entry, Entry::Assistant { .. })).count();
                    let compressions = history.active_summary().map_or(0, |summary| summary.compressions.max(1));
                    return Ok(json!({"model":model,"calls":calls,"compressions":compressions,
                        "context_used":used,"context_max":window,"context_percent":percent,"context_source":"estimate","context_estimated":true}));
                }
                let category = |id: &str, label: &str, color: &str, tokens: usize| json!({"id":id,"label":label,"color":color,"tokens":tokens});
                Ok(json!({"categories":[category("messages", "Messages", "blue", messages), category("tools", "Tool results", "green", results),
                    category("summary", "Summary", "purple", summary), category("definitions", "Tool definitions", "gray", definitions)],
                    "context_used":used,"context_max":window,"context_percent":percent,"estimated_total":used,"context_estimated":true,"context_source":"estimate","model":model}))
            }
            "profiles.list" => {
                let hosted = !self.mount.is_empty();
                let profiles = blocking(move || {
                    if hosted { Ok(vec![library.current_profile()]) } else { library.registry()?.profiles() }
                }).await?;
                Ok(json!({"profiles":profiles.iter().filter(|p| !p.is_bot && (peer.member.is_none() || p.name == self.profile_name)).map(|p| json!({"name":p.name,"path":p.path,"is_default":p.is_default,"model":p.model,"skill_count":p.skill_count})).collect::<Vec<_>>(),"bot_mode_protocol":false}))
            }
            "profiles.create" => {
                let name = required_string(params, "name")?.to_owned();
                let soul = optional_string(params, "soul")?.map(str::to_owned);
                let (profile, wrote) = blocking(move || {
                    let library = library.registry()?;
                    let profile = library.create_profile_with_soul(&name, soul.as_deref())?;
                    Ok((profile, soul.is_some()))
                }).await?;
                Ok(json!({"ok":true,"name":profile.name,"path":profile.path,"soul_written":wrote,"model_set":false,"mirrored":{},"warnings":[]}))
            }
            "profiles.describe" => {
                let requested = optional_string(params, "name")?;
                let hosted = !self.mount.is_empty();
                if hosted && requested.is_some_and(|name| name != self.profile_name && name != self.profile_id && name != "current") {
                    return Err(RpcError::new(4403, "permission_denied", "This authority describes its own profile"));
                }
                let name = if hosted { self.profile_name.clone() } else { requested.unwrap_or(&self.profile_name).to_owned() };
                blocking(move || {
                    let (home, model, soul) = if hosted {
                        let profile = library.current_profile();
                        (profile.path, profile.model, library.profile_soul("default")?)
                    } else {
                        let library = library.registry()?;
                        let home = library.profile_path(&name)?;
                        ensure!(home.is_dir(), "No such profile");
                        let model = library.profiles()?.into_iter().find(|p| p.name == name).map(|p| p.model).unwrap_or_default();
                        (home, model, library.profile_soul(&name)?)
                    };
                    let skills = skill_catalog::status(&home)?;
                    let settings = ProfileSettings::load(&home)?;
                    Ok(json!({"name":name,"soul":soul,"model":{"default":model},
                        "skills":skills.installed.iter().map(|id| json!({"name":id,"enabled":!skills.disabled.contains(id)})).collect::<Vec<_>>(),
                        "toolsets":toolsets(&settings)}))
                }).await
            }
            "projects.list" => {
                let (mut projects, mut active) = blocking(move || Ok((library.projects()?, library.selected_project()?))).await?;
                if let Some(actor) = peer.member {
                    projects.retain(|project| self.member_views_project(&actor, &project.id));
                    active = active.filter(|project| projects.iter().any(|shown| shown.id == project.id));
                }
                Ok(json!({"projects":projects.iter().map(project).collect::<Vec<_>>(),"active_id":active.map(|p| p.id)}))
            }
            "projects.get" => {
                let id = required_string(params, "id")?.to_owned();
                let found = blocking(move || library.projects()).await?.into_iter().find(|p| p.id == id);
                found.map(|p| json!({"project":project(&p)})).ok_or_else(|| RpcError::new(4004, "not_found", "Project not found"))
            }
            "projects.create" => {
                let name = optional_string(params, "name")?.map(str::to_owned);
                let path = optional_string(params, "primary_path")?.or(params["folders"][0].as_str())
                    .ok_or_else(|| RpcError::invalid("A project folder is required"))?.to_owned();
                let select = params["use"].as_bool().unwrap_or(false);
                let created = blocking(move || {
                    library.create_project(Path::new(&path), name.as_deref().filter(|name| !name.trim().is_empty()), select)
                }).await?;
                Ok(json!({"project":project(&created)}))
            }
            "projects.update" => {
                let (id, name) = (required_string(params, "id")?.to_owned(), required_string(params, "name")?.to_owned());
                let renamed = blocking(move || library.rename_project(&id, &name)).await?;
                Ok(json!({"project":project(&renamed)}))
            }
            "projects.set_active" => {
                let id = optional_string(params, "id")?.map(str::to_owned);
                let selected = id.clone();
                blocking(move || library.select_project(selected.as_deref())).await?;
                Ok(json!({"active_id":id}))
            }
            "projects.for_cwd" => {
                let cwd = optional_string(params, "cwd")?.unwrap_or_default().to_owned();
                let folder = cwd.clone();
                let found = blocking(move || {
                    let folder = Path::new(&folder).canonicalize().unwrap_or_else(|_| folder.into());
                    Ok(library.projects()?.into_iter().filter(|p| folder.starts_with(&p.path)).max_by_key(|p| p.path.as_os_str().len()))
                }).await?;
                Ok(json!({"project":found.as_ref().map(project),"cwd":cwd}))
            }
            "tools.list" | "toolsets.list" => {
                let settings = blocking(move || ProfileSettings::load(library.root())).await?;
                Ok(json!({"toolsets":toolsets(&settings)}))
            }
            "tools.show" => {
                let mut wanted = optional_string(params, "name")?;
                if wanted.is_none() { wanted = optional_string(params, "tool")?; }
                if wanted.is_none() { wanted = optional_string(params, "id")?; }
                let wanted = wanted.map(str::to_owned);
                let settings = blocking(move || ProfileSettings::load(library.root())).await?;
                tool_show(&settings, wanted.as_deref())
            }
            "plugins.list" => {
                let installed = blocking(move || plugin_records(library.root())).await?;
                let inventory = self.plugins.inventory().await;
                Ok(json!({"plugins":installed.iter().map(|(plugin, provenance)| {
                    let live = inventory.iter().find(|status| status.id == plugin.name);
                    json!({"name":plugin.name,"version":plugin.version,"enabled":plugin.enabled,"key":plugin.name,
                        "commands":if provenance.state == plugins::ProvenanceState::Trusted { live.map_or(0, |status| status.commands.len()) } else { 0 },
                        "contributions":if provenance.state == plugins::ProvenanceState::Trusted {
                            live.map_or_else(Vec::new, |status| status.contribution_catalog())
                        } else { Vec::new() },
                        "unsupported":live.map_or_else(Vec::new, |status| status.unsupported.clone()),
                        "error":provenance.reason.clone().or_else(|| live.and_then(|status| status.issue.clone())),
                        "source_pin":plugin.provenance.as_ref().map(|evidence| &evidence.source),
                        "provenance":provenance})
                }).collect::<Vec<_>>(),"contract":plugins::contract::table(),"toolsets":[],"portable_mcp_servers":installed.iter()
                    .filter(|(plugin, status)| plugin.enabled && status.state == plugins::ProvenanceState::Trusted)
                    .flat_map(|(plugin, _)| plugin.servers.iter()).filter(|kind| *kind != "python").collect::<Vec<_>>()}))
            }
            "mcp.servers.list" => {
                let mut servers = Vec::new();
                let root = library.root().to_owned();
                let summary = blocking(move || hermes_engine::connector::summary(&root)).await?;
                if !summary.url.is_empty() {
                    servers.push(json!({"name":"mcp","transport":"http","url":summary.url,"args":[],"env":[],"auth":if summary.has_token {"bearer"} else {"none"},"enabled":true,"source":"profile"}));
                }
                for (plugin, provenance) in blocking(move || plugin_records(library.root())).await? {
                    for server in plugin.servers.iter().filter(|kind| *kind != "python") {
                        let enabled = plugin.enabled && provenance.state == plugins::ProvenanceState::Trusted;
                        servers.push(json!({"name":server,"transport":"plugin","args":[],"env":[],"enabled":enabled,
                            "source":"plugin","plugin":plugin.name,"provenance":provenance}));
                    }
                }
                Ok(json!({"servers":servers}))
            }
            "model.options" => self.model_catalog_options(params, peer).await,
            // Bot Desktop (tui_gateway/methods_display.py): this profile's own screen.
            "display.status" => {
                let desktop = self.desktop();
                let private = peer.local_native;
                blocking(move || Ok(display_status(&desktop, private))).await
            }
            "display.start" => {
                let desktop = self.desktop();
                blocking(move || desktop.start(std::time::Duration::from_secs(30)).map(|_| display_status(&desktop, true))).await
            }
            "display.stop" => {
                let desktop = self.desktop();
                blocking(move || desktop.stop().map(|_| display_status(&desktop, true))).await
            }
            "display.thumbnail" => {
                let desktop = self.desktop();
                let jpeg = blocking(move || thumbnail(&desktop)).await?;
                Ok(match jpeg {
                    Some(bytes) => json!({"available":true,"mime":"image/jpeg","data":base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bytes)}),
                    None => json!({"available":false}),
                })
            }
            "display.lease.acquire" => {
                let viewer = required_string(params, "viewer_id")?.to_owned();
                let reason = optional_string(params, "reason")?.unwrap_or("take over").to_owned();
                let home = library.root().to_owned();
                let lease = blocking(move || bot_desktop::lease::acquire(&home, &viewer, &reason)).await?;
                Ok(json!({"lease":bot_desktop::lease::public_view(&lease)}))
            }
            "display.lease.release" => {
                let viewer = optional_string(params, "viewer_id")?.unwrap_or_default().to_owned();
                let force = params["force"].as_bool().unwrap_or(false);
                let home = library.root().to_owned();
                let lease = blocking(move || bot_desktop::lease::release(&home, &viewer, force)).await?;
                Ok(json!({"lease":bot_desktop::lease::public_view(&lease)}))
            }
            // Installing needs root on the host, which the person grants there: the command to run.
            "display.install" => Ok(json!({"installed":bot_desktop::missing_binaries().is_empty() && bot_desktop::supported_host(),
                "supported":bot_desktop::supported_host(),"command":bot_desktop::install_command()})),
            // Nous free tier (tui_gateway/methods_free_tier.py): status is a pure local read.
            "free_tier.status" => {
                let install = self.free_tier_install();
                let private = peer.local_native;
                blocking(move || {
                    let mut status = FreeTier::local()?.status(install);
                    // Only the private profile client can complete an active browser challenge.
                    if !private {
                        status.challenge = None;
                    }
                    Ok(status.to_json())
                }).await
            }
            "free_tier.provision" => {
                let install = self.free_tier_install();
                let tier = FreeTier::local().map_err(RpcError::internal)?;
                let mut status = match tier.claim(install, true).await {
                    Ok(status) => status,
                    Err(error) => match error.downcast::<free_tier::Failure>() {
                        Ok(failure) => free_tier::Status { failure: Some(failure), ..tier.status(install) },
                        Err(error) => return Err(RpcError::internal(error)),
                    },
                };
                status.challenge = None;
                let full = status.to_json();
                let mut out = json!({"has_guest":status.has_guest,"enabled":status.enabled});
                for key in ["error", "error_code", "retryable", "retry_after"] {
                    if let Some(value) = full.get(key) { out[key] = value.clone(); }
                }
                Ok(out)
            }
            "free_tier.ack_notice" => Ok(json!({"acked": blocking(|| FreeTier::local()?.ack_notice()).await?})),
            "free_tier.challenge_result" => {
                let url = required_string(params, "url")?;
                let outcome = required_string(params, "outcome")?;
                let attempt = params.get("attempt").and_then(Value::as_u64).unwrap_or(0).min(u64::from(u32::MAX)) as u32;
                Ok(json!({"accepted": free_tier::record_challenge_outcome(url, attempt, outcome)}))
            }
            "onboarding.state" => Ok(json!({"run":false,"eligible":false})),
            "setup.status" => {
                let ready = self.provider().validate().is_ok();
                let credentials = blocking(move || Ok(hermes_engine::secret::policy(library.root()))).await?;
                Ok(json!({"provider_configured":ready,"ready":ready,"profile":self.profile_name,"ok":true,"credentials":credentials}))
            }
            "setup.runtime_check" => {
                let provider = self.provider();
                Ok(match provider.validate() {
                    Ok(()) => json!({"ok":true,"model":provider.model,"source":"profile","profile":self.profile_name}),
                    Err(error) => json!({"ok":false,"error":error.to_string(),"error_code":"provider_unconfigured","profile":self.profile_name}),
                })
            },
            "config.get" => {
                let key = config_key(params)?;
                let member = peer.member.is_some();
                if key == "model" {
                    if member {
                        return Err(RpcError::new(4403, "permission_denied", "This needs the private profile client"));
                    }
                    return Ok(json!({"key":key,"value":self.provider().model}));
                }
                let root = library.root().to_owned();
                let settings = blocking(move || ProfileSettings::load(&root)).await?;
                let mut value = serde_json::to_value(settings).map_err(RpcError::internal)?;
                if key == "full" {
                    if member {
                        value = Value::Object(value.as_object().into_iter().flatten()
                            .filter(|(name, _)| MEMBER_CONFIG_KEYS.contains(&name.as_str()))
                            .map(|(name, field)| (name.clone(), field.clone())).collect());
                    }
                    return Ok(json!({"key":key,"value":value.clone(),"config":value}));
                }
                let top = key.split('.').next().unwrap_or_default();
                if member && !MEMBER_CONFIG_KEYS.contains(&top) {
                    return Err(RpcError::new(4403, "permission_denied", "This needs the private profile client"));
                }
                let resolved = match config_value(&value, &key).cloned() {
                    // Supported but unset fields are omitted from the serialized
                    // settings; their value is null, not an unknown key.
                    Some(value) => value,
                    None if !key.contains('.') && matches!(key.as_str(), "fallback_providers" | "provider_routing") => Value::Null,
                    None => return Err(RpcError::invalid(format!("Unknown config key {key}"))),
                };
                Ok(json!({"key":key,"value":resolved}))
            }
            "config.set" => {
                let key = config_key(params)?;
                if key == "model" || key == "full" {
                    return Err(RpcError::invalid(format!("{key} cannot be set as a profile setting")));
                }
                let value = params.get("value").cloned()
                    .ok_or_else(|| RpcError::invalid("value is required"))?;
                // Edit inside the settings lock against freshly loaded values:
                // writing back a stale whole-map copy would drop sibling keys
                // another client saved in the meantime.
                let cleared = value.is_null();
                let root = library.root().to_owned();
                let key_for_update = key.clone();
                let updated = tokio::task::spawn_blocking(move || ProfileSettings::update_dotted(&root, &key_for_update, value))
                    .await.map_err(|_| RpcError::internal("Config update failed"))?
                    .map_err(|error| RpcError::invalid(error.to_string()))?;
                let serialized = serde_json::to_value(updated).map_err(RpcError::internal)?;
                let resolved = match config_value(&serialized, &key).cloned() {
                    Some(value) => value,
                    // Clearing a supported field saves while omitting it from
                    // the serialized settings (top-level fallbacks and nested
                    // skip-serialized leaves alike); update_dotted has already
                    // proven support, so acknowledge the clear with null.
                    None if cleared => Value::Null,
                    None => return Err(RpcError::internal("Updated config value is missing")),
                };
                Ok(json!({"key":key,"value":resolved}))
            }
            "config.show" => {
                let settings = blocking(move || ProfileSettings::load(library.root())).await?;
                let value = serde_json::to_value(settings).map_err(RpcError::internal)?;
                let member = peer.member.is_some();
                let rows = value.as_object().into_iter().flatten().filter(|(key, _)| !member || matches!(key.as_str(),
                    "memory_provider" | "checkpoints_enabled" | "redact_secrets" | "auto_archive" | "auto_archive_days"))
                    .map(|(key, value)| json!([key, value.as_str().map_or_else(|| value.to_string(), str::to_owned)])).collect::<Vec<_>>();
                Ok(json!({"sections":[{"title":"Profile","rows":rows}]}))
            }
            "llm.oneshot" => {
                let input = optional_string(params, "input")?.unwrap_or_default().to_owned();
                let instructions = optional_string(params, "instructions")?.unwrap_or("Answer the request.").to_owned();
                if input.is_empty() || input.len() + instructions.len() > 256 * 1024 {
                    return Err(RpcError::invalid("Enter up to 256 KiB of input"));
                }
                let _foreground = self.skill_foreground();
                let selection = self.profile_model();
                let route = hermes_engine::inference::ProviderRoute::new(selection.config, selection.group)
                    .with_native(self.provider_route());
                let (text, route) = hermes_engine::oneshot_on_route(route, &instructions, &input).await.map_err(RpcError::internal)?;
                if peer.member.is_some() {
                    Ok(json!({"text":text}))
                } else {
                    Ok(json!({"text":text,"route":route}))
                }
            }
            "cron.manage" => self.manage_cron(params).await,
            "inbox.list" => self.inbox_list(params).await,
            "inbox.read" => self.inbox_read(params).await,
            "rollback.list" | "rollback.diff" | "rollback.restore" => {
                self.workspace_recovery(method, params, peer).await
            }
            "complete.path" => {
                let word = optional_string(params, "word")?.unwrap_or_default().to_owned();
                let base = match optional_string(params, "cwd")? {
                    Some(cwd) => PathBuf::from(cwd),
                    None => library.selected_project().map_err(RpcError::internal)?.map(|p| p.path).unwrap_or_else(|| library.root().to_owned()),
                };
                let items = blocking(move || Ok(complete_path(&base, &word))).await?;
                Ok(json!({"items":items}))
            }
            "command.complete" => self.command_complete(params, peer).await,
            "command.resolve" => self.command_resolve(params, peer).await,
            "skill.curator.consolidate" => self.consolidate_skills(params).await,
            "skill.protect" | "skill.review.approve" | "skill.review.get" | "skill.review.list" | "skill.review.reject"
            | "skill.rollback" | "skill.curator.configure" | "skill.curator.pause" | "skill.curator.pin" | "skill.curator.restore"
            | "skill.curator.resume" | "skill.curator.status" | "skill.learning.graph" => {
                self.skill_review(method, params).await
            }
            "skills.reload" => {
                let status = blocking(move || skill_catalog::status(library.root())).await?;
                // Skills are read for every turn, so there is nothing cached to drop.
                Ok(json!({"output":format!("{} skills installed", status.installed.len()),"result":{"added":[],"removed":[],"total":status.installed.len()}}))
            }
            "reload.mcp" => Ok(json!({"status":"reloaded","message":"MCP servers are connected for each turn"})),
            "agents.list" => {
                let live: Vec<_> = self.sessions.lock().await.values().cloned().collect();
                let mut rows = Vec::new();
                for session in live {
                    for row in session.processes.list().await.map_err(RpcError::internal)? {
                        // A terminal from an earlier start reports no uptime: null, not "just started".
                        rows.push(json!({"session_id":row["session_id"],"command":row["command"],"status":row["status"],"uptime":row["uptime"]}));
                    }
                }
                Ok(json!({"processes":rows}))
            }
            "insights.get" => {
                let days = params["days"].as_u64().unwrap_or(30).clamp(1, 3650);
                let since = chrono::Utc::now() - chrono::Duration::days(days as i64);
                blocking(move || {
                    let since = since.timestamp() as f64;
                    let recent: Vec<_> = library.sessions(None)?.into_iter().filter(|s| epoch(s.recency()) >= since).collect();
                    // Only the messages sent in the period count, not every message of a chat that
                    // was active in it.
                    let messages: usize = recent.iter().filter_map(|s| {
                        let (history, authority) = hermes_engine::read_conversation(&s.directory).ok()?;
                        let sent = turn_times(authority.as_ref());
                        Some(history.turns.iter().enumerate()
                            // A turn saved without its time is no older than its chat.
                            .filter(|(index, _)| sent.get(index).copied().unwrap_or_else(|| epoch(&s.created_at)) >= since)
                            .map(|(_, turn)| 1 + turn.entries.len()).sum::<usize>())
                    }).sum();
                    Ok(json!({"days":days,"sessions":recent.len(),"messages":messages}))
                }).await
            }
            "i18n.languages" => Ok(json!({"languages":LANGUAGES.iter().map(|(id, name)| json!({"id":id,"endonym":name,"rtl":false,"source":"bundled","surfaces":["desktop"]})).collect::<Vec<_>>()})),
            "system.battery" => Ok(blocking(|| Ok(battery())).await?.unwrap_or_else(|| json!({"available":false}))),
            _ => Err(unknown()),
        }
    }

    async fn refresh_session_context(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let _catalog_order = self.catalog_edits.lock().await;
        let _admissions = lock(&self.admissions);
        let summary = lock(&session.summary);
        if summary.archived {
            return Err(RpcError::new(4001, "session_archived", "Restore the conversation before refreshing its context"));
        }
        let view = lock(&session.view);
        require_idle_context(&view)?;
        let cleared = session.writer.clear_prompt_snapshots().map_err(RpcError::internal)?;
        Ok(json!({"status":"refresh_pending","session_id":summary.id,"cleared":cleared}))
    }

    async fn compress_session(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let _foreground = self.skill_foreground();
        let mut engine = session.engine.try_lock().map_err(|_| RpcError::new(4001, "session_busy", "Wait for the current response"))?;
        let (revision, generation) = {
            let view = lock(&session.view);
            view.authority.route.require_unhosted_maintenance()?;
            require_idle_context(&view)?;
            (view.revision, view.generation)
        };
        let config = lock(&session.config).clone();
        let before = engine.history().turns.len();
        let mut history = engine.history().clone();
        // Compaction runs on the chat's own provider route and `x-opencode-session`, not a
        // generic Chat Completions fallback with a new identity. Only the route travels:
        // temperature and output limits stay the summarizer's own.
        let mut options = hermes_engine::models::GenerationOptions::default();
        {
            let settings = lock(&session.settings);
            options.provider_group.clone_from(&settings.generation_options.provider_group);
            options.fill_native_route(&settings.generation_options.native_route());
        }
        options.session_id = engine.opencode_session_id();
        let changed = hermes_engine::compress_history_with_options(
            &mut history, config, self.library.root(), &session.dir, options,
        ).await.map_err(RpcError::internal)?;
        if changed {
            let _catalog_order = self.catalog_edits.lock().await;
            let _admissions = lock(&self.admissions);
            let refresh_prompt = peer.local_native && !lock(&session.summary).archived;
            let mut view = lock(&session.view);
            require_idle_context(&view)?;
            if view.revision != revision || view.generation != generation || view.history.turns != history.turns {
                return Err(RpcError::fenced("session_busy", "The conversation changed while it was being summarized", &view));
            }
            if refresh_prompt {
                let authority = serde_json::to_value(&view.authority).map_err(RpcError::internal)?;
                session.writer.commit_refreshing_prompt(Some(&history), &authority).map_err(RpcError::internal)?;
            } else {
                view.authority.persist(&session.writer, Some(&history)).map_err(RpcError::internal)?;
            }
            engine.accept_committed_history(history.clone());
            view.history = history.clone();
            view.revision += 1;
        }
        let through = history.active_summary().map_or(0, |summary| summary.through);
        Ok(json!({"status":if changed {"compressed"} else {"noop"},"compressed":changed,"removed":0,"before_messages":before,"after_messages":before - through,
            "summary":{"noop":!changed,"headline":if changed {format!("Summarized {through} earlier messages")} else {"Nothing to summarize".into()}}}))
    }

    async fn manage_cron(self: &Arc<Self>, params: &Value) -> RpcResult {
        let store = self.scheduler.clone();
        let action = optional_string(params, "action")?.unwrap_or("list").to_owned();
        let name = optional_string(params, "name")?.map(str::to_owned);
        let disabled = params["include_disabled"].as_bool().unwrap_or(true);
        let deliver = optional_string(params, "deliver")?.unwrap_or("local");
        if let Some(route) = deliver.strip_prefix("channel:")
            && !self.messaging.authorized_route(route).map_err(RpcError::internal)?
        {
            return Err(RpcError::invalid("Choose a route on this profile's messaging gateway"));
        }
        // A limit that was given but cannot be one is refused, never read as "no limit".
        let repeat = match &params["repeat"] {
            Value::Null => None,
            value => Some(value.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("repeat must be a whole number of runs up to 4294967295"))?),
        };
        let mut draft = cron::Draft {
            deliver: deliver.to_owned(),
            name: name.clone().unwrap_or_default(),
            prompt: optional_string(params, "prompt")?.unwrap_or_default().into(),
            schedule: optional_string(params, "schedule")?.unwrap_or("0 9 * * *").into(),
            repeat,
            ..Default::default()
        };
        if let Some(timezone) = optional_string(params, "timezone")? {
            draft.timezone = timezone.to_owned();
        }
        let shared = self.clone();
        let result = blocking(move || {
            let find = || -> Result<String> {
                let wanted = name.as_deref().context("name is required")?;
                let jobs = store.jobs()?;
                // An ID names one job. A name shared by several is refused rather than guessed.
                if let Some(job) = jobs.iter().find(|job| job.id == wanted) {
                    return Ok(job.id.clone());
                }
                let named: Vec<_> = jobs.iter().filter(|job| job.name == wanted).map(|job| job.id.as_str()).collect();
                match named.as_slice() {
                    [id] => Ok((*id).to_owned()),
                    [] => anyhow::bail!("No such job"),
                    ids => anyhow::bail!("Several jobs are named {wanted}; use one of their IDs: {}", ids.join(", ")),
                }
            };
            let now = chrono::Utc::now();
            let id = match action.as_str() {
                "list" => None,
                "add" | "create" => Some(store.create(draft, now)?.id),
                "pause" => { let id = find()?; store.pause(&id, now)?; Some(id) }
                "resume" => { let id = find()?; store.resume(&id, now)?; Some(id) }
                "remove" | "delete" => { let id = find()?; store.remove(&id)?; Some(id) }
                "run" => {
                    let id = find()?;
                    let _admissions = lock(&shared.admissions);
                    shared.require_admission().map_err(|error| anyhow::Error::msg(error.message))?;
                    store.claim_gateway_now(&id, &new_id(), now)?;
                    Some(id)
                }
                other => anyhow::bail!("Unknown cron action {other}"),
            };
            let jobs: Vec<_> = store.jobs()?.into_iter().filter(|job| disabled || job.enabled).map(|job| json!({
                "job_id":job.id,"name":job.name,"prompt_preview":job.prompt.chars().take(120).collect::<String>(),"model":job.model,"provider":job.provider,
                "schedule":job.draft().schedule,"repeat":job.repeat.times,"deliver":job.deliver,"next_run_at":job.next_run_at,"last_run_at":job.last_run_at,
                "last_status":job.last_status,"last_error":job.last_error,"enabled":job.enabled,"state":job.state,"paused_at":job.paused_at,"workdir":job.workdir,
                "script":job.draft().script,
            })).collect();
            Ok(json!({"success":true,"count":jobs.len(),"jobs":jobs,"job_id":id,"gateway_running":true}))
        }).await?;
        self.scheduler_notify.notify_one();
        Ok(result)
    }

    async fn inbox_list(self: &Arc<Self>, params: &Value) -> RpcResult {
        let limit = match &params["limit"] {
            Value::Null => cron::INBOX_LIST_LIMIT,
            value => match value.as_u64() {
                Some(n) if (1..=cron::INBOX_LIST_MAX as u64).contains(&n) => n as usize,
                _ => return Err(RpcError::invalid(format!("limit must be an integer 1..{}", cron::INBOX_LIST_MAX))),
            },
        };
        let offset = match &params["offset"] {
            Value::Null => 0,
            value => match value.as_u64() {
                Some(n) => usize::try_from(n).map_err(|_| RpcError::invalid("offset is out of range"))?,
                None => return Err(RpcError::invalid("offset must be a non-negative integer")),
            },
        };
        let store = self.scheduler.clone();
        blocking(move || {
            let page = store.inbox_page(limit, offset)?;
            Ok(json!({
                "items": page.items,
                "unread_count": page.unread_count,
                "total_count": page.total_count,
                "offset": page.offset,
                "next_offset": page.next_offset,
            }))
        }).await
    }

    async fn inbox_read(self: &Arc<Self>, params: &Value) -> RpcResult {
        let id = optional_string(params, "id")?
            .or(optional_string(params, "run_id")?)
            .or(optional_string(params, "session_id")?)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| RpcError::invalid("id, run_id, or session_id is required"))?
            .to_owned();
        let read = match &params["read"] {
            Value::Null => true,
            Value::Bool(flag) => *flag,
            _ => return Err(RpcError::invalid("read must be a boolean")),
        };
        let store = self.scheduler.clone();
        let updated = blocking(move || store.set_inbox_read(&id, read, chrono::Utc::now())).await?;
        let Some(item) = updated else {
            return Err(RpcError::new(4404, "not_found", "Inbox item not found in this profile"));
        };
        Ok(json!({
            "id": item.id,
            "run_id": item.run_id,
            "session_id": item.session_id,
            "routine_session_id": item.routine_session_id,
            "unread": item.unread,
            "read_at": item.read_at,
        }))
    }
}

fn toolsets(settings: &ProfileSettings) -> Vec<Value> {
    let groups: [(&str, &str, &[&str]); 4] = [
        ("file", "Read and change files in the project folder", &["list_directory", "read_file", "write_file", "search_files"]),
        ("terminal", "Run commands", &["terminal", "process_manage"]),
        ("skills", "Read skills and propose managed changes", &["skills_list", "skill_view", "skill_manage"]),
        ("memory", "Remember across conversations", &["memory"]),
    ];
    let groups = groups.iter().map(|(name, description, names)| json!({"name":name,"description":description,"tool_count":names.len(),
        "enabled":settings.tool_enabled(names[0]),"tools":names}));
    #[cfg(feature = "warlock")]
    let groups = groups.chain(std::iter::once({
        let names = hermes_engine::warlock_tool_specs()
            .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned))
            .collect::<Vec<_>>();
        json!({"name":"warlock","description":"Index and investigate the project with Warlock",
            "tool_count":names.len(),"enabled":settings.warlock_available(),"tools":names})
    }));
    groups.collect()
}

/// Upstream `tools.show` shortens each description to its first sentence.
fn shown_description(description: &str) -> String {
    let line = description.lines().next().unwrap_or_default();
    match line.find(". ") {
        Some(end) => line[..=end].to_owned(),
        None => line.to_owned(),
    }
}

/// The `/tools` listing grouped by toolset, with each tool's parameters and
/// profile-enabled flag. A wanted name narrows the listing to that one tool.
fn tool_show(settings: &ProfileSettings, wanted: Option<&str>) -> std::result::Result<Value, RpcError> {
    let mut section_of: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for toolset in toolsets(settings) {
        let section = toolset["name"].as_str().unwrap_or_default().to_owned();
        for name in toolset["tools"].as_array().into_iter().flatten() {
            if let Some(name) = name.as_str() {
                section_of.insert(name.to_owned(), section.clone());
            }
        }
    }
    let row = |function: &Value| {
        let name = function["name"].as_str().unwrap_or_default();
        json!({"name":name,"description":shown_description(function["description"].as_str().unwrap_or_default()),
            "parameters":function["parameters"],"enabled":settings.tool_enabled(name)})
    };
    let section = |name: &str| section_of.get(name).cloned().unwrap_or_else(|| "unknown".to_owned());
    let mut sections: std::collections::BTreeMap<String, Vec<Value>> = std::collections::BTreeMap::new();
    let mut total = 0;
    if let Some(name) = wanted {
        let Some(function) = tools::builtin_tool_spec(name) else {
            return Err(RpcError::new(4004, "not_found", format!("Unknown tool: {name}")));
        };
        sections.entry(section(name)).or_default().push(row(&function));
        total = 1;
    } else {
        for spec in tools::builtin_tool_specs() {
            let function = &spec["function"];
            let name = function["name"].as_str().unwrap_or_default();
            sections.entry(section(name)).or_default().push(row(function));
            total += 1;
        }
        for rows in sections.values_mut() {
            rows.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        }
    }
    Ok(json!({"sections":sections.into_iter().map(|(name, tools)| json!({"name":name,"tools":tools})).collect::<Vec<_>>(),"total":total}))
}

/// When each turn was sent, in seconds, from the gateway state saved with a conversation.
fn turn_times(authority: Option<&Value>) -> std::collections::HashMap<usize, f64> {
    authority.and_then(|authority| authority["receipts"].as_array()).into_iter().flatten()
        .filter_map(|receipt| Some((receipt["turn_index"].as_u64()? as usize, receipt["admitted_ns"].as_i64().filter(|ns| *ns > 0)?)))
        .map(|(index, ns)| (index, ns as f64 / 1e9)).collect()
}

fn complete_path(base: &Path, word: &str) -> Vec<Value> {
    let word = word.trim_start_matches('@');
    // "/name" lists the root folder: split at its only slash, the folder would read as empty,
    // the working folder.
    let (folder, prefix) = match word.rsplit_once('/') {
        Some(("", prefix)) => ("/", prefix),
        Some(pair) => pair,
        None => ("", word),
    };
    let mut names: Vec<_> = fs::read_dir(base.join(folder)).into_iter().flatten().flatten()
        .map(|entry| (entry.file_name().to_string_lossy().into_owned(), entry.path().is_dir()))
        .filter(|(name, _)| name.to_lowercase().starts_with(&prefix.to_lowercase()) && (prefix.starts_with('.') || !name.starts_with('.')))
        .collect();
    names.sort();
    names.into_iter().take(50).map(|(name, dir)| {
        let path = match folder { "" => name.clone(), "/" => format!("/{name}"), _ => format!("{folder}/{name}") };
        json!({"text":if dir { format!("{path}/") } else { path },"display":name,"kind":if dir {"folder"} else {"file"}})
    }).collect()
}

#[cfg(target_os = "macos")]
fn battery() -> Option<Value> {
    let output = std::process::Command::new("/usr/bin/pmset").args(["-g", "batt"]).output().ok()?;
    battery_report(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(any(target_os = "macos", test))]
fn battery_report(text: &str) -> Option<Value> {
    let percent = text.split('%').next()?.rsplit(|c: char| !c.is_ascii_digit()).next()?.parse::<u8>().ok()?;
    Some(json!({"available":true,"percent":percent,"plugged":text.contains("AC Power")}))
}

#[cfg(target_os = "linux")]
fn battery() -> Option<Value> {
    let mut plugged = false;
    let mut percent = None;
    for entry in fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
        let read = |name: &str| fs::read_to_string(entry.path().join(name)).map(|text| text.trim().to_owned()).unwrap_or_default();
        match read("type").as_str() {
            "Battery" => percent = percent.or_else(|| read("capacity").parse::<u8>().ok()),
            "Mains" | "USB" => plugged |= read("online") == "1",
            _ => {}
        }
    }
    percent.map(|percent| json!({"available":true,"percent":percent,"plugged":plugged}))
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn battery() -> Option<Value> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn profile_project_and_usage_responses_match_the_stored_state() {
        let dir = tempfile::tempdir().unwrap();
        let profile = dir.path().join("profiles/work");
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(&profile, config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        assert_eq!(shared.profile_name, "work");
        assert_eq!(call("profiles.describe",json!({})).await.unwrap()["name"],"work");
        assert_eq!(call("profiles.list",json!({})).await.unwrap()["profiles"][0]["name"],"default");
        call("profiles.create",json!({"name":"sibling"})).await.unwrap();
        assert!(dir.path().join("profiles/sibling").is_dir());
        assert!(!profile.join("profiles/sibling").exists());
        let folder = dir.path().join("example");
        fs::create_dir(&folder).unwrap();
        assert!(call("projects.create",json!({"primary_path":folder,"name":"x".repeat(201)})).await.is_err());
        assert!(shared.library.projects().unwrap().is_empty());
        let mut history = json!({"version":1,"summary":{"text":"prior","through":1,"compressions":3},"turns":[{"prompt":"old","model":"m","entries":[{"role":"assistant","text":"first tool","calls":[{"id":"a","name":"read_file","arguments":"{}"}]},{"role":"tool","id":"a","name":"read_file","result":"sample","approved":true},{"role":"assistant","text":"second round","calls":[]}],"status":{"state":"complete"}},{"prompt":"new","model":"m","entries":[{"role":"assistant","text":"answer","calls":[]}],"status":{"state":"complete"}}]});
        let stamp=chrono::Utc::now().timestamp_nanos_opt().unwrap();
        let rec = |i: usize, time: i64| json!({"id":format!("review-{i}"),"text":"msg","attachments":[],"model":"m","options":{},"sequence":i+1,"generation":i+1,"status":"terminal","outcome":"complete","turn_index":i,"admitted_ns":time});
        let mut auth=serde_json::to_value(Authority::default()).unwrap();
        auth["receipts"]=json!([rec(0,stamp-40*86400*1000000000),rec(1,stamp)]);
        history["authority"]=auth;
        let s = shared.library.create_session(None,Some("Active chat")).unwrap();
        hermes_engine::restore_conversation(&s.directory,history).unwrap();
        let metrics=call("insights.get",json!({"days":1})).await.unwrap();
        assert_eq!(metrics["messages"],2);
        let usage=call("session.usage",json!({"session_id":s.id})).await.unwrap();
        assert_eq!(usage["calls"],3);
        assert_eq!(usage["compressions"],3);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn config_get_and_set_roundtrip_settings_keys() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        // Existing keys, including the provider model and a dotted path.
        assert_eq!(call("config.get", json!({"key":"provider_routing"})).await.unwrap()["value"], Value::Null);
        let route = json!({"only":["vendor-a"]});
        assert_eq!(call("config.set", json!({"key":"provider_routing","value":route})).await.unwrap()["value"], route);
        assert!(call("config.set", json!({"key":"mcp_server_settings","value":{"https://example.org/mcp":{"sampling":{"typo":true}}}})).await.is_err());
        assert_eq!(call("config.get", json!({"key":"mcp_server_settings"})).await.unwrap()["value"], json!({}));
        assert_eq!(call("config.get", json!({"key":"model"})).await.unwrap(), json!({"key":"model","value":"fixture"}));
        assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "smart");
        assert_eq!(call("config.get", json!({"key":"delegation.default_role"})).await.unwrap()["value"], "default");
        assert_eq!(call("config.get", json!({"path":"personality"})).await.unwrap()["value"], "default");
        // Missing and malformed keys are invalid, never a guessed default.
        assert!(call("config.get", json!({"key":"terminal.backend"})).await.is_err());
        assert!(call("config.get", json!({"key":"nope"})).await.is_err());
        assert!(call("config.get", json!({})).await.is_err());

        // Set persists through the settings update and reads back, flat and dotted.
        assert_eq!(call("config.set", json!({"key":"approval_mode","value":"off"})).await.unwrap(),
            json!({"key":"approval_mode","value":"off"}));
        assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "off");
        assert_eq!(call("config.set", json!({"key":"memory_shared_project_rels.ws1","value":"/tmp/ws"})).await.unwrap()["value"], "/tmp/ws");
        assert_eq!(call("config.get", json!({"key":"memory_shared_project_rels.ws1"})).await.unwrap()["value"], "/tmp/ws");

        // Sibling keys in the same map survive concurrent writes: the edit
        // happens against settings re-read inside the settings lock.
        for round in 0..10 {
            let params_a = json!({"key":format!("memory_shared_project_rels.race_a{round}"),"value":"a"});
            let params_b = json!({"key":format!("memory_shared_project_rels.race_b{round}"),"value":"b"});
            let a = shared.dispatch("config.set", &params_a, &local);
            let b = shared.dispatch("config.set", &params_b, &local);
            let (a, b) = tokio::join!(a, b);
            a.unwrap();
            b.unwrap();
            assert_eq!(call("config.get", json!({"key":format!("memory_shared_project_rels.race_a{round}")})).await.unwrap()["value"], "a");
            assert_eq!(call("config.get", json!({"key":format!("memory_shared_project_rels.race_b{round}")})).await.unwrap()["value"], "b");
        }
        assert_eq!(call("config.get", json!({"key":"memory_shared_project_rels.ws1"})).await.unwrap()["value"], "/tmp/ws");

        // A supported field omitted while unset can still be saved first.
        let fallbacks = json!([{"provider":"chat","model":"fixture-model"}]);
        assert_eq!(call("config.set", json!({"key":"fallback_providers","value":fallbacks})).await.unwrap()["value"], fallbacks);
        assert_eq!(call("config.get", json!({"key":"fallback_providers"})).await.unwrap()["value"], fallbacks);
        let delegation = json!([{"provider":"chat","model":"fixture-model-2"}]);
        assert_eq!(call("config.set", json!({"key":"delegation_fallback_providers","value":delegation})).await.unwrap()["value"], delegation);
        // Clearing an unknown nested key is an error, never a silent success:
        // serde drops unknown fields, so the ack must not generalize.
        assert_eq!(call("config.set", json!({"key":"memory_embedding","value":{"endpoint_id":"fixture","dimensions":1536}})).await.unwrap()["key"], "memory_embedding");
        assert!(call("config.set", json!({"key":"memory_embedding.typo","value":null})).await.is_err());
        assert!(call("config.set", json!({"key":"memory_embedding.typo","value":"x"})).await.is_err());
        assert!(call("config.set", json!({"key":"memory_embedding","value":{"endpoint_id":"fixture","dimensions":1536,"typo":1}})).await.is_err());
        // Clearing a supported field saves and is acknowledged with null,
        // and reading the cleared field back is null rather than unknown.
        assert_eq!(call("config.set", json!({"key":"fallback_providers","value":null})).await.unwrap(),
            json!({"key":"fallback_providers","value":null}));
        assert_eq!(call("config.get", json!({"key":"fallback_providers"})).await.unwrap()["value"], Value::Null);
        assert_eq!(call("config.get", json!({"key":"delegation_fallback_providers"})).await.unwrap()["value"], json!([{"provider":"chat","model":"fixture-model-2"}]));

        // Unknown, reserved, read-only, and invalid values are rejected unchanged.
        assert!(call("config.set", json!({"key":"terminal.backend","value":"docker"})).await.is_err());
        assert!(call("config.set", json!({"key":"settings_version","value":9})).await.is_err());
        assert!(call("config.set", json!({"key":"model","value":"other"})).await.is_err());
        assert!(call("config.set", json!({"key":"approval_mode","value":"bogus"})).await.is_err());
        assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "off");

        // Writes need the private local client; reads do not.
        let remote = peer(false);
        assert!(shared.dispatch("config.set", &json!({"key":"approval_mode","value":"smart"}), &remote).await.is_err());
        assert!(shared.dispatch("config.get", &json!({"key":"approval_mode"}), &remote).await.is_ok());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn tools_show_lists_registered_tools_with_their_settings_state() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        let shown = call("tools.show", json!({})).await.unwrap();
        assert_eq!(shown["total"], 13);
        for advertised in ["terminal", "process_manage", "memory", "delegate_task", "read_channel_attachment"] {
            assert!(shown["sections"].as_array().unwrap().iter()
                .flat_map(|s| s["tools"].as_array().into_iter().flatten())
                .any(|t| t["name"] == advertised), "{advertised} missing from tools.show listing");
            let one = call("tools.show", json!({"name": advertised})).await.unwrap();
            assert_eq!(one["total"], 1, "{advertised}");
            assert_eq!(one["sections"][0]["tools"][0]["name"], advertised);
            assert_eq!(one["sections"][0]["tools"][0]["parameters"]["type"], "object", "{advertised}");
            assert_eq!(one["sections"][0]["tools"][0]["enabled"], true, "{advertised}");
        }
        let file = shown["sections"].as_array().unwrap().iter().find(|s| s["name"] == "file").unwrap();
        let read = file["tools"].as_array().unwrap().iter().find(|t| t["name"] == "read_file").unwrap();
        assert_eq!(read["description"], "Read a UTF-8 text file inside the workspace with line numbers and pagination.");
        assert_eq!(read["parameters"]["type"], "object");
        assert_eq!(read["enabled"], true);
        let one = call("tools.show", json!({"name": "read_file"})).await.unwrap();
        assert_eq!(one["total"], 1);
        assert_eq!(one["sections"][0]["name"], "file");
        assert_eq!(one["sections"][0]["tools"][0]["name"], "read_file");
        let error = call("tools.show", json!({"id": "no_such_tool"})).await.unwrap_err();
        assert_eq!(error.code, 4004);
        assert_eq!(error.data["reason"], "not_found");
        fs::write(shared.library.root().join("agent-settings.json"), json!({"file_tools": false}).to_string()).unwrap();
        let one = call("tools.show", json!({"tool": "read_file"})).await.unwrap();
        assert_eq!(one["sections"][0]["tools"][0]["enabled"], false);
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn absolute_completions_ignore_names_in_the_current_directory() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("only-in-review-directory"),"").unwrap();
        let rows = complete_path(dir.path(),"/only-in-review-directory");
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn streamed_snapshot_and_replay_cover_every_delta_once() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let shared = &gateway.shared;
        let id = shared.library.create_session(None, None).unwrap().id;
        let session = shared.session(&id).await.unwrap();
        let client = peer(true);
        let mut stream = TurnStream {
            first_tool_feedback: None, unattended: false, approval_context: None, id: "turn".into(),
            actor: EffectActor::operator(None), workspace: None,
            segment: 0, offset: 0, sealed: Default::default(), tools: Default::default(), results: Default::default(),
        };
        let cancel = CancellationToken::new();
        let history = |text: &str| serde_json::from_value(json!({"version":1,"turns":[{
            "prompt":"hello","model":"fixture","entries":[{"role":"assistant","text":text,"calls":[]}],
            "status":{"state":"running"}}]})).unwrap();
        shared.handle_event(&session, Event::Snapshot(history("")), &mut stream, &cancel);
        shared.handle_event(&session, Event::Text("🌱".into()), &mut stream, &cancel);
        let first = shared.snapshot(&session, &client, false);
        assert_eq!(first["messages"][1]["text"], "🌱");
        assert_eq!(first["native_history"]["turns"][0]["entries"][0]["text"], "🌱");
        shared.handle_event(&session, Event::Snapshot(history("🌱")), &mut stream, &cancel);
        shared.handle_event(&session, Event::Text(" grows".into()), &mut stream, &cancel);
        let replay = shared.replay(&json!({
            "session_id":id,"last_sequence":first["last_sequence"],"replay_epoch":first["replay_epoch"]
        }), &client).await.unwrap();
        assert_eq!(replay["count"], 1);
        let unqualified = shared.replay(&json!({"session_id":id,"last_sequence":first["last_sequence"]}), &client).await.unwrap();
        assert_eq!(unqualified["snapshot_required"], true);
        assert_eq!(unqualified["events"], json!([]));
        let final_snapshot = shared.snapshot(&session, &client, false);
        assert_eq!(final_snapshot["messages"][1]["text"], "🌱 grows");
        assert_eq!(final_snapshot["last_sequence"], replay["last_sequence"]);
        assert_eq!(stream.offset, 8);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn snapshot_info_and_revision_describe_the_same_state() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let id = gateway.shared.library.create_session(None, None).unwrap().id;
        let session = gateway.shared.session(&id).await.unwrap();
        let revision = lock(&session.view).revision;
        lock(&session.config).model = revision.to_string();
        let stop = CancellationToken::new();
        let writer = std::thread::spawn({
            let stop = stop.clone();
            let session = session.clone();
            move || while !stop.is_cancelled() {
                let mut config = lock(&session.config);
                let mut view = lock(&session.view);
                view.revision += 1;
                config.model = view.revision.to_string();
            }
        });
        let client = peer(true);
        let consistent = (0..500).all(|_| {
            let snapshot = gateway.shared.snapshot(&session, &client, false);
            snapshot["info"]["model"] == snapshot["revision"].to_string()
        });
        stop.cancel();
        writer.join().unwrap();
        assert!(consistent, "snapshot returned the model from a different revision");
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn model_options_report_the_catalog_authentication_outcome() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let router = Router::new()
            .route("/accepted/models", get(|| async { axum::Json(json!({"data":[{"id":"fixture"}]})) }))
            .route("/refused/models", get(|| async { StatusCode::UNAUTHORIZED }))
            .route("/unavailable/models", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        for (route, authenticated) in [("accepted", Some(true)), ("refused", Some(false)), ("unavailable", None)] {
            let config = Config { base_url: format!("http://{address}/{route}"), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() };
            let profile = tempfile::tempdir().unwrap();
            let gateway = Gateway::start(GatewayConfig::new(profile.path(), config)).await.unwrap();
            let options = gateway.shared.dispatch("model.options", &json!({}), &peer(true)).await.unwrap();
            assert_eq!(options["providers"][0]["authenticated"], json!(authenticated), "{route}");
            gateway.shutdown().await.unwrap();
        }
        server.abort();
    }

    fn peer(local_native: bool) -> Peer {
        Peer { id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native, provider_admin: local_native, verified_identity: None, member: None, principal: None, allow_unattached: false }
    }

    #[tokio::test]
    async fn moving_a_chat_between_projects_follows_the_destination_and_refuses_an_open_chat() {
        let dir = tempfile::tempdir().unwrap();
        let (site, docs) = (dir.path().join("site"), dir.path().join("docs"));
        fs::create_dir(&site).unwrap();
        fs::create_dir(&docs).unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path().join("profile"), config)).await.unwrap();
        let shared = gateway.shared.clone();
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
                let site_id = call("projects.create", json!({"primary_path":site,"name":"Site"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
        let docs_id = call("projects.create", json!({"primary_path":docs,"name":"Docs"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
        let created = call("session.create", json!({"title":"Plan","project_id":site_id})).await.unwrap();
        let id = created["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":id})).await.unwrap();

        // A destination that is not a project, and a missing one, are refused before anything moves.
        assert_eq!(call("catalog.session.move", json!({"session_id":id})).await.unwrap_err().code, -32602);
        assert_eq!(call("catalog.session.move", json!({"session_id":id,"project_id":""})).await.unwrap_err().code, -32602);
        assert_eq!(call("catalog.session.move", json!({"session_id":id,"project_id":"project-missing"})).await.unwrap_err().code, 4004);
        assert_eq!(shared.library.session(&id).unwrap().project_id.as_deref(), Some(site_id.as_str()));

        // The moved chat keeps its folder and files, and comes back in the destination workspace.
        let moved = call("catalog.session.move", json!({"session_id":id,"project_id":docs_id})).await.unwrap();
        assert_eq!(moved["session"]["project_id"], json!(docs_id));
        assert_eq!(moved["session"]["directory"], json!(shared.library.session_dir(&id).unwrap().to_string_lossy()), "the chat keeps the folder it owns");
        let resumed = call("session.resume", json!({"session_id":id})).await.unwrap();
        assert_eq!(resumed["info"]["cwd"], json!(fs::canonicalize(&docs).unwrap().to_string_lossy()));
        assert_eq!(resumed["info"]["project_id"], json!(docs_id));
        let settings = Settings::read(&shared.library.session_dir(&id).unwrap()).unwrap();
        assert_eq!(settings.cwd.as_deref(), Some(fs::canonicalize(&docs).unwrap().as_path()));

        // A chat that is still open cannot move: its engine owns the workspace it opened with.
        let busy = call("catalog.session.move", json!({"session_id":id,"project_id":site_id})).await.unwrap_err();
        assert_eq!(busy.code, 4001);
        assert!(busy.message.contains("Close this conversation"), "{}", busy.message);
        assert_eq!(shared.library.session(&id).unwrap().project_id.as_deref(), Some(docs_id.as_str()));

        // Moving out of every project returns it to its own folder.
        call("session.close", json!({"session_id":id})).await.unwrap();
        let loose = call("catalog.session.move", json!({"session_id":id,"project_id":Value::Null})).await.unwrap();
        assert_eq!(loose["session"]["project_id"], Value::Null);
        let resumed = call("session.resume", json!({"session_id":id})).await.unwrap();
        assert_eq!(resumed["info"]["cwd"], json!(shared.library.session_dir(&id).unwrap().join("workspace").to_string_lossy()));
        drop(shared);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_failed_prompt_refresh_aborts_the_move_and_a_retry_repairs_it() {
        use rusqlite::Connection;

        let dir = tempfile::tempdir().unwrap();
        let (site, docs) = (dir.path().join("site"), dir.path().join("docs"));
        fs::create_dir(&site).unwrap();
        fs::create_dir(&docs).unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let root = dir.path().join("profile");
        let gateway = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
        let shared = gateway.shared.clone();
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        let site_id = call("projects.create", json!({"primary_path":site,"name":"Site"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
        let docs_id = call("projects.create", json!({"primary_path":docs,"name":"Docs"})).await.unwrap()["project"]["id"].as_str().unwrap().to_owned();
        let id = call("session.create", json!({"title":"Plan","project_id":site_id})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.close", json!({"session_id":id})).await.unwrap();
        let session_dir = shared.library.session_dir(&id).unwrap();
        let db_path = root.join("mercury.db");
        let conversation = format!("sessions/{id}");

        // Pin a snapshot that names the source workspace's instructions. A move must clear it.
        {
            let db = Connection::open(&db_path).unwrap();
            db.execute_batch(r#"
                CREATE TABLE IF NOT EXISTS conversation_prompt_snapshots (
                    conversation TEXT NOT NULL, scope TEXT NOT NULL, body TEXT NOT NULL,
                    PRIMARY KEY (conversation, scope))
            "#).unwrap();
            db.execute(
                "INSERT INTO conversation_prompt_snapshots (conversation, scope, body)
                 VALUES (?1, ?2, ?3) ON CONFLICT (conversation, scope) DO UPDATE SET body = excluded.body",
                rusqlite::params![conversation, "native", serde_json::to_string(&json!({"system":"source workspace instructions","tools":[]})).unwrap()],
            ).unwrap();
        }
        let snapshot_rows = |conversation: &str| -> i64 {
            Connection::open(&db_path).unwrap().query_row(
                "SELECT count(*) FROM conversation_prompt_snapshots WHERE conversation = ?1",
                [conversation], |row| row.get(0),
            ).unwrap()
        };
        assert_eq!(snapshot_rows(&conversation), 1, "the source snapshot must be pinned before the move");

        // A bot belongs to its roster. Reject a move without invalidating its pinned instructions.
        let bot = shared.library.create_bot("Ada", "", "", "").unwrap();
        let chat = shared.library.bot_chat(&bot.name).unwrap();
        let bot_conversation = format!("sessions/{}", chat.id);
        Connection::open(&db_path).unwrap().execute(
            "INSERT INTO conversation_prompt_snapshots (conversation, scope, body)
             SELECT ?1, scope, body FROM conversation_prompt_snapshots WHERE conversation = ?2",
            [&bot_conversation, &conversation],
        ).unwrap();
        assert_eq!(snapshot_rows(&bot_conversation), 1);
        assert_eq!(call("catalog.session.move", json!({"session_id":chat.id,"project_id":docs_id})).await.unwrap_err().code, -32602);
        assert_eq!(snapshot_rows(&bot_conversation), 1, "a refused move cleared the bot's prompt");
        let before_cwd = Settings::read(&session_dir).unwrap().cwd;

        // Fail only the snapshot clear: the trigger aborts its DELETE while catalog and settings
        // writes would still succeed. The old unwrap_or(false) called that a successful move.
        {
            let db = Connection::open(&db_path).unwrap();
            db.execute_batch(r#"
                CREATE TRIGGER reject_snapshot_clear BEFORE DELETE ON conversation_prompt_snapshots
                BEGIN SELECT RAISE(ABORT, 'fixture rejected the prompt snapshot write'); END;
            "#).unwrap();
        }
        let failed = call("catalog.session.move", json!({"session_id":id,"project_id":docs_id})).await.unwrap_err();
        assert_eq!(failed.code, -32603, "{failed:?}");
        assert_eq!(shared.library.session(&id).unwrap().project_id.as_deref(), Some(site_id.as_str()), "a failed refresh must not publish the destination");
        assert_eq!(Settings::read(&session_dir).unwrap().cwd, before_cwd, "settings must not change on a failed refresh");
        assert_eq!(snapshot_rows(&conversation), 1, "the stale source snapshot must survive for the retry");

        // Drop the fixture and retry: the move clears the snapshot and lands in the destination.
        {
            let db = Connection::open(&db_path).unwrap();
            db.execute_batch("DROP TRIGGER reject_snapshot_clear;").unwrap();
        }
        let moved = call("catalog.session.move", json!({"session_id":id,"project_id":docs_id})).await.unwrap();
        assert_eq!(moved["moved"], json!(true));
        assert_eq!(moved["context_refreshed"], json!(true));
        assert_eq!(moved["session"]["project_id"], json!(docs_id));
        assert_eq!(snapshot_rows(&conversation), 0, "the retry repaired the stale source snapshot");
        assert_ne!(Settings::read(&session_dir).unwrap().cwd, before_cwd);

        drop(shared);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cron_manage_keeps_the_limit_and_zone_it_is_given_and_never_guesses_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let call = |params: Value| { let shared = gateway.shared.clone(); async move { shared.dispatch("cron.manage", &params, &peer(true)).await } };
        let error = call(json!({"action":"create","name":"finite","prompt":"sample","repeat":4_294_967_296_u64})).await.unwrap_err();
        assert!(error.message.contains("repeat"), "{}", error.message);
        assert!(call(json!({"action":"create","name":"finite","prompt":"sample","repeat":"three"})).await.is_err());
        assert!(gateway.shared.scheduler.jobs().unwrap().is_empty());
        call(json!({"action":"create","name":"daily","prompt":"sample","repeat":3,"timezone":"Australia/Sydney"})).await.unwrap();
        let job = gateway.shared.scheduler.jobs().unwrap().pop().unwrap();
        assert_eq!((job.timezone(), job.repeat.times), ("Australia/Sydney", Some(3)));
        assert!(call(json!({"action":"create","name":"bad zone","prompt":"sample","timezone":"Mars/Base"})).await.is_err());
        call(json!({"action":"create","name":"daily","prompt":"another"})).await.unwrap();
        let error = call(json!({"action":"pause","name":"daily"})).await.unwrap_err();
        assert!(error.message.contains("Several jobs"), "{}", error.message);
        assert!(gateway.shared.scheduler.jobs().unwrap().iter().all(|job| job.enabled), "neither was paused");
        call(json!({"action":"pause","name":job.id})).await.unwrap();
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn cron_manage_refuses_a_new_run_after_the_owner_starts_draining() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let job = gateway.shared.scheduler.create(cron::Draft {
            prompt: "report".into(), paused: true, ..Default::default()
        }, chrono::Utc::now()).unwrap();
        {
            let _admissions = lock(&gateway.shared.admissions);
            gateway.shared.shutdown.cancel();
        }
        let error = gateway.shared.dispatch("cron.manage", &json!({"action":"run","name":job.id}), &peer(true)).await.unwrap_err();
        assert!(error.message.contains("shutting down"));
        assert!(gateway.shared.scheduler.runs(&job.id).unwrap().is_empty());
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_chat_reopens_after_its_profile_folder_moves() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let (before, after) = (dir.path().join("work"), dir.path().join("office"));
        let gateway = Gateway::start(GatewayConfig::new(&before, config.clone())).await.unwrap();
        let local = peer(true);
        let session = gateway.shared.dispatch("session.create", &json!({"title":"Chat"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        // Renaming saves the chat's settings, with its workspace's absolute path.
        gateway.shared.dispatch("session.title", &json!({"session_id":session,"title":"Renamed"}), &local).await.unwrap();
        gateway.shared.dispatch("session.close", &json!({"session_id":session}), &local).await.unwrap();
        gateway.shutdown().await.unwrap();
        // As a profile rename does.
        fs::rename(&before, &after).unwrap();
        let gateway = Gateway::start(GatewayConfig::new(&after, config)).await.unwrap();
        gateway.shared.dispatch("session.resume", &json!({"session_id":session}), &local).await.unwrap();
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn reopening_keeps_an_existing_workspace_with_a_matching_suffix() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), ..Default::default() };
        let root = dir.path().join("profile");
        let gateway = Gateway::start(GatewayConfig::new(&root, config.clone())).await.unwrap();
        let peer = peer(true);
        let created = gateway.shared.dispatch("session.create", &json!({}), &peer).await.unwrap();
        let id = created["session_id"].as_str().unwrap();
        gateway.shared.dispatch("session.close", &json!({"session_id":id}), &peer).await.unwrap();
        gateway.shutdown().await.unwrap();

        let workspace = dir.path().join("custom").join("sessions").join(id).join("workspace");
        fs::create_dir_all(&workspace).unwrap();
        let workspace = fs::canonicalize(workspace).unwrap();
        let session = Library::open(&root).unwrap().session(id).unwrap();
        let mut settings = Settings::read(&session.directory).unwrap();
        settings.cwd = Some(workspace.clone());
        settings.save(&session.directory).unwrap();

        let reopened = Gateway::start(GatewayConfig::new(&root, config)).await.unwrap();
        let snapshot = reopened.shared.dispatch("session.resume", &json!({"session_id":id}), &peer).await.unwrap();
        assert_eq!(Path::new(snapshot["info"]["cwd"].as_str().unwrap()), workspace);
        reopened.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn the_chat_list_says_which_chats_are_pinned() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
        let local = peer(true);
        let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await.unwrap();
        let pinned = call("session.create", json!({"title":"Pinned"})).await["session_id"].as_str().unwrap().to_owned();
        call("session.create", json!({"title":"Loose"})).await;
        call("catalog.session.set", json!({"session_id":pinned,"pinned":true})).await;
        let rows = call("session.list", json!({"scope":"stored"})).await;
        let pin = |title: &str| rows["sessions"].as_array().unwrap().iter().find(|row| row["title"] == title).unwrap()["pinned"].clone();
        assert_eq!((pin("Pinned"), pin("Loose")), (json!(true), json!(false)));
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn every_advertised_method_answers_in_its_published_shape() {
        use hermes_engine::managed_skills::{FileEdit, Operation, SkillAction, Store};

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("Design");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("notes.md"), "x").unwrap();
        let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config)).await.unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

        let made = call("projects.create", json!({"name":"Design work","folders":[folder],"use":true})).await.unwrap();
        let id = made["project"]["id"].as_str().unwrap().to_owned();
        assert_eq!(call("projects.list", json!({})).await.unwrap()["active_id"], id);
        assert_eq!(call("projects.update", json!({"id":id,"name":"Renamed"})).await.unwrap()["project"]["name"], "Renamed");
        assert_eq!(call("projects.get", json!({"id":id})).await.unwrap()["project"]["name"], "Renamed");
        assert_eq!(call("projects.for_cwd", json!({"cwd":folder})).await.unwrap()["project"]["id"], id);
        assert_eq!(call("complete.path", json!({"cwd":folder,"word":"@no"})).await.unwrap()["items"][0]["text"], "notes.md");
        call("projects.set_active", json!({"id":null})).await.unwrap();

        assert!(call("profiles.create", json!({"name":"work","soul":"Be brief."})).await.unwrap()["soul_written"] == true);
        assert_eq!(call("profiles.describe", json!({"name":"work"})).await.unwrap()["soul"], "Be brief.");
        assert!(call("profiles.list", json!({})).await.unwrap()["profiles"].as_array().unwrap().iter().any(|p| p["name"] == "work"));
        assert_eq!(call("config.get", json!({"key":"approval_mode"})).await.unwrap()["value"], "smart");
        assert_eq!(call("config.set", json!({"key":"approval_mode","value":"smart"})).await.unwrap()["value"], "smart");

        let job = call("cron.manage", json!({"action":"create","name":"daily","prompt":"report","schedule":"0 9 * * *"})).await.unwrap();
        assert_eq!(job["jobs"][0]["name"], "daily");
        assert_eq!(call("cron.manage", json!({"action":"pause","name":"daily"})).await.unwrap()["jobs"][0]["enabled"], false);
        assert_eq!(call("cron.manage", json!({"action":"remove","name":"daily"})).await.unwrap()["count"], 0);

        let session = call("session.create", json!({"title":"Chat"})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
        call("session.resume", json!({"session_id":session})).await.unwrap();
        let of = || json!({"session_id":session});
        assert_eq!(call("session.most_recent", json!({})).await.unwrap()["session_id"], session);
        assert_eq!(call("session.usage", of()).await.unwrap()["context_estimated"], true);
        assert_eq!(call("session.context_breakdown", of()).await.unwrap()["categories"].as_array().unwrap().len(), 4);
        assert_eq!(call("session.compress", of()).await.unwrap()["status"], "noop");
        assert_eq!(call("rollback.list", of()).await.unwrap()["enabled"], false);
        call("session.close", of()).await.unwrap();
        assert_eq!(call("session.archive", of()).await.unwrap()["archived"], true);
        assert_eq!(call("session.delete", of()).await.unwrap()["deleted"], session);

        // Its url and outcome are required, as upstream's FreeTierChallengeResultParams.
        assert!(call("free_tier.challenge_result", json!({"url":"https://challenge.example/a","outcome":"closed"})).await.unwrap()["accepted"].is_boolean());
        // The screen's lease: one viewer takes over, and the public view never carries its id.
        let taken = call("display.lease.acquire", json!({"viewer_id":"viewer-a"})).await.unwrap();
        assert_eq!(taken["lease"]["holder"], "human");
        assert!(taken["lease"]["viewer_id"].is_null());
        assert_eq!(call("display.status", json!({})).await.unwrap()["lease"]["holder"], "human");
        assert_eq!(call("display.thumbnail", json!({})).await.unwrap()["available"], false);
        assert_eq!(call("display.lease.release", json!({"viewer_id":"viewer-a"})).await.unwrap()["lease"]["holder"], "agent");
        // Starting needs a Linux host with Xvnc and Xfce, which this test does not assume.
        let store = Store::new(shared.library.root());
        let propose = |name: &str| {
            store
                .propose(vec![Operation {
                    name: name.into(),
                    action: SkillAction::Create,
                    expected_revision: None,
                    files: vec![FileEdit::Put {
                        path: "SKILL.md".into(),
                        content: format!(
                            "---\nname: {name}\ndescription: Method fixture\n---\nReview this procedure.\n"
                        ),
                    }],
                }])
                .unwrap()
        };
        let review = propose("method-fixture");
        assert_eq!(
            call("skill.review.list", json!({})).await.unwrap()["reviews"][0]["id"],
            review.id
        );
        assert_eq!(
            call("skill.review.get", json!({"proposal_id":review.id})).await.unwrap()["revision"],
            review.revision
        );
        let decision = json!({"proposal_id":review.id,"expected_revision":review.revision});
        assert_eq!(call("skill.review.approve", decision).await.unwrap()["status"], "approved");
        let protection = json!({"name":"method-fixture","expected_revision":1,"protected":true});
        assert_eq!(call("skill.protect", protection).await.unwrap()["protected"], true);
        let pinned = json!({"name":"method-fixture","expected_revision":2,"pinned":true});
        assert_eq!(call("skill.curator.pin", pinned).await.unwrap()["pinned"], true);
        let policy = json!({"idle_seconds":30,"interval_seconds":60,"stale_days":14,"archive_days":30});
        assert_eq!(call("skill.curator.configure", json!({"policy":policy})).await.unwrap()["policy"], policy);
        let graph = call("skill.learning.graph", json!({"name":"method-fixture"})).await.unwrap();
        assert_eq!(graph["skills"][0]["id"], "method-fixture");
        assert_eq!(graph["skills"][0]["pinned"], true);
        let restorable = propose("restore-fixture");
        store.resolve(&restorable.id, &restorable.revision, true).unwrap();
        let archive = store.propose(vec![Operation {
            name: "restore-fixture".into(),
            action: SkillAction::Archive,
            expected_revision: Some(1),
            files: vec![],
        }]).unwrap();
        store.resolve(&archive.id, &archive.revision, true).unwrap();
        assert_eq!(call("skill.curator.restore", json!({"name":"restore-fixture","expected_revision":2})).await.unwrap()["archived"], false);
        let edit = store.propose(vec![Operation {
            name: "restore-fixture".into(),
            action: SkillAction::Edit,
            expected_revision: Some(3),
            files: vec![FileEdit::Put {
                path: "SKILL.md".into(),
                content: "---\nname: restore-fixture\ndescription: Method fixture\n---\nA changed procedure.\n".into(),
            }],
        }]).unwrap();
        store.resolve(&edit.id, &edit.revision, true).unwrap();
        let rollback = call("skill.rollback", json!({"name":"restore-fixture","revision":1})).await.unwrap();
        assert_eq!((rollback["status"].as_str(), rollback["skills"][0].as_str()), (Some("pending"), Some("restore-fixture")));
        let review = propose("rejection-fixture");
        let decision = json!({"proposal_id":review.id,"expected_revision":review.revision});
        assert_eq!(call("skill.review.reject", decision).await.unwrap()["status"], "rejected");

        let unanswered = [
            "llm.oneshot", "command.resolve", "skill.curator.consolidate",
            "free_tier.challenge_result", "display.start", "display.lease.acquire",
        ];
        let exercised_with_arguments = [
            "config.get", "config.set", "inbox.read",
            "profiles.create", "projects.create", "projects.update", "projects.get",
            "skill.curator.configure", "skill.curator.pin", "skill.curator.restore",
            "skill.protect", "skill.review.get", "skill.review.approve", "skill.review.reject", "skill.rollback",
        ];
        for method in METHODS.iter().filter(|name| !name.starts_with("session.") && !name.starts_with("rollback.") && !unanswered.contains(name)
            && !exercised_with_arguments.contains(name))
        {
            call(method, json!({})).await.unwrap_or_else(|error| panic!("{method}: {}", error.message));
        }

        // Another authenticated client may look, and may not change the profile.
        let other = peer(false);
        for (method, params) in [("projects.create", json!({"folders":[folder]})), ("profiles.create", json!({"name":"x"})), ("cron.manage", json!({"action":"run","name":"a"})), ("session.delete", of())] {
            assert!(shared.dispatch(method, &params, &other).await.is_err(), "{method}");
        }
        assert!(shared.dispatch("projects.list", &json!({}), &other).await.is_ok());
        assert!(shared.dispatch("skill.learning.graph", &json!({}), &other).await.is_err());
        assert!(shared.dispatch("skill.curator.status", &json!({}), &other).await.is_err());
        assert_eq!(METHODS.len(), METHODS.iter().collect::<std::collections::BTreeSet<_>>().len());
        gateway.shutdown().await.unwrap();
    }

    #[test]
    fn reads_the_battery_report() {
        let text = "Now drawing from 'AC Power'\n -InternalBattery-0 (id=1)\t87%; charging; 0:40 remaining";
        assert_eq!(battery_report(text).unwrap(), json!({"available":true,"percent":87,"plugged":true}));
        assert!(battery_report("Now drawing from 'AC Power'").is_none());
    }
    #[tokio::test]
    async fn an_unreadable_conversation_is_left_out_of_the_session_list() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        };
        let gateway = Gateway::start(GatewayConfig::new(dir.path().join("data"), config))
            .await
            .unwrap();
        let shared = &gateway.shared;
        let local = peer(true);
        let call =
            async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
        let good = call("session.create", json!({"title":"Good"}))
            .await
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let bad = call("session.create", json!({"title":"Bad"}))
            .await
            .unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        call("session.close", json!({"session_id":good}))
            .await
            .unwrap();
        call("session.close", json!({"session_id":bad}))
            .await
            .unwrap();
        fs::write(
            shared
                .library
                .session_dir(&bad)
                .unwrap()
                .join("gateway.json"),
            "{not json",
        )
        .unwrap();

        let listed = call("session.list", json!({"scope":"stored"}))
            .await
            .unwrap();
        let ids: Vec<_> = listed["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["id"].clone())
            .collect();
        assert_eq!(ids, vec![json!(good)]);
        // A keyed create still succeeds while another conversation is damaged.
        call(
            "session.create",
            json!({"title":"Keyed","request_id":"fixture-key"}),
        )
        .await
        .unwrap();
        gateway.shutdown().await.unwrap();
    }
}

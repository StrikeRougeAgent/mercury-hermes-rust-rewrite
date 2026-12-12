use super::*;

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

    /// Best known verification evidence for a cwd/session (contract
    /// `verification.status`). Read-only: never runs checks. Mercury has no
    /// verification ledger, so evidence is the latest terminal run already
    /// recorded in the session transcript and edits are the checkpoint
    /// store's recorded writes; with checkpoints off, `changed_paths` is
    /// null (not checked) rather than an empty list. Read failures fail open
    /// to `unknown`, as upstream's handler does.
    async fn verification_status(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        let _profile = optional_string(params, "profile")?;
        let sid = optional_string(params, "session_id")?
            .or(optional_string(params, "session_key")?)
            .map(str::trim)
            .filter(|sid| !sid.is_empty())
            .map(str::to_owned);
        let cwd = optional_string(params, "cwd")?
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty())
            .map(PathBuf::from);
        // A member only ever sees evidence from sessions it may view.
        let sid = match (&sid, &peer.member) {
            (Some(sid), Some(actor)) => match self.library.session(sid) {
                Ok(summary) if self.member_views_session(actor, &summary) => Some(sid.clone()),
                _ => None,
            },
            _ => sid,
        };
        let mut live_turns: Option<Vec<hermes_engine::Turn>> = None;
        let mut live_cwd = None;
        if let Some(sid) = &sid
            && let Some(session) = self.sessions.lock().await.get(sid).cloned()
        {
            // Settings before view, matching `info`: nested guards in the
            // opposite order deadlock concurrent verification/info calls.
            live_cwd = lock(&session.settings).cwd.clone();
            let view = lock(&session.view);
            live_turns = Some(view.history.turns.clone());
        }
        let turns: Result<Option<Vec<hermes_engine::Turn>>, anyhow::Error> = match live_turns {
            Some(turns) => Ok(Some(turns)),
            None => {
                let library = self.library.clone();
                let history_sid = sid.clone();
                match blocking(move || -> anyhow::Result<Option<Vec<hermes_engine::Turn>>> {
                    let Some(sid) = &history_sid else { return Ok(None) };
                    let Ok(dir) = library.session_dir(sid) else { return Ok(None) };
                    Ok(Some(read_history(&dir)?.turns))
                })
                .await
                {
                    Ok(turns) => Ok(turns),
                    Err(error) => Err(anyhow::anyhow!("{error:?}")),
                }
            }
        };
        let workspace = match &sid {
            Some(sid) => self.library.workspace_for_session(sid).ok().flatten(),
            None => None,
        };
        let candidate = cwd
            .or(live_cwd)
            .or(workspace)
            .or(self.library.selected_project().ok().flatten().map(|project| project.path));
        let root = candidate.map(|path| path.canonicalize().unwrap_or(path));
        let profile_root = self.library.root().to_path_buf();
        blocking(move || Ok(verification_document(root, sid, turns, profile_root))).await
    }

    /// Delete one stored session through the catalog path `session.delete`
    /// uses (archive first: the library deletes archived chats only).
    async fn prune_delete(self: &Arc<Self>, id: &str, peer: &Peer) -> std::result::Result<(), RpcError> {
        if self.library.session(id).is_ok_and(|summary| !summary.archived) {
            self.catalog_edit("catalog.session.set", &json!({"session_id":id,"archived":true}), peer).await?;
        }
        self.catalog_edit("catalog.session.delete", &json!({"session_id":id}), peer).await?;
        Ok(())
    }

    /// `session.prune`: delete stored sessions in exactly one upstream mode
    /// (`filters`, `never_active_days`, `ids`, or `empty`), never a live or
    /// running one. The PRIVATE gate in `profile_method` (the private local
    /// client) is Mercury's analogue of upstream's native-owner +
    /// `session:operator` check. `dry_run` is a Mercury extension upstream
    /// does not carry: it reports the counts without deleting.
    pub(crate) async fn prune_sessions(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        fn days(value: Option<&Value>, field: &str) -> std::result::Result<f64, RpcError> {
            value.and_then(Value::as_f64).filter(|days| days.is_finite() && *days >= 0.0 && *days <= 365_000.0)
                .ok_or_else(|| RpcError::invalid(format!("{field} must be a nonnegative number of days")))
        }
        fn stamp(value: &str) -> Option<chrono::DateTime<chrono::Utc>> {
            chrono::DateTime::parse_from_rfc3339(value).ok().map(|time| time.with_timezone(&chrono::Utc))
        }
        if params.as_object().is_none_or(|object| object.keys().any(|key| !matches!(key.as_str(), "filters" | "never_active_days" | "ids" | "empty" | "dry_run"))) {
            return Err(RpcError::invalid("session.prune accepts only filters, never_active_days, ids, empty, or dry_run"));
        }
        let dry_run = match params.get("dry_run").filter(|value| !value.is_null()) {
            None => false,
            Some(value) => value.as_bool().ok_or_else(|| RpcError::invalid("dry_run must be a boolean"))?,
        };
        let present = |key: &str| params.get(key).filter(|value| !value.is_null());
        let (filters, never_active, ids, empty) = (present("filters"), present("never_active_days"), present("ids"), present("empty"));
        if empty.is_some_and(|value| value.as_bool().is_none()) {
            return Err(RpcError::invalid("empty must be a boolean"));
        }
        let modes = filters.is_some() as u32 + never_active.is_some() as u32 + ids.is_some() as u32
            + empty.is_some_and(|value| value.as_bool() == Some(true)) as u32;
        let ids_mode = ids.is_some();
        let never_active_mode = never_active.is_some();
        if modes != 1 {
            return Err(RpcError::invalid("session.prune requires exactly one of filters, never_active_days, ids, or empty"));
        }
        // Snapshot routes without touching unrelated sessions. Catalog deletion
        // rechecks the selected writer and evicts it only if still detached and idle.
        use std::collections::HashSet;
        let (busy, idle): (HashSet<_>, HashSet<_>) = {
            let sessions = self.sessions.lock().await;
            sessions.keys().cloned().partition(|id| {
                let session = &sessions[id];
                Arc::strong_count(session) > 1 || !Self::detached_idle(session)
            })
        };
        let library = self.library.clone();
        let (summaries, active_id) = blocking(move || {
            // ArchiveFilter::All: the default Active view hides prune's targets.
            let summaries = library.list_sessions(&hermes_library::SessionQuery {
                archive: hermes_library::ArchiveFilter::All,
                ..Default::default()
            })?;
            let active = library.active_session()?.map(|summary| summary.id);
            Ok((summaries, active))
        }).await?;
        let live = |id: &str| busy.contains(id) || active_id.as_deref() == Some(id);
        // (candidates to delete, busy candidates skipped, named ids skipped)
        let (candidates, skipped, skipped_ids): (Vec<String>, usize, Vec<String>) = if let Some(ids) = ids {
            let named = ids.as_array().ok_or_else(|| RpcError::invalid("ids must be an array"))?;
            if named.len() > 500 || named.iter().any(|id| !id.as_str().is_some_and(|id| !id.is_empty())) {
                return Err(RpcError::invalid("ids must hold at most 500 nonempty session ids"));
            }
            let mut candidates = Vec::new();
            let mut skipped_ids = Vec::new();
            for id in named.iter().filter_map(Value::as_str) {
                if candidates.contains(&id.to_owned()) || skipped_ids.contains(&id.to_owned()) { continue; }
                if summaries.iter().any(|summary| summary.id == id) && !live(id) {
                    candidates.push(id.to_owned());
                } else {
                    skipped_ids.push(id.to_owned());
                }
            }
            (candidates, 0, skipped_ids)
        } else if let Some(filters) = filters {
            let filters = filters.as_object().ok_or_else(|| RpcError::invalid("filters must be an object"))?;
            if filters.keys().any(|key| key != "older_than_days") {
                return Err(RpcError::invalid("session.prune filters accepts only older_than_days in the Rust gateway"));
            }
            let cutoff = chrono::Utc::now() - chrono::Duration::seconds((days(filters.get("older_than_days"), "filters.older_than_days")? * 86_400.0) as i64);
            let matches = |summary: &hermes_library::SessionSummary| {
                summary.archived && !summary.pinned && active_id.as_deref() != Some(summary.id.as_str())
                    && stamp(summary.recency()).is_some_and(|time| time < cutoff)
            };
            let skipped = summaries.iter().filter(|summary| matches(summary) && busy.contains(&summary.id)).count();
            (summaries.iter().filter(|summary| matches(summary) && !busy.contains(&summary.id)).map(|summary| summary.id.clone()).collect(), skipped, Vec::new())
        } else if let Some(never_active) = never_active {
            let cutoff = chrono::Utc::now() - chrono::Duration::seconds((days(Some(never_active), "never_active_days")? * 86_400.0) as i64);
            let matches = |summary: &hermes_library::SessionSummary| {
                summary.last_active.is_none() && !summary.pinned && active_id.as_deref() != Some(summary.id.as_str())
                    && stamp(&summary.created_at).is_some_and(|time| time < cutoff)
            };
            let skipped = summaries.iter().filter(|summary| matches(summary) && busy.contains(&summary.id)).count();
            (summaries.iter().filter(|summary| matches(summary) && !busy.contains(&summary.id)).map(|summary| summary.id.clone()).collect(), skipped, Vec::new())
        } else {
            let matches = |summary: &hermes_library::SessionSummary| {
                summary.is_empty_draft() && !summary.pinned && active_id.as_deref() != Some(summary.id.as_str())
            };
            let skipped = summaries.iter().filter(|summary| matches(summary) && busy.contains(&summary.id)).count();
            (summaries.iter().filter(|summary| matches(summary) && !busy.contains(&summary.id)).map(|summary| summary.id.clone()).collect(), skipped, Vec::new())
        };
        if !dry_run {
            for id in &candidates {
                self.prune_delete(id, peer).await?;
            }
        }
        let deleted = candidates.len();
        let mode_result = if ids_mode {
            json!({"deleted":deleted,"skipped_ids":skipped_ids})
        } else if never_active_mode {
            let evicted = candidates.iter().filter(|id| idle.contains(*id)).count();
            json!({"deleted":deleted,"routing_deleted":evicted,"skipped":skipped})
        } else {
            json!({"deleted":deleted,"skipped":skipped})
        };
        Ok(if dry_run {
            let mut result = mode_result;
            result["dry_run"] = json!(true);
            result
        } else {
            mode_result
        })
    }

    pub(crate) async fn profile_method(self: &Arc<Self>, method: &str, params: &Value, peer: &Peer) -> RpcResult {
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
        // Writes need the private local client, like `cron.manage` changes. Upstream
        // `cron.status` and the observatory form of `cron.recover` only read admitted
        // work, so they stay open to any canonical peer; the boot scan settles runs.
        let changes = (method == "cron.manage" && params["action"].as_str().is_some_and(|action| action != "list"))
            || matches!(method, "cron.submit" | "cron.cancel")
            || (method == "cron.recover"
                && params.get("job_id").is_none_or(|value| value.is_null())
                && params.get("request_id").is_none_or(|value| value.is_null()));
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
            "session.prune" => self.prune_sessions(params, peer).await,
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
                    let dir = session.dir.clone();
                    let records = blocking(move || hermes_engine::usage::read(&dir)).await?;
                    let mut usage = usage_fields(model, &hermes_engine::usage::total(&records));
                    // The lifetime the latest marked request asked for; later requests start from it.
                    if let Some(tier) = records.iter().rev().find_map(|record| record.cache_ttl) {
                        usage["cache_ttl"] = json!(tier);
                    }
                    for (key, value) in [("calls", json!(calls)), ("compressions", json!(compressions)), ("context_used", json!(used)),
                        ("context_max", json!(window)), ("context_percent", json!(percent)), ("context_source", json!("estimate")),
                        ("context_estimated", json!(true))] {
                        usage[key] = value;
                    }
                    return Ok(usage);
                }
                let category = |id: &str, label: &str, color: &str, tokens: usize| json!({"id":id,"label":label,"color":color,"tokens":tokens});
                Ok(json!({"categories":[category("messages", "Messages", "blue", messages), category("tools", "Tool results", "green", results),
                    category("summary", "Summary", "purple", summary), category("definitions", "Tool definitions", "gray", definitions)],
                    "context_used":used,"context_max":window,"context_percent":percent,"estimated_total":used,"context_estimated":true,"context_source":"estimate","model":model}))
            }
            "profiles.list" => {
                // bot_mode_protocol: true — the engine injects the roster
                // protocol section + message_agent tool into canonical Bot
                // Chat sessions (gateway marks them at open; engine gate).
                let hosted = !self.mount.is_empty();
                let profiles = blocking(move || {
                    if hosted { Ok(vec![library.current_profile()]) } else { library.registry()?.profiles() }
                }).await?;
                Ok(json!({"profiles":profiles.iter().filter(|p| !p.is_bot && (peer.member.is_none() || p.name == self.profile_name)).map(|p| json!({"name":p.name,"path":p.path,"is_default":p.is_default,"model":p.model,"skill_count":p.skill_count})).collect::<Vec<_>>(),"bot_mode_protocol":true}))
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
            "profiles.get_asset" => {
                let asset = profile_asset(params)?;
                let (requested, hosted) = self.profile_asset_scope(params)?;
                blocking(move || {
                    let home = profile_asset_home(&library, hosted, &requested)?;
                    for (ext, mime) in PROFILE_ASSET_EXTS {
                        let target = home.join("assets").join(format!("{asset}.{ext}"));
                        if target.is_file() {
                            let blob = fs::read(&target)?;
                            let data = format!("data:{mime};base64,{}", base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &blob));
                            return Ok(json!({"found":true,"mime":mime,"size":blob.len(),"data":data}));
                        }
                    }
                    Ok(json!({"found":false}))
                }).await
            }
            "profiles.set_asset" => {
                let asset = profile_asset(params)?;
                let (requested, hosted) = self.profile_asset_scope(params)?;
                let stored = if profile_asset_clear(params) { None } else { Some(profile_asset_blob(params)?) };
                blocking(move || {
                    let home = profile_asset_home(&library, hosted, &requested)?;
                    let dir = home.join("assets");
                    let Some((blob, ext)) = stored else {
                        let removed = unlink_profile_assets(&dir, &asset)?;
                        return Ok(json!({"ok":true,"asset":asset,"size":0,"removed":removed}));
                    };
                    fs::create_dir_all(&dir)?;
                    unlink_profile_assets(&dir, &asset)?;
                    let tmp = dir.join(format!("{asset}.{ext}.tmp"));
                    fs::write(&tmp, &blob)?;
                    fs::rename(&tmp, dir.join(format!("{asset}.{ext}")))?;
                    Ok(json!({"ok":true,"asset":asset,"size":blob.len()}))
                }).await
            }
            // Editor save (upstream tui_gateway/methods_profiles.py `profiles.configure`):
            // `name` plus any subset of sections; sections are independent, `applied`
            // reports each one, and `ok` is their conjunction (true when none carried).
            "profiles.configure" => {
                let (requested, hosted) = self.profile_asset_scope(params)?;
                let soul = params.get("soul").and_then(Value::as_str).map(str::to_owned);
                let pin_model = params.get("model").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
                    .filter(|_| params.get("provider").and_then(Value::as_str).is_some_and(|text| !text.trim().is_empty()))
                    .map(str::to_owned);
                let cleaned = |key: &str| params.get(key).and_then(Value::as_array)
                    .map(|values| values.iter().filter_map(Value::as_str).map(str::trim).filter(|text| !text.is_empty())
                        .map(str::to_owned).collect::<std::collections::BTreeSet<_>>());
                let (has_ui_meta, has_description) = (params.get("ui_meta").and_then(Value::as_object).is_some(),
                    params.get("description").and_then(Value::as_str).is_some());
                let (disabled_skills, enabled_toolsets, enabled_mcp_servers) =
                    (cleaned("disabled_skills"), cleaned("enabled_toolsets"), cleaned("enabled_mcp_servers"));
                blocking(move || {
                    let home = profile_asset_home(&library, hosted, &requested)?;
                    let mut applied = serde_json::Map::new();
                    // No local ui_meta or description store serves a reader, so those
                    // sections report not applied instead of landing in an unread file.
                    if has_ui_meta { applied.insert("ui_meta".to_owned(), json!(false)); }
                    if let Some(text) = &soul {
                        let saved = if hosted {
                            library.set_profile_soul("default", text, None)
                        } else {
                            library.registry().and_then(|registry| registry.set_profile_soul(&requested, text, None))
                        };
                        applied.insert("soul".to_owned(), json!(saved.is_ok()));
                    }
                    if has_description { applied.insert("description".to_owned(), json!(false)); }
                    if let Some(model) = &pin_model {
                        // No provider-name pin or expensive-model guard exists locally, so a
                        // pin writes the model alone and never asks for confirmation.
                        applied.insert("model".to_owned(), json!(pin_profile_model(&home, model).is_ok()));
                    }
                    if let Some(wanted) = &disabled_skills {
                        let landed = (|| -> Result<bool> {
                            for id in skill_catalog::status(&home)?.installed {
                                skill_catalog::enable(&home, &id, !wanted.contains(&id))?;
                            }
                            let now = skill_catalog::status(&home)?;
                            Ok(now.disabled.iter().filter(|id| now.installed.contains(*id)).collect::<std::collections::BTreeSet<_>>()
                                == wanted.iter().filter(|id| now.installed.contains(*id)).collect::<std::collections::BTreeSet<_>>())
                        })();
                        applied.insert("skills".to_owned(), json!(landed.unwrap_or(false)));
                    }
                    if let Some(wanted) = &enabled_toolsets {
                        let saved = (|| -> Result<()> {
                            let mut keys = std::collections::BTreeSet::new();
                            for name in wanted {
                                keys.insert(tool_setting_key(name)
                                    .ok_or_else(|| anyhow::anyhow!("Unknown toolset: {name}"))?);
                            }
                            let mut changes = serde_json::Map::new();
                            for key in ["file_tools", "terminal_tools", "skill_tools", "memory_tool", "clock_tools"] {
                                changes.insert(key.to_owned(), json!(keys.contains(key)));
                            }
                            ProfileSettings::update(&home, &changes)?;
                            Ok(())
                        })();
                        applied.insert("toolsets".to_owned(), json!(saved.is_ok()));
                    }
                    if let Some(wanted) = &enabled_mcp_servers {
                        let saved = (|| -> Result<()> {
                            // The local granularity is the profile-wide mcp_tools flag, as in
                            // tools.configure; a server this profile does not have applies nothing.
                            let mut known: std::collections::BTreeSet<String> = plugin_records(&home)?.iter()
                                .flat_map(|(plugin, _)| plugin.servers.iter().filter(|kind| *kind != "python").cloned()).collect();
                            if hermes_engine::connector::summary(&home)?.url != "" { known.insert("mcp".to_owned()); }
                            ensure!(wanted.iter().all(|name| known.contains(name)), "Unknown MCP server");
                            let mut changes = serde_json::Map::new();
                            changes.insert("mcp_tools".to_owned(), json!(!wanted.is_empty()));
                            ProfileSettings::update(&home, &changes)?;
                            Ok(())
                        })();
                        applied.insert("mcp_servers".to_owned(), json!(saved.is_ok()));
                    }
                    let ok = applied.values().all(|value| value.as_bool().unwrap_or(false));
                    Ok(json!({"ok":ok,"applied":applied}))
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
            "projects.archive" => {
                let id = required_string(params, "id")?.to_owned();
                let restore = params["restore"].as_bool().unwrap_or(false);
                let known = blocking({ let library = library.clone(); move || library.projects() }).await?.iter().any(|p| p.id == id);
                if !known {
                    return Err(RpcError::new(4004, "not_found", "Project not found"));
                }
                let (mut projects, mut active) = blocking(move || {
                    let listed = library.set_project_archived(&id, !restore)?;
                    Ok((listed, library.selected_project()?))
                }).await?;
                if let Some(actor) = peer.member {
                    projects.retain(|project| self.member_views_project(&actor, &project.id));
                    active = active.filter(|project| projects.iter().any(|shown| shown.id == project.id));
                }
                Ok(json!({"projects":projects.iter().map(project).collect::<Vec<_>>(),"active_id":active.map(|p| p.id)}))
            }
            "projects.delete" => {
                let id = required_string(params, "id")?.to_owned();
                let known = blocking({ let library = library.clone(); move || library.projects() }).await?.iter().any(|p| p.id == id);
                if !known {
                    return Err(RpcError::new(4004, "not_found", "Project not found"));
                }
                let _order = self.catalog_edits.lock().await;
                let (mut projects, mut active) = blocking(move || {
                    let remaining = library.delete_project(&id, |dir| {
                        let saved = Settings::read(dir.context("Restore the unavailable chats before deleting this project")?)?;
                        let inherits_workspace = saved.source != "scheduled" && !saved.cwd_explicit
                            && (saved.cwd.is_some() || saved.shell_policy.is_some());
                        ensure!(
                            !inherits_workspace && saved.memory_binding.is_none() && saved.governed_memory.is_none(),
                            "Move chats that still use this project's workspace or memory before deleting it"
                        );
                        Ok(())
                    })?;
                    Ok((remaining, library.selected_project()?))
                }).await?;
                if let Some(actor) = peer.member {
                    projects.retain(|project| self.member_views_project(&actor, &project.id));
                    active = active.filter(|project| projects.iter().any(|shown| shown.id == project.id));
                }
                Ok(json!({"projects":projects.iter().map(project).collect::<Vec<_>>(),"active_id":active.map(|p| p.id)}))
            }
            "projects.project_sessions" => {
                let project_id = optional_string(params, "project_id")?.or(optional_string(params, "id")?)
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| RpcError::invalid("project_id required"))?.to_owned();
                let found = blocking({ let library = library.clone(); let project_id = project_id.clone(); move || Ok(library.projects()?.into_iter().find(|p| p.id == project_id)) }).await?;
                let Some(found) = found else { return Ok(json!({"project":null})); };
                let mut sessions = blocking(move || library.sessions(Some(&project_id))).await?;
                if let Some(actor) = peer.member {
                    sessions.retain(|session| self.member_views_session(&actor, session));
                }
                if let Some(limit) = params["session_limit"].as_u64().and_then(|n| usize::try_from(n).ok()) {
                    sessions.truncate(limit);
                }
                let rows: Vec<Value> = sessions.iter().map(|s| json!({"id":s.id,"title":s.title,"project_id":s.project_id,
                    "started_at":epoch(&s.created_at),"last_active":epoch(s.recency()),"archived":s.archived,"pinned":s.pinned})).collect();
                let session_count = sessions.len();
                let last_active = sessions.iter().map(|s| epoch(s.recency())).fold(0.0f64, f64::max);
                let session_ids: Vec<String> = sessions.iter().map(|s| s.id.clone()).collect();
                Ok(json!({"project":{
                    "id":found.id,"label":found.name,"path":found.path,"color":null,"icon":null,
                    "isAuto":false,"isNoProject":false,"sessionCount":session_count,"lastActive":last_active,
                    "totalTokens":0,"totalCostUsd":0.0,
                    "repos":[{"id":found.id,"label":found.name,"path":found.path,"sessionCount":session_count,
                        "groups":[{"id":found.id,"label":found.name,"path":found.path,"isMain":true,"isKanban":false,"isGit":false,
                            "sessions":rows,"sessionCount":session_count}]}],
                    "previewSessions":[],"sessionIds":session_ids,"hasMore":null,"nextCursor":null
                }}))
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
            // Upstream tools.configure (tui_gateway/methods_tools.py): persist a
            // toolset / MCP enable-disable change; a live session_id is rebuilt.
            "tools.configure" => {
                let action = optional_string(params, "action")?.unwrap_or_default()
                    .trim().to_lowercase();
                if action != "enable" && action != "disable" {
                    return Err(RpcError::invalid(format!("unknown tools action: {action}")));
                }
                let enable = action == "enable";
                let names: Vec<String> = match params.get("names") {
                    Some(Value::Array(values)) => values.iter()
                        .map(|value| value.as_str()
                            .ok_or_else(|| RpcError::invalid("names must be strings"))
                            .map(|name| name.trim()))
                        .collect::<std::result::Result<Vec<_>, RpcError>>()?
                        .into_iter().filter(|name| !name.is_empty()).map(str::to_owned).collect(),
                    _ => return Err(RpcError::invalid("names must be an array")),
                };
                if names.is_empty() {
                    return Err(RpcError::invalid("names required"));
                }
                // profile is accepted for contract shape; this gateway serves one profile.
                let _ = optional_string(params, "profile")?;
                let session_id = optional_string(params, "session_id")?.map(str::to_owned);
                let live = match &session_id {
                    Some(id) => Some(self.sessions.lock().await.get(id).cloned()
                        .ok_or_else(|| RpcError::new(4004, "not_found", "Session not found"))?),
                    None => None,
                };
                // MCP targets are `server:tool`; the local granularity is the
                // profile-wide mcp_tools flag, with missing servers reported.
                let known_servers: std::collections::BTreeSet<String> =
                    if names.iter().any(|name| name.contains(':')) {
                        let root = library.root().to_owned();
                        let records = blocking(move || plugin_records(&root)).await?;
                        let mut servers: std::collections::BTreeSet<String> = records.iter()
                            .flat_map(|(plugin, _)| plugin.servers.iter().filter(|kind| *kind != "python"))
                            .cloned().collect();
                        let root = library.root().to_owned();
                        if blocking(move || hermes_engine::connector::summary(&root)).await?.url != "" {
                            servers.insert("mcp".to_owned());
                        }
                        servers
                    } else { std::collections::BTreeSet::new() };
                let mut changes = serde_json::Map::new();
                let mut changed: Vec<String> = Vec::new();
                let mut missing_servers: Vec<String> = Vec::new();
                for name in &names {
                    if let Some(server) = name.split(':').next().filter(|_| name.contains(':')) {
                        if known_servers.contains(server) {
                            changes.insert("mcp_tools".to_owned(), json!(enable));
                            changed.push(name.clone());
                        } else if !missing_servers.iter().any(|missing| missing == server) {
                            missing_servers.push(server.to_owned());
                        }
                        continue;
                    }
                    let Some(key) = tool_setting_key(name) else {
                        return Err(RpcError::invalid(format!("Unknown toolset: {name}")));
                    };
                    changes.insert(key.to_owned(), json!(enable));
                    changed.push(name.clone());
                }
                let root = library.root().to_owned();
                let updated = tokio::task::spawn_blocking(move || ProfileSettings::update(&root, &changes))
                    .await.map_err(|_| RpcError::internal("Tools update failed"))?
                    .map_err(|error| RpcError::invalid(error.to_string()))?;
                missing_servers.sort();
                let enabled_toolsets: Vec<Value> = toolsets(&updated).into_iter()
                    .filter(|toolset| toolset["enabled"].as_bool().unwrap_or(false))
                    .map(|toolset| toolset["name"].clone()).collect();
                let (reset, info) = match &live {
                    Some(session) => {
                        // A reset only holds once the saved prompt snapshot is
                        // cleared at an idle boundary; otherwise the engine
                        // would reuse the stale tool list on the next turn.
                        let view = lock(&session.view);
                        require_idle_context(&view)?;
                        drop(view);
                        session.writer.clear_prompt_snapshots().map_err(RpcError::internal)?;
                        (true, self.snapshot(session, peer, true)["info"].clone())
                    }
                    None => (false, Value::Null),
                };
                Ok(json!({"changed":changed,"enabled_toolsets":enabled_toolsets,"info":info,
                    "missing_servers":missing_servers,"reset":reset,"unknown":[]}))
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
            "verification.status" => self.verification_status(params, peer).await,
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
            "cron.submit" => self.native_cron_submit(params).await,
            "cron.status" => self.native_cron_status(params).await,
            "cron.cancel" => self.native_cron_cancel(params).await,
            "cron.recover" => self.native_cron_recover(params).await,
            "rollback.list" | "rollback.diff" | "rollback.restore" | "rollback.session_diff" => {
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
            "complete.slash" => self.complete_slash(params, peer).await,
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
            "reload.env" => {
                if params.as_object().is_none_or(|object| object.keys().any(|key| !matches!(key.as_str(), "session_id" | "profile"))) {
                    return Err(RpcError::invalid("reload.env accepts only session_id and profile"));
                }
                // dispatch already checked the profile label. A session must also belong here.
                if let Some(id) = optional_string(params, "session_id")?
                    && !library.session(id).is_ok_and(|session| {
                        peer.member.as_ref().is_none_or(|actor| self.member_views_session(actor, &session))
                    })
                {
                    return Err(RpcError::new(4004, "not_found", "Session not found"));
                }
                let mut previous = self.dotenv_fingerprints.lock().await;
                let current = blocking(move || Ok(dotenv_fingerprints(library.root()))).await?;
                let updated = current.iter().filter(|(key, value)| {
                    previous.get(*key).is_none_or(|old| old.as_ref() != value.as_ref())
                }).count();
                *previous = current;
                Ok(json!({"updated":updated}))
            }
            "reload.mcp" => Ok(json!({"status":"reloaded","message":"MCP servers are connected for each turn"})),
            "spawn_tree.save" => {
                // Contract SpawnTreeSaveParams: a nonempty subagents list plus
                // optional session metadata, persisted exactly as upstream writes it.
                let _profile = optional_string(params, "profile")?;
                let session_id = optional_string(params, "session_id")?
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned();
                let subagents = match params.get("subagents") {
                    Some(value @ Value::Array(items)) if !items.is_empty() => value.clone(),
                    _ => return Err(RpcError::invalid("subagents list required")),
                };
                let started_at = spawn_tree_number(params, "started_at")?.filter(|value| *value != 0.0);
                let finished_at = spawn_tree_number(params, "finished_at")?
                    .filter(|value| *value != 0.0)
                    .unwrap_or_else(|| chrono::Utc::now().timestamp_millis() as f64 / 1000.0);
                let label = optional_string(params, "label")?.unwrap_or_default().to_owned();
                let root = library.root().join("spawn-trees");
                blocking(move || {
                    save_spawn_tree(&root, &session_id, subagents, started_at, finished_at, &label)
                })
                .await
            }
            "spawn_tree.list" => {
                let _profile = optional_string(params, "profile")?;
                let session_id = optional_string(params, "session_id")?
                    .map(str::trim)
                    .unwrap_or_default()
                    .to_owned();
                let cross_session = params["cross_session"].as_bool().unwrap_or(false);
                let limit = spawn_tree_limit(params)?;
                let root = library.root().join("spawn-trees");
                let listed = blocking(move || Ok(list_spawn_trees(&root, &session_id, cross_session, limit))).await?;
                // Members only ever see snapshots of sessions they may view:
                // a cross-session list must not leak other chats' subagent
                // goals through their saved trees.
                if let Some(actor) = &peer.member
                    && let Some(entries) = listed["entries"].as_array()
                {
                    let visible: Vec<Value> = entries
                        .iter()
                        .filter(|entry| {
                            entry["session_id"].as_str().is_some_and(|sid| {
                                self.library
                                    .session(sid)
                                    .is_ok_and(|summary| self.member_views_session(actor, &summary))
                            })
                        })
                        .cloned()
                        .collect();
                    return Ok(json!({"entries": visible}));
                }
                Ok(listed)
            }
            "spawn_tree.load" => {
                let _profile = optional_string(params, "profile")?;
                let path = optional_string(params, "path")?
                    .map(str::trim)
                    .filter(|path| !path.is_empty())
                    .ok_or_else(|| RpcError::invalid("path required"))?
                    .to_owned();
                let root = library.root().join("spawn-trees");
                let payload = tokio::task::spawn_blocking(move || load_spawn_tree(&root, &path))
                    .await
                    .map_err(|_| RpcError::internal("spawn_tree.load failed"))??;
                if let Some(actor) = &peer.member {
                    let viewable = payload["session_id"].as_str().is_some_and(|sid| {
                        self.library
                            .session(sid)
                            .is_ok_and(|summary| self.member_views_session(actor, &summary))
                    });
                    if !viewable {
                        return Err(teams::denied());
                    }
                }
                Ok(payload)
            }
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
                blocking(move || insights_counts(&library, days)
                    .map(|(sessions, messages)| json!({"days":days,"sessions":sessions,"messages":messages}))).await
            }
            "usage.bars" => {
                // Contract ProfileParams: this gateway serves its own profile
                // library, as insights.get does. `days` mirrors insights.get.
                let _profile = optional_string(params, "profile")?;
                let days = params["days"].as_u64().unwrap_or(30).clamp(1, 3650);
                match blocking(move || insights_counts(&library, days)).await {
                    Ok((sessions, messages)) => Ok(usage_bars_model(sessions, messages)),
                    // Fail-open to unavailable, like upstream _billing_view.
                    Err(_) => Ok(json!({"ok":true,"available":false})),
                }
            }
            "i18n.languages" => Ok(json!({"languages":LANGUAGES.iter().map(|(id, name)| json!({"id":id,"endonym":name,"rtl":false,"source":"bundled","surfaces":["desktop"]})).collect::<Vec<_>>()})),
            "system.battery" => Ok(blocking(|| Ok(battery())).await?.unwrap_or_else(|| json!({"available":false}))),
            // Bot-relay doors: see the bot_relay helpers above for the subset
            // contract. None is PRIVATE-listed, so a canonical non-local peer
            // (the Desktop socket upstream serves) may call them all.
            "bot_relay.roster.sync" => {
                let agents = match params.get("agents") {
                    Some(Value::Array(rows)) => rows.clone(),
                    _ => Vec::new(),
                };
                let root = bot_relay_root(library.root());
                let count = blocking(move || bot_sync_roster(&root, &agents)).await?;
                Ok(json!({"count":count}))
            }
            "bot_relay.outbox.drain" => {
                let root = bot_relay_root(library.root());
                let envelopes = blocking(move || bot_drain_outbox(&root)).await?;
                Ok(json!({"envelopes":envelopes}))
            }
            "bot_relay.reply" => {
                let id = optional_string(params, "id")?.map(str::trim).filter(|value| !value.is_empty())
                    .ok_or_else(|| RpcError::new(4093, "invalid_params", "id required"))?.to_owned();
                if !bot_reply_id_valid(&id) {
                    return Err(RpcError::new(4094, "invalid_params", format!("invalid envelope id: {id:?}")));
                }
                let reply = optional_string(params, "reply")?.unwrap_or("").to_owned();
                let error = optional_string(params, "error")?.unwrap_or("").to_owned();
                let reason = optional_string(params, "reason")?.unwrap_or("").to_owned();
                let root = bot_relay_root(library.root());
                blocking(move || bot_relay_dirs(&root).and_then(|base| bot_write_reply(&base, &id, &reply, &error, &reason))).await?;
                Ok(json!({"ok":true}))
            }
            "bot_relay.deliver" => {
                let id = optional_string(params, "id")?.unwrap_or("").to_owned();
                if !bot_delivery_id_valid(&id) {
                    return Err(RpcError::new(4090, "invalid_params", "delivery id must be 32 to 64 lowercase hex characters"));
                }
                let profile = optional_string(params, "profile")?.unwrap_or("").to_owned();
                if !bot_handle_valid(&profile) {
                    return Err(RpcError::new(4090, "invalid_params", "invalid profile"));
                }
                let message = params["message"].as_str()
                    .ok_or_else(|| RpcError::new(4090, "invalid_params", "message must be a string"))?.to_owned();
                let from_profile = optional_string(params, "from_profile")?.map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned);
                let profiles = blocking(move || bot_profiles(&library)).await?;
                let Some((target_name, target_home, _)) = bot_resolve_profile(&profiles, &profile)
                    .map(|resolved| (resolved.0.clone(), resolved.1.clone(), resolved.2)) else {
                    return Err(RpcError::new(4092, "unknown_profile", format!("no profile '{profile}' on this gateway")));
                };
                let names: Vec<String> = profiles.iter().map(|resolved| resolved.0.clone()).collect();
                let target_handle = bot_profile_handle(&target_name, &names);
                // Sender attribution for the receipt author: a valid from_profile,
                // with "hermes" reading as that connection's default (unless a real
                // local "hermes" profile holds the handle, as upstream).
                let sender = from_profile.as_deref().filter(|value| bot_handle_valid(value)).map(|value| {
                    if value.eq_ignore_ascii_case("hermes") && !profiles.iter().any(|resolved| resolved.0 == "hermes") {
                        "default".to_owned()
                    } else {
                        value.to_owned()
                    }
                });
                let params = params.clone();
                let write_id = id.clone();
                let write_message = message.clone();
                let profile_home = target_home.to_string_lossy().into_owned();
                let receipt_home = target_home.clone();
                blocking(move || bot_write_delivery(&target_home, &target_name, &target_handle,
                    sender.as_deref(), &write_id, &write_message, &params)).await?;
                // Idempotent redelivery: a retry of an existing delivery
                // answers with its current receipt, never a fresh queued one.
                if let Ok(text) = std::fs::read_to_string(
                    receipt_home.join("runtime").join("bot_live_delivery").join(format!("{id}.json")),
                ) && let Ok(receipt) = serde_json::from_str::<Value>(&text)
                    && receipt["status"].as_str() != Some("queued")
                {
                    return Ok(bot_delivery_result(&receipt, &receipt_home, &id));
                }
                // Contract BotRelayDeliverResult.session_id is a required string;
                // "" is upstream's discovered no-Bot-Chat-yet spelling here (no
                // admission exists in Mercury, and none is claimed).
                Ok(json!({"status":"queued","delivery_id":id,"profile_home":profile_home,
                    "session_id":"","admission_id":Value::Null,"message":message}))
            }
            "bot_relay.cancel" => {
                // Own-only (upstream `session_bot_cancel.py`): the caller proves
                // `bot:<sender>` via author_id/from_profile and it must match the
                // receipt author. Queued cancels and withdraws the envelope,
                // claimed notes cancel_pending, terminal answers finished.
                let id = bot_requested_delivery_id(params)?;
                let root = bot_relay_root(library.root());
                let profiles = blocking(move || bot_profiles(&library)).await?;
                let scope = bot_relay_scope(params, &profiles)?;
                let expected = bot_expected_author(params, &profiles)?;
                let write_id = id.clone();
                let outcome = blocking(move || Ok(hermes_engine::bot_relay::cancel_delivery(
                    &root, &write_id, expected.as_deref(), scope.as_deref()))).await?;
                match outcome {
                    Ok(outcome) => {
                        let status = match outcome.verdict {
                            hermes_engine::bot_relay::CancelVerdict::Cancelled => "cancelled",
                            hermes_engine::bot_relay::CancelVerdict::Stopping => "stopping",
                            hermes_engine::bot_relay::CancelVerdict::Finished => "finished",
                        };
                        Ok(json!({"delivery_id":id,"status":status,"receipt_status":outcome.receipt_status}))
                    }
                    Err(hermes_engine::bot_relay::CancelFailure::NotFound) => {
                        Err(RpcError::new(4094, "not_found", format!("no delivery '{id}' on this gateway")))
                    }
                    Err(hermes_engine::bot_relay::CancelFailure::NotOwned) => {
                        Err(RpcError::new(4091, "permission_denied", format!("delivery {id} is not yours to cancel")))
                    }
                    Err(hermes_engine::bot_relay::CancelFailure::Write(error)) => {
                        Err(RpcError::internal(anyhow::anyhow!(error)))
                    }
                }
            }
            "bot_relay.settle" => {
                // Finalize a still-queued delivery as never sent (upstream
                // `session_bot.py:settle` subset): receipt failed with the
                // reason (default runtime_coordination_required), envelope
                // withdrawn, answered in the deliver receipt shape. Any other
                // receipt state answers unchanged; unknown ids refuse.
                let id = bot_requested_delivery_id(params)?;
                let reason = optional_string(params, "reason")?.map(str::trim).filter(|value| !value.is_empty()).map(str::to_owned);
                let root = bot_relay_root(library.root());
                let profiles = blocking(move || bot_profiles(&library)).await?;
                let scope = bot_relay_scope(params, &profiles)?;
                let write_id = id.clone();
                let settled = blocking(move || Ok(hermes_engine::bot_relay::settle_delivery(
                    &root, &write_id, reason.as_deref(), scope.as_deref()))).await?;
                match settled {
                    Some(Ok(outcome)) => Ok(bot_delivery_result(&outcome.receipt, &outcome.home, &id)),
                    Some(Err(error)) => Err(RpcError::internal(anyhow::anyhow!(error))),
                    None => Err(RpcError::new(4094, "not_found", format!("no delivery '{id}' on this gateway"))),
                }
            }
            "bot_delivery.list" => {
                let requested = optional_string(params, "profile")?.map(str::trim).filter(|value| !value.is_empty())
                    .unwrap_or("default").to_owned();
                let profiles = blocking(move || bot_profiles(&library)).await?;
                let Some(sender) = bot_resolve_profile(&profiles, &requested).map(|resolved| resolved.0.clone()) else {
                    return Err(RpcError::new(4092, "unknown_profile", format!("no profile '{requested}' on this gateway")));
                };
                let snapshot = profiles.clone();
                let listed_sender = sender.clone();
                let deliveries = blocking(move || Ok(bot_list_sender_deliveries(&snapshot, &listed_sender))).await?;
                Ok(json!({"sender":sender,"deliveries":deliveries}))
            }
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

    /// Upstream `cron.submit` admits one firing of a named job under a caller-chosen
    /// `request_id` (idempotent per identity, like `cron.trigger`). Without a
    /// `request_id`, draft fields create a job, validated exactly like a
    /// `cron.manage` create and returned in its row shape.
    async fn native_cron_submit(self: &Arc<Self>, params: &Value) -> RpcResult {
        if let Some(request_id) = optional_string(params, "request_id")? {
            let job_id = optional_string(params, "job_id")?.filter(|value| !value.is_empty())
                .ok_or_else(|| RpcError::invalid("job_id is required"))?.to_owned();
            // The store caps trigger identities at 200 bytes; refuse here
            // as invalid_params instead of passing the caller's identity
            // through to fail as an internal error.
            if request_id.is_empty() || request_id.len() > 200 {
                return Err(RpcError::invalid("request_id must be between 1 and 200 bytes"));
            }
            if let Some(extra) = params.get("extra_prompt")
                && !extra.is_null() && extra.as_str().is_none()
            {
                return Err(RpcError::invalid("extra_prompt must be a string"));
            }
            let extra_prompt = params["extra_prompt"].as_str().map(str::to_owned);
            let request_id = request_id.to_owned();
            let claim = {
                let _admissions = lock(&self.admissions);
                self.require_admission()?;
                self.scheduler.claim_gateway_now_with_extra(&job_id, &request_id, chrono::Utc::now(), extra_prompt.as_deref()).map_err(cron_rpc_error)?
            };
            self.scheduler_notify.notify_one();
            let run = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    let run = self.scheduler.runs(&job_id)?.into_iter()
                        .find(|run| run.id == claim.run.id).context("Run no longer exists")?;
                    if run.gateway_session.is_some() || !run.status.live() {
                        return Ok::<_, anyhow::Error>(run);
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }).await.map_err(|_| RpcError::internal("Scheduler has not bound this run yet; retry with the same request_id"))?
                .map_err(cron_rpc_error)?;
            return Ok(json!({"session_id":run.gateway_session,"admission_id":run.id,"run_id":run.id,
                "job_id":job_id,"request_id":request_id,"status":cron_run_status(&run),"job":cron_job_row(&claim.job)}));
        }
        if params.get("prompt").is_none() && params.get("schedule").is_none() && params.get("name").is_none() {
            return Err(RpcError::invalid("job_id and request_id are required to admit a firing, or prompt/schedule to create a job"));
        }
        let deliver = optional_string(params, "deliver")?.unwrap_or("local").to_owned();
        if let Some(route) = deliver.strip_prefix("channel:")
            && !self.messaging.authorized_route(route).map_err(RpcError::internal)?
        {
            return Err(RpcError::invalid("Choose a route on this profile's messaging gateway"));
        }
        let repeat = match &params["repeat"] {
            Value::Null => None,
            value => Some(value.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("repeat must be a whole number of runs up to 4294967295"))?),
        };
        let grace_minutes = match &params["grace_minutes"] {
            Value::Null => None,
            value => Some(value.as_u64().and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| RpcError::invalid("grace_minutes must be a whole number"))?),
        };
        let flag = |name: &str| -> std::result::Result<Option<bool>, RpcError> {
            match &params[name] {
                Value::Null => Ok(None),
                Value::Bool(value) => Ok(Some(*value)),
                _ => Err(RpcError::invalid(format!("{name} must be a boolean"))),
            }
        };
        let draft = cron::Draft {
            deliver,
            name: optional_string(params, "name")?.unwrap_or_default().to_owned(),
            prompt: optional_string(params, "prompt")?.unwrap_or_default().to_owned(),
            schedule: optional_string(params, "schedule")?.unwrap_or("0 9 * * *").to_owned(),
            timezone: optional_string(params, "timezone")?.unwrap_or("UTC").to_owned(),
            workdir: optional_string(params, "workdir")?.map(PathBuf::from),
            model: optional_string(params, "model")?.map(str::to_owned),
            provider: optional_string(params, "provider")?.map(str::to_owned),
            repeat,
            grace_minutes,
            catch_up: flag("catch_up")?,
            paused: flag("paused")?.unwrap_or(false),
            script: optional_string(params, "script")?.unwrap_or_default().to_owned(),
            no_agent: flag("no_agent")?.unwrap_or(false),
            monitor: optional_string(params, "monitor")?.unwrap_or_default().to_owned(),
        };
        let store = self.scheduler.clone();
        let job = blocking(move || store.create(draft, chrono::Utc::now())).await?;
        self.scheduler_notify.notify_one();
        Ok(json!({"job_id":job.id,"id":job.id,"job":cron_job_row(&job)}))
    }

    /// Upstream `cron.status` observes one admission (`session_id` + `admission_id`,
    /// here the run id); a bare `job_id` observes the job and its recent runs.
    async fn native_cron_status(self: &Arc<Self>, params: &Value) -> RpcResult {
        let admission_id = optional_string(params, "admission_id")?;
        let session_id = optional_string(params, "session_id")?;
        if admission_id.is_some() || session_id.is_some() {
            let admission_id = admission_id.ok_or_else(|| RpcError::invalid("admission_id is required"))?.to_owned();
            let session_id = session_id.ok_or_else(|| RpcError::invalid("session_id is required"))?.to_owned();
            let store = self.scheduler.clone();
            let found = tokio::task::spawn_blocking(move || cron_admission(&store, &admission_id))
                .await.map_err(|_| RpcError::internal("Cron status failed"))?.map_err(cron_rpc_error)?;
            let Some((run, job)) = found else {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            };
            if run.gateway_session.as_deref() != Some(session_id.as_str()) {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            }
            return Ok(cron_status_shape(&run, job.as_ref()));
        }
        let wanted = optional_string(params, "job_id")?
            .ok_or_else(|| RpcError::invalid("job_id, or session_id and admission_id, are required"))?.to_owned();
        let store = self.scheduler.clone();
        let found = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(cron::Job, Vec<cron::Run>)>> {
            match cron_find_job(&store, &wanted) {
                Ok(job) => {
                    let runs = store.runs(&job.id)?;
                    Ok(Some((job, runs)))
                }
                Err(error) if error.to_string().starts_with("No such job") => Ok(None),
                Err(error) => Err(error),
            }
        }).await.map_err(|_| RpcError::internal("Cron status failed"))?.map_err(cron_rpc_error)?;
        let Some((job, runs)) = found else {
            return Err(RpcError::new(4004, "not_found", "Scheduled job not found"));
        };
        let latest = runs.first();
        Ok(json!({
            "status":latest.map_or("missing", |run| cron_admission_status(&run.status)),
            "result":latest.map_or(Value::Null, cron_upstream_result),
            "job_flags":{}, "progress_at":null,
            "job":cron_job_row(&job), "job_id":job.id, "id":job.id,
            "runs":runs.iter().take(20).map(cron_run_row).collect::<Vec<_>>(),
            "count":runs.len(),
        }))
    }

    /// Upstream `cron.cancel` cancels one queued admission or latches cancellation
    /// on a started one; Mercury's store flag drives both in the scheduler loop.
    /// `run_id`/`admission_id` alone, or a `job_id` cancelling its live runs, are
    /// accepted as the same operation. Terminal runs are unchanged.
    async fn native_cron_cancel(self: &Arc<Self>, params: &Value) -> RpcResult {
        let admission_id = optional_string(params, "admission_id")?;
        let session_id = optional_string(params, "session_id")?;
        if session_id.is_some() {
            let admission_id = admission_id.ok_or_else(|| RpcError::invalid("admission_id is required"))?.to_owned();
            let session_id = session_id.unwrap().to_owned();
            let store = self.scheduler.clone();
            let found = tokio::task::spawn_blocking(move || cron_admission(&store, &admission_id))
                .await.map_err(|_| RpcError::internal("Cron cancel failed"))?.map_err(cron_rpc_error)?;
            let Some((run, _)) = found else {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            };
            if run.gateway_session.as_deref() != Some(session_id.as_str()) {
                return Err(RpcError::new(4403, "permission_denied", "Permission denied"));
            }
            let store = self.scheduler.clone();
            let run_id = run.id.clone();
            blocking(move || store.cancel(&run_id)).await?;
            self.scheduler_notify.notify_one();
            return Ok(json!({"ok":true}));
        }
        if let Some(run_id) = optional_string(params, "run_id")?.or(admission_id) {
            let run_id = run_id.to_owned();
            let store = self.scheduler.clone();
            let updated = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<cron::Run>> {
                let Some(run) = store.all_runs()?.into_iter().find(|run| run.id == run_id) else {
                    return Ok(None);
                };
                store.cancel(&run.id)?;
                Ok(store.all_runs()?.into_iter().find(|run| run.id == run_id))
            }).await.map_err(|_| RpcError::internal("Cron cancel failed"))?.map_err(cron_rpc_error)?;
            let Some(run) = updated else {
                return Err(RpcError::new(4004, "not_found", "Run not found"));
            };
            self.scheduler_notify.notify_one();
            return Ok(json!({"ok":true,"run_id":run.id,"job_id":run.job_id,
                "status":cron_admission_status(&run.status),"run_status":cron_run_status(&run)}));
        }
        let wanted = optional_string(params, "job_id")?
            .ok_or_else(|| RpcError::invalid("job_id, run_id, or session_id and admission_id, are required"))?.to_owned();
        let store = self.scheduler.clone();
        let cancelled = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(String, Vec<String>)>> {
            match cron_find_job(&store, &wanted) {
                Ok(job) => {
                    let live: Vec<String> = store.runs(&job.id)?.into_iter()
                        .filter(|run| run.status.live()).map(|run| run.id).collect();
                    for run_id in &live {
                        store.cancel(run_id)?;
                    }
                    Ok(Some((job.id, live)))
                }
                Err(error) if error.to_string().starts_with("No such job") => Ok(None),
                Err(error) => Err(error),
            }
        }).await.map_err(|_| RpcError::internal("Cron cancel failed"))?.map_err(cron_rpc_error)?;
        let Some((job_id, run_ids)) = cancelled else {
            return Err(RpcError::new(4004, "not_found", "Scheduled job not found"));
        };
        self.scheduler_notify.notify_one();
        Ok(json!({"ok":true,"job_id":job_id,"cancelled":run_ids.len(),"run_ids":run_ids}))
    }

    /// Upstream `cron.recover` re-observes one firing by its request identity after
    /// a restart, answering `status: "missing"` for a firing never admitted. With
    /// no identity it scans for stuck Running runs and settles those whose chat is
    /// missing or deleted, skipping uncertain admissions exactly like the scheduler.
    async fn native_cron_recover(self: &Arc<Self>, params: &Value) -> RpcResult {
        if params.get("job_id").is_some_and(|value| !value.is_null())
            || params.get("request_id").is_some_and(|value| !value.is_null())
        {
            let job_id = optional_string(params, "job_id")?.filter(|value| !value.is_empty())
                .ok_or_else(|| RpcError::invalid("job_id is required"))?.to_owned();
            let request_id = optional_string(params, "request_id")?.filter(|value| !value.is_empty())
                .ok_or_else(|| RpcError::invalid("request_id is required"))?.to_owned();
            if let Some(extra) = params.get("extra_prompt")
                && !extra.is_null() && extra.as_str().is_none()
            {
                return Err(RpcError::invalid("extra_prompt must be a string"));
            }
            let store = self.scheduler.clone();
            let (job_id_for_find, request_for_find) = (job_id.clone(), request_id.clone());
            let found = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(cron::Run, Option<cron::Job>)>> {
                let Some(run) = store.all_runs()?.into_iter()
                    .find(|run| run.job_id == job_id_for_find && run.gateway_request_id.as_deref() == Some(request_for_find.as_str()))
                else {
                    return Ok(None);
                };
                let job = match run.gateway_job.as_ref().map(|job| (**job).clone()) {
                    Some(job) => Some(job),
                    None => store.jobs()?.into_iter().find(|job| job.id == run.job_id),
                };
                Ok(Some((run, job)))
            }).await.map_err(|_| RpcError::internal("Cron recover failed"))?.map_err(cron_rpc_error)?;
            let Some((run, job)) = found else {
                return Ok(json!({"status":"missing","result":null}));
            };
            // Upstream recover refuses a firing re-presented with a
            // different extra_prompt than the one admitted.
            let admitted_extra = run.gateway_extra_prompt.as_deref().filter(|extra| !extra.trim().is_empty());
            let presented_extra = params["extra_prompt"].as_str().filter(|extra| !extra.trim().is_empty());
            if admitted_extra != presented_extra {
                return Err(RpcError::new(4001, "admission_conflict", "extra_prompt differs from the admitted firing"));
            }
            self.scheduler_notify.notify_one();
            return Ok(cron_status_shape(&run, job.as_ref()));
        }
        let shared = self.clone();
        let store = self.scheduler.clone();
        let recovery = blocking(move || scheduler::recover_stuck_runs(&shared, &store)).await?;
        self.scheduler_notify.notify_one();
        Ok(json!({"status":"ok","scanned":recovery.scanned,"recovered":recovery.settled.len(),
            "skipped_uncertain":recovery.skipped_uncertain.len(),
            "skipped_active":recovery.skipped_active.len(),
            "settled_run_ids":recovery.settled,"skipped_run_ids":recovery.skipped_uncertain,
            "skipped_active_run_ids":recovery.skipped_active}))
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
            let jobs: Vec<_> = store.jobs()?.into_iter().filter(|job| disabled || job.enabled).map(|job| cron_job_row(&job)).collect();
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

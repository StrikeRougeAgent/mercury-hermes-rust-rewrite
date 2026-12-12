//! Catalog controls for the private profile client. The native library owns the on-disk journal.
use super::*;

impl Shared {
    pub(super) async fn catalog_edit(
        self: &Arc<Self>,
        method: &str,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let scoped_member = peer.member.is_some()
            && matches!(method, "catalog.session.set" | "catalog.session.move" | "catalog.session.delete");
        let protected_owner = method == "catalog.session.delete"
            && peer.verified_identity.as_ref().is_some_and(|login| self.auth.is_oauth_owner(login.identity()));
        if !(peer.local_native || scoped_member || protected_owner) {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "Catalog changes require the private profile client",
            ));
        }
        let _order = self.catalog_edits.lock().await;
        if method == "catalog.bot.delete" {
            let name = required_string(params, "name")?.to_owned();
            return self.delete_bot(&name).await;
        }
        let library = self.library.clone();
        if method == "catalog.archive_inactive" {
            let days = params["days"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| (1..=36500).contains(n))
                .ok_or_else(|| RpcError::invalid("Invalid inactive session age"))?;
            let current = optional_string(params, "current_session_id")?.map(str::to_owned);
            // The application's cached writer for a detached idle session must not exempt it from archiving.
            self.sessions
                .lock()
                .await
                .retain(|_, s| Arc::strong_count(s) > 1 || !Self::detached_idle(s));
            let archived = tokio::task::spawn_blocking(move || {
                library.archive_inactive_ids(days, current.as_deref())
            })
            .await
            .map_err(RpcError::internal)?
            .map_err(RpcError::internal)?;
            for id in &archived {
                self.fence_python_source(id, python_memory::TerminalReason::Archive).await.map_err(RpcError::internal)?;
            }
            return Ok(json!({"archived":archived}));
        }
        let id = required_string(params, "session_id")?.to_owned();
        let selected = id.clone();
        if method == "catalog.session.move_pin" {
            // A drag in the pinned list: the order lives in the catalog, not on the session.
            let before = optional_string(params, "before_session_id")?.map(str::to_owned);
            tokio::task::spawn_blocking(move || library.move_pinned(&selected, before.as_deref()))
                .await
                .map_err(RpcError::internal)?
                .map_err(|error| RpcError::invalid(format!("{error:#}")))?;
            return Ok(json!({"moved": id}));
        }
        match method {
            "catalog.session.set" => {
                let flag = |key| {
                    params
                        .get(key)
                        .map(|v| {
                            v.as_bool()
                                .ok_or_else(|| RpcError::invalid("Catalog flag must be a boolean"))
                        })
                        .transpose()
                };
                let archived = flag("archived")?;
                let pinned = flag("pinned")?;
                if archived.is_none() && pinned.is_none() {
                    return Err(RpcError::invalid("A changed catalog flag is required"));
                }
                // Recover the terminal fence if an earlier owner stopped between
                // committing the archive and handing it off to memory.
                if peer.member.is_none() && archived == Some(false) && self.library.session(&id).is_ok_and(|s| s.archived) {
                    self.fence_python_source(&id, python_memory::TerminalReason::Archive).await.map_err(RpcError::internal)?;
                }
                let owner = self.clone();
                let member = peer.member;
                let summary = tokio::task::spawn_blocking(move || {
                    let mut actions = Vec::new();
                    if pinned.is_some() { actions.push("pin_session"); }
                    if archived.is_some() { actions.push("archive_session"); }
                    let existing = library.session(&selected).map_err(RpcError::internal)?;
                    owner.member_session_publication(member, &existing, &actions, || {
                        library.set_session_flags(&selected, archived, pinned).map_err(RpcError::internal)
                    })
                }).await.map_err(RpcError::internal)??;
                if archived == Some(true) {
                    self.fence_python_source(&id, python_memory::TerminalReason::Archive).await.map_err(RpcError::internal)?;
                }
                let live = self.sessions.lock().await.get(&id).cloned();
                if let Some(live) = live {
                    *lock(&live.summary) = summary.clone();
                    self.emit(&live, "session.info", self.info(&live));
                }
                Ok(json!({"session":summary}))
            }
            "catalog.session.delete" => {
                let summary = self.library.session(&id).ok();
                let protected = summary.as_ref()
                    .map(|summary| self.plan_protected_deletion(summary, peer))
                    .transpose()?.flatten();
                if !peer.local_native && peer.member.is_none() && protected.is_none() {
                    return Err(teams::denied());
                }
                {
                    let mut sessions = self.sessions.lock().await;
                    if let Some(s) = sessions.get(&id)
                        && (Arc::strong_count(s) != 1 || !Self::detached_idle(s))
                    {
                        return Err(RpcError::new(
                            4001,
                            "session_busy",
                            "Close this conversation before deleting it",
                        ));
                    }
                    sessions.remove(&id);
                }
                if summary.as_ref().is_some_and(|summary| summary.archived) {
                    self.fence_python_source(&id, python_memory::TerminalReason::Archive).await.map_err(RpcError::internal)?;
                }
                let owner = self.clone();
                let member = peer.member;
                tokio::task::spawn_blocking(move || {
                    if let Some(summary) = summary {
                        let receipt = protected.as_ref().map(serde_json::to_value)
                            .transpose().map_err(RpcError::internal)?;
                        owner.publish_deletion(member, &summary, protected.as_ref(), || {
                            library.delete_archived_with_memory(&selected, receipt).map_err(RpcError::internal)
                        })
                    } else {
                        library.delete_archived_if_present(&selected).map_err(RpcError::internal)
                    }
                }).await.map_err(RpcError::internal)??;
                self.fence_python_source(&id, python_memory::TerminalReason::Delete).await.map_err(RpcError::internal)?;
                self.memory.wake.notify_one();
                let memory_synced = self.deliver_memory_deletion(&id).await.unwrap_or(false);
                Ok(json!({"deleted":true,"session_id":id,"memory_synced":memory_synced}))
            }
            "catalog.session.move" => {
                let destination = match params.get("project_id") {
                    Some(Value::String(project)) if !project.is_empty() => Some(project.clone()),
                    Some(Value::Null) => None,
                    Some(_) => return Err(RpcError::invalid("project_id must name a project or be null")),
                    None => return Err(RpcError::invalid("project_id is required")),
                };
                let summary = self.library.session(&id).map_err(RpcError::internal)?;
                if summary.project_id == destination {
                    // Already where it was asked to go: no settings, context or memory change.
                    return Ok(json!({"session":summary,"moved":false,"context_refreshed":false}));
                }
                if summary.bot.is_some() {
                    return Err(RpcError::invalid("Bot chats belong to their roster and cannot move to a project"));
                }
                let workspace = match &destination {
                    Some(project) => Some(
                        self.library.projects().map_err(RpcError::internal)?
                            .into_iter().find(|candidate| &candidate.id == project)
                            .ok_or_else(|| RpcError::new(4004, "not_found", "Project not found"))?
                            .path,
                    ),
                    None => None,
                };
                // A chat's captured memory belongs to the project it lives in, so the destination
                // scope is resolved against the destination before the catalog records the move.
                let mut moved = summary.clone();
                moved.project_id = destination.clone();
                let binding = self.selected_memory_for(&moved).await.binding(&moved).map_err(RpcError::internal)?;
                let owner = self.clone();
                let member = peer.member;
                let from = summary.project_id.clone();
                let (summary, refreshed) = tokio::task::spawn_blocking(move || -> std::result::Result<(SessionSummary, bool), RpcError> {
                    owner.member_create_publication(member, destination.as_deref(), || {
                        // The engine holds this lock for as long as the chat is open, and its
                        // workspace, tools and pinned prompt are bound at that moment: a chat can
                        // only move while it is closed.
                        let (writer, _) = ConversationWriter::open(&summary.directory).map_err(|_| {
                            RpcError::new(4001, "session_busy", "Close this conversation before moving it to another project")
                        })?;
                        let mut saved = Settings::read(&summary.directory).map_err(RpcError::internal)?;
                        moved_settings(&mut saved, workspace, binding, &summary.directory)?;
                        // The pinned prompt still names the old workspace's instruction files, so
                        // clear it under the writer lock before the catalog publishes the destination.
                        // A failed write must abort the move: reporting success with the old snapshot
                        // leaves the source workspace's instructions live in the destination, and a
                        // retry stops at the same-project check without ever repairing it.
                        let refreshed = writer.clear_prompt_snapshots().map_err(RpcError::internal)?;
                        let moved = owner.library.move_session(&id, destination.as_deref()).map_err(RpcError::internal)?;
                        if let Err(error) = saved.save(&summary.directory) {
                            // The destination settings never landed, so the chat goes back where it was.
                            let _ = owner.library.move_session(&id, from.as_deref());
                            return Err(RpcError::internal(error));
                        }
                        Ok((moved, refreshed))
                    })
                }).await.map_err(RpcError::internal)??;
                Ok(json!({"session":summary,"moved":true,"context_refreshed":refreshed}))
            }
            _ => unreachable!(),
        }
    }
}

/// The chat's own settings after a move: the destination workspace, the memory scope of the
/// destination project, and a bumped metadata revision.
///
/// A scheduled chat keeps the working directory its job named. Without a project the chat runs in
/// its own folder, which it creates on the next open, so `cwd` is cleared rather than pointed at a
/// folder that may not exist yet.
fn moved_settings(
    saved: &mut Settings,
    workspace: Option<PathBuf>,
    binding: Option<CaptureBinding>,
    directory: &Path,
) -> std::result::Result<(), RpcError> {
    if saved.memory_binding.is_some() {
        saved.memory_binding = Some(binding.ok_or_else(|| RpcError::new(
            4001, "memory_binding_unavailable", "Project memory is being prepared. Retry moving the conversation.",
        ))?);
    }
    if saved.source != "scheduled" {
        if let Some(policy) = &mut saved.shell_policy {
            policy.cwd = workspace.clone().unwrap_or_else(|| directory.join("workspace"));
        }
        saved.cwd = workspace;
    }
    saved.metadata_revision += 1;
    Ok(())
}

#[cfg(test)]
mod move_settings_tests {
    use super::*;

    fn settings(source: &str, cwd: Option<PathBuf>, memory: bool) -> Settings {
        Settings {
            source: source.into(),
            cwd,
            memory_binding: memory.then(|| CaptureBinding {
                profile_id: "profile".into(),
                principal_id: "principal".into(),
                project_id: Some("project-source".into()),
                rel_id: "rel-source".into(),
                phy_id: "phy".into(),
            }),
            ..Settings::default()
        }
    }

    #[test]
    fn a_project_destination_sets_the_workspace_and_a_missing_one_clears_it() {
        let directory = PathBuf::from("/chat");
        let workspace = PathBuf::from("/project");
        let mut project = settings("rust", Some(PathBuf::from("/old")), false);
        moved_settings(&mut project, Some(workspace.clone()), None, &directory).unwrap();
        assert_eq!(project.cwd, Some(workspace));
        assert_eq!(project.metadata_revision, 1);

        let mut loose = settings("rust", Some(PathBuf::from("/old")), false);
        moved_settings(&mut loose, None, None, &directory).unwrap();
        assert_eq!(loose.cwd, None, "an unprojected chat runs in its own folder");
    }

    #[test]
    fn the_local_shell_policy_follows_the_workspace_it_will_run_in() {
        let directory = PathBuf::from("/chat");
        let mut moved = settings("rust", None, false);
        moved.shell_policy = Some(shell_exec::Policy { cwd: PathBuf::from("/old"), backend: shell_exec::backend(&directory) });
        moved_settings(&mut moved, Some(PathBuf::from("/project")), None, &directory).unwrap();
        assert_eq!(moved.shell_policy.as_ref().unwrap().cwd, PathBuf::from("/project"));

        let mut loose = settings("rust", None, false);
        loose.shell_policy = Some(shell_exec::Policy { cwd: PathBuf::from("/old"), backend: shell_exec::backend(&directory) });
        moved_settings(&mut loose, None, None, &directory).unwrap();
        assert_eq!(loose.shell_policy.as_ref().unwrap().cwd, directory.join("workspace"));
    }

    #[test]
    fn a_scheduled_chat_keeps_the_working_directory_its_job_named() {
        let mut scheduled = settings("scheduled", Some(PathBuf::from("/job")), false);
        moved_settings(&mut scheduled, Some(PathBuf::from("/project")), None, &PathBuf::from("/chat")).unwrap();
        assert_eq!(scheduled.cwd, Some(PathBuf::from("/job")));
        assert_eq!(scheduled.metadata_revision, 1);
    }

    #[test]
    fn a_bound_chat_takes_the_destination_binding_and_an_unbound_one_stays_unbound() {
        let directory = PathBuf::from("/chat");
        let rebind = CaptureBinding {
            profile_id: "profile".into(),
            principal_id: "principal".into(),
            project_id: Some("project-destination".into()),
            rel_id: "rel-destination".into(),
            phy_id: "phy".into(),
        };
        let mut bound = settings("rust", None, true);
        moved_settings(&mut bound, None, Some(rebind.clone()), &directory).unwrap();
        assert_eq!(bound.memory_binding, Some(rebind));

        // A store that cannot name the destination refuses the move instead of keeping the source scope.
        let mut refused = settings("rust", None, true);
        let error = moved_settings(&mut refused, None, None, &directory).unwrap_err();
        assert_eq!(error.code, 4001);
        assert_eq!(refused.memory_binding.as_ref().unwrap().project_id.as_deref(), Some("project-source"));

        let mut unbound = settings("rust", None, false);
        moved_settings(&mut unbound, None, Some(CaptureBinding { profile_id: "p".into(), principal_id: "q".into(), project_id: None, rel_id: "r".into(), phy_id: "y".into() }), &directory).unwrap();
        assert_eq!(unbound.memory_binding, None, "a chat that captured nothing gains no binding");
    }
}

#[cfg(test)]
mod bot_deletion_tests {
    use super::*;

    #[tokio::test]
    async fn private_bot_delete_fences_active_target_and_preserves_other_bots() {
        let home = tempfile::tempdir().unwrap();
        let config = hermes_engine::Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        };
        let gateway = Gateway::start(GatewayConfig::new(home.path(), config)).await.unwrap();
        let ada = gateway.shared.library.create_bot("Ada", "", "", "🤖").unwrap();
        let grace = gateway.shared.library.create_bot("Grace", "", "", "🤖").unwrap();
        let chat = gateway.shared.library.bot_chat(&ada.name).unwrap();
        let live = gateway.shared.session(&chat.id).await.unwrap();
        lock(&live.view).running = true;
        let peer = Peer { id: "bot-delete-test".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };

        let refused = gateway.shared.dispatch("catalog.bot.delete", &json!({"name":ada.name}), &peer).await;
        assert!(refused.is_err());
        assert!(gateway.shared.library.bots().unwrap().iter().any(|bot| bot.name == ada.name));
        assert!(!gateway.shared.library.session(&chat.id).unwrap().archived);

        lock(&live.view).running = false;
        let removed = gateway.shared.dispatch("catalog.bot.delete", &json!({"name":ada.name}), &peer).await.unwrap();
        assert_eq!(removed["deleted"], true);
        assert!(gateway.shared.library.bots().unwrap().iter().all(|bot| bot.name != ada.name));
        assert!(gateway.shared.library.bots().unwrap().iter().any(|bot| bot.name == grace.name));
        let archived = gateway.shared.library.session(&chat.id).unwrap();
        assert!(archived.archived);
        assert!(archived.bot.is_none());
        assert!(gateway.shared.library.bot_profile(&ada.name).unwrap().exists() == false);
        drop(live);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn deleting_a_bot_detaches_its_viewers_without_closing_their_connections() {
        let home = tempfile::tempdir().unwrap();
        let config = hermes_engine::Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
        let gateway = Gateway::start(GatewayConfig::new(home.path(), config)).await.unwrap();
        let bot = gateway.shared.library.create_bot("Ada", "", "", "").unwrap();
        let chat = gateway.shared.library.bot_chat(&bot.name).unwrap();
        let live = gateway.shared.session(&chat.id).await.unwrap();
        let viewer = Peer { id: "viewer".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
        viewer.subscribe(&live, &chat.id);
        let caller = Peer { id: "caller".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
        gateway.shared.dispatch("catalog.bot.delete", &json!({"name":bot.name}), &caller).await.unwrap();
        assert!(!viewer.stop.is_cancelled(), "the viewer's connection still serves its other chats");
        assert!(lock(&live.peers).is_empty(), "the deleted bot's chat has no viewers left");
        drop(live);
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn bot_delete_requires_private_local_client() {
        let home = tempfile::tempdir().unwrap();
        let config = hermes_engine::Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        };
        let gateway = Gateway::start(GatewayConfig::new(home.path(), config)).await.unwrap();
        let bot = gateway.shared.library.create_bot("Ada", "", "", "🤖").unwrap();
        let mut peer = Peer { id: "remote-delete-test".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: false, provider_admin: false, verified_identity: None, member: None, principal: None, allow_unattached: false };
        assert!(gateway.shared.dispatch("catalog.bot.delete", &json!({"name":bot.name}), &peer).await.is_err());
        assert!(gateway.shared.library.bots().unwrap().iter().any(|candidate| candidate.name == bot.name));
        peer.local_native = true;
        gateway.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn legacy_bot_detach_preserves_profile_data_without_plugin_cleanup() {
        let home = tempfile::tempdir().unwrap();
        let config = hermes_engine::Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        };
        let gateway = Gateway::start(GatewayConfig::new(home.path(), config)).await.unwrap();
        let library = &gateway.shared.library;
        let bot = library.create_bot("Legacy Helper", "", "", "").unwrap();
        let chat = library.bot_chat(&bot.name).unwrap();
        let profile = library.bot_profile(&bot.name).unwrap();
        std::fs::remove_file(profile.join(".hermes-bot-owner.json")).unwrap();
        let roster_path = library.root().join("bots.json");
        let mut roster: Value = serde_json::from_slice(&std::fs::read(&roster_path).unwrap()).unwrap();
        roster.as_object_mut().unwrap().remove("profile_owners");
        std::fs::write(roster_path, serde_json::to_vec(&roster).unwrap()).unwrap();
        let data = profile.join("plugin-data");
        std::fs::create_dir(&data).unwrap();
        let locator = data.join("reliquary-storage.json");
        // An invalid locator would fail any attempted plugin purge.
        std::fs::write(&locator, b"legacy data must be retained").unwrap();
        std::fs::write(profile.join("important.txt"), b"ordinary profile data").unwrap();
        let peer = Peer { id: "legacy-delete-test".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };

        let reply = gateway.shared.dispatch("catalog.bot.delete", &json!({"name":bot.name}), &peer).await.unwrap();
        assert_eq!(reply["deleted"], true);
        assert_eq!(reply["retained_profile"], json!(profile));
        assert_eq!(std::fs::read(locator).unwrap(), b"legacy data must be retained");
        assert_eq!(std::fs::read(profile.join("important.txt")).unwrap(), b"ordinary profile data");
        assert!(library.bots().unwrap().is_empty());
        assert!(library.session(&chat.id).unwrap().archived);
        assert!(library.session(&chat.id).unwrap().bot.is_none());
        assert!(!library.profiles().unwrap().into_iter().find(|entry| entry.name == bot.name).unwrap().is_bot);
        gateway.shutdown().await.unwrap();
    }
}

impl Shared {
    async fn delete_bot(self: &Arc<Self>, name: &str) -> RpcResult {
        let bot_fence = self.bot_write_guard(name).await;
        let library = self.library.clone();
        let bots = library.bots().map_err(RpcError::internal)?;
        if !bots.iter().any(|bot| bot.name == name) {
            return Err(RpcError::new(4004, "not_found", "This bot no longer exists"));
        }
        let expected = library.bot_profile(name).map_err(RpcError::internal)?;
        let lock_path = expected.clone();
        let bot_name = name.to_owned();
        let (rename_fence, install_fence, already_owned) =
            tokio::task::spawn_blocking(move || -> Result<_> {
                let rename_fence = owner::lock_profile_renames(&lock_path)?;
                let home = library.canonical_bot_profile(&bot_name)?;
                let install_fence = hermes_engine::plugins::lock_profile_plugin_deletion(&lock_path)?;
                // Close the owner file before removal. The rename fence still
                // prevents a separate Gateway from starting in the bot's home.
                let already_owned = match &home {
                    Some(path) => owner::try_local_owner_lock(path)?.is_none(),
                    None => false,
                };
                Ok((rename_fence, install_fence, already_owned))
            })
            .await
            .map_err(RpcError::internal)?
            .map_err(RpcError::internal)?;
        if already_owned {
            return Err(RpcError::new(4001, "profile_active", "Close this bot's separate Gateway before deleting it"));
        }

        let affected_groups: std::collections::HashSet<_> = self.library.groups()
            .map_err(RpcError::internal)?
            .into_iter()
            .filter(|group| group.members.iter().any(|member| member == name))
            .map(|group| format!("group:{}", group.id))
            .collect();
        {
            let sessions = self.sessions.lock().await;
            for session in sessions.values() {
                let summary = lock(&session.summary).clone();
                let direct_target = summary.bot.as_deref() == Some(name);
                let view = lock(&session.view);
                let target_receipts = || view.authority.receipts.iter().filter(|receipt| {
                    receipt.group.as_ref().is_some_and(|member| member.name == name)
                });
                let group_target = summary.bot.as_ref().is_some_and(|key| affected_groups.contains(key))
                    || target_receipts().next().is_some();
                let active_receipt = if direct_target {
                    view.authority.receipts.iter().any(|receipt| receipt.status != "terminal")
                } else {
                    target_receipts().any(|receipt| receipt.status != "terminal")
                };
                if active_receipt || (view.running && (direct_target || group_target)) {
                    return Err(RpcError::new(4001, "session_busy", "Stop the bot's active response before deleting it"));
                }
                if group_target && session.member_engines.try_lock().is_err() {
                    return Err(RpcError::new(4001, "session_busy", "Wait for the group chat to finish before deleting this bot"));
                }
            }
        }

        let runtime = self.other_plugin_profiles.lock().await.get(&expected).cloned();
        if let Some(runtime) = runtime {
            runtime.close().await.map_err(RpcError::internal)?;
            self.other_plugin_profiles.lock().await.remove(&expected);
        }

        // Remove cached direct sessions so no later request can revive a stale
        // engine after the profile has been removed. Keep group transcripts and
        // their other members; only drop this bot's member engine/control.
        let mut evicted = Vec::new();
        let mut groups_to_update = Vec::new();
        {
            let mut sessions = self.sessions.lock().await;
            sessions.retain(|_, session| {
                let summary = lock(&session.summary);
                let has_target_receipt = lock(&session.view).authority.receipts.iter()
                    .any(|receipt| receipt.group.as_ref().is_some_and(|member| member.name == name));
                if summary.bot.as_deref() == Some(name) {
                    evicted.push(session.clone());
                    false
                } else {
                    if summary.bot.as_ref().is_some_and(|key| affected_groups.contains(key)) || has_target_receipt {
                        groups_to_update.push(session.clone());
                    }
                    true
                }
            });
        }
        for session in evicted {
            if let Some(cancel) = lock(&session.view).cancel.take() { cancel.cancel(); }
            // Detach its viewers from this chat only: their connections serve other chats too.
            let sid = lock(&session.summary).id.clone();
            for (_, peer) in lock(&session.peers).drain() {
                peer.events.remove(&sid);
            }
        }
        for session in groups_to_update {
            if let Ok(mut members) = session.member_engines.try_lock() { members.remove(name); }
            lock(&session.member_controls).remove(name);
        }

        let memory = self.memory.clone();
        let bot_profile = name.to_owned();
        tokio::task::spawn_blocking(move || memory.drop_bot(&bot_profile))
            .await.map_err(RpcError::internal)?;
        let library_for_delete = self.library.clone();
        let name_for_delete = name.to_owned();
        let outcome = tokio::task::spawn_blocking(move || {
            let _fences = (bot_fence, rename_fence, install_fence);
            stock_plugins::delete_bot(&library_for_delete, &name_for_delete)
        })
            .await.map_err(RpcError::internal)?.map_err(RpcError::internal)?;
        let mut reply = json!({"deleted":true,"name":name});
        if let Some(profile) = outcome.retained_profile {
            reply["retained_profile"] = json!(profile);
        }
        Ok(reply)
    }
}

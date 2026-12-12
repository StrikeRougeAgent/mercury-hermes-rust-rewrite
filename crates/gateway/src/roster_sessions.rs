//! Gateway views over canonical Bot Chat and Group Chat transcripts.
use super::*;
use crate::teams::{general_scope, resource_scope};
use hermes_library::{Group, RegisteredBot};
use reliquary_governance::{ScopeId, ScopeKind};

pub(super) const METHODS: &[&str] = &[
    "bots.list",
    "bots.open",
    "bots.create",
    "bots.update",
    "bots.delete",
    "groups.list",
    "groups.get",
    "groups.open",
    "groups.create",
    "groups.update",
    "groups.delete",
];

fn missing() -> RpcError {
    RpcError::new(4004, "not_found", "The roster entry no longer exists")
}

fn unavailable(peer: &Peer) -> RpcError {
    if peer.member.is_some() {
        teams::denied()
    } else {
        missing()
    }
}

fn bot_row(bot: &RegisteredBot, scope: Option<ScopeId>) -> Value {
    json!({"id":bot.id,"name":bot.bot.name,"display_name":bot.bot.display_name,
        "description":bot.bot.description,"emoji":bot.bot.emoji,"scope_id":scope})
}

fn group_row(group: &Group, bots: &[RegisteredBot], scope: Option<ScopeId>) -> Value {
    let members: Vec<_> = group
        .members
        .iter()
        .filter_map(|name| {
            let member = bots.iter().find(|bot| bot.bot.name == *name)?;
            Some(json!({"id":member.id,"display_name":member.bot.display_name}))
        })
        .collect();
    json!({"id":group.id,"name":group.name,"members":members,"scope_id":scope})
}

impl Shared {
    pub(super) fn roster_discovery_allowed(
        &self,
        actor: &teams::PolicyActor,
        method: &str,
    ) -> bool {
        method != "groups.create"
            || self
                .member_scope_access(actor, general_scope(actor.profile()), &["create_group"])
                .is_ok()
    }

    pub(super) async fn roster_method(
        self: &Arc<Self>,
        method: &str,
        params: &Value,
        peer: &Peer,
    ) -> RpcResult {
        let owner = peer.local_native
            || peer
                .verified_identity
                .as_ref()
                .is_some_and(|identity| self.auth.is_oauth_owner(identity.identity()));
        if peer.member.is_none() && !owner {
            return Err(teams::denied());
        }
        if !peer.canonical {
            return Err(RpcError::unsupported("A native session is required"));
        }
        let operation = teams::actions::classify(method, params).map_err(|_| {
            RpcError::new(-32601, "unsupported_method", "Method is not implemented")
        })?;
        let permissions = operation.actions;
        let profile = peer
            .member
            .map(|actor| actor.profile())
            .or_else(|| self.auth.teams.catalog().map(|catalog| catalog.profile()));
        let bot_scope =
            |id: &str| profile.map(|profile| resource_scope(profile, ScopeKind::Bot, id));
        let group_scope =
            |id: &str| profile.map(|profile| resource_scope(profile, ScopeKind::Group, id));
        let can = |scope: Option<ScopeId>, permissions: &[&str]| {
            peer.member.is_none_or(|actor| {
                scope.is_some_and(|scope| {
                    self.member_scope_access(&actor, scope, permissions).is_ok()
                })
            })
        };

        if method == "bots.create" {
            let display_name = match optional_string(params, "display_name")?
                .or(optional_string(params, "name")?)
            {
                Some(value) if !value.trim().is_empty() => value.trim().to_owned(),
                _ => {
                    return Err(RpcError::invalid(
                        "A bot name is required",
                    ))
                }
            };
            let description = optional_string(params, "description")?.unwrap_or_default();
            let instructions = optional_string(params, "instructions")?.unwrap_or_default();
            let emoji = optional_string(params, "emoji")?.unwrap_or_default();
            let requirements = vec![(profile.map(general_scope), permissions)];
            let created = self.roster_publication(peer.member, &requirements, || {
                self.library
                    .create_bot(&display_name, description, instructions, emoji)
                    .map_err(|error| RpcError::invalid(format!("{error:#}")))
            })?;
            let bots = self.library.registered_bots().map_err(RpcError::internal)?;
            let registered = bots
                .iter()
                .find(|bot| bot.bot.name == created.name)
                .ok_or_else(missing)?;
            return Ok(json!({"bot": bot_row(registered, bot_scope(&registered.id))}));
        }

        if matches!(method, "bots.list" | "bots.open") {
            let bots = self.library.registered_bots().map_err(RpcError::internal)?;
            if method == "bots.list" {
                let rows: Vec<_> = bots
                    .iter()
                    .filter_map(|bot| {
                        let scope = bot_scope(&bot.id);
                        can(scope, permissions).then(|| bot_row(bot, scope))
                    })
                    .collect();
                return Ok(json!({"bots":rows}));
            }
            let registration = required_string(params, "bot_id")?;
            let bot = bots
                .iter()
                .find(|bot| bot.id == registration)
                .ok_or_else(|| unavailable(peer))?;
            let scope = bot_scope(&bot.id);
            let _guards = self
                .bot_read_guards(std::slice::from_ref(&bot.bot.name))
                .await;
            let create = can(scope, &["create_session"]);
            let grants: &[&str] = if create {
                permissions
            } else {
                &["view_session"]
            };
            let chat = self.roster_publication(peer.member, &[(scope, grants)], || {
                self.library
                    .registered_bot_chat(&bot.id, create)
                    .map_err(|_| unavailable(peer))
            })?;
            return Ok(json!({"session_id":chat.id,"scope_id":scope,"bot":bot_row(bot, scope)}));
        }

        if matches!(method, "bots.update" | "bots.delete") {
            let registration = required_string(params, "bot_id")?;
            let scope = bot_scope(registration);
            if !can(scope, permissions) {
                return Err(teams::denied());
            }
            let bots = self.library.registered_bots().map_err(RpcError::internal)?;
            let bot = bots
                .iter()
                .find(|registered| registered.id == registration)
                .ok_or_else(|| unavailable(peer))?;
            let name = bot.bot.name.clone();
            if method == "bots.delete" {
                // Same fenced deletion path as catalog.bot.delete.
                return self.delete_bot(&name).await;
            }
            let display_name =
                optional_string(params, "display_name")?.unwrap_or(bot.bot.display_name.as_str());
            let description =
                optional_string(params, "description")?.unwrap_or(bot.bot.description.as_str());
            let emoji = optional_string(params, "emoji")?.unwrap_or(bot.bot.emoji.as_str());
            let updated = self.roster_publication(peer.member, &[(scope, permissions)], || {
                self.library
                    .update_bot(&name, display_name, description, emoji)
                    .map_err(|error| RpcError::invalid(format!("{error:#}")))
            })?;
            let bots = self.library.registered_bots().map_err(RpcError::internal)?;
            let registered = bots
                .iter()
                .find(|bot| bot.bot.name == updated.name)
                .ok_or_else(|| unavailable(peer))?;
            return Ok(json!({"bot": bot_row(registered, bot_scope(&registered.id))}));
        }

        let bots = self.library.registered_bots().map_err(RpcError::internal)?;
        if method == "groups.list" {
            let groups = self.library.groups().map_err(RpcError::internal)?;
            let rows: Vec<_> = groups
                .iter()
                .filter_map(|group| {
                    let scope = group_scope(&group.id);
                    can(scope, permissions).then(|| group_row(group, &bots, scope))
                })
                .collect();
            return Ok(json!({"groups":rows}));
        }

        if method == "groups.create" {
            let name = group_name(params)?;
            let (registrations, bot_grants) = group_members(params, &bots, profile, peer)?;
            let mut requirements = vec![(profile.map(general_scope), permissions)];
            requirements.extend(bot_grants);
            let group = self.roster_publication(peer.member, &requirements, || {
                self.library
                    .create_registered_group(name, &registrations)
                    .map_err(RpcError::internal)
            })?;
            return Ok(json!({"group":group_row(&group, &bots, group_scope(&group.id))}));
        }

        let id = required_string(params, "group_id")?;
        let scope = group_scope(id);
        let group = || -> Result<Group, RpcError> {
            self.library
                .groups()
                .map_err(RpcError::internal)?
                .into_iter()
                .find(|group| group.id == id)
                .ok_or_else(|| unavailable(peer))
        };
        let key = format!("group:{id}");
        match method {
            "groups.get" => {
                if !can(scope, permissions) {
                    return Err(teams::denied());
                }
                let group = group()?;
                Ok(json!({"group":group_row(&group, &bots, scope)}))
            }
            "groups.open" => {
                if !can(scope, &["view_session"]) {
                    return Err(teams::denied());
                }
                group()?;
                let _guards = self.bot_read_guards(&[key]).await;
                let create = can(scope, &["create_session"]);
                let grants: &[&str] = if create {
                    permissions
                } else {
                    &["view_session"]
                };
                let (group, chat) =
                    self.roster_publication(peer.member, &[(scope, grants)], || {
                        let group = group()?;
                        let chat = self
                            .library
                            .registered_group_chat(&group.id, create)
                            .map_err(|_| unavailable(peer))?;
                        Ok((group, chat))
                    })?;
                Ok(
                    json!({"session_id":chat.id,"scope_id":scope,"group":group_row(&group, &bots, scope)}),
                )
            }
            "groups.update" => {
                if !can(scope, permissions) {
                    return Err(teams::denied());
                }
                group()?;
                let name = group_name(params)?;
                let (registrations, bot_grants) = group_members(params, &bots, profile, peer)?;
                let mut requirements = vec![(scope, permissions)];
                requirements.extend(bot_grants);
                let _write = self.bot_write_guard(&key).await;
                self.ensure_group_idle(&key).await?;
                let group = self.roster_publication(peer.member, &requirements, || {
                    group()?;
                    self.library
                        .update_registered_group(id, name, &registrations)
                        .map_err(RpcError::internal)
                })?;
                Ok(json!({"group":group_row(&group, &bots, scope)}))
            }
            "groups.delete" => {
                if !can(scope, permissions) {
                    return Err(teams::denied());
                }
                group()?;
                let _write = self.bot_write_guard(&key).await;
                self.ensure_group_idle(&key).await?;
                self.roster_publication(peer.member, &[(scope, permissions)], || {
                    group()?;
                    self.library.delete_group(id).map_err(RpcError::internal)
                })?;
                self.sessions.lock().await.retain(|session_id, live| {
                    if lock(&live.summary).bot.as_deref() == Some(key.as_str()) {
                        for (_, peer) in lock(&live.peers).drain() {
                            peer.events.remove(session_id);
                        }
                        false
                    } else {
                        true
                    }
                });
                Ok(json!({"deleted":true,"group_id":id}))
            }
            _ => Err(RpcError::new(
                -32601,
                "unsupported_method",
                "Method is not implemented",
            )),
        }
    }

    async fn ensure_group_idle(&self, key: &str) -> Result<(), RpcError> {
        let busy = || {
            RpcError::new(
                4001,
                "session_busy",
                "Resolve pending group work before changing the roster",
            )
        };
        let sessions = self.sessions.lock().await;
        for session in sessions
            .values()
            .filter(|session| lock(&session.summary).bot.as_deref() == Some(key))
        {
            let view = lock(&session.view);
            if view.running
                || view
                    .authority
                    .receipts
                    .iter()
                    .any(|receipt| receipt.status != "terminal")
            {
                return Err(busy());
            }
        }
        drop(sessions);
        for session in self
            .library
            .authority_sessions()
            .map_err(RpcError::internal)?
            .into_iter()
            .filter(|session| session.bot.as_deref() == Some(key))
        {
            let record = read_record(&session.directory).map_err(RpcError::internal)?;
            if record.authority.is_some_and(|authority| {
                authority
                    .receipts
                    .iter()
                    .any(|receipt| receipt.status != "terminal")
            }) {
                return Err(busy());
            }
        }
        Ok(())
    }
}

fn group_name(params: &Value) -> Result<&str, RpcError> {
    let name = required_string(params, "name")?.trim();
    if name.is_empty() || name.chars().count() > 120 {
        return Err(RpcError::invalid(
            "Group name must contain 1–120 characters",
        ));
    }
    Ok(name)
}

fn group_members(
    params: &Value,
    bots: &[RegisteredBot],
    profile: Option<reliquary_governance::ProfileId>,
    peer: &Peer,
) -> Result<(Vec<String>, Vec<(Option<ScopeId>, &'static [&'static str])>), RpcError> {
    let members = params["members"]
        .as_array()
        .filter(|members| (2..=32).contains(&members.len()))
        .ok_or_else(|| RpcError::invalid("Choose 2–32 distinct registered bots"))?;
    let mut ids = Vec::new();
    let mut grants = Vec::new();
    for member in members {
        let id = member
            .as_str()
            .ok_or_else(|| RpcError::invalid("Bot registrations must be strings"))?;
        if ids.iter().any(|previous| previous == id) {
            return Err(RpcError::invalid(
                "A group cannot contain the same bot twice",
            ));
        }
        let bot = bots
            .iter()
            .find(|bot| bot.id == id)
            .ok_or_else(|| unavailable(peer))?;
        ids.push(bot.id.clone());
        grants.push((
            profile.map(|profile| resource_scope(profile, ScopeKind::Bot, id)),
            &["view_session"][..],
        ));
    }
    Ok((ids, grants))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hermes_library::RosterAudience;
    use reliquary_governance::{
        Assignment, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId, ScopeDefinition,
    };

    #[tokio::test]
    async fn scoped_roster_reuses_transcripts_and_separates_group_management() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let model_addr = listener.local_addr().unwrap();
        let model_fixture = Router::new()
            .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"fixture"}]})) }))
            .route("/v1/chat/completions", post(|| async {
                let data = json!({"choices":[{"index":0,"delta":{"content":"scoped group response"},"finish_reason":"stop"}]});
                ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {data}\n\ndata: [DONE]\n\n"))
            }));
        let model =
            tokio::spawn(async move { axum::serve(listener, model_fixture).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        fs::write(
            home.path().join("agent-settings.json"),
            r#"{"memory_provider":"off"}"#,
        )
        .unwrap();
        let mut config = GatewayConfig::new(
            home.path(),
            Config {
                base_url: format!("http://{model_addr}/v1"),
                model: "fixture".into(),
                api_key: "fixture".into(),
                ..Default::default()
            },
        );
        config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
        let gateway = Gateway::start(config).await.unwrap();
        let shared = gateway.shared.clone();
        let library = &shared.library;
        let ada = library.create_bot("Ada", "", "", "").unwrap();
        let bo = library.create_bot("Bo", "", "", "").unwrap();
        let ada_id = library.bot_registration(&ada.name).unwrap();
        let bo_id = library.bot_registration(&bo.name).unwrap();
        let old_bot_chat = library.bot_chat(&ada.name).unwrap();
        library
            .rename_session(&old_bot_chat.id, "Already saved chat")
            .unwrap();
        let bots = [ada.name.clone(), bo.name.clone()];
        let visible = library.create_group("Research", &bots).unwrap();
        let hidden = library.create_group("Private", &bots).unwrap();
        let old_group_chat = library.group_chat(&visible.id).unwrap();
        let selected = library
            .create_session(None, Some("Local owner selected"))
            .unwrap();
        library.select_session(&selected.id).unwrap();

        let identity = auth::mercury::VerifiedIdentity {
            issuer: "https://accounts.google.com".into(),
            subject: "roster-fixture".into(),
        };
        let catalog = shared
            .auth
            .teams
            .initialize(
                &identity.issuer,
                reliquary_governance::VerifiedIdentity::from_verified_claims(
                    &identity.issuer,
                    "owner",
                ),
            )
            .unwrap();
        let owner_actor = catalog.trusted_recovery_actor().unwrap();
        let bot_scope = resource_scope(catalog.profile(), ScopeKind::Bot, &ada_id);
        let group_scope = resource_scope(catalog.profile(), ScopeKind::Group, &visible.id);
        let member_id = MemberId::new();
        let role = RoleId::new();
        catalog
            .apply(
                &owner_actor,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: catalog.revision().unwrap(),
                    changes: vec![
                        PolicyChange::AddMember {
                            member: member_id,
                            source: MembershipSource::Teams,
                            identity: identity.policy_binding(),
                        },
                        PolicyChange::SetScope {
                            scope: bot_scope,
                            definition: ScopeDefinition {
                                name: "Ada".into(),
                                kind: ScopeKind::Bot,
                                rels: Default::default(),
                            },
                        },
                        PolicyChange::SetScope {
                            scope: group_scope,
                            definition: ScopeDefinition {
                                name: "Research".into(),
                                kind: ScopeKind::Group,
                                rels: Default::default(),
                            },
                        },
                        PolicyChange::CreateRole {
                            role,
                            definition: RoleDefinition {
                                name: "Roster participant".into(),
                                tier: 0,
                                permissions: [Permission::Access].into(),
                                scopes: [bot_scope, group_scope].into(),
                            },
                        },
                        PolicyChange::AssignRole(Assignment {
                            member: member_id,
                            role,
                            scope: bot_scope,
                        }),
                        PolicyChange::AssignRole(Assignment {
                            member: member_id,
                            role,
                            scope: group_scope,
                        }),
                        PolicyChange::SetTeamsEnabled(true),
                    ],
                },
            )
            .unwrap();
        let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
        let member = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: false,
            provider_admin: false,
            verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)),
            member: Some(actor),
            principal: None,
            allow_unattached: false,
        };
        let owner = Peer {
            id: new_id(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: true,
            provider_admin: true,
            verified_identity: None,
            member: None,
            principal: None,
            allow_unattached: false,
        };
        let status = shared
            .dispatch("teams.status", &json!({}), &owner)
            .await
            .unwrap();
        assert_eq!(status["owner"], true);
        assert!(
            status["administration_permissions"][group_scope.to_string()]
                .as_array()
                .unwrap()
                .contains(&json!("edit_roles"))
        );
        let member_status = shared
            .dispatch("teams.status", &json!({}), &member)
            .await
            .unwrap();
        assert_eq!(member_status["owner"], false);
        assert_eq!(member_status["administration_permissions"], json!({}));
        let made = shared
            .dispatch(
                "groups.create",
                &json!({
                    "name":"Gateway created","members":[ada_id,bo_id],
                }),
                &owner,
            )
            .await
            .unwrap();
        let created = made["group"]["id"].as_str().unwrap();
        assert!(
            library
                .groups()
                .unwrap()
                .iter()
                .any(|group| group.id == created)
        );
        assert!(
            shared
                .dispatch("groups.open", &json!({"group_id":created}), &member)
                .await
                .is_err()
        );
        let listed = shared
            .dispatch("bots.list", &json!({}), &member)
            .await
            .unwrap();
        assert_eq!(listed["bots"].as_array().unwrap().len(), 1);
        assert_eq!(listed["bots"][0]["id"], ada_id);
        let bot = shared
            .dispatch("bots.open", &json!({"bot_id":ada_id}), &member)
            .await
            .unwrap();
        assert_eq!(bot["session_id"], old_bot_chat.id);
        assert_eq!(
            library.session(&old_bot_chat.id).unwrap().title,
            "Already saved chat"
        );
        assert_eq!(
            library.roster_audience(&old_bot_chat.id).unwrap(),
            Some(RosterAudience::Bot {
                registration_id: ada_id.clone(),
                profile_name: ada.name.clone(),
            })
        );
        assert!(
            shared
                .dispatch("bots.open", &json!({"bot_id":bo_id}), &member)
                .await
                .is_err()
        );
        let groups = shared
            .dispatch("groups.list", &json!({}), &member)
            .await
            .unwrap();
        assert_eq!(groups["groups"].as_array().unwrap().len(), 1);
        assert_eq!(groups["groups"][0]["id"], visible.id);
        assert_eq!(groups["groups"][0]["members"].as_array().unwrap().len(), 2);
        assert!(
            shared
                .dispatch("groups.open", &json!({"group_id":hidden.id}), &member)
                .await
                .is_err()
        );
        let opened = shared
            .dispatch("groups.open", &json!({"group_id":visible.id}), &member)
            .await
            .unwrap();
        assert_eq!(opened["session_id"], old_group_chat.id);
        assert_eq!(library.active_session().unwrap().unwrap().id, selected.id);
        for (method, params) in [
            (
                "groups.create",
                json!({"name":"Cannot create","members":[ada_id,bo_id]}),
            ),
            (
                "groups.update",
                json!({"group_id":visible.id,"name":"Cannot edit","members":[ada_id,bo_id]}),
            ),
            ("groups.delete", json!({"group_id":visible.id})),
        ] {
            let error = shared.dispatch(method, &params, &member).await.unwrap_err();
            assert_eq!(error.data["reason"], "permission_denied");
        }
        let snapshot = shared
            .dispatch(
                "session.resume",
                &json!({"session_id":old_group_chat.id}),
                &member,
            )
            .await
            .unwrap();
        // In this direct dispatch fixture, release the stream as the socket writer would.
        let generation = member.events.paused_generation(&old_group_chat.id).unwrap();
        member.events.unpause(&old_group_chat.id, generation);

        let reconnect = Peer {
            id: new_id(),
            events: Arc::default(),
            ..member.clone()
        };
        shared
            .dispatch(
                "session.events.since",
                &json!({
                    "session_id":old_group_chat.id,
                    "last_sequence":snapshot["last_sequence"],
                    "replay_epoch":snapshot["replay_epoch"],
                }),
                &reconnect,
            )
            .await
            .unwrap();
        let live = shared.session(&old_group_chat.id).await.unwrap();
        shared.emit(&live, "approval.requested", json!({"prompt_id":"owner-only"}));
        shared
            .dispatch("session.resume", &json!({"session_id":old_group_chat.id}), &reconnect)
            .await
            .unwrap();
        let generation = reconnect.events.paused_generation(&old_group_chat.id).unwrap();
        reconnect.events.unpause(&old_group_chat.id, generation);
        let frame = tokio::time::timeout(Duration::from_secs(3), reconnect.events.next())
            .await
            .unwrap();
        let replayed: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(replayed["params"]["type"], "session.event_redacted");
        assert_eq!(replayed["params"]["replayed"], true);
        assert!(replayed["params"].get("payload").is_none());
        reconnect.unsubscribe(&live, &old_group_chat.id);

        shared
            .dispatch(
                "prompt.submit",
                &json!({"session_id":old_group_chat.id,"text":"Discuss this with both bots"}),
                &member,
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut replies = 0;
            loop {
                let frame: Value = serde_json::from_str(&member.events.next().await).unwrap();
                if frame["params"]["type"] == "message.complete" {
                    assert_eq!(frame["params"]["payload"]["status"], "complete");
                    replies += 1;
                    if replies == 2 {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        let transcript = shared
            .dispatch(
                "session.history",
                &json!({"session_id":old_group_chat.id}),
                &member,
            )
            .await
            .unwrap();
        let replies = transcript["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "assistant" && message["text"] == "scoped group response"
            })
            .count();
        assert_eq!(replies, 2);
        let updated = shared
            .dispatch(
                "groups.update",
                &json!({
                    "group_id":visible.id,"name":"Renamed research","members":[ada_id,bo_id],
                }),
                &owner,
            )
            .await
            .unwrap();
        assert_eq!(updated["group"]["name"], "Renamed research");
        assert_eq!(
            shared
                .dispatch("groups.open", &json!({"group_id":visible.id}), &member)
                .await
                .unwrap()["session_id"],
            old_group_chat.id
        );
        shared
            .dispatch("groups.delete", &json!({"group_id":visible.id}), &owner)
            .await
            .unwrap();
        assert!(library.session(&old_group_chat.id).unwrap().archived);
        assert_eq!(
            library.roster_audience(&old_group_chat.id).unwrap(),
            Some(RosterAudience::Group {
                group_id: visible.id
            })
        );
        assert!(
            shared
                .dispatch(
                    "session.history",
                    &json!({"session_id":old_group_chat.id}),
                    &member
                )
                .await
                .is_err()
        );
        drop(shared);
        gateway.shutdown().await.unwrap();
        model.abort();
    }

    #[tokio::test]
    async fn bots_create_update_delete_round_trip_over_rpc() {
        let home = tempfile::tempdir().unwrap();
        let config = GatewayConfig::new(
            home.path(),
            Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "fixture".into(),
                api_key: String::new(),
                ..Default::default()
            },
        );
        let gateway = Gateway::start(config).await.unwrap();
        let peer = Peer {
            id: "bot-admin-test".into(),
            events: Arc::default(),
            stop: CancellationToken::new(),
            canonical: true,
            local_native: true,
            principal: None,
            allow_unattached: false,
            verified_identity: None,
            member: None,
            provider_admin: true,
        };
        let created = gateway
            .shared
            .dispatch("bots.create", &json!({"display_name":"Ada","description":"lead","emoji":"A"}), &peer)
            .await
            .unwrap();
        assert_eq!(created["bot"]["name"], "ada");
        assert_eq!(created["bot"]["description"], "lead");
        let bot_id = created["bot"]["id"].as_str().unwrap().to_owned();
        assert!(
            gateway
                .shared
                .dispatch("bots.create", &json!({"display_name":"Ada"}), &peer)
                .await
                .is_err(),
            "duplicate bot create must error"
        );
        let listed = gateway.shared.dispatch("bots.list", &json!({}), &peer).await.unwrap();
        assert_eq!(listed["bots"].as_array().unwrap().len(), 1);
        let updated = gateway
            .shared
            .dispatch("bots.update", &json!({"bot_id":bot_id,"display_name":"Ada Lovelace"}), &peer)
            .await
            .unwrap();
        assert_eq!(updated["bot"]["id"], bot_id, "registration id survives rename");
        assert_eq!(updated["bot"]["name"], "ada", "profile slug survives rename");
        assert_eq!(updated["bot"]["description"], "lead", "omitted fields are preserved");
        let removed = gateway
            .shared
            .dispatch("bots.delete", &json!({"bot_id":bot_id}), &peer)
            .await
            .unwrap();
        assert_eq!(removed["deleted"], true);
        assert!(
            gateway
                .shared
                .dispatch("bots.delete", &json!({"bot_id":bot_id}), &peer)
                .await
                .is_err(),
            "second delete must error"
        );
        gateway.shutdown().await.unwrap();
    }
}

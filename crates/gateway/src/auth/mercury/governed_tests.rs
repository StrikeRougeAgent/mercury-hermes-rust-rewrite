use super::*;
use hermes_reliquary_plugin::{
    ConfiguredRuntime, CoreEmbeddingNormalization, EmbeddingEndpoint, EmbeddingEndpointError,
    GeneralEndpoint, GeneralEndpointError, GovernedClient, GovernedDaemon, GovernedRelOperation,
    GovernedRelTarget, GovernedService, HostCredentialBinding, HostHandoffKey,
    HostedEmbeddingInputSemantics, HostedInferenceIdentity, MemoryFixtureGateway, OwnerGrant,
    OwnerId, Phylactery, Rel, SwitchboardEmbeddingMode, TrustedHostAdmission, enrolled_fixture_rel,
};
use crate::teams::{general_scope, resource_scope};
use reliquary_governance::{
    Assignment, HostAction, MemberId, MembershipSource, Permission, PhyOwnerId, PolicyChange,
    PolicyMutation, RelOwnerId, RequestId, RoleDefinition, RoleId, ScopeDefinition, ScopeKind,
};

struct FixtureInference {
    release_first_import: StdMutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl GeneralEndpoint for FixtureInference {
    fn model(&self) -> &str {
        "governance-fixture-chat"
    }

    fn complete_json(
        &self,
        _system: &str,
        input: &str,
        schema_name: &str,
        schema: &Value,
    ) -> Result<Value, GeneralEndpointError> {
        if schema_name == "decision_response" {
            let input: Value = serde_json::from_str(input).unwrap();
            let approved: Vec<_> = input["state"]["candidates"]
                .as_array()
                .unwrap()
                .iter()
                .map(|candidate| candidate["memory"].clone())
                .collect();
            return Ok(json!({"version":1,"approved":approved}));
        }
        if schema_name == "insomnia_authority_disposition_ledger" {
            let release = lock(&self.release_first_import).take();
            if let Some(release) = release {
                release
                    .recv()
                    .map_err(|error| GeneralEndpointError::Failure(error.to_string()))?;
            }
            let turns: serde_json::Map<String, Value> = schema["properties"]["turns"]["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| {
                    (
                        id.as_str().unwrap().to_owned(),
                        json!([{
                            "disposition":"omit", "authority_kind":"none", "category":"none",
                            "type":"none", "lifecycle":"none", "proposition":"",
                            "authority_source_node_id":"", "grounding_source_node_id":"",
                            "reason":"temporary fixture exchange"
                        }]),
                    )
                })
                .collect();
            return Ok(json!({"turns":turns,"evidence_requests":[]}));
        }
        Err(GeneralEndpointError::Failure(format!(
            "unexpected fixture phase {schema_name}"
        )))
    }
}

impl EmbeddingEndpoint for FixtureInference {
    fn model(&self) -> Option<&str> {
        Some("governance-fixture-embedding")
    }

    fn dimensions(&self) -> u32 {
        2
    }

    fn normalization(&self) -> CoreEmbeddingNormalization {
        CoreEmbeddingNormalization::L2
    }

    fn supports_bounded_embedding(&self) -> bool {
        true
    }

    fn embed_bounded(
        &self,
        mode: SwitchboardEmbeddingMode,
        inputs: &[String],
        _budget: usize,
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        self.embed(mode, inputs)
    }

    fn embed(
        &self,
        _mode: SwitchboardEmbeddingMode,
        inputs: &[String],
    ) -> Result<Vec<Vec<f32>>, EmbeddingEndpointError> {
        Ok(inputs.iter().map(|_| vec![1.0, 0.0]).collect())
    }
}

#[tokio::test]
async fn governed_roster_reuses_bot_memory_and_captures_group_with_revocation() {
    check_governed_roster_capture(false).await;
}

#[tokio::test]
async fn governed_capture_recovers_a_previously_settled_open_import() {
    check_governed_roster_capture(true).await;
}

async fn check_governed_roster_capture(legacy_settled_receipt: bool) {
    let (fixture, provider) = Fixture::start().await;
    let home = tempfile::tempdir().unwrap();
    // Reliquary appends a profile ID to the socket path. On macOS, the
    // default temporary directory can leave too little room for that suffix.
    #[cfg(unix)]
    let service_directory = tempfile::tempdir_in("/tmp").unwrap();
    #[cfg(not(unix))]
    let service_directory = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(service_directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let model_addr = listener.local_addr().unwrap();
    let model_router = Router::new()
        .route("/v1/models", get(|| async { Json(json!({"data":[{"id":"fixture"}]})) }))
        .route("/v1/chat/completions", post(|| async {
            let response = json!({"choices":[{"index":0,"delta":{"content":"Fixture response"},"finish_reason":"stop"}]});
            ([(header::CONTENT_TYPE, "text/event-stream")], format!("data: {response}\n\ndata: [DONE]\n\n"))
        }));
    let model = tokio::spawn(async move { axum::serve(listener, model_router).await.unwrap() });
    fs::write(
        home.path().join("config.yaml"),
        format!("webapp:\n  public_url: {ORIGIN}/mercury\n"),
    )
    .unwrap();
    fs::write(
        home.path().join("agent-settings.json"),
        r#"{"memory_provider":"auto","memory_tool":false,"memory_context_enabled":false}"#,
    )
    .unwrap();
    let mut config = GatewayConfig::new(
        home.path(),
        EngineConfig {
            base_url: format!("http://{model_addr}/v1"),
            model: "fixture".into(),
            api_key: String::new(),
            ..Default::default()
        },
    );
    config.oauth_fixture = Some(fixture);
    config.teams_plugin = Some(crate::stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let client = http();
    let enrollment = proof(&client, &gateway, true, "owner").await;
    ok(client
        .post(format!("{}/auth/mercury/token", gateway.http_url()))
        .bearer_auth(gateway.token())
        .json(&enrollment)
        .send()
        .await
        .unwrap())
    .await;

    let policy = shared
        .auth
        .teams
        .initialize(
            ISSUER,
            reliquary_governance::VerifiedIdentity::from_verified_claims(
                ISSUER,
                "verified-owner",
            ),
        )
        .unwrap();
    let recovery = policy.trusted_recovery_actor().unwrap();
    let save = |changes| {
        policy
            .apply(
                &recovery,
                &PolicyMutation {
                    request_id: RequestId::new(),
                    expected_revision: policy.revision().unwrap(),
                    changes,
                },
            )
            .unwrap()
    };
    let one = shared.library.create_bot("Rhea", "", "", "").unwrap();
    let two = shared.library.create_bot("Thales", "", "", "").unwrap();
    let bot = shared.library.bot_chat(&one.name).unwrap();
    let bot_registration = shared.library.bot_registration(&one.name).unwrap();
    let bot_directory = shared.library.bot_profile(&one.name).unwrap();
    let bot_name = one.name.clone();
    let bot_summary = bot.clone();
    let (bot_binding, original_bot_path, bot_owner) = tokio::task::spawn_blocking(move || {
        let bot_library = Library::open(bot_directory).unwrap();
        let plugin = crate::stock_plugins::memory_plugin().unwrap();
        let enrolled = plugin.open(&bot_library, &bot_name, true).unwrap().unwrap();
        let bot_binding = enrolled
            .binding_for_bot_chat(&bot_summary)
            .unwrap()
            .unwrap();
        let mut saved = Settings::read(&bot_summary.directory).unwrap();
        saved.memory_binding = Some(bot_binding.clone());
        saved.save(&bot_summary.directory).unwrap();
        drop(enrolled);

        let original_bot_path = enrolled_fixture_rel(bot_library.root()).unwrap();
        let original = Rel::open(&original_bot_path).unwrap();
        let bot_owner = original.owner_id();
        let seed = MemoryFixtureGateway::new();
        seed.mount_rel(&original, true).unwrap();
        let token = "fixture-native-memory-enrollment-000000000000";
        let (auth, _control) = TrustedHostAdmission::new([HostCredentialBinding::new(
            "fixture-owner",
            token,
            [OwnerGrant::ManageRel(bot_owner)],
        )])
        .install(&seed)
        .unwrap();
        auth.authenticate(token)
            .unwrap()
            .workspace_management(bot_owner)
            .unwrap()
            .create_memory(
                "Quasar beacon".into(),
                "Calibrate the quasar beacon at dusk.".into(),
                "fact".into(),
                "note".into(),
                42,
            )
            .unwrap();
        (bot_binding, original_bot_path, bot_owner)
    })
    .await
    .unwrap();
    let bot_rel = RelOwnerId::from_bytes(bot_owner.as_bytes());
    assert_eq!(bot_rel, bot_binding.rel_id.parse::<RelOwnerId>().unwrap());
    let phy_path = service_directory.path().join("fixture.phy");
    let phy = Phylactery::create(&phy_path).unwrap().owner_id();
    let roster = shared
        .library
        .create_group("Field notes", &[one.name.clone(), two.name])
        .unwrap();
    let group = shared.library.group_chat(&roster.id).unwrap();
    let general = shared.library.create_session(None, None).unwrap();
    let profile = policy.profile();
    let group_scope = resource_scope(profile, ScopeKind::Group, &roster.id);
    let bot_scope = resource_scope(profile, ScopeKind::Bot, &bot_registration);
    let group_rel = RelOwnerId::from_bytes([1; 16]);
    let general_rel = RelOwnerId::from_bytes([2; 16]);
    let member = MemberId::new();
    let role = RoleId::new();
    save(vec![
        PolicyChange::SetTeamsEnabled(true),
        PolicyChange::AddMember {
            member,
            source: MembershipSource::Teams,
            identity: reliquary_governance::VerifiedIdentity::from_verified_claims(
                ISSUER,
                "someone-else",
            ),
        },
        PolicyChange::RegisterPhy {
            member,
            owner: PhyOwnerId::from_bytes(phy.as_bytes()),
        },
        PolicyChange::RegisterRel { owner: group_rel },
        PolicyChange::RegisterRel { owner: general_rel },
        PolicyChange::RegisterRel { owner: bot_rel },
        PolicyChange::SetScope {
            scope: bot_scope,
            definition: ScopeDefinition {
                kind: ScopeKind::Bot,
                name: one.display_name,
                rels: [bot_rel].into(),
            },
        },
        PolicyChange::BindRelScope {
            scope: general_scope(profile),
            owner: general_rel,
        },
        PolicyChange::SetScope {
            scope: group_scope,
            definition: ScopeDefinition {
                kind: ScopeKind::Group,
                name: roster.name,
                rels: [group_rel].into(),
            },
        },
        PolicyChange::CreateRole {
            role,
            definition: RoleDefinition {
                name: "Roster participant".into(),
                tier: 1,
                permissions: [
                    Permission::Access,
                    Permission::CaptureTurn,
                    Permission::Recall,
                    Permission::RewindSource,
                    Permission::WithdrawSource,
                    Permission::Host(HostAction::new("mercury.archive_session").unwrap()),
                    Permission::Host(HostAction::new("mercury.delete_session").unwrap()),
                    Permission::Host(HostAction::new("mercury.rewind_session").unwrap()),
                ]
                .into(),
                scopes: [group_scope, bot_scope].into(),
            },
        },
        PolicyChange::AssignRole(Assignment {
            member,
            role,
            scope: group_scope,
        }),
        PolicyChange::AssignRole(Assignment {
            member,
            role,
            scope: bot_scope,
        }),
    ]);
    let signed = proof(&client, &gateway, false, "other-subject").await;
    let tokens = ok(complete(&client, &gateway, &signed).send().await.unwrap()).await;
    assert_eq!(tokens["member_id"], json!(member));
    let access = tokens["access_token"].as_str().unwrap();
    let (login, actor) = {
        let sign_ins = lock(&shared.auth.sign_ins);
        let identity = &sign_ins.native[access].identity;
        (identity.verified.clone().unwrap(), identity.member.unwrap())
    };
    let peer = Peer {
        id: "governed-roster-fixture".into(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: false,
        provider_admin: false,
        verified_identity: Some(login.clone()),
        member: Some(actor),
        principal: None,
        allow_unattached: false,
    };
    let peer = &peer;
    let rpc = |method: &'static str, params: Value| async move {
        shared.dispatch(method, &params, peer).await
    };

    let handoff = [42; 32];
    let key_path = home.path().join("handoff.key");
    let mut key = std::fs::OpenOptions::new();
    key.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        key.mode(0o600);
    }
    std::io::Write::write_all(
        &mut key.open(&key_path).unwrap(),
        "2a".repeat(handoff.len()).as_bytes(),
    )
    .unwrap();
    let data = home.path().join("plugin-data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(
        data.join("reliquary-governed.json"),
        json!({
            "directory": service_directory.path(),
            "handoff_key_file": key_path,
        })
        .to_string(),
    )
    .unwrap();
    let (release_bot, wait_for_group) = std::sync::mpsc::channel();
    let inference = Arc::new(FixtureInference {
        release_first_import: StdMutex::new(Some(wait_for_group)),
    });
    let runtime = ConfiguredRuntime::hosted(
        inference.clone(),
        inference,
        HostedInferenceIdentity::new(
            "fixture",
            "governance-fixture-chat",
            "fixture",
            "governance-fixture-embedding",
            2,
            HostedEmbeddingInputSemantics::Shared,
            CoreEmbeddingNormalization::L2,
        )
        .unwrap(),
    )
    .unwrap();
    let service = GovernedService::open_fixture(
        shared.library.root().join("governance.sqlite3"),
        service_directory.path(),
        profile,
        HostHandoffKey::from_bytes(handoff),
    )
    .unwrap()
    .with_runtime(runtime);
    let custody = service_directory
        .path()
        .join("custody")
        .join("existing-bot.rel");
    std::fs::copy(original_bot_path, &custody).unwrap();
    assert_eq!(service.convert_rel_in_custody(custody).unwrap(), bot_owner);
    service.mount_phylactery(phy, phy_path).unwrap();
    service
        .create_protected_rel(OwnerId::from_bytes(group_rel.as_bytes()))
        .unwrap();
    service
        .create_protected_rel(OwnerId::from_bytes(general_rel.as_bytes()))
        .unwrap();
    const SERVICE_REQUESTS: usize = 96;
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(0);
    let service = std::thread::spawn(move || {
        GovernedDaemon::new(service)
            .serve_fixture(SERVICE_REQUESTS, || ready_tx.send(()).unwrap())
            .unwrap();
    });
    ready_rx.recv_timeout(Duration::from_secs(3)).unwrap();
    let service_client = GovernedClient::for_profile(service_directory.path(), profile).unwrap();
    let core = {
        let client = service_client.clone();
        let login = login.clone();
        tokio::task::spawn_blocking(move || {
            let identity = login.identity();
            client
                .authenticate_host(
                    &HostHandoffKey::from_bytes(handoff),
                    login.id(),
                    &identity.issuer,
                    &identity.subject,
                )
                .unwrap()
        })
        .await
        .unwrap()
    };
    let core = Arc::new(core);

    let group_route = shared.protected_route(&group, None).unwrap().unwrap();
    assert_eq!(group_route.owner, group_rel);
    let general_route = shared.protected_route(&general, None).unwrap().unwrap();
    assert_eq!(general_route.owner, general_rel);
    assert!(
        shared
            .check_protected(&general_route, &login, Permission::CaptureTurn)
            .is_err()
    );
    let enrollment = shared.protected_route(&bot, None).unwrap().unwrap();
    assert_eq!(enrollment.owner, bot_rel);
    let saved = Settings::read(&bot.directory).unwrap();
    let bot_route = shared
        .protected_route(&bot, saved.memory_binding.as_ref())
        .unwrap()
        .unwrap();
    assert_eq!(bot_route.scope, bot_scope);
    assert_eq!(bot_route.owner, bot_rel);
    let identity = bot_route.source_identity.as_ref().unwrap();
    assert_eq!(identity.profile, bot_binding.profile_id);
    assert_eq!(identity.principal, bot_binding.principal_id);
    let bot_target = GovernedRelTarget {
        scope: bot_scope,
        owner: bot_owner,
    };
    let group_target = GovernedRelTarget {
        scope: group_scope,
        owner: OwnerId::from_bytes(group_rel.as_bytes()),
    };
    let probe = |target, operation| {
        let client = service_client.clone();
        let core = Arc::clone(&core);
        async move {
            tokio::task::spawn_blocking(move || client.operate_rel(&core, target, operation))
                .await
                .unwrap()
                .unwrap()
        }
    };
    let recall = probe(
        bot_target,
        GovernedRelOperation::Recall {
            query: "quasar beacon".into(),
            turn: "fixture-bot-recall".into(),
            limit: 5,
        },
    )
    .await;
    assert!(
        recall["preview"]["ranked"]
            .as_array()
            .is_some_and(|hits| !hits.is_empty())
    );
    assert!(
        recall["preview"]["memories"]
            .to_string()
            .contains("Calibrate the quasar beacon at dusk.")
    );

    let bot_text = "A temporary note for the enrolled bot.";
    let group_text = "Field notes for the protected group.";
    for (chat, text) in [(&bot, bot_text), (&group, group_text)] {
        rpc("session.resume", json!({"session_id":chat.id}))
            .await
            .unwrap();
        rpc("prompt.submit", json!({"session_id":chat.id,"text":text}))
            .await
            .unwrap();
        // The bot holds the member's PHY lease while the group stages its first import.
        await_capture_marker(chat, 0, |marker| marker.receipt.is_some()).await;
    }
    if legacy_settled_receipt {
        // Recreate the durable state an older gateway left on the first group turn.
        {
            let session = shared.session(&group.id).await.unwrap();
            let mut view = lock(&session.view);
            let mut authority = view.authority.clone();
            let first = authority.receipts.front_mut().unwrap().capture.as_mut().unwrap();
            assert!(first.receipt.is_some() && !first.settled);
            first.settled = true;
            authority.persist(&session.writer, None).unwrap();
            view.authority = authority;
        }
        // The worker has moved past the old receipt and committed to staging its suffix.
        await_capture_marker(&group, 1, |marker| marker.staging).await;
    }
    release_bot.send(()).unwrap();
    let bot_source = await_capture(&bot, 1).await;
    let group_source = await_capture(&group, 2).await;
    assert_eq!(bot_source.owner, bot_rel);
    assert_eq!(group_source.owner, group_rel);

    for (chat, source, text) in [(&bot, &bot_source, bot_text), (&group, &group_source, group_text)] {
        let exact = rpc(
            "plugins.memory.source_read",
            json!({"session_id":chat.id,"admission_id":source.first_admission}),
        )
        .await
        .unwrap();
        assert!(
            exact[0]["archive"]["content"]
                .as_str()
                .is_some_and(|content| content.starts_with(text))
        );
    }

    let group_archive_params = json!({"session_id":group.id,"query":group_text,"include_related":true});
    let group_archive = rpc("plugins.memory.archive_search", group_archive_params.clone()).await.unwrap();
    assert!(
        group_archive["hits"].as_array().unwrap().iter().any(|hit| {
            hit["text"].as_str().is_some_and(|text| text.contains(group_text) && !text.contains(bot_text))
        })
    );
    assert_eq!(
        rpc("plugins.memory.archive_search", json!({"session_id":general.id,"query":group_text}))
            .await.unwrap_err().code,
        4403
    );

    let group_read = |source_head, message: &str| GovernedRelOperation::ReadCopiedSource {
        source_identity: group_route.source_identity(),
        conversation: group.id.clone(),
        source_head,
        start_message: message.into(),
        end_message: message.into(),
    };
    let group_first = &group_source.first_message;
    let group_last = &group_source.last_message;
    assert!(
        probe(group_target, group_read(group_source.head, group_last))
            .await
            .is_array()
    );

    let group_assignment = Assignment {
        member,
        role,
        scope: group_scope,
    };
    save(vec![PolicyChange::RevokeAssignment(group_assignment)]);
    let group_source_params =
        json!({"session_id":group.id,"admission_id":group_source.first_admission});
    assert_eq!(
        rpc("plugins.memory.source_read", group_source_params.clone())
            .await
            .unwrap_err()
            .code,
        4403
    );
    assert_eq!(
        rpc("plugins.memory.archive_search", group_archive_params.clone())
            .await.unwrap_err().code,
        4403
    );
    let bot_source_params = json!({"session_id":bot.id,"admission_id":bot_source.first_admission});
    let surviving_bot = rpc("plugins.memory.source_read", bot_source_params.clone())
        .await
        .unwrap();
    assert_eq!(surviving_bot[0]["archive"]["content"], bot_text);
    save(vec![PolicyChange::AssignRole(group_assignment)]);

    let params = json!({"session_id":group.id});
    rpc("session.close", params.clone()).await.unwrap();
    rpc("catalog.session.set", json!({"session_id":group.id,"archived":true})).await.unwrap();
    let archived = rpc("plugins.memory.archive_search", group_archive_params.clone()).await.unwrap();
    assert!(archived["hits"].as_array().unwrap().iter().any(|hit| {
        hit["text"].as_str().is_some_and(|text| text.contains(group_text))
    }));
    rpc("catalog.session.set", json!({"session_id":group.id,"archived":false})).await.unwrap();
    let snapshot = rpc("session.resume", params.clone()).await.unwrap();
    let rewind = json!({
        "session_id":group.id, "operation":"rewind", "request_id":"fixture-group-rewind",
        "expected_revision":snapshot["revision"], "expected_generation":snapshot["execution_generation"],
        "payload":{"keep_turns":1},
    });
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let rewound = rpc("session.mutate", rewind.clone()).await.unwrap();
            assert_eq!(rewound["kept_turns"], 1);
            if rewound["memory_synced"] == true {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("protected rewind journal should be acknowledged");
    let prior = rpc("plugins.memory.source_read", group_source_params.clone())
        .await
        .unwrap();
    let rewound_head = serde_json::from_value(prior[0]["source"]["source_sha256"].clone()).unwrap();
    assert_ne!(rewound_head, group_source.head);
    assert!(
        prior[0]["archive"]["content"]
            .as_str()
            .is_some_and(|content| content.starts_with(group_text))
    );
    assert!(
        probe(group_target, group_read(rewound_head, group_last))
            .await
            .is_null()
    );

    rpc("session.close", params.clone()).await.unwrap();
    rpc(
        "catalog.session.set",
        json!({"session_id":group.id,"archived":true}),
    )
    .await
    .unwrap();
    assert_eq!(
        rpc("plugins.memory.source_read", group_source_params.clone()).await.unwrap(),
        prior,
    );
    let deleted = rpc("catalog.session.delete", params).await.unwrap();
    assert_eq!(
        rpc("plugins.memory.archive_search", group_archive_params)
            .await.unwrap_err().code,
        4403
    );
    assert_eq!(deleted["deleted"], true);
    tokio::time::timeout(Duration::from_secs(10), async {
        while shared
            .library
            .pending_memory_deletions()
            .unwrap()
            .contains(&group.id)
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("protected deletion journal should be acknowledged");
    assert!(
        probe(group_target, group_read(rewound_head, group_first))
            .await
            .is_null()
    );
    assert!(shared.library.session(&group.id).is_err());
    assert!(rpc("plugins.memory.source_read", group_source_params).await.is_err());
    let surviving_bot = rpc("plugins.memory.source_read", bot_source_params)
        .await
        .unwrap();
    assert_eq!(surviving_bot[0]["archive"]["content"], bot_text);

    tokio::task::spawn_blocking(move || {
        // Finish the bounded fixture listener with harmless checks of the still admitted session.
        for _ in 0..SERVICE_REQUESTS {
            if service_client.current_revision(&core).is_err() {
                break;
            }
        }
        service.join().unwrap();
    })
    .await
    .unwrap();
    save(vec![PolicyChange::RevokeMember { member }]);
    assert!(!shared.auth.verified_login_is_live(&login));
    assert!(
        shared
            .check_protected(&bot_route, &login, Permission::CaptureTurn)
            .is_err()
    );
    gateway.shutdown().await.unwrap();
    provider.abort();
    model.abort();
}

struct CapturedSource {
    owner: RelOwnerId,
    first_admission: String,
    first_message: String,
    last_message: String,
    head: [u8; 32],
}

async fn await_capture_marker(
    summary: &SessionSummary,
    index: usize,
    ready: impl Fn(&PendingMemoryCapture) -> bool,
) {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(record) = memory_capture::read_committed(summary).unwrap()
                && let Some(authority) = record.authority
                && authority.receipts.get(index)
                    .and_then(|receipt| receipt.capture.as_ref())
                    .is_some_and(&ready)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("capture did not reach the expected staging state");
}

async fn await_capture(summary: &SessionSummary, count: usize) -> CapturedSource {
    // Allow an in-flight governed IPC request its reply window on slower runners.
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            if let Some(record) = memory_capture::read_committed(summary).unwrap()
                && let Some(authority) = record.authority
                && authority.receipts.len() == count
                && authority.receipts.iter().all(|receipt| {
                    receipt.status == "terminal"
                        && receipt
                            .capture
                            .as_ref()
                            .is_some_and(|capture| capture.settled)
                })
            {
                let first = authority
                    .receipts
                    .front()
                    .unwrap()
                    .capture
                    .as_ref()
                    .unwrap();
                let last = authority.receipts.back().unwrap().capture.as_ref().unwrap();
                let turn = &record.history.turns[first.turn_index];
                let row = first
                    .verified_rows(turn)
                    .unwrap()
                    .into_iter()
                    .next()
                    .unwrap();
                let receipt = last.receipt.as_ref().unwrap();
                let last_message = last
                    .verified_rows(&record.history.turns[last.turn_index])
                    .unwrap()
                    .pop()
                    .unwrap()
                    .message_uid;
                return CapturedSource {
                    owner: last.binding.rel_id.parse().unwrap(),
                    first_admission: first.admission_id.clone(),
                    first_message: row.message_uid,
                    last_message,
                    head: receipt.source_sha256,
                };
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        let receipts = memory_capture::read_committed(summary)
            .unwrap()
            .and_then(|record| record.authority)
            .map(|authority| {
                authority
                    .receipts
                    .into_iter()
                    .map(|receipt| {
                        let capture = receipt
                            .capture
                            .map(|capture| (capture.staging, capture.settled));
                        (receipt.status, receipt.outcome, capture)
                    })
                    .collect::<Vec<_>>()
            });
        panic!(
            "Mercury did not settle {count} capture receipts for {}: {receipts:?}",
            summary.id
        );
    })
}

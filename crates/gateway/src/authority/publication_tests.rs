use super::*;

#[test]
fn queued_route_survives_a_model_edit_and_rejects_a_replaced_endpoint() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        model: "current-model".into(),
        base_url: "http://127.0.0.1:12345/v1".into(),
        api_key: "first-fixture-key".into(),
        ..Default::default()
    };
    let mut receipt: Receipt = serde_json::from_value(json!({
        "id":"pending","input_id":"once","text":"work","attachments":[],
        "model":"admitted-model","options":GenerationOptions::default(),
        "sequence":1,"generation":0,"status":"queued","outcome":null,
        "result":null,"turn_index":null,"admitted_ns":1,
    })).unwrap();
    receipt.admitted_endpoint = Some(provider_catalog::ModelEndpoint::new(None, &config).unwrap());
    let restored: Receipt = serde_json::from_value(serde_json::to_value(&receipt).unwrap()).unwrap();
    assert_eq!(restored.bound_route(dir.path(), config.clone()).unwrap().config.model, "admitted-model");
    let mut changed = config.clone();
    changed.api_key = "different-fixture-key".into();
    assert!(restored.bound_route(dir.path(), changed).is_err());
    config.base_url = "http://127.0.0.1:23456/v1".into();
    assert!(restored.bound_route(dir.path(), config.clone()).is_err());

    receipt.admitted_endpoint = None;
    receipt.options.provider_group = Some("work".into());
    assert!(receipt.bound_route(dir.path(), config).is_err());
}

#[test]
fn legacy_receipt_retry_identity_survives_edits() {
    let legacy = json!({"id":"a", "input_id":"once", "text":"original", "attachments":[],
        "model":"model", "options":GenerationOptions::default(), "sequence":1, "generation":0,
        "status":"queued", "outcome":null, "result":null, "turn_index":null, "admitted_ns":1});
    let mut receipt: Receipt = serde_json::from_value(legacy).unwrap();
    let original = receipt.clone();
    assert!(receipt.matches_submission(&original));
    let mut changed = original.clone();
    changed.text = "other".into();
    assert!(!receipt.matches_submission(&changed));
    changed = original.clone();
    changed.unattended = true;
    assert!(!receipt.matches_submission(&changed));
    changed = original.clone();
    changed.attachments.push(serde_json::from_value(json!({"name":"a", "digest":"abc", "media_type":"text/plain", "bytes":1})).unwrap());
    assert!(!receipt.matches_submission(&changed));
    receipt.replace_queued_text("first edit");
    receipt.replace_queued_text("second edit");
    let persisted = serde_json::to_value(&receipt).unwrap();
    let recovered: Receipt = serde_json::from_value(persisted).unwrap();
    assert!(recovered.matches_submission(&original));
    changed = original.clone();
    changed.text = "second edit".into();
    assert!(!recovered.matches_submission(&changed));
    changed = original.clone();
    changed.unattended = true;
    assert!(!recovered.matches_submission(&changed));
    changed = original.clone();
    changed.attachments.push(serde_json::from_value(json!({"name":"a", "digest":"abc", "media_type":"text/plain", "bytes":1})).unwrap());
    assert!(!recovered.matches_submission(&changed));
    let mut rewound = recovered;
    rewound.attachments = changed.attachments.clone();
    rewound.redact_rewound_payload().unwrap();
    assert!(rewound.text.is_empty() && rewound.attachments.is_empty());
    let rewound: Receipt = serde_json::from_value(serde_json::to_value(rewound).unwrap()).unwrap();
    assert!(rewound.matches_submission(&changed));
    assert!(!rewound.matches_submission(&original));
}
#[tokio::test]
async fn selected_model_admission_is_fenced_and_retryable() {
    let requests = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let captured = requests.clone();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().route("/v1/chat/completions", axum::routing::post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                lock(&captured).push(body);
                ([(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            }
        }))).await.unwrap();
    });
    let directory = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(directory.path(), Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("http://{address}/v1"), model: "first".into(), api_key: String::new(),
    })).await.unwrap();
    let peer = Peer { id: "settings-client".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
    let created = gateway.shared.create(&json!({"source":"gui"}), &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    let sid = created["session_id"].as_str().unwrap();
    let session = gateway.shared.session(sid).await.unwrap_or_else(|e| panic!("{}", e.message));
    peer.subscribe(&session, sid);
    let before = gateway.shared.snapshot(&session, &peer, false);
    let changed = gateway.shared.mutate(&json!({"session_id":sid,"operation":"model","request_id":"select-second",
        "expected_revision":before["revision"],"expected_generation":before["execution_generation"],
        "payload":{"model":"second","generation_options":{"temperature":0.4,"reasoning_effort":"high"}}}), &peer, true)
        .await.unwrap_or_else(|e| panic!("{}", e.message));
    let mut prompt = json!({"session_id":sid,"text":"Use the selected settings.","submission_id":"selected-once",
        "expected_instance_id":gateway.shared.instance_id,"expected_revision":before["revision"],
        "expected_generation":before["execution_generation"]});
    let stale = gateway.shared.submit(&prompt, &peer).await.err().unwrap();
    assert_eq!(stale.data["reason"], "revision_conflict");
    prompt["expected_revision"] = changed["revision"].clone();
    prompt["expected_instance_id"] = json!("another-owner");
    let stale = gateway.shared.submit(&prompt, &peer).await.err().unwrap();
    assert_eq!(stale.data["reason"], "owner_changed");
    assert!(lock(&session.view).authority.receipts.is_empty());
    prompt["expected_instance_id"] = json!(gateway.shared.instance_id);
    let receipt = gateway.shared.submit(&prompt, &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    tokio::time::timeout(Duration::from_secs(10), async {
        while lock(&session.view).running { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.unwrap();
    prompt["expected_instance_id"] = json!("previous-owner");
    gateway.shared.admission_paused.cancel();
    let retry = gateway.shared.submit(&prompt, &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
    assert_eq!(retry["admission_id"], receipt["admission_id"]);
    prompt["submission_id"] = json!("new-during-drain");
    let rejected = gateway.shared.submit(&prompt, &peer).await.err().unwrap();
    assert_eq!(rejected.data["reason"], "owner_draining");
    assert_eq!(lock(&session.view).authority.receipts.len(), 1);
    assert_eq!(lock(&session.view).history.turns.len(), 1);
    {
        let sent = lock(&requests);
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["model"], "second");
        assert_eq!(sent[0]["temperature"], 0.4);
        assert_eq!(sent[0]["reasoning_effort"], "high");
    }
    gateway.shutdown().await.unwrap(); server.abort();
}
#[tokio::test]
async fn a_resumed_import_sends_the_remapped_workspace_and_original_attachment() {
    use base64::Engine as _;

    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("source");
    let missing = root.path().join("retired-workspace");
    let workspace = root.path().join("replacement-workspace");
    std::fs::create_dir_all(source.join("attachments")).unwrap();
    std::fs::create_dir(&workspace).unwrap();
    std::fs::write(workspace.join(".hermes.md"), "Use the resumed project instructions.").unwrap();
    let png = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jX6kAAAAASUVORK5CYII=";
    let media = base64::engine::general_purpose::STANDARD.decode(png).unwrap();
    std::fs::write(source.join("attachments/pixel.png"), &media).unwrap();
    let db = rusqlite::Connection::open(source.join("state.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE sessions(id TEXT PRIMARY KEY, source TEXT, started_at REAL, cwd TEXT);
         CREATE TABLE messages(id INTEGER PRIMARY KEY, session_id TEXT, role TEXT, content TEXT, timestamp REAL);
         INSERT INTO messages VALUES (1,'imported','user','Read @file:attachments/pixel.png',2),
             (2,'imported','assistant','Prior answer',3);",
    ).unwrap();
    db.execute("INSERT INTO sessions VALUES ('imported','cli',1,?1)", [missing.to_str().unwrap()]).unwrap();
    drop(db);

    let library = Library::open(root.path().join("native")).unwrap();
    let reviewed = hermes_library::preview_hermes_profile(&source).unwrap();
    let remaps = std::collections::BTreeMap::from([(missing, workspace)]);
    let imported = library.import_hermes_profile_with_workspaces(&source, &reviewed, &remaps).unwrap();
    assert!(imported.pending.iter().all(|item| item.kind != hermes_library::PreviewKind::Attachment));
    let sid = &imported.conversations[0].session.id;

    let requests = Arc::new(StdMutex::new(Vec::<Value>::new()));
    let captured = requests.clone();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = axum::Router::new().route("/v1/chat/completions", axum::routing::post(move |Json(body): Json<Value>| {
            let captured = captured.clone();
            async move {
                lock(&captured).push(body);
                ([(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"continued\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            }
        }));
        axum::serve(listener, app).await.unwrap();
    });
    let gateway = Gateway::start(GatewayConfig::new(library.root(), Config {
        base_url: format!("http://{address}/v1"), model: "fixture".into(), api_key: String::new(),
        ..Default::default()
    })).await.unwrap();
    let session = gateway.shared.session(sid).await.unwrap_or_else(|e| panic!("{}", e.message));
    gateway.shared.submit_background(session.clone(), "Continue the project.".into(), "resume-import".into(), false, false)
        .await.unwrap_or_else(|e| panic!("{}", e.message));
    tokio::time::timeout(Duration::from_secs(20), async {
        while lock(&session.view).running { tokio::time::sleep(Duration::from_millis(10)).await; }
    }).await.unwrap();
    {
        let requests = lock(&requests);
        assert_eq!(requests.len(), 1);
        let body = requests[0]["messages"].to_string();
        assert!(body.contains("Use the resumed project instructions."));
        assert!(body.contains("Prior answer"));
        assert!(body.contains(&format!("data:image/png;base64,{png}")));
    }
    gateway.shutdown().await.unwrap();
    server.abort();

    let repeated = library.import_hermes_profile_with_workspaces(&source, &reviewed, &remaps).unwrap();
    assert_eq!(&repeated.conversations[0].session.id, sid);
    let directory = library.session_dir(sid).unwrap();
    let (history, _) = hermes_engine::read_conversation(&directory).unwrap();
    assert_eq!(history.turns.len(), 2);
    assert_eq!(history.turns[0].attachments.len(), 1);
    assert_eq!(history.turns[0].attachments[0].data(&directory).unwrap(), media);
    assert_eq!(history.turns[1].prompt, "Continue the project.");
}

#[tokio::test]
async fn legacy_parked_group_expands_atomically_at_resume() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let library = Library::open(dir.path()).unwrap();
    let ada = library.create_bot("Ada", "", "", "").unwrap();
    let grace = library.create_bot("Grace", "", "", "").unwrap();
    let group = library.create_group("Review", &[ada.name, grace.name]).unwrap();
    let chat = library.group_chat(&group.id).unwrap();
    std::fs::write(chat.directory.join("queued-prompts.json"), serde_json::to_vec(&json!({"entries":[{"id":2,"text":"legacy","attachments":[]}],"in_flight":{"entry":{"id":1,"text":"uncertain","attachments":[]},"turn_index":0}})).unwrap()).unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    let id = lock(&session.view).authority.receipts[1].id.clone();
    let peer = Peer { id: "legacy-test".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
    peer.subscribe(&session, &chat.id);
    library.delete_bot("grace").unwrap();
    // A group saved by an earlier version can still name a bot that is gone.
    let groups = dir.path().join("groups.json");
    let mut saved: Value = serde_json::from_slice(&std::fs::read(&groups).unwrap()).unwrap();
    saved["groups"][0]["members"] = json!(["ada", "grace"]);
    std::fs::write(&groups, serde_json::to_vec(&saved).unwrap()).unwrap();
    assert!(gateway.shared.resume_parked(&json!({"session_id":chat.id,"admission_id":id}), &peer).await.is_err());
    assert_eq!(lock(&session.view).authority.receipts[1].status, "parked");
    assert_eq!(lock(&session.view).authority.receipts.len(), 2);
    library.create_bot("Grace", "", "", "").unwrap();
    let result = gateway.shared.resume_parked(&json!({"session_id":chat.id,"admission_id":id}), &peer).await.unwrap();
    assert_eq!(result["admission_id"], id);
    {
        let view = lock(&session.view);
        assert_eq!(view.authority.receipts.len(), 3);
        assert_eq!(view.authority.receipts[0].status, "unknown");
        assert_eq!(view.authority.receipts[1].id, id);
        assert_eq!(view.authority.receipts[1].group.as_ref().unwrap().name, "ada");
        assert_eq!(view.authority.receipts[2].group.as_ref().unwrap().name, "grace");
        assert_eq!(view.authority.receipts[2].group.as_ref().unwrap().round, id);
        assert!(view.history.turns.is_empty());
    }
    drop(session);
    gateway.shutdown().await.unwrap();
}
#[tokio::test]
async fn revoked_group_admission_publishes_its_parked_queue_state() {
    use reliquary_governance::{
        Assignment, MemberId, MembershipSource, Permission, PolicyChange, PolicyMutation,
        RequestId, RoleDefinition, RoleId, ScopeDefinition, ScopeKind, VerifiedIdentity,
    };

    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("agent-settings.json"), r#"{"memory_provider":"off"}"#).unwrap();
    let mut config = GatewayConfig::new(home.path(), Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "fixture".into(),
        api_key: "fixture".into(),
        ..Default::default()
    });
    config.teams_plugin = Some(stock_plugins::TEST_TEAMS);
    let gateway = Gateway::start(config).await.unwrap();
    let shared = &gateway.shared;
    let ada = shared.library.create_bot("Ada", "", "", "").unwrap();
    let grace = shared.library.create_bot("Grace", "", "", "").unwrap();
    let group = shared.library.create_group("Review", &[ada.name, grace.name]).unwrap();
    let chat = shared.library.group_chat(&group.id).unwrap();
    // Recover a real parked queue head so the member's round cannot start
    // until the owner removes the blocker after withdrawing the grant.
    fs::write(chat.directory.join("queued-prompts.json"),
        r#"{"entries":[{"id":1,"text":"blocked","attachments":[]}],"in_flight":null}"#).unwrap();
    let live = shared.session(&chat.id).await.unwrap();
    let owner = Peer {
        id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true,
        local_native: true, provider_admin: true, verified_identity: None, member: None,
        principal: None, allow_unattached: false,
    };
    owner.subscribe(&live, &chat.id);
    let before = shared.resume(&json!({"session_id":chat.id}), &owner).await.unwrap();
    let blocker = &before["pending"][0];
    assert_eq!(blocker["status"], "parked");

    let identity = auth::mercury::VerifiedIdentity {
        issuer: "https://accounts.google.com".into(), subject: "group-member-fixture".into(),
    };
    let catalog = shared.auth.teams.initialize(&identity.issuer,
        VerifiedIdentity::from_verified_claims(&identity.issuer, "owner-fixture")).unwrap();
    let recovery = catalog.trusted_recovery_actor().unwrap();
    let scope = teams::resource_scope(catalog.profile(), ScopeKind::Group, &group.id);
    let assignment = Assignment { member: MemberId::new(), role: RoleId::new(), scope };
    let change = |changes| catalog.apply(&recovery, &PolicyMutation {
        request_id: RequestId::new(), expected_revision: catalog.revision().unwrap(), changes,
    }).unwrap();
    change(vec![
        PolicyChange::AddMember {
            member: assignment.member, source: MembershipSource::Teams, identity: identity.policy_binding(),
        },
        PolicyChange::SetScope {
            scope, definition: ScopeDefinition { name: group.name, kind: ScopeKind::Group, rels: Default::default() },
        },
        PolicyChange::CreateRole {
            role: assignment.role, definition: RoleDefinition {
                name: "Group participant".into(), tier: 0, permissions: [Permission::Access].into(),
                scopes: [scope].into(),
            },
        },
        PolicyChange::AssignRole(assignment),
        PolicyChange::SetTeamsEnabled(true),
    ]);
    let actor = shared.auth.teams.admit(&identity.policy_binding()).unwrap();
    let member = Peer {
        id: new_id(), events: Arc::default(), stop: CancellationToken::new(), canonical: true,
        local_native: false, provider_admin: false,
        verified_identity: Some(auth::mercury::VerifiedLogin::fixture(identity)), member: Some(actor),
        principal: None, allow_unattached: false,
    };
    shared.resume(&json!({"session_id":chat.id}), &member).await.unwrap();
    let queued = shared.submit(&json!({"session_id":chat.id,"text":"Scoped review","queued":true}), &member).await.unwrap();
    assert_eq!(queued["status"], "queued");
    let round = &queued["group_round_id"];
    change(vec![PolicyChange::RevokeAssignment(assignment)]);
    shared.interrupt(&json!({"session_id":chat.id,"admission_id":blocker["admission_id"]}), &owner, true).await.unwrap();

    let parked = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let frame: Value = serde_json::from_str(&owner.events.next().await).unwrap();
            let event = &frame["params"];
            if event["type"] == "session.info"
                && event["payload"]["pending"][0]["admission_id"] == *round
                && event["payload"]["pending"][0]["status"] == "parked"
            {
                break event["payload"]["pending"][0].clone();
            }
        }
    }).await.unwrap();
    let snapshot = shared.resume(&json!({"session_id":chat.id,"group_round_id":round}), &owner).await.unwrap();
    assert_eq!(snapshot["running"], false);
    assert_eq!(snapshot["pending"], json!([parked]));
    assert_eq!(snapshot["group_round"]["status"], "parked");
    let saved = read_record(&chat.directory).unwrap();
    assert!(saved.history.turns.is_empty(), "withdrawn work wrote a transcript");
    let authority = saved.authority.unwrap();
    assert_eq!(authority.group_round(round.as_str().unwrap(), false).unwrap().status, "parked");
    drop(live);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn producer_result_is_committed_once_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let config = || Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config())).await.unwrap();
    let chat = gateway.shared.library.create_session(None, None).unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    let turn = hermes_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "scheduled".into(), model: "fixture".into(), entries: vec![hermes_engine::Entry::Assistant { continuation: None, text: "done".into(), calls: vec![] }], status: hermes_engine::Status::Complete };
    assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &turn, || Ok(())).unwrap());
    assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &turn, || Ok(())).unwrap());
    assert_eq!(lock(&session.view).history.turns.len(), 1);
    drop(session);
    gateway.shutdown().await.unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config())).await.unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &turn, || Ok(())).unwrap());
    assert_eq!(lock(&session.view).history.turns.len(), 1);
    let mut changed = turn; changed.prompt = "different".into();
    assert!(gateway.shared.try_publish_background_turn(&session, "run-1", &changed, || Ok(())).is_err());
    drop(session);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn publishing_a_routine_result_never_waits_for_settings_under_the_view() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config { kind: Default::default(), commandcode_env_zdr: None, cliproxyapi: None, base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let chat = gateway.shared.library.create_session(None, None).unwrap();
    let session = gateway.shared.session(&chat.id).await.unwrap();
    let turn = hermes_engine::Turn { message_times: vec![], context: String::new(), attachments: vec![], prompt: "scheduled".into(), model: "fixture".into(), entries: vec![hermes_engine::Entry::Assistant { continuation: None, text: "done".into(), calls: vec![] }], status: hermes_engine::Status::Complete };
    // A session read holds settings while waiting for view, so publication must not
    // need settings after it has taken view.
    let settings = lock(&session.settings);
    let shared = gateway.shared.clone();
    let live = session.clone();
    let (sent, wait) = std::sync::mpsc::channel();
    let (begun, running) = std::sync::mpsc::channel();
    let publish = std::thread::spawn(move || {
        let _ = begun.send(());
        let result = shared.try_publish_background_turn(&live, "run-1", &turn, || Ok(()));
        let _ = sent.send(result.is_ok());
    });
    running.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(300));
    // While publication waits for settings it must not hold the view: a session read
    // that already has settings would then block here and never release them.
    let view_is_free = session.view.try_lock().is_ok();
    drop(settings);
    let published = wait.recv_timeout(std::time::Duration::from_secs(5));
    publish.join().unwrap();
    assert!(view_is_free, "publication held the view while waiting for the settings lock");
    assert_eq!(published, Ok(true));
    assert_eq!(lock(&session.view).history.turns.len(), 1);
    drop(session);
    gateway.shutdown().await.unwrap();
}

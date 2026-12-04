use axum::{Json, Router, routing::post};
use hermes_engine::Config;
use hermes_gateway::{
    Gateway, GatewayConfig,
    messaging::test_support::{dispatch, set_telegram_transport, transcript},
};
use hermes_telegram::{Method, RequestFuture, Token, Transport};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::sync::Notify;

const BOT: i64 = 123456;

#[derive(Default)]
struct Telegram {
    update: Mutex<Option<Value>>,
    sends: Mutex<Vec<Value>>,
    message_sent: Notify,
}

impl Transport for Telegram {
    fn request<'a>(&'a self, _: &'a Token, method: Method, body: Value) -> RequestFuture<'a> {
        Box::pin(async move {
            match method {
                Method::GetMe => Ok(json!({"id":BOT,"is_bot":true,"username":"fixture_bot"})),
                Method::GetWebhookInfo => Ok(json!({"url":""})),
                Method::GetUpdates => {
                    let update = self.update.lock().unwrap().take();
                    if let Some(update) = update {
                        return Ok(update);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    Ok(json!([]))
                }
                Method::SendMessage => {
                    let chat = body["chat_id"].clone();
                    let mut sent = self.sends.lock().unwrap();
                    sent.push(body);
                    self.message_sent.notify_one();
                    Ok(json!({"message_id":1000+sent.len(),"chat":{"id":chat},"date":1234}))
                }
                _ => panic!("Unexpected Telegram fixture operation"),
            }
        })
    }
}

fn identity() -> hermes_telegram::Identity {
    hermes_telegram::Identity {
        id: BOT,
        username: "fixture_bot".into(),
        name: "Fixture".into(),
    }
}

fn message(id: i64, chat: i64, text: &str) -> Value {
    json!({"update_id":id,"message":{"message_id":id,"date":1234,
        "from":{"id":chat,"is_bot":false},"chat":{"id":chat,"type":"private"},"text":text}})
}

#[tokio::test]
async fn model_options_lists_cliproxyapi_groups() {
    hermes_cliproxyapi_plugin::register();
    let app = axum::Router::new().route(
        "/v1/models",
        axum::routing::get(|| async {
            axum::Json(json!({"data":[
                {"id":"claude-fixture","owned_by":"anthropic"},
                {"id":"codex-fixture","owned_by":"openai"},
            ]}))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        base_url: format!("http://{address}"),
        model: "claude-fixture".into(),
        api_key: String::new(),
        kind: hermes_engine::ProviderKind::CliProxyApi,
        cliproxyapi: None,
    };
    let vault =
        hermes_engine::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
    let secondary = Config {
        model: "codex-fixture".into(),
        api_key: "saved-fixture-client".into(),
        ..config.clone()
    };
    vault
        .save(Some("cpa-secondary"), "Secondary", &secondary)
        .unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config))
        .await
        .unwrap();
    let options = dispatch(&gateway, "model.options", &json!({}), true)
        .await
        .unwrap();
    let provider = &options["providers"][0];
    assert_eq!(provider["name"], "CLIProxyAPI");
    assert_eq!(
        provider["models"],
        json!(["claude-fixture", "codex-fixture"])
    );
    assert_eq!(
        provider["groups"],
        json!([
            {"slug":"claude","provider":"cpa-current-claude","name":"Claude","models":["claude-fixture"]},
            {"slug":"codex","provider":"cpa-current-codex","name":"Codex","models":["codex-fixture"]},
        ])
    );
    let created = dispatch(
        &gateway,
        "session.create",
        &json!({"provider":provider["slug"]}),
        true,
    )
    .await
    .unwrap();
    assert_eq!(created["info"]["model"], "claude-fixture");
    let saved = &options["providers"][1];
    assert_eq!(saved["slug"], "cpa-secondary");
    let group = &saved["groups"][1]["provider"];
    assert_eq!(group, "cpa-secondary-codex");
    let initial_session = created["session_id"].as_str().unwrap();
    let model_edit = json!({
        "session_id":initial_session,
        "command":format!("/model codex-fixture --provider {}", group.as_str().unwrap()),
        "request_id":"slash-model-group",
        "expected_revision":created["revision"],
        "expected_generation":created["execution_generation"]
    });
    let selected = dispatch(&gateway, "slash.exec", &model_edit, true).await.unwrap();
    assert_eq!(selected["result"]["operation"], "model");
    // The in-process dispatch fixture drops its event receiver after each call.
    let resumed = dispatch(&gateway, "session.resume", &json!({"session_id":initial_session}), true)
        .await
        .unwrap();
    assert_eq!(resumed["info"]["provider"], *group);
    let retried = dispatch(&gateway, "slash.exec", &model_edit, true).await.unwrap();
    assert_eq!(selected, retried);
    let active = dispatch(
        &gateway,
        "slash.exec",
        &json!({"session_id":initial_session,"command":"/model"}),
        true,
    ).await.unwrap();
    assert_eq!(active["result"]["provider"], *group);
    let created = dispatch(&gateway, "session.create", &json!({"provider":group}), true)
        .await
        .unwrap();
    assert_eq!(created["info"]["model"], "codex-fixture");
    assert_eq!(created["info"]["provider"], *group);
    assert_eq!(
        created["info"]["generation_options"]["provider_group"],
        "codex"
    );
    assert_eq!(
        dispatch(
            &gateway,
            "session.create",
            &json!({"provider":group}),
            false
        )
        .await
        .unwrap_err(),
        4403
    );
    gateway.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn current_group_sessions_require_reselection_after_billing_key_rotation() {
    hermes_cliproxyapi_plugin::register();
    use axum::http::{HeaderMap, header};
    use hermes_engine::{
        ProviderKind,
        cliproxyapi::{BillingGateway, CliproxyApiOptions, GroupOverride},
    };
    use hermes_gateway::RunningGateway;
    use std::time::Duration;

    let calls = Arc::new(Mutex::new(Vec::new()));
    let billing = calls.clone();
    let listing = || async { Json(json!({"data":[{"id":"devin/fixture","owned_by":"cognition"}]})) };
    let app = Router::new()
        .route("/v1/models", axum::routing::get(listing))
        .route("/billing/v1/models", axum::routing::get(listing))
        .route("/billing/v1/chat/completions", post(move |headers: HeaderMap| {
            let route = match headers["authorization"].to_str().unwrap() {
                "Bearer fixture-group-before" => "original",
                "Bearer fixture-group-after" => "replacement",
                _ => panic!("unexpected billing route"),
            };
            billing.lock().unwrap().push(route);
            async {
                ([(header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            }
        }));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let start = async |group_key: &str| {
        let mut settings = CliproxyApiOptions::default();
        settings.billing = Some(BillingGateway {
            base_url: format!("{base}/billing/v1"),
            api_key: "fixture-default-billing".into(),
        });
        settings.groups.insert("devin".into(), GroupOverride {
            billing_api_key: group_key.into(), ..Default::default()
        });
        let config = Config {
            base_url: format!("{base}/v1"),
            model: "devin/fixture".into(),
            api_key: "fixture-cpa-client".into(),
            kind: ProviderKind::CliProxyApi,
            cliproxyapi: Some(Arc::new(settings)),
        };
        Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap()
    };
    let resume = async |gateway: &RunningGateway, id: &Value| {
        dispatch(gateway, "session.resume", &json!({"session_id":id}), true).await.unwrap()
    };
    let select = async |gateway: &RunningGateway, id: &Value, request_id: &str| {
        let snapshot = resume(gateway, id).await;
        dispatch(gateway, "session.mutate", &json!({
            "session_id":id, "operation":"model", "request_id":request_id,
            "expected_revision":snapshot["revision"],
            "expected_generation":snapshot["execution_generation"],
            "payload":{"provider":"cpa-current-devin","model":"devin/fixture"},
        }), true).await.unwrap()
    };
    let submit = async |gateway: &RunningGateway, id: &Value| {
        dispatch(gateway, "prompt.submit", &json!({
            "session_id":id,"text":"Reply with OK",
        }), true).await
    };
    let prompt = async |gateway: &RunningGateway, id: &Value| {
        let turn = transcript(gateway, id.as_str().unwrap()).await["turns"].as_array().unwrap().len();
        submit(gateway, id).await.unwrap();
        tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let history = transcript(gateway, id.as_str().unwrap()).await;
                let status = &history["turns"][turn]["status"];
                if matches!(status["state"].as_str(), Some("complete" | "failed" | "interrupted")) {
                    break status.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }).await.expect("turn did not finish")
    };

    let original = start("fixture-group-before").await;
    let created = dispatch(&original, "session.create", &json!({"provider":"cpa-current-devin"}), true)
        .await.unwrap()["session_id"].clone();
    let changed = dispatch(&original, "session.create", &json!({}), true)
        .await.unwrap()["session_id"].clone();
    select(&original, &changed, "choose-group").await;
    let legacy = dispatch(&original, "session.create", &json!({
        "generation_options":{"provider_group":"devin"},
    }), true).await.unwrap()["session_id"].clone();
    original.shutdown().await.unwrap();

    // Represent a session saved before current-provider scopes were persisted.
    let legacy_file = dir.path().join("sessions").join(legacy.as_str().unwrap()).join("gateway.json");
    let mut legacy_settings: Value = serde_json::from_slice(&std::fs::read(&legacy_file).unwrap()).unwrap();
    assert!(legacy_settings.as_object_mut().unwrap().remove("model_endpoint").is_some());
    std::fs::write(&legacy_file, serde_json::to_vec(&legacy_settings).unwrap()).unwrap();

    let original = start("fixture-group-before").await;
    for id in [&created, &changed] {
        let reopened = resume(&original, id).await;
        assert_eq!(reopened["info"]["provider"], "cpa-current-devin");
        assert!(reopened["info"]["credential_warning"].is_null());
        assert_eq!(prompt(&original, id).await["state"], "complete");
    }
    assert_eq!(*calls.lock().unwrap(), ["original", "original"]);
    original.shutdown().await.unwrap();

    let replacement = start("fixture-group-after").await;
    for id in [&created, &changed, &legacy] {
        let reopened = resume(&replacement, id).await;
        assert_eq!(reopened["info"]["provider"], "cpa-current-devin");
        assert_eq!(reopened["info"]["credential_warning"], "The selected provider changed. Select it again.");
        assert_eq!(submit(&replacement, id).await.unwrap_err(), 4001);
    }
    assert_eq!(*calls.lock().unwrap(), ["original", "original"]);
    select(&replacement, &created, "reselect-group").await;
    resume(&replacement, &created).await;
    assert_eq!(prompt(&replacement, &created).await["state"], "complete");
    assert_eq!(*calls.lock().unwrap(), ["original", "original", "replacement"]);
    replacement.shutdown().await.unwrap();
    server.abort();
}

#[tokio::test]
async fn cpa_command_reads_devin_health_and_quota_from_an_attached_private_session() {
    hermes_cliproxyapi_plugin::register();
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::get;
    use hermes_engine::{
        ProviderKind, cliproxyapi::CliproxyApiOptions, credentials::EndpointStore,
    };

    let listings = Arc::new(AtomicUsize::new(0));
    let probes = Arc::new(AtomicUsize::new(0));
    let list_count = listings.clone();
    let probe_count = probes.clone();
    let model_requests = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/v8/management/credentials", get(move |headers: HeaderMap| {
            assert!(matches!(headers["authorization"].to_str().unwrap(),
                "Bearer command-management-fixture" | "Bearer rotated-management-fixture"));
            list_count.fetch_add(1, Ordering::SeqCst);
            async { ([("x-cpa-version", "v8.1.8")], Json(json!({"files":[
                {"provider":"devin","status":"active","auth_index":"fixture-index","name":"private@example.test",
                    "quota":{"signals":{"daily_quota_remaining_percent":"80%"}}},
            ]}))) }
        }))
        .route("/v8/management/server/latest-version", get(|| async {
            Json(json!({"latest-version":"v8.2.0"}))
        }))
        .route("/v8/management/requests/api-call", post(move |headers: HeaderMap, Json(body): Json<Value>| {
            assert_eq!(headers["authorization"], "Bearer rotated-management-fixture");
            assert_eq!(body["auth_index"], "fixture-index");
            probe_count.fetch_add(1, Ordering::SeqCst);
            async { Json(json!({"status_code":200,"body":json!({"userStatus":{"planStatus":{
                "planInfo":{"planName":"Teams Pro"}, "dailyQuotaRemainingPercent":55, "weeklyQuotaRemainingPercent":12
            }}}).to_string()})) }
        }))
                .route("/v1/chat/completions", post(|axum::extract::State(calls): axum::extract::State<Arc<AtomicUsize>>| async move {
            calls.fetch_add(1, Ordering::SeqCst);
            StatusCode::BAD_REQUEST
        }))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .with_state(model_requests.clone());
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let proxy = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let home = TempDir::new().unwrap();
    let mut options = CliproxyApiOptions::default();
    options.management_api_key = "command-management-fixture".into();
    let config = Config {
        kind: ProviderKind::CliProxyApi,
        cliproxyapi: Some(Arc::new(options)),
        base_url: format!("http://{address}/v1"),
        model: "devin/fixture".into(),
        api_key: "command-client-fixture".into(),
    };
    let mut saved = config.clone();
    Arc::make_mut(saved.cliproxyapi.as_mut().unwrap()).management_api_key =
        "rotated-management-fixture".into();
    EndpointStore::open(&home.path().join("providers"))
        .unwrap()
        .save(None, "Devin backup", &saved)
        .unwrap();
    let gateway = Gateway::start(GatewayConfig::new(home.path(), config))
        .await
        .unwrap();
    let catalog = dispatch(&gateway, "commands.catalog", &json!({}), true)
        .await
        .unwrap();
    assert_eq!(catalog["canon"]["/cpa"], "/cpa");
    let resolved = dispatch(
        &gateway,
        "command.resolve",
        &json!({"name":"/CPA QUOTA"}),
        true,
    )
    .await
    .unwrap();
    assert_eq!(resolved["canonical"], "/cpa quota");
    assert!(catalog["plugin_commands"]["cpa"].is_string());
    let created = dispatch(&gateway, "session.create", &json!({"source":"gui"}), true)
        .await
        .unwrap();
    let id = created["session_id"]
        .as_str()
        .or_else(|| created["stored_session_id"].as_str())
        .unwrap();
    let health = dispatch(
        &gateway,
        "slash.exec",
        &json!({"session_id":id,"command":"/cpa"}),
        true,
    )
    .await
    .unwrap();
    assert!(
        health["output"]
            .as_str()
            .unwrap()
            .contains("v8.2.0 available")
    );
    let help = dispatch(
        &gateway,
        "slash.exec",
        &json!({"session_id":id,"command":"/cpa quota"}),
        true,
    )
    .await
    .unwrap();
    assert!(
        help["output"]
            .as_str()
            .unwrap()
            .contains("Use /cpa quota ENDPOINT")
    );
    assert_eq!(probes.load(Ordering::SeqCst), 0);
    let detail = dispatch(
        &gateway,
        "slash.exec",
        &json!({"session_id":id,"command":"/cpa current devin"}),
        true,
    )
    .await
    .unwrap();
    assert!(detail["output"].as_str().unwrap().contains("day 20% used"));
    assert_eq!(listings.load(Ordering::SeqCst), 2);

    let request = json!({"session_id":id,"command":"/cpa quota devin-backup devin"});
    assert_eq!(
        dispatch(&gateway, "slash.exec", &request, false)
            .await
            .unwrap_err(),
        4403
    );
    let help = dispatch(
        &gateway,
        "slash.exec",
        &json!({"session_id":id,"command":"/cpa quota"}),
        true,
    )
    .await
    .unwrap();
    assert!(
        help["output"]
            .as_str()
            .unwrap()
            .contains("Use /cpa quota ENDPOINT")
    );
    assert_eq!(probes.load(Ordering::SeqCst), 0);
    let quota = dispatch(&gateway, "slash.exec", &request, true)
        .await
        .unwrap();
    let output = quota["output"].as_str().unwrap();
    assert!(
        output.contains("teams_pro")
            && output.contains("day 45% used")
            && output.contains("wk 88% used")
    );
    assert!(!output.contains("private@example.test") && !output.contains("fixture-index"));
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    assert_eq!(model_requests.load(Ordering::SeqCst), 0);
    gateway.shutdown().await.unwrap();
    proxy.abort();
}

#[tokio::test]
async fn telegram_cpa_is_operator_only_and_uses_the_durable_command_reply_in_both_modes() {
    hermes_cliproxyapi_plugin::register();
    use hermes_engine::{
        ProviderKind, cliproxyapi::CliproxyApiOptions, credentials::EndpointStore,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    let calls = Arc::new(AtomicUsize::new(0));
    let monitor = calls.clone();
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", server.local_addr().unwrap());
    let proxy = Router::new()
        .route("/v8/management/credentials", axum::routing::get(move |headers: axum::http::HeaderMap| {
            assert_eq!(headers["authorization"], "Bearer admin-test-only");
            monitor.fetch_add(1, Ordering::SeqCst);
            async { Json(json!({"files":[{"provider":"devin","auth_index":"hidden-index","status":"active"}]})) }
        }))
        .route("/v8/management/requests/api-call", post(|Json(body): Json<Value>| async move {
            assert_eq!(body["auth_index"], "hidden-index");
            Json(json!({"status_code":200,"body":json!({"userStatus":{"planStatus":{
                "planInfo":{"planName":"Cognition Pro"},"dailyQuotaRemainingPercent":80
            }}}).to_string()}))
        }));
    let proxy = tokio::spawn(async move {
        axum::serve(server, proxy).await.unwrap();
    });
    for (agent_replies, key) in [(true, "cli"), (false, "desktop")] {
        let root = tempfile::tempdir().unwrap();
        let store = hermes_telegram::Store::new(root.path());
        store
            .save_settings(&hermes_telegram::Settings {
                version: 1,
                token: Some(
                    hermes_telegram::Token::parse("123456:abcdefghijklmnopqrstuvwxyz1234567890")
                        .unwrap(),
                ),
                allowed: [42, 43].into_iter().collect(),
                bot: Some(identity()),
                enabled: true,
                agent_replies,
                cpa_operators: [42].into_iter().collect(),
            })
            .unwrap();

        let mut cpa = CliproxyApiOptions::default();
        cpa.management_api_key = "admin-test-only".into();
        EndpointStore::open(&root.path().join("providers"))
            .unwrap()
            .save(
                Some(key),
                "Cognition",
                &Config {
                    base_url: base.clone(),
                    model: "devin/fixture".into(),
                    kind: ProviderKind::CliProxyApi,
                    api_key: "fixture-client-key".into(),
                    cliproxyapi: Some(Arc::new(cpa)),
                },
            )
            .unwrap();

        let telegram = Arc::new(Telegram::default());
        let operator = message(12, 42, "/cpa@fixture_bot quota Cognition devin");
        *telegram.update.lock().unwrap() = Some(json!([
            message(10, 43, "/cpa quota Cognition devin"),
            operator,
            operator
        ]));
        let mut config = GatewayConfig::new(
            root.path(),
            Config {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "fixture".into(),
                ..Default::default()
            },
        );
        set_telegram_transport(&mut config, telegram.clone());
        let gateway = Gateway::start(config).await.unwrap();
        let delivered = tokio::time::timeout(std::time::Duration::from_secs(8), async {
            while telegram.sends.lock().unwrap().len() < 2 {
                telegram.message_sent.notified().await;
            }
            loop {
                let status = dispatch(&gateway, "telegram.status", &json!({}), true)
                    .await
                    .unwrap();
                if status["work"]["counts"]["sent"] == 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
        })
        .await;
        if delivered.is_err() {
            let status = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                dispatch(&gateway, "telegram.status", &json!({}), true),
            )
            .await;
            panic!("{key} Telegram replies were not delivered: {status:?}");
        }
        {
            let sends = telegram.sends.lock().unwrap();
            assert_eq!(sends.len(), 2);
            let text_for = |chat| {
                sends.iter().find(|body| body["chat_id"] == chat).unwrap()["text"]
                    .as_str()
                    .unwrap()
            };
            assert!(text_for(43).contains("permission"));
            assert!(
                text_for(42).contains("cognition_pro") && text_for(42).contains("day 20% used")
            );
            assert!(!text_for(42).contains("hidden-index"));
        }
        assert!(store.route(&identity(), 42).unwrap().is_none());
        gateway.shutdown().await.unwrap();
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "only the operator probes the proxy, with a cached view on restart"
    );
    proxy.abort();
}


#[tokio::test]
async fn ambiguous_group_names_keep_distinct_structured_choices() {
    hermes_cliproxyapi_plugin::register();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let app = axum::Router::new().route("/v1/models", axum::routing::get(|| async {
        axum::Json(json!({"data":[{"id":"grok-fixture","owned_by":"xai"}]}))
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), "CPA_COLLISION_FIRST=first-key\nCPA_COLLISION_SECOND=second-key\n").unwrap();
    std::fs::write(dir.path().join("config.yaml"), format!(r#"
cliproxyapi:
  instances:
    home:
      base_url: http://{address}
      key_env: CPA_COLLISION_FIRST
      groups:
        backup-xai: {{models: [grok-fixture]}}
    home-backup:
      base_url: http://{address}
      key_env: CPA_COLLISION_SECOND
model: {{provider: cpa-home, default: grok-fixture}}
"#)).unwrap();
    let config = Config::from_profile_env(Some(dir.path()));
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let options = dispatch(&gateway, "model.options", &json!({}), true).await.unwrap();
    let handles: Vec<_> = options["providers"].as_array().unwrap().iter()
        .flat_map(|provider| provider["groups"].as_array().into_iter().flatten())
        .filter_map(|group| group["provider"].as_str())
        .collect();
    assert!(handles.contains(&"endpoint:cpa-home:backup-xai"), "{handles:?}");
    assert!(handles.contains(&"endpoint:cpa-home-backup:xai"), "{handles:?}");
    let vault = hermes_engine::credentials::EndpointStore::open(&dir.path().join("providers")).unwrap();
    let error = vault.model_route("cpa-home-backup-xai").err().expect("ambiguous group name");
    assert!(error.to_string().contains("ambiguous"), "{error}");
    assert_eq!(
        dispatch(&gateway, "model.options", &json!({"provider":"cpa-home-backup-xai"}), true).await,
        Err(4001),
    );
    for handle in ["endpoint:cpa-home:backup-xai", "endpoint:cpa-home-backup:xai"] {
        let choices = dispatch(&gateway, "model.options", &json!({"provider":handle}), true).await.unwrap();
        assert_eq!(choices["providers"][0]["models"], json!(["grok-fixture"]));
    }
    drop(gateway);
    server.abort();
}

#[tokio::test]
async fn explicit_inference_base_cannot_redirect_cpa_administration() {
    use axum::{http::HeaderMap, routing::get};
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    hermes_cliproxyapi_plugin::register();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let status_calls = Arc::new(AtomicUsize::new(0));
    let unexpected_admin = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new()
        .route("/inference/v1/models", get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer override-source-key");
            axum::Json(json!({"data":[{"id":"devin/model","owned_by":"devin"}]}))
        }))
        .route("/source/v8/management/credentials", get({
            let status_calls = status_calls.clone();
            move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer override-admin-key");
                status_calls.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"files":[{"provider":"devin","status":"active","auth_index":"fixture"}]}))
            }
        }))
        .route("/inference/v8/management/credentials", get({
            let unexpected_admin = unexpected_admin.clone();
            move || async move {
                unexpected_admin.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"files":[]}))
            }
        }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join(".env"), "CPA_OVERRIDE_SOURCE=override-source-key\nCPA_OVERRIDE_ADMIN=override-admin-key\n").unwrap();
    std::fs::write(dir.path().join("config.yaml"), format!(r#"
cliproxyapi:
  instances:
    work:
      base_url: http://{address}/source
      key_env: CPA_OVERRIDE_SOURCE
      mgmt_key_env: CPA_OVERRIDE_ADMIN
model:
  provider: cpa-work
  default: devin/model
  base_url: http://{address}/inference/v1
"#)).unwrap();
    let config = Config::from_profile_env(Some(dir.path()));
    let models = hermes_engine::models::list_catalog(config.clone(), true).await.unwrap();
    assert_eq!(models[0].id, "devin/model");
    let health = hermes_engine::models::cliproxyapi_status(config, Some("devin"), true, false).await.unwrap();
    assert!(health.contains("1 active"), "{health}");
    assert_eq!(status_calls.load(Ordering::SeqCst), 1);
    assert_eq!(unexpected_admin.load(Ordering::SeqCst), 0);
    server.abort();
}

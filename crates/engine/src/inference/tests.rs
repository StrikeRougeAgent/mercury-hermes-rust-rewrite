use super::*;
use crate::{Config, credentials::EndpointStore};
use axum::{Json, Router, http::HeaderMap, routing::post};
use serde_json::{Value, json};
use std::sync::mpsc;

async fn serve(router: Router) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    (format!("http://{address}"), task)
}

#[tokio::test]
async fn task_refresh_reloads_managed_credentials_and_surfaces_errors() {
    const FIXTURE: &str = "MERCURY_TASK_REFRESH_FIXTURE";
    if let Some(home) = std::env::var_os(FIXTURE) {
        let account = crate::accounts::provider("openai-codex").unwrap();
        assert!(!crate::accounts::status(account.id).logged_in);
        let mut task = TaskProvider::open(
            Config { base_url: account.base_url.into(), model: account.default_model.into(), ..Default::default() },
            Default::default(),
        ).await.unwrap();
        let error = task.refreshed().await.err().expect("the missing sign-in produces a refresh error");
        assert!(error.to_string().contains("Sign in"));

        std::fs::write(
            PathBuf::from(home).join("auth.json"),
            json!({"providers":{"openai-codex":{"access_token":"fixture-token"}}}).to_string(),
        ).unwrap();
        assert_eq!(crate::accounts::status(account.id), crate::accounts::Status {
            logged_in: true, source: "upstream CLI".into(),
        });
        let provider = task.refreshed().await.unwrap().expect("the new managed credential is used");
        assert_eq!(provider.config().api_key, "fixture-token");

        task.identity.model = "different-model".into();
        let error = task.refreshed().await.err().expect("a changed route requires a new binding");
        assert!(error.to_string().contains("route changed"));
        return;
    }

    let home = tempfile::tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "inference::tests::task_refresh_reloads_managed_credentials_and_surfaces_errors"])
        .env(FIXTURE, home.path())
        .env("HERMES_HOME", home.path())
        .env("MERCURY_DATA_DIR", home.path())
        .output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
}

#[tokio::test]
async fn independently_selected_targets_use_exact_saved_credentials_and_model_overrides() {
    let (chat_tx, chat_rx) = mpsc::channel();
    let (embed_tx, embed_rx) = mpsc::channel();
    let router = Router::new()
        .route(
            "/chat/v1/chat/completions",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    chat_tx.send((headers, body)).unwrap();
                    Json(json!({"choices":[{"message":{"content":"{\"accepted\":true}"}}]}))
                },
            ),
        )
        .route(
            "/embed/v1/embeddings",
            post(
                move |headers: HeaderMap, Json(body): Json<Value>| async move {
                    embed_tx.send((headers, body)).unwrap();
                    Json(json!({"model":"embedding-fixture","data":[
                        {"index":1,"embedding":[4.0,5.0,6.0]},
                        {"index":0,"embedding":[1.0,2.0,3.0]}
                    ]}))
                },
            ),
        );
    let (base, server) = serve(router).await;
    let profile = tempfile::tempdir().unwrap();
    let endpoints = EndpointStore::open(&profile.path().join("providers")).unwrap();
    endpoints
        .save(
            Some("other-at-same-scope"),
            "Different account at same scope",
            &Config {
                kind: Default::default(),
                commandcode_env_zdr: None,
                cliproxyapi: None,
                base_url: format!("{base}/chat/v1"),
                model: "other-saved-model".into(),
                api_key: "other-secret".into(),
            },
        )
        .unwrap();
    let completion = endpoints
        .save(
            Some("completion"),
            "Completion fixture",
            &Config {
                kind: Default::default(),
                commandcode_env_zdr: None,
                cliproxyapi: None,
                base_url: format!("{base}/chat/v1"),
                model: "saved-completion-model".into(),
                api_key: "completion-secret".into(),
            },
        )
        .unwrap();
    let embedding = endpoints
        .save(
            Some("embedding"),
            "Embedding fixture",
            &Config {
                kind: Default::default(),
                commandcode_env_zdr: None,
                cliproxyapi: None,
                base_url: format!("{base}/embed/v1"),
                model: "saved-embedding-model".into(),
                api_key: "embedding-secret".into(),
            },
        )
        .unwrap();
    let chat = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("{base}/unexpected/v1"),
        model: "chat-fixture".into(),
        api_key: "chat-secret".into(),
    };

    let completion_target = InferenceTarget::parse(&format!("endpoint:{}", completion.id)).unwrap();
    let embedding_target = InferenceTarget::parse(&format!("endpoint:{}", embedding.id)).unwrap();
    let completion = CompletionInference::open(
        profile.path(),
        &chat,
        &completion_target,
        Some("completion-override"),
        Some("low"),
    )
    .await
    .unwrap();
    assert_eq!(completion.route().model, "completion-override");
    assert_eq!(completion.route().provider, format!("{base}/chat/v1"));
    let embedding = EmbeddingInference::open(
        profile.path(),
        &embedding_target,
        Some("embedding-fixture"),
        3,
    )
    .await
    .unwrap();
    assert_eq!(embedding.route().model, "embedding-fixture");
    assert_eq!(embedding.route().provider, format!("{base}/embed/v1"));
    assert_eq!(embedding.dimensions(), 3);
    assert!(chat_rx.try_recv().is_err());
    assert!(embed_rx.try_recv().is_err());

    let other_profile = tempfile::tempdir().unwrap();
    assert!(
        CompletionInference::open(other_profile.path(), &chat, &completion_target, None, None)
            .await
            .is_err()
    );
    let parsed = completion
        .complete_json(
            "Return the requested object.",
            "A synthetic fixture request.",
            "fixture_result",
            &json!({"type":"object","properties":{"accepted":{"type":"boolean"}},"required":["accepted"],"additionalProperties":false}),
        )
        .await
        .unwrap();
    assert_eq!(parsed, json!({"accepted":true}));
    let vectors = embedding
        .embed(
            &[
                "first synthetic input".into(),
                "second synthetic input".into(),
            ],
            4096,
        )
        .await
        .unwrap();
    assert_eq!(vectors, vec![vec![1.0, 2.0, 3.0], vec![4.0, 5.0, 6.0]]);

    let (headers, body) = chat_rx.recv().unwrap();
    assert_eq!(headers["authorization"], "Bearer completion-secret");
    assert_eq!(
        headers["user-agent"],
        concat!("Mercury/", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(body["model"], "completion-override");
    assert_eq!(body["reasoning_effort"], "low");
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(
        body["messages"][0]["content"],
        "Return the requested object."
    );
    assert_eq!(
        body["response_format"]["json_schema"]["name"],
        "fixture_result"
    );

    let (headers, body) = embed_rx.recv().unwrap();
    assert_eq!(headers["authorization"], "Bearer embedding-secret");
    assert_eq!(
        headers["user-agent"],
        concat!("Mercury/", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(body["model"], "embedding-fixture");
    assert_eq!(
        body["input"],
        json!(["first synthetic input", "second synthetic input"])
    );
    assert_eq!(body["dimensions"], 3);

    assert!(
        embedding
            .embed(&["bounded synthetic input".into()], 16)
            .await
            .is_err()
    );
    server.abort();
}

#[tokio::test]
async fn saved_completion_becomes_stale_after_cliproxyapi_billing_key_rotation() {
    let profile = tempfile::tempdir().unwrap();
    let endpoints = EndpointStore::open(&profile.path().join("providers")).unwrap();
    let mut settings = crate::cliproxyapi::CliproxyApiOptions::default();
    settings.billing = Some(crate::cliproxyapi::BillingGateway {
        base_url: "http://127.0.0.1:8318/v1".into(),
        api_key: "original-billing-key".into(),
    });
    let mut config = Config {
        kind: crate::ProviderKind::CliProxyApi,
        base_url: "http://127.0.0.1:8317/v1".into(),
        model: "fixture-model".into(),
        api_key: "source-client-key".into(),
        commandcode_env_zdr: None,
        cliproxyapi: Some(std::sync::Arc::new(settings.clone())),
    };
    let saved = endpoints.save(None, "CLIProxyAPI", &config).unwrap();
    let target = InferenceTarget::Endpoint(saved.id.clone());
    let resolved = target.resolve(profile.path(), None, None).unwrap().config;
    let completion = CompletionInference {
        task: TaskProvider::open(resolved.clone(), Default::default()).await.unwrap(),
        home: profile.path().to_path_buf(),
        allow_fallback: false,
        primary: resolved,
        options: Default::default(),
        routing: Default::default(),
    };
    assert!(completion
        .matches_saved_endpoint(profile.path(), &saved.id, None)
        .unwrap());

    settings.billing.as_mut().unwrap().api_key = "rotated-billing-key".into();
    config.cliproxyapi = Some(std::sync::Arc::new(settings));
    endpoints.save(Some(&saved.id), &saved.name, &config).unwrap();
    assert!(!completion
        .matches_saved_endpoint(profile.path(), &saved.id, None)
        .unwrap());
}

#[tokio::test]
async fn chat_and_managed_account_targets_use_mercury_defaults_without_auth_at_bind() {
    let (tx, rx) = mpsc::channel();
    let router = Router::new().route(
        "/v1/chat/completions",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                tx.send((headers, body)).unwrap();
                Json(json!({"choices":[{"message":{"content":"{}"}}]}))
            },
        ),
    );
    let (base, server) = serve(router).await;
    let profile = tempfile::tempdir().unwrap();
    let chat = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("{base}/v1"),
        model: "chat-default".into(),
        api_key: "chat-fixture-key".into(),
    };
    let selected = InferenceTarget::parse("chat").unwrap();
    let completion = CompletionInference::open(profile.path(), &chat, &selected, None, None)
        .await
        .unwrap();
    assert_eq!(completion.route().model, "chat-default");
    assert!(completion.has_explicit_key());
    assert!(rx.try_recv().is_err());
    completion
        .complete_json("system", "input", "result", &json!({"type":"object"}))
        .await
        .unwrap();
    let (headers, body) = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("complete_json must send its request");
    assert_eq!(headers["authorization"], "Bearer chat-fixture-key");
    assert_eq!(body["model"], "chat-default");
    assert!(body.get("reasoning_effort").is_none());
    assert!(body.get("reasoning").is_none());

    assert!(
        EmbeddingInference::open(profile.path(), &selected, None, 3)
            .await
            .is_err()
    );
    for id in ["openai-codex", "qwen-oauth", "minimax-oauth", "xai-oauth"] {
        let key = format!("account:{id}");
        let account = InferenceTarget::parse(&key).unwrap();
        assert_eq!(account.key(), key);
        let expected = crate::accounts::provider(id).unwrap();
        let completion = CompletionInference::open(profile.path(), &chat, &account, None, None)
            .await
            .unwrap();
        assert_eq!(completion.route().model, expected.default_model);
        assert!(!completion.has_explicit_key(), "{id} must not inherit the chat key");
        assert_eq!(completion.route().provider, expected.base_url);
    }
    let codex = InferenceTarget::parse("account:openai-codex").unwrap();
    assert!(
        EmbeddingInference::open(profile.path(), &codex, Some("not-embeddings"), 3)
            .await
            .is_err()
    );
    assert_eq!(
        InferenceTarget::parse("account:nous").unwrap().key(),
        "account:nous"
    );
    for invalid in [
        "account:anthropic",
        "account:claude-code",
        "account:unknown",
        "endpoint:",
        "chat:",
    ] {
        assert!(InferenceTarget::parse(invalid).is_err());
    }
    server.abort();
}

#[tokio::test]
async fn a_saved_go_endpoint_route_drives_structured_inference() {
    let (tx, rx) = mpsc::channel();
    let router = Router::new().route(
        "/anthropic/v1/messages",
        post(
            move |headers: HeaderMap, Json(body): Json<Value>| async move {
                tx.send((headers, body)).unwrap();
                Json(json!({
                    "stop_reason":"end_turn",
                    "content":[{"type":"text","text":"{\"accepted\":true}"}]
                }))
            },
        ),
    );
    let (base, server) = serve(router).await;
    let profile = tempfile::tempdir().unwrap();
    let endpoints = EndpointStore::open(&profile.path().join("providers")).unwrap();
    let saved = endpoints
        .save(
            None,
            "OpenCode Go",
            &Config {
                kind: crate::ProviderKind::OpenCodeGo,
                commandcode_env_zdr: None,
                cliproxyapi: None,
                base_url: base.clone(),
                model: "claude-sonnet-5-5".into(),
                api_key: "go-fixture-key".into(),
            },
        )
        .unwrap();
    endpoints
        .set_route(
            &saved.id,
            Some(&NativeRoute {
                protocol: Some("messages".into()),
                base_url: Some(format!("{base}/anthropic/v1")),
                reasoning_field: Some("reasoning_content".into()),
                reasoning_efforts: vec!["low".into(), "high".into()],
                zdr: true,
            }),
        )
        .unwrap();

    let chat = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("{base}/unused/v1"),
        model: "unused".into(),
        api_key: String::new(),
    };
    let target = InferenceTarget::Endpoint(saved.id.clone());
    let completion = CompletionInference::with_route_options(
        profile.path(), &crate::inference::ProviderRoute::new(chat, None), &target, None, GenerationOptions::default(),
    )
    .await
    .unwrap();
    let parsed = completion
        .complete_json("system", "input", "result", &json!({"type":"object"}))
        .await
        .unwrap();
    assert_eq!(parsed["accepted"], true);
    let (headers, body) = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("complete_json must send its request");
    assert_eq!(headers["authorization"], "Bearer go-fixture-key");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert!(headers["x-opencode-session"].to_str().unwrap().starts_with("ses_"));
    assert_eq!(body["model"], "claude-sonnet-5-5");
    server.abort();
}

#[tokio::test]
async fn explicit_group_is_bound_to_completion_and_embedding_routes() {
    use crate::cliproxyapi::{BillingGateway, CliproxyApiOptions, GroupOverride};
    use std::sync::Arc;
    let home = tempfile::tempdir().unwrap();
    let mut settings = CliproxyApiOptions::default();
    settings.billing = Some(BillingGateway { base_url: "http://127.0.0.1:9001".into(), api_key: "global-key".into() });
    settings.groups.insert("team".into(), GroupOverride { billing_api_key: "team-key".into(), ..Default::default() });
    let config = Config { kind: crate::ProviderKind::CliProxyApi, base_url: "http://127.0.0.1:9000".into(), model: "model-a".into(), api_key: "source-key".into(), commandcode_env_zdr: None, cliproxyapi: Some(Arc::new(settings)) };
    EndpointStore::open(&home.path().join("providers")).unwrap().save(Some("proxy"), "Proxy", &config).unwrap();
    let target = InferenceTarget::parse("endpoint:proxy:team").unwrap();
    assert_eq!(target.key(), "endpoint:proxy:team");
    let route = target.resolve(home.path(), None, Some("model-b")).unwrap();
    assert_eq!(route.endpoint_id.as_deref(), Some("proxy"));
    assert_eq!(route.group.as_deref(), Some("team"));
    assert_eq!(route.config.model, "model-b");
    let embedding = EmbeddingInference::open(home.path(), &target, Some("model-b"), 3).await.unwrap();
    assert_eq!(embedding.task.provider.options().provider_group.as_deref(), Some("team"));
    assert!(!embedding.route().provider.contains("team-key"));
    let ungrouped = EmbeddingInference::open(home.path(), &InferenceTarget::parse("endpoint:proxy").unwrap(), Some("model-b"), 3).await.unwrap();
    assert_ne!(embedding.route().provider, ungrouped.route().provider);
}

#[test]
fn catalog_route_can_be_resolved_before_model_selection() {
    let home = tempfile::tempdir().unwrap();
    let route = ProviderRoute::new(Config {
        kind: crate::ProviderKind::CliProxyApi,
        base_url: "http://127.0.0.1:9000".into(),
        model: String::new(),
        api_key: "source-key".into(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
    }, Some("team".into()));
    let selected = InferenceTarget::Chat.resolve_catalog(home.path(), Some(&route)).unwrap();
    assert_eq!(selected.group.as_deref(), Some("team"));
    assert!(selected.config.model.is_empty());
    assert!(InferenceTarget::Chat.resolve(home.path(), Some(&route), None).is_err());
    assert_eq!(InferenceTarget::Chat.resolve(home.path(), Some(&route), Some("model"))
        .unwrap().config.model, "model");
}

#[test]
fn effective_identity_distinguishes_destinations_without_leaking_route_data() {
    let config = Config { base_url: "http://127.0.0.1:9000/private/v1".into(), model: "model".into(), api_key: "secret".into(), ..Default::default() };
    let first = Provider::new_with_options(config.clone(), Default::default()).unwrap();
    let mut other = config;
    other.base_url = "http://127.0.0.1:9001/private/v1".into();
    let second = Provider::new_with_options(other, Default::default()).unwrap();
    let first = effective_identity(&first);
    let second = effective_identity(&second);
    assert_ne!(first.provider, second.provider);
    assert!(!first.provider.contains("secret"));
    assert_eq!(first.model, "model");
}

#[tokio::test]
async fn auxiliary_completion_recovers_from_auth_and_rate_limit_within_profile_policy() {
    use crate::fallback::{FallbackProvider, ProviderRoutingPolicy, RoutingRule};
    use axum::{Json, Router, http::StatusCode, response::IntoResponse, routing::{get, post}};
    use serde_json::json;

    let profile_a = tempfile::tempdir().unwrap();
    let profile_b = tempfile::tempdir().unwrap();
    for dir in [&profile_a, &profile_b] {
        std::fs::create_dir_all(dir.path().join("providers")).unwrap();
        std::fs::write(dir.path().join("providers/.sealed-in-tests"), []).unwrap();
    }

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = Router::new()
            .route("/expired/v1/chat/completions", post(|| async {
                (StatusCode::UNAUTHORIZED, Json(json!({"error":{"message":"expired token"}}))).into_response()
            }))
            .route("/limited/v1/models", get(|| async {
                Json(json!({"data":[{"id":"m-limited","pricing":{"prompt":"0","completion":"0"}}]}))
            }))
            .route("/healthy/v1/models", get(|| async {
                Json(json!({"data":[
                    {"id":"m-healthy","pricing":{"prompt":"0","completion":"0"},
                     "capabilities":{"reasoning":{"supported":false}}},
                    {"id":"m-pretends:free","pricing":{"prompt":"1","completion":"1"}}
                ]}))
            }))
            .route("/limited/v1/chat/completions", post(|| async {
                (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error":{"message":"rate limited"}}))).into_response()
            }))
            .route("/healthy/v1/chat/completions", post(|Json(body): Json<Value>| async move {
                let model = body["model"].as_str().unwrap_or_default().to_owned();
                Json(json!({"choices":[{"message":{"content": serde_json::to_string(&json!({"ok":true,"model":model})).unwrap()}}]})).into_response()
            }));
        axum::serve(listener, app).await.unwrap();
    });

    let store_a = crate::credentials::EndpointStore::open(&profile_a.path().join("providers")).unwrap();
    let limited = store_a.save(None, "Limited", &Config { base_url: format!("http://{addr}/limited/v1"), model: "m-limited".into(), api_key: "k1".into(), ..Default::default() }).unwrap();
    let blocked = store_a.save(None, "Blocked", &Config { base_url: format!("http://{addr}/healthy/v1"), model: "m-blocked".into(), api_key: "k2".into(), ..Default::default() }).unwrap();
    let healthy = store_a.save(None, "Healthy", &Config { base_url: format!("http://{addr}/healthy/v1"), model: "m-healthy".into(), api_key: "k3".into(), ..Default::default() }).unwrap();
    let paid = store_a.save(None, "Paid", &Config { base_url: format!("http://{addr}/healthy/v1"), model: "m-pretends:free".into(), api_key: "fixture".into(), ..Default::default() }).unwrap();
    let store_b = crate::credentials::EndpointStore::open(&profile_b.path().join("providers")).unwrap();
    let other_only = store_b.save(None, "Other", &Config { base_url: format!("http://{addr}/healthy/v1"), model: "m-other".into(), api_key: "k4".into(), ..Default::default() }).unwrap();

    let routing_policy = ProviderRoutingPolicy {
        defaults: RoutingRule { ignore: vec![blocked.id.clone()], free_only: Some(true), ..Default::default() },
        ..Default::default()
    };
    let initial_fallbacks = vec![
        FallbackProvider { provider: format!("endpoint:{}", other_only.id), model: "m-other".into(), provider_group: None, api_mode: None, base_url: None },
        FallbackProvider { provider: format!("endpoint:{}", blocked.id), model: "m-blocked".into(), provider_group: None, api_mode: None, base_url: None },
        FallbackProvider { provider: format!("endpoint:{}", limited.id), model: "m-limited".into(), provider_group: None, api_mode: None, base_url: None },
        FallbackProvider { provider: format!("endpoint:{}", paid.id), model: "m-pretends:free".into(), provider_group: None, api_mode: None, base_url: None },
        FallbackProvider { provider: format!("endpoint:{}", healthy.id), model: "m-healthy".into(), provider_group: None, api_mode: None, base_url: None },
    ];
    let patch = serde_json::json!({
        "provider_routing": routing_policy,
        "fallback_providers": initial_fallbacks,
    });
    crate::settings::ProfileSettings::update(profile_a.path(), patch.as_object().unwrap()).unwrap();

    let primary = Config { base_url: format!("http://{addr}/expired/v1"), model: "m-expired".into(), api_key: "expired-key".into(), ..Default::default() };
    let inference = CompletionInference::open(profile_a.path(), &primary, &InferenceTarget::Chat, None, Some("none")).await.unwrap();
    assert_eq!(inference.classification().protocol, crate::fallback::ProtocolFamily::ChatCompletions);
    let schema = json!({"type":"object","properties":{"ok":{"type":"boolean"},"model":{"type":"string"}},"required":["ok","model"]});
    let (reply, route) = inference.complete_json_with_route("system", "hello", "probe", &schema).await.unwrap();
    assert_eq!(route.model, "m-healthy");
    assert_eq!(reply["ok"], true);
    assert_eq!(reply["model"], "m-healthy");

    let explicit = CompletionInference::open(
        profile_a.path(), &primary, &InferenceTarget::Endpoint(limited.id.clone()), None, Some("none"),
    ).await.unwrap();
    assert!(explicit.complete_json("system", "hello", "probe", &schema).await.is_err());

    // Remove the healthy fallback: exhaustion error explains why no eligible route remained.
    let reduced_patch = serde_json::json!({
        "fallback_providers": vec![
            FallbackProvider { provider: format!("endpoint:{}", other_only.id), model: "m-other".into(), provider_group: None, api_mode: None, base_url: None },
            FallbackProvider { provider: format!("endpoint:{}", blocked.id), model: "m-blocked".into(), provider_group: None, api_mode: None, base_url: None },
        ],
    });
    crate::settings::ProfileSettings::update(profile_a.path(), reduced_patch.as_object().unwrap()).unwrap();
    let err = inference.complete_json("system", "hello", "probe", &schema).await.unwrap_err().to_string();
    assert!(err.contains("No eligible fallback route remained") && err.contains("blocked by profile routing ignore list"), "{err}");
    server.abort();
}

#[test]
fn openrouter_provider_routing_applies_only_to_openrouter_hosts() {
    use crate::fallback::{ProviderRoutingPolicy, RoutingRule};
    let policy = ProviderRoutingPolicy {
        defaults: RoutingRule { sort: Some("price".into()), data_collection: Some("deny".into()), ..Default::default() },
        ..Default::default()
    };
    let options = GenerationOptions {
        openrouter_provider: policy.openrouter_provider_json("anthropic/claude-sonnet-4"),
        ..Default::default()
    };
    let or = Provider::new_with_options(
        Config { base_url: crate::OPENROUTER.into(), model: "anthropic/claude-sonnet-4".into(), api_key: "sk-or-fixture".into(), ..Default::default() },
        options.clone(),
    ).unwrap();
    let mut or_body = serde_json::json!({});
    or.apply_generation_options(&mut or_body).unwrap();
    assert_eq!(or_body["provider"]["sort"], "price");
    assert_eq!(or_body["provider"]["data_collection"], "deny");

    let portal = Provider::new_with_options(
        Config { base_url: crate::portal::INFERENCE.into(), model: "nous-auto".into(), api_key: String::new(), ..Default::default() },
        options,
    ).unwrap();
    let mut portal_body = serde_json::json!({});
    portal.apply_generation_options(&mut portal_body).unwrap();
    assert!(portal_body.get("provider").is_none(), "Nous Portal never receives OpenRouter provider routing");
}

#[tokio::test]
async fn structured_tool_fallback_recovers_before_tool_run_and_never_resets_tool_budget() {
    use axum::http::StatusCode;
    use crate::fallback::FallbackProvider;
    use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
    use tokio::net::TcpListener;

    let profile = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(profile.path().join("providers")).unwrap();
    std::fs::write(profile.path().join("providers/.sealed-in-tests"), []).unwrap();

    let calls_on_flaky = Arc::new(AtomicUsize::new(0));
    let calls_on_flaky_srv = calls_on_flaky.clone();
    let calls_on_healthy = Arc::new(AtomicUsize::new(0));
    let calls_on_healthy_srv = calls_on_healthy.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let app = Router::new()
            .route("/flaky/v1/chat/completions", post(move || {
                let n = calls_on_flaky_srv.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        (StatusCode::OK, Json(json!({
                            "choices": [{"message": {
                                "role": "assistant",
                                "content": null,
                                "tool_calls": [{"id": "tc-1", "type": "function", "function": {"name": "lookup", "arguments": "{\"q\":\"x\"}"}}]
                            }}]
                        })))
                    } else {
                        (StatusCode::TOO_MANY_REQUESTS, Json(json!({"error": {"message": "rate limited after tool"}})))
                    }
                }
            }))
            .route("/healthy/v1/chat/completions", post(move || {
                calls_on_healthy_srv.fetch_add(1, Ordering::SeqCst);
                async move {
                    (StatusCode::OK, Json(json!({
                        "choices": [{"message": {"content": "{\"ok\":true}"}}]
                    })))
                }
            }));
        axum::serve(listener, app).await.unwrap();
    });

    let store = crate::credentials::EndpointStore::open(&profile.path().join("providers")).unwrap();
    let healthy = store.save(None, "Healthy", &Config {
        base_url: format!("http://{addr}/healthy/v1"),
        model: "m-healthy".into(),
        api_key: "k-healthy".into(),
        ..Default::default()
    }).unwrap();
    let patch = serde_json::json!({
        "fallback_providers": vec![
            FallbackProvider { provider: format!("endpoint:{}", healthy.id), model: "m-healthy".into(), provider_group: None, api_mode: None, base_url: None },
        ],
    });
    crate::settings::ProfileSettings::update(profile.path(), patch.as_object().unwrap()).unwrap();

    // 1. Primary invokes the local tool once, then hits 429: fallback must NOT restart and re-invoke the tool.
    let primary = Config { base_url: format!("http://{addr}/flaky/v1"), model: "m-flaky".into(), api_key: "k1".into(), ..Default::default() };
    let inference = CompletionInference::open(profile.path(), &primary, &InferenceTarget::Chat, None, None).await.unwrap();
    let schema = json!({"type":"object","properties":{"ok":{"type":"boolean"}},"required":["ok"]});
    let tool = StructuredTool {
        name: "lookup",
        schema: &json!({"type":"object","properties":{"q":{"type":"string"}}}),
        max_results: 1,
        max_input_bytes: 1024,
    };
    let mut local_runs = 0usize;
    let err = inference.complete_json_with_tool("sys", "in", "probe", &schema, tool, &mut |_| {
        local_runs += 1;
        Ok(json!({"found": true}))
    }).await;
    assert!(err.is_err(), "mid-tool 429 must not silently restart on fallback");
    assert_eq!(local_runs, 1, "tool callback must run only once");
    assert_eq!(calls_on_healthy.load(Ordering::SeqCst), 0, "fallback must not run after local tool executed");

    // 2. Managed-account credential refresh failure (expired/missing sign-in) falls back to healthy profile route.
    let managed_primary = Config {
        base_url: "https://chatgpt.com/backend-api/codex".into(),
        model: "gpt-5.3-codex".into(),
        api_key: String::new(),
        ..Default::default()
    };
    let managed = CompletionInference::open(profile.path(), &managed_primary, &InferenceTarget::Chat, None, None).await.unwrap();
    let recovered = managed.complete_json("sys", "in", "probe", &schema).await.unwrap();
    assert_eq!(recovered["ok"], true);
    assert_eq!(calls_on_healthy.load(Ordering::SeqCst), 1);
    server.abort();
}

/// A provider bills for tokens whether or not the answer is usable.
#[tokio::test]
async fn a_meter_keeps_reported_tokens_when_the_structured_answer_is_rejected() {
    let router = Router::new()
        .route("/v1/chat/completions", post(|Json(body): Json<Value>| async move {
            let finish = if body["model"] == "cut" { "length" } else { "stop" };
            let mut reply = json!({"choices":[{"message":{"content":"{\"ok\":true}"},"finish_reason":finish}]});
            if body["model"] != "silent" {
                reply["usage"] = json!({"prompt_tokens":100,"completion_tokens":7,
                    "prompt_tokens_details":{"cached_tokens":60}});
            }
            Json(reply)
        }));
    let (base, server) = serve(router).await;
    let home = tempfile::tempdir().unwrap();
    let schema = json!({"type":"object"});
    let reported = Usage { input: 40, output: 7, cache_read: 60, cache_write: 0 };
    let chat = |model: &str| Config {
        base_url: format!("{base}/v1"), model: model.into(), api_key: "fixture".into(), ..Default::default()
    };
    for (model, accepted, expected) in [
        ("good", true, Some(reported)),
        ("cut", false, Some(reported)),
        ("silent", true, None),
    ] {
        let route = CompletionInference::open(home.path(), &chat(model), &InferenceTarget::Chat, None, None).await.unwrap();
        let meter = Meter::default();
        let result = route.complete_json_metered("system", "input", "fixture", &schema, &meter).await;
        assert_eq!(result.is_ok(), accepted, "{model}");
        assert_eq!(meter.total(), expected, "{model}");
        // A second request on the same meter adds to the first.
        let _ = route.complete_json_metered("system", "input", "fixture", &schema, &meter).await;
        assert_eq!(meter.total().map(|usage| usage.output), expected.map(|usage| usage.output * 2), "{model}");
    }

    // Only an exact endpoint and model match has a price.
    let priced = CompletionInference::open(home.path(), &chat("good"), &InferenceTarget::Chat, None, None).await.unwrap();
    assert_eq!(priced.estimate_micros(&reported), None);
    let card = json!({"prompt_cache_prices":[{"base_url":format!("{base}/v1"),"model":"good",
        "input":2.0,"output":10.0,"cache_read":0.5,"write_5m":2.5}]});
    ProfileSettings::update(home.path(), card.as_object().unwrap()).unwrap();
    assert_eq!(priced.estimate_micros(&reported), Some(40 * 2 + 7 * 10 + 30));
    let other = CompletionInference::open(home.path(), &chat("cut"), &InferenceTarget::Chat, None, None).await.unwrap();
    assert_eq!(other.estimate_micros(&reported), None);
    server.abort();
}

#[tokio::test]
async fn a_meter_reads_anthropic_and_responses_replies() {
    let router = Router::new()
        .route("/anthropic/v1/messages", post(|| async {
            Json(json!({"content":[{"type":"text","text":"{\"ok\":true}"}],"stop_reason":"max_tokens",
                "usage":{"input_tokens":11,"output_tokens":3,"cache_read_input_tokens":5,"cache_creation_input_tokens":2}}))
        }))
        .route("/openai/v1/responses", post(|| async {
            ([("content-type", "text/event-stream")], concat!(
                "data: {\"type\":\"response.output_text.delta\",\"delta\":\"{\\\"ok\\\":true}\"}\n\n",
                "data: {\"type\":\"response.completed\",\"response\":{\"usage\":{\"input_tokens\":9,\"output_tokens\":4}}}\n\n",
            ))
        }));
    let (base, server) = serve(router).await;
    let home = tempfile::tempdir().unwrap();
    for (path, wire, accepted, expected) in [
        ("anthropic/v1/messages", None, false, Usage { input: 11, output: 3, cache_read: 5, cache_write: 2 }),
        ("openai/v1", Some(crate::cliproxyapi::Wire::CodexResponses), true, Usage { input: 9, output: 4, cache_read: 0, cache_write: 0 }),
    ] {
        let config = Config { base_url: format!("{base}/{path}"), model: "fixture".into(), api_key: "fixture".into(), ..Default::default() };
        let route = ProviderRoute { wire, ..ProviderRoute::new(config, None) };
        let inference = CompletionInference::open_route(home.path(), &route, &InferenceTarget::Chat, None, None).await.unwrap();
        let meter = Meter::default();
        let result = inference.complete_json_metered("system", "input", "fixture", &json!({"type":"object"}), &meter).await;
        assert_eq!(result.is_ok(), accepted, "{path}");
        assert_eq!(meter.total(), Some(expected), "{path}");
    }
    server.abort();
}

/// The Responses stream reports the bill on its closing event, also when that event is a refusal
/// to finish.
#[tokio::test]
async fn a_meter_keeps_the_usage_of_a_responses_answer_that_was_cut_short() {
    let router = Router::new().route("/v1/responses", post(|Json(body): Json<Value>| async move {
        let used = json!({"input_tokens":9,"output_tokens":4});
        let (kind, response) = match body["model"].as_str().unwrap() {
            "cut" => ("response.incomplete", json!({"incomplete_details":{"reason":"max_output_tokens"},"usage":used})),
            "cut-silent" => ("response.incomplete", json!({"incomplete_details":{"reason":"max_output_tokens"},"usage":null})),
            "failed" => ("response.failed", json!({"error":{"code":"invalid_prompt","message":"refused"},"usage":used})),
            "empty" => ("response.completed", json!({"output":[],"usage":used})),
            _ => ("response.completed", json!({"usage":used})),
        };
        let mut events = String::new();
        if body["model"] != "empty" {
            events += &format!("data: {}\n\n", json!({"type":"response.output_text.delta","delta":"{\"ok\":true}"}));
        }
        events += &format!("data: {}\n\n", json!({"type":kind,"response":response}));
        ([("content-type", "text/event-stream")], events)
    }));
    let (base, server) = serve(router).await;
    let home = tempfile::tempdir().unwrap();
    let reported = Some(Usage { input: 9, output: 4, cache_read: 0, cache_write: 0 });
    for (model, accepted, expected) in [
        ("good", true, reported), ("cut", false, reported), ("cut-silent", false, None),
        ("failed", false, reported), ("empty", false, reported),
    ] {
        let config = Config { base_url: format!("{base}/v1"), model: model.into(), api_key: "fixture".into(), ..Default::default() };
        let route = ProviderRoute { wire: Some(crate::cliproxyapi::Wire::CodexResponses), ..ProviderRoute::new(config, None) };
        let inference = CompletionInference::open_route(home.path(), &route, &InferenceTarget::Chat, None, None).await.unwrap();
        let meter = Meter::default();
        let result = inference.complete_json_metered("system", "input", "fixture", &json!({"type":"object"}), &meter).await;
        assert_eq!(result.is_ok(), accepted, "{model}");
        assert_eq!(meter.total(), expected, "{model}: counted once");
    }
    server.abort();
}

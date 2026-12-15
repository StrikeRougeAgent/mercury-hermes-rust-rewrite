use super::*;

fn profile_config() -> Config {
    Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() }
}

#[tokio::test]
async fn the_owner_reads_and_appends_the_shared_prompt_history() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("profiles/work"), profile_config())).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    assert_eq!(call("prompt.history.list", json!({})).await.unwrap(), json!({"entries":[]}));
    call("prompt.history.add", json!({"text":"fix the tests"})).await.unwrap();
    call("prompt.history.add", json!({"text":"deploy staging"})).await.unwrap();
    call("prompt.history.add", json!({"text":"deploy staging"})).await.unwrap();
    call("prompt.history.add", json!({"text":"fix the tests"})).await.unwrap();
    assert_eq!(
        call("prompt.history.list", json!({})).await.unwrap(),
        json!({"entries":["fix the tests", "deploy staging"]})
    );
    // The file is the CLI's own format, so the CLI reads what Desktop wrote.
    let text = std::fs::read_to_string(dir.path().join("profiles/work/.hermes_history")).unwrap();
    assert!(text.starts_with("# "));
    assert!(text.contains("\n+deploy staging\n"));
    assert_eq!(text.matches("+deploy staging").count(), 1, "the repeat of the newest is not stored");
    // The profile parameter names this gateway's own profile and is accepted.
    call("prompt.history.list", json!({"profile":"work"})).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn prompt_history_refuses_a_foreign_profile_and_bad_parameters() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path().join("profiles/work"), profile_config())).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let foreign = call("prompt.history.list", json!({"profile":"elsewhere"})).await.unwrap_err();
    assert_eq!(foreign.code, 4001);
    assert_eq!(foreign.data["reason"], "unsupported_profile");
    let foreign = call("prompt.history.add", json!({"profile":"elsewhere","text":"x"})).await.unwrap_err();
    assert_eq!(foreign.code, 4001);

    for (method, params) in [
        ("prompt.history.list", json!({"limit":10})),
        ("prompt.history.add", json!({})),
        ("prompt.history.add", json!({"text":7})),
        ("prompt.history.add", json!({"text":"x","extra":true})),
    ] {
        let refused = call(method, params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{method}");
        assert_eq!(refused.data["reason"], "invalid_params");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_scoped_client_cannot_read_the_cross_chat_history() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), profile_config())).await.unwrap();
    let shared = &gateway.shared;
    let grant = SessionGrant {
        actor: "limited".into(),
        sessions: [String::from("session-a")].into(),
        operations: [SessionOperation::Submit].into(),
    };
    let scoped = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: CancellationToken::new(),
        canonical: true,
        local_native: true,
        provider_admin: false,
        verified_identity: None,
        member: None,
        principal: Some(Principal::scoped(shared.profile_id.clone(), grant)),
        allow_unattached: false,
    };
    for (method, params) in [
        ("prompt.history.list", json!({})),
        ("prompt.history.add", json!({"text":"x"})),
    ] {
        let refused = shared.dispatch(method, &params, &scoped).await.unwrap_err();
        assert_eq!(refused.code, 4403, "{method}");
        assert_eq!(refused.data["reason"], "permission_denied");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn two_owners_with_the_same_profile_name_keep_separate_histories() {
    let dir = tempfile::tempdir().unwrap();
    let first = Gateway::start(GatewayConfig::new(dir.path().join("a/profiles/work"), profile_config())).await.unwrap();
    let second = Gateway::start(GatewayConfig::new(dir.path().join("b/profiles/work"), profile_config())).await.unwrap();
    let owner = peer(true);
    first.shared.dispatch("prompt.history.add", &json!({"text":"only mine"}), &owner).await.unwrap();
    assert_eq!(
        second.shared.dispatch("prompt.history.list", &json!({}), &owner).await.unwrap(),
        json!({"entries":[]})
    );
    assert_eq!(
        first.shared.dispatch("prompt.history.list", &json!({}), &owner).await.unwrap(),
        json!({"entries":["only mine"]})
    );
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();
}

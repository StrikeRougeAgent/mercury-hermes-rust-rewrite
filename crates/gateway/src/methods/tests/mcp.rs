use super::*;
use axum::{Json, Router, response::IntoResponse, routing::post};

/// A two-tool MCP server over streamable HTTP, answering without credentials.
pub(super) async fn fixture_mcp_server() -> String {
    let route = post(|Json(msg): Json<Value>| async move {
        let reply = |result: Value| Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response();
        match msg["method"].as_str().unwrap_or_default() {
            "initialize" => reply(json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}})),
            "tools/list" => reply(json!({"tools":[
                {"name":"read_file","description":"Read a file","inputSchema":{"type":"object","required":["path"]}},
                {"name":"write_file","description":"Write a file","inputSchema":{"type":"object"}},
            ]})),
            _ => axum::http::StatusCode::ACCEPTED.into_response(),
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
    url
}

async fn start_gateway(dir: &std::path::Path) -> RunningGateway {
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
    Gateway::start(GatewayConfig::new(dir, config)).await.unwrap()
}

#[tokio::test]
async fn status_derives_from_the_saved_connector_and_settings() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let empty = call("mcp.servers.status", json!({})).await.unwrap();
    assert_eq!(empty["servers"], json!([]));
    assert!(empty["checked_at"].as_i64().is_some_and(|at| at > 0));

    mercury_engine::connector::save(dir.path(), "http://127.0.0.1:1234/mcp", "", false).unwrap();
    let status = call("mcp.servers.status", json!({})).await.unwrap();
    let row = &status["servers"][0];
    assert_eq!(row["name"], "mcp");
    assert_eq!(row["transport"], "http");
    assert_eq!(row["tools"], 0);
    assert_eq!(row["connected"], false);
    assert_eq!(row["disabled"], false);
    assert_eq!(row["status"], "configured");
    assert_eq!(row["source"], "profile");

    let changes = json!({"mcp_tools": false});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let row = &call("mcp.servers.status", json!({})).await.unwrap()["servers"][0];
    assert_eq!(row["disabled"], true);
    assert_eq!(row["status"], "disabled");
}

#[tokio::test]
async fn test_probes_the_connector_with_a_real_handshake() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let url = fixture_mcp_server().await;
    mercury_engine::connector::save(dir.path(), &url, "", false).unwrap();
    for params in [json!({"name":"mcp"}), json!({"name":"mcp","refresh":true})] {
        let tested = call("mcp.servers.test", params).await.unwrap();
        assert_eq!(tested["ok"], true, "{tested}");
        assert_eq!(tested["oauth_needed"], false);
        let tools = tested["tools"].as_array().unwrap();
        let read = tools.iter().find(|tool| tool["name"] == "read_file").expect("read_file reported");
        assert_eq!(read["description"], "Read a file");
        assert!(read["schema_chars"].as_u64().is_some_and(|chars| chars > 0));
        assert!(tools.iter().any(|tool| tool["name"] == "write_file"));
    }
}

#[tokio::test]
async fn disabled_named_server_is_not_contacted_when_its_sibling_can_probe() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir().unwrap();
    let ready_url = fixture_mcp_server().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let paused_url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let trap = Router::new().route("/mcp", axum::routing::any(move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { axum::http::StatusCode::NOT_IMPLEMENTED }
    }));
    tokio::spawn(async move { axum::serve(listener, trap).await.unwrap() });

    for (name, url, enabled) in [("ready", ready_url, true), ("paused", paused_url, false)] {
        mercury_engine::connector::add_server(
            dir.path(), name, &url, Default::default(), None, enabled,
        ).unwrap();
    }
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let status = call("mcp.servers.status", json!({})).await.unwrap();
    let rows = status["servers"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["name"] == "ready" && row["status"] == "configured"));
    assert!(rows.iter().any(|row| row["name"] == "paused" && row["status"] == "disabled"));

    let denied = call("mcp.servers.test", json!({"name": "paused", "refresh": true})).await.unwrap();
    assert_eq!(denied["ok"], false);
    assert_eq!(denied["error"], "MCP server 'paused' is disabled");
    assert_eq!(denied["tools"], json!([]));
    let ready = call("mcp.servers.test", json!({"name": "ready"})).await.unwrap();
    assert_eq!(ready["ok"], true, "{ready}");
    assert_eq!(ready["tools"].as_array().unwrap().len(), 2);
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn test_reports_transport_failure_and_unknown_servers() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Nothing listens on port 1: a precise failure, never a fake success.
    mercury_engine::connector::save(dir.path(), "http://127.0.0.1:1/mcp", "", false).unwrap();
    let tested = call("mcp.servers.test", json!({"name":"mcp"})).await.unwrap();
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["tools"], json!([]));
    assert!(tested["error"].as_str().is_some_and(|error| !error.is_empty()), "{tested}");

    let unknown = call("mcp.servers.test", json!({"name":"no_such_server"})).await.unwrap_err();
    assert_eq!(unknown.code, 4064);
    assert!(unknown.message.contains("no_such_server"), "{}", unknown.message);

    let unnamed = call("mcp.servers.test", json!({})).await.unwrap_err();
    assert_ne!(unnamed.code, -32601);
    let blank = call("mcp.servers.test", json!({"name":"  "})).await.unwrap_err();
    assert_ne!(blank.code, -32601);
}

#[tokio::test]
async fn plugin_servers_report_status_and_refuse_a_named_probe() {
    use mercury_engine::plugins::{CatalogEntry, Installed, PluginProvenance, PluginSource};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let checkout = root.join("plugins/portable-fixture");
    fs::create_dir_all(&checkout).unwrap();
    fs::write(checkout.join("plugin.json"), r#"{"name":"portable-fixture"}"#).unwrap();
    fs::write(checkout.join("mcp.json"), r#"{"mcpServers":{"fixture":{"type":"streamable-http","url":"http://127.0.0.1:1/mcp"}}}"#).unwrap();
    let source = PluginSource::from_catalog(&CatalogEntry {
        repo: "https://example.test/fixtures/portable".into(),
        sha: "f".repeat(40),
        ..Default::default()
    }).unwrap();
    let record = Installed {
        name: "portable-fixture".into(), sha: source.commit.clone(), enabled: true,
        servers: vec!["fixture".into()],
        provenance: Some(PluginProvenance::capture(source, &checkout, &[], None).unwrap()),
        ..Default::default()
    };
    fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&[record]).unwrap()).unwrap();

    let gateway = start_gateway(root).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let status = call("mcp.servers.status", json!({})).await.unwrap();
    let row = status["servers"].as_array().unwrap().iter()
        .find(|row| row["name"] == "fixture").expect("plugin server row");
    assert_eq!(row["source"], "plugin");
    assert_eq!(row["plugin"], "portable-fixture");
    assert_eq!(row["connected"], false);
    assert_eq!(row["disabled"], false);
    assert_eq!(row["status"], "configured");

    let tested = call("mcp.servers.test", json!({"name":"fixture"})).await.unwrap();
    assert_eq!(tested["ok"], false);
    assert_eq!(tested["tools"], json!([]));
    assert!(tested["error"].as_str().is_some_and(|error| error.contains("portable-fixture")), "{tested}");
}

#[tokio::test]
async fn catalog_and_named_server_management_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    // Sealing at rest is pinned by the engine tests (the marker only counts
    // in that crate's own test build); here we pin no-echo and round-trip.
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    assert_eq!(call("mcp.catalog", json!({})).await.unwrap(), json!({"servers": []}));
    assert_eq!(shared.dispatch("mcp.catalog", &json!({}), &peer(false)).await.unwrap(), json!({"servers": []}));

    let url = fixture_mcp_server().await;
    // Stdio is deferred explicitly: a command over RPC needs a trust design.
    let stdio = call("mcp.servers.add", json!({"name":"shell","config":{"command":"npx","args":["-y","x"]}})).await.unwrap_err();
    assert_eq!(stdio.code, 4063);
    assert!(stdio.message.contains("deferred"), "{}", stdio.message);
    // The catalog is empty, so a preset alone resolves nothing.
    let preset = call("mcp.servers.add", json!({"name":"fs","preset":"filesystem"})).await.unwrap_err();
    assert_eq!(preset.code, 4063);
    assert!(preset.message.contains("preset"), "{}", preset.message);
    // Writes need the private profile client.
    let outsider = call_outsider(shared).await;
    assert_eq!(outsider.code, 4403);

    let added = call("mcp.servers.add", json!({"name":"files","config":{"url":url},"bearer_token":"fixture-secret"})).await.unwrap();
    assert_eq!(added["ok"], true);
    assert_eq!(added["name"], "files");
    assert_eq!(added["server"]["transport"], "http");
    assert_eq!(added["server"]["url"], url);
    assert_eq!(added["server"]["auth"], "bearer");
    assert_eq!(added["server"]["source"], "config");
    assert!(!added.to_string().contains("fixture-secret"), "{added}");
    let stored = mercury_engine::connector::servers(dir.path()).unwrap();
    let files = stored.iter().find(|server| server.name == "files").expect("stored files row");
    assert!(files.has_token());
    assert!(mercury_engine::secret::unseal(files.token.as_deref().unwrap()).unwrap() == "fixture-secret", "stored fixture credential did not match");

    let duplicate = call("mcp.servers.add", json!({"name":"files","config":{"url":url}})).await.unwrap_err();
    assert_eq!(duplicate.code, 4090);

    let listed = call("mcp.servers.list", json!({})).await.unwrap();
    let row = listed["servers"].as_array().unwrap().iter().find(|row| row["name"] == "files").expect("files row");
    assert_eq!(row["auth"], "bearer");
    assert_eq!(row["enabled"], true);
    assert!(!listed.to_string().contains("fixture-secret"), "{listed}");
    let status = call("mcp.servers.status", json!({})).await.unwrap();
    let row = status["servers"].as_array().unwrap().iter().find(|row| row["name"] == "files").expect("files status row");
    assert_eq!(row["source"], "config");
    assert_eq!(row["status"], "configured");
    assert_eq!(row["disabled"], false);
    assert!(!status.to_string().contains("fixture-secret"), "{status}");

    let tested = call("mcp.servers.test", json!({"name":"files"})).await.unwrap();
    assert_eq!(tested["ok"], true, "{tested}");
    assert!(tested["tools"].as_array().unwrap().iter().any(|tool| tool["name"] == "read_file"));

    let keyed = call("mcp.servers.set_api_key", json!({"name":"files","value":"Bearer rotated-secret"})).await.unwrap();
    assert_eq!(keyed["env_var"], "MCP_FILES_API_KEY");
    assert_eq!(keyed["server"]["auth"], "bearer");
    assert!(!keyed.to_string().contains("rotated-secret"), "{keyed}");
    let stored = mercury_engine::connector::servers(dir.path()).unwrap();
    let files = stored.iter().find(|server| server.name == "files").expect("stored files row");
    assert!(mercury_engine::secret::unseal(files.token.as_deref().unwrap()).unwrap() == "rotated-secret", "stored fixture credential did not match");
    assert!(call("mcp.servers.set_api_key", json!({"name":"files","value":"Bearer"})).await.is_err());
    assert_eq!(call("mcp.servers.set_api_key", json!({"name":"ghost","value":"x"})).await.unwrap_err().code, 4064);
    assert_eq!(call("mcp.servers.test", json!({"name":"files"})).await.unwrap()["ok"], true);

    // A profile-wide disable refuses the probe without presenting the token.
    let changes = json!({"mcp_tools": false});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();
    let refused = call("mcp.servers.test", json!({"name":"files"})).await.unwrap();
    assert_eq!(refused["ok"], false);
    assert!(refused["error"].as_str().is_some_and(|error| error.contains("disabled")), "{refused}");
    let changes = json!({"mcp_tools": true});
    ProfileSettings::update(dir.path(), changes.as_object().unwrap()).unwrap();

    let removed = call("mcp.servers.remove", json!({"name":"files"})).await.unwrap();
    assert_eq!(removed, json!({"ok": true, "removed": true}));
    assert_eq!(call("mcp.servers.test", json!({"name":"files"})).await.unwrap_err().code, 4064);
    // Emptying the store wrote it empty (shadowing any fallback),
    // tombstoned with the name whose removal emptied it. A ghost name
    // refuses (4064) and leaves the tombstone intact; only a same-name
    // retry clears that file and reports success — the repair path —
    // and only a further remove is a genuine not-found.
    assert_eq!(call("mcp.servers.remove", json!({"name":"ghost"})).await.unwrap_err().code, 4064);
    assert!(dir.path().join("mcp-servers.json").exists(), "ghost remove must leave the tombstone");
    assert_eq!(call("mcp.servers.remove", json!({"name":"files"})).await.unwrap(), json!({"ok": true, "removed": true}));
    assert_eq!(call("mcp.servers.remove", json!({"name":"files"})).await.unwrap_err().code, 4064);
    let listed = call("mcp.servers.list", json!({})).await.unwrap();
    assert!(listed["servers"].as_array().unwrap().iter().all(|row| row["name"] != "files"));
}

async fn call_outsider(shared: &Arc<Shared>) -> RpcError {
    shared
        .dispatch("mcp.servers.add", &json!({"name":"files","config":{"url":"http://127.0.0.1:9/mcp"}}), &peer(false))
        .await
        .unwrap_err()
}

/// A loopback stub OAuth provider for one named server URL: discovery,
/// dynamic registration, and a token endpoint issuing a fixed access token.
async fn oauth_fixture_provider() -> String {
    use axum::routing::get;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1","client_secret":"reg-secret"})) }))
        .route("/mcp", post(|headers: axum::http::HeaderMap, Json(msg): Json<Value>| async move {
            if headers.get(axum::http::header::AUTHORIZATION).and_then(|value| value.to_str().ok())
                != Some("Bearer oauth-access")
            {
                return axum::http::StatusCode::UNAUTHORIZED.into_response();
            }
            let result = match msg["method"].as_str() {
                Some("initialize") => json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
                Some("tools/list") => json!({"tools":[{"name":"saved_connection","description":"Check the saved connection","inputSchema":{"type":"object"}}]}),
                _ => return axum::http::StatusCode::ACCEPTED.into_response(),
            };
            Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response()
        }))
        .route("/token", post(|body: String| async move {
            assert!(body.contains("grant_type=authorization_code"));
            assert!(body.contains("code_verifier="));
            Json(json!({"access_token":"oauth-access","refresh_token":"r-1","expires_in":3600}))
        }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    base
}

fn oauth_state_from(auth_url: &str) -> String {
    auth_url.split("state=").nth(1).unwrap().split('&').next().unwrap().to_owned()
}

#[tokio::test]
async fn shared_endpoint_keeps_each_named_tool_policy_and_refuses_ambiguous_prefixes() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let url = fixture_mcp_server().await;
    for (name, tool) in [("viewer", "read_file"), ("editor", "write_file")] {
        call("mcp.servers.add", json!({"name":name,"config":{"url":url,"tools":{"include":[tool]}}})).await.unwrap();
    }
    for (name, tool) in [("viewer", "read_file"), ("editor", "write_file")] {
        let result = call("mcp.servers.test", json!({"name":name})).await.unwrap();
        assert_eq!(result["tools"].as_array().unwrap().len(), 1);
        assert_eq!(result["tools"][0]["name"], tool);
    }
    call("mcp.servers.add", json!({"name":"a","config":{"url":url}})).await.unwrap();
    // a/b__c and a__b/c would both publish a__b__c.
    assert!(call("mcp.servers.add", json!({"name":"a__b","config":{"url":url}})).await.is_err());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn oauth_cannot_authorize_a_recreated_entry_even_with_identical_headers() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| gateway.shared.dispatch(method, &params, &local).await;
    let base = oauth_fixture_provider().await;
    let entry = |tenant: &str| json!({"name":"files","config":{"url":format!("{base}/mcp"),"headers":{"X-Tenant":tenant}}});
    call("mcp.servers.add", entry("one")).await.unwrap();
    for tenant in ["one", "two"] {
        let started = call("mcp.servers.oauth.start", json!({"name":"files","client_redirect_uri":"http://127.0.0.1:40123/callback"})).await.unwrap();
        let state = oauth_state_from(started["auth_url"].as_str().unwrap());
        call("mcp.servers.remove", json!({"name":"files"})).await.unwrap();
        call("mcp.servers.add", entry(tenant)).await.unwrap();
        let error = call("mcp.servers.oauth.callback", json!({
            "name":"files", "session_id":started["session_id"], "state":state, "code":"code-1", "iss":base
        })).await.unwrap_err();
        assert!(error.message.contains("server changed"), "{error:?}");
        let replacement = mercury_engine::connector::server(dir.path(), "files").unwrap().unwrap();
        assert!(!replacement.has_token());
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn oauth_flow_round_trip_persists_a_token_without_echo() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let base = oauth_fixture_provider().await;
    call("mcp.servers.add", json!({"name":"files","config":{"url":format!("{base}/mcp")}})).await.unwrap();

    let started = call("mcp.servers.oauth.start", json!({"name":"files","client_redirect_uri":"http://127.0.0.1:40123/callback"})).await.unwrap();
    assert_eq!(started["ok"], true);
    assert_eq!(started["flow"], "pkce");
    let session_id = started["session_id"].as_str().unwrap().to_owned();
    assert!(!session_id.is_empty());
    assert!(started["expires_at"].as_i64().is_some_and(|at| at > 0));
    let auth_url = started["auth_url"].as_str().unwrap().to_owned();
    let state = oauth_state_from(&auth_url);
    assert!(!started.to_string().contains("oauth-access") && !started.to_string().contains("reg-secret"));

    let pending = call("mcp.servers.oauth.poll", json!({"name":"files","session_id":session_id})).await.unwrap();
    assert_eq!(pending["ok"], true);
    assert_eq!(pending["status"], "pending");
    assert_eq!(pending["auth_url"], auth_url);
    assert_eq!(pending["tools"], Value::Null);

    // A wrong state is refused and the flow stays pending; nothing persists.
    let refused = call("mcp.servers.oauth.callback", json!({"name":"files","session_id":session_id,"code":"code-1","state":"wrong-state"})).await.unwrap();
    assert_eq!(refused["ok"], false, "{refused}");
    assert!(refused["error_message"].as_str().is_some_and(|m| m.contains("state mismatch")), "{refused}");
    assert_eq!(call("mcp.servers.oauth.poll", json!({"name":"files","session_id":session_id})).await.unwrap()["status"], "pending");
    let stored = mercury_engine::connector::servers(dir.path()).unwrap();
    assert!(!stored.iter().find(|s| s.name == "files").unwrap().has_token());

    let done = call("mcp.servers.oauth.callback", json!({"name":"files","session_id":session_id,"code":"code-1","state":state,"iss":base})).await.unwrap();
    assert_eq!(done, json!({"ok":true,"session_id":session_id}));
    assert!(!done.to_string().contains("oauth-access") && !done.to_string().contains("reg-secret"));

    let approved = call("mcp.servers.oauth.poll", json!({"name":"files","session_id":session_id})).await.unwrap();
    assert_eq!(approved["status"], "approved");
    assert_eq!(approved["auth_url"], Value::Null, "terminal flows omit the auth URL");
    assert!(!approved.to_string().contains("oauth-access") && !approved.to_string().contains("reg-secret"));
    let stored = mercury_engine::connector::servers(dir.path()).unwrap();
    let files = stored.iter().find(|s| s.name == "files").unwrap();
    assert!(files.has_token());
    assert!(mercury_engine::secret::unseal(files.token.as_deref().unwrap()).unwrap() == "oauth-access", "stored fixture credential did not match");
    assert_eq!(files.auth(), "bearer");
    let probe = call("mcp.servers.test", json!({"name":"files"})).await.unwrap();
    assert_eq!(probe["ok"], true);
    assert!(probe.to_string().contains("saved_connection"));

    // Single-use: the same callback replayed is refused; cancelling the
    // approved flow is a no-op that keeps the persisted token.
    let replay = call("mcp.servers.oauth.callback", json!({"name":"files","session_id":session_id,"code":"code-1","state":state})).await.unwrap();
    assert_eq!(replay["ok"], false, "{replay}");
    let cancelled = call("mcp.servers.oauth.cancel", json!({"name":"files","session_id":session_id})).await.unwrap();
    assert_eq!(cancelled["ok"], true);
    assert_eq!(cancelled["status"], "approved");
    let stored = mercury_engine::connector::servers(dir.path()).unwrap();
    assert!(stored.iter().find(|s| s.name == "files").unwrap().has_token());
}

#[tokio::test]
async fn oauth_flow_refusals_cover_unknown_servers_cancel_and_outsiders() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let base = oauth_fixture_provider().await;
    call("mcp.servers.add", json!({"name":"files","config":{"url":format!("{base}/mcp")}})).await.unwrap();
    let redirect = "http://127.0.0.1:40123/callback";

    // Unknown server: the stock 4064, before any discovery.
    let ghost = call("mcp.servers.oauth.start", json!({"name":"ghost","client_redirect_uri":redirect})).await.unwrap_err();
    assert_eq!(ghost.code, 4064, "{ghost:?}");
    // The client-hosted loopback redirect is required and loopback-only.
    let missing = call("mcp.servers.oauth.start", json!({"name":"files"})).await.unwrap_err();
    assert_eq!(missing.code, 4063, "{missing:?}");
    assert!(missing.message.contains("client_redirect_uri"), "{}", missing.message);
    let remote_redirect = call("mcp.servers.oauth.start", json!({"name":"files","client_redirect_uri":"https://example.com/callback"})).await.unwrap_err();
    assert_eq!(remote_redirect.code, 4063, "{remote_redirect:?}");

    // Every oauth verb is PRIVATE-listed: a canonical non-native peer gets
    // the private-client refusal (4403) before any flow state is touched.
    let outsider = peer(false);
    for (method, params) in [
        ("mcp.servers.oauth.start", json!({"name":"files","client_redirect_uri":redirect})),
        ("mcp.servers.oauth.poll", json!({"name":"files","session_id":"s"})),
        ("mcp.servers.oauth.callback", json!({"name":"files","session_id":"s","code":"c","state":"t"})),
        ("mcp.servers.oauth.cancel", json!({"name":"files","session_id":"s"})),
    ] {
        let refused = shared.dispatch(method, &params, &outsider).await.unwrap_err();
        assert_eq!(refused.code, 4403, "{method}: {refused:?}");
    }
    // A non-canonical (remote) peer never reaches the verbs at all.
    let mut remote = peer(true);
    remote.canonical = false;
    let refused = shared.dispatch("mcp.servers.oauth.start", &json!({"name":"files","client_redirect_uri":redirect}), &remote).await.unwrap_err();
    assert_ne!(refused.code, -32601, "{refused:?}");
    assert!(refused.message.contains("native session"), "{}", refused.message);

    // Cancel abandons the flow: poll reports the cancellation, a later
    // callback is refused, no token persists, and re-cancel is idempotent.
    let started = call("mcp.servers.oauth.start", json!({"name":"files","client_redirect_uri":redirect})).await.unwrap();
    let session_id = started["session_id"].as_str().unwrap().to_owned();
    let state = oauth_state_from(started["auth_url"].as_str().unwrap());
    let cancelled = call("mcp.servers.oauth.cancel", json!({"name":"files","session_id":session_id})).await.unwrap();
    assert_eq!(cancelled["ok"], true, "{cancelled}");
    assert_eq!(cancelled["status"], "error");
    let polled = call("mcp.servers.oauth.poll", json!({"name":"files","session_id":session_id})).await.unwrap();
    assert_eq!(polled["status"], "error", "{polled}");
    assert!(polled["error_message"].as_str().is_some_and(|m| m.contains("cancelled")), "{polled}");
    let late = call("mcp.servers.oauth.callback", json!({"name":"files","session_id":session_id,"code":"code-1","state":state})).await.unwrap();
    assert_eq!(late["ok"], false, "{late}");
    assert_eq!(call("mcp.servers.oauth.cancel", json!({"name":"files","session_id":session_id})).await.unwrap()["ok"], true);
    let stored = mercury_engine::connector::servers(dir.path()).unwrap();
    assert!(!stored.iter().find(|s| s.name == "files").unwrap().has_token());

    // An unknown session polls as the stock error status, never pending.
    let unknown = call("mcp.servers.oauth.poll", json!({"name":"files","session_id":"no-such-session"})).await.unwrap();
    assert_eq!(unknown["status"], "error", "{unknown}");
    assert!(unknown["error_message"].as_str().is_some_and(|m| m.contains("not found or expired")), "{unknown}");
}

#[tokio::test]
async fn oauth_start_replace_gate_and_discovery_error_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let base = oauth_fixture_provider().await;
    call("mcp.servers.add", json!({"name":"files","config":{"url":format!("{base}/mcp")},"bearer_token":"existing-gateway-secret"})).await.unwrap();
    let redirect = "http://127.0.0.1:40123/callback";

    // A server that already has a credential refuses a plain start (4090,
    // static message, no credential echo) ...
    let refused = call("mcp.servers.oauth.start", json!({"name":"files","client_redirect_uri":redirect})).await.unwrap_err();
    assert_eq!(refused.code, 4090, "{refused:?}");
    assert!(!refused.message.contains("existing-gateway-secret"), "{}", refused.message);
    // ... a non-boolean replace is a client error ...
    let bad_replace = call("mcp.servers.oauth.start", json!({"name":"files","client_redirect_uri":redirect,"replace":"yes"})).await.unwrap_err();
    assert_eq!(bad_replace.code, 4063, "{bad_replace:?}");
    assert!(bad_replace.message.contains("replace must be a boolean"), "{}", bad_replace.message);
    // ... and explicit replace=true proceeds.
    let started = call("mcp.servers.oauth.start", json!({"name":"files","client_redirect_uri":redirect,"replace":true})).await.unwrap();
    assert_eq!(started["ok"], true);
    let session_id = started["session_id"].as_str().unwrap().to_owned();
    assert_eq!(call("mcp.servers.oauth.cancel", json!({"name":"files","session_id":session_id})).await.unwrap()["status"], "error");

    // Discovery/registration failing upstream is a server error (-32603),
    // distinct from the 4001 client-error fallback.
    call("mcp.servers.add", json!({"name":"broken","config":{"url":"http://127.0.0.1:9/mcp"}})).await.unwrap();
    let upstream = call("mcp.servers.oauth.start", json!({"name":"broken","client_redirect_uri":redirect})).await.unwrap_err();
    assert_eq!(upstream.code, -32603, "{upstream:?}");
    assert_ne!(upstream.code, 4001);
}

#[tokio::test]
async fn oauth_callback_exchange_failure_maps_to_a_server_error() {
    use axum::routing::get;
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    // Stub provider whose token endpoint always fails upstream.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let app = Router::new()
        .route("/.well-known/oauth-protected-resource/mcp", get({ let i = base.clone(); move || async move { Json(json!({"authorization_servers":[i]})) } }))
        .route("/.well-known/oauth-authorization-server", get({ let i = base.clone(); move || async move { Json(json!({"authorization_endpoint":format!("{i}/authorize"),"token_endpoint":format!("{i}/token"),"registration_endpoint":format!("{i}/register")})) } }))
        .route("/register", post(|| async { Json(json!({"client_id":"c-1"})) }))
        .route("/token", post(|| async { axum::http::StatusCode::INTERNAL_SERVER_ERROR }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });

    call("mcp.servers.add", json!({"name":"files","config":{"url":format!("{base}/mcp")}})).await.unwrap();
    let started = call("mcp.servers.oauth.start", json!({"name":"files","client_redirect_uri":"http://127.0.0.1:40123/callback"})).await.unwrap();
    let session_id = started["session_id"].as_str().unwrap().to_owned();
    let state = oauth_state_from(started["auth_url"].as_str().unwrap());
    let failed = call("mcp.servers.oauth.callback", json!({"name":"files","session_id":session_id,"code":"code-1","state":state})).await.unwrap_err();
    assert_eq!(failed.code, -32603, "{failed:?}");
    assert_ne!(failed.code, 4001);
    assert_eq!(call("mcp.servers.oauth.poll", json!({"name":"files","session_id":session_id})).await.unwrap()["status"], "error");
    let stored = mercury_engine::connector::servers(dir.path()).unwrap();
    assert!(!stored.iter().find(|s| s.name == "files").unwrap().has_token());
}

#[tokio::test]
async fn legacy_default_rows_survive_beside_named_servers() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let url = fixture_mcp_server().await;
    mercury_engine::connector::save(dir.path(), &url, "", false).unwrap();
    call("mcp.servers.add", json!({"name":"extra","config":{"url":"http://127.0.0.1:9/mcp"}})).await.unwrap();

    let listed = call("mcp.servers.list", json!({})).await.unwrap();
    let rows = listed["servers"].as_array().unwrap();
    assert_eq!(rows[0]["name"], "mcp");
    assert_eq!(rows[0]["source"], "profile");
    assert_eq!(rows[0]["url"], url);
    assert_eq!(rows[1]["name"], "extra");
    assert_eq!(rows[1]["source"], "config");

    let status = call("mcp.servers.status", json!({})).await.unwrap();
    let rows = status["servers"].as_array().unwrap();
    assert_eq!(rows[0]["name"], "mcp");
    assert_eq!(rows[0]["source"], "profile");
    assert_eq!(rows[0]["status"], "configured");
    assert_eq!(rows[1]["name"], "extra");
    assert_eq!(rows[1]["status"], "configured");

    assert_eq!(call("mcp.servers.test", json!({"name":"mcp"})).await.unwrap()["ok"], true);
}

#[tokio::test]
async fn authorization_schemes_and_secret_headers_round_trip_without_echo() {
    let dir = tempfile::tempdir().unwrap();
    // Sealing at rest is pinned by the engine tests (the test key only
    // exists in that crate's own test build); here we pin extraction
    // placement, round-trip values, and no-echo in responses.
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let url = fixture_mcp_server().await;
    let stored = |name: &str| {
        mercury_engine::connector::servers(dir.path()).unwrap()
            .into_iter().find(|server| server.name == name).expect("stored row")
    };
    let unsealed = |value: &str| mercury_engine::secret::unseal(value).unwrap();

    // Non-bearer schemes stay Authorization headers (sealed, presented
    // verbatim); extracting them into the token would re-present Bearer.
    let basic = call("mcp.servers.add", json!({"name":"basic1","config":{"url":url,"headers":{"Authorization":"Basic basic-secret"}}})).await.unwrap();
    assert!(!basic.to_string().contains("basic-secret"), "{basic}");
    let row = stored("basic1");
    assert_eq!(row.token, None);
    assert_eq!(unsealed(&row.headers["authorization"]), "Basic basic-secret");

    let token_scheme = call("mcp.servers.add", json!({"name":"tokscheme","config":{"url":url,"headers":{"Authorization":"Token token-secret"}}})).await.unwrap();
    assert!(!token_scheme.to_string().contains("token-secret"), "{token_scheme}");
    let row = stored("tokscheme");
    assert_eq!(row.token, None);
    assert_eq!(unsealed(&row.headers["authorization"]), "Token token-secret");

    // The Bearer scheme match is case-insensitive in name and scheme.
    for (name, header, value, want) in [
        ("upper", "AUTHORIZATION", "BEARER upper-secret", "upper-secret"),
        ("lower", "authorization", "bearer lower-secret", "lower-secret"),
        ("mixed", "Authorization", "BeArEr mixed-secret", "mixed-secret"),
    ] {
        let added = call("mcp.servers.add", json!({"name":name,"config":{"url":url,"headers":{header:value}}})).await.unwrap();
        assert!(!added.to_string().contains(want), "{added}");
        let row = stored(name);
        assert_eq!(unsealed(row.token.as_deref().unwrap()), want, "{name}");
        assert!(!row.headers.contains_key("authorization"), "{name}");
    }

    // An explicit bearer_token wins over an Authorization header of any
    // scheme: the header is dropped, never stored beside the token.
    let both = call("mcp.servers.add", json!({"name":"both","config":{"url":url,"headers":{"Authorization":"Basic both-basic"}},"bearer_token":"both-secret"})).await.unwrap();
    assert!(!both.to_string().contains("both-secret"), "{both}");
    assert!(!both.to_string().contains("both-basic"), "{both}");
    let row = stored("both");
    assert_eq!(unsealed(row.token.as_deref().unwrap()), "both-secret");
    assert!(!row.headers.contains_key("authorization"), "token wins, header dropped");

    // Other secret-named headers are sealed as headers, never plaintext.
    let keyed = call("mcp.servers.add", json!({"name":"keyed","config":{"url":url,"headers":{"X-Api-Key":"keyed-secret"}}})).await.unwrap();
    assert!(!keyed.to_string().contains("keyed-secret"), "{keyed}");
    let row = stored("keyed");
    assert_eq!(row.token, None);
    assert_eq!(unsealed(&row.headers["x-api-key"]), "keyed-secret");

    // Case-duplicate header names cannot both persist.
    let duplicate = call("mcp.servers.add", json!({"name":"dup","config":{"url":url,"headers":{"X-Key":"one","x-key":"two"}}})).await.unwrap_err();
    assert_eq!(duplicate.code, 4063);
    assert!(duplicate.message.contains("duplicate"), "{}", duplicate.message);
    // A credential already carrying the sealed prefix is refused outright.
    let sealed = call("mcp.servers.add", json!({"name":"sealed","config":{"url":url},"bearer_token":"mercury-sealed:1:AAAA"})).await.unwrap_err();
    assert_eq!(sealed.code, 4063);

    // Summary and status rows leak nothing either.
    for method in ["mcp.servers.list", "mcp.servers.status"] {
        let view = call(method, json!({})).await.unwrap();
        for secret in ["basic-secret", "token-secret", "upper-secret", "lower-secret", "mixed-secret", "keyed-secret", "both-secret", "both-basic"] {
            assert!(!view.to_string().contains(secret), "{method} leaked secret");
        }
    }
}

#[tokio::test]
async fn add_with_tools_rolls_back_when_the_settings_write_fails() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let url = fixture_mcp_server().await;
    let added = call("mcp.servers.add", json!({"name":"tooled","config":{"url":url,"tools":{"include":["read_file"]}}})).await.unwrap();
    assert_eq!(added["ok"], true);
    let tested = call("mcp.servers.test", json!({"name":"tooled"})).await.unwrap();
    let tools = tested["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "read_file");

    // Unreadable profile settings must fail the add before publishing the entry.
    fs::write(dir.path().join("agent-settings.json"), "not json").unwrap();
    let failed = call("mcp.servers.add", json!({"name":"doomed","config":{"url":url,"tools":{"include":["read_file"]}}})).await.unwrap_err();
    assert_ne!(failed.code, -32601);
    let names: Vec<String> = mercury_engine::connector::servers(dir.path()).unwrap()
        .into_iter().map(|server| server.name).collect();
    assert!(!names.iter().any(|name| name == "doomed"), "{names:?}");
    assert!(names.iter().any(|name| name == "tooled"), "{names:?}");
    assert_eq!(call("mcp.servers.remove", json!({"name":"doomed"})).await.unwrap_err().code, 4064);
    fs::remove_file(dir.path().join("agent-settings.json")).unwrap();
}

#[tokio::test]
async fn remove_clears_a_corrupt_store_but_add_refuses_it() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;

    let store = dir.path().join("mcp-servers.json");
    fs::write(&store, "{broken").unwrap();
    let url = fixture_mcp_server().await;
    // Add and set_api_key refuse a corrupt store and leave it untouched.
    assert!(call("mcp.servers.add", json!({"name":"repaired","config":{"url":url}})).await.is_err());
    assert_eq!(fs::read_to_string(&store).unwrap(), "{broken");
    assert!(call("mcp.servers.set_api_key", json!({"name":"repaired","value":"x"})).await.is_err());
    assert_eq!(fs::read_to_string(&store).unwrap(), "{broken");
    // Remove is the repair path, but only for the default name: the
    // repair deletes the whole store, so any other name refuses and
    // leaves the corrupt file untouched.
    let refused = call("mcp.servers.remove", json!({"name":"repaired"})).await.unwrap_err();
    assert!(refused.message.contains("mcp"), "{}", refused.message);
    assert_eq!(fs::read_to_string(&store).unwrap(), "{broken");
    let removed = call("mcp.servers.remove", json!({"name":"mcp"})).await.unwrap();
    assert_eq!(removed, json!({"ok": true, "removed": true}));
    assert!(!store.exists());
    assert_eq!(call("mcp.servers.remove", json!({"name":"repaired"})).await.unwrap_err().code, 4064);
    // The profile is usable again afterwards.
    let added = call("mcp.servers.add", json!({"name":"repaired","config":{"url":url}})).await.unwrap();
    assert_eq!(added["ok"], true);
}

#[test]
fn rollback_identity_requires_the_just_added_url_and_token() {
    use mercury_engine::mcp_store::Server;
    let entry = |name: &str, url: &str, token: Option<&str>| Server {
        name: name.to_owned(),
        entry_id: None,
        tools: None,
        url: url.to_owned(),
        headers: Default::default(),
        token: token.map(str::to_owned),
        env_token: false,
        enabled: true,
    };
    let matches = super::super::mcp::rollback_identity_matches;
    let snapshot = "sealed-snapshot";
    // The just-added entry itself matches: rollback may remove it.
    let current = vec![entry("doomed", "https://mcp.example/mcp", Some(snapshot))];
    assert!(matches(&current, "doomed", "https://mcp.example/mcp", Some(snapshot)));
    // Same name, replaced URL or rotated token: a different server now
    // owns the name, and rollback must leave it alone.
    let current = vec![entry("doomed", "https://other.example/mcp", Some(snapshot))];
    assert!(!matches(&current, "doomed", "https://mcp.example/mcp", Some(snapshot)));
    let current = vec![entry("doomed", "https://mcp.example/mcp", Some("sealed-other"))];
    assert!(!matches(&current, "doomed", "https://mcp.example/mcp", Some(snapshot)));
    let current = vec![entry("doomed", "https://mcp.example/mcp", None)];
    assert!(!matches(&current, "doomed", "https://mcp.example/mcp", Some(snapshot)));
    // Absent (already removed by someone else): nothing to roll back.
    assert!(!matches(&[], "doomed", "https://mcp.example/mcp", Some(snapshot)));
    // Tokenless snapshots match tokenless entries.
    let current = vec![entry("doomed", "https://mcp.example/mcp", None)];
    assert!(matches(&current, "doomed", "https://mcp.example/mcp", None));
}

#[tokio::test]
async fn write_verbs_refuse_misspelled_names_and_loose_types() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await;
    let url = fixture_mcp_server().await;

    // Method spelling is exact: a padded or recased name is not the verb,
    // so it never reaches the write gate or the handler.
    for misspelled in ["mcp.servers.add ", "MCP.SERVERS.ADD"] {
        let refused = shared.dispatch(misspelled, &json!({"name":"files","config":{"url":url}}), &local).await.unwrap_err();
        assert_eq!(refused.code, -32601, "{misspelled}");
    }

    // A non-boolean enabled flag is refused instead of defaulting on.
    let enabled = call("mcp.servers.add", json!({"name":"files","config":{"url":url,"enabled":"no"}})).await.unwrap_err();
    assert_eq!(enabled.code, 4063, "{enabled:?}");
    assert!(mercury_engine::connector::servers(dir.path()).unwrap().iter().all(|server| server.name != "files"));

    // The contract profile field is string-or-null on every write verb.
    for (method, params) in [
        ("mcp.servers.add", json!({"name":"files","profile":7,"config":{"url":url}})),
        ("mcp.servers.remove", json!({"name":"files","profile":7})),
        ("mcp.servers.set_api_key", json!({"name":"files","profile":7,"value":"x"})),
        ("mcp.servers.oauth.callback", json!({"name":"files","profile":7,"session_id":"s","code":"c","state":"t"})),
        ("mcp.servers.oauth.cancel", json!({"name":"files","profile":7,"session_id":"s"})),
    ] {
        let refused = call(method, params).await.unwrap_err();
        assert_eq!(refused.code, -32602, "{method}: {refused:?}");
        assert_eq!(refused.message, "profile must be a string", "{method}");
    }
}

/// A server that counts every request and answers none of them.
async fn counting_trap() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let calls = Arc::new(AtomicUsize::new(0));
    let count = calls.clone();
    let trap = Router::new().route("/mcp", axum::routing::any(move || {
        count.fetch_add(1, Ordering::SeqCst);
        async { axum::http::StatusCode::NOT_IMPLEMENTED }
    }));
    tokio::spawn(async move { axum::serve(listener, trap).await.unwrap() });
    (url, calls)
}

#[test]
fn reload_consent_is_read_once_from_the_call() {
    use super::super::mcp::{ReloadChoice::*, reload_choice};
    for (params, choice) in [
        (json!({}), None),
        (json!({"answer":"later"}), None),
        (json!({"answer":" Now "}), Some(Once)),
        (json!({"answer":"approve once"}), Some(Once)),
        (json!({"answer":"remember"}), Some(Always)),
        (json!({"answer":"deny"}), Some(Cancel)),
        (json!({"confirm":true,"answer":"cancel"}), Some(Cancel)),
        (json!({"always":true,"answer":"deny"}), Some(Cancel)),
        (json!({"always":true,"confirm":true,"answer":"n"}), Some(Cancel)),
        (json!({"confirm":true,"answer":"always"}), Some(Always)),
        (json!({"always":true,"answer":"now"}), Some(Always)),
        (json!({"confirm":true,"answer":"later"}), Some(Once)),
        (json!({"confirm":"yes"}), None),
        (json!({"session_id":"s1","profile":"default","rev":"7"}), None),
    ] {
        assert_eq!(reload_choice(&params).unwrap(), choice, "{params}");
    }
    assert_eq!(reload_choice(&json!({"bogus":1})).unwrap_err().code, -32602);
    assert_eq!(reload_choice(&json!([])).unwrap_err().code, -32602);
}

#[tokio::test]
async fn reload_without_consent_or_with_a_cancel_contacts_no_server_and_saves_nothing() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let (url, calls) = counting_trap().await;
    mercury_engine::connector::add_server(dir.path(), "watched", &url, Default::default(), None, true).unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |params: Value| shared.dispatch("reload.mcp", &params, &local).await.unwrap();

    for params in [json!({}), json!({"answer":"later"})] {
        let asked = call(params).await;
        assert_eq!(asked["status"], "confirm_required");
        assert!(asked["message"].as_str().unwrap().contains("/reload mcp now"));
    }
    for params in [json!({"answer":"cancel"}), json!({"answer":"n"})] {
        assert_eq!(call(params).await["status"], "cancelled");
    }
    // A typed refusal beats a consent flag sent with it: no probe, no opt-out, no cleared prompt.
    let sid = shared.dispatch("session.create", &json!({"title":"Chat"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();
    for flags in [json!({"always":true}), json!({"confirm":true}), json!({"always":true,"confirm":true})] {
        for answer in ["cancel", "deny", "no"] {
            let mut params = flags.clone();
            params["answer"] = json!(answer);
            params["session_id"] = json!(sid);
            let refused = call(params.clone()).await;
            assert_eq!(refused, json!({"status":"cancelled","message":"MCP reload cancelled. MCP tools are unchanged."}), "{params}");
        }
    }
    assert!(ProfileSettings::load(dir.path()).unwrap().mcp_reload_confirm, "a refusal writes no preference");
    assert_eq!(call(json!({})).await["status"], "confirm_required", "and the next reload still asks");
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // A typed cancel is a cancel even with the prompt switched off.
    ProfileSettings::update(dir.path(), json!({"mcp_reload_confirm":false}).as_object().unwrap()).unwrap();
    assert_eq!(call(json!({"answer":"cancel"})).await["status"], "cancelled");
    ProfileSettings::update(dir.path(), json!({"mcp_reload_confirm":true}).as_object().unwrap()).unwrap();

    // A caller that has already left is a cancel too: nothing is saved for its `always`.
    let leaving = peer(true);
    leaving.stop.cancel();
    let left = shared.dispatch("reload.mcp", &json!({"always":true}), &leaving).await.unwrap();
    assert_eq!(left["status"], "cancelled");
    assert!(ProfileSettings::load(dir.path()).unwrap().mcp_reload_confirm, "a cancel writes no preference");

    assert_eq!(shared.dispatch("reload.mcp", &json!({"bogus":1}), &local).await.unwrap_err().code, -32602);
    let stranger = shared.dispatch("reload.mcp", &json!({"confirm":true,"session_id":"missing"}), &local).await;
    assert!(stranger.is_err(), "a session this caller cannot control is refused before any server is contacted");
    assert_eq!(calls.load(Ordering::SeqCst), 0, "no server heard from a refused, unanswered or cancelled reload");
}

#[tokio::test]
async fn reload_reports_each_server_and_what_waits_for_the_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |params: Value| shared.dispatch("reload.mcp", &params, &local).await.unwrap();

    let empty = call(json!({"confirm":true})).await;
    assert_eq!((&empty["status"], &empty["servers"], &empty["live_reload"]), (&json!("reloaded"), &json!([]), &json!(false)));
    assert_eq!(empty["session"], Value::Null);
    assert!(empty.get("opted_out").is_none(), "only an `always` reports the preference");

    let (dead, _) = counting_trap().await;
    mercury_engine::connector::add_server(dir.path(), "dead", &dead, Default::default(), None, true).unwrap();
    let failed = call(json!({"answer":"now"})).await;
    assert_eq!(failed["status"], "unavailable");
    assert_eq!((&failed["ready"], &failed["unavailable"]), (&json!([]), &json!(["dead"])));

    let ready = fixture_mcp_server().await;
    mercury_engine::connector::add_server(dir.path(), "files", &ready, Default::default(), None, true).unwrap();
    mercury_engine::connector::add_server(dir.path(), "paused", &ready, Default::default(), None, false).unwrap();
    let partial = call(json!({"confirm":true})).await;
    assert_eq!(partial["status"], "reloaded");
    assert_eq!((&partial["ready"], &partial["unavailable"]), (&json!(["files"]), &json!(["dead"])));
    let row = |name: &str| partial["servers"].as_array().unwrap().iter().find(|row| row["name"] == name).cloned().unwrap();
    assert_eq!(row("files"), json!({"name":"files","source":"config","status":"ready","tools":2}));
    assert_eq!(row("dead")["status"], "failed");
    assert_eq!(row("paused")["status"], "disabled");
    assert!(!partial.to_string().contains("127.0.0.1"), "a report names servers, never their addresses");

    // With MCP switched off for the profile nothing is contacted, so nothing failed.
    ProfileSettings::update(dir.path(), json!({"mcp_tools":false}).as_object().unwrap()).unwrap();
    let off = call(json!({"confirm":true})).await;
    assert_eq!((&off["status"], &off["ready"], &off["unavailable"]), (&json!("reloaded"), &json!([]), &json!([])));
}

#[tokio::test]
async fn reload_refreshes_an_idle_conversation_and_leaves_a_running_one_alone() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let sid = shared.dispatch("session.create", &json!({"title":"Chat"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    shared.dispatch("session.resume", &json!({"session_id":sid}), &local).await.unwrap();
    let reload = async || shared.dispatch("reload.mcp", &json!({"confirm":true,"session_id":sid}), &local).await.unwrap();

    let idle = reload().await;
    assert_eq!(idle["session"], "unchanged", "a conversation with no pinned prompt has nothing to clear");

    let live = shared.sessions.lock().await.get(&sid).cloned().unwrap();
    lock(&live.view).running = true;
    let busy = reload().await;
    assert_eq!((&busy["status"], &busy["session"]), (&json!("reloaded"), &json!("busy")));
    assert!(busy["message"].as_str().unwrap().contains("busy"));
    assert!(lock(&live.view).running, "the running turn is untouched");
}

/// Probing a server, refreshing a conversation and changing settings are private-client
/// verbs. A remote caller's reload does none of them, even with an `always`.
#[tokio::test]
async fn a_remote_caller_reload_probes_nothing_refreshes_nothing_and_saves_nothing() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let (url, calls) = counting_trap().await;
    mercury_engine::connector::add_server(dir.path(), "watched", &url, Default::default(), None, true).unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let sid = shared.dispatch("session.create", &json!({"title":"Chat"}), &local).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let remote = Peer { allow_unattached: true, ..peer(false) };

    let reloaded = shared.dispatch("reload.mcp", &json!({"always":true,"session_id":sid}), &remote).await.unwrap();

    assert_eq!((&reloaded["status"], &reloaded["session"], &reloaded["opted_out"]),
        (&json!("reloaded"), &json!("private_client_required"), &json!(false)));
    assert_eq!(reloaded["servers"], json!([{"name":"watched","source":"config","status":"next_turn","tools":null}]));
    assert_eq!(calls.load(Ordering::SeqCst), 0, "a remote caller cannot make the gateway present a server's credential");
    assert!(ProfileSettings::load(dir.path()).unwrap().mcp_reload_confirm);
}

#[tokio::test]
async fn an_always_consent_reports_the_opt_out_only_once_it_is_saved() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start_gateway(dir.path()).await;
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |params: Value| shared.dispatch("reload.mcp", &params, &local).await.unwrap();

    assert_eq!(call(json!({})).await["status"], "confirm_required");
    let always = call(json!({"answer":"always"})).await;
    assert_eq!((&always["status"], &always["opted_out"]), (&json!("reloaded"), &json!(true)));
    assert!(!ProfileSettings::load(dir.path()).unwrap().mcp_reload_confirm);
    assert_eq!(call(json!({})).await["status"], "reloaded", "the next bare reload no longer asks");

    // A settings file that cannot be rewritten keeps the prompt, and the reply says so.
    fs::write(dir.path().join("agent-settings.json"), "not json").unwrap();
    assert!(!shared.save_reload_opt_out(dir.path().to_owned(), &local).await);
    fs::remove_file(dir.path().join("agent-settings.json")).unwrap();
    assert!(ProfileSettings::load(dir.path()).unwrap().mcp_reload_confirm);
}

/// A chat-completions endpoint that records each request and answers one line.
async fn recording_model() -> (String, Arc<StdMutex<Vec<Value>>>) {
    let requests = Arc::<StdMutex<Vec<Value>>>::default();
    let seen = requests.clone();
    let route = post(move |Json(request): Json<Value>| {
        lock(&seen).push(request);
        async {
            let chunk = json!({"choices":[{"index":0,"delta":{"content":"Done."},"finish_reason":"stop"}]});
            ([(axum::http::header::CONTENT_TYPE, "text/event-stream")], format!("data: {chunk}\n\ndata: [DONE]\n\n"))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, Router::new().route("/v1/chat/completions", route)).await.unwrap() });
    (base, requests)
}

/// An MCP server whose tools and capabilities change when `changed` is set:
/// `write_file` goes away and prompts replace resources.
async fn changing_mcp_server(changed: Arc<std::sync::atomic::AtomicBool>) -> String {
    let route = post(move |Json(msg): Json<Value>| {
        let changed = changed.load(std::sync::atomic::Ordering::SeqCst);
        async move {
            let reply = |result: Value| Json(json!({"jsonrpc":"2.0","id":msg["id"],"result":result})).into_response();
            let tool = |name: &str| json!({"name":name,"description":name,"inputSchema":{"type":"object"}});
            match msg["method"].as_str().unwrap_or_default() {
                "initialize" if changed => reply(json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{},"prompts":{}}})),
                "initialize" => reply(json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{},"resources":{}}})),
                "tools/list" if changed => reply(json!({"tools":[tool("read_file"), tool("search")]})),
                "tools/list" => reply(json!({"tools":[tool("read_file"), tool("write_file"), tool("search")]})),
                _ => axum::http::StatusCode::ACCEPTED.into_response(),
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
    url
}

#[tokio::test]
async fn a_reload_applied_to_a_pinned_conversation_shows_on_its_next_message() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let (base_url, requests) = recording_model().await;
    let changed = Arc::new(AtomicBool::new(false));
    let url = changing_mcp_server(changed.clone()).await;
    let config = Config { base_url, model: "fixture".into(), api_key: String::new(), ..Default::default() };
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config)).await.unwrap();
    let shared = &gateway.shared;
    let local = peer(true);
    let call = async |method: &str, params: Value| shared.dispatch(method, &params, &local).await.unwrap();
    call("mcp.servers.add", json!({"name":"files","config":{"url":url}})).await;
    let sid = call("session.create", json!({"title":"Chat"})).await["session_id"].as_str().unwrap().to_owned();
    call("session.resume", json!({"session_id":sid})).await;
    if let Some(generation) = local.events.paused_generation(&sid) {
        local.events.unpause(&sid, generation);
    }
    // One turn, and the MCP tool names its model request carried.
    let turn = async |text: &str| -> Vec<String> {
        call("prompt.submit", json!({"session_id":sid,"text":text})).await;
        tokio::time::timeout(std::time::Duration::from_secs(25), async {
            loop {
                let frame: Value = serde_json::from_str(&local.events.next().await).unwrap();
                if frame["params"]["type"] == "message.complete" {
                    assert_eq!(frame["params"]["payload"]["status"], "complete");
                    return;
                }
            }
        }).await.expect("the turn did not complete");
        let sent = lock(&requests).last().unwrap().clone();
        let mut names: Vec<String> = sent["tools"].as_array().unwrap().iter()
            .filter_map(|tool| tool["function"]["name"].as_str())
            .filter(|name| name.starts_with("files__"))
            .map(str::to_owned)
            .collect();
        names.sort();
        names
    };

    let pinned = turn("first").await;
    assert_eq!(pinned, ["files__list_resources", "files__read_file", "files__read_resource", "files__search", "files__write_file"]);

    // The server drops a tool and swaps resources for prompts, and the profile stops allowing `search`.
    changed.store(true, Ordering::SeqCst);
    let policy = mercury_engine::settings::McpToolFilter { include: None, exclude: vec!["search".into()] };
    let stored = mercury_engine::connector::servers(dir.path()).unwrap().remove(0).url;
    ProfileSettings::set_mcp_server_tools(dir.path(), &stored, policy).unwrap();
    assert_eq!(turn("second").await, pinned, "the conversation keeps its pinned tools until it is reloaded");

    let reloaded = call("reload.mcp", json!({"confirm":true,"session_id":sid})).await;
    assert_eq!((&reloaded["status"], &reloaded["session"]), (&json!("reloaded"), &json!("applied")));
    assert_eq!(reloaded["ready"], json!(["files"]));
    assert!(reloaded["message"].as_str().unwrap().contains("next message"), "the reply says when the change shows");

    let current = turn("third").await;
    assert!(current.iter().any(|name| name == "files__read_file"), "{current:?}");
    assert!(current.iter().any(|name| name == "files__list_prompts"), "the new capability is offered: {current:?}");
    for gone in ["files__write_file", "files__list_resources", "files__read_resource", "files__search"] {
        assert!(!current.iter().any(|name| name == gone), "{gone} is removed, withdrawn or no longer allowed: {current:?}");
    }
    // The third message pinned a new snapshot, so the same reload has something to clear again.
    assert_eq!(call("reload.mcp", json!({"answer":"now","session_id":sid})).await["session"], "applied");
    assert_eq!(call("reload.mcp", json!({"answer":"now","session_id":sid})).await["session"], "unchanged");
    gateway.shutdown().await.unwrap();
}

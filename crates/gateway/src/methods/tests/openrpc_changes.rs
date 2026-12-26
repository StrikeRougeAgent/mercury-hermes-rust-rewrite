//! The nine methods the stock contract added or revised up to `56b897886c`, called with the requests
//! its published contracts declare. 1.0.0 and 1.0.6 agree on all but `vault.update`, which gained
//! `expected_revision`. The older `caafe5389a` client has the five revised methods in their earlier
//! form. The results are recorded in API_PARITY_REPORT.md; update both together.
use super::*;

/// Contract result fields: the required ones and every one a strict client accepts.
struct Shape {
    required: &'static [&'static str],
    optional: &'static [&'static str],
}

impl Shape {
    fn check(&self, what: &str, value: &Value) {
        let fields = value.as_object().unwrap_or_else(|| panic!("{what} answers an object: {value}"));
        for field in self.required {
            assert!(fields.contains_key(*field), "{what} is missing {field}: {value}");
        }
        for field in fields.keys() {
            let known = self.required.iter().chain(self.optional).any(|name| name == field);
            assert!(known, "{what} answers {field}, which the contract does not declare");
        }
    }
}

const DELIVERY: Shape = Shape {
    required: &["status", "delivery_id", "profile_home", "session_id", "message"],
    optional: &["admission_id", "refused", "reply", "retry_admission_id", "error", "reason", "target_state"],
};
const CATALOG: Shape = Shape { required: &["servers"], optional: &[] };
const ADDED: Shape = Shape { required: &["ok", "name", "server"], optional: &[] };
const SERVER: Shape = Shape {
    required: &["name", "transport", "args", "env", "enabled", "source"],
    optional: &["url", "command", "auth", "oauth_tokens_present", "tools", "plugin", "description"],
};
const TESTED: Shape = Shape {
    required: &["ok", "tools", "oauth_needed"],
    optional: &["error", "prompts", "resources", "oauth_tokens_present"],
};
const TOOL: Shape = Shape { required: &["name", "description"], optional: &["schema_chars", "annotations"] };
const RELOADED: Shape = Shape { required: &["output", "result"], optional: &[] };
const SKILLS: Shape = Shape { required: &[], optional: &["added", "removed", "unchanged", "total", "commands"] };

/// The additions, each with a request its contract accepts.
fn additions() -> [(&'static str, Value); 5] {
    [
        ("client.activity", json!({"sessions":["chat"],"idle_seconds":3,"basis":"system","can_alert":true,"away":false})),
        ("groups.members.update", json!({"room_id":"room","event_id":"event","expected_revision":1,"members":[{"profile":"default"}]})),
        ("shared_metrics.desktop_connections", json!({"day":"2026-12-20","used_kinds":["local"],"used_count":1})),
        ("vault.update", json!({"id":"item","label":"Renamed"})),
        // 1.0.6
        ("vault.update", json!({"id":"item","label":"Renamed","expected_revision":1})),
    ]
}

async fn start(root: &std::path::Path) -> RunningGateway {
    let config = Config {
        base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default()
    };
    Gateway::start(GatewayConfig::new(root, config)).await.unwrap()
}

#[tokio::test]
async fn the_four_added_methods_are_neither_advertised_nor_answered() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start(dir.path()).await;
    for local_native in [true, false] {
        let caller = peer(local_native);
        let found = gateway.shared.dispatch("rpc.discover", &json!({}), &caller).await.unwrap().to_string();
        for (method, params) in additions() {
            assert!(!found.contains(&format!("\"{method}\"")), "{method} is not discoverable");
            let refused = gateway.shared.dispatch(method, &params, &caller).await.unwrap_err();
            assert_eq!(refused.code, -32601, "{method}: {}", refused.message);
        }
    }
    // Stock clients report activity only after this answers `client_activity: true`.
    let capabilities = gateway.shared.dispatch("client.capabilities", &json!({"server_requests":true}), &peer(true)).await.unwrap();
    assert_ne!(capabilities["client_activity"], true);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_five_revised_methods_accept_the_new_request_and_answer_the_declared_shape() {
    let dir = tempfile::tempdir().unwrap();
    let gateway = start(dir.path()).await;
    let local = peer(true);
    let call = async |method: &str, params: Value| Box::pin(gateway.shared.dispatch(method, &params, &local)).await;

    // `id` became required and names the delivery the receipt is for. A caafe5389a client sends none.
    let id = "0123456789abcdef0123456789abcdef";
    let delivery = json!({"id":id,"profile":"default","message":"hello","from_profile":"default"});
    let receipt = call("bot_relay.deliver", delivery.clone()).await.unwrap();
    DELIVERY.check("bot_relay.deliver", &receipt);
    assert_eq!((receipt["delivery_id"].as_str(), receipt["status"].as_str()), (Some(id), Some("queued")));
    assert_eq!(call("bot_relay.deliver", delivery).await.unwrap(), receipt, "a retry reads the same receipt");
    let unnamed = call("bot_relay.deliver", json!({"profile":"default","message":"hello"})).await.unwrap_err();
    assert_eq!(unnamed.code, 4090);

    // The bundled catalog is gone from the contract too, so the reply is always empty.
    let catalog = call("mcp.catalog", json!({})).await.unwrap();
    CATALOG.check("mcp.catalog", &catalog);
    assert_eq!(catalog["servers"], json!([]));

    let url = mcp::fixture_mcp_server().await;
    let added = call("mcp.servers.add", json!({"name":"files","config":{"url":url}})).await.unwrap();
    ADDED.check("mcp.servers.add", &added);
    SERVER.check("mcp.servers.add server", &added["server"]);
    // A preset names a stdio command, which this gateway does not take over RPC.
    let preset = call("mcp.servers.add", json!({"name":"preset","preset":"filesystem"})).await.unwrap_err();
    assert_eq!(preset.code, 4063);

    // `refresh` is new. Both values run a fresh probe here because no connection is kept.
    for refresh in [false, true] {
        let tested = call("mcp.servers.test", json!({"name":"files","refresh":refresh})).await.unwrap();
        TESTED.check("mcp.servers.test", &tested);
        assert_eq!(tested["ok"], true, "{tested}");
        let tools = tested["tools"].as_array().unwrap();
        assert!(!tools.is_empty());
        for tool in tools {
            TOOL.check("mcp.servers.test tool", tool);
            assert!(tool["schema_chars"].as_u64().is_some_and(|chars| chars > 0), "{tool}");
        }
    }

    let reloaded = call("skills.reload", json!({})).await.unwrap();
    RELOADED.check("skills.reload", &reloaded);
    SKILLS.check("skills.reload result", &reloaded["result"]);

    // Adding or probing a server needs the private profile client. The other three do not.
    let shared = peer(false);
    for (method, params, private) in [
        ("mcp.servers.add", json!({"name":"other","config":{"url":url}}), true),
        ("mcp.servers.test", json!({"name":"files"}), true),
        ("mcp.catalog", json!({}), false),
        ("skills.reload", json!({}), false),
        ("bot_relay.deliver", json!({"id":"f".repeat(32),"profile":"default","message":"hello"}), false),
    ] {
        let answer = Box::pin(gateway.shared.dispatch(method, &params, &shared)).await;
        assert_eq!(answer.err().map(|error| error.code), private.then_some(4403), "{method}");
    }
    gateway.shutdown().await.unwrap();
}

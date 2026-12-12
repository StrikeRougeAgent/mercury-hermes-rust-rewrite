mod support;

use axum::response::IntoResponse;
use hermes_engine::Config;
use hermes_gateway::{
    Gateway, GatewayConfig,
    client::{ClientError, ClientOptions, GatewayClient},
};
use serde_json::{Value, json};
use std::{
    fs,
    net::{IpAddr, UdpSocket},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use tempfile::TempDir;

const DEPLOYMENT: &str = "remote-provider-integration-token-0123456789";
const KEY: &str = "sk-remote-provider-integration-secret";

fn http() -> reqwest::Client {
    reqwest::Client::builder().no_proxy().build().unwrap()
}

fn client() -> GatewayClient {
    GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        ..ClientOptions::default()
    })
}

fn client_with_ca(ca: &Path) -> GatewayClient {
    GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        tls_ca: Some(ca.to_owned()),
        ..ClientOptions::default()
    })
}

fn tls_material(home: &Path, ip: IpAddr) -> (PathBuf, PathBuf) {
    let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(vec![
        ip.to_string(),
        "127.0.0.1".into(),
        "localhost".into(),
    ])
    .unwrap();
    let cert_path = home.join("tls-cert.pem");
    let key_path = home.join("tls-key.pem");
    fs::write(&cert_path, cert.pem()).unwrap();
    fs::write(&key_path, signing_key.serialize_pem()).unwrap();
    (cert_path, key_path)
}

fn authority(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V6(ip) => format!("[{ip}]:{port}"),
        IpAddr::V4(ip) => format!("{ip}:{port}"),
    }
}

fn provider_config() -> Config {
    Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: "first-model".into(),
        api_key: "local-key".into(),
        ..Default::default()
    }
}

fn provider(model: &str) -> Config {
    Config {
        base_url: "http://127.0.0.1:1/v1".into(),
        model: model.into(),
        api_key: "local-key".into(),
        ..Default::default()
    }
}

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn launch(root: &Path, cert: &Path, key: &Path) -> Process {
    Process(
        Command::new(env!("CARGO_BIN_EXE_hermes-gateway"))
            .args([
                "gateway",
                "run",
                "--ephemeral-token",
                "--port",
                "0",
                "--host",
                "0.0.0.0",
                "--allow-remote",
                "--tls-cert",
            ])
            .arg(cert)
            .arg("--tls-key")
            .arg(key)
            .arg("--data-dir")
            .arg(root)
            .env("HERMES_RUST_BASE_URL", "http://127.0.0.1:1/v1")
            .env("HERMES_RUST_MODEL", "environment-model")
            .env("HERMES_RUST_API_KEY", "environment-key")
            .env("HERMES_DASHBOARD_SESSION_TOKEN", DEPLOYMENT)
            .env_remove("HERMES_DASHBOARD_PUBLIC_URL")
            .env_remove("HERMES_DASHBOARD_BASIC_AUTH_USERNAME")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    )
}

fn non_loopback() -> Option<std::net::IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("198.51.100.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback()).then_some(ip)
}

#[tokio::test]
async fn local_owner_reads_and_replaces_the_provider_without_echoing_the_key() {
    let dir = TempDir::new().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), provider("first-model")))
        .await
        .unwrap();
    let client = client();
    client
        .connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();

    let current = client.request("provider.get", json!({})).await.unwrap();
    assert_eq!(current["model"], "first-model");
    assert_eq!(current["has_key"], true);
    assert_eq!(current["source"], "environment");
    assert!(!current.to_string().contains("local-key"));

    let methods = client.request("rpc.discover", json!({})).await.unwrap();
    assert!(methods["methods"].as_array().is_some_and(|methods| {
        methods.iter().any(|method| method == "provider.get")
            && methods.iter().any(|method| method == "provider.set")
    }));

    let saved = client
        .request(
            "provider.set",
            json!({
                "base_url": "https://api.openai.com/v1",
                "model": "second-model",
                "api_key": KEY,
            }),
        )
        .await
        .unwrap();
    assert_eq!(saved["base_url"], "https://api.openai.com/v1");
    assert_eq!(saved["model"], "second-model");
    assert_eq!(saved["source"], "profile");
    assert!(!saved.to_string().contains(KEY));

    let refused = client
        .request(
            "provider.set",
            json!({
                "base_url": "https://openrouter.ai/api/v1",
                "model": "third-model",
            }),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        refused,
        ClientError::Rpc {
            code: Some(-32602),
            ..
        }
    ));
    assert!(!refused.to_string().contains(KEY));

    // The REST provider route is gone; provider control is RPC only.
    let response = http()
        .get(format!("{}/api/provider", gateway.http_url()))
        .bearer_auth(gateway.token())
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn deployment_token_manages_the_provider_over_a_real_remote_peer_and_survives_restart() {
    let Some(ip) = non_loopback() else {
        eprintln!("skipping remote provider test: no non-loopback local address");
        return;
    };
    let home = TempDir::new().unwrap();
    let (cert, key) = tls_material(home.path(), ip);
    let _process = launch(home.path(), &cert, &key);
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    let port = owner
        .origin
        .rsplit_once(':')
        .unwrap()
        .1
        .parse::<u16>()
        .unwrap();
    let remote = format!("https://{}", authority(ip, port));

    assert!(client_with_ca(&cert).connect_remote(&remote, "").await.is_err());
    let local_token = owner.local_token().await.unwrap();
    assert!(
        client_with_ca(&cert)
            .connect_remote(&remote, &local_token)
            .await
            .is_err()
    );

    let remote_client = client_with_ca(&cert);
    remote_client
        .connect_remote(&remote, DEPLOYMENT)
        .await
        .unwrap();
    let current = remote_client
        .request("provider.get", json!({}))
        .await
        .unwrap();
    assert_eq!(current["model"], "environment-model");
    assert_eq!(current["source"], "environment");

    let saved = remote_client
        .request(
            "provider.set",
            json!({
                "base_url": "https://api.openai.com/v1",
                "model": "remote-model",
                "api_key": KEY,
            }),
        )
        .await
        .unwrap();
    assert_eq!(saved["model"], "remote-model");
    assert_eq!(saved["source"], "profile");
    assert!(!saved.to_string().contains(KEY));
    remote_client.close();

    owner.stop().await.unwrap();
    drop(_process);

    let _process = launch(home.path(), &cert, &key);
    let owner = support::wait_for_owner(home.path(), Duration::from_secs(15)).await;
    let port = owner
        .origin
        .rsplit_once(':')
        .unwrap()
        .1
        .parse::<u16>()
        .unwrap();
    let remote = format!("https://{}", authority(ip, port));
    let persisted_client = client_with_ca(&cert);
    persisted_client
        .connect_remote(&remote, DEPLOYMENT)
        .await
        .unwrap();
    let persisted = persisted_client
        .request("provider.get", json!({}))
        .await
        .unwrap();
    assert_eq!(persisted["model"], "remote-model");
    assert_eq!(persisted["source"], "profile");
    assert_eq!(persisted["has_key"], true);
    assert!(!persisted.to_string().contains(KEY));
    persisted_client.close();

    owner.stop().await.unwrap();
}

/// A minimal OpenAI-compatible streaming endpoint that records the credential
/// and model used by the next turn.
struct FakeProvider {
    address: std::net::SocketAddr,
    authorization: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    model: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    session: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    path: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    zdr: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone)]
struct Capture {
    authorization: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    model: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    session: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    path: std::sync::Arc<std::sync::Mutex<Option<String>>>,
    zdr: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

fn capture_request(capture: &Capture, headers: &axum::http::HeaderMap, path: &str, request: &Value) {
    *capture.authorization.lock().unwrap() = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    *capture.model.lock().unwrap() = request["model"].as_str().map(str::to_owned);
    *capture.session.lock().unwrap() = headers
        .get("x-opencode-session")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    *capture.path.lock().unwrap() = Some(path.to_owned());
    *capture.zdr.lock().unwrap() = headers
        .get("x-cmd-zdr")
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
}

async fn completion(
    axum::extract::State(capture): axum::extract::State<Capture>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::Json(request): axum::Json<Value>,
) -> axum::response::Response {
    capture_request(&capture, &headers, uri.path(), &request);
    let body = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":400,\"completion_tokens\":9,\"prompt_tokens_details\":{\"cached_tokens\":300}}}\n\n",
        "data: [DONE]\n\n",
    );
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
        .into_response()
}

async fn response_completion(
    axum::extract::State(capture): axum::extract::State<Capture>,
    headers: axum::http::HeaderMap,
    uri: axum::http::Uri,
    axum::Json(request): axum::Json<Value>,
) -> axum::response::Response {
    capture_request(&capture, &headers, uri.path(), &request);
    let body = concat!(
        "data: {\"type\":\"response.output_text.delta\",\"delta\":\"ok\"}\n\n",
        "data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}]}}\n\n",
    );
    (
        [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
        body,
    )
        .into_response()
}

impl FakeProvider {
    async fn start() -> Self {
        use axum::routing::post;
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let capture = Capture {
            authorization: Default::default(),
            model: Default::default(),
            session: Default::default(),
            path: Default::default(),
            zdr: Default::default(),
        };
        let state = capture.clone();
        let task = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new()
                    .route("/v1/chat/completions", post(completion))
                    // OpenCode Go's documented native paths on a custom proxy.
                    .route("/openai/v1/chat/completions", post(completion))
                    .route("/openai/v1/responses", post(response_completion))
                    // Command Code's three wires under the provider prefix.
                    .route("/provider/v1/chat/completions", post(completion))
                    .route("/provider/v1/responses", post(response_completion))
                    .with_state(state),
            )
            .await
            .unwrap();
        });
        Self {
            address,
            authorization: capture.authorization,
            model: capture.model,
            session: capture.session,
            path: capture.path,
            zdr: capture.zdr,
            task,
        }
    }
}

#[tokio::test]
async fn the_next_turn_uses_the_provider_saved_over_the_gateway_rpc() {
    use hermes_gateway::client::ClientMessage;

    let provider = FakeProvider::start().await;
    let dir = TempDir::new().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), provider_config()))
        .await
        .unwrap();

    let gateway_client = client();
    gateway_client
        .connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    gateway_client
        .request(
            "provider.set",
            json!({
                "base_url": format!("http://{}/v1", provider.address),
                "model": "saved-model",
                "api_key": "saved-key",
            }),
        )
        .await
        .unwrap();

    let mut events = gateway_client.subscribe();
    let sid = gateway_client
        .request("session.create", json!({"source":"gui"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway_client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"provider-turn","text":"hello"}),
        )
        .await
        .unwrap();
    let reported = tokio::time::timeout(Duration::from_secs(10), async {
        let mut reported = None;
        loop {
            let Ok(ClientMessage::Event(event)) = events.recv().await else {
                continue;
            };
            let event = event.get("params").unwrap_or(&event).clone();
            if event["type"] == "session.usage" {
                reported = Some(event["payload"].clone());
            }
            if event["type"] == "message.complete" {
                break reported;
            }
        }
    })
    .await
    .unwrap()
    .expect("the reply's usage reaches the client before it completes");
    let usage = &reported["usage"];
    assert_eq!(reported["latest"], true);
    assert_eq!(
        (&usage["model"], &usage["input"], &usage["output"], &usage["cache_read"]),
        (&json!("saved-model"), &json!(100), &json!(9), &json!(300))
    );
    assert_eq!((&usage["prompt"], &usage["cache_hit_pct"]), (&json!(400), &json!(75)));
    let totals = gateway_client
        .request("session.usage", json!({"session_id":sid}))
        .await
        .unwrap();
    assert_eq!((&totals["prompt"], &totals["cache_hit_pct"]), (&json!(400), &json!(75)));

    assert_eq!(
        provider.authorization.lock().unwrap().as_deref(),
        Some("Bearer saved-key")
    );
    assert_eq!(
        provider.model.lock().unwrap().as_deref(),
        Some("saved-model")
    );

    gateway_client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn opencode_go_remote_inference_sends_the_session_and_bare_model() {
    use hermes_gateway::client::ClientMessage;

    let provider = FakeProvider::start().await;
    let dir = TempDir::new().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), provider_config()))
        .await
        .unwrap();
    let gateway_client = client();
    gateway_client
        .connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    let saved = gateway_client
        .request(
            "provider.set",
            json!({
                "base_url": format!("http://{}", provider.address),
                "model": "opencode-go/kimi-k3",
                "api_key": "go-remote-key",
                "kind": "opencode_go",
            }),
        )
        .await
        .unwrap();
    assert_eq!(saved["kind"], "opencode_go");

    let mut events = gateway_client.subscribe();
    let sid = gateway_client
        .request("session.create", json!({"source":"gui"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway_client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"go-turn","text":"hello"}),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let Ok(ClientMessage::Event(event)) = events.recv().await else {
                continue;
            };
            if event["type"] == "message.complete" {
                break;
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(
        provider.authorization.lock().unwrap().as_deref(),
        Some("Bearer go-remote-key")
    );
    assert_eq!(provider.model.lock().unwrap().as_deref(), Some("kimi-k3"));
    assert!(provider
        .session
        .lock()
        .unwrap()
        .as_deref()
        .is_some_and(|session| session.starts_with("ses_")));

    gateway_client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn opencode_go_remote_native_protocol_routes_to_responses() {
    use hermes_gateway::client::ClientMessage;

    let provider = FakeProvider::start().await;
    let dir = TempDir::new().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), provider_config()))
        .await
        .unwrap();
    let gateway_client = client();
    gateway_client
        .connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    gateway_client
        .request(
            "provider.set",
            json!({
                "base_url": format!("http://{}", provider.address),
                "model": "gpt-6-luna",
                "api_key": "go-remote-key",
                "kind": "opencode_go",
                "protocol": "responses",
                "api_base_url": format!("http://{}/openai/v1", provider.address),
                "reasoning_field": "reasoning_content",
                "reasoning_efforts": ["low", "high"],
            }),
        )
        .await
        .unwrap();
    let current = gateway_client.request("provider.get", json!({})).await.unwrap();
    assert_eq!(current["protocol"], "responses");
    assert_eq!(current["reasoning_field"], "reasoning_content");
    assert_eq!(current["reasoning_efforts"], json!(["low", "high"]));

    let mut events = gateway_client.subscribe();
    let sid = gateway_client
        .request("session.create", json!({"source":"gui"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway_client
        .request(
            "prompt.submit",
            json!({"session_id":sid,"submission_id":"go-native-turn","text":"hello"}),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let Ok(ClientMessage::Event(event)) = events.recv().await else {
                continue;
            };
            if event["type"] == "message.complete" {
                break;
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(provider.path.lock().unwrap().as_deref(), Some("/openai/v1/responses"));
    assert_eq!(
        provider.authorization.lock().unwrap().as_deref(),
        Some("Bearer go-remote-key")
    );
    assert_eq!(provider.model.lock().unwrap().as_deref(), Some("gpt-6-luna"));
    assert!(provider
        .session
        .lock()
        .unwrap()
        .as_deref()
        .is_some_and(|session| session.starts_with("ses_")));

    gateway_client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn provider_set_accepts_commandcode_with_native_route_and_zdr() {
    let provider = FakeProvider::start().await;
    let dir = TempDir::new().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), provider_config()))
        .await
        .unwrap();
    let gateway_client = client();
    gateway_client
        .connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    let saved = gateway_client
        .request(
            "provider.set",
            json!({
                "base_url": format!("http://{}/provider/v1", provider.address),
                "model": "claude-sonnet-5-5",
                "api_key": "cc-remote-key",
                "kind": "commandcode",
                "protocol": "messages",
                "reasoning_efforts": ["low", "high"],
                "zdr": false,
            }),
        )
        .await
        .unwrap();
    assert_eq!(saved["kind"], "commandcode");
    assert_eq!(saved["protocol"], "messages");
    assert_eq!(saved["zdr"], false);
    assert!(!saved.to_string().contains("cc-remote-key"));

    let current = gateway_client.request("provider.get", json!({})).await.unwrap();
    assert_eq!(current["kind"], "commandcode");
    assert_eq!(current["reasoning_efforts"], json!(["low", "high"]));
    assert_eq!(current["zdr"], false);

    gateway_client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn commandcode_remote_turn_sends_zdr_bearer_and_route() {
    use hermes_gateway::client::ClientMessage;
    let provider = FakeProvider::start().await;
    let dir = TempDir::new().unwrap();
    let mut config = provider_config();
    config.kind = hermes_engine::ProviderKind::CommandCode;
    config.commandcode_env_zdr = Some(false);
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), config))
        .await
        .unwrap();
    let gateway_client = client();
    gateway_client
        .connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    let active = gateway_client.request("provider.get", json!({})).await.unwrap();
    assert_eq!(active["source"], "environment");
    assert_eq!(active["zdr"], false);
    gateway_client
        .request(
            "provider.set",
            json!({
                "base_url": format!("http://{}/provider/v1", provider.address),
                "model": "gpt-6-luna",
                "api_key": "cc-remote-key",
                "kind": "commandcode",
                "protocol": "responses",
                // zdr omitted: defaults on for a new endpoint.
            }),
        )
        .await
        .unwrap();
    let active = gateway_client.request("provider.get", json!({})).await.unwrap();
    assert_eq!(active["source"], "profile");
    assert_eq!(active["zdr"], true);

    let mut events = gateway_client.subscribe();
    let sid = gateway_client
        .request("session.create", json!({"source":"gui"}))
        .await
        .unwrap()["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway_client
        .request("prompt.submit", json!({"session_id":sid,"submission_id":"cc-turn","text":"hello"}))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let Ok(ClientMessage::Event(event)) = events.recv().await else { continue };
            if event["type"] == "message.complete" { break; }
        }
    })
    .await
    .unwrap();

    assert_eq!(provider.path.lock().unwrap().as_deref(), Some("/provider/v1/responses"));
    assert_eq!(provider.authorization.lock().unwrap().as_deref(), Some("Bearer cc-remote-key"));
    assert_eq!(provider.model.lock().unwrap().as_deref(), Some("gpt-6-luna"));
    assert_eq!(provider.zdr.lock().unwrap().as_deref(), Some("1"), "ZDR on sends x-cmd-zdr: 1");

    gateway_client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn provider_usage_rejects_commandcode_with_a_clear_message() {
    let dir = TempDir::new().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(dir.path(), provider_config()))
        .await
        .unwrap();
    let gateway_client = client();
    gateway_client
        .connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    gateway_client
        .request(
            "provider.set",
            json!({
                "base_url": format!("http://{}", "127.0.0.1:1/provider/v1"),
                "model": "claude-sonnet-5-5",
                "api_key": "cc-remote-key",
                "kind": "commandcode",
            }),
        )
        .await
        .unwrap();
    let error = gateway_client
        .request("provider.usage", json!({}))
        .await
        .unwrap_err();
    let text = format!("{error}");
    assert!(text.contains("OpenCode Go"), "{text}");

    gateway_client.close();
    gateway.shutdown().await.unwrap();
}

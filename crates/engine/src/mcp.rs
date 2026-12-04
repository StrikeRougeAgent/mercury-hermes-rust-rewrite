//! MCP client for an explicitly configured tool server: Streamable HTTP, or a
//! local stdio process (Agent Plugins v1 `"type": "stdio"` servers).
use anyhow::{Context, Result, bail, ensure};
use crate::{plugin_worker::Worker, plugins::PluginAdmission};
use eventsource_stream::Eventsource;
use futures_util::StreamExt;
use reqwest::{Client, Url, header::ACCEPT};
use serde_json::{Value, json};
use std::{collections::BTreeMap, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const VERSION: &str = "2025-06-18";
/// A server that answers nothing must not hold a turn forever. Tools may work for a while.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const TOOL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const MAX_BYTES: usize = 2 * 1024 * 1024;

enum Transport {
    Http { client: Client, url: Url, token: Option<String>, headers: Vec<(String, String)>, session: Option<String> },
    Stdio { child: tokio::process::Child, stdin: tokio::process::ChildStdin, lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>> },
    Plugin(Worker),
}

/// How to start a stdio server.
pub(crate) struct Stdio { pub command: String, pub args: Vec<String>, pub env: Vec<(String, String)>, pub cwd: std::path::PathBuf }

pub(crate) struct Mcp {
    transport: Transport,
    admission: Option<PluginAdmission>,
    version: String,
    next_id: u32,
    /// Exposed name → (server-side tool name, definition).
    tools: BTreeMap<String, Value>,
    prefix: String,
    /// Hermes lifecycle hooks the server serves through `hermes/hook` (hermes-python-host).
    hooks: Vec<String>,
}

fn server_reply(message: &Value) -> Option<Value> {
    let method = message.get("method")?.as_str()?;
    let id = message.get("id")?;
    if method == "ping" {
        Some(json!({"jsonrpc":"2.0","id":id,"result":{}}))
    } else {
        Some(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Method not found"}}))
    }
}

impl Mcp {
    pub(crate) async fn connect(url:&str,token:Option<String>)->Result<Self>{ Self::connect_http(url, token, vec![], "mcp").await }
    pub(crate) async fn connect_http(url:&str,token:Option<String>,headers:Vec<(String,String)>,prefix:&str)->Result<Self>{
        Self::open_http(url, token, headers, prefix, None).await
    }

    pub(crate) async fn connect_installed_http(
        url: &str, token: Option<String>, headers: Vec<(String, String)>, prefix: &str,
        admission: PluginAdmission,
    ) -> Result<Self> {
        Self::open_http(url, token, headers, prefix, Some(admission)).await
    }

    async fn open_http(
        url: &str, token: Option<String>, headers: Vec<(String, String)>, prefix: &str,
        admission: Option<PluginAdmission>,
    ) -> Result<Self> {
        let url=crate::connector::validated(url)?;
        let client = Client::builder().connect_timeout(Duration::from_secs(15)).redirect(reqwest::redirect::Policy::none()).build()?;
        Self { transport: Transport::Http { client, url, token, headers, session: None }, admission, version: VERSION.into(), next_id: 0, tools: BTreeMap::new(), prefix: prefix.into(), hooks: vec![] }.handshake().await
    }

    pub(crate) async fn connect_stdio(spec: Stdio, prefix: &str) -> Result<Self> {
        Self::open_stdio(spec, prefix, None).await
    }

    pub(crate) async fn connect_installed_stdio(spec: Stdio, prefix: &str, admission: PluginAdmission) -> Result<Self> {
        Self::open_stdio(spec, prefix, Some(admission)).await
    }

    async fn open_stdio(spec: Stdio, prefix: &str, admission: Option<PluginAdmission>) -> Result<Self> {
        let mut command = tokio::process::Command::new(&spec.command);
        command.args(&spec.args).envs(spec.env.iter().map(|(k, v)| (k, v))).current_dir(&spec.cwd)
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null()).kill_on_drop(true);
        if let Some(admission) = &admission {
            admission.verify_for_dispatch().await?;
        }
        let mut child = command.spawn().with_context(|| format!("Could not start {}", spec.command))?;
        let stdin = child.stdin.take().context("No stdin")?;
        let lines = BufReader::new(child.stdout.take().context("No stdout")?).lines();
        Self { transport: Transport::Stdio { child, stdin, lines }, admission, version: VERSION.into(), next_id: 0, tools: BTreeMap::new(), prefix: prefix.into(), hooks: vec![] }.handshake().await
    }

    pub(crate) async fn connect_plugin(worker: Worker, prefix: &str) -> Result<Self> {
        Self {
            transport: Transport::Plugin(worker),
            admission: None,
            version: VERSION.into(),
            next_id: 0,
            tools: BTreeMap::new(),
            prefix: prefix.into(),
            hooks: vec![],
        }.handshake().await
    }

    /// This turn's view of a shared plugin worker. Tools are listed again because a plugin's
    /// `check_fn` can change between turns; a busy worker keeps its last known list.
    pub(crate) async fn plugin_view(&self) -> Option<Self> {
        let Transport::Plugin(worker) = &self.transport else { return None };
        worker.check_admission().ok()?;
        let mut view = Self {
            transport: Transport::Plugin(worker.clone()),
            admission: None,
            version: self.version.clone(),
            next_id: 0,
            tools: BTreeMap::new(),
            prefix: self.prefix.clone(),
            hooks: self.hooks.clone(),
        };
        let listed = tokio::time::timeout(Duration::from_secs(5), view.list_tools()).await;
        worker.check_admission().ok()?;
        if !matches!(listed, Ok(Ok(()))) {
            view.tools = self.tools.clone();
        }
        Some(view)
    }

    async fn handshake(mut self) -> Result<Self> {
        let hello = tokio::time::timeout(Duration::from_secs(30), self.request("initialize", json!({"protocolVersion":VERSION, "capabilities":{}, "clientInfo":{"name":"hermes-desktop-rust","version":env!("CARGO_PKG_VERSION")}}))).await.context("MCP server did not answer initialize")??;
        let protocol = hello["protocolVersion"].as_str().context("No MCP protocol version")?;
        ensure!([VERSION, "2025-03-26", "2024-11-05"].contains(&protocol), "Unsupported MCP protocol version {protocol}");
        ensure!(hello.pointer("/capabilities/tools").is_some(), "MCP server does not offer tools");
        self.version = protocol.to_owned();
        self.hooks = hello.pointer("/capabilities/experimental/hermes/hooks").and_then(Value::as_array).map(|h| h.iter().filter_map(|v| v.as_str().map(str::to_owned)).collect()).unwrap_or_default();
        self.notify(json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await?;
        self.list_tools().await?;
        Ok(self)
    }

    async fn list_tools(&mut self) -> Result<()> {
        let mut cursor = None;
        let mut seen_cursors = std::collections::HashSet::<String>::new();
        loop {
            let params = cursor.take().map_or(json!({}), |c: String| json!({"cursor":c}));
            let page = self.request("tools/list", params).await?;
            let tools = page["tools"].as_array().context("Invalid MCP tools/list response")?;
            for tool in tools {
                let name = tool["name"].as_str().context("MCP tool without name")?;
                let exposed = format!("{}__{name}", self.prefix);
                ensure!(!name.is_empty() && exposed.len() <= 64 && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'_'|b'-')), "MCP tool name cannot be exposed to this model");
                ensure!(tool["inputSchema"].is_object(), "Missing MCP tool input schema");
                ensure!(self.tools.insert(exposed, tool.clone()).is_none(), "Duplicate MCP tool name");
            }
            ensure!(self.tools.len() <= 128, "MCP server exposes more than 128 tools");
            cursor = page.get("nextCursor").and_then(Value::as_str).map(str::to_owned);
            if let Some(c) = &cursor {
                ensure!(seen_cursors.len() < 32 && seen_cursors.insert(c.clone()), "Invalid MCP pagination");
            } else { break; }
        }
        Ok(())
    }

    fn http_request(&self, method: reqwest::Method, initialized: bool) -> Option<reqwest::RequestBuilder> {
        let Transport::Http { client, url, token, headers, session } = &self.transport else { return None };
        let mut req = client.request(method, url.clone()).header(ACCEPT, "application/json, text/event-stream");
        if initialized { req = req.header("MCP-Protocol-Version", &self.version); }
        for (name, value) in headers { req = req.header(name.as_str(), value.as_str()); }
        if let Some(session) = session { req = req.header("Mcp-Session-Id", session); }
        if let Some(token) = token { req = req.bearer_auth(token); }
        Some(req)
    }

    fn http(&self, body: Value) -> Option<reqwest::RequestBuilder> {
        Some(self.http_request(reqwest::Method::POST, body["method"] != "initialize")?.json(&body))
    }

    /// Bounded like a request: a server that accepts the connection and then stalls must not hold
    /// the turn before inference.
    async fn notify(&mut self, body: Value) -> Result<()> {
        if let Some(admission) = &self.admission {
            admission.verify_for_dispatch().await?;
        }
        tokio::time::timeout(REQUEST_TIMEOUT, self.notify_unbounded(body)).await
            .map_err(|_| anyhow::anyhow!("MCP server did not accept its initialization notification in time"))?
    }

    async fn notify_unbounded(&mut self, body: Value) -> Result<()> {
        self.check_admission()?;
        if matches!(self.transport, Transport::Plugin(_)) {
            return Ok(()); // The embedded worker is initialized by its request/reply handshake.
        }
        if let Transport::Stdio { stdin, .. } = &mut self.transport {
            stdin.write_all(format!("{body}\n").as_bytes()).await?; stdin.flush().await?; return Ok(());
        }
        let response = self.http(body).context("No transport")?.send().await?;
        ensure!(response.status().is_success(), "MCP initialization notification failed ({})", response.status());
        Ok(())
    }

    async fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        if let Transport::Plugin(worker) = &self.transport {
            return worker.request(method, params).await;
        }
        let limit = if method == "tools/call" { TOOL_TIMEOUT } else { REQUEST_TIMEOUT };
        self.request_within(method, params, limit).await
    }

    async fn request_within(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        tokio::time::timeout(limit, self.exchange(method, params)).await
            .with_context(|| format!("MCP {method} did not answer within {} seconds", limit.as_secs()))?
    }

    async fn exchange(&mut self, method: &str, params: Value) -> Result<Value> {
        if let Err(error) = self.verify_admission().await {
            if let Transport::Stdio { child, .. } = &mut self.transport {
                let _ = child.kill().await;
            }
            return Err(error);
        }
        self.next_id += 1;
        let id = self.next_id;
        let body = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        let msg: Value = if let Transport::Stdio { stdin, lines, .. } = &mut self.transport {
            stdin.write_all(format!("{body}\n").as_bytes()).await?; stdin.flush().await?;
            loop {
                let line = lines.next_line().await?.context("MCP server exited")?;
                ensure!(line.len() <= MAX_BYTES, "MCP response too large");
                let Ok(value) = serde_json::from_str::<Value>(&line) else { continue };
                if let Some(reply) = server_reply(&value) {
                    if let Some(admission) = &self.admission {
                        admission.check()?;
                    }
                    stdin.write_all(format!("{reply}\n").as_bytes()).await?;
                    stdin.flush().await?;
                }
                if value.get("id") == Some(&json!(id)) && value.get("method").is_none() { break value; }
            }
        } else {
            let response = self.http(body).context("No transport")?.send().await?;
            ensure!(response.status().is_success(), "MCP {method} returned HTTP {}", response.status());
            if method == "initialize" && let Transport::Http { session, .. } = &mut self.transport {
                *session = response.headers().get("Mcp-Session-Id").map(|h| h.to_str().map(str::to_owned)).transpose()?;
            }
            let sse = response.headers().get("Content-Type").and_then(|h| h.to_str().ok()).is_some_and(|v| v.starts_with("text/event-stream"));
            if sse {
                let mut events = response.bytes_stream().eventsource();
                let mut bytes = 0;
                loop {
                    let event = events.next().await.context("MCP stream closed without response")??;
                    bytes += event.data.len();
                    ensure!(bytes <= MAX_BYTES, "MCP response too large");
                    let value: Value = serde_json::from_str(&event.data)?;
                    if let Some(reply) = server_reply(&value) {
                        self.notify_unbounded(reply).await?;
                    }
                    if value.get("id") == Some(&json!(id)) && value.get("method").is_none() { break value; }
                }
            } else {
                let mut data = Vec::new();
                let mut chunks = response.bytes_stream();
                while let Some(chunk) = chunks.next().await {
                    let chunk = chunk?;
                    ensure!(data.len() + chunk.len() <= MAX_BYTES, "MCP response too large");
                    data.extend_from_slice(&chunk);
                }
                serde_json::from_slice(&data).context("Invalid MCP JSON response")?
            }
        };
        self.check_admission()?;
        ensure!(msg["jsonrpc"] == "2.0" && msg["id"] == id, "Mismatched MCP response");
        if let Some(error) = msg.get("error") { bail!("MCP {method} failed (code {})", error["code"]); }
        msg.get("result").cloned().context("Missing MCP result")
    }

    pub fn specs(&self) -> Vec<Value> {
        self.tools.iter().map(|(name,tool)| json!({"type":"function","function":{"name":name,"description":tool["description"].as_str().unwrap_or("External MCP tool"),"parameters":tool["inputSchema"]}})).collect()
    }
    pub fn contains(&self, name: &str) -> bool { self.tools.contains_key(name) }
    pub(crate) fn has_hook(&self, hook: &str) -> bool { self.hooks.iter().any(|h| h == hook) }
    /// Run a Hermes lifecycle hook on the server; its callbacks' non-null results.
    pub(crate) async fn hook(&mut self, hook: &str, kwargs: Value) -> Result<Vec<Value>> {
        let reply = self.request("hermes/hook", json!({"name": hook, "kwargs": kwargs})).await?;
        Ok(reply["results"].as_array().cloned().unwrap_or_default())
    }

    pub async fn call(&mut self, name: &str, args: &Value) -> Result<Value> {
        let tool = self.tools.get(name).context("Unknown MCP tool")?;
        ensure!(args.is_object(), "MCP arguments must be an object");
        self.request("tools/call", json!({"name":tool["name"],"arguments":args})).await
    }

    pub async fn close(&mut self) {
        let admitted = !matches!(self.transport, Transport::Http { session: Some(_), .. })
            || self.verify_admission().await.is_ok();
        match &mut self.transport {
            Transport::Http { session: Some(_), .. } if admitted => {
                if let Some(req) = self.http_request(reqwest::Method::DELETE, true) {
                    let _ = req.timeout(Duration::from_secs(2)).send().await;
                }
            }
            Transport::Stdio { child, .. } => { let _ = child.kill().await; }
            _ => {}
        }
    }

    fn check_admission(&self) -> Result<()> {
        if let Some(admission) = &self.admission {
            admission.check()?;
        }
        if let Transport::Plugin(worker) = &self.transport {
            worker.check_admission()?;
        }
        Ok(())
    }

    async fn verify_admission(&self) -> Result<()> {
        if let Some(admission) = &self.admission {
            return admission.verify_for_dispatch().await;
        }
        self.check_admission()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::post};

    #[tokio::test]
    async fn uninstalled_stdio_is_denied_before_spawn() {
        let home = tempfile::tempdir().unwrap();
        let record = crate::plugins::Installed {
            name: "missing".into(),
            enabled: true,
            ..Default::default()
        };
        let admission = PluginAdmission::new(home.path(), &record);
        let expected = admission.check().unwrap_err().to_string();
        let denied = Mcp::connect_installed_stdio(Stdio {
            command: "missing-mcp-fixture".into(),
            args: vec![],
            env: vec![],
            cwd: home.path().into(),
        }, "fixture", admission).await.err().unwrap();
        assert_eq!(denied.to_string(), expected);
    }

    /// A stdio server that reads requests and never answers. Skipped where there is no `sh`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_silent_stdio_server_ends_in_an_error_instead_of_hanging() {
        let mut child = tokio::process::Command::new("sh").args(["-c", "cat >/dev/null"])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut server = Mcp { transport: Transport::Stdio { child, stdin, lines }, admission: None, version: VERSION.into(), next_id: 0, tools: BTreeMap::new(), prefix: "t".into(), hooks: vec![] };
        let error = server.request_within("tools/call", json!({}), Duration::from_millis(200)).await.unwrap_err();
        assert!(error.to_string().contains("did not answer"), "{error}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stdio_replies_to_requests_while_waiting_for_a_tool() {
        let script = r#"read -r query
printf '%s\n' '{"jsonrpc":"2.0","method":"ping","id":"ping-id"}'
read -r pong
case "$pong" in *'"result":{}'*) ;; *) exit 1 ;; esac
printf '%s\n' '{"jsonrpc":"2.0","method":"other","id":"other-id"}'
read -r unsupported
case "$unsupported" in *'-32601'*) ;; *) exit 1 ;; esac
printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"finished":true}}'"#;
        let mut child = tokio::process::Command::new("sh").args(["-c", script])
            .stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped()).kill_on_drop(true).spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut server = Mcp { transport: Transport::Stdio { child, stdin, lines }, admission: None, version: VERSION.into(),
            next_id: 0, tools: BTreeMap::new(), prefix: "test".into(), hooks: vec![] };
        let reply = server.request_within("tools/call", json!({}), Duration::from_secs(2)).await.unwrap();
        assert_eq!(reply["finished"], true);
    }

    #[tokio::test]
    async fn stream_requests_are_answered_and_session_cleanup_uses_custom_headers() {
        use std::sync::{Arc, Mutex};
        let seen = Arc::new(Mutex::new(Vec::new()));
        let replies = seen.clone();
        let deleted = Arc::new(Mutex::new(None));
        let closed = deleted.clone();
        let route = post(move |headers: HeaderMap, Json(msg): Json<Value>| {
            let replies = replies.clone();
            async move {
                if msg.get("method").is_none() {
                    replies.lock().unwrap().push(msg);
                    return StatusCode::ACCEPTED.into_response();
                }
                if msg["method"] == "tools/call" {
                    let answer = json!({"jsonrpc":"2.0","id":msg["id"],"result":{"ok":true}});
                    let ping = json!({"jsonrpc":"2.0","id":"probe","method":"ping"});
                    let unknown = json!({"jsonrpc":"2.0","id":42,"method":"other"});
                    return ([("content-type","text/event-stream")],
                        format!("data: {ping}\n\ndata: {unknown}\n\ndata: {answer}\n\n")).into_response();
                }
                endpoint(headers, Json(msg)).await
            }
        }).delete(move |headers: HeaderMap| async move {
            *closed.lock().unwrap() = Some(headers);
            StatusCode::NO_CONTENT
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, Router::new().route("/mcp", route)).await.unwrap() });
        let mut client = Mcp::connect_http(&url, Some("fixture-token".into()), vec![("x-session-key".into(), "fixture".into())], "mcp").await.unwrap();
        assert_eq!(client.call("mcp__echo", &json!({})).await.unwrap()["ok"], true);
        assert_eq!(*seen.lock().unwrap(), vec![json!({"jsonrpc":"2.0","id":"probe","result":{}}),
            json!({"jsonrpc":"2.0","id":42,"error":{"code":-32601,"message":"Method not found"}})]);
        client.close().await;
        let headers = deleted.lock().unwrap().clone().unwrap();
        for (name, value) in [("x-session-key", "fixture"), ("authorization", "Bearer fixture-token"),
            ("mcp-session-id", "session-a"), ("mcp-protocol-version", VERSION)] {
            assert_eq!(headers.get(name).unwrap(), value);
        }
        server.abort();
    }

    async fn endpoint(headers: HeaderMap, Json(msg): Json<Value>) -> Response {
        assert_eq!(headers.get("authorization").unwrap(),"Bearer fixture-token");
        let id = &msg["id"];
        let ok = |value:Value| Json(json!({"jsonrpc":"2.0","id":id,"result":value}));
        if msg["method"] == "initialize" {
            assert_eq!(msg["params"]["protocolVersion"],VERSION);
            return ([("Mcp-Session-Id","session-a")],ok(json!({"protocolVersion":VERSION,"capabilities":{"tools":{}}}))).into_response();
        }
        assert_eq!(headers.get("mcp-session-id").unwrap(),"session-a");
        assert_eq!(headers.get("mcp-protocol-version").unwrap(),VERSION);
        match msg["method"].as_str().unwrap() {
            "notifications/initialized" => StatusCode::ACCEPTED.into_response(),
            "tools/list" => ok(json!({"tools":[{"name":"echo","description":"Echo a value","inputSchema":{"type":"object"}}]})).into_response(),
            "tools/call" => {
                let reply = json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":msg["params"]["arguments"]["value"]}]}});
                ([("content-type","text/event-stream")], format!("event: message\ndata: {reply}\n\n")).into_response()
            }
            _ => StatusCode::BAD_REQUEST.into_response(),
        }
    }

    #[tokio::test] async fn streamable_http_negotiates_then_executes_discovered_tool() {
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr=listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener,Router::new().route("/mcp",post(endpoint))).await.unwrap(); });
        let mut client=Mcp::connect(&format!("http://{addr}/mcp"),Some("fixture-token".into())).await.unwrap();
        assert!(client.contains("mcp__echo"));
        assert_eq!(client.specs()[0]["function"]["name"],"mcp__echo");
        assert_eq!(client.call("mcp__echo",&json!({"value":"worked"})).await.unwrap()["content"][0]["text"],"worked");
        assert!(client.call("mcp__missing",&json!({})).await.is_err());
    }
}

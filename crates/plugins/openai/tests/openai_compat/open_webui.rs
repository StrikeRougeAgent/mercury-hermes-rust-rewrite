//! Stock browser client, local fixture provider, isolated server and browser profiles.
//! No script is injected into the client. Drive the published UI through Chromium.
use super::*;
use futures_util::{SinkExt, StreamExt};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::time::{sleep, timeout};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async, tungstenite::Message};

const WEBUI_VERSION: &str = "0.14.3";
const QUESTION: &str = "narrated approval";
const PAUSE: Duration = Duration::from_millis(100);

struct Process(Child);

impl Process {
    fn start(cmd: &mut Command) -> Self {
        Self(cmd.stdin(Stdio::null()).spawn().unwrap())
    }

    fn running(&mut self) {
        assert!(
            self.0.try_wait().unwrap().is_none(),
            "Fixture process exited"
        );
    }
}

impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().is_ok_and(|s| s.is_none()) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn isolated(name: &str, home: &Path) -> Command {
    let path = PathBuf::from(env::var_os(name).unwrap_or_else(|| panic!("Set {name}")));
    assert!(
        path.is_absolute() && path.is_file(),
        "Expected a local executable for {name}"
    );
    let mut program = Command::new(path);
    fs::create_dir(home).unwrap();
    program.env_clear().current_dir(home);
    for key in [
        "PATH",
        "SystemRoot",
        "LANG",
        "LC_ALL",
        "TMPDIR",
        "TEMP",
        "TMP",
    ] {
        if let Some(value) = env::var_os(key) {
            program.env(key, value);
        }
    }
    for key in [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "XDG_CONFIG_HOME",
        "XDG_CACHE_HOME",
    ] {
        program.env(key, home);
    }
    program
}

async fn webui(root: &Path, gateway: &RunningGateway) -> (Process, String) {
    let home = root.join("webui");
    let mut program = isolated("MERCURY_TEST_OPEN_WEBUI", &home);
    let socket = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = socket.local_addr().unwrap();
    let url = format!("http://{addr}");
    program
        // The stock CLI sets up the wheel's frontend and generates its key
        // inside the disposable working directory.
        .args(["serve", "--host", "127.0.0.1", "--port"])
        .arg(addr.port().to_string())
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("DATA_DIR", home.join("data"))
        .env("STATIC_DIR", home.join("static"))
        .env("WEBUI_URL", &url)
        .env("CORS_ALLOW_ORIGIN", &url)
        .env("DEFAULT_LOCALE", "en-US")
        .env("WEBUI_AUTH", "false")
        .env("USE_SLIM_DOCKER", "true")
        .env("OFFLINE_MODE", "true")
        .env("ENABLE_OLLAMA_API", "false")
        .env("ENABLE_OPENAI_API", "true")
        .env("OPENAI_API_BASE_URL", format!("{}/v1", gateway.http_url()))
        .env("OPENAI_API_KEY", gateway.token())
        // Mercury owns tool execution. Keep the client's own tool catalog out
        // of Chat Completions, and persist partial output across the reload.
        .env("DEFAULT_MODEL_PARAMS", r#"{"function_calling":"legacy"}"#)
        .env("ENABLE_REALTIME_CHAT_SAVE", "true")
        .env("DEFAULT_MODELS", MODEL);
    for option in [
        "ENABLE_TITLE_GENERATION",
        "ENABLE_TAGS_GENERATION",
        "ENABLE_FOLLOW_UP_GENERATION",
        "ENABLE_SEARCH_QUERY_GENERATION",
        "ENABLE_AUTOCOMPLETE_GENERATION",
        "ENABLE_VERSION_UPDATE_CHECK",
    ] {
        program.env(option, "false");
    }
    drop(socket);
    let mut child = Process::start(&mut program);
    let client = http();
    timeout(Duration::from_secs(90), async {
        loop {
            child.running();
            if let Ok(reply) = client.get(format!("{url}/api/version")).send().await
                && reply.status().is_success()
            {
                let version = reply.json::<Value>().await.unwrap();
                assert_eq!(
                    version["version"], WEBUI_VERSION,
                    "Use the pinned stock release"
                );
                break;
            }
            sleep(PAUSE).await;
        }
    })
    .await
    .expect("Open WebUI did not become ready");
    (child, url)
}

struct Page {
    socket: WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>,
    next: u64,
}

impl Page {
    async fn open(root: &Path) -> (Process, Self) {
        let home = root.join("browser");
        let mut cmd = isolated("MERCURY_TEST_CHROMIUM", &home);
        let profile = home.join("profile");
        cmd.args([
            "--headless",
            "--lang=en-US",
            "--disable-background-networking",
            "--no-first-run",
            "--disable-extensions",
            "--disable-sync",
            "--remote-debugging-address=127.0.0.1",
            "--remote-debugging-port=0",
            "--window-size=1280,900",
            "--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1, EXCLUDE localhost",
        ])
        .arg(format!("--user-data-dir={}", profile.display()))
        .arg("about:blank");
        let mut browser = Process::start(&mut cmd);
        let endpoint = loop {
            browser.running();
            if let Ok(file) = fs::read_to_string(profile.join("DevToolsActivePort"))
                && let Some(port) = file.lines().next().and_then(|s| s.parse::<u16>().ok())
            {
                let url = format!("http://127.0.0.1:{port}/json/list");
                let tabs = http()
                    .get(url)
                    .send()
                    .await
                    .unwrap()
                    .json::<Vec<Value>>()
                    .await
                    .unwrap();
                if let Some(page) = tabs
                    .iter()
                    .find(|tab| tab["type"] == "page" && tab["url"] == "about:blank")
                {
                    let endpoint = page["webSocketDebuggerUrl"].as_str().unwrap();
                    assert!(endpoint.starts_with(&format!("ws://127.0.0.1:{port}/devtools/page/")));
                    break endpoint.to_owned();
                }
            }
            sleep(PAUSE).await;
        };
        let (socket, _) = connect_async(endpoint).await.unwrap();
        (browser, Self { socket, next: 0 })
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        self.next += 1;
        let cmd = json!({"id":self.next,"method":method,"params":params});
        self.socket
            .send(Message::Text(cmd.to_string().into()))
            .await
            .unwrap();
        loop {
            let frame = self.socket.next().await.unwrap().unwrap();
            let Message::Text(text) = frame else {
                continue;
            };
            let reply: Value = serde_json::from_str(&text).unwrap();
            if reply["id"] == self.next {
                assert!(reply.get("error").is_none(), "{method}: {}", reply["error"]);
                return reply["result"].clone();
            }
        }
    }

    async fn element(&mut self, css: &str) -> u64 {
        let doc = self.call("DOM.getDocument", json!({})).await;
        let node = self
            .call(
                "DOM.querySelector",
                json!({"nodeId":doc["root"]["nodeId"],"selector":css}),
            )
            .await;
        node["nodeId"].as_u64().unwrap()
    }

    async fn rendered(&mut self) -> String {
        let tree = self.call("Accessibility.getFullAXTree", json!({})).await;
        tree["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|node| node["role"]["value"] == "StaticText")
            .filter_map(|node| node["name"]["value"].as_str())
            // Streaming text can be exposed as one accessibility node per word.
            .flat_map(str::split_whitespace)
            .collect::<Vec<_>>()
            .join(" ")
    }

    async fn click(&mut self, button: Value) {
        self.call("DOM.scrollIntoViewIfNeeded", button.clone())
            .await;
        let bounds = self.call("DOM.getBoxModel", button).await;
        let points = &bounds["model"]["border"];
        let center =
            |i: usize| (points[i].as_f64().unwrap() + points[i + 4].as_f64().unwrap()) / 2.0;
        for kind in ["mousePressed", "mouseReleased"] {
            self.call(
                "Input.dispatchMouseEvent",
                json!({"type":kind,"x":center(0),"y":center(1),"button":"left","clickCount":1}),
            )
            .await;
        }
    }
}

impl Page {
    async fn wait_for(&mut self, selector: &str) -> u64 {
        for _ in 0..200 {
            let node = self.element(selector).await;
            if node != 0 {
                return node;
            }
            sleep(PAUSE).await;
        }
        panic!(
            "Could not find {selector} on fixture page: {}",
            self.rendered().await.chars().take(240).collect::<String>()
        );
    }

    async fn wait_for_text(&mut self, target: &str) -> String {
        for _ in 0..350 {
            let content = self.rendered().await;
            if content.contains(target) {
                return content;
            }
            sleep(PAUSE).await;
        }
        panic!(
            "Expected {target} on fixture page: {}",
            self.rendered().await.chars().take(240).collect::<String>()
        );
    }

    async fn reconnect(&mut self, url: &str) {
        let frame = self.call("Page.getFrameTree", json!({})).await;
        let original = &frame["frameTree"]["frame"];
        let chat = original["url"].as_str().unwrap();
        assert!(
            chat.starts_with(&format!("{url}/c/")),
            "Expected a persisted chat"
        );
        self.call("Page.reload", json!({"ignoreCache":true})).await;
        loop {
            let tree = self.call("Page.getFrameTree", json!({})).await;
            let reloaded = &tree["frameTree"]["frame"];
            if reloaded["loaderId"] != original["loaderId"] && reloaded["url"] == chat {
                break;
            }
            sleep(PAUSE).await;
        }
        self.wait_for_text(QUESTION).await;
    }

    async fn dismiss_release_notes(&mut self) {
        // First launch puts the editor in the DOM behind a modal. Use its
        // actual confirmation button so the choice survives both reloads.
        let mut clicks = 0;
        for _ in 0..55 {
            let tree = self.call("Accessibility.getFullAXTree", json!({})).await;
            let button = tree["nodes"].as_array().unwrap().iter().find(|node| {
                node["role"]["value"] == "button" && node["name"]["value"] == "Okay, Let's Go!"
            });
            if let Some(button) = button {
                // The dialog animates in and can briefly intercept input.
                // Re-query that specific button until the modal is gone.
                self.click(json!({"backendNodeId": button["backendDOMNodeId"]}))
                    .await;
                clicks += 1;
                sleep(Duration::from_millis(400)).await;
            } else if clicks > 0 {
                return;
            } else {
                sleep(PAUSE).await;
            }
        }
        panic!(
            "Release notes did not dismiss after {clicks} clicks: {}",
            self.rendered().await.chars().take(240).collect::<String>()
        );
    }

    async fn submit(&mut self, url: &str) {
        self.call(
            "Page.navigate",
            json!({"url":format!("{url}/?models={MODEL}")}),
        )
        .await;
        self.dismiss_release_notes().await;
        let field = self.wait_for("#chat-input").await;
        self.call("DOM.focus", json!({"nodeId":field})).await;
        self.call("Input.insertText", json!({"text":QUESTION}))
            .await;
        let button = self.wait_for("#send-message-button:not([disabled])").await;
        self.click(json!({"nodeId":button})).await;
    }
}

async fn run_client(
    dir: &Path,
    library: &Library,
    provider: &Provider,
    url: &str,
    release: Arc<AtomicBool>,
) {
    let (_browser, mut page) = Page::open(dir).await;
    page.submit(url).await;
    page.wait_for_text("checking fixture now").await;
    let sessions = library.sessions(None).unwrap();
    assert_eq!(sessions.len(), 1);
    let marker = library
        .session_dir(&sessions[0].id)
        .unwrap()
        .join("workspace/fixture-marker.txt");
    wait_for_provider_requests(provider, 2).await;
    assert_eq!(fs::read_to_string(&marker).unwrap().trim(), "marker");

    // Reconnect to the persisted chat while the tool result is waiting on
    // the second model request. Never submit a replacement user message.
    page.reconnect(url).await;
    release.store(true, Ordering::Release);
    let content = page.wait_for_text(REPLY).await;
    assert_eq!(content.matches(REPLY).count(), 1);
    assert!(!content.contains("fixture-marker.txt"));
    // Also check the durable chat. A transient streaming bubble is insufficient.
    page.reconnect(url).await;
    let saved = page.wait_for_text(REPLY).await;
    assert_eq!(saved.matches(REPLY).count(), 1);
    assert_eq!(provider.requests.load(Ordering::Relaxed), 2);
    assert_eq!(library.sessions(None).unwrap().len(), 1);
    assert_eq!(fs::read_to_string(marker).unwrap().lines().count(), 1);
    page.call("Browser.close", json!({})).await;
}

#[tokio::test]
#[ignore = "needs Open WebUI 0.14.3 and a Chromium executable, see the plugin README"]
async fn stock_open_webui_renders_one_answer_after_a_tool_and_a_reload() {
    let root = TempDir::new().unwrap();
    let home = root.path().join("gateway");
    let library = Library::open(&home).unwrap();
    // Chat declines interactive prompts. This temporary profile sees only
    // a fixed responder whose sole command appends a workspace marker.
    let changes = json!({"approval_mode":"off","plugin_auto_update":false});
    mercury_engine::settings::ProfileSettings::update(&library, changes.as_object().unwrap())
        .unwrap();
    let release = Arc::new(AtomicBool::new(false));
    let provider = Provider::start_gated(release.clone()).await;
    let gateway = launch(&home, &provider).await;
    let (_webui, url) = webui(root.path(), &gateway).await;
    timeout(
        Duration::from_secs(120),
        run_client(root.path(), &library, &provider, &url, release),
    )
    .await
    .expect("Browser did not complete the fixture turn");
    gateway.shutdown().await.unwrap();
}

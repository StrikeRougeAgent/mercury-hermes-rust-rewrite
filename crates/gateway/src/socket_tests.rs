use super::{Config, Gateway, GatewayConfig, PROTOCOL, TICKET_PREFIX};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{fs, time::Duration};
use tokio::time::{Instant, sleep, timeout};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::HeaderValue},
};

#[tokio::test]
async fn a_scoped_controller_cannot_settle_an_operators_tool_approval() {
    use super::client::{ClientOptions, GatewayClient};
    use super::permissions::{SessionGrant, SessionOperation};
    use super::{Approval, ApprovalAction, EffectActor, EffectIdentity};

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
        .await
        .unwrap();
    let native = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    native
        .connect_local_grant(&gateway.http_url(), &ticket)
        .await
        .unwrap();
    let created = native
        .request("session.create", json!({"title":"Owned approval"}))
        .await
        .unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    native
        .request("session.resume", json!({"session_id":sid}))
        .await
        .unwrap();

    let (answer, decided) = async_channel::bounded(1);
    {
        let session = gateway.shared.session(&sid).await.unwrap();
        let mut view = super::lock(&session.view);
        let identity = EffectIdentity {
            profile: gateway.shared.profile_id.clone(),
            session: sid.clone(),
            workspace: None,
            actor: EffectActor::operator(None),
            execution_generation: view.generation,
            route_generation: None,
        };
        view.approvals.insert("tool-once".into(), Approval {
            payload: json!({"prompt_id":"tool-once"}),
            action: ApprovalAction::Tool(answer),
            tool: Some("get_current_time".into()),
            expires_ms: i64::MAX,
            timeout: tokio_util::sync::CancellationToken::new(),
            identity: Some(identity),
        });
    }

    // A scoped controller holds Control on this session but did not ask for the tool.
    let grant = SessionGrant {
        actor: "delegated-worker".into(),
        sessions: [sid.clone()].into(),
        operations: [
            SessionOperation::Read,
            SessionOperation::Submit,
            SessionOperation::Control,
        ]
        .into(),
    };
    let scoped_ticket = gateway.shared.issue_scoped_ticket(grant).unwrap();
    let scoped = GatewayClient::new(ClientOptions::default());
    scoped
        .connect_scoped_grant(&gateway.http_url(), &scoped_ticket)
        .await
        .unwrap();
    let refused = scoped
        .request(
            "approval.respond",
            json!({"session_id":sid,"prompt_id":"tool-once","execution_generation":0,"choice":"once"}),
        )
        .await
        .unwrap_err();
    assert_eq!(refused.reason(), Some("approval_owned_by_another_actor"));
    assert!(
        decided.try_recv().is_err(),
        "a refused settle must not execute the tool"
    );
    scoped.close();

    // The operator that admitted the turn settles it on the same transport.
    let settled = native
        .request(
            "approval.respond",
            json!({"session_id":sid,"prompt_id":"tool-once","execution_generation":0,"choice":"once"}),
        )
        .await
        .unwrap();
    assert_eq!(settled["status"], "resolved");
    assert_eq!(decided.try_recv(), Ok(true));
    native.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn reconnect_recovers_delegations_for_the_attached_parent_only() {
    use super::client::{ClientOptions, GatewayClient};
    use super::permissions::{SessionGrant, SessionOperation};
    use hermes_engine::subagents::Progress;
    use std::collections::BTreeMap;

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({"title":"Delegating parent"})).await.unwrap();
    let parent = created["session_id"].as_str().unwrap();
    client.request("session.close", json!({"session_id":parent})).await.unwrap();
    let dir = gateway.shared.library.session_dir(parent).unwrap();
    let ledger = BTreeMap::from([
        ("active".into(), Progress {
            id:"active".into(), delegation_id:"batch".into(), status:"running".into(), ..Default::default()
        }),
        ("finished".into(), Progress {
            id:"finished".into(), delegation_id:"batch".into(), status:"completed".into(),
            summary:Some("Saved answer".into()), task_index:1, ..Default::default()
        }),
    ]);
    let ledger: BTreeMap<String, Progress> = ledger;
    fs::write(dir.join("delegations.json"), serde_json::to_vec(&ledger).unwrap()).unwrap();

    let resumed = client.request("session.resume", json!({"session_id":parent})).await.unwrap();
    assert_eq!(resumed["delegations"][0]["status"], "interrupted");
    assert_eq!(resumed["delegations"][1]["summary"], "Saved answer");
    let batch = client.request("delegation.list", json!({"session_id":parent,"id":"batch"})).await.unwrap();
    assert_eq!(batch["results"].as_array().unwrap().len(), 2);

    let ticket = gateway.shared.issue_scoped_ticket(SessionGrant {
        actor: "limited reader".into(),
        sessions: [parent.to_owned()].into(),
        operations: [SessionOperation::Read, SessionOperation::Control].into(),
    }).unwrap();
    let scoped = GatewayClient::new(ClientOptions::default());
    scoped.connect_scoped_grant(&gateway.http_url(), &ticket).await.unwrap();
    let restricted = scoped.request("session.resume", json!({"session_id":parent})).await.unwrap();
    assert!(restricted.get("delegations").is_none());
    for method in ["delegation.list", "delegation.cancel"] {
        assert!(scoped.request(method, json!({"session_id":parent,"id":"batch"})).await.is_err());
    }
    scoped.close();

    let other = client.request("session.create", json!({"title":"Independent conversation"})).await.unwrap();
    let other = other["session_id"].as_str().unwrap();
    let result = client.request("delegation.cancel", json!({"session_id":other,"id":"batch"})).await.unwrap();
    assert_eq!(result["results"], json!([]));
    assert_eq!(result["cancelled"], 0);
    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugin_inventory_reports_revocation_and_keeps_the_saved_enablement() {
    use super::client::{ClientOptions, GatewayClient};
    use hermes_engine::plugins::{CatalogEntry, Installed, PluginPolicy, PluginProvenance, PluginSource, Revocation, write_policy};
    let profile = tempfile::tempdir().unwrap();
    let root = profile.path();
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
    let gateway = Gateway::start(GatewayConfig::new(root, Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let list = client.request("plugins.list", json!({})).await.unwrap();
    assert_eq!(list["plugins"][0]["provenance"]["state"], "trusted");
    assert_eq!(list["portable_mcp_servers"], json!(["fixture"]));
    assert_eq!(list["contract"]["contract"], "hermes.plugin.sdk");
    assert_eq!(list["contract"]["version"], 1);
    assert_eq!(list["contract"]["unsupported"], json!(["model_provider", "terminal_provider",
        "browser_provider", "secret_store", "cron", "delegation", "desktop"]),
        "the extension contract travels with the inventory");
    assert_eq!(list["plugins"][0]["unsupported"], json!([]),
        "a plugin with nothing refused reports an empty list");

    write_policy(root, &PluginPolicy {
        revocations: vec![Revocation::Plugin { name: "portable-fixture".into() }],
        ..Default::default()
    }).unwrap();
    let list = client.request("plugins.list", json!({})).await.unwrap();
    assert_eq!(list["plugins"][0]["enabled"], true);
    assert_eq!(list["plugins"][0]["provenance"]["state"], "revoked");
    assert_eq!(list["portable_mcp_servers"], json!([]));
    let mcp = client.request("mcp.servers.list", json!({})).await.unwrap();
    let row = mcp["servers"].as_array().unwrap().iter()
        .find(|row| row["plugin"] == "portable-fixture").unwrap();
    assert_eq!(row["enabled"], false);
    assert_eq!(row["provenance"]["state"], "revoked");
}

#[cfg(windows)]
#[tokio::test]
async fn deleting_a_bot_releases_its_embedded_python_file_lock() {
    use super::client::{ClientOptions, GatewayClient};
    use hermes_engine::plugins::{Installed, python_host};

    if python_host().is_none() {
        eprintln!("Build hermes-python-host to exercise the embedded plugin in this test");
        return;
    }

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
        .await
        .unwrap();
    let library = &gateway.shared.library;
    let bot = library.create_bot("Lock Fixture", "", "", "").unwrap();
    let home = library.bot_profile(&bot.name).unwrap();
    let plugins = home.join("plugins");
    let plugin = plugins.join("hold-file");
    fs::create_dir_all(&plugin).unwrap();
    fs::write(plugin.join("plugin.yaml"), "name: hold-file\nversion: 1.0.0\n").unwrap();
    fs::write(
        plugin.join("__init__.py"),
        r#"
from pathlib import Path
import os

def register(ctx):
    global held
    held = (Path(os.environ["PLUGIN_DATA"]) / "held.txt").open("w")
    held.write("held by the embedded plugin")
    held.flush()
"#,
    )
    .unwrap();
    super::install_python_fixture(&home, Installed {
        name: "hold-file".into(),
        title: "Hold file".into(),
        enabled: true,
        servers: vec!["python".into()],
        ..Default::default()
    });

    let runtime = gateway.shared.plugin_runtime(&home).await;
    let statuses = runtime.inventory().await;
    assert_eq!(statuses.len(), 1);
    assert!(statuses[0].issue.is_none(), "{:?}", statuses[0].issue);
    let held = home.join("plugin-data/hold-file/held.txt");
    assert!(held.is_file());
    assert!(fs::remove_file(&held).is_err(), "the plugin must hold the file open");

    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let result = client.request("catalog.bot.delete", json!({"name": bot.name})).await.unwrap();
    assert_eq!(result["deleted"], true);
    assert!(!home.exists());
    assert!(runtime.inventory().await.is_empty());

    client.close();
    gateway.shutdown().await.unwrap();
}

fn request(id: u64, method: &str, params: Value) -> Message {
    Message::Text(
        json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
            .to_string()
            .into(),
    )
}

fn response(frame: Message) -> Value {
    match frame {
        Message::Text(text) => serde_json::from_str(&text).unwrap(),
        other => panic!("expected JSON-RPC response, got {other:?}"),
    }
}

#[tokio::test]
async fn closing_a_stalled_writer_has_a_deadline() {
    use std::{
        convert::Infallible,
        pin::Pin,
        sync::atomic::{AtomicUsize, Ordering},
        task::{Context, Poll},
    };

    struct StalledWriter(AtomicUsize);
    impl futures_util::Sink<()> for StalledWriter {
        type Error = Infallible;

        fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> { Poll::Ready(Ok(())) }
        fn start_send(self: Pin<&mut Self>, _: ()) -> Result<(), Self::Error> { Ok(()) }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> { Poll::Ready(Ok(())) }
        fn poll_close(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Poll::Pending
        }
    }

    let mut writer = StalledWriter(AtomicUsize::new(0));
    timeout(super::SOCKET_CLOSE_TIMEOUT + Duration::from_secs(1), super::close_websocket(&mut writer))
        .await.expect("a peer that stops reading must not stall teardown");
    assert!(writer.0.load(Ordering::Relaxed) > 0);
}

#[tokio::test]
async fn keepalives_are_serviced_during_ordered_shell_capture() {
    let profile = tempfile::tempdir().unwrap();
    let cwd = profile.path().join("workspace");
    fs::create_dir(&cwd).unwrap();
    #[cfg(windows)]
    let capture = {
        if !std::process::Command::new("python.exe")
            .arg("--version")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            return;
        }
        fs::write(
            cwd.join("capture.py"),
            "from pathlib import Path\nimport time\nPath('started').touch()\nfor _ in range(400):\n    if Path('release').exists():\n        break\n    time.sleep(0.02)\nprint('complete')\n",
        )
        .unwrap();
        "python.exe capture.py"
    };
    #[cfg(unix)]
    let capture = "echo ready > started; sleep 5; echo complete";

    let gateway = Gateway::start(GatewayConfig::new(profile.path(), Config::from_env()))
        .await
        .unwrap();
    let ticket = gateway.shared.issue_ticket().unwrap();
    let mut upgrade = format!("{}?native_dial=1", gateway.websocket_url())
        .into_client_request()
        .unwrap();
    upgrade.headers_mut().insert(
        "sec-websocket-protocol",
        HeaderValue::from_str(&format!("{PROTOCOL}, {TICKET_PREFIX}{ticket}")).unwrap(),
    );
    let (mut socket, _) = connect_async(upgrade).await.unwrap();
    let ready = response(socket.next().await.unwrap().unwrap());
    assert_eq!(ready["params"]["type"], "gateway.ready");

    socket
        .send(request(
            1,
            "session.create",
            json!({"source":"tui","cwd":cwd}),
        ))
        .await
        .unwrap();
    let session = response(socket.next().await.unwrap().unwrap());
    let id = session["result"]["session_id"].as_str().unwrap();
    socket
        .send(request(
            2,
            "shell.exec",
            json!({"session_id":id,"command":capture}),
        ))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while !cwd.join("started").is_file() {
        assert!(Instant::now() < deadline, "shell capture never started");
        sleep(Duration::from_millis(10)).await;
    }
    socket
        .send(request(3, "runtime.describe", json!({})))
        .await
        .unwrap();
    let wire_ping = b"shell keepalive";
    socket
        .send(Message::Ping(wire_ping.to_vec().into()))
        .await
        .unwrap();
    let pong = timeout(Duration::from_secs(2), socket.next())
        .await
        .expect("WebSocket ping stalled behind shell capture")
        .unwrap()
        .unwrap();
    assert_eq!(pong, Message::Pong(wire_ping.to_vec().into()));

    socket
        .send(request(4, "gateway.ping", json!({})))
        .await
        .unwrap();
    let pong = response(
        timeout(Duration::from_secs(2), socket.next())
            .await
            .expect("gateway.ping stalled behind shell capture")
            .unwrap()
            .unwrap(),
    );
    assert_eq!(pong["id"], 4);
    assert_eq!(pong["result"]["ok"], true);

    // Exceed the pending request capacity while capture is still ahead of the burst.
    for id in 5..=16 {
        socket
            .send(request(id, "runtime.describe", json!({})))
            .await
            .unwrap();
    }

    #[cfg(windows)]
    fs::write(cwd.join("release"), "").unwrap();
    timeout(Duration::from_secs(8), async {
        let capture = response(socket.next().await.unwrap().unwrap());
        assert_eq!(capture["id"], 2);
        assert_eq!(
            capture["result"]["stdout"].as_str().unwrap().trim(),
            "complete"
        );
        for id in std::iter::once(3).chain(5..=16) {
            let describe = response(socket.next().await.unwrap().unwrap());
            assert_eq!(describe["id"], id);
            assert!(describe["result"]["profile_id"].is_string());
        }
    })
    .await
    .unwrap();
    socket.close(None).await.unwrap();
    gateway.shutdown().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn a_backed_up_subscription_gets_a_recoverable_gap_while_its_sibling_continues() {
    use super::client::{ClientMessage, ClientOptions, GatewayClient};

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(
        profile.path(),
        Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        },
    ))
    .await
    .unwrap();
    let a = gateway
        .shared
        .library
        .create_session(None, Some("Backed-up A"))
        .unwrap()
        .id;
    let b = gateway
        .shared
        .library
        .create_session(None, Some("Sibling B"))
        .unwrap()
        .id;
    let client = GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        ..ClientOptions::default()
    });
    let mut events = client.subscribe();
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    client.request("session.resume", json!({"session_id":a})).await.unwrap();
    client.request("session.resume", json!({"session_id":b})).await.unwrap();

    let session_a = gateway.shared.session(&a).await.unwrap();
    let session_b = gateway.shared.session(&b).await.unwrap();
    for index in 0..300 {
        gateway.shared.emit(&session_a, "message.delta", json!({"text":"a","offset":index}));
    }
    gateway.shared.emit(&session_b, "message.complete", json!({"status":"complete","text":"Sibling B"}));

    let mut gap = None;
    let mut sibling = None;
    while gap.is_none() || sibling.is_none() {
        let message = timeout(Duration::from_secs(5), events.recv()).await.expect("gateway event timed out").expect("gateway event stream closed");
        let ClientMessage::Event(event) = message else { continue };
        if event["type"] == "session.replay_gap" && event["session_id"] == a {
            gap = Some(event);
        } else if event["type"] == "message.complete" && event["session_id"] == b {
            sibling = Some(event);
        }
    }
    let gap = gap.unwrap();
    assert_eq!(gap["session_id"], a);
    assert!(gap.get("seq").is_none() || gap["seq"].is_null());
    assert_eq!(gap["payload"]["snapshot_required"], true);
    assert_eq!(gap["payload"]["reason"], "backpressure");
    assert!(gap["payload"]["latest_seq"].as_u64().unwrap() >= 257);
    assert!(gap["payload"]["replay_epoch"].is_string());
    assert_eq!(sibling.unwrap()["payload"]["text"], "Sibling B");
    assert_eq!(client.request("gateway.ping", json!({})).await.unwrap()["ok"], true);

    let resumed = client.request("session.resume", json!({"session_id":a})).await.unwrap();
    assert_eq!(resumed["session_id"], a);
    assert_eq!(resumed["snapshot_required"], true);
    gateway.shared.emit(&session_a, "message.complete", json!({"status":"complete","text":"A after gap"}));
    loop {
        let message = timeout(Duration::from_secs(5), events.recv()).await.expect("post-resume event timed out").expect("post-resume event stream closed");
        let ClientMessage::Event(event) = message else { continue };
        if event["type"] == "message.complete" && event["session_id"] == a {
            assert_eq!(event["payload"]["text"], "A after gap");
            break;
        }
    }
    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn prompt_background_admits_a_background_receipt() {
    use super::client::{ClientError, ClientOptions, GatewayClient};
    use super::lock;

    let profile = tempfile::tempdir().unwrap();
    let gateway = Gateway::start(GatewayConfig::new(
        profile.path(),
        Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: "http://127.0.0.1:1/v1".into(),
            model: "fixture".into(),
            api_key: String::new(),
        },
    ))
    .await
    .unwrap();
    let client = GatewayClient::new(ClientOptions {
        heartbeat_interval: Duration::ZERO,
        heartbeat_deadline: Duration::ZERO,
        ..ClientOptions::default()
    });
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({"title":"Background target"})).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();

    let receipt = client
        .request(
            "prompt.background",
            json!({"session_id":sid,"submission_id":"bg-test-1","text":"run in background"}),
        )
        .await
        .unwrap();
    let admission_id = receipt["admission_id"].as_str().unwrap().to_owned();
    assert!(!admission_id.is_empty());
    assert_eq!(receipt["task_id"], "bg-test-1");
    assert_eq!(receipt["ref"]["session_id"], sid);

    // The admission carries the Background origin marker (a pinned-route flag
    // the Chat origin leaves unset) rather than a foreground chat admission.
    let live = gateway.shared.session(&sid).await.unwrap();
    {
        let view = lock(&live.view);
        let stored = view
            .authority
            .receipts
            .iter()
            .find(|receipt| receipt.input_id.as_deref() == Some("bg-test-1"))
            .expect("background admission is retained");
        assert_eq!(stored.id, admission_id);
        assert_eq!(stored.text, "run in background");
        assert_eq!(stored.model_route_pinned, Some(false));
        assert!(!stored.unattended);
    }

    // Retrying the same submission identity returns the same receipt.
    let retry = client
        .request(
            "prompt.background",
            json!({"session_id":sid,"submission_id":"bg-test-1","text":"run in background"}),
        )
        .await
        .unwrap();
    assert_eq!(retry["admission_id"], admission_id);

    // Without a caller identity the gateway mints a bg_ task id (upstream shape).
    let generated = client
        .request(
            "prompt.background",
            json!({"session_id":sid,"text":"second background task"}),
        )
        .await
        .unwrap();
    let task_id = generated["task_id"].as_str().unwrap();
    assert!(task_id.starts_with("bg_"), "{generated}");
    {
        let view = lock(&live.view);
        assert!(view
            .authority
            .receipts
            .iter()
            .any(|receipt| receipt.input_id.as_deref() == Some(task_id)));
    }

    for params in [
        json!({"session_id":sid}),
        json!({"session_id":sid,"text":"  "}),
        json!({"session_id":sid,"text":"ok","submission_id":"x".repeat(257)}),
    ] {
        let error = client.request("prompt.background", params).await.unwrap_err();
        assert!(
            matches!(&error, ClientError::Rpc { code: Some(-32602), data, .. } if data["reason"] == "invalid_params"),
            "expected invalid_params like prompt.submit, got {error:?}"
        );
    }

    // prompt.submit keeps its own error shape for the same bad text.
    let error = client
        .request("prompt.submit", json!({"session_id":sid,"text":""}))
        .await
        .unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc { code: Some(-32602), data, .. } if data["reason"] == "invalid_params"),
        "expected invalid_params from prompt.submit, got {error:?}"
    );

    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_cwd_set_reroots_the_live_engine_and_resume_honors_it() {
    use super::client::{ClientError, ClientOptions, GatewayClient};
    use super::{Settings, lock};

    let profile = tempfile::tempdir().unwrap();
    let root = profile.path().to_owned();
    let old_dir = tempfile::tempdir().unwrap();
    let new_dir = tempfile::tempdir().unwrap();
    let canonical_new = new_dir.path().canonicalize().unwrap();
    let canonical_old = old_dir.path().canonicalize().unwrap();

    let gateway = Gateway::start(GatewayConfig::new(&root, Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({
        "title":"Cwd fixture", "cwd": old_dir.path().to_str().unwrap()
    })).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let live = gateway.shared.session(&sid).await.unwrap();
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_old.as_path());

    // A missing directory and an unknown session fail like sibling mutations.
    let error = client.request("session.cwd.set", json!({
        "session_id":sid, "cwd": new_dir.path().join("missing")
    })).await.unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc { code: Some(-32602), data, .. } if data["reason"] == "invalid_params"),
        "expected invalid_params for a missing cwd, got {error:?}"
    );
    assert!(client.request("session.cwd.set", json!({
        "session_id":"no-such-session", "cwd": new_dir.path()
    })).await.is_err());
    // Shape probe: {} lacks session_id/cwd and is refused before any effect.
    assert!(client.request("session.cwd.set", json!({})).await.is_err());
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_old.as_path());

    // A running turn refuses the move and the live root stays put.
    lock(&live.view).running = true;
    let error = client.request("session.cwd.set", json!({
        "session_id":sid, "cwd": new_dir.path()
    })).await.unwrap_err();
    assert!(
        matches!(&error, ClientError::Rpc { code: Some(4001), data, .. } if data["reason"] == "session_busy"),
        "expected session_busy, got {error:?}"
    );
    lock(&live.view).running = false;
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_old.as_path());

    let info = client.request("session.cwd.set", json!({
        "session_id":sid, "cwd": new_dir.path()
    })).await.unwrap();
    assert_eq!(info["cwd"].as_str().unwrap(), canonical_new.to_string_lossy());
    // The accessor real turns read now reports the new root.
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_new.as_path());
    let readback = client.request("session.info", json!({"session_id":sid})).await.unwrap();
    assert_eq!(readback["cwd"], info["cwd"]);

    let dir = gateway.shared.library.session_dir(&sid).unwrap();
    let saved = Settings::read(&dir).unwrap();
    assert_eq!(saved.cwd.as_deref(), Some(canonical_new.as_path()));
    assert!(saved.cwd_explicit);

    client.close();
    gateway.shutdown().await.unwrap();
    drop(live);

    // Reopen from disk in a fresh gateway: the explicit cwd wins.
    let gateway = Gateway::start(GatewayConfig::new(&root, Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let resumed = client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    assert_eq!(resumed["info"]["cwd"].as_str().unwrap(), canonical_new.to_string_lossy());
    let reopened = gateway.shared.session(&sid).await.unwrap();
    assert_eq!(reopened.engine.lock().await.workspace_root(), canonical_new.as_path());
    client.close();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_cwd_set_on_a_project_session_survives_resume() {
    use super::client::{ClientOptions, GatewayClient};

    let profile = tempfile::tempdir().unwrap();
    let root = profile.path().to_owned();
    let project_dir = tempfile::tempdir().unwrap();
    let outside_dir = tempfile::tempdir().unwrap();
    let canonical_project = project_dir.path().canonicalize().unwrap();
    let canonical_outside = outside_dir.path().canonicalize().unwrap();

    let gateway = Gateway::start(GatewayConfig::new(&root, Config::from_env())).await.unwrap();
    let project = gateway.shared.library
        .create_project(&canonical_project, Some("Cwd project"), false)
        .unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let created = client.request("session.create", json!({
        "title":"Project cwd fixture", "project_id": project.id
    })).await.unwrap();
    let sid = created["session_id"].as_str().unwrap().to_owned();
    client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let live = gateway.shared.session(&sid).await.unwrap();
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_project.as_path());

    let info = client.request("session.cwd.set", json!({
        "session_id":sid, "cwd": outside_dir.path()
    })).await.unwrap();
    assert_eq!(info["cwd"].as_str().unwrap(), canonical_outside.to_string_lossy());
    assert_eq!(info["project_id"].as_str().unwrap(), project.id);
    assert_eq!(live.engine.lock().await.workspace_root(), canonical_outside.as_path());

    client.close();
    gateway.shutdown().await.unwrap();
    drop(live);

    // Upstream pins an explicit cwd across resume, so the project workspace
    // does not reclaim this session; membership is unchanged.
    let gateway = Gateway::start(GatewayConfig::new(&root, Config::from_env())).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    let ticket = gateway.shared.issue_ticket().unwrap();
    client.connect_local_grant(&gateway.http_url(), &ticket).await.unwrap();
    let resumed = client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    assert_eq!(resumed["info"]["cwd"].as_str().unwrap(), canonical_outside.to_string_lossy());
    assert_eq!(resumed["info"]["project_id"].as_str().unwrap(), project.id);
    let reopened = gateway.shared.session(&sid).await.unwrap();
    assert_eq!(reopened.engine.lock().await.workspace_root(), canonical_outside.as_path());
    client.close();
    gateway.shutdown().await.unwrap();
}

mod support;

use hermes_gateway::{
    client::{ClientOptions, GatewayClient},
    owner,
};
use serde_json::json;
use std::{
    path::Path,
    process::{Child, Command, Stdio},
    time::Duration,
};
use tokio::time::{Instant, sleep};

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn launch(root: &Path) -> Process {
    Process(
        Command::new(env!("CARGO_BIN_EXE_hermes-gateway"))
            .args(["gateway", "run", "--ephemeral-token", "--port", "0", "--data-dir"])
            .arg(root)
            .env("HERMES_RUST_BASE_URL","http://127.0.0.1:1/v1")
            .env("HERMES_RUST_MODEL","owner-test")
            .env_remove("HERMES_RUST_API_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    )
}
async fn ready(home: &Path) -> owner::OwnerConnection {
    support::wait_for_owner(home, Duration::from_secs(10)).await
}
#[tokio::test]
async fn bundled_gateway_registers_discord_for_the_profile_owner() {
    let dir = tempfile::tempdir().unwrap();
    let _gateway = launch(dir.path());
    let owner = ready(dir.path()).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();

    let discovery = client.request("rpc.discover", json!({})).await.unwrap();
    let methods = discovery["methods"].as_array().unwrap();
    for method in ["list", "create", "update"] {
        assert!(methods.contains(&json!(format!("messaging.profile.discord.{method}"))));
    }
    let connection = client
        .request("messaging.profile.discord.create", json!({"name":"discord","settings":{}}))
        .await
        .unwrap();
    assert_eq!(connection["platform"], "discord");
    assert_eq!(connection["enabled"], false);
    let listed = client.request("messaging.profile.discord.list", json!({})).await.unwrap();
    assert_eq!(listed["connections"][0], connection);

    client.close();
    owner.stop().await.unwrap();
}

#[tokio::test]
async fn private_catalog_controls_coordinate_viewers_and_preserve_user_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let _gateway = launch(dir.path());
    let owner = ready(dir.path()).await;
    let client = GatewayClient::new(ClientOptions::default());
    owner.connect(&client).await.unwrap();
    let id = client.request("session.create",json!({})).await.unwrap()["session_id"].as_str().unwrap().to_owned();
    let workspace = dir.path().join("sessions").join(&id).join("workspace");
    std::fs::write(workspace.join("keep.txt"),"user data").unwrap();

    let web = GatewayClient::new(ClientOptions::default());
    web.connect_native(&owner.origin,&owner.local_token().await.unwrap()).await.unwrap();
    assert!(web.request("catalog.session.set",json!({"session_id":id,"archived":true})).await.is_err());
    let flags=client.request("catalog.session.set",json!({"session_id":id,"archived":true,"pinned":true})).await.unwrap();
    assert_eq!(flags["session"]["archived"],true);
    assert_eq!(flags["session"]["pinned"],true);
    assert!(client.request("catalog.session.delete",json!({"session_id":id})).await.is_err());
    client.request("catalog.session.set",json!({"session_id":id,"archived":false})).await.unwrap();
    client.request("session.close",json!({"session_id":id})).await.unwrap();
    assert!(client.request("catalog.session.delete",json!({"session_id":id})).await.is_err());
    client.request("catalog.session.set",json!({"session_id":id,"archived":true})).await.unwrap();
    for _ in 0..2 {
        assert_eq!(client.request("catalog.session.delete",json!({"session_id":id})).await.unwrap()["deleted"],true);
    }
    assert_eq!(std::fs::read(dir.path().join("retained-workspaces").join(&id).join("keep.txt")).unwrap(),b"user data");
    web.close(); client.close(); owner.stop().await.unwrap();
}

fn seed_search_chat(
    library: &hermes_library::Library,
    project_id: &str,
    title: &str,
    archived: bool,
    prompt: &str,
    assistant: &str,
    tool_result: &str,
) -> String {
    let session = library.create_session(Some(project_id), Some(title)).unwrap();
    let mut history = hermes_engine::History::default();
    history.turns.push(hermes_engine::Turn {
        attachments: Vec::new(),
        prompt: prompt.to_owned(),
        context: String::new(),
        model: "fixture".into(),
        entries: vec![
            hermes_engine::Entry::Assistant {
                continuation: None,
                text: assistant.to_owned(),
                calls: Vec::new(),
            },
            hermes_engine::Entry::Tool {
                content: None,
                id: "fixture-tool".into(),
                name: "fixture_tool".into(),
                approved: true,
                result: tool_result.to_owned(),
            },
        ],
        status: hermes_engine::Status::Complete,
    });
    hermes_engine::restore_conversation(
        &session.directory,
        serde_json::to_value(&history).unwrap(),
    )
    .unwrap();
    library.touch_session(&session.id).unwrap();
    if archived {
        library.set_archived(&session.id, true).unwrap();
    }
    session.id
}

#[tokio::test]
async fn native_history_search_is_profile_scoped_filtered_and_rebuildable() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let profile_root = root.join("profiles").join("work");
    std::fs::create_dir_all(&profile_root).unwrap();

    let library = hermes_library::Library::open(root).unwrap();
    let project_one_path = root.join("project-one");
    let project_two_path = root.join("project-two");
    std::fs::create_dir_all(&project_one_path).unwrap();
    std::fs::create_dir_all(&project_two_path).unwrap();
    let project_one = library
        .create_project(&project_one_path, Some("Project One"), false)
        .unwrap();
    let project_two = library
        .create_project(&project_two_path, Some("Project Two"), false)
        .unwrap();
    let first_active = seed_search_chat(
        &library,
        &project_one.id,
        "Active project one",
        false,
        "opal comet appears in the user prompt",
        "The assistant confirms opal comet",
        "cobalt wrench tool output",
    );
    let second_active = seed_search_chat(
        &library,
        &project_two.id,
        "Active project two",
        false,
        "opal comet in another project",
        "The second assistant confirms opal comet",
        "different tool output",
    );
    let archived = seed_search_chat(
        &library,
        &project_one.id,
        "Archived project one",
        true,
        "opal comet in archived prompt",
        "Archived assistant confirms opal comet",
        "archived tool output",
    );
    let bot = library.create_bot("Hidden Search Bot", "", "", "").unwrap();
    let bot_chat = library.bot_chat(&bot.name).unwrap();
    let mut bot_history = hermes_engine::History::default();
    bot_history.turns.push(hermes_engine::Turn {
        attachments: Vec::new(),
        prompt: "moonstone finch hidden bot marker".into(),
        context: String::new(),
        model: "fixture".into(),
        entries: Vec::new(),
        status: hermes_engine::Status::Complete,
    });
    hermes_engine::restore_conversation(
        &bot_chat.directory,
        serde_json::to_value(&bot_history).unwrap(),
    )
    .unwrap();
    library.touch_session(&bot_chat.id).unwrap();

    let other_library = hermes_library::Library::open(&profile_root).unwrap();
    let other_workspace_path = profile_root.join("workspace");
    std::fs::create_dir_all(&other_workspace_path).unwrap();
    let other_project = other_library
        .create_project(&other_workspace_path, Some("Other profile"), false)
        .unwrap();
    let other_session = seed_search_chat(
        &other_library,
        &other_project.id,
        "Other profile only",
        false,
        "opal comet belongs to another profile",
        "Other profile assistant text",
        "other profile tool output",
    );

    let mut primary_process = launch(root);
    let mut secondary_process = launch(&profile_root);
    let primary_owner = ready(root).await;
    let secondary_owner = ready(&profile_root).await;
    let client = GatewayClient::new(ClientOptions::default());
    primary_owner.connect(&client).await.unwrap();
    let secondary = GatewayClient::new(ClientOptions::default());
    secondary_owner.connect(&secondary).await.unwrap();
    let secondary_profile = secondary
        .request("runtime.describe", json!({}))
        .await
        .unwrap()["profile_id"]
        .clone();

    let viewer = GatewayClient::new(ClientOptions::default());
    viewer
        .connect_native(&primary_owner.origin, &primary_owner.local_token().await.unwrap())
        .await
        .unwrap();
    let discovery = viewer.request("rpc.discover", json!({})).await.unwrap();
    let methods = discovery["methods"].as_array().unwrap();
    assert!(methods.contains(&json!("session.search")));
    assert!(methods.contains(&json!("session.search.rebuild")));

    let default_search = viewer
        .request("session.search", json!({"query":"opal comet","limit":1}))
        .await
        .unwrap();
    assert_eq!(default_search["hits"].as_array().unwrap().len(), 1);
    assert_eq!(default_search["next_offset"], 1);
    assert_ne!(default_search["hits"][0]["session_id"], archived);
    assert_ne!(default_search["hits"][0]["session_id"], other_session);

    let scoped = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"limit":1}),
        )
        .await
        .unwrap();
    let scoped_hits = scoped["hits"].as_array().unwrap();
    assert_eq!(scoped_hits.len(), 1);
    assert_eq!(scoped["next_offset"], 1);
    assert!(scoped_hits.iter().all(|hit| hit["project_id"] == project_one.id));
    assert!(scoped_hits.iter().all(|hit| hit["session_id"] != archived));
    assert!(scoped_hits.iter().all(|hit| hit["session_id"] != second_active));
    let scoped_second_page = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"limit":1,"offset":1}),
        )
        .await
        .unwrap();
    assert_eq!(scoped_second_page["hits"].as_array().unwrap().len(), 1);
    assert!(scoped_second_page["next_offset"].is_null());
    let first_hit = &scoped_hits[0];
    let second_hit = &scoped_second_page["hits"][0];
    assert_eq!(first_hit["session_id"], first_active);
    assert_eq!(second_hit["session_id"], first_active);
    assert_ne!(first_hit["role"], second_hit["role"]);
    assert_ne!(
        (first_hit["turn_index"].clone(), first_hit["message_index"].clone()),
        (second_hit["turn_index"].clone(), second_hit["message_index"].clone()),
    );

    let all_archives = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"archive":"all","limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(all_archives["hits"].as_array().unwrap().len(), 4);
    assert!(all_archives["hits"].as_array().unwrap().iter().any(|hit| {
        hit["session_id"] == archived && hit["archived"] == true
    }));

    let default_roles = viewer
        .request("session.search", json!({"query":"cobalt wrench"}))
        .await
        .unwrap();
    assert!(default_roles["hits"].as_array().unwrap().is_empty());
    let tool_role = viewer
        .request(
            "session.search",
            json!({"query":"cobalt wrench","roles":["tool"]}),
        )
        .await
        .unwrap();
    assert_eq!(tool_role["hits"].as_array().unwrap().len(), 1);
    assert_eq!(tool_role["hits"][0]["session_id"], first_active);
    assert_eq!(tool_role["hits"][0]["role"], "tool");
    let hidden_bot = viewer
        .request("session.search", json!({"query":"moonstone finch"}))
        .await
        .unwrap();
    assert!(hidden_bot["hits"].as_array().unwrap().is_empty());

    let denied_rebuild = viewer
        .request("session.search.rebuild", json!({}))
        .await
        .unwrap_err();
    assert_eq!(denied_rebuild.reason(), Some("permission_denied"));
    let denied_profile = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","profile_id":secondary_profile}),
        )
        .await
        .unwrap_err();
    assert_eq!(denied_profile.reason(), Some("unsupported_profile"));
    let rebuild = client
        .request("session.search.rebuild", json!({}))
        .await
        .unwrap();
    assert!(rebuild["indexed_messages"].as_u64().is_some());
    let after_rebuild = viewer
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"archive":"all","limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(after_rebuild["hits"], all_archives["hits"]);
    assert_eq!(after_rebuild["next_offset"], all_archives["next_offset"]);

    viewer.close();
    secondary.close();
    client.close();
    primary_owner.stop().await.unwrap();
    secondary_owner.stop().await.unwrap();
    primary_process.0.wait().unwrap();
    secondary_process.0.wait().unwrap();

    let mut reopened_process = launch(root);
    let reopened_owner = ready(root).await;
    let reopened = GatewayClient::new(ClientOptions::default());
    reopened_owner.connect(&reopened).await.unwrap();
    let after_reopen = reopened
        .request(
            "session.search",
            json!({"query":"opal comet","project_id":project_one.id,"archive":"all","limit":100}),
        )
        .await
        .unwrap();
    assert_eq!(after_reopen["hits"], all_archives["hits"]);
    assert_eq!(after_reopen["next_offset"], all_archives["next_offset"]);

    reopened.close();
    reopened_owner.stop().await.unwrap();
    reopened_process.0.wait().unwrap();
}

#[tokio::test]
async fn competing_processes_converge_and_secondary_profile_is_isolated() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut first = launch(root);
    let mut second = launch(root);
    let primary = ready(root).await;
    let client = GatewayClient::new(ClientOptions::default());
    primary.connect(&client).await.unwrap();
    let identity = client.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(identity["profile_id"], owner::profile_id(root).unwrap());
    client.close();
    let named = root.join("profiles").join("work");
    std::fs::create_dir_all(&named).unwrap();
    let mut third = launch(&named);
    let work = ready(&named).await;
    assert_ne!(primary.origin, work.origin);
    let client = GatewayClient::new(ClientOptions::default());
    work.connect(&client).await.unwrap();
    let response = client.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(response["profile_id"], owner::profile_id(&named).unwrap());
    assert_ne!(response["instance_id"], identity["instance_id"]);
    let created = client.request("session.create", json!({"request_id":"profile-bound-chat","source":"gui"})).await.unwrap();
    let sid = &created["session_id"];
    client.request("session.resume", json!({"session_id":sid})).await.unwrap();
    let receipt = client.request("prompt.submit",json!({"session_id":sid,"submission_id":"profile-bound-turn","text":"hello","queued":true})).await.unwrap();
    assert_eq!(receipt["ref"]["profile_id"],response["profile_id"]);
    let persisted = client.request("prompt.receipt",json!({"session_id":sid,"ref":receipt["ref"],"admission_id":receipt["admission_id"]})).await.unwrap();
    assert_eq!(persisted["ref"],receipt["ref"]);
    assert_eq!(receipt["authority_epoch"],response["authority_epoch"]);
    assert_eq!(persisted["authority_epoch"],response["authority_epoch"]);
    assert!(
        client
            .request(
                "session.list",
                json!({"ref":{"profile_id":identity["profile_id"]}})
            )
            .await
            .is_err()
    );
    assert!(
        client
            .request("session.list", json!({"profile_id":identity["profile_id"]}))
            .await
            .is_err()
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if first.0.try_wait().unwrap().is_some() || second.0.try_wait().unwrap().is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "duplicate owner still running");
        sleep(Duration::from_millis(50)).await;
    }
    assert!(first.0.try_wait().unwrap().is_none() ^ second.0.try_wait().unwrap().is_none());
    primary.stop().await.unwrap();
    assert!(owner::discover(root).await.unwrap().is_none());
    assert!(third.0.try_wait().unwrap().is_none());
    first.0.wait().unwrap();
    second.0.wait().unwrap();
    let _restarted = launch(root);
    let restarted = ready(root).await;
    let restored = GatewayClient::new(ClientOptions::default());
    restarted.connect(&restored).await.unwrap();
    let new_identity = restored.request("runtime.describe", json!({})).await.unwrap();
    assert_eq!(new_identity["profile_id"], identity["profile_id"]);
    assert_ne!(new_identity["instance_id"], identity["instance_id"]);
    assert!(new_identity["authority_epoch"].as_u64().unwrap() > identity["authority_epoch"].as_u64().unwrap());
    restored.close();
    restarted.stop().await.unwrap();

    let reconnect = GatewayClient::new(ClientOptions::default());
    ready(&named).await.connect(&reconnect).await.unwrap();
    assert_eq!(
        reconnect
            .request("runtime.describe", json!({}))
            .await
            .unwrap()["instance_id"],
        response["instance_id"]
    );
    client.close();
    reconnect.close();
    work.stop().await.unwrap();
}

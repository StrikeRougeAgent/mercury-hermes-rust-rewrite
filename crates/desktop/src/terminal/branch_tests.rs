use super::*;
use crate::{Message, Mercury, Preferences, interaction_tests::{Window, in_isolated_profile}};
use mercury_engine::{Config, History, Status, Turn};

fn attached(app: &Mercury) -> Option<String> {
    let pane = &app.terminal;
    let tab = pane.tabs.get(&pane.current?)?;
    (tab.commands.is_some() && tab.notice.is_none()).then(|| tab.terminal_id.clone()).flatten()
}

#[tokio::test]
async fn branch_project_rewind_and_terminal_survive_a_window_reopen() {
    if !in_isolated_profile() { return; }
    let root = PathBuf::from(std::env::var_os("MERCURY_DATA_DIR").unwrap());
    let _host = crate::interaction_tests::fixture_host::FixtureHost::for_profile(&root);
    let live_terminal = std::env::var_os("MERCURY_HERDR_CORE").is_some();
    let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "branch-fixture".into(),
        api_key: String::new(), ..Default::default() };
    Preferences::save(&config, None).unwrap();
    let library = mercury_library::Library::open(&root).unwrap();
    let project = |name: &str| {
        let path = root.join(name);
        std::fs::create_dir(&path).unwrap();
        library.create_project(&path, Some(name), false).unwrap()
    };
    let a = project("Original");
    let b = project("Other project");
    library.add_folder(&a.id, &b.path, None, false).unwrap();
    let parent = library.create_session(Some(&a.id), Some("Parent")).unwrap();
    let mut history = History::default();
    for prompt in ["keep", "drop"] {
        history.turns.push(Turn { prompt: prompt.into(), status: Status::Complete,
            model: "fixture".into(), attachments: vec![], entries: vec![], context: String::new(), message_times: vec![] });
    }
    mercury_engine::restore_conversation(&parent.directory, serde_json::to_value(&history).unwrap()).unwrap();
    library.touch_session(&parent.id).unwrap();
    library.select_session(&parent.id).unwrap();
    let gateway = mercury_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let _owner = gateway.start_profile(mercury_gateway::GatewayConfig::new(&root, config)).await.unwrap();
    let mut window = Window::new();
    window.until(|app| app.chat.ready).await;
    window.dispatch(Message::SelectChat(parent.id.clone()));
    window.until(|app| app.chat.ready && app.history.turns.len() == 2).await;
    window.send("/branch Other project");
    window.until(|app| app.chat.ready && app.current.as_ref().is_some_and(|s| s.id != parent.id)).await;
    let child = window.app.current.as_ref().unwrap().clone();
    assert_eq!(window.app.workspace().as_ref(), Some(&b.path));
    assert_eq!(child.project_id.as_ref(), Some(&b.id));
    assert_eq!(window.app.project.as_ref().unwrap().id, b.id);
    assert!(window.app.sessions.iter().any(|s| s.id == child.id));
    assert_eq!(window.app.history.turns.len(), 2);
    let terminal = if live_terminal {
        window.dispatch(Message::Terminal(Action::New));
        window.until(|app| attached(app).is_some()).await;
        attached(&window.app).unwrap()
    } else {
        // Without the pinned Core, exercise the same bookmark and reattachment request.
        let id = "B".repeat(43);
        let _ = window.app.terminal.update(Action::AttachExisting(id.clone()));
        id
    };
    window.send("/rewind 1");
    window.until(|app| app.banner.as_ref().is_some_and(|banner| banner.text.contains("/rewind confirm"))).await;
    assert_eq!(window.app.history.turns.len(), 2);
    window.app.draft_files.pending = 1;
    window.send("/rewind 0");
    assert!(
        window.app.banner.as_ref().is_some_and(|b| b.text.contains("Adding attachment")),
        "a pending attachment holds the rewind edit and says why"
    );
    assert_eq!(window.app.history.turns.len(), 2);
    window.app.draft_files.pending = 0;
    window.send("/rewind 1");
    window.until(|app| app.banner.as_ref().is_some_and(|banner| banner.text.contains("/rewind confirm"))).await;
    window.send("/rewind 2");
    window.send("/rewind confirm");
    assert!(window.app.banner.as_ref().is_some_and(|b| b.text.contains("Preview a rewind")));
    assert_eq!(window.app.history.turns.len(), 2);
    window.send("/rewind 1");
    window.until(|app| app.banner.as_ref().is_some_and(|b| b.text.contains("/rewind confirm"))).await;
    window.send("/rewind confirm");
    assert!(!window.app.can_attach_file());
    window.dispatch(Message::Resend(window.app.run_id, 0));
    assert!(!window.app.chat.submitting);
    window.dispatch(Message::Attachment(crate::attachments::Action::Drop(root.join("late"))));
    assert_eq!(window.app.draft_files.pending, 0);
    window.send("keep this draft");
    window.until(|app| app.chat.ready && app.history.turns.len() == 1).await;
    assert_eq!(window.app.history.turns[0].prompt, "keep");
    assert_eq!(window.app.composer.text(), "keep this draft");
    drop(window);

    let mut reopened = Window::new();
    reopened.until(|app| app.chat.ready).await;
    assert_eq!(reopened.app.current.as_ref().unwrap().id, child.id);
    assert_eq!(reopened.app.workspace().as_ref(), Some(&b.path));
    assert_eq!(reopened.app.history.turns.len(), 1);
    let origin = library.branch_origin(&child.id).unwrap().unwrap();
    assert_eq!(origin.session, parent.id);
    assert_eq!(origin.turns, 2);
    let pane = &reopened.app.terminal;
    let tab = pane.current.unwrap();
    assert_eq!(pane.request(tab).unwrap().attach.as_ref(), Some(&terminal));
    if live_terminal {
        reopened.dispatch(Message::Terminal(Action::Select(tab)));
        reopened.until(|app| attached(app).is_some()).await;
        assert_eq!(attached(&reopened.app).as_ref(), Some(&terminal));
        reopened.dispatch(Message::Terminal(Action::Close(tab)));
        reopened.until(|app| app.terminal.current.is_none()).await;
    }
    reopened.dispatch(Message::NewChat);
    reopened.until(|app| app.chat.ready && app.current.as_ref().is_some_and(|s| s.id != child.id)).await;
    assert_eq!(reopened.app.current.as_ref().unwrap().project_id.as_ref(), Some(&b.id));
    reopened.dispatch(Message::SelectChat(parent.id.clone()));
    reopened.until(|app| app.chat.ready && app.history.turns.len() == 2).await;
    assert_eq!(reopened.app.workspace().as_ref(), Some(&a.path));
    assert_eq!(mercury_engine::read_history(&parent.directory).unwrap(), history);
    assert!(reopened.app.terminal.tabs.is_empty());
}

#[test]
fn branch_project_rewind_expired_terminal_needs_an_explicit_replacement() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_path_buf();
    let mut pane = TerminalPane::new();
    pane.bind(Some(Target {
        root: path.clone(), scope: Scope { route: "local".into(), workspace: Some(path.clone()) },
        access: Access::Local { root: path, provider: Config::from_env() },
    }));
    let _ = pane.update(Action::AttachExisting("A".repeat(43)));
    let old = pane.current.unwrap();
    let bookmark = pane.tabs[&old].bookmark.clone();
    let _ = pane.update(Action::Disconnected(old, 1, Some("Connection lost".into()), false));
    let _ = pane.update(Action::Recover(old));
    assert_eq!(pane.current, Some(old));
    assert!(bookmark.exists());
    let _ = pane.update(Action::Select(old));
    let _ = pane.update(Action::Disconnected(old, 2, Some("終端機已結束".into()), true));
    assert!(pane.tabs[&old].expired());
    assert!(bookmark.exists());
    let _ = pane.update(Action::Recover(old));
    assert!(!bookmark.exists());
    let new = pane.current.unwrap();
    assert_ne!(old, new);
    assert!(pane.request(new).unwrap().attach.is_none());
    let _ = pane.update(Action::Recover(old));
    assert_eq!(pane.tabs.len(), 1);
}

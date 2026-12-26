use super::{click_label, element_texts, in_isolated_profile};
use crate::{CronUi, Mercury, Message, Screen, connections, scheduled};
use crate::remote::inbox::{Action, remote_inbox_tests::{URL, connected, selected}};
use chrono::Utc;
use iced::futures::StreamExt;
use mercury_engine::cron::{Draft, Store};
use serde_json::json;

#[tokio::test]
async fn remote_inbox_rows_and_details_belong_to_the_active_connection_in_both_shells() {
    if !in_isolated_profile() { return; }
    let (mut app, _boot) = Mercury::new();
    let _ = app.update(Message::Onboarding(crate::onboarding::Action::Close));
    let conn = connected(&mut app);
    let _ = app.update(Message::Navigate(Screen::Cron));
    assert!(app.scheduled.remote.busy && app.scheduled.remote.matches(&conn));
    app.scheduled.remote = selected(&conn);
    let other = "http://127.0.0.1:2";
    connections::save_test_token(app.library.as_ref().unwrap().root(), other, "other").unwrap();
    for artwork in [None, Some(crate::shell_art::Artwork::Ascend)] {
        app.artwork = artwork;
        let labels = element_texts(app.view());
        for text in ["Report preview", "Report body", "Show run"] {
            assert_eq!(labels.iter().filter(|s| *s == text).count(), 1, "{text}");
        }
        app.connections.config.url = other.into();
        let labels = element_texts(app.view());
        assert!(labels.iter().any(|s| s == "Remote Inbox unavailable"));
        assert!(!labels.iter().any(|s| s == "Report preview" || s == "Report body"));
        app.connections.config.url = URL.into();
    }
    let inbox = &mut app.scheduled.remote;
    for busy in [false, true] {
        inbox.busy = busy;
        let click = |label| click_label(inbox.list(true).map(|a| Message::Scheduled(scheduled::Action::Remote(a))), label);
        let row = click("Report preview");
        let more = click("Load older results");
        assert_eq!(row.iter().any(|m| matches!(m, Message::Scheduled(scheduled::Action::Remote(Action::Read(7, id))) if id == "item")), !busy);
        assert_eq!(more.iter().any(|m| matches!(m, Message::Scheduled(scheduled::Action::Remote(Action::More(7))))), !busy);
    }
    inbox.busy = false;
    inbox.error = Some("No connection".into());
    let labels = element_texts(app.view());
    assert!(labels.iter().any(|s| s == "No connection"));
    assert!(!labels.iter().any(|s| s == "Report body"));
    app.screen = Screen::CommandCenter;
    assert!(element_texts(app.view()).iter().any(|s| s == "Command Center"));
}

#[tokio::test]
async fn remote_inbox_only_opens_the_selected_chat_on_a_current_lookup() {
    if !in_isolated_profile() { return; }
    let (mut app, _boot) = Mercury::new();
    let conn = connected(&mut app);
    app.scheduled.remote = selected(&conn);
    let epoch = app.run_id;
    let lookup = |generation| Action::Located(7, generation, "result".into(), Err("lookup refused".into()));
    app.screen = Screen::Chat;
    app.banner = None;
    let _ = app.inbox_action(lookup(epoch));
    assert!(app.banner.is_none());
    app.screen = Screen::Cron;
    let _ = app.inbox_action(lookup(epoch.wrapping_add(1)));
    assert!(app.banner.is_none());
    let _ = app.inbox_action(Action::Chat(7, "unrelated".into()));
    assert_eq!(app.scheduled.remote.request, 7);
    app.draft_files.pending = 1;
    let _ = app.inbox_action(Action::Chat(7, "result".into()));
    assert_eq!(app.scheduled.remote.request, 7);
    assert!(app.banner.take().unwrap().text.contains("attachment"));
    app.draft_files.pending = 0;
    let _ = app.inbox_action(lookup(epoch));
    assert_eq!(app.banner.take().unwrap().text, "lookup refused");

    let mut rows = json!({"audience_available":true,"project_scope_available":true,
        "sessions":[{"id":"result","project_id":"reports","audience":{"kind":"general"}}]});
    let _ = app.inbox_action(Action::Located(7, epoch, "result".into(), Ok(rows.clone())));
    assert_eq!(app.screen, Screen::Cron);
    assert_eq!(app.banner.take().unwrap().text, "Routine chat unavailable");
    rows["sessions"][0]["audience"] = json!({"kind":"project","project_id":"reports"});
    app.chat.remote_projects = vec![("reports".into(), "Daily reports".into())];
    let _ = app.inbox_action(Action::Located(7, epoch, "result".into(), Ok(rows)));
    assert_eq!(app.screen, Screen::Chat);
    assert_eq!(app.chat.remote_projects, [("reports".into(), "Daily reports".into())]);
}

#[tokio::test]
async fn remote_inbox_preserves_local_controls_and_settles_local_work_after_switching() {
    if !in_isolated_profile() { return; }
    let (mut app, _boot) = Mercury::new();
    let _ = app.update(Message::Onboarding(crate::onboarding::Action::Close));
    app.artwork = None;
    app.sidebar_open = true;
    let library = app.library.as_ref().unwrap().clone();
    let chat = library.create_session(None, Some("Local result")).unwrap();
    app.sessions = vec![chat.clone()];
    let job = Store::open(library.root()).unwrap().create(Draft { name: "Local daily".into(),
        prompt: "hello".into(), paused: true, ..Draft::default() }, Utc::now()).unwrap();
    app.scheduled.show_jobs(vec![job.clone()]);
    app.cron_ui.open = false;
    let visible = app.cron_ui.visible;
    for action in [CronUi::Toggle, CronUi::More, CronUi::Menu(job.id.clone())] {
        let _ = app.update(Message::Cron(action));
    }
    assert!(app.cron_ui.open);
    assert_eq!(app.cron_ui.visible, visible + 10);
    assert_eq!(app.cron_ui.menu.as_ref(), Some(&job.id));
    let _ = app.update(Message::Cron(CronUi::Peek(job.id.clone())));
    assert_eq!(app.cron_ui.peek.as_ref(), Some(&job.id));
    assert!(app.cron_ui.menu.is_none());
    let _ = app.update(Message::Cron(CronUi::Peek(job.id.clone())));
    assert!(app.cron_ui.peek.is_none());
    assert!(element_texts(app.view()).iter().any(|s| s == "Local daily"));
    app.search = "something else".into();
    assert!(!element_texts(app.view()).iter().any(|s| s == "Local daily"));
    app.search.clear();
    app.screen = Screen::Cron;
    let _ = app.update(Message::Scheduled(scheduled::Action::OpenRunChat(chat.id.clone(), None)));
    assert_eq!(app.screen, Screen::Chat);
    assert_eq!(app.current.as_ref().unwrap().id, chat.id);

    app.scheduled = scheduled::Scheduled::new();
    let pending = app.scheduled.reset(Some(library.root().to_owned()), None);
    let request = app.scheduled.trigger_identity(&job.id).unwrap();
    app.connections.config.mode = connections::Mode::Remote;
    assert!(app.remote_routines(), "a selected remote route overrides the outgoing local connection");
    let mut stream = iced_runtime::task::into_stream(pending).unwrap();
    while let Some(event) = stream.next().await {
        if let iced_runtime::Action::Output(action) = event {
            let _ = app.update(Message::Scheduled(action));
        }
    }
    assert!(app.scheduled.can_create(), "finish opening the local store");
    let _ = app.update(Message::Scheduled(scheduled::Action::Triggered(job.id.clone(), request.clone(),
        Ok(scheduled::TriggerResult::Completed { run_id: "done".into() }))));
    assert_ne!(app.scheduled.trigger_identity(&job.id).unwrap(), request);
    connected(&mut app);
    app.connections.config.mode = connections::Mode::Local;
    assert!(app.remote_routines(), "the outgoing remote connection still owns the view");
}

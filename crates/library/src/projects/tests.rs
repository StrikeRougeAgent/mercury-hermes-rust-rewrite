use super::*;
use crate::tests::save_history;
use hermes_engine::{Attachment, History, Status, Turn};
use std::fs;

fn turn(prompt: &str, attachments: Vec<Attachment>) -> Turn {
    Turn {
        message_times: vec![],
        context: String::new(),
        attachments,
        prompt: prompt.into(),
        model: "test".into(),
        entries: vec![],
        status: Status::Complete,
    }
}

#[test]
fn a_moved_chat_keeps_its_files_lineage_and_follows_the_destination_workspace() {
    let temporary = tempfile::tempdir().unwrap();
    let source = temporary.path().join("site");
    let destination = temporary.path().join("docs");
    fs::create_dir(&source).unwrap();
    fs::create_dir(&destination).unwrap();
    let root = temporary.path().join("profile");
    let library = Library::open(&root).unwrap();
    let from = library.create_project(&source, Some("Site"), false).unwrap();
    let to = library.create_project(&destination, Some("Docs"), false).unwrap();
    let chat = library
        .create_session(Some(&from.id), Some("Plan the launch"))
        .unwrap();
    let file =
        Attachment::capture_bytes(&chat.directory, "notes.txt".into(), b"launch notes").unwrap();
    let mut history = History::default();
    history.turns.push(turn("first", vec![file]));
    save_history(&chat.directory, &history);
    library.touch_session(&chat.id).unwrap();
    let branch = library.branch_session(&chat.id, 1, None).unwrap();
    let transcript = hermes_engine::read_history(&chat.directory).unwrap();
    let before = library.session(&chat.id).unwrap();

    let moved = library.move_session(&chat.id, Some(&to.id)).unwrap();
    assert_eq!(moved.project_id.as_deref(), Some(to.id.as_str()));
    assert_eq!(
        (moved.directory, moved.title.as_str()),
        (chat.directory.clone(), "Plan the launch"),
        "the chat keeps its own folder and title"
    );
    assert_eq!(
        (moved.created_at.as_str(), moved.last_active.clone()),
        (before.created_at.as_str(), before.last_active.clone()),
        "moving a chat does not change when it happened or reorder the sidebar"
    );
    assert_eq!(
        hermes_engine::read_history(&chat.directory).unwrap(),
        transcript,
        "the transcript is not rewritten"
    );
    assert_eq!(
        hermes_engine::read_history(&branch.directory)
            .unwrap()
            .turns
            .len(),
        1,
        "the branch keeps its own copy"
    );
    assert_eq!(
        library.branch_origin(&branch.id).unwrap().unwrap().session,
        chat.id
    );
    assert_eq!(
        library.workspace_for_session(&chat.id).unwrap(),
        Some(fs::canonicalize(&destination).unwrap()),
        "the workspace follows the destination project"
    );
    assert!(library.sessions(Some(&from.id)).unwrap().iter().all(|s| s.id != chat.id));
    assert!(library.sessions(Some(&to.id)).unwrap().iter().any(|s| s.id == chat.id));

    // Both the move and a move out of every project survive a restart.
    let reopened = Library::open(&root).unwrap();
    assert_eq!(
        reopened.session(&chat.id).unwrap().project_id.as_deref(),
        Some(to.id.as_str())
    );
    assert_eq!(reopened.move_session(&chat.id, None).unwrap().project_id, None);
    assert_eq!(reopened.workspace_for_session(&chat.id).unwrap(), None);
    assert_eq!(
        Library::open(&root)
            .unwrap()
            .session(&chat.id)
            .unwrap()
            .project_id,
        None
    );
}

#[test]
fn a_bot_chat_an_unknown_project_and_an_unchanged_move_leave_the_catalog_alone() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let library = Library::open(temporary.path().join("profile")).unwrap();
    let project = library.create_project(&workspace, Some("Site"), false).unwrap();

    let bot = library.create_bot("Ada", "", "", "🤖").unwrap();
    let bot_chat = library.bot_chat(&bot.name).unwrap();
    let refused = library.move_session(&bot_chat.id, Some(&project.id)).unwrap_err();
    assert!(refused.to_string().contains("roster"), "{refused:#}");
    assert_eq!(library.session(&bot_chat.id).unwrap().project_id, None);

    let loose = library.create_session(None, Some("Loose chat")).unwrap();
    assert!(library
        .move_session(&loose.id, Some("project-missing"))
        .is_err());
    assert_eq!(library.session(&loose.id).unwrap().project_id, None);

    // A destination the chat is already in is not a change.
    let inside = library.create_session(Some(&project.id), Some("Inside")).unwrap();
    let unchanged = library.move_session(&inside.id, Some(&project.id)).unwrap();
    assert_eq!(unchanged.updated_at, inside.updated_at);
}

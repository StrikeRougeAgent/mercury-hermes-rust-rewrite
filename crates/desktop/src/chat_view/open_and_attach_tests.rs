use super::*;
use crate::interaction_tests::isolated_ui_test;

#[test]
fn only_an_upload_that_staged_something_is_attached_to_the_admission() {
    let mut params = json!({"text":"Summarize"});
    set_staged_attachments(&mut params, vec![]);
    assert!(params.get("attachments").is_none(), "a message with no staged image carries no key");

    set_staged_attachments(&mut params, vec![json!({"path":"/tmp/a.png","mime":"image/png"})]);
    assert_eq!(params["attachments"], json!([{"path":"/tmp/a.png","mime":"image/png"}]));
}

#[test]
fn a_staged_image_needs_a_path() {
    assert_eq!(staged_image_path(&json!({"path":"/tmp/a.png","mime":"image/png"})).unwrap(), "/tmp/a.png");
    assert!(staged_image_path(&json!({"path":""})).is_err(), "an empty path is no path");
    assert!(staged_image_path(&json!({"mime":"image/png"})).is_err(), "a missing path is no path");
}

#[test]
fn a_canonical_gateway_takes_images_and_clips_and_names_any_other_file() {
    for image in ["image/png", "image/jpeg", "image/gif", "image/webp"] {
        assert_eq!(canonical_upload(image), Some("image.attach_bytes"), "{image} is an image");
    }
    for clip in ["audio/wav", "audio/mpeg"] {
        assert_eq!(canonical_upload(clip), Some("media.attach_bytes"), "{clip} is a clip");
    }
    for other in ["text/plain", "application/pdf", "image", "audio", ""] {
        assert_eq!(canonical_upload(other), None, "{other} is not one this gateway stages");
    }
}

#[test]
fn a_polled_attachment_lands_in_the_prompt_text() {
    let mut params = json!({"text":"Summarize"});
    append_polled_attachment(&mut params, &json!({"ref_text":"@file:one.png"}), "one.png");
    assert_eq!(params["text"], "Summarize\n@file:one.png", "the gateway's own reference is used");

    let mut bare = json!({"text":"Summarize"});
    append_polled_attachment(&mut bare, &json!({"attached":true}), "two.png");
    assert_eq!(bare["text"], "Summarize\n@file:two.png",
        "an upload the gateway only acknowledges still names the file in the prompt");

    let mut empty = json!({"text":"Summarize"});
    append_polled_attachment(&mut empty, &json!({"ref_text":""}), "three.png");
    assert_eq!(empty["text"], "Summarize\n@file:three.png", "an empty reference falls back to the name");
}

fn reasoning_frame(text: &str) -> serde_json::Value {
    json!({"payload": {"text": text}})
}

#[test]
fn reasoning_lands_only_on_the_running_reply() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let turn = mercury_engine::Turn {
            attachments: vec![], message_times: vec![], prompt: "p".into(), context: String::new(),
            model: "m".into(), entries: vec![], status: mercury_engine::Status::Running,
        };
        app.history.turns.push(turn);
        app.rendered.push(vec![]);

        app.append_streamed_thinking(&reasoning_frame("planning the answer"));
        assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("planning the answer"),
            "a running reply keeps its reasoning");
        assert_eq!(app.rendered[0].len(), 1, "the reply gets a slot for the text that follows");

        app.history.turns[0].status = mercury_engine::Status::Complete;
        app.append_streamed_thinking(&reasoning_frame("too late"));
        assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("planning the answer"),
            "a finished turn takes no more reasoning");

        app.history.turns.clear();
        app.append_streamed_thinking(&reasoning_frame("nowhere to land"));
        assert!(app.chat.thinking.get(&(0, 0)).map(String::as_str) == Some("planning the answer"),
            "a frame with no turn changes nothing");
    });
}

#[test]
fn renaming_the_open_chat_keeps_its_thinking() {
    isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let chat = app.library.as_ref().unwrap().create_session(None, Some("First")).unwrap();
        app.open_gateway_chat(chat.clone());
        app.chat.ready = true;
        app.chat.thinking.insert((0, 0), "pondering the first turn".into());

        // A rename re-opens the chat already on screen: nothing about it changes.
        app.open_gateway_chat(chat.clone());
        assert_eq!(app.chat.thinking.get(&(0, 0)).map(String::as_str), Some("pondering the first turn"),
            "the open chat's thinking survives a rename");

        let other = app.library.as_ref().unwrap().create_session(None, Some("Second")).unwrap();
        app.open_gateway_chat(other);
        assert!(app.chat.thinking.is_empty(), "another chat starts without the last one's thinking");
    });
}

#[test]
fn project_scopes_need_the_audience_surface() {
    let flags = |audience: bool, projects: bool| scope_flags(&json!({
        "audience_available": audience, "project_scope_available": projects
    }));
    assert_eq!(flags(true, true), (true, true));
    assert_eq!(flags(true, false), (true, false));
    assert_eq!(flags(false, true), (false, false), "projects ride the audience surface");
    assert_eq!(flags(false, false), (false, false));
}

#[test]
fn a_draft_belongs_to_an_empty_local_session_only() {
    assert!(draft_after_open(true, false), "an empty local session is a draft");
    assert!(!draft_after_open(true, true), "a remote chat exists on the backend, so it is no draft");
    assert!(!draft_after_open(false, false), "a chat with turns is no draft");

    assert!(still_draft(true, true, false), "nothing said yet, nothing running");
    assert!(!still_draft(false, true, false), "it was not a draft");
    assert!(!still_draft(true, false, false), "it has turns now");
    assert!(!still_draft(true, true, true), "a running turn is not a draft");
}

#[test]
fn a_workspace_group_needs_a_named_path() {
    assert!(has_workspace("/srv/alpha"));
    assert!(!has_workspace(""));
    assert!(!has_workspace("   "));
}

fn kept_row_summary(root: &std::path::Path, id: &str) -> SessionSummary {
    remote::remote_summary(root, "fixture", &json!({"id": id, "title": id})).unwrap()
}

#[test]
fn a_listing_that_omits_the_open_chat_keeps_its_row_place_and_folder() {
    let root = tempfile::tempdir().unwrap();
    let rows = vec![kept_row_summary(root.path(), "a"), kept_row_summary(root.path(), "b"), kept_row_summary(root.path(), "open")];
    let mut workspaces = std::collections::HashMap::new();
    workspaces.insert("open".to_owned(), "/srv/data".to_owned());
    let open = kept_row_summary(root.path(), "open");
    let (row, index, workspace) = keep_open_row(Some(&open), &rows, &workspaces).unwrap();
    assert_eq!((row.id.as_str(), index, workspace.as_deref()), ("open", 2, Some("/srv/data")),
        "the row comes back where it was, in the folder it was in");

    let page = vec![kept_row_summary(root.path(), "a"), kept_row_summary(root.path(), "b")];
    let (row, index, workspace) = keep_open_row(Some(&open), &page, &workspaces).unwrap();
    assert_eq!((row.id.as_str(), index), ("open", 0));
    assert_eq!(workspace.as_deref(), Some("/srv/data"));

    assert!(keep_open_row(None, &rows, &workspaces).is_none(), "no open chat, nothing to keep");
    let mut roster = kept_row_summary(root.path(), "group");
    roster.roster_audience = Some(mercury_library::RosterAudience::Group { group_id: "g1".into() });
    assert!(keep_open_row(Some(&roster), &rows, &workspaces).is_none(),
        "a roster chat belongs to its roster list, not the general one");
}

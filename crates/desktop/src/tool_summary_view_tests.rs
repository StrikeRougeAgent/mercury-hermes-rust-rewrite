//! The tool summary through the real transcript: a call starting, finishing while the model's next
//! message is still pending, and failing, each as the desktop draws it.
use crate::interaction_tests::{click_label, element_texts, isolated_ui_test};
use crate::{Hermes, Message};
use hermes_engine::{Entry, Status, ToolCall, Turn};

const CLOCK: &str = r#"{"local":"2026-12-09T07:58:00-07:00"}"#;
const MCP_FAILURE: &str = r#"{"content":[{"type":"text","text":"server refused the read"}],"isError":true}"#;

fn asks(name: &str) -> Entry {
    Entry::Assistant { text: String::new(), calls: vec![ToolCall { id: "call-1".into(), name: name.into(), arguments: "{}".into() }], continuation: None }
}

fn result(name: &str, body: &str) -> Entry {
    Entry::Tool { id: "call-1".into(), name: name.into(), approved: true, result: body.into(), content: None }
}

fn turn(entries: Vec<Entry>, status: Status) -> Turn {
    Turn { attachments: vec![], message_times: vec![], prompt: "What time is it?".into(), context: String::new(), model: "m".into(), entries, status }
}

fn texts(app: &Hermes) -> Vec<String> { element_texts(app.transcript(false)) }

fn click_summary(app: &mut Hermes, label: &str) {
    let messages = click_label(app.transcript(false), label);
    assert!(messages.iter().any(|message| matches!(message, Message::ToggleToolRun(..))), "summary did not respond to a click: {label}");
    for message in messages { let _ = app.update(message); }
}

#[test]
fn the_transcript_shows_a_tool_starting_finishing_and_failing() {
    isolated_ui_test(|| {
        let (mut app, _) = Hermes::new();

        // Started: the model asked for the call and no result has come back.
        app.history.turns = vec![turn(vec![asks("get_current_time")], Status::Running)];
        let shown = texts(&app);
        assert!(shown.iter().any(|text| text == "Read system clock"), "the requested call is listed: {shown:?}");
        assert!(!shown.iter().any(|text| text.starts_with("Waiting")), "no result row yet, so no summary");

        // Finished, while the turn waits for the model's next message: completed, folded.
        app.history.turns = vec![turn(vec![asks("get_current_time"), result("get_current_time", CLOCK)], Status::Running)];
        let shown = texts(&app);
        assert_eq!(shown.iter().filter(|text| *text == "Read system clock").count(), 1, "the fold replaces the completed declaration");
        assert!(!shown.iter().any(|text| text.starts_with("Waiting")), "a call with its result is not running: {shown:?}");
        assert!(!shown.iter().any(|text| text.contains("07:58:00")), "a successful run starts folded");
        click_summary(&mut app, "Read system clock");
        assert!(texts(&app).iter().any(|text| text.contains("2026-12-09T07:58:00-07:00")),
            "opening the run shows the result's own value, not its JSON");

        // A failure joins the opened live run: it stays open, with the error showing.
        app.history.turns[0].entries.push(Entry::Tool { id: "call-2".into(), name: "mcp_fixture__read".into(), approved: true, result: MCP_FAILURE.into(), content: None });
        let shown = texts(&app);
        assert!(shown.iter().any(|text| text.contains("server refused the read")), "the user's open choice holds when a failure arrives: {shown:?}");

        // The first call finished and the second awaits approval: the run waits on the second.
        app.tool_runs_open.clear();
        let two = Entry::Assistant { text: String::new(), continuation: None, calls: vec![
            ToolCall { id: "call-1".into(), name: "get_current_time".into(), arguments: "{}".into() },
            ToolCall { id: "call-2".into(), name: "read_file".into(), arguments: "{}".into() }] };
        app.history.turns = vec![turn(vec![two, result("get_current_time", CLOCK)], Status::Running)];
        let shown = texts(&app);
        assert!(shown.iter().any(|text| text == "Waiting on Read file…"), "{shown:?}");
        assert!(!shown.iter().any(|text| text.starts_with("Running")), "an approval wait is not shown as running");

        // Failed through MCP: named in the summary, open, and its chevron still folds it.
        app.tool_runs_open.clear();
        app.history.turns = vec![turn(vec![asks("mcp_fixture__read"), result("mcp_fixture__read", MCP_FAILURE)], Status::Complete)];
        let shown = texts(&app);
        assert!(shown.iter().any(|text| text == "mcp_fixture__read · 1 failed"), "{shown:?}");
        assert!(shown.iter().any(|text| text.contains("server refused the read")), "a failed run starts open with its result text");
        assert!(shown.iter().any(|text| text == "Failed"), "the row is marked failed too");
        click_summary(&mut app, "mcp_fixture__read · 1 failed");
        assert!(!texts(&app).iter().any(|text| text.contains("server refused the read")), "the chevron folds a failed run");
        click_summary(&mut app, "mcp_fixture__read · 1 failed");
        assert!(texts(&app).iter().any(|text| text.contains("server refused the read")));
    });
}


#[test]
fn the_transcript_uses_readable_tool_labels_and_keeps_exact_length_text() {
    for (name, label) in [
        ("get_current_time", "Read system clock"), ("read_file", "Read file"),
        ("list_directory", "List directory"), ("search_files", "Search files"),
        ("write_file", "Write file"), ("skills_list", "Skills"), ("skill_view", "Read skill"),
        ("mcp_fixture__read", "mcp_fixture__read"),
    ] {
        assert_eq!(super::tool_label(name), label);
    }
    assert_eq!(super::short("éa", 3), "éa");
    assert_eq!(super::short("éab", 3), "éab");
    assert_eq!(super::short("éabc", 3), "éa…");
}

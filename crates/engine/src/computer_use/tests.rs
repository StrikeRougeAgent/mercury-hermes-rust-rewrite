use super::*;
use serde_json::json;

fn profile() -> tempfile::TempDir { tempfile::tempdir().unwrap() }

#[test]
fn spec_names_the_tool_and_its_actions() {
    let spec = spec();
    assert_eq!(spec["function"]["name"], TOOL);
    let action = &spec["function"]["parameters"]["properties"]["action"];
    assert_eq!(action["enum"], json!(["capture", "click", "type", "key"]));
    assert_eq!(spec["function"]["parameters"]["required"], json!(["action"]));
    assert_eq!(spec["function"]["parameters"]["properties"]["key"]["enum"].as_array().unwrap().len(), 11);
    assert_eq!(spec["function"]["parameters"]["properties"]["button"]["enum"], json!(["left", "right", "middle"]));
}

#[test]
fn the_default_click_button_is_left() {
    assert_eq!(button(&json!({})).unwrap(), 1, "left by default");
    assert_eq!(button(&json!({"button":"left"})).unwrap(), 1);
    assert_eq!(button(&json!({"button":"middle"})).unwrap(), 2);
    assert_eq!(button(&json!({"button":"right"})).unwrap(), 4);
}

#[test]
fn a_sessionless_call_is_cached_under_the_empty_session() {
    let dir = profile();
    assert!(invoke(&json!({"action":"capture"}), dir.path(), None).is_err());
    assert_eq!(viewer_closed(""), 1, "the sessionless backend is retired with its empty session id");
}

#[test]
fn only_input_actions_use_the_screen() {
    assert!(!mutates(&json!({"action":"capture"})));
    for action in ["click", "type", "key"] {
        assert!(mutates(&json!({"action":action})), "{action}");
    }
    assert!(mutates(&json!({})), "a missing action is refused after approval");
}

#[test]
fn idle_stop_seconds_follow_the_profile_config() {
    let cases: &[(&str, f64)] = &[
        ("bot_desktop:\n  idle_stop_minutes: 1\n", 60.0),
        ("bot_desktop:\n  idle_stop_minutes: 0.5\n", 30.0),
        ("bot_desktop:\n  idle_stop_minutes: 0\n", 0.0),
        ("bot_desktop:\n  idle_stop_minutes: -2\n", 0.0),
        ("bot_desktop:\n  idle_stop_minutes: .inf\n", 0.0),
        ("bot_desktop:\n  idle_stop_minutes: .nan\n", 0.0),
        ("bot_desktop:\n  idle_stop_minutes: \"2\"\n", 120.0),
        ("bot_desktop:\n  idle_stop_minutes: \" 2 \"\n", 120.0),
        ("bot_desktop:\n  idle_stop_minutes: never\n", 1800.0),
        ("bot_desktop:\n  auto_start: true\n", 1800.0),
        ("other: 1\n", 1800.0),
        ("{ not yaml", 1800.0),
    ];
    for (yaml, expected) in cases {
        let dir = profile();
        std::fs::write(dir.path().join("config.yaml"), yaml).unwrap();
        assert_eq!(idle_stop_seconds(dir.path()), *expected, "{yaml:?}");
    }
    let dir = profile();
    assert_eq!(idle_stop_seconds(dir.path()), 1800.0, "no config uses the 30 minute default");
}

#[test]
fn a_human_holding_the_screen_refuses_computer_use() {
    let dir = profile();
    lease::acquire(dir.path(), "viewer-a", "take over").unwrap();
    let refused = invoke(&json!({"action":"capture"}), dir.path(), Some("cu-human")).unwrap_err();
    assert!(format!("{refused:#}").contains("A human holds the screen"), "{refused:#}");
    assert_eq!(backends().close_viewer("cu-human"), 0, "a refused action installs no session");
}

#[test]
fn views_and_closures_reach_the_session_registry() {
    let dir = profile();
    let session = "cu-views";
    // A capture with no screen running still installs the session's cached backend.
    assert!(invoke(&json!({"action":"capture"}), dir.path(), Some(session)).is_err());
    assert_eq!(viewer_opened(session), 1);
    assert_eq!(viewer_closed(session), 1, "closing the final viewer retires the driver");
    assert_eq!(viewer_closed(session), 0, "already retired");
    assert!(invoke(&json!({"action":"capture"}), dir.path(), Some(session)).is_err());
    assert_eq!(backends().close_viewer(session), 1, "the session was cached again");
    assert_eq!(viewer_opened("another-session"), 0);
}

#[test]
fn a_screen_that_is_not_running_refuses_capture() {
    let dir = profile();
    let error = invoke(&json!({"action":"capture"}), dir.path(), Some("cu-capture")).unwrap_err();
    let text = format!("{error:#}");
    assert!(text.contains("not running") || text.contains("Linux hosts"), "{text}");
}

#[test]
fn unknown_actions_are_refused() {
    let dir = profile();
    let error = invoke(&json!({"action":"fly"}), dir.path(), Some("cu-action")).unwrap_err();
    assert!(format!("{error:#}").contains("Unknown computer_use action: fly"));
    let error = invoke(&json!({}), dir.path(), Some("cu-action")).unwrap_err();
    assert!(format!("{error:#}").contains("Unknown computer_use action:"));
}

#[test]
fn click_validates_its_point_and_button() {
    let dir = profile();
    let missing_x = click(&Desktop::new(dir.path(), ""), &json!({"action":"click","y":1})).unwrap_err();
    assert!(format!("{missing_x:#}").contains("click needs x"));
    let missing_y = click(&Desktop::new(dir.path(), ""), &json!({"action":"click","x":1})).unwrap_err();
    assert!(format!("{missing_y:#}").contains("click needs y"));
    let too_far = click(&Desktop::new(dir.path(), ""), &json!({"action":"click","x":65536,"y":0})).unwrap_err();
    assert!(format!("{too_far:#}").contains("outside the screen"));
    let too_far = click(&Desktop::new(dir.path(), ""), &json!({"action":"click","x":0,"y":70000})).unwrap_err();
    assert!(format!("{too_far:#}").contains("outside the screen"));
    let unknown = click(&Desktop::new(dir.path(), ""), &json!({"action":"click","x":1,"y":1,"button":"thumb"})).unwrap_err();
    assert!(format!("{unknown:#}").contains("Unknown mouse button: thumb"));
    for button in ["left", "middle", "right"] {
        let error = click(&Desktop::new(dir.path(), ""), &json!({"action":"click","x":1,"y":1,"button":button})).unwrap_err();
        assert!(!format!("{error:#}").contains("Unknown mouse button"), "{button}");
    }
    // The default button and the last valid point reach the screen.
    let error = click(&Desktop::new(dir.path(), ""), &json!({"action":"click","x":10,"y":20})).unwrap_err();
    assert!(format!("{error:#}").contains("screen") || format!("{error:#}").contains("Linux hosts"));
    let error = click(&Desktop::new(dir.path(), ""), &json!({"action":"click","x":65535,"y":65535})).unwrap_err();
    assert!(!format!("{error:#}").contains("outside the screen"), "the largest RFB coordinate is valid");
}

#[test]
fn type_validates_its_text() {
    let dir = profile();
    let screen = Desktop::new(dir.path(), "");
    let missing = type_text(&screen, &json!({"action":"type"})).unwrap_err();
    assert!(format!("{missing:#}").contains("type needs text"));
    let empty = type_text(&screen, &json!({"action":"type","text":""})).unwrap_err();
    assert!(format!("{empty:#}").contains("type needs 1 to 1000 characters"));
    let long = type_text(&screen, &json!({"action":"type","text":"a".repeat(1001)})).unwrap_err();
    assert!(format!("{long:#}").contains("type needs 1 to 1000 characters"));
    let non_ascii = type_text(&screen, &json!({"action":"type","text":"caf\u{e9}"})).unwrap_err();
    assert!(format!("{non_ascii:#}").contains("printable ASCII only"));
    let control = type_text(&screen, &json!({"action":"type","text":"a\u{1}b"})).unwrap_err();
    assert!(format!("{control:#}").contains("printable ASCII only"));
    let longest = type_text(&screen, &json!({"action":"type","text":"a".repeat(1000)})).unwrap_err();
    assert!(!format!("{longest:#}").contains("1 to 1000"), "a thousand characters are accepted");
    let valid = type_text(&screen, &json!({"action":"type","text":"hi\n\t~"})).unwrap_err();
    assert!(format!("{valid:#}").contains("screen") || format!("{valid:#}").contains("Linux hosts"));
}

#[test]
fn named_keys_cover_every_listed_key_and_refuse_others() {
    let table = [
        ("enter", 0xff0d), ("tab", 0xff09), ("escape", 0xff1b), ("backspace", 0xff08), ("delete", 0xffff),
        ("up", 0xff52), ("down", 0xff54), ("left", 0xff51), ("right", 0xff53), ("home", 0xff50), ("end", 0xff57),
    ];
    for (name, symbol) in table {
        assert_eq!(keycode(name).unwrap(), symbol, "{name}");
        let error = key(&Desktop::new(profile().path(), ""), &json!({"action":"key","key":name})).unwrap_err();
        assert!(!format!("{error:#}").contains("Unknown key"), "{name}");
    }
    assert!(format!("{:#}", keycode("f13").unwrap_err()).contains("Unknown key: f13"));
    let missing = key(&Desktop::new(profile().path(), ""), &json!({"action":"key"})).unwrap_err();
    assert!(format!("{missing:#}").contains("key needs a named key"));
    assert_eq!(keysym('a').unwrap(), 0x61);
    assert_eq!(keysym('\n').unwrap(), 0xff0d);
    assert_eq!(keysym('\t').unwrap(), 0xff09);
    assert!(keysym('\u{1}').is_err());
}

#[test]
fn a_person_holding_the_screen_keeps_it_after_the_session_retires() {
    let dir = profile();
    let session = "cu-held";
    let desktop = dir.path().join("bot-desktop");
    std::fs::create_dir_all(&desktop).unwrap();
    std::fs::write(desktop.join("env"), "DISPLAY=:41
").unwrap();
    assert!(invoke(&json!({"action":"capture"}), dir.path(), Some(session)).is_err());
    lease::acquire(dir.path(), "viewer-a", "take over").unwrap();
    assert_eq!(viewer_closed(session), 1, "the session retires");
    assert!(desktop.join("env").exists(), "a person holding the screen keeps it running");
    assert!(lease::get(dir.path()).human(), "and keeps their lease");

    let other = "cu-free";
    let second = profile();
    let second_desktop = second.path().join("bot-desktop");
    std::fs::create_dir_all(&second_desktop).unwrap();
    std::fs::write(second_desktop.join("env"), "DISPLAY=:41
").unwrap();
    assert!(invoke(&json!({"action":"capture"}), second.path(), Some(other)).is_err());
    assert_eq!(viewer_closed(other), 1);
    assert!(!second_desktop.join("env").exists(), "an unheld screen is retired with its session");
}

#[test]
fn the_tool_follows_the_terminal_toolset() {
    let mut settings = crate::settings::ProfileSettings::default();
    assert!(settings.terminal_tools, "terminal tools default on");
    assert!(settings.tool_enabled(TOOL));
    settings.terminal_tools = false;
    assert!(!settings.tool_enabled(TOOL), "disabling terminal tools hides computer_use");
    settings.terminal_tools = true;
    settings.terminal_tools = false;
    settings.file_tools = true;
    assert!(!settings.tool_enabled(TOOL));
}

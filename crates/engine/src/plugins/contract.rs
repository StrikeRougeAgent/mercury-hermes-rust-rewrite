//! The published extension contract: which contribution classes this host accepts, and
//! which it declares unsupported before a plugin's `register()` runs.
//!
//! A plugin author reads this table instead of guessing at the stock Python API. Each row names
//! one class of contribution, whether the native host takes it, and when it takes effect. The
//! host process publishes the same rows from its `initialize` reply
//! (`capabilities.experimental.hermes.contract`), so a package can check itself before it
//! registers anything. An unsupported class is refused with a compatibility result, never
//! silently dropped.
//!
//! Bump `VERSION` whenever a row changes. Adding a class is additive for readers that key by
//! class name; changing a status or an activation boundary is not, so both need the bump.
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// The contract's name. It travels with the version so a reply is self-describing.
pub const SDK: &str = "hermes.plugin.sdk";
/// The contract's version. See the module note for when to bump it.
pub const VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The host registers it and a native consumer uses it.
    Supported,
    /// The host accepts and reports the registration; no native consumer runs it yet.
    Accepted,
    /// The host does not provide the interface. Registration gets a compatibility result.
    Unsupported,
}

/// How soon a registration can take effect once it is made.
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Activation {
    /// The running activation dispatches it immediately.
    Now,
    /// The next turn, or the next chat, rebuilds its prompt and tool list.
    NextTurn,
    /// A reload of the plugin's profile starts the new registration.
    Reload,
}

#[derive(Clone, Copy, Debug)]
pub struct Class {
    /// The class name extension authors key on.
    pub class: &'static str,
    pub status: Status,
    pub activation: Activation,
    /// One sentence a person can act on: what this build does, or what it does not do.
    pub note: &'static str,
}

use Activation::{NextTurn, Now, Reload};
use Status::{Accepted, Supported, Unsupported};
/// Every class this build has an answer for. A class that is absent is not part of the contract.
pub const CLASSES: [Class; 16] = [
    Class { class: "tool", status: Supported, activation: Now,
        note: "register_tool: an MCP tool the turn can call while this activation is current." },
    Class { class: "command", status: Supported, activation: Now,
        note: "register_command: a slash command resolved against the current activation." },
    Class { class: "hook", status: Supported, activation: Now,
        note: "register_hook: pre_tool_call, transform_tool_result, post_tool_call, on_session_end and on_session_delete." },
    Class { class: "system_prompt_section", status: Supported, activation: NextTurn,
        note: "register_system_prompt_section: text pinned into a chat's prompt at its next boundary." },
    Class { class: "context_reference", status: Supported, activation: NextTurn,
        note: "register_context_reference: an @prefix:value expansion a chat admits at its next boundary." },
    Class { class: "memory_provider", status: Supported, activation: Now,
        note: "register_memory_provider: opens one fresh provider per session for the selected plugin." },
    Class { class: "skill", status: Supported, activation: Reload,
        note: "A skills/ directory in the package joins the skill store when the profile reloads it." },
    Class { class: "mcp_server", status: Supported, activation: Reload,
        note: "mcp.json in an Agent Plugins v1 package is connected for every turn while enabled." },
    Class { class: "messaging_platform", status: Accepted, activation: Reload,
        note: "register_platform: stored and reported; this gateway does not start a native adapter for it." },
    Class { class: "model_provider", status: Unsupported, activation: Reload,
        note: "No register_model_provider: a plugin cannot add or replace a model endpoint." },
    Class { class: "terminal_provider", status: Unsupported, activation: Reload,
        note: "No terminal-provider interface: terminal tools belong to the profile's own runtime." },
    Class { class: "browser_provider", status: Unsupported, activation: Reload,
        note: "No browser/web/media provider interface: those tools come from the host's own bundles." },
    Class { class: "secret_store", status: Unsupported, activation: Reload,
        note: "No secret-store provider: agent.secret_scope only reads the profile's existing secrets." },
    Class { class: "cron", status: Unsupported, activation: Reload,
        note: "No scheduler interface: cron jobs are the profile's own routines, not plugin registrations." },
    Class { class: "delegation", status: Unsupported, activation: Reload,
        note: "No delegation interface: subagent work is driven by the profile's client, not a plugin." },
    Class { class: "desktop", status: Unsupported, activation: Reload,
        note: "No docked panes, themes, palette or composer contributions: a plugin page runs in the sandboxed web view." },
];

/// The table as the wire publishes it.
pub fn table() -> Value {
    let classes = CLASSES.iter().map(|entry| json!({
        "class": entry.class,
        "status": entry.status,
        "activation": entry.activation,
        "note": entry.note,
    })).collect::<Vec<_>>();
    let unsupported: Vec<&str> = CLASSES.iter()
        .filter(|entry| entry.status == Unsupported)
        .map(|entry| entry.class)
        .collect();
    json!({"contract": SDK, "version": VERSION, "classes": classes, "unsupported": unsupported})
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The published rows, exactly. A row changing here is a contract change: bump `VERSION`.
    const EXPECTED: [(&str, Status, Activation); 16] = [
        ("tool", Supported, Now),
        ("command", Supported, Now),
        ("hook", Supported, Now),
        ("system_prompt_section", Supported, NextTurn),
        ("context_reference", Supported, NextTurn),
        ("memory_provider", Supported, Now),
        ("skill", Supported, Reload),
        ("mcp_server", Supported, Reload),
        ("messaging_platform", Accepted, Reload),
        ("model_provider", Unsupported, Reload),
        ("terminal_provider", Unsupported, Reload),
        ("browser_provider", Unsupported, Reload),
        ("secret_store", Unsupported, Reload),
        ("cron", Unsupported, Reload),
        ("delegation", Unsupported, Reload),
        ("desktop", Unsupported, Reload),
    ];

    #[test]
    fn the_published_table_names_every_class_with_its_status_and_boundary() {
        let table = table();
        assert_eq!(table["contract"], SDK, "the payload carries its own contract name");
        assert_eq!(table["version"], json!(VERSION), "readers gate on this version");
        let rows: Vec<_> = table["classes"].as_array().unwrap().iter().map(|row| {
            assert!(!row["note"].as_str().unwrap().is_empty(), "every class explains itself: {row}");
            (row["class"].as_str().unwrap().to_owned(),
             serde_json::from_value::<Status>(row["status"].clone()).unwrap(),
             serde_json::from_value::<Activation>(row["activation"].clone()).unwrap())
        }).collect();
        let expected: Vec<_> = EXPECTED.iter().map(|&(class, status, activation)| (class.to_owned(), status, activation)).collect();
        assert_eq!(rows, expected, "a published row changes only with a version bump");
    }

    #[test]
    fn the_unsupported_list_is_exactly_the_declared_classes() {
        let declared = table()["unsupported"].clone();
        assert_eq!(declared, json!(["model_provider", "terminal_provider", "browser_provider",
            "secret_store", "cron", "delegation", "desktop"]),
            "an author checks this list before registering");
        assert!(CLASSES.iter().any(|entry| entry.class == "tool"), "a supported class stays out of the refusal list");
    }

    #[test]
    fn every_class_is_published_once_under_a_snake_case_name() {
        for entry in CLASSES {
            assert_eq!(CLASSES.iter().filter(|other| other.class == entry.class).count(), 1, "{} is listed once", entry.class);
            assert!(entry.class.bytes().all(|byte| byte.is_ascii_lowercase() || byte == b'_'), "{} is a class name", entry.class);
        }
        assert_eq!(CLASSES.len(), EXPECTED.len(), "the published rows are the tested rows");
    }
}

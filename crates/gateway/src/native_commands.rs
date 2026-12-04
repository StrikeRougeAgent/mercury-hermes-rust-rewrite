//! Typed native command definitions and shared parsing.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Action {
    Help,
    New,
    Version,
    Status,
    Usage,
    Context,
    Title,
    Model,
    Archive,
    Compress,
    Queue,
    Steer,
    Stop,
    Approve,
    Deny,
    ApprovalMode,
    ApprovalManual,
    ApprovalSmart,
    ApprovalOff,
    Config,
    Tools,
    Toolsets,
    CronList,
    CronAdd,
    CronRun,
    CronPause,
    CronResume,
    CronRemove,
    RollbackList,
    RollbackDiff,
    RollbackRestore,
    Cpa,
    CpaQuota,
    Identity,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Access {
    Native,
    Private,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Scope {
    Profile,
    Chat,
    LocalChat,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Gate {
    Always,
    Cpa,
    Ego,
    Checkpoints,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Busy {
    Allow,
    Idle,
    Handler,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Arguments {
    None,
    Optional,
    Required,
}

#[derive(Debug)]
pub(super) struct Definition {
    pub path: &'static str,
    pub aliases: &'static [&'static str],
    pub action: Action,
    pub access: Access,
    pub scope: Scope,
    pub gate: Gate,
    pub busy: Busy,
    pub arguments: Arguments,
    pub hint: &'static str,
    pub description: &'static str,
    pub category: &'static str,
}

macro_rules! def {
    ($path:literal, [$($alias:literal),*], $action:ident, $access:ident, $scope:ident, $gate:ident, $busy:ident, $args:ident, $hint:expr, $description:expr, $category:literal) => {
        Definition { path: $path, aliases: &[$($alias),*], action: Action::$action, access: Access::$access, scope: Scope::$scope, gate: Gate::$gate, busy: Busy::$busy, arguments: Arguments::$args, hint: $hint, description: $description, category: $category }
    };
}

pub(super) const DEFINITIONS: &[Definition] = &[
    def!(
        "help",
        ["commands"],
        Help,
        Native,
        Profile,
        Always,
        Allow,
        Optional,
        "[command]",
        "Show available commands",
        "Info"
    ),
    def!(
        "new",
        ["reset"],
        New,
        Native,
        Profile,
        Always,
        Allow,
        Optional,
        "[name]",
        "Start a new conversation",
        "Session"
    ),
    def!(
        "version",
        ["v"],
        Version,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Show the gateway version",
        "Info"
    ),
    def!(
        "status",
        [],
        Status,
        Native,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Show conversation status",
        "Info"
    ),
    def!(
        "usage",
        [],
        Usage,
        Native,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Show conversation usage",
        "Info"
    ),
    def!(
        "context",
        ["ctx"],
        Context,
        Native,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Show conversation context",
        "Info"
    ),
    def!(
        "title",
        [],
        Title,
        Native,
        Chat,
        Always,
        Handler,
        Optional,
        "[title]",
        "Show or set the conversation title",
        "Session"
    ),
    def!(
        "model",
        [],
        Model,
        Native,
        Chat,
        Always,
        Handler,
        Optional,
        "[model] [--provider <provider>]",
        "Show or select the model",
        "Configuration"
    ),
    def!(
        "archive",
        [],
        Archive,
        Private,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Archive the conversation",
        "Session"
    ),
    def!(
        "compress",
        ["compact"],
        Compress,
        Native,
        Chat,
        Always,
        Idle,
        None,
        "",
        "Compress conversation history",
        "Context"
    ),
    def!(
        "queue",
        ["q"],
        Queue,
        Native,
        Chat,
        Always,
        Allow,
        Optional,
        "[prompt]",
        "Inspect or queue a prompt",
        "Session"
    ),
    def!(
        "steer",
        ["s"],
        Steer,
        Native,
        Chat,
        Always,
        Allow,
        Required,
        "<prompt>",
        "Steer the active turn",
        "Session"
    ),
    def!(
        "stop",
        [],
        Stop,
        Native,
        Chat,
        Always,
        Allow,
        None,
        "",
        "Stop the active turn",
        "Session"
    ),
    def!(
        "approve",
        [],
        Approve,
        Native,
        Chat,
        Always,
        Allow,
        Optional,
        "[id]",
        "Approve the pending request",
        "Session"
    ),
    def!(
        "deny",
        [],
        Deny,
        Native,
        Chat,
        Always,
        Allow,
        Optional,
        "[id]",
        "Deny the pending request",
        "Session"
    ),
    def!(
        "approvals",
        ["approvals mode"],
        ApprovalMode,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Show approval mode",
        "Configuration"
    ),
    def!(
        "approvals manual",
        [],
        ApprovalManual,
        Private,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Set manual approvals",
        "Configuration"
    ),
    def!(
        "approvals smart",
        [],
        ApprovalSmart,
        Private,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Set smart approvals",
        "Configuration"
    ),
    def!(
        "approvals off",
        [],
        ApprovalOff,
        Private,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Disable approval prompts",
        "Configuration"
    ),
    def!(
        "config",
        ["config show"],
        Config,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "Show profile configuration",
        "Configuration"
    ),
    def!(
        "tools",
        [],
        Tools,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "List tools",
        "Tools & Skills"
    ),
    def!(
        "toolsets",
        [],
        Toolsets,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "List toolsets",
        "Tools & Skills"
    ),
    def!(
        "cron",
        ["cron list"],
        CronList,
        Native,
        Profile,
        Always,
        Allow,
        None,
        "",
        "List scheduled routines",
        "Background & Automation"
    ),
    def!(
        "cron add",
        [],
        CronAdd,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<schedule> -- <prompt>",
        "Add a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "cron run",
        [],
        CronRun,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<id>",
        "Run a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "cron pause",
        [],
        CronPause,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<id>",
        "Pause a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "cron resume",
        [],
        CronResume,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<id>",
        "Resume a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "cron remove",
        [],
        CronRemove,
        Private,
        Profile,
        Always,
        Allow,
        Required,
        "<id>",
        "Remove a scheduled routine",
        "Background & Automation"
    ),
    def!(
        "rollback",
        ["rollback list"],
        RollbackList,
        Native,
        Chat,
        Checkpoints,
        Allow,
        None,
        "",
        "List conversation checkpoints",
        "Context"
    ),
    def!(
        "rollback diff",
        [],
        RollbackDiff,
        Private,
        Chat,
        Checkpoints,
        Allow,
        Required,
        "<checkpoint>",
        "Preview a checkpoint",
        "Context"
    ),
    def!(
        "rollback restore",
        [],
        RollbackRestore,
        Private,
        Chat,
        Checkpoints,
        Idle,
        Required,
        "<checkpoint>",
        "Restore a checkpoint",
        "Context"
    ),
    def!(
        "cpa",
        [],
        Cpa,
        Private,
        LocalChat,
        Cpa,
        Idle,
        Optional,
        super::cpa_status::USAGE,
        super::cpa_status::DESCRIPTION,
        "Plugin commands"
    ),
    def!(
        "cpa quota",
        [],
        CpaQuota,
        Private,
        LocalChat,
        Cpa,
        Idle,
        Optional,
        "[endpoint] [provider]",
        "Show CLIProxyAPI live quota",
        "Plugin commands"
    ),
    def!(
        "identity",
        [],
        Identity,
        Private,
        LocalChat,
        Ego,
        Handler,
        Optional,
        "[exact text]",
        "Review and approve the active Reliquary Ego Identity",
        "Plugin commands"
    ),
];

// Historical stock names remain protected even if no native implementation is active.
const RESERVED: &[&str] = &[
    "agents",
    "tasks",
    "approvals",
    "archive",
    "archive-tree",
    "battery",
    "bg",
    "background",
    "blueprint",
    "bp",
    "branch",
    "fork",
    "browser",
    "btw",
    "bundles",
    "codex-runtime",
    "compress",
    "compact",
    "config",
    "context",
    "ctx",
    "cpa",
    "debug",
    "diff",
    "egress",
    "export",
    "focus",
    "goal",
    "handoff",
    "hatch",
    "generate-pet",
    "heartbeat",
    "hb",
    "help",
    "commands",
    "import",
    "init",
    "journey",
    "learning",
    "memory-graph",
    "learn",
    "loop",
    "memory",
    "moa",
    "new",
    "reset",
    "palette",
    "pause",
    "personality",
    "pet",
    "plan",
    "platform",
    "profile",
    "prompt",
    "queue",
    "q",
    "reasoning",
    "refine",
    "resume",
    "sessions",
    "switch",
    "retry",
    "review",
    "rollback",
    "save",
    "skills",
    "skin",
    "start",
    "status",
    "steer",
    "s",
    "stop",
    "subgoal",
    "subscription",
    "suggestions",
    "timestamps",
    "ts",
    "title",
    "tools",
    "topic",
    "topup",
    "undo",
    "usage",
    "version",
    "v",
    "wake",
    "whoami",
    "model",
    "busy",
    "copy",
    "cron",
    "footer",
    "gateway",
    "image",
    "identity",
    "indicator",
    "paste",
    "platforms",
    "plugins",
    "redraw",
    "reload",
    "restart",
    "rewind",
    "sb",
    "set-home",
    "sethome",
    "snap",
    "snapshot",
    "statusbar",
    "toolsets",
    "verbose",
    "worktree",
    "yolo",
    "quit",
    "exit",
    "clear",
    "theme",
    "doctor",
    "update",
];

pub(super) const RETIRED_HINT: &str = "Use /loop … --later --forever.";

pub(super) fn canonical_word(name: &str) -> String {
    name.trim()
        .trim_start_matches('/')
        .to_ascii_lowercase()
        .replace('_', "-")
}

pub(super) fn is_reserved(name: &str) -> bool {
    let name = canonical_word(name);
    RESERVED.contains(&name.as_str())
        || DEFINITIONS.iter().any(|d| {
            std::iter::once(d.path)
                .chain(d.aliases.iter().copied())
                .any(|path| path.split_whitespace().next() == Some(name.as_str()))
        })
}

#[derive(Debug)]
pub(super) enum Parsed<'a> {
    Builtin {
        definition: &'static Definition,
        args: &'a str,
    },
    Retired {
        name: String,
    },
    Reserved {
        name: String,
    },
    Plugin {
        name: String,
        args: &'a str,
    },
    Invalid,
}

/// Match complete words, favoring folded definitions over their parent command.
pub(super) fn parse(raw: &str) -> Parsed<'_> {
    let input = raw.trim_start().trim_start_matches('/').trim_start();
    let Some(first) = input.split_whitespace().next() else {
        return Parsed::Invalid;
    };
    let root = canonical_word(first);
    if root.is_empty() {
        return Parsed::Invalid;
    }
    if matches!(root.as_str(), "heartbeat" | "hb") {
        return Parsed::Retired { name: root };
    }
    let mut best: Option<(&Definition, usize, &str)> = None;
    for definition in DEFINITIONS {
        for path in std::iter::once(definition.path).chain(definition.aliases.iter().copied()) {
            let mut remaining = input;
            let mut matched = true;
            let mut count = 0;
            for expected in path.split_whitespace() {
                remaining = remaining.trim_start();
                let end = remaining
                    .find(char::is_whitespace)
                    .unwrap_or(remaining.len());
                if end == 0 || canonical_word(&remaining[..end]) != expected {
                    matched = false;
                    break;
                }
                remaining = &remaining[end..];
                count += 1;
            }
            if matched && best.as_ref().is_none_or(|(_, n, _)| count > *n) {
                best = Some((definition, count, remaining.trim_start()));
            }
        }
    }
    if let Some((definition, _, args)) = best {
        return Parsed::Builtin { definition, args };
    }
    if is_reserved(&root) {
        return Parsed::Reserved { name: root };
    }
    // Keep the plugin worker protocol's original single-delimiter split.
    let args = input
        .trim_end()
        .split_once(char::is_whitespace)
        .map_or("", |(_, args)| args);
    Parsed::Plugin { name: root, args }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn aliases_folded_paths_and_arguments() {
        match parse(" /CRON   PAUSE  task  one ") {
            Parsed::Builtin { definition, args } => {
                assert_eq!(definition.action, Action::CronPause);
                assert_eq!(args, "task  one ");
            }
            other => panic!("{other:?}"),
        }
        for (text, action) in [
            ("/CTX", Action::Context),
            ("/cron list", Action::CronList),
            ("/reset", Action::New),
            ("/approvals mode", Action::ApprovalMode),
        ] {
            assert!(
                matches!(parse(text), Parsed::Builtin { definition, .. } if definition.action == action)
            );
        }
        assert!(
            matches!(parse("/my_plugin  a  b "), Parsed::Plugin { name, args } if name == "my-plugin" && args == " a  b")
        );
    }
    #[test]
    fn reserved_and_retired_names_cannot_be_claimed() {
        for name in [
            "/HB",
            "heartbeat",
            "codex_runtime",
            "cron",
            "approvals",
            "approve",
            "identity",
        ] {
            assert!(is_reserved(name));
        }
        for name in ["/hb", "/heartbeat"] {
            assert!(matches!(parse(name), Parsed::Retired { .. }));
        }
        assert!(matches!(parse("/loop"), Parsed::Reserved { .. }));
        assert!(matches!(parse(" /  "), Parsed::Invalid));
    }
    #[test]
    fn normalized_paths_are_unique() {
        let mut names = std::collections::HashSet::new();
        for def in DEFINITIONS {
            for path in std::iter::once(def.path).chain(def.aliases.iter().copied()) {
                let normalized = path
                    .split_whitespace()
                    .map(canonical_word)
                    .collect::<Vec<_>>()
                    .join(" ");
                assert!(
                    names.insert(normalized.clone()),
                    "duplicate path {normalized}"
                );
            }
        }
    }
}

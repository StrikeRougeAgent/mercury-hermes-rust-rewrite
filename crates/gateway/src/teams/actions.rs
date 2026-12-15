//! Authorization classification for Mercury's advertised gateway operations.
use serde_json::Value;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    Public,
    Admission,
    Profile,
    ProviderAdministration,
    UnscopedProfile,
    Session,
    SessionCreate,
    SessionCollection,
    BulkSessions,
    Project,
    ProjectCollection,
    ProjectPath,
    Bot,
    BotCollection,
    Group,
    GroupCollection,
    Workspace,
    Routine,
    Messaging,
    Slash,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Operation {
    pub target: Target,
    pub actions: &'static [&'static str],
}

const fn on(target: Target, actions: &'static [&'static str]) -> Operation {
    Operation { target, actions }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClassificationError {
    UnknownMethod,
    UnknownAction,
}

/// The string a field names, Unicode-trimmed the way handlers trim it
/// (`str::trim`). The dispatch write-gate and this classifier must read
/// the field through the same normalization as the handler, or a
/// whitespace-padded write slips past the gate/classifier as an unknown
/// read while the handler still executes it as the write. Test-only in
/// this slice (the payload-split classifiers that call it land with
/// their verbs); the helper pins the shared normalization contract.
#[cfg(test)]
pub(crate) fn trimmed_action<'a>(params: &'a Value, field: &str) -> Option<&'a str> {
    params.get(field)?.as_str().map(str::trim)
}

pub fn classify(method: &str, params: &Value) -> Result<Operation, ClassificationError> {
    use ClassificationError::{UnknownAction, UnknownMethod};
    use Target::*;

    let operation = match method {
        "ping" | "gateway.ping" | "i18n.languages" | "i18n.catalog" => on(Public, &[]),
        "rpc.discover" | "runtime.describe" | "gateway.capabilities" | "client.capabilities" | "client.hello" => {
            on(Admission, &[])
        }
        "session.create" => on(SessionCreate, &["create_session", "view_session"]),
        "session.branch" | "session.branch_whole" => {
            on(SessionCreate, &["create_session", "view_session"])
        }
        "session.list" | "session.active_list" | "session.most_recent" => {
            on(SessionCollection, &["view_session"])
        }
        "session.resume"
        | "session.activate"
        | "session.history"
        | "session.info"
        | "session.status"
        | "session.export"
        | "session.transcript"
        | "session.stats"
        | "session.events.since"
        | "session.events.stats"
        | "session.context_breakdown"
        | "session.usage"
        | "session.account_usage"
        | "prompt.receipt"
        | "session.control.read" => on(Session, &["view_session"]),
        "session.close" | "session.detach" => on(Session, &["view_session"]),
        "prompt.submit" => on(Session, &["use_session"]),
        "prompt.background" => on(Session, &["use_session"]),
        "prompt.btw" => on(Session, &["view_session", "use_session"]),
        "prompt.cancel" => on(Session, &["cancel_turn"]),
        "session.interrupt" => on(Session, &["interrupt_turn"]),
        "prompt.replace_queued" => on(Session, &["edit_queued_input"]),
        "prompt.steer_queued" => on(Session, &["steer_turn"]),
        "session.steer" => on(Session, &["steer_turn"]),
        "session.redirect" => on(Session, &["redirect_turn"]),
        "clarify.respond" => on(Session, &["clarify_turn"]),
        "session.control" => on(Session, &["control_session"]),
        "prompt.resolve_unknown" => on(Session, &["resolve_unknown_turn"]),
        // Cross-session by bare request id, with no session to scope it to:
        // owner-only, like the other unscoped profile effects. A member who
        // missed a prompt frame answers through the session-scoped verbs.
        | "request.answer"
        | "prompt.history.add"
        | "prompt.history.list" => on(UnscopedProfile, &[]),
        "prompt.resume_parked" | "prompt.resume_queue" => on(Session, &["resume_parked_turn"]),
        "session.title" => on(Session, &["rename_session"]),
        "session.cwd.set" => on(Session, &["set_session_cwd"]),
        "session.mutate" => match params["operation"].as_str() {
            Some("rename") => on(Session, &["rename_session"]),
            Some("model") => on(Session, &["set_session_model"]),
            Some("rewind") => on(Session, &["rewind_session"]),
            _ => return Err(UnknownAction),
        },
        "catalog.session.set" => match (params.get("pinned"), params.get("archived")) {
            (Some(pin), Some(archive)) if pin.is_boolean() && archive.is_boolean() => {
                on(Session, &["pin_session", "archive_session"])
            }
            (Some(pin), None) if pin.is_boolean() => on(Session, &["pin_session"]),
            (None, Some(archive)) if archive.is_boolean() => on(Session, &["archive_session"]),
            _ => return Err(UnknownAction),
        },
        "catalog.session.move" => on(Session, &["rename_session"]),
        "catalog.archive_inactive" => on(BulkSessions, &["archive_session"]),
        "session.prune" => on(BulkSessions, &["delete_session"]),
        "session.archive" => on(Session, &["archive_session"]),
        "session.undo" => on(Session, &["rewind_session"]),
        "terminal.resize" if params["cols"].is_null() => on(Session, &["view_session"]),
        "terminal.resize" => on(Session, &["control_session"]),
        "catalog.session.delete" | "session.delete" => on(Session, &["delete_session"]),
        "session.compress" => on(Session, &["compress_session"]),
        "session.rewind.preview" => on(UnscopedProfile, &[]),
        "session.context.refresh" => on(UnscopedProfile, &[]),
        "profiles.describe" | "profiles.list" | "profiles.get_asset" => on(Profile, &["view_profile"]),
        "profiles.create" => on(Profile, &["create_profile"]),
        "profiles.configure" | "profiles.set_asset" => on(Profile, &["edit_profile"]),
        "spawn_tree.list" | "spawn_tree.load" => on(Profile, &["view_profile"]),
        "spawn_tree.save" => on(Profile, &["edit_profile"]),
        "projects.for_cwd" => on(ProjectPath, &["view_project"]),
        "projects.get" => on(Project, &["view_project"]),
        "projects.project_sessions" => on(Project, &["view_project"]),
        "projects.list" => on(ProjectCollection, &["view_project"]),
        "projects.create" if params["use"] == true => {
            on(Profile, &["create_project", "select_project"])
        }
        "projects.create" => on(Profile, &["create_project"]),
        "projects.archive" => on(Project, &["archive_project"]),
        "projects.delete" => on(Project, &["delete_project"]),
        "projects.update" => on(Project, &["edit_project"]),
        "projects.set_active" => on(Project, &["select_project"]),
        "agents.list" => on(BotCollection, &["view_bots"]),
        "bots.list" => on(BotCollection, &["view_session"]),
        "bots.open" => on(Bot, &["view_session", "create_session"]),
        "bots.create" => on(Profile, &["create_bot"]),
        "bots.update" => on(Bot, &["edit_bot"]),
        "bots.delete" => on(Bot, &["delete_bot"]),
        "groups.list" => on(GroupCollection, &["view_session"]),
        "groups.get" => on(Group, &["view_session"]),
        "groups.open" => on(Group, &["view_session", "create_session"]),
        "groups.create" => on(Profile, &["create_group"]),
        "groups.update" => on(Group, &["edit_group"]),
        "groups.delete" => on(Group, &["delete_group"]),
        "groups.capabilities" => on(Admission, &[]),
        "catalog.bot.delete" => on(Bot, &["delete_bot"]),
        "approval.pending" | "approval.received" => on(Session, &["view_approvals"]),
        "approval.respond" => on(Session, &["respond_to_approval"]),
        "file.attach" => on(Session, &["attach_files"]),
        "image.attach_bytes" | "image.detach" => on(Session, &["attach_files"]),
        "complete.path" => on(Workspace, &["browse_workspace_paths"]),
        "shell.exec" => on(Workspace, &["run_shell"]),
        "process.list" => on(Session, &["list_processes"]),
        "delegation.list" | "delegation.cancel" => on(UnscopedProfile, &[]),
        "process.stop" => on(Session, &["stop_process"]),
        "process.kill" => on(Session, &["kill_process"]),
        "rollback.list" => on(Session, &["view_snapshots"]),
        "rollback.diff" => on(Session, &["view_diffs"]),
        "rollback.session_diff" => on(Session, &["view_session"]),
        "rollback.restore" => on(Session, &["restore_snapshot"]),
        "model.options" => on(Profile, &["view_model_options"]),
        "llm.oneshot" => on(Profile, &["invoke_model"]),
        "config.get" => on(Profile, &["read_configuration"]),
        "config.set" => on(Profile, &["set_configuration"]),
        "config.show" => on(Profile, &["read_configuration"]),
        "provider.get" | "provider.set" => on(ProviderAdministration, &[]),
        "provider.usage" => on(Profile, &["view_model_options"]),
        "session.route"
        | "session.handoff"
        | "room.handoff"
        | "peer.submit"
        | "peer.result"
        | "catalog.session.move_pin"
        | "display.install"
        | "display.lease.acquire"
        | "display.lease.release"
        | "display.start"
        | "display.status"
        | "display.stop"
        | "display.thumbnail"
        | "session.search"
        | "session.search.rebuild"
        | "onboarding.state"
        | "inbox.list"
        | "inbox.read"
        | "free_tier.status"
        | "free_tier.provision"
        | "free_tier.ack_notice"
        | "free_tier.challenge_result"
        | "skill.curator.configure"
        | "skill.curator.consolidate"
        | "skill.curator.pause"
        | "skill.curator.pin"
        | "skill.curator.restore"
        | "skill.curator.resume"
        | "skill.curator.status"
        | "skill.learning.graph"
        | "skill.protect"
        | "skill.review.approve"
        | "skill.review.get"
        | "skill.review.list"
        | "skill.review.reject"
        | "skill.rollback"
        // Bot-relay doors are Desktop/native plumbing over install-wide and
        // cross-profile stores with no member resource boundary; members get
        // neither discovery nor access (bot_delivery.list opens other
        // profiles' delivery receipts, like upstream's off-reader treatment).
        | "bot_delivery.list"
        | "bot_relay.cancel"
        | "bot_relay.deliver"
        | "bot_relay.outbox.drain"
        | "bot_relay.reply"
        | "bot_relay.roster.sync"
        | "bot_relay.settle"
        // `image.attach` names a file on the gateway host: local-native
        // only (the handler refuses non-local-native peers again); the
        // bytes and detach variants above stage through the session
        // like `file.attach`.
        | "image.attach"
        | "worker.adopt"
        | "worker.persist"
        | "worker.register" => on(UnscopedProfile, &[]),
        "insights.get" | "usage.bars" => on(Profile, &["view_gateway_diagnostics"]),
        "setup.status" => on(Profile, &["view_setup"]),
        "verification.status" => on(Profile, &["view_setup"]),
        // Read-only workspace sniffing for a caller-named cwd, like
        // verification.status's bare-cwd read: profile discover scope.
        "project.facts" => on(Profile, &["view_setup"]),
        "setup.runtime_check" => on(Profile, &["check_runtime"]),
        "system.battery" | "machine.facts" => on(Profile, &["view_system_status"]),
        // command.dispatch shares command.resolve's classification, but it
        // executes: the handler keeps every underlying gate (private access,
        // session attachment, local-chat scope), and dispatch stays off
        // member_profile_read, so members neither discover nor call it.
        "commands.catalog" | "command.resolve" | "command.dispatch" | "command.complete" | "complete.slash" => {
            on(Profile, &["discover_commands"])
        }
        "tools.list" | "tools.show" | "toolsets.list" => on(Profile, &["discover_tools"]),
        "tools.configure" => on(Profile, &["configure_tools"]),
        "plugins.list" => on(Profile, &["discover_plugins"]),
        "mcp.servers.list" => on(Profile, &["discover_mcp_servers"]),
        "memory.providers" => on(Profile, &["discover_memory_providers"]),
        "reload.env" => on(Profile, &["reload_env"]),
        "reload.mcp" => on(Profile, &["reload_mcp"]),
        "skills.reload" => on(Profile, &["reload_skills"]),
        "memory.provider.set" => on(Profile, &["set_memory_provider"]),
        "plugins.memory.sync" => on(Profile, &["sync_memory"]),
        "plugins.memory.archive_search" | "plugins.memory.source_read" => on(Session, &["view_session"]),
        "slash.exec" => on(Slash, &[]),
        "cron.manage" => match params.get("action") {
            None | Some(Value::Null) => on(Routine, &["view_routines"]),
            Some(action) => match action.as_str() {
                Some("list") => on(Routine, &["view_routines"]),
                Some("activate_import") => on(Routine, &["resume_routine", "view_routines"]),
                Some("add" | "create") => on(Routine, &["create_routine", "view_routines"]),
                Some("pause") => on(Routine, &["pause_routine", "view_routines"]),
                Some("resume") => on(Routine, &["resume_routine", "view_routines"]),
                Some("remove" | "delete") => on(Routine, &["delete_routine", "view_routines"]),
                Some("run" | "arm" | "fire") => on(Routine, &["run_routine", "view_routines"]),
                _ => return Err(UnknownAction),
            },
        },
        "cron.chat" => on(Routine, &["view_routines", "view_session"]),
        "cron.trigger" => on(Routine, &["run_routine"]),
        "cron.submit" => {
            if params.get("request_id").is_some_and(|value| !value.is_null()) {
                on(Routine, &["run_routine", "view_routines"])
            } else {
                on(Routine, &["create_routine", "view_routines"])
            }
        }
        "cron.status" => on(Routine, &["view_routines"]),
        "cron.cancel" => on(Routine, &["cancel_routine", "view_routines"]),
        "cron.recover" => {
            if params.get("job_id").is_some_and(|value| !value.is_null())
                || params.get("request_id").is_some_and(|value| !value.is_null())
            {
                on(Routine, &["view_routines"])
            } else {
                on(Routine, &["cancel_routine", "view_routines"])
            }
        }
        "telegram.status" | "messaging.status" => on(Messaging, &["view_connector_state"]),
        "telegram.connect" => on(Messaging, &["connect_connector"]),
        "telegram.disconnect" => on(Messaging, &["disconnect_connector"]),
        "telegram.send" | "messaging.send" => on(Messaging, &["send_message"]),
        "telegram.resolve_delivery" | "messaging.resolve_delivery" => {
            on(Messaging, &["resolve_delivery"])
        }
        "messaging.restore_route" => on(Messaging, &["restore_route"]),
        "messaging.bind_conversation" => on(Messaging, &["bind_conversation"]),
        "messaging.bind_provisioned_destination" => on(Messaging, &["bind_destination"]),
        "messaging.wake_target" => on(Messaging, &["wake_target"]),
        "messaging.profile.settings" => on(Messaging, &["view_connector_settings"]),
        "messaging.profile.enrollment_begin" | "messaging.profile.enrollment_complete" => {
            on(Messaging, &["enroll_connector"])
        }
        "messaging.profile.enable" => on(Messaging, &["enable_connector"]),
        "messaging.profile.policy" => on(Messaging, &["edit_route_policy"]),
        "messaging.profile.pair" => on(Messaging, &["pair_connector"]),
        "messaging.profile.pending_pairings" => on(Messaging, &["view_pairings"]),
        "messaging.profile.unpair" => on(Messaging, &["unpair_connector"]),
        _ => return Err(UnknownMethod),
    };
    Ok(operation)
}

pub fn stock_adapter_operation(operation: &str) -> Result<Operation, ClassificationError> {
    use Target::Messaging;

    match operation {
        "list" => Ok(on(Messaging, &["view_connector_settings"])),
        "create" => Ok(on(Messaging, &["create_connector"])),
        "edit" => Ok(on(Messaging, &["edit_connector"])),
        _ => Err(ClassificationError::UnknownAction),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mutations_require_every_supplied_effect() {
        assert_eq!(
            classify(
                "catalog.session.set",
                &json!({"pinned":false,"archived":false})
            )
            .unwrap()
            .actions,
            &["pin_session", "archive_session"]
        );
        assert_eq!(
            classify("catalog.session.set", &json!({"pinned":false,"archived":1})),
            Err(ClassificationError::UnknownAction)
        );
        assert_eq!(
            classify("session.mutate", &json!({"operation":"rewind"}))
                .unwrap()
                .actions,
            &["rewind_session"]
        );
        let undo = classify("session.undo", &json!({"session_id":"session-1"})).unwrap();
        assert_eq!(undo.target, Target::Session);
        assert_eq!(undo.actions, &["rewind_session"]);
        let catalog = classify("i18n.catalog", &json!({"lang":"en"})).unwrap();
        assert_eq!(catalog.target, Target::Public);
        assert!(catalog.actions.is_empty());
        assert_eq!(
            classify("cron.manage", &json!({"action":"list"}))
                .unwrap()
                .actions,
            &["view_routines"]
        );
        assert_eq!(
            classify("cron.manage", &json!({"action":"run"}))
                .unwrap()
                .actions,
            &["run_routine", "view_routines"]
        );
        assert_eq!(
            classify("cron.manage", &json!({"action":false})),
            Err(ClassificationError::UnknownAction)
        );
        assert_eq!(
            classify("cron.submit", &json!({"job_id":"j","request_id":"r"})).unwrap().actions,
            &["run_routine", "view_routines"]
        );
        assert_eq!(
            classify("cron.submit", &json!({"prompt":"p"})).unwrap().actions,
            &["create_routine", "view_routines"]
        );
        assert_eq!(classify("cron.status", &json!({"job_id":"j"})).unwrap().actions, &["view_routines"]);
        assert_eq!(
            classify("cron.cancel", &json!({"run_id":"r"})).unwrap().actions,
            &["cancel_routine", "view_routines"]
        );
        assert_eq!(
            classify("cron.recover", &json!({"job_id":"j","request_id":"r"})).unwrap().actions,
            &["view_routines"]
        );
        assert_eq!(
            classify("cron.recover", &json!({})).unwrap().actions,
            &["cancel_routine", "view_routines"]
        );
        let asset_read = classify("profiles.get_asset", &json!({"name":"work"})).unwrap();
        assert_eq!(asset_read.target, Target::Profile);
        assert_eq!(asset_read.actions, &["view_profile"]);
        let asset_write = classify("profiles.set_asset", &json!({"name":"work"})).unwrap();
        assert_eq!(asset_write.target, Target::Profile);
        assert_eq!(asset_write.actions, &["edit_profile"]);
        assert!(!asset_write.actions.contains(&"view_profile"));
        let tree_read = classify("spawn_tree.load", &json!({"path":"snapshots/one.json"})).unwrap();
        assert_eq!(tree_read.target, Target::Profile);
        assert_eq!(tree_read.actions, &["view_profile"]);
        let tree_write = classify("spawn_tree.save", &json!({"subagents":[{}]})).unwrap();
        assert_eq!(tree_write.target, Target::Profile);
        assert_eq!(tree_write.actions, &["edit_profile"]);
        assert!(!tree_write.actions.contains(&"view_profile"));
        for method in ["session.branch", "session.branch_whole"] {
            let branched = classify(method, &json!({"session_id":"session-1"})).unwrap();
            assert_eq!(branched.target, Target::SessionCreate, "{method}");
            assert_eq!(branched.actions, &["create_session", "view_session"], "{method}");
        }
        let export = classify("session.export", &json!({"session_id":"session-1"})).unwrap();
        assert_eq!(export.target, Target::Session);
        assert_eq!(export.actions, &["view_session"]);
        for method in ["session.transcript", "session.stats", "session.events.stats"] {
            let classified = classify(method, &json!({"session_id":"session-1"})).unwrap();
            assert_eq!(classified.target, Target::Session, "{method}");
            assert_eq!(classified.actions, &["view_session"], "{method}");
        }
        let control_read = classify("session.control.read", &json!({"session_id":"s"})).unwrap();
        assert_eq!(control_read.target, Target::Session);
        assert_eq!(control_read.actions, &["view_session"]);
        let control = classify("session.control", &json!({"session_id":"s", "action":"loop.pause"})).unwrap();
        assert_eq!(control.target, Target::Session);
        assert_eq!(control.actions, &["control_session"]);
        let steer_queued = classify("prompt.steer_queued", &json!({"session_id":"s", "admission_id":"a"})).unwrap();
        assert_eq!(steer_queued.target, Target::Session);
        assert_eq!(steer_queued.actions, &["steer_turn"]);
        let capabilities = classify("groups.capabilities", &json!({})).unwrap();
        assert_eq!(capabilities.target, Target::Admission);
        assert!(capabilities.actions.is_empty());
        for method in [
            "groups.send",
            "groups.state",
            "groups.context",
            "groups.log",
            "groups.stop",
            "groups.continue",
            "groups.retry",
            "groups.rename",
            "groups.disband",
            "groups.approve",
            "groups.promote",
            "groups.demote",
            "groups.discard",
        ] {
            assert_eq!(
                classify(method, &json!({"room_id":"g"})),
                Err(ClassificationError::UnknownMethod),
                "{method}"
            );
        }

        let btw = classify("prompt.btw", &json!({"session_id":"s", "text":"aside"})).unwrap();
        assert_eq!(btw.target, Target::Session);
        assert_eq!(btw.actions, &["view_session", "use_session"]);
        let session_diff = classify("rollback.session_diff", &json!({"session_id":"s"})).unwrap();
        assert_eq!(session_diff.target, Target::Session);
        assert_eq!(session_diff.actions, &["view_session"]);
        // Only local owners may read image paths on the host.
        for method in ["image.attach_bytes", "image.detach"] {
            let classified = classify(method, &json!({"session_id": "s"})).unwrap();
            assert_eq!(classified.target, Target::Session, "{method}");
            assert_eq!(classified.actions, &["attach_files"], "{method}");
        }
        let by_path = classify("image.attach", &json!({"session_id": "s", "path": "/tmp/x.png"})).unwrap();
        assert_eq!(by_path.target, Target::UnscopedProfile);
        assert!(by_path.actions.is_empty());
        assert_eq!(
            classify("unknown.operation", &json!({})),
            Err(ClassificationError::UnknownMethod)
        );
        let machine = classify("machine.facts", &json!({})).unwrap();
        assert_eq!(machine.target, Target::Profile);
        assert_eq!(machine.actions, &["view_system_status"]);
        let project = classify("project.facts", &json!({"cwd": "/tmp/x"})).unwrap();
        assert_eq!(project.target, Target::Profile);
        assert_eq!(project.actions, &["view_setup"]);

    }
}

//! Contract between the gateway's committed conversation log and a stock memory plugin.

use crate::{Library, Project, SessionSummary};
use anyhow::Result;
use hermes_engine::{
    Config, Turn,
    inference::ProviderRoute,
    memory_capture::{CaptureBinding, CaptureReceipt, MemoryRetentionBinding, PendingMemoryCapture},
    native_ego::EgoAccess,
    native_memory::MemoryQuery,
};
use std::sync::Arc;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct MoveReceipt {
    pub resulting_head: [u8; 32],
    #[serde(default)]
    pub source_work: bool,
    #[serde(default)]
    pub destination_work: bool,
    #[serde(default)]
    pub work_phy: Option<[u8; 16]>,
}

impl MoveReceipt {
    pub fn unchanged(head: [u8; 32]) -> Self {
        Self {
            resulting_head: head,
            source_work: false,
            destination_work: false,
            work_phy: None,
        }
    }
}

pub trait MemoryPlugin: Send + Sync {
    fn open(
        &self,
        library: &Library,
        profile_name: &str,
        enroll: bool,
    ) -> Result<Option<Arc<dyn MemoryStore>>>;

    /// Inspect the existing profile registration without mounting or enrolling memory.
    fn registered_capture_owner(&self, _home: &std::path::Path, _project: Option<&str>) -> Result<Option<[u8; 16]>> {
        Ok(None)
    }

    /// Update an existing installation's project files while capture is disabled.
    fn sync_inactive_projects(&self, library: &Library, profile_name: &str) -> Result<()>;

    /// A warning means the host rename was committed and plugin recovery remains pending.
    fn rename_profile(&self, library: &Library, from: &str, to: &str) -> Result<Option<String>>;

    /// Remove plugin-owned data while the host holds the profile lifecycle fence.
    fn purge_profile_data(&self, home: &std::path::Path, name: &str) -> Result<()>;
}

pub trait MemoryStore: Send + Sync {
    /// Refresh the managed profile runtime independently of a chat turn.
    fn configure_profile_runtime(&self, _config: &Config) -> Result<()> {
        Ok(())
    }
    fn configure_profile_route(&self, route: &ProviderRoute) -> Result<()> {
        self.configure_profile_runtime(&route.config)
    }

    /// Reconcile saved model routes during the profile's normal maintenance pass.
    fn refresh_profile_runtime(&self, _config: &Config) -> Result<()> {
        Ok(())
    }
    fn refresh_profile_route(&self, route: &ProviderRoute) -> Result<()> {
        self.refresh_profile_runtime(&route.config)
    }

    /// Does a change in the profile's native admission require new owner mounts?
    fn needs_profile_remount(&self) -> Result<bool> {
        Ok(false)
    }

    /// Fence results and stop private workers before changing the profile mount.
    fn pause_for_remount(&self) {
        self.pause_ego();
    }

    fn pause_ego(&self) {}

    fn ego(
        self: Arc<Self>,
        _sources: Arc<dyn MemorySources>,
        _session_id: String,
        _binding: Option<CaptureBinding>,
    ) -> Result<Option<Arc<dyn EgoAccess>>> {
        Ok(None)
    }

    /// Called before binding a new chat. Existing chats retain their stored binding.
    fn binding_for_new_session(&self, summary: &SessionSummary) -> Result<Option<CaptureBinding>>;
    /// Bind future turns of the canonical roster chat to this already enrolled bot.
    fn binding_for_bot_chat(&self, _summary: &SessionSummary) -> Result<Option<CaptureBinding>> {
        Ok(None)
    }
    fn projects_changed(&self, projects: &[Project]) -> bool;
    fn prepare_memory_retention(
        &self, _binding: &CaptureBinding, _key: [u8; 32],
    ) -> Result<Option<MemoryRetentionBinding>> {
        Ok(None)
    }
    fn memory_retention_status(
        &self, _binding: &CaptureBinding, _session: &str, _request: [u8; 32],
    ) -> Result<Option<serde_json::Value>> {
        Ok(None)
    }
    fn stage(
        &self,
        capture: &PendingMemoryCapture,
        turn: &Turn,
        previous: Option<[u8; 32]>,
    ) -> Result<CaptureReceipt>;
    fn ensure_processing(
        &self,
        binding: &CaptureBinding,
        session_id: &str,
        receipt: &CaptureReceipt,
        config: &Config,
    ) -> Result<bool>;
    fn ensure_processing_on_route(&self, binding: &CaptureBinding, session_id: &str,
        receipt: &CaptureReceipt, route: &ProviderRoute) -> Result<bool> {
        self.ensure_processing(binding, session_id, receipt, &route.config)
    }
    fn stop_processing(&self);
    /// Release a superseded host archive fence only when the accepted Core copy is still live.
    fn release_legacy_archive_fence(
        &self,
        binding: &CaptureBinding,
        session_id: &str,
        initial_proof: Option<(&CaptureReceipt, &str)>,
    ) -> Result<bool>;
    /// True after Core has acknowledged the deletion, or if no copy exists.
    fn terminal_source(&self, session_id: &str, config: &Config) -> Result<bool>;
    /// Chats whose copy is fenced and whose removal Core has not acknowledged.
    fn unfinished_removals(&self) -> Result<Vec<String>>;
    /// Reject unsupported providers and unavailable bindings before fencing a chat.
    fn check_move_source(&self, _from:&CaptureBinding, _to:&CaptureBinding, _session_id:&str) -> Result<()> {
        anyhow::bail!("This memory provider cannot move a captured conversation")
    }
    /// Rebind a staged copied source under the closed conversation writer.
    /// The returned head is the predecessor for the next committed capture.
    fn move_source(
        &self,
        _from: &CaptureBinding,
        _to: &CaptureBinding,
        _session_id: &str,
        _head: [u8; 32],
        _move_id: &str,
    ) -> Result<MoveReceipt> {
        anyhow::bail!("This memory provider cannot move a captured conversation")
    }
    fn resume_move(
        &self,
        _binding: &CaptureBinding,
        _phy: Option<[u8; 16]>,
        _move_id: &str,
        _route: &ProviderRoute,
    ) -> Result<bool> {
        anyhow::bail!("This memory provider cannot resume transferred work")
    }
    fn rewind_source(
        &self,
        binding: &CaptureBinding,
        session_id: &str,
        event_id: &str,
        preceding_head: [u8; 32],
        last_surviving_message_uid: Option<&str>,
        config: &Config,
    ) -> Result<[u8; 32]>;
    fn search_user_archive(
        &self,
        sources: &dyn MemorySources,
        projects: &[Project],
        project_id: Option<&str>,
        include_related: bool,
        query: &str,
        config: &Config,
    ) -> Result<Vec<UserArchiveHit>>;
    fn search_user_archive_on_route(&self, sources: &dyn MemorySources, projects: &[Project],
        project_id: Option<&str>, include_related: bool, query: &str, route: &ProviderRoute)
        -> Result<Vec<UserArchiveHit>> {
        self.search_user_archive(sources, projects, project_id, include_related, query, &route.config)
    }
    fn query(
        self: Arc<Self>,
        sources: Arc<dyn MemorySources>,
        binding: CaptureBinding,
        turn: MemoryTurn,
    ) -> Arc<dyn MemoryQuery>;
}

#[derive(serde::Serialize)]
pub struct UserArchiveHit {
    pub rel: String,
    pub text: String,
}

pub struct MemoryTurn {
    pub session_id: String,
    pub admission_id: String,
    pub admitted_ns: i64,
    pub calendar_zone: String,
}

/// The host verifies current access and receipts against its own conversation log.
pub trait MemorySources: Send + Sync {
    fn check_session(&self, session_id: &str, binding: &CaptureBinding) -> Result<()>;
    fn check_ego_session(&self, session_id: &str, binding: Option<&CaptureBinding>) -> Result<()> {
        match binding {
            Some(binding) => self.check_session(session_id, binding),
            None => Ok(()),
        }
    }
    /// Local outbox barrier while a committed source change awaits Core.
    fn copied_source_change_pending(&self, session_id: &str) -> Result<bool>;
}

#[cfg(test)]
mod tests {
    use super::*;

    // A provider that implements the original capture contract only. Refusing a
    // move must not stage, process or remove anything on the provider's behalf.
    struct CaptureOnly;

    impl MemoryStore for CaptureOnly {
        fn binding_for_new_session(&self, _: &SessionSummary) -> Result<Option<CaptureBinding>> {
            unreachable!()
        }
        fn projects_changed(&self, _: &[Project]) -> bool {
            unreachable!()
        }
        fn stage(&self, _: &PendingMemoryCapture, _: &Turn, _: Option<[u8; 32]>) -> Result<CaptureReceipt> {
            unreachable!()
        }
        fn ensure_processing(&self, _: &CaptureBinding, _: &str, _: &CaptureReceipt, _: &Config) -> Result<bool> {
            unreachable!()
        }
        fn stop_processing(&self) {
            unreachable!()
        }
        fn release_legacy_archive_fence(&self, _: &CaptureBinding, _: &str, _: Option<(&CaptureReceipt, &str)>) -> Result<bool> {
            unreachable!()
        }
        fn terminal_source(&self, _: &str, _: &Config) -> Result<bool> {
            unreachable!()
        }
        fn unfinished_removals(&self) -> Result<Vec<String>> {
            unreachable!()
        }
        fn rewind_source(&self, _: &CaptureBinding, _: &str, _: &str, _: [u8; 32], _: Option<&str>, _: &Config) -> Result<[u8; 32]> {
            unreachable!()
        }
        fn search_user_archive(&self, _: &dyn MemorySources, _: &[Project], _: Option<&str>, _: bool, _: &str, _: &Config) -> Result<Vec<UserArchiveHit>> {
            unreachable!()
        }
        fn query(self: Arc<Self>, _: Arc<dyn MemorySources>, _: CaptureBinding, _: MemoryTurn) -> Arc<dyn MemoryQuery> {
            unreachable!()
        }
    }

    #[test]
    fn capture_only_providers_refuse_every_move_phase() {
        let from = CaptureBinding {
            profile_id: "profile".into(), principal_id: "owner".into(),
            project_id: None, rel_id: "first".into(), phy_id: "private".into(),
        };
        let to = CaptureBinding {
            project_id: Some("project".into()), rel_id: "second".into(), ..from.clone()
        };
        let route = ProviderRoute::new(Config {
            base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(),
            api_key: String::new(), ..Config::default()
        }, None);
        assert!(CaptureOnly.check_move_source(&from, &to, "chat").is_err());
        assert!(CaptureOnly.move_source(&from, &to, "chat", [7; 32], "move").is_err());
        assert!(CaptureOnly.resume_move(&to, None, "move", &route).is_err());
    }
}

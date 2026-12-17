//! Profile-scoped, in-app scheduled prompts, ported from upstream cron.
//! No daemon or system crontab is installed. Every run has an independent Session;
//! unattended tools are denied by the caller and foreground calls require approval.
//! External-platform delivery is not implemented.
mod runner;
mod schedule;
mod script;
mod store;
pub use runner::{assistant_output, could_be_quiet_reply, execute, is_quiet_reply, prepare_job, quiet_turn, replies};
pub use script::{Preflight, has_preflight, preflight, preflight_with_cancel};
pub use schedule::{Schedule, instant, stamp};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::PathBuf};
pub use store::{DraftConflict, DraftExpired, draft_key_expired, is_draft_key, ExternalFire, ExternalReceipt, ExternalTicket, Store, export};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Repeat {
    pub times: Option<u32>,
    #[serde(default)]
    pub completed: u32,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub schedule: Schedule,
    #[serde(default)]
    pub repeat: Repeat,
    #[serde(default = "yes")]
    pub enabled: bool,
    #[serde(default = "scheduled")]
    pub state: String,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub grace_minutes: Option<u32>,
    #[serde(default)]
    pub catch_up: Option<bool>,
    #[serde(default = "local")]
    pub deliver: String,
    #[serde(default)]
    pub workdir: Option<PathBuf>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub next_run_at: Option<String>,
    #[serde(default)]
    pub last_run_at: Option<String>,
    #[serde(default)]
    pub last_status: Option<String>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub paused_at: Option<String>,
    #[serde(default)]
    pub definition_revision: u64,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}
fn yes() -> bool {
    true
}
fn scheduled() -> String {
    "scheduled".into()
}
fn local() -> String {
    "local".into()
}
pub const INBOX_PREVIEW_CHARS: usize = 280;
pub const INBOX_LIST_LIMIT: usize = 50;
pub const INBOX_LIST_MAX: usize = 200;

impl Job {
    pub fn delivers_to_inbox(&self) -> bool {
        self.deliver.eq_ignore_ascii_case("inbox")
    }
    pub fn provider_pinned(&self) -> bool {
        self.provider.as_deref().is_some_and(|provider| !provider.is_empty())
            || self.extra.get("base_url").and_then(serde_json::Value::as_str).is_some_and(|base| !base.is_empty())
    }

    /// At most 180 bytes: chat titles built from it ("Run · …") must fit their 200-character limit,
    /// or every attempt to open the run's chat fails while the run stays live.
    pub fn title(&self) -> &str {
        let title = if self.name.trim().is_empty() { &self.prompt } else { &self.name };
        &title[..title.floor_char_boundary(180)]
    }
    /// A script-only job: it runs no model.
    pub fn no_agent(&self) -> bool { script::no_agent(self) }
    pub fn timezone(&self) -> &str {
        self.timezone.as_deref().unwrap_or("UTC")
    }
    pub fn draft(&self) -> Draft {
        let schedule = match &self.schedule {
            Schedule::Once { run_at, .. } => run_at.clone(),
            Schedule::Interval { minutes, .. } => format!("every {minutes}m"),
            Schedule::Cron { expr, .. } => expr.clone(),
        };
        Draft {
            name: self.name.clone(),
            prompt: self.prompt.clone(),
            schedule,
            timezone: self.timezone().into(),
            workdir: self.workdir.clone(),
            model: self.model.clone(),
            provider: self.provider.clone(),
            // A one-shot's single run is implied by its schedule, not a limit the user chose: made
            // recurring, it runs without one.
            repeat: self.repeat.times.filter(|_| !self.schedule.is_once()),
            deliver: self.deliver.clone(),
            catch_up: self.catch_up,
            grace_minutes: self.grace_minutes,
            // A job that has finished is off but not paused: editing it may give it a new time.
            // A pause made while a one-shot ran still holds once the run completes it.
            paused: self.paused_at.is_some() || (!self.enabled && self.state != "completed"),
            script: script::field(self, "script").unwrap_or_default().into(),
            no_agent: script::no_agent(self),
            monitor: script::field(self, "monitor_script").or(script::field(self, "monitor_url")).unwrap_or_default().into(),
            required_skills: match self.extra.get("required_skills") {
                Some(value) => serde_json::from_value(value.clone()).unwrap_or_default(),
                None => crate::skill_catalog::legacy_routine_skills(&self.prompt),
            },
        }
    }
}
#[derive(Debug, Clone)]
pub struct Draft {
    pub name: String,
    pub prompt: String,
    pub schedule: String,
    pub timezone: String,
    pub workdir: Option<PathBuf>,
    pub model: Option<String>,
    pub provider: Option<String>,
    pub repeat: Option<u32>,
    pub deliver: String,
    pub catch_up: Option<bool>,
    pub grace_minutes: Option<u32>,
    pub paused: bool,
    /// A file in the profile's `scripts` folder, run before the agent.
    pub script: String,
    /// The script is the whole job.
    pub no_agent: bool,
    /// A script or web address watched for changes.
    pub monitor: String,
    /// Catalog dependencies from the template, independent of prompt edits.
    pub required_skills: Vec<String>,
}
impl Default for Draft {
    fn default() -> Self {
        Self {
            name: String::new(),
            prompt: String::new(),
            schedule: "0 9 * * *".into(),
            timezone: "UTC".into(),
            workdir: None,
            model: None,
            provider: None,
            repeat: None,
            deliver: "local".into(),
            catch_up: None,
            grace_minutes: None,
            paused: false,
            script: String::new(),
            no_agent: false,
            monitor: String::new(),
            required_skills: Vec::new(),
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Claimed,
    Running,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    Skipped,
}
impl RunStatus {
    pub fn live(&self) -> bool {
        matches!(self, Self::Claimed | Self::Running)
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryStatus {
    Pending,
    Queued,
    Delivered,
    Held,
    MissingRoute,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxItem {
    pub id: String,
    pub run_id: String,
    pub job_id: String,
    pub job_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routine_session_id: Option<String>,
    pub delivered_at: String,
    pub preview: String,
    pub output: String,
    #[serde(default = "yes")]
    pub unread: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<String>,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxPage {
    pub items: Vec<InboxItem>,
    pub unread_count: usize,
    pub total_count: usize,
    pub offset: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RunDelivery {
    pub route: String,
    pub status: DeliveryStatus,
    pub intent_id: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub job_id: String,
    pub status: RunStatus,
    pub claimed_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub scheduled_instant: Option<String>,
    pub manual: bool,
    pub repeat_counted: bool,
    pub owner: String,
    pub definition_revision: u64,
    pub session_dir: PathBuf,
    pub output: String,
    pub error: Option<String>,
    #[serde(default)]
    pub cancel_requested: bool,
    /// Frozen definition and chat identity for a gateway-owned claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_job: Option<Box<Job>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_session: Option<String>,
    /// The routine conversation selected for publication of this run's result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_routine_session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_request_id: Option<String>,
    /// Per-fire `extra_prompt` admitted with this run (gateway claims
    /// only). It is baked into the frozen job prompt at claim time, kept
    /// here so an identity `cron.recover` presenting a different extra
    /// prompt is refused as an admission conflict, as upstream does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gateway_extra_prompt: Option<String>,
    /// The separately recoverable channel publication for a completed gateway run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<RunDelivery>,
}
impl Run {
    pub fn has_pending_delivery(&self) -> bool {
        self.delivery
            .as_ref()
            .is_some_and(|delivery| delivery.status == DeliveryStatus::Pending)
    }
}
#[derive(Debug, Clone)]
pub struct Claim {
    pub job: Job,
    pub run: Run,
}
#[derive(Debug, Clone)]
pub enum Outcome {
    Completed { output: String },
    Failed { error: String },
    Cancelled { reason: String },
}

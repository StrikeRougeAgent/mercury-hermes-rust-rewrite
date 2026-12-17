//! The effective turn policy belongs to the attached session. The explicit
//! profile settings page has its own owner and never follows this selection.
use super::*;

#[derive(Default)]
pub(super) struct State {
    observed: Option<Observed>,
    pending: Option<Arc<Request>>,
}

struct Observed {
    profile: Option<String>,
    replay: Option<String>,
    value: Option<&'static str>,
    editable: bool,
}

impl Observed {
    fn read(info: &Value) -> Self {
        let field = |key: &str| {
            info[key]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        Self {
            profile: field("profile_id"),
            replay: field("replay_epoch"),
            value: info["approval_mode"].as_str().and_then(known),
            editable: info["approval_mode_editable"] == true,
        }
    }
    fn same_owner(&self, other: &Self) -> bool {
        self.profile == other.profile && self.replay == other.replay
    }
}

fn known(raw: &str) -> Option<&'static str> {
    statusbar::APPROVAL_MODES
        .iter()
        .find(|m| m.0 == raw)
        .map(|m| m.0)
}

struct Request {
    connection: Arc<remote::Connection>,
    epoch: u64,
    sid: String,
    change: Option<&'static str>,
    notify: bool,
    cancel: CancellationToken,
}

#[derive(Clone)]
pub(crate) struct Reply(Arc<Request>, Option<Value>);

impl State {
    fn cancel(&mut self) {
        if let Some(request) = self.pending.take() {
            request.cancel.cancel();
        }
    }

    pub(super) fn snapshot(&mut self, sid: Option<&str>, snapshot: &Value) {
        let info = &snapshot["info"];
        let stored = snapshot["stored_session_id"]
            .as_str()
            .or_else(|| info["stored_session_id"].as_str())
            .or_else(|| snapshot["session_id"].as_str());
        let next = Observed::read(info);
        if sid.is_none()
            || stored != sid
            || info["stored_session_id"]
                .as_str()
                .is_some_and(|id| Some(id) != sid)
        {
            *self = Self::default();
            return;
        }
        // Only a still-authorized write needs an acknowledgement and reread.
        // Archiving a chat can revoke edits without changing its identity.
        if !next.editable
            || next.value.is_none()
            || !self
                .pending
                .as_ref()
                .is_some_and(|r| r.change.is_some() && Some(r.sid.as_str()) == sid)
            || !self
                .observed
                .as_ref()
                .is_some_and(|old| old.same_owner(&next))
        {
            self.cancel();
        }
        self.observed = Some(next);
    }
}

impl Drop for State {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl Mercury {
    fn local_approval_draft(&self) -> bool {
        self.connections.config.mode == connections::Mode::Local
            && !self.chat.is_remote()
            && self.chat.sid.is_none()
            && !self.chat.creating
            && self.current.is_none()
            && self.library.is_some()
    }

    pub(crate) fn approval_mode(&self) -> &'static str {
        if self.local_approval_draft() {
            return known(&self.profile_settings.saved.approval_mode).unwrap_or("unknown");
        }
        if !self.chat.ready || !self.chat.connected() {
            return "unknown";
        }
        self.chat
            .approval
            .observed
            .as_ref()
            .and_then(|m| m.value)
            .unwrap_or("unknown")
    }

    pub(crate) fn approval_label(&self) -> &'static str {
        let mode = self.approval_mode();
        statusbar::APPROVAL_MODES
            .iter()
            .find(|m| m.0 == mode)
            .map_or(tr("Unknown"), |m| tr(m.1))
    }

    pub(crate) fn approval_highlighted(&self) -> bool {
        self.approval_mode() == "off" || self.statusbar.menu == Some(statusbar::Menu::Approval)
    }

    pub(crate) fn approval_unavailable(&self) -> Option<&'static str> {
        if self.chat.approval.pending.is_some() {
            return Some(tr("Waiting for the selected gateway."));
        }
        if self.approval_mode() == "unknown" {
            return Some(tr("Approval mode unavailable. Reconnect or reopen this chat."));
        }
        if self.running || self.chat.submitting || self.stopping {
            return Some(
                tr("This turn keeps its current policy. Wait until the turn ends to change it."),
            );
        }
        if self.local_approval_draft() {
            return None;
        }
        if !self
            .chat
            .approval
            .observed
            .as_ref()
            .is_some_and(|m| m.editable && m.profile.is_some() && m.replay.is_some())
            || self
                .chat
                .connection
                .as_ref()
                .is_none_or(|conn| conn.is_stock())
        {
            return Some(
                tr("This chat reports its policy but does not allow edits from this connection."),
            );
        }
        None
    }

    pub(crate) fn change_approval(&mut self, mode: &'static str) -> Task<Message> {
        if let Some(reason) = self.approval_unavailable() {
            self.error(reason);
            return Task::none();
        }
        if known(mode).is_none() {
            self.error(tr("Unknown approval mode."));
            return Task::none();
        }
        if self.local_approval_draft() {
            return profile_settings::update(self, profile_settings::Action::Approval(mode));
        }
        self.ask_approval_owner(Some(mode), true)
    }

    pub(crate) fn refresh_approval(&mut self, notify: bool) -> Task<Message> {
        if notify {
            self.note(crate::tr_format!("Approval mode: {}", "审批模式：{}", "核准模式：{}", self.approval_mode()));
        }
        if self.chat.approval.observed.is_none() {
            return Task::none();
        }
        self.ask_approval_owner(None, notify)
    }

    fn ask_approval_owner(&mut self, change: Option<&'static str>, notify: bool) -> Task<Message> {
        let (Some(connection), Some(sid)) = (self.chat.connection(), self.chat.sid.clone()) else {
            return Task::none();
        };
        if !self.chat.ready
            || !connection.is_open()
            || connection.is_stock()
            || self.chat.approval.pending.is_some()
        {
            return Task::none();
        }
        let request = Arc::new(Request {
            connection,
            epoch: self.run_id,
            sid,
            change,
            notify,
            cancel: CancellationToken::new(),
        });
        self.chat.approval.pending = Some(request.clone());
        Task::perform(
            async move {
                let response = request
                    .connection
                    .approval_request(&request.sid, change, &request.cancel)
                    .await;
                Reply(request, response)
            },
            Message::ApprovalResult,
        )
    }

    pub(crate) fn finish_approval(&mut self, reply: Reply) -> Task<Message> {
        let Reply(request, result) = reply;
        if !self
            .chat
            .approval
            .pending
            .as_ref()
            .is_some_and(|pending| Arc::ptr_eq(pending, &request))
        {
            return Task::none();
        }
        self.chat.approval.pending = None;
        if request.epoch != self.run_id
            || !self.chat.ready
            || self.chat.sid.as_deref() != Some(&request.sid)
            || !request.connection.is_open()
            || !self
                .chat
                .connection
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &request.connection))
        {
            return Task::none();
        }
        if let Some(mode) = request.change {
            let confirmed = result
                .is_some_and(|value| value["key"] == "approval_mode" && value["value"] == mode);
            if !confirmed {
                self.error(
                    tr("The gateway did not confirm the approval change. Checking the current mode."),
                );
            } else if !self.chat.is_remote() {
                self.profile_settings.saved.approval_mode = mode.to_owned();
            }
            // A turn may have started since the edit. Read the effective
            // policy again before displaying the new value.
            return self.ask_approval_owner(None, confirmed);
        }
        let Some(current) = self.chat.approval.observed.as_mut() else {
            return Task::none();
        };
        let next = result
            .filter(|v| v["stored_session_id"] == request.sid)
            .map(|v| Observed::read(&v))
            .filter(|v| current.same_owner(v));
        if let Some(next) = next {
            *current = next;
        } else {
            current.value = None;
            current.editable = false;
        }
        if request.notify {
            self.note(crate::tr_format!("Approval mode: {}", "审批模式：{}", "核准模式：{}", self.approval_mode()));
        }
        Task::none()
    }
}

/// The selected chat's standing goal: a session control read from the owner, beside approval
/// mode. It is an inline module because a new desktop source file counts as another dependent of
/// the root hub in the architecture scan.
pub(crate) mod goal {
    //! The selected chat's standing goal, read from the gateway's session control snapshot.
    //!
    //! A goal is dismissed from here only while a current snapshot says nothing is working on it, and
    //! the gateway rechecks the revision that snapshot carried: a delayed read or a chat switch never
    //! clears a replacement goal, and no model turn is submitted.
    use crate::i18n::tr_format;
    use crate::remote;
    use mercury_engine::CancellationToken;
    use serde_json::Value;
    use std::sync::Arc;

    /// A goal untouched this long while the session sits idle has died off: nothing will move it.
    pub(crate) const STALE_AFTER_MS: u64 = 6 * 60 * 60 * 1000;
    /// A read older than this is no evidence for a one-click destructive action.
    pub(crate) const FRESH_FOR_MS: u64 = 60_000;
    /// A transient read failure is retried this many times before the row stays stale.
    const MAX_RETRIES: u8 = 3;
    const HOUR_MS: u64 = 60 * 60 * 1000;

    pub(crate) fn now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Status {
        Active,
        Paused,
        Done,
    }

    impl Status {
        fn parse(raw: &str) -> Option<Self> {
            match raw {
                "active" => Some(Self::Active),
                "paused" => Some(Self::Paused),
                "done" => Some(Self::Done),
                _ => None,
            }
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub(crate) struct Goal {
        pub title: String,
        pub status: Status,
        pub turns_used: u64,
        pub max_turns: u64,
        /// The judge parked the goal on a background operation: it is waiting, not idle.
        pub parked: bool,
    }

    /// One `session.control` snapshot: what this chat's goal and loop were when it was read.
    #[derive(Clone, Debug, PartialEq)]
    pub(crate) struct Snapshot {
        /// The gateway's identity for exactly this state; a dismissal sends it back.
        pub revision: String,
        /// Unix seconds of the last change to the goal or its loop.
        pub updated_at: f64,
        /// The loop is waiting on a reply, so a turn is in flight.
        pub awaiting: bool,
        pub goal: Option<Goal>,
    }

    pub(crate) fn parse(control: &Value) -> Option<Snapshot> {
        let object = control.as_object()?;
        let goal = match object.get("goal") {
            None | Some(Value::Null) => None,
            Some(value) => Some(parse_goal(value)?),
        };
        Some(Snapshot {
            revision: object.get("revision")?.as_str()?.to_owned(),
            updated_at: object.get("updated_at")?.as_f64()?,
            awaiting: object
                .get("loop")
                .and_then(|loop_| loop_.get("awaiting_response"))
                .and_then(Value::as_bool)
                .unwrap_or(false),
            goal,
        })
    }

    fn parse_goal(value: &Value) -> Option<Goal> {
        let object = value.as_object()?;
        Some(Goal {
            title: object.get("title")?.as_str()?.to_owned(),
            status: Status::parse(object.get("status")?.as_str()?)?,
            turns_used: object.get("turns_used")?.as_u64()?,
            max_turns: object.get("max_turns")?.as_u64()?,
            parked: object
                .get("parked")
                .is_some_and(|parked| !parked.is_null()),
        })
    }

    fn millis(seconds: f64) -> u64 {
        (seconds.max(0.0) * 1000.0) as u64
    }

    /// How long the goal has gone without a turn, or `None` while something can still move it: a turn
    /// is running, the loop awaits a reply, or a wait barrier (timer, process, session) owns the next
    /// step.
    pub(crate) fn idle_ms(snapshot: &Snapshot, busy: bool, now_ms: u64) -> Option<u64> {
        if busy || snapshot.awaiting || snapshot.goal.as_ref().is_some_and(|goal| goal.parked) {
            return None;
        }
        let last = millis(snapshot.updated_at);
        (last > 0).then(|| now_ms.saturating_sub(last))
    }

    /// Done goals, and goals idle past `STALE_AFTER_MS`, get a one-click dismiss: there is no running
    /// work left to lose.
    pub(crate) fn dismissable(snapshot: &Snapshot, busy: bool, now_ms: u64) -> bool {
        match snapshot.goal.as_ref() {
            None => false,
            Some(goal) if goal.status == Status::Done => true,
            Some(_) => idle_ms(snapshot, busy, now_ms).is_some_and(|idle| idle >= STALE_AFTER_MS),
        }
    }

    pub(crate) fn idle_label(idle: u64) -> String {
        let hours = idle / HOUR_MS;
        if hours >= 24 {
            tr_format!("idle {}d", "空闲 {}天", "閒置 {}天", hours / 24)
        } else {
            tr_format!("idle {}h", "空闲 {}小时", "閒置 {}小時", hours)
        }
    }

    /// The goal row's text: its state, progress and - for a stale goal - how long it has been idle.
    pub(crate) fn summary(snapshot: &Snapshot, busy: bool, now_ms: u64) -> Option<String> {
        let goal = snapshot.goal.as_ref()?;
        let state = match goal.status {
            Status::Active => tr_format!("Goal active", "目标进行中", "目標進行中"),
            Status::Paused => tr_format!("Goal paused", "目标已暂停", "目標已暫停"),
            Status::Done => tr_format!("Goal done", "目标已完成", "目標已完成"),
        };
        let mut text = if goal.max_turns > 0 {
            format!("{state} · {}/{}", goal.turns_used, goal.max_turns)
        } else {
            state
        };
        if goal.status != Status::Done
            && let Some(idle) = idle_ms(snapshot, busy, now_ms)
            && idle >= STALE_AFTER_MS
        {
            text.push_str(&format!(" · {}", idle_label(idle)));
        }
        Some(text)
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Op {
        Read,
        Clear,
    }

    /// One in-flight request. Its epoch and session are the identity a reply is checked against: a
    /// reply for another chat, connection or window generation is dropped.
    pub(crate) struct Request {
        pub(crate) connection: Arc<remote::Connection>,
        pub(crate) epoch: u64,
        pub(crate) sid: String,
        /// The control revision a dismissal was offered on.
        pub(crate) revision: String,
        pub(crate) cancel: CancellationToken,
    }

    #[derive(Clone)]
    pub(crate) struct Reply {
        pub(crate) request: Arc<Request>,
        pub(crate) op: Op,
        pub(crate) result: Result<Value, String>,
    }

    #[derive(Clone)]
    pub(crate) enum Action {
        /// Re-read the goal while the shown snapshot has aged out.
        Tick,
        /// Dismiss the selected idle goal.
        Dismiss,
        Finished(Reply),
    }

    struct Read {
        snapshot: Snapshot,
        sid: String,
        epoch: u64,
        at_ms: u64,
    }

    /// The goal state of the chat this window has selected.
    #[derive(Default)]
    pub(crate) struct State {
        read: Option<Read>,
        pub(crate) reading: Option<Arc<Request>>,
        pub(crate) error: Option<String>,
        pub(crate) pending: Option<Arc<Request>>,
        /// The session the latest read was started for, and its window generation.
        pub(crate) target: Option<(String, u64)>,
        /// Failed reads are retried on the age tick, this many at most.
        retries: u8,
    }

    impl State {
        pub(crate) fn reset(&mut self) {
            self.cancel();
            *self = Self::default();
        }

        fn cancel(&mut self) {
            for request in [self.reading.take(), self.pending.take()].into_iter().flatten() {
                request.cancel.cancel();
            }
        }

        /// The shown snapshot, only while it belongs to this chat and connection generation.
        pub(crate) fn current(&self, sid: Option<&str>, epoch: u64) -> Option<&Snapshot> {
            let read = self.read.as_ref()?;
            (read.epoch == epoch && Some(read.sid.as_str()) == sid).then_some(&read.snapshot)
        }

        /// Fresh evidence for a one-click action: a current, recent read, with no read in flight, no
        /// failed read and no dismissal already pending.
        pub(crate) fn fresh(&self, sid: Option<&str>, epoch: u64, now_ms: u64) -> Option<&Snapshot> {
            if self.reading.is_some() || self.error.is_some() || self.pending.is_some() {
                return None;
            }
            let read = self.read.as_ref()?;
            if read.epoch != epoch || Some(read.sid.as_str()) != sid {
                return None;
            }
            (now_ms.saturating_sub(read.at_ms) <= FRESH_FOR_MS).then_some(&read.snapshot)
        }

        /// Whether the shown goal may be dismissed right now.
        pub(crate) fn can_dismiss(
            &self,
            sid: Option<&str>,
            epoch: u64,
            now_ms: u64,
            busy: bool,
        ) -> bool {
            self.fresh(sid, epoch, now_ms)
                .is_some_and(|snapshot| dismissable(snapshot, busy, now_ms))
        }

        fn has_goal(&self) -> bool {
            self.read
                .as_ref()
                .is_some_and(|read| read.snapshot.goal.is_some())
        }

        /// Whether the age timer should run for this chat: a shown goal can go stale, and a failed
        /// read is retried while attempts remain. Another session's state, a dismissal in flight or
        /// a read already running holds nothing.
        pub(crate) fn wants_read(&self, sid: Option<&str>, epoch: u64) -> bool {
            let Some((target, target_epoch)) = self.target.as_ref() else {
                return false;
            };
            if Some(target.as_str()) != sid
                || *target_epoch != epoch
                || self.pending.is_some()
                || self.reading.is_some()
            {
                return false;
            }
            match &self.error {
                Some(_) => self.retries < MAX_RETRIES,
                None => self.has_goal(),
            }
        }

        /// Whether a tick should read again: the evidence aged out, or a retry is due.
        pub(crate) fn should_read(&self, sid: Option<&str>, epoch: u64, now_ms: u64) -> bool {
            self.wants_read(sid, epoch) && self.fresh(sid, epoch, now_ms).is_none()
        }

        /// Whether a control read may go out now: an attached session on an open native socket,
        /// with none already in flight.
        pub(crate) fn may_read(&self, ready: bool, open: bool, stock: bool) -> bool {
            ready && open && !stock && self.reading.is_none()
        }

        /// The revision a dismissal would send, when one is allowed: the session is attached and a
        /// fresh snapshot of this chat says the goal is idle.
        pub(crate) fn dismissal(
            &self,
            sid: &str,
            epoch: u64,
            now_ms: u64,
            busy: bool,
            ready: bool,
        ) -> Option<String> {
            if !ready || !self.can_dismiss(Some(sid), epoch, now_ms, busy) {
                return None;
            }
            self.fresh(Some(sid), epoch, now_ms)
                .map(|snapshot| snapshot.revision.clone())
        }

        pub(crate) fn learn(&mut self, value: &Value, sid: &str, epoch: u64, now_ms: u64) {
            match parse(&value["control"]) {
                Some(snapshot) => {
                    self.read = Some(Read { snapshot, sid: sid.to_owned(), epoch, at_ms: now_ms });
                    self.error = None;
                    self.retries = 0;
                }
                None => self.failed(tr_format!("The gateway returned an unreadable goal snapshot.", "网关返回了无法解析的目标状态。", "閘道傳回了無法解析的目標狀態。")),
            }
        }

        pub(crate) fn failed(&mut self, error: String) {
            // A failed read is never evidence: the dismiss affordance goes with it.
            // The last snapshot stays only so the row does not vanish; `fresh` still refuses it.
            self.error = Some(error);
            self.retries = self.retries.saturating_add(1);
        }
    }

    impl Drop for State {
        fn drop(&mut self) {
            self.cancel();
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;
        use crate::interaction_tests::{element_texts, in_isolated_profile};

        const HOUR: u64 = 3_600_000;

        fn goal(status: Status, parked: bool) -> Goal {
            Goal { title: "Ship the fixture".into(), status, turns_used: 3, max_turns: 20, parked }
        }

        fn snapshot(status: Status, parked: bool, updated_at: f64, awaiting: bool) -> Snapshot {
            Snapshot { revision: "rev-1".into(), updated_at, awaiting, goal: Some(goal(status, parked)) }
        }

        fn control(status: &str, updated_at: f64, revision: &str) -> Value {
            json!({"control": {
                "goal": {"title":"Ship it", "status":status, "turns_used":2, "max_turns":20, "parked":null},
                "loop": null, "heartbeat": null, "revision": revision, "updated_at": updated_at,
            }})
        }

        #[test]
        fn a_control_snapshot_parses_only_its_published_shape() {
            let full = json!({
                "goal": {"title":"Ship it","status":"paused","turns_used":2,"max_turns":20,"parked":{"reason":"waiting"}},
                "loop": {"awaiting_response": true}, "heartbeat": null, "revision": "abc", "updated_at": 12.5,
            });
            assert_eq!(
                parse(&full),
                Some(Snapshot {
                    revision: "abc".into(),
                    updated_at: 12.5,
                    awaiting: true,
                    goal: Some(Goal { title: "Ship it".into(), status: Status::Paused, turns_used: 2, max_turns: 20, parked: true }),
                })
            );
            // No goal: a plain loop or an empty control still parses, with nothing to dismiss.
            for control in [
                json!({"goal": null, "loop": null, "revision": "", "updated_at": 0.0}),
                json!({"revision": "abc", "updated_at": 1.0}),
            ] {
                let parsed = parse(&control).expect("an absent goal is not a parse error");
                assert!(parsed.goal.is_none());
                assert!(!parsed.awaiting, "an absent loop awaits nothing: {control}");
            }
            let unparked = json!({"goal":{"title":"x","status":"active","turns_used":0,"max_turns":0,"parked":null},"revision":"r","updated_at":1.0});
            assert!(!parse(&unparked).unwrap().goal.unwrap().parked);
            for (raw, status) in [("active", Status::Active), ("paused", Status::Paused), ("done", Status::Done)] {
                let row = json!({"goal":{"title":"x","status":raw,"turns_used":0,"max_turns":0},"revision":"r","updated_at":1.0});
                assert_eq!(parse(&row).unwrap().goal.unwrap().status, status, "{raw}");
            }
            // A shape the parser cannot trust reads as nothing at all.
            for broken in [
                json!(null),
                json!([]),
                json!({"updated_at": 1.0}),
                json!({"revision": "r"}),
                json!({"revision":"r","updated_at":1.0,"goal":{"title":"x","status":"weird","turns_used":0,"max_turns":0}}),
                json!({"revision":"r","updated_at":1.0,"goal":{"title":"x","status":"active","turns_used":-1,"max_turns":0}}),
                json!({"revision":"r","updated_at":1.0,"goal":{"title":7,"status":"active","turns_used":0,"max_turns":0}}),
            ] {
                assert_eq!(parse(&broken), None, "{broken}");
            }
        }

        #[test]
        fn idle_time_needs_nothing_working_on_the_goal() {
            let now = 10 * HOUR;
            let idle = |busy, awaiting, parked, seconds: f64| {
                idle_ms(&snapshot(Status::Active, parked, seconds, awaiting), busy, now)
            };
            assert_eq!(idle(false, false, false, 4.0 * 3600.0), Some(6 * HOUR));
            // A running turn, an awaited reply or a parked barrier can still move it.
            assert_eq!(idle(true, false, false, 4.0 * 3600.0), None);
            assert_eq!(idle(false, true, false, 4.0 * 3600.0), None);
            assert_eq!(idle(false, false, true, 4.0 * 3600.0), None);
            // A goal that never changed has no idle clock; a clock ahead of now reads as zero.
            assert_eq!(idle(false, false, false, 0.0), None);
            assert_eq!(idle(false, false, false, 11.0 * 3600.0), Some(0));
            // Fractional seconds are milliseconds: 9.9995 s is 9_999 ms, so 1 ms of idle at 10 s.
            assert_eq!(idle_ms(&snapshot(Status::Active, false, 9.9995, false), false, 10_000), Some(1));
        }

        #[test]
        fn a_goal_is_dismissable_when_done_or_idle_past_the_line() {
            let now = 100 * HOUR;
            let at = |status, updated: f64| snapshot(status, false, updated, false);
            // No goal is nothing to dismiss.
            assert!(!dismissable(&Snapshot { goal: None, ..at(Status::Active, 0.0) }, false, now));
            // Done goals go at once, even mid-turn.
            assert!(dismissable(&at(Status::Done, 99.0 * 3600.0), true, now));
            // An active or paused goal needs the full stale window, judged at the boundary.
            assert!(dismissable(&at(Status::Paused, 94.0 * 3600.0), false, now), "exactly six hours is stale");
            assert!(!dismissable(&at(Status::Paused, 94.0 * 3600.0 + 1.0), false, now), "one second less is not");
            // Parked, awaiting or running goals are not idle, whatever their clock says.
            assert!(!dismissable(&snapshot(Status::Active, true, 1.0, false), false, now));
            assert!(!dismissable(&snapshot(Status::Active, false, 1.0, true), false, now));
            assert!(!dismissable(&snapshot(Status::Active, false, 1.0, false), true, now));
        }

        #[test]
        fn the_goal_summary_names_its_state_progress_and_idle_time() {
            let now = 100 * HOUR;
            let row = |status, updated: f64, busy| {
                summary(&snapshot(status, false, updated, false), busy, now)
            };
            assert_eq!(row(Status::Active, 99.0 * 3600.0, false).unwrap(), "Goal active · 3/20");
            assert_eq!(row(Status::Paused, 93.0 * 3600.0, false).unwrap(), "Goal paused · 3/20 · idle 7h");
            assert_eq!(row(Status::Done, 1.0, false).unwrap(), "Goal done · 3/20", "a done goal needs no idle suffix");
            // A goal with no turn budget shows only its state, and no goal shows nothing.
            let mut unlimited = snapshot(Status::Active, false, 0.0, false);
            unlimited.goal.as_mut().unwrap().max_turns = 0;
            assert_eq!(summary(&unlimited, false, now).unwrap(), "Goal active");
            assert_eq!(summary(&Snapshot { goal: None, ..unlimited }, false, now), None);
            // A fresh goal shows no idle suffix, and neither does one something is working on.
            assert_eq!(row(Status::Active, 99.5 * 3600.0, false).unwrap(), "Goal active · 3/20");
            assert_eq!(row(Status::Active, 93.0 * 3600.0, true).unwrap(), "Goal active · 3/20");
        }

        #[tokio::test]
        async fn only_the_control_update_event_reaches_the_goal() {
            if !in_isolated_profile() {
                return;
            }
            let (mut app, _) = crate::chat_view::goal_test_app();
            app.chat.sid = Some("chat-a".into());
            app.chat.ready = true;
            let epoch = app.run_id;
            app.chat.goal.learn(&control("paused", 1.0, "rev-1"), "chat-a", epoch, 0);
            // Any other event kind is left to the transcript dispatch.
            app.accept_other_event(&json!({"type":"message.delta","payload":control("active", 2.0, "rev-2")}));
            assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-1");
            // The owner's control update replaces the shown snapshot.
            app.accept_other_event(&json!({"type":"session.control.update","payload":control("active", 2.0, "rev-2")}));
            assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-2");
        }

        #[test]
        fn a_read_needs_an_attached_session_on_an_open_native_socket() {
            let state = State::default();
            assert!(state.may_read(true, true, false));
            for (ready, open, stock) in [(false, true, false), (true, false, false), (true, true, true)] {
                assert!(!state.may_read(ready, open, stock), "ready={ready} open={open} stock={stock}");
            }
        }

        #[test]
        fn a_dismissal_is_offered_only_for_a_fresh_idle_goal_of_an_attached_session() {
            let now = 10 * HOUR;
            let mut state = State::default();
            assert_eq!(state.dismissal("chat-a", 1, now, false, true), None, "nothing read yet");
            state.learn(&control("paused", 1.0, "rev-1"), "chat-a", 1, now);
            assert_eq!(state.dismissal("chat-a", 1, now, false, true).as_deref(), Some("rev-1"));
            assert_eq!(state.dismissal("chat-a", 1, now, false, false), None, "no attached session");
            assert_eq!(state.dismissal("chat-a", 1, now, true, true), None, "a turn is running");
            assert_eq!(state.dismissal("chat-b", 1, now, false, true), None, "another chat");
            assert_eq!(state.dismissal("chat-a", 1, now + FRESH_FOR_MS + 1, false, true), None, "stale evidence");
        }

        #[test]
        fn retries_are_bounded_and_belong_to_one_chat() {
            let mut state = State::default();
            state.target = Some(("chat-a".into(), 1));
            for attempt in 1..=3 {
                state.failed(format!("attempt {attempt}"));
                assert_eq!(state.wants_read(Some("chat-a"), 1), attempt < 3, "attempt {attempt}");
                assert_eq!(state.should_read(Some("chat-a"), 1, 0), attempt < 3, "a retry is due while attempts remain");
            }
            // Another session, or another window generation, never keeps this timer.
            assert!(!state.wants_read(Some("chat-b"), 1));
            assert!(!state.wants_read(Some("chat-a"), 2));
            assert!(!state.wants_read(None, 1));
            // A successful read settles the failure and resets the budget.
            state.learn(&control("paused", 1.0, "rev"), "chat-a", 1, 0);
            assert!(state.error.is_none());
            assert!(state.wants_read(Some("chat-a"), 1));
            state.failed("again".into());
            assert!(state.wants_read(Some("chat-a"), 1), "the budget restarted");
            // A plain loop has no goal to age out.
            let plain = json!({"control":{"goal":null,"loop":null,"revision":"","updated_at":0.0}});
            state.learn(&plain, "chat-a", 1, 0);
            assert!(!state.wants_read(Some("chat-a"), 1), "no goal, no timer");
        }

        #[tokio::test]
        async fn a_failed_read_is_retried_without_reopening_the_chat() {
            if !in_isolated_profile() {
                return;
            }
            let (mut app, connection) = crate::chat_view::goal_test_app();
            app.chat.connection = Some(connection.clone());
            app.chat.sid = Some("chat-a".into());
            app.chat.ready = true;
            let epoch = app.run_id;
            let now = 10 * HOUR;
            let request = |sid: &str| Arc::new(Request {
                connection: connection.clone(),
                epoch,
                sid: sid.into(),
                revision: String::new(),
                cancel: CancellationToken::new(),
            });

            // An initial read that fails keeps a bounded retry alive instead of dropping the timer.
            let read = request("chat-a");
            app.chat.goal.target = Some(("chat-a".into(), epoch));
            app.chat.goal.reading = Some(read.clone());
            let _ = app.finish_goal(Reply { request: read, op: Op::Read, result: Err("transient".into()) });
            assert_eq!(app.chat.goal.error.as_deref(), Some("transient"));
            assert!(app.chat.goal.wants_read(Some("chat-a"), epoch), "a failed read keeps the age timer");
            assert!(app.chat.goal.should_read(Some("chat-a"), epoch, now), "the next tick retries");
            assert!(!app.chat.goal.can_dismiss(Some("chat-a"), epoch, now, false), "a failed read is never evidence");

            // The retry answers, and the chat was not reopened.
            let retry = request("chat-a");
            app.chat.goal.reading = Some(retry.clone());
            let _ = app.finish_goal(Reply { request: retry, op: Op::Read, result: Ok(control("paused", 1.0, "rev-1")) });
            assert!(app.chat.goal.error.is_none());
            assert!(app.chat.goal.can_dismiss(Some("chat-a"), epoch, now, false));

            // A read in flight holds the timer, and switching chats drops the old one.
            let stale = request("chat-a");
            app.chat.goal.reading = Some(stale.clone());
            assert!(!app.chat.goal.wants_read(Some("chat-a"), epoch));
            app.chat.sid = Some("chat-b".into());
            assert!(!app.chat.goal.wants_read(Some("chat-b"), epoch));
            let _ = app.finish_goal(Reply { request: stale, op: Op::Read, result: Ok(control("paused", 1.0, "rev-2")) });
            assert!(!app.chat.goal.can_dismiss(Some("chat-b"), epoch, now, false), "the old chat's reply cannot enable the new one");

            // Every hold at once is still a hold: a chain of conditions, not any one of them.
            let held = request("chat-a");
            app.chat.goal.pending = Some(held.clone());
            app.chat.goal.reading = Some(held.clone());
            assert!(!app.chat.goal.wants_read(Some("chat-b"), epoch + 1));
            // One hold at a time: each condition alone keeps the timer from reading.
            app.chat.goal.pending = Some(held.clone());
            app.chat.goal.reading = None;
            assert!(!app.chat.goal.wants_read(Some("chat-a"), epoch), "a dismissal in flight holds the timer");
            app.chat.goal.pending = None;
            assert!(!app.chat.goal.wants_read(Some("chat-a"), epoch + 1), "another generation holds nothing");
            assert!(app.chat.goal.wants_read(Some("chat-a"), epoch));
            app.chat.goal.reading = Some(held.clone());
            assert!(!app.chat.goal.wants_read(Some("chat-a"), epoch), "a read in flight holds the timer");
            assert!(!app.chat.goal.may_read(true, true, false), "a read in flight holds the next one");
            app.chat.goal.pending = None;
            app.chat.goal.reading = None;
            assert!(app.chat.goal.may_read(true, true, false));

            // A closed socket sends nothing: the read guard is a refusal, not a pass.
            app.chat.goal.reading = None;
            let _ = app.refresh_goal();
            assert!(app.chat.goal.reading.is_none(), "a closed socket sends no read");

            // Resetting and dropping the state cancel the work they own.
            let token = CancellationToken::new();
            app.chat.goal.pending = Some(Arc::new(Request {
                connection: connection.clone(),
                epoch,
                sid: "chat-a".into(),
                revision: String::new(),
                cancel: token.clone(),
            }));
            app.chat.goal.reset();
            assert!(token.is_cancelled(), "a reset cancels its request");
            let token = CancellationToken::new();
            app.chat.goal.pending = Some(Arc::new(Request {
                connection,
                epoch,
                sid: "chat-a".into(),
                revision: String::new(),
                cancel: token.clone(),
            }));
            drop(std::mem::take(&mut app.chat.goal));
            assert!(token.is_cancelled(), "dropping the state cancels its request");
        }

        #[tokio::test]
        async fn a_subagent_progress_event_still_reaches_the_transcript_dispatch() {
            if !in_isolated_profile() {
                return;
            }
            let (mut app, _) = crate::chat_view::goal_test_app();
            let epoch = app.run_id;
            let _ = app.update_inner(crate::Message::Gateway(epoch, remote::Update::Event(json!({
                "type": "subagent.progress",
                "payload": {"id":"child","delegation_id":"delegate","goal":"Subtask","status":"running","task_index":0,"task_count":1}
            }))));
            assert_eq!(app.subagents.len(), 1, "the dispatch arm next to the goal's event still runs");
        }

        #[test]
        fn the_idle_label_counts_days_past_a_day() {
            for (idle, label) in [
                (0, "idle 0h"),
                (HOUR - 1, "idle 0h"),
                (HOUR, "idle 1h"),
                (23 * HOUR, "idle 23h"),
                (24 * HOUR, "idle 1d"),
                (49 * HOUR, "idle 2d"),
            ] {
                assert_eq!(idle_label(idle), label, "{idle}");
            }
        }

        #[tokio::test]
        async fn only_a_fresh_snapshot_of_this_session_offers_a_dismissal() {
            if !in_isolated_profile() {
                return;
            }
            let (mut app, connection) = crate::chat_view::goal_test_app();
            app.chat.connection = Some(connection.clone());
            app.chat.sid = Some("chat-a".into());
            app.chat.ready = true;
            let epoch = app.run_id;
            let request = Arc::new(Request {
                connection,
                epoch,
                sid: "chat-a".into(),
                revision: "rev-1".into(),
                cancel: CancellationToken::new(),
            });
            let now = 10 * HOUR;
            app.chat.goal.learn(&control("active", 0.0, "rev-1"), "chat-a", epoch, now);
            assert!(app.chat.goal.current(Some("chat-a"), epoch).is_some());
            // A snapshot of another chat, another generation or no chat is not shown.
            assert!(app.chat.goal.current(Some("chat-b"), epoch).is_none());
            assert!(app.chat.goal.current(None, epoch).is_none());
            assert!(app.chat.goal.current(Some("chat-a"), epoch + 1).is_none());
            assert!(!app.chat.goal.can_dismiss(Some("chat-a"), epoch, now, false), "a goal that never ran is not idle");

            app.chat.goal.learn(&control("paused", 1.0, "rev-1"), "chat-a", epoch, now);
            assert!(app.chat.goal.can_dismiss(Some("chat-a"), epoch, now, false));
            // Exactly at the freshness boundary is still fresh; one millisecond later it is not.
            assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now + FRESH_FOR_MS).is_some());
            assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now + FRESH_FOR_MS + 1).is_none());
            // A snapshot of another chat, another window generation or no chat at all is not this one.
            assert!(app.chat.goal.fresh(Some("chat-b"), epoch, now).is_none());
            assert!(app.chat.goal.fresh(None, epoch, now).is_none());
            assert!(app.chat.goal.fresh(Some("chat-a"), epoch + 1, now).is_none());
            // A read in flight, a failed read and a pending dismissal each withhold the action.
            app.chat.goal.reading = Some(request.clone());
            assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now).is_none());
            app.chat.goal.reading = None;
            app.chat.goal.error = Some("boom".into());
            assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now).is_none());
            app.chat.goal.error = None;
            app.chat.goal.pending = Some(request);
            assert!(app.chat.goal.fresh(Some("chat-a"), epoch, now).is_none());
            // A running turn withholds it as well, and resetting drops everything.
            assert!(!app.chat.goal.can_dismiss(Some("chat-a"), epoch, now, true));
            app.chat.goal.reset();
            assert!(app.chat.goal.reading.is_none() && app.chat.goal.pending.is_none());
            assert!(app.chat.goal.current(Some("chat-a"), epoch).is_none());
        }

        #[tokio::test]
        async fn a_goal_reply_applies_only_to_the_request_that_owns_it() {
            if !in_isolated_profile() {
                return;
            }
            let (mut app, connection) = crate::chat_view::goal_test_app();
            app.chat.connection = Some(connection.clone());
            app.chat.sid = Some("chat-a".into());
            app.chat.ready = true;
            let epoch = app.run_id;
            let make = |revision: &str, epoch: u64, sid: &str| {
                Arc::new(Request {
                    connection: connection.clone(),
                    epoch,
                    sid: sid.into(),
                    revision: revision.into(),
                    cancel: CancellationToken::new(),
                })
            };

            // A read for this chat applies its snapshot.
            let read = make("rev-1", epoch, "chat-a");
            app.chat.goal.reading = Some(read.clone());
            let _ = app.finish_goal(Reply { request: read, op: Op::Read, result: Ok(control("paused", 1.0, "rev-1")) });
            assert!(app.chat.goal.reading.is_none());
            assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-1");

            // A read reply for another window generation is dropped and leaves the live one pending.
            let live = make("rev-1", epoch, "chat-a");
            app.chat.goal.reading = Some(live.clone());
            let late = make("rev-2", epoch + 1, "chat-a");
            let _ = app.finish_goal(Reply { request: late, op: Op::Read, result: Ok(control("active", 1.0, "rev-2")) });
            assert!(app.chat.goal.reading.as_ref().is_some_and(|reading| Arc::ptr_eq(reading, &live)));
            assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-1");

            // A reply for another chat is dropped too.
            let other_chat = make("rev-3", epoch, "chat-b");
            app.chat.goal.reading = Some(other_chat.clone());
            let _ = app.finish_goal(Reply { request: other_chat, op: Op::Read, result: Ok(control("active", 1.0, "rev-3")) });
            assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-1");

            // A failed read is not evidence: the snapshot and its dismissal go.
            app.chat.goal.reading = Some(live.clone());
            let _ = app.finish_goal(Reply { request: live, op: Op::Read, result: Err("gateway said no".into()) });
            assert_eq!(app.chat.goal.error.as_deref(), Some("gateway said no"));
            assert!(!app.chat.goal.can_dismiss(Some("chat-a"), epoch, now_ms(), false), "a failed read is never evidence");

            // A clear applies only to the pending request.
            let clear = make("rev-1", epoch, "chat-a");
            app.chat.goal.pending = Some(clear.clone());
            let impostor = make("rev-1", epoch, "chat-a");
            let _ = app.finish_goal(Reply { request: impostor, op: Op::Clear, result: Ok(control("paused", 1.0, "rev-2")) });
            assert!(app.chat.goal.pending.is_some(), "another request does not settle the pending one");
            assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-1", "the impostor's answer landed");

            // The matching clear applies the owner's answer.
            let _ = app.finish_goal(Reply { request: clear, op: Op::Clear, result: Ok(control("active", 2.0, "rev-3")) });
            assert!(app.chat.goal.pending.is_none());
            assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-3");

            // A clear whose window generation moved on settles nothing.
            let moved = make("rev-3", epoch + 1, "chat-a");
            app.chat.goal.pending = Some(moved.clone());
            let _ = app.finish_goal(Reply { request: moved, op: Op::Clear, result: Ok(control("done", 3.0, "rev-4")) });
            assert!(app.chat.goal.pending.is_none());
            assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-3");
            // A chat that is not ready owns nothing either.
            let late = make("rev-5", epoch, "chat-a");
            app.chat.goal.pending = Some(late.clone());
            app.chat.ready = false;
            let _ = app.finish_goal(Reply { request: late, op: Op::Clear, result: Ok(control("done", 3.0, "rev-5")) });
            assert_eq!(app.chat.goal.current(Some("chat-a"), epoch).unwrap().revision, "rev-3");
        }

        #[tokio::test]
        async fn the_composer_offers_dismiss_only_for_a_fresh_idle_goal() {
            if !in_isolated_profile() {
                return;
            }
            let (mut app, _) = crate::chat_view::goal_test_app();
            app.chat.sid = Some("chat-a".into());
            app.chat.ready = true;
            let now = now_ms();
            let closes = |texts: &[String]| texts.iter().filter(|text| text.as_str() == "\u{ea76}").count();
            let fresh = now as f64 / 1000.0;
            app.chat.goal.learn(&control("paused", fresh, "rev-1"), "chat-a", app.run_id, now);
            let texts = element_texts(app.composer_view());
            assert!(texts.iter().any(|text| text.contains("Goal paused")), "{texts:?}");
            let without = closes(&texts);

            // An idle goal gains the dismiss control; a fresh one does not.
            app.chat.goal.learn(&control("paused", 1.0, "rev-1"), "chat-a", app.run_id, now);
            let texts = element_texts(app.composer_view());
            assert!(texts.iter().any(|text| text.contains("Goal paused")), "{texts:?}");
            assert_eq!(closes(&texts), without + 1, "an idle goal offers one more close control: {texts:?}");
            assert!(app.chat.goal.can_dismiss(app.chat.session_id(), app.run_id, now, false));

            // No goal, no row.
            app.chat.goal.reset();
            let texts = element_texts(app.composer_view());
            assert!(!texts.iter().any(|text| text.contains("Goal")), "{texts:?}");
            assert_eq!(closes(&texts), without);
        }
    }
}

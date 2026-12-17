use super::*;
use crate::{Gateway, GatewayConfig};
use mercury_engine::{Config, Status, Turn};

const REPORT: &str = "results.csv";
const OBJECTIVE: &str = "Summarize results.csv for the team";

fn verdict(reason: Value, name: Value, floor: usize) -> Judgment {
    let mut judgment: Judgment = serde_json::from_value(json!({
        "verdict":"needs_user", "revision":1,"reason":reason,
        "missing_attachment":name,"admission_floor":0,
        "met":[{"criterion":1,"evidence":"A model cannot settle its own blocker"}]
    }))
    .unwrap();
    assert!(judgment.admission_floor.is_none());
    judgment.admission_floor = Some(floor);
    judgment
}

fn start(
    objective: &str,
    now: i64,
    budget: u64,
    outcome: &str,
    text: &str,
    judgment: Judgment,
) -> LoopState {
    let mut spec = LoopSpec::goal(objective.into());
    spec.run_limit = Some(budget);
    let mut state = LoopState::new(spec, now);
    let occurrence = state.due(now).unwrap();
    state.reserve(&occurrence);
    state.settle(&occurrence, outcome, text, Some(judgment), now);
    state
}

fn waiting(now: i64, budget: u64) -> LoopState {
    start(
        OBJECTIVE,
        now,
        budget,
        "complete",
        "Please attach `results.csv`.",
        verdict(Value::Null, json!(REPORT), 0),
    )
}

fn ticket(state: &mut LoopState, at: i64) -> Check {
    Check {
        loop_id: state.id.clone(),
        blocker: state.charge_check(at).unwrap(),
        input: None,
    }
}

#[test]
fn starting_and_clearing_a_goal_leave_one_unambiguous_durable_field() {
    let command = LoopCommand::Start(LoopSpec::goal(OBJECTIVE.into()));
    let encoded = serde_json::to_vec(&command).unwrap();
    assert_eq!(
        serde_json::from_slice::<LoopCommand>(&encoded).unwrap(),
        command
    );
    let mut state = waiting(0, 20);
    let encoded = serde_json::to_string(&state).unwrap();
    assert_eq!(encoded.matches("\"goal\":").count(), 1);
    state.clear_goal(2);
    let cleared: LoopState = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    assert!(cleared.goal.is_none());
    assert_eq!(cleared.status, LoopStatus::Stopped);
    assert!(cleared.due_blocker(i64::MAX).is_none());
}

#[test]
fn the_three_deadlines_charge_the_existing_window_once_each() {
    let mut state = waiting(1_000, 20);
    assert_eq!(state.status, LoopStatus::Paused);
    assert_eq!(state.runs, 1);
    assert_eq!(state.goal.as_ref().unwrap().met(), 0);
    for (n, at) in [121_000, 421_000, 1_021_000].into_iter().enumerate() {
        assert_eq!(state.next_due_ms, Some(at));
        assert_eq!(
            state.control_goal_snapshot().unwrap()["next_blocker_check_at"],
            at as f64 / 1000.0
        );
        assert!(state.charge_check(at - 1).is_none());
        assert!(state.due(at).is_none());
        assert_eq!(state.charge_check(at).unwrap().checks, n + 1);
        let stored = serde_json::to_vec(&state).unwrap();
        state = serde_json::from_slice(&stored).unwrap();
        assert!(state.charge_check(at).is_none());
        assert_eq!(state.runs, 2 + n as u64);
        assert_eq!(state.window_start, 0);
        assert_eq!(
            state.control_goal_snapshot().unwrap()["blocker_checks"],
            n + 1
        );
    }
    assert_eq!(state.next_due_ms, None);
    assert!(state.charge_check(i64::MAX).is_none());
    let output = loop_reply(Some(&state));
    let text = output["output"].as_str().unwrap();
    assert!(text.contains(REPORT) && text.contains("/goal resume") && text.contains("3/3"));
    assert_eq!(state.control_goal_snapshot().unwrap()["turns_used"], 4);
    state.resume_goal(2_000_000).unwrap();
    assert_eq!(state.runs - state.window_start, 4);
    assert!(state.due(2_000_000).is_some());
}

#[test]
fn no_rechecks_for_ambiguous_or_unverifiable_requests_and_unknown_work() {
    for (reason, name) in [
        (json!("Approve the upload"), json!(REPORT)),
        (json!("Consent required"), Value::Null),
        (Value::Null, json!("../results.csv")),
        (Value::Null, json!("other.csv")),
        (Value::Null, json!(false)),
        (Value::Null, json!(".secrets")),
        (Value::Null, Value::Null),
    ] {
        let state = start(
            OBJECTIVE,
            0,
            20,
            "complete",
            "Please attach results.csv",
            verdict(reason, name, 0),
        );
        assert_eq!(state.status, LoopStatus::Paused);
        assert_eq!(state.next_due_ms, None);
        assert!(state.goal.unwrap().blocker.is_none());
    }
    for outcome in ["cancelled", "interrupted", "unknown", "failed"] {
        let state = start(
            OBJECTIVE,
            0,
            20,
            outcome,
            REPORT,
            verdict(Value::Null, json!(REPORT), 0),
        );
        assert_eq!(state.status, LoopStatus::Paused);
        assert!(state.due_blocker(i64::MAX).is_none());
    }
    for (objective, reply) in [
        ("Review the report", REPORT),
        (OBJECTIVE, "Approve sending it"),
        ("otherresults.csv", REPORT),
    ] {
        let state = start(
            objective,
            0,
            20,
            "complete",
            reply,
            verdict(Value::Null, json!(REPORT), 0),
        );
        assert!(state.due_blocker(i64::MAX).is_none());
    }
    let mut stale = verdict(Value::Null, json!(REPORT), 0);
    stale.revision = Some(9);
    let state = start(OBJECTIVE, 0, 20, "complete", REPORT, stale);
    assert!(state.goal.unwrap().blocker.is_none());
}

#[test]
fn no_retry_or_automatic_budget_reset_after_spending_the_last_wakeup() {
    let mut spent = waiting(0, 1);
    assert!(spent.charge_check(120_000).is_none());
    assert_eq!(spent.next_due_ms, None);
    let mut last = waiting(0, 2);
    let check = ticket(&mut last, 120_000);
    assert!(!last.clear_verified_blocker(&check, 120_001));
    assert_eq!(last.next_due_ms, None);
    assert_eq!(last.runs, 2);
    assert_eq!(last.window_start, 0);
    assert!(last.charge_check(i64::MAX).is_none());
    assert_eq!(last.status, LoopStatus::Paused);
    let mut allowed = waiting(0, 3);
    let check = ticket(&mut allowed, 120_000);
    assert!(allowed.clear_verified_blocker(&check, 120_003));
    assert!(!allowed.clear_verified_blocker(&check, 120_004));
    assert_eq!(allowed.window_start, 0);
    assert_eq!(allowed.runs, 2);
    assert!(allowed.due(120_002).is_none());
    let next = allowed.due(120_003).unwrap();
    allowed.reserve(&next);
    allowed.settle(&next, "complete", "", None, 120_004);
    assert_eq!(allowed.status, LoopStatus::Paused);
    assert_eq!(allowed.runs, 3);
}

#[test]
fn a_late_check_cannot_resume_a_changed_goal_or_replace_a_newer_attempt() {
    let mut original = waiting(0, 20);
    let check = ticket(&mut original, 120_000);
    let mut paused = original.clone();
    paused.pause_goal(120_001);
    let mut edited = original.clone();
    edited
        .edit_criteria(
            &LoopCommand::AddCriterion("Include source dates".into()),
            120_001,
        )
        .unwrap();
    let mut cleared = original.clone();
    cleared.clear_goal(120_001);
    let mut newer = original.clone();
    let _ = ticket(&mut newer, 420_000);
    for mut state in [paused, edited, cleared, newer, waiting(0, 20)] {
        let before = serde_json::to_value(&state).unwrap();
        assert!(!state.clear_verified_blocker(&check, 500_000));
        assert_eq!(serde_json::to_value(&state).unwrap(), before);
    }
}

async fn open(root: &std::path::Path) -> crate::RunningGateway {
    let mut gateway = Gateway::start(GatewayConfig::new(
        root,
        Config {
            api_key: String::new(),
            base_url: "http://127.0.0.1:1/v1".into(),
            ..Default::default()
        },
    ))
    .await
    .unwrap();
    // Advance the scheduler clock explicitly. No real wakeup should use a model.
    let task = gateway.scheduler_task.take().unwrap();
    task.abort();
    let _ = task.await;
    gateway
}

fn install(session: &LiveSession, state: LoopState) {
    let mut view = lock(&session.view);
    view.authority.session_loop = Some(state);
    view.authority.persist(&session.writer, None).unwrap();
}

fn input(session: &LiveSession, at: i64) -> Attachment {
    let attachment =
        Attachment::capture_bytes(&session.dir, REPORT.into(), b"name,score\nfixture,2\n").unwrap();
    let mut view = lock(&session.view);
    view.history.turns.push(Turn {
        prompt: "Here is the input".into(),
        attachments: vec![attachment.clone()],
        entries: vec![],
        model: "fixture".into(),
        context: String::new(),
        status: Status::Complete,
        message_times: vec![],
    });
    view.authority.receipts.push_back(serde_json::from_value(json!({
        "id":"input","text":"Here is the input","model":"fixture","options":{},"status":"terminal","outcome":"complete",
        "generation":1,"turn_index":0,"sequence":1,"actor":{"kind":"operator"},"attachments":[attachment],
        "admitted_ns":at*1_000_000,"committed_ns":at*1_000_000+100
    })).unwrap());
    view.authority
        .persist(&session.writer, Some(&view.history))
        .unwrap();
    attachment
}

#[tokio::test]
async fn a_restart_does_not_reclaim_an_incomplete_check_or_create_a_turn() {
    let home = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let gateway = open(home.path()).await;
    let sid = gateway
        .shared
        .library
        .create_session(None, Some("Upload"))
        .unwrap()
        .id;
    let session = gateway.shared.session(&sid).await.unwrap();
    install(&session, waiting(now, 20));
    let first = gateway
        .shared
        .claim_goal_check(&session, now + 120_000)
        .unwrap()
        .unwrap();
    assert!(first.input.is_none());
    assert!(
        gateway
            .shared
            .claim_goal_check(&session, now + 120_000)
            .unwrap()
            .is_none()
    );
    drop(first);
    drop(session);
    gateway.shutdown().await.unwrap();
    let gateway = open(home.path()).await;
    let session = gateway.shared.session(&sid).await.unwrap();
    assert!(
        gateway
            .shared
            .claim_goal_check(&session, now + 419_999)
            .unwrap()
            .is_none()
    );
    let state = lock(&session.view).authority.session_loop.clone().unwrap();
    assert_eq!(state.runs, 2);
    assert_eq!(state.next_due_ms, Some(now + 420_000));
    assert_eq!(state.goal.unwrap().blocker.unwrap().checks, 1);
    assert!(lock(&session.view).authority.receipts.is_empty());
    assert!(lock(&session.view).history.turns.is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn only_a_fresh_operator_receipt_with_an_intact_same_session_snapshot_counts() {
    let home = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let gateway = open(home.path()).await;
    let shared = &gateway.shared;
    let sid = shared
        .library
        .create_session(None, Some("Report"))
        .unwrap()
        .id;
    let session = shared.session(&sid).await.unwrap();
    install(&session, waiting(now, 20));
    let attachment = input(&session, now + 1);
    let mut condition = lock(&session.view)
        .authority
        .session_loop
        .as_ref()
        .unwrap()
        .goal
        .as_ref()
        .unwrap()
        .blocker
        .clone()
        .unwrap();
    {
        let mut view = lock(&session.view);
        assert!(evidence(&view, &condition).is_some());
        condition.admission_floor = 1;
        assert!(evidence(&view, &condition).is_none());
        condition.admission_floor = 0;
        condition.since_ms = now + 1;
        assert!(evidence(&view, &condition).is_none());
        condition.since_ms = now;
        let old = view.authority.receipts[0].clone();
        for actor in [
            Some(EffectActor::producer("scheduled")),
            Some(EffectActor::Scoped {
                actor: "guest".into(),
            }),
            None,
        ] {
            view.authority.receipts[0].actor = actor;
            assert!(evidence(&view, &condition).is_none());
        }
        view.authority.receipts[0] = old.clone();
        view.authority.receipts[0].unattended = true;
        assert!(evidence(&view, &condition).is_none());
        view.authority.receipts[0] = old.clone();
        view.authority.receipts[0].status = "unknown".into();
        assert!(!idle(&view));
        assert!(evidence(&view, &condition).is_none());
        view.authority.receipts[0] = old;
        view.history.turns[0].attachments.clear();
        assert!(evidence(&view, &condition).is_none());
        view.history.turns[0].attachments.push(attachment.clone());
    }
    let check = shared
        .claim_goal_check(&session, now + 120_000)
        .unwrap()
        .unwrap();
    let path = attachment.snapshot_path(&session.dir).unwrap();
    std::fs::write(&path, b"changed").unwrap();
    shared.verify_goal_check(&session, check).await.unwrap();
    assert_eq!(
        lock(&session.view)
            .authority
            .session_loop
            .as_ref()
            .unwrap()
            .status,
        LoopStatus::Paused
    );
    std::fs::write(path, b"name,score\nfixture,2\n").unwrap();
    let check = shared
        .claim_goal_check(&session, now + 420_000)
        .unwrap()
        .unwrap();
    shared.verify_goal_check(&session, check).await.unwrap();
    let state = lock(&session.view).authority.session_loop.clone().unwrap();
    assert_eq!(state.status, LoopStatus::Running);
    assert_eq!(state.runs, 3);
    assert_eq!(state.window_start, 0);
    assert!(state.due(i64::MAX).is_some());
    assert_eq!(lock(&session.view).authority.receipts.len(), 1);
    assert_eq!(lock(&session.view).history.turns.len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn scheduler_observes_the_saved_deadline_and_an_explicit_pause_wins_over_a_late_result() {
    use crate::scheduler::service_session_loops;
    let home = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let gateway = open(home.path()).await;
    let shared = &gateway.shared;
    let sid = shared
        .library
        .create_session(None, Some("Check"))
        .unwrap()
        .id;
    let session = shared.session(&sid).await.unwrap();
    install(&session, waiting(now, 20));
    for tick in [119_999, 120_000, 120_000] {
        service_session_loops(shared, now + tick).await.unwrap();
    }
    let goal = || {
        lock(&session.view)
            .authority
            .session_loop
            .as_ref()
            .unwrap()
            .control_goal_snapshot()
            .unwrap()
    };
    assert_eq!(goal()["blocker_checks"], 1);
    assert_eq!(goal()["turns_used"], 2);
    input(&session, now + 130_000);
    let check = shared
        .claim_goal_check(&session, now + 420_000)
        .unwrap()
        .unwrap();
    assert!(check.input.is_some());
    let pause = || {
        shared.control_session_loop(session.clone(), LoopCommand::PauseGoal, Some("pause-check"), None)
    };
    let paused = pause().await.unwrap();
    shared.verify_goal_check(&session, check).await.unwrap();
    assert_eq!(pause().await.unwrap(), paused);
    service_session_loops(shared, now + 2_000_000)
        .await
        .unwrap();
    assert_eq!(goal()["status"], "paused");
    assert_eq!(goal()["paused_reason"], "Paused by the operator");
    assert!(goal().get("blocker_checks").is_none());
    assert_eq!(goal()["turns_used"], 3);
    assert_eq!(lock(&session.view).authority.receipts.len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_native_single_bot_uses_one_check_but_a_group_cannot_claim_or_resume() {
    let home = tempfile::tempdir().unwrap();
    let now = chrono::Utc::now().timestamp_millis();
    let gateway = open(home.path()).await;
    let shared = &gateway.shared;
    let bot = shared.library.create_bot("Ada", "", "", "").unwrap();
    let chat = shared.library.bot_chat(&bot.name).unwrap();
    let session = shared.session(&chat.id).await.unwrap();
    install(&session, waiting(now, 20));
    input(&session, now + 1);
    let snapshot = || {
        lock(&session.view)
            .authority
            .session_loop
            .as_ref()
            .unwrap()
            .control_goal_snapshot()
            .unwrap()
    };
    crate::scheduler::service_session_loops(shared, now + 120_000)
        .await
        .unwrap();
    assert_eq!(snapshot()["status"], "active");
    assert_eq!(snapshot()["turns_used"], 2);
    assert!(snapshot().get("blocker_checks").is_none());

    // Recheck the owner after the snapshot read as well as at claim time.
    install(&session, waiting(now, 20));
    let check = shared
        .claim_goal_check(&session, now + 120_000)
        .unwrap()
        .unwrap();
    lock(&session.summary).bot = Some("group:team".into());
    shared.verify_goal_check(&session, check).await.unwrap();
    assert_eq!(snapshot()["status"], "paused");
    assert!(
        shared
            .claim_goal_check(&session, now + 420_000)
            .unwrap()
            .is_none()
    );
    assert_eq!(snapshot()["blocker_checks"], 1);
    gateway.shutdown().await.unwrap();
}

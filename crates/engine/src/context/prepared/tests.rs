use super::*;

fn policy() -> crate::prompt_cache::OptimizationPlugin {
    crate::prompt_cache::OptimizationPlugin {
        refresh: mercury_optimization_plugin::refresh,
        prepare_summary: mercury_optimization_plugin::prepare_summary,
    }
}
use crate::history::{Store, ToolCall};
use axum::{Json, Router, routing::post};
use std::{future::IntoFuture, sync::Arc};

fn turn(prompt: &str) -> Turn {
    Turn {
        prompt: prompt.into(),
        context: String::new(),
        model: "m".into(),
        entries: vec![Entry::Assistant {
            text: "Done".into(),
            calls: vec![],
            continuation: None,
        }],
        attachments: vec![],
        message_times: vec![],
        status: Status::Complete,
    }
}

struct Fixture {
    root: tempfile::TempDir,
    session: PathBuf,
    provider: Provider,
    log: Arc<Mutex<Vec<Value>>>,
    tighten_on_request: Arc<std::sync::atomic::AtomicBool>,
    server: tokio::task::JoinHandle<std::io::Result<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Fixture {
    async fn new(reply: &str, metered: bool) -> Self {
        Self::with_output(reply, metered, 3, false).await
    }

    async fn with_output(reply: &str, metered: bool, tokens: u64, tool: bool) -> Self {
        Self::with_finish(reply, metered, tokens, tool, "stop").await
    }

    async fn with_finish(
        reply: &str,
        metered: bool,
        tokens: u64,
        tool: bool,
        finish: &'static str,
    ) -> Self {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().to_owned();
        let tighten_on_request = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let tighten = Arc::clone(&tighten_on_request);
        let log = Arc::new(Mutex::new(Vec::<Value>::new()));
        let seen = Arc::clone(&log);
        let reply = reply.to_owned();
        let app = Router::new().route("/v1/chat/completions", post(move |Json(body):Json<Value>| {
            let mut log = seen.lock().unwrap();
            log.push(body);
            if tighten.swap(false, std::sync::atomic::Ordering::SeqCst) {
                ProfileSettings::update_dotted(&home, "provider_routing", json!({"data_collection":"deny"})).unwrap();
            }
            let text = if log.len() == 1 { &reply } else { "Inline fallback" };
            let mut delta = json!({"choices":[{"index":0,"delta":{"content":text},"finish_reason":finish}]});
            if metered { delta["usage"] = json!({"prompt_tokens":1200,"completion_tokens":tokens}); }
            if tool {
                delta["choices"][0]["delta"]["tool_calls"] = json!([{
                    "index":0,"id":"request","type":"function","function":{"name":"read_file","arguments":"{}"}
                }]);
                delta["choices"][0]["finish_reason"]=json!("tool_calls");
            }
            async move { ([("content-type","text/event-stream")],format!("data: {delta}\n\ndata: [DONE]\n\n")) }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(axum::serve(listener, app).into_future());
        let provider = Provider::new(Config {
            base_url,
            model: "m".into(),
            api_key: "fixture-meter".into(),
            ..Default::default()
        })
        .unwrap();
        let session = root.path().join("sessions/a");
        std::fs::create_dir_all(&session).unwrap();
        let mut history = History::default();
        let mut old = turn(&"a".repeat(4200));
        old.entries = vec![
            Entry::Assistant {
                text: String::new(),
                continuation: None,
                calls: vec![ToolCall {
                    id: "call1".into(),
                    name: "read_file".into(),
                    arguments: "{}".into(),
                }],
            },
            Entry::Tool {
                id: "call1".into(),
                name: "read_file".into(),
                approved: true,
                result: "Port 8443".into(),
                content: None,
            },
            Entry::Assistant {
                text: "The port is 8443.".into(),
                calls: vec![],
                continuation: None,
            },
        ];
        history.turns = vec![old, turn("Remember this"), turn("Now")];
        crate::create_conversation(&session, &history).unwrap();
        let fixture = Self {
            root,
            session,
            provider,
            log,
            tighten_on_request,
            server,
        };
        fixture.configure(100_000);
        fixture
    }

    fn configure(&self, cap: u64) {
        ProfileSettings::update(self.root.path(),json!({
            "memory_provider":"off","mcp_tools":false,
            "prompt_cache_prices":[{"base_url":self.provider.config().base_url,"model":"m",
                "input":1.0,"output":2.0,"cache_read":0.1,"write_5m":1.25,"prepare_summary_budget_micros":cap}]
        }).as_object().unwrap()).unwrap();
    }

    fn settings(&self) -> ProfileSettings {
        ProfileSettings::load(self.root.path()).unwrap()
    }
    fn job(&self) -> SummaryPreparation {
        let plan = Plan::capture(
            Some(policy()),
            &self.provider,
            &self.settings(),
            Usage {
                input: 2400,
                ..Default::default()
            },
            3000,
            2,
        )
        .unwrap();
        SummaryPreparation {
            plan,
            session: self.session.clone(),
            previous: None,
        }
    }
    async fn run(&self) -> bool {
        self.job()
            .run(CancellationToken::new(), |_| true)
            .await
            .unwrap()
    }
    fn history(&self) -> History {
        crate::read_history(&self.session).unwrap()
    }
    fn count(&self) -> usize {
        self.log.lock().unwrap().len()
    }
}

#[tokio::test]
async fn concurrent_preparation_survives_reopen_and_saves_both_foreground_requests() {
    let f = Fixture::new("Use port 8443.", true).await;
    let (left, right) = tokio::join!(f.run(), f.run());
    assert_ne!(left, right);
    assert!(!f.run().await);
    assert_eq!(f.count(), 1);
    let request = f.log.lock().unwrap()[0].clone();
    assert_eq!(request["max_tokens"], 1024);
    assert_eq!(request["stream_options"]["include_usage"], true);
    assert!(request.get("tools").is_none());
    assert!(
        request["messages"][1]["content"]
            .as_str()
            .unwrap()
            .contains("Port 8443")
    );
    let usage = usage::summary(&f.session).unwrap();
    assert_eq!(
        (usage.prepared_summaries, usage.prepared_summary_micros),
        (1, 1206)
    );
    assert_eq!((usage.total.input, usage.total.output), (1200, 3));
    assert_eq!(usage::read(&f.session).unwrap()[0].turn, 2);
    let (store, mut history) = Store::open(&f.session).unwrap();
    assert!(history.active_summary().is_none());
    history.turns.push(turn("Later"));
    store.save(&history).unwrap();
    drop(store);
    let mut manual = f.history();
    assert!(
        compress_history_with_plugin(
            &mut manual,
            f.provider.config().clone(),
            f.root.path(),
            &f.session,
            Default::default(),
            Some(policy()),
        )
        .await
        .unwrap()
    );
    assert_eq!(manual.turns, history.turns);
    let summary = manual.active_summary().unwrap();
    assert_eq!(
        (summary.through, summary.text.as_str()),
        (1, "Use port 8443.")
    );
    let mut auto = f.history();
    auto.turns.push(Turn {
        status: Status::Running,
        ..turn("More")
    });
    let turns = auto.turns.clone();
    assert!(
        compress(
            &mut auto,
            4,
            &f.provider,
            3000,
            f.settings().redact_secrets,
            &f.session,
            Some(policy()),
        )
        .await
        .unwrap()
    );
    assert_eq!(auto.turns, turns);
    assert_eq!(auto.active_summary(), Some(summary));
    assert_eq!(f.count(), 1);
    let (store, _) = Store::open(&f.session).unwrap();
    store.save(&manual).unwrap();
    assert!(storage::read(&f.session).unwrap().is_none());
}

#[tokio::test]
async fn changing_the_source_owner_tool_identity_or_route_prevents_reuse() {
    let f = Fixture::new("Old", true).await;
    assert!(f.run().await);
    let redact = f.settings().redact_secrets;
    let valid = |history: &mut History, provider: &Provider, path: &Path| {
        storage::read(&f.session)
            .unwrap()
            .unwrap()
            .apply(history, 2, provider, 3000, redact, path)
            .unwrap()
    };
    let mut history = f.history();
    assert!(!valid(
        &mut history,
        &f.provider,
        &f.root.path().join("sessions/fork")
    ));
    let other = tempfile::tempdir().unwrap();
    assert!(!valid(
        &mut history,
        &f.provider,
        &other.path().join("sessions/a")
    ));
    let changed = Provider::new(Config {
        api_key: "another-key".into(),
        ..f.provider.config().clone()
    })
    .unwrap();
    assert!(!valid(&mut history, &changed, &f.session));
    let Entry::Assistant { calls, .. } = &mut history.turns[0].entries[0] else {
        panic!()
    };
    calls[0].id.push('2');
    assert!(!valid(&mut history, &f.provider, &f.session));
    let mut revision = f.history();
    revision.turns[1].prompt.push('!');
    assert!(!valid(&mut revision, &f.provider, &f.session));
    let mut auto = f.history();
    auto.turns.push(Turn {
        status: Status::Running,
        ..turn(&"x".repeat(15_000))
    });
    assert!(!reuse(&mut auto, 3, &f.provider, 3000, redact, &f.session));
    assert!(
        compress(&mut history, 2, &f.provider, 3000, redact, &f.session, Some(policy()))
            .await
            .unwrap()
    );
    assert_eq!(history.active_summary().unwrap().text, "Inline fallback");
    assert_eq!(f.count(), 2);
    f.configure(0);
    assert!(!valid(&mut f.history(), &f.provider, &f.session));
    discard_prepared_summary(&f.session).unwrap();
    assert!(storage::read(&f.session).unwrap().is_none());
}

#[tokio::test]
async fn rewind_reset_and_in_flight_edits_retire_the_reservation() {
    let f = Fixture::new("Old", true).await;
    assert!(f.run().await);
    let (store, original) = Store::open(&f.session).unwrap();
    let mut history = original.clone();
    history.turns.pop();
    store.save(&history).unwrap();
    store.save(&original).unwrap();
    assert!(storage::read(&f.session).unwrap().is_none());
    let ticket = storage::claim(&f.session, 3).unwrap().unwrap();
    let mut edit = original;
    edit.turns[0].prompt.push_str("changed topic");
    store.save(&edit).unwrap();
    let stale = Candidate {
        seen: 3,
        through: 1,
        text: "Old".into(),
        proof: [0; 32],
    };
    assert!(!storage::publish(&f.session, &ticket, &stale).unwrap());
    assert!(f.run().await);
    store.save(&History::default()).unwrap();
    assert!(storage::read(&f.session).unwrap().is_none());
}

#[tokio::test]
async fn disabled_early_native_stopped_queued_and_over_budget_work_never_calls_the_model() {
    let f = Fixture::new("Old", true).await;
    let eligible = |provider: &Provider, tokens: u64, budget| {
        Plan::capture(
            Some(policy()),
            provider,
            &f.settings(),
            Usage {
                input: tokens,
                ..Default::default()
            },
            budget,
            2,
        )
    };
    assert!(eligible(&f.provider, 2399, 3000).is_none());
    assert!(eligible(&f.provider, 999999, usize::MAX).is_none());
    let native = Provider::new_with_options(
        f.provider.config().clone(),
        models::GenerationOptions {
            api_protocol: Some("responses".into()),
            ..Default::default()
        },
    )
    .unwrap();
    assert!(eligible(&native, 2400, 3000).is_none());
    let stop = CancellationToken::new();
    stop.cancel();
    assert!(!f.job().run(stop, |_| true).await.unwrap());
    assert!(
        !f.job()
            .run(CancellationToken::new(), |_| false)
            .await
            .unwrap()
    );
    let captured = f.job();
    f.configure(0);
    assert!(eligible(&f.provider, 2400, 3000).is_none());
    assert!(
        !captured
            .run(CancellationToken::new(), |_| true)
            .await
            .unwrap()
    );
    f.configure(1);
    assert!(!f.run().await);
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn empty_unmetered_oversized_growing_and_stale_replies_cannot_replace_inline_work() {
    for (reply, metered) in [
        (" ".to_owned(), true),
        ("Short".to_owned(), false),
        ("x".repeat(4800), true),
        ("🍏".repeat(2049), true),
    ] {
        let f = Fixture::new(&reply, metered).await;
        assert!(!f.run().await);
        assert!(!f.run().await);
        assert_eq!(f.count(), 1);
        assert_eq!(
            usage::summary(&f.session).unwrap().prepared_summaries,
            u64::from(metered)
        );
        let mut h = f.history();
        assert!(
            compress(
                &mut h,
                2,
                &f.provider,
                3000,
                f.settings().redact_secrets,
                &f.session,
                Some(policy()),
            )
            .await
            .unwrap()
        );
        assert_eq!(h.active_summary().unwrap().text, "Inline fallback");
        assert_eq!(f.count(), 2);
    }
    let f = Fixture::new("Short", true).await;
    assert!(
        !f.job()
            .run(CancellationToken::new(), |_| f.count() == 0)
            .await
            .unwrap()
    );
    assert_eq!(usage::summary(&f.session).unwrap().prepared_summaries, 1);
    assert!(storage::read(&f.session).unwrap().is_none());
}

#[tokio::test]
async fn summary_limits_include_framing_and_accept_the_exact_budget() {
    let f = Fixture::new("Brief", true).await;
    let mut plan = f.job().plan;
    plan.price.input = 2.5;
    plan.price.output = 3.0;
    plan.price.cache_read = 0.25;
    plan.price.write_5m = 4.0;
    let usage = Usage {
        input: 10,
        output: 4,
        cache_read: 5,
        cache_write: 3,
    };
    // Round once for the whole request (25 + 12 + 1.25 + 12).
    assert_eq!(plan.price.cost(usage), 51);
    plan.price.prepare_summary_budget_micros = 51;
    assert!(plan.permits_result(usage, 4, 51));
    assert!(!plan.permits_result(usage, 3, 51));
    assert!(!plan.permits_result(usage, 4, 52));
    // 100 prompt bytes plus 512 framing tokens at 4, plus 10 outputs at 3.
    plan.price.prepare_summary_budget_micros = 2478;
    assert!(plan.permits_request(100, 2990, 10));
    assert!(!plan.permits_request(100, 2991, 10));
    assert!(!plan.permits_request(100, 2990, 0));
    plan.price.prepare_summary_budget_micros -= 1;
    assert!(!plan.permits_request(100, 2990, 10));
    plan.price.prepare_summary_budget_micros = 10_000_000;
    assert!(plan.permits_request(512 * 1024, 100, 10));
    assert!(!plan.permits_request(512 * 1024 + 1, 100, 10));
    assert!(smaller("done", 2));
    assert!(!smaller("done", 1));
    assert!(!smaller("     ", 10));
    assert!(smaller(&"a".repeat(8192), 2049));
    assert!(!smaller(&"a".repeat(8193), 2050));
}

#[tokio::test]
async fn only_a_committed_personal_turn_can_hand_off_one_plan_on_its_own_route() {
    let f = Fixture::new("Brief", true).await;
    assert!(Plan::eligible_turn(false, false, false));
    for (unattended, cancelled, bot) in [
        (true, false, false),
        (false, true, false),
        (false, false, true),
    ] {
        assert!(!Plan::eligible_turn(unattended, cancelled, bot));
    }
    let other = Provider::new(Config {
        api_key: "different".into(),
        ..f.provider.config().clone()
    })
    .unwrap();
    assert!(!Plan::matches_route(&f.provider, &other));
    let fallback = Provider::new(f.provider.config().clone())
        .unwrap()
        .protect_fallback(vec![]);
    assert!(!Plan::matches_route(&f.provider, &fallback));
    let mut session = Session::open_for_profile(&f.session, None, f.root.path()).unwrap();
    let take = |s: &mut Session| {
        s.summary_plan = Some(Box::new(f.job().plan));
        s.take_summary_preparation()
    };
    assert!(take(&mut session).is_some());
    assert!(session.take_summary_preparation().is_none());
    session.history.turns[2].status = Status::Running;
    assert!(take(&mut session).is_none());
    session.history.turns.pop();
    assert!(take(&mut session).is_none());
    session.history.turns.push(turn("Now"));
    session.profile_root = f.root.path().join("another-profile");
    assert!(take(&mut session).is_none());
    session.profile_root = f.root.path().to_path_buf();
    session.directory = f.root.path().join("subagents/a");
    assert!(take(&mut session).is_none());
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn streamed_summary_replies_enforce_the_byte_limit_before_storage() {
    for length in [8192, 8193] {
        let text = "x".repeat(length);
        let f = Fixture::new(&text, true).await;
        let (reply, output) = f
            .provider
            .prepare_summary(&[json!({"role":"user","content":"summarize"})], 1024)
            .await
            .unwrap();
        assert!(output.usage.is_some());
        if length == 8192 {
            assert_eq!(reply, text);
        } else {
            assert!(reply.is_empty());
        }
    }
}

#[tokio::test]
async fn candidate_bounds_exclude_the_unseen_tail_and_count_the_running_turn() {
    let f = Fixture::new("Port", true).await;
    assert!(f.run().await);
    let candidate = storage::read(&f.session).unwrap().unwrap();
    assert!(candidate.valid_range(3, 1, 0));
    assert!(!candidate.valid_range(2, 1, 0));
    assert!(!candidate.valid_range(3, 0, 0));
    assert!(!candidate.valid_range(3, 1, 1));
    let invalid = Candidate {
        seen: 1,
        through: 1,
        text: String::new(),
        proof: [0; 32],
    };
    assert!(!invalid.valid_range(3, 1, 0));
    let mut history = f.history();
    history.turns.push(Turn {
        status: Status::Running,
        ..turn("Current")
    });
    let budget = history.turns[candidate.through..]
        .iter()
        .map(turn_tokens)
        .sum::<usize>()
        + 1;
    for (limit, expected) in [(budget - 1, false), (budget, true)] {
        let mut snapshot = history.clone();
        let saved = storage::read(&f.session).unwrap().unwrap();
        assert_eq!(
            saved
                .apply(
                    &mut snapshot,
                    3,
                    &f.provider,
                    limit,
                    f.settings().redact_secrets,
                    &f.session
                )
                .unwrap(),
            expected
        );
    }
}

#[tokio::test]
async fn authorization_and_pricing_are_rechecked_before_sending_and_before_publishing() {
    use std::cell::Cell;
    for revoke_at in [2, 3] {
        for change in ["authorization", "price", "routing", "redaction"] {
            let f = Fixture::new("Brief", true).await;
            let checks = Cell::new(0);
            let accepted = f
                .job()
                .run(CancellationToken::new(), |_| {
                    checks.set(checks.get() + 1);
                    if checks.get() == revoke_at {
                        match change {
                            "authorization" => return false,
                            "price" => f.configure(0),
                            "routing" => {
                                ProfileSettings::update_dotted(
                                    f.root.path(),
                                    "provider_routing",
                                    json!({"data_collection":"deny"}),
                                )
                                .unwrap();
                            }
                            _ => {
                                ProfileSettings::update_dotted(
                                    f.root.path(),
                                    "redact_secrets",
                                    json!(!f.settings().redact_secrets),
                                )
                                .unwrap();
                            }
                        }
                    }
                    true
                })
                .await
                .unwrap();
            assert!(!accepted);
            assert_eq!(f.count(), usize::from(revoke_at == 3));
            assert_eq!(usage::read(&f.session).unwrap().len(), f.count());
            assert!(storage::read(&f.session).unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn replies_at_the_output_cap_are_usable_but_overruns_and_tool_calls_are_only_metered() {
    for (tokens, tool, expected) in [(1024, false, true), (1025, false, false), (3, true, false)] {
        let f = Fixture::with_output("Port", true, tokens, tool).await;
        assert_eq!(f.run().await, expected);
        assert_eq!(f.count(), 1);
        assert_eq!(usage::read(&f.session).unwrap()[0].usage.output, tokens);
        assert_eq!(storage::read(&f.session).unwrap().is_some(), expected);
    }
}

#[tokio::test]
async fn unlimited_and_empty_windows_never_schedule_even_at_maximum_usage() {
    let f = Fixture::new("Brief", true).await;
    let settings = f.settings();
    let capture = |turn, budget| {
        Plan::capture(
            Some(policy()),
            &f.provider,
            &settings,
            Usage {
                input: u64::MAX,
                ..Default::default()
            },
            budget,
            turn,
        )
    };
    assert!(capture(2, 3000).is_some());
    assert!(capture(0, 3000).is_none());
    assert!(capture(2, 0).is_none());
    assert!(capture(2, usize::MAX).is_none());
}

#[tokio::test]
async fn preparing_rechecks_the_persisted_turn_and_summary_before_claiming_a_ticket() {
    let f = Fixture::new("Brief", true).await;
    let (store, original) = Store::open(&f.session).unwrap();
    let job = f.job();
    // A database that predates the optional summary table must still work.
    assert!(storage::read(&f.session).unwrap().is_none());
    storage::invalidate(&f.session).unwrap();
    let mut changed = original.clone();
    changed.turns[2].status = Status::Interrupted;
    store.save(&changed).unwrap();
    assert!(job.build().unwrap().is_none());
    changed = original.clone();
    changed.summary = Some(Summary {
        through: 1,
        text: "Already folded".into(),
        compressions: 1,
    });
    store.save(&changed).unwrap();
    assert!(job.build().unwrap().is_none());
    store.save(&original).unwrap();
    assert!(job.build().unwrap().is_some());
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn preparation_requires_at_least_two_tokens_of_savings_opportunity() {
    let f = Fixture::new("Brief", true).await;
    let (store, mut history) = Store::open(&f.session).unwrap();
    let job = f.job();
    // Fill the retained window exactly. Only the first turn can be folded.
    history.turns[1] = turn(&"x".repeat(3596));
    assert_eq!(turn_tokens(&history.turns[1]), 900);
    history.turns[0] = turn("");
    assert_eq!(turn_tokens(&history.turns[0]), 1);
    store.save(&history).unwrap();
    assert!(job.build().unwrap().is_none());
    history.turns[0] = turn("x");
    store.save(&history).unwrap();
    let request = job.build().unwrap().unwrap();
    assert_eq!((request.through, request.covered), (1, 2));
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn authentic_candidates_must_also_shrink_the_covered_text() {
    let f = Fixture::new("Brief", true).await;
    let mut history = f.history();
    let plan = f.job().plan;
    let covered = covered_tokens(&history, 0, 1);
    let mut candidate = Candidate {
        seen: 3,
        through: 1,
        text: "x".repeat(4 * covered),
        proof: [0; 32],
    };
    assert!(candidate.text.len() <= MAX_OUTPUT_BYTES);
    candidate.proof = candidate
        .sign(&history, &f.provider, &plan.price, plan.redact, &f.session)
        .unwrap();
    assert!(
        !candidate
            .apply(
                &mut history,
                2,
                &f.provider,
                plan.budget,
                plan.redact,
                &f.session
            )
            .unwrap()
    );
    assert!(history.active_summary().is_none());
}

#[tokio::test]
async fn rejected_completions_are_billed_once_without_storing_a_partial_summary() {
    for reason in ["length", "content_filter", "error"] {
        let f = Fixture::with_finish("Incomplete", true, 1024, false, reason).await;
        assert!(!f.run().await);
        assert!(!f.run().await);
        assert_eq!(f.count(), 1);
        let rows = usage::read(&f.session).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].usage.input, rows[0].usage.output), (1200, 1024));
        assert_eq!(rows[0].prepared_summary_micros, Some(3248));
        assert!(storage::read(&f.session).unwrap().is_none());
    }
}

#[tokio::test]
async fn disabling_the_plugin_prevents_reuse_after_reopening() {
    let f = Fixture::new("Previously prepared", true).await;
    assert!(f.run().await);
    let mut manual = f.history();
    assert!(compress_history_in(
        &mut manual, f.provider.config().clone(), f.root.path(), &f.session,
    ).await.unwrap());
    assert_eq!(manual.active_summary().unwrap().text, "Inline fallback");
    // The 4,200-byte first turn spans two 4,000-byte manual requests.
    assert_eq!(f.count(), 3);
    let mut auto = f.history();
    auto.turns.push(Turn { status: Status::Running, ..turn("More") });
    assert!(compress(
        &mut auto, 3, &f.provider, 3000, f.settings().redact_secrets, &f.session, None,
    ).await.unwrap());
    assert_eq!(auto.active_summary().unwrap().text, "Inline fallback");
    // Automatic compression fits the same turn in one 6,000-byte request.
    assert_eq!(f.count(), 4);
    assert_eq!(usage::read(&f.session).unwrap().len(), 1);
}

#[tokio::test]
async fn no_policy_or_no_budget_leaves_no_background_work() {
    let f = Fixture::new("Unused", true).await;
    let full = Usage {
        input: 2400,
        ..Default::default()
    };
    assert!(Plan::capture(None, &f.provider, &f.settings(), full, 3000, 2).is_none());
    let mut session = Session::open_for_profile(&f.session, None, f.root.path()).unwrap();
    session.summary_plan = Some(Box::new(f.job().plan));
    session.set_optimization_plugin(None);
    assert!(session.take_summary_preparation().is_none());
    f.configure(0);
    assert!(Plan::capture(Some(policy()), &f.provider, &f.settings(), full, 3000, 2).is_none());
    assert_eq!(f.count(), 0);
}

#[tokio::test]
async fn a_routing_change_during_the_request_is_metered_once_and_never_published() {
    let f = Fixture::new("Brief", true).await;
    let job = f.job();
    assert!(job.current());
    f.tighten_on_request
        .store(true, std::sync::atomic::Ordering::SeqCst);
    assert!(!job.run(CancellationToken::new(), |_| true).await.unwrap());
    assert_eq!(f.count(), 1);
    let rows = usage::read(&f.session).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].usage.output, 3);
    assert!(rows[0].prepared_summary_micros.is_some());
    assert!(storage::read(&f.session).unwrap().is_none());
}

#[tokio::test]
async fn only_the_effective_model_rule_invalidates_a_prepared_summary() {
    let f = Fixture::new("Brief", true).await;
    let job = f.job();
    ProfileSettings::update_dotted(
        f.root.path(),
        "provider_routing",
        json!({"models":{"other":{"data_collection":"deny"}}}),
    )
    .unwrap();
    assert!(job.current());
    assert!(f.run().await);
    ProfileSettings::update_dotted(
        f.root.path(),
        "provider_routing",
        json!({"models":{"m":{"data_collection":"deny"}}}),
    )
    .unwrap();
    assert!(!job.current());
    assert!(
        !storage::read(&f.session)
            .unwrap()
            .unwrap()
            .apply(
                &mut f.history(),
                2,
                &f.provider,
                3000,
                f.settings().redact_secrets,
                &f.session
            )
            .unwrap()
    );
    assert_eq!(f.count(), 1);
}

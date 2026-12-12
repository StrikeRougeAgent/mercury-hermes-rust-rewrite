use axum::{
    Json, Router,
    extract::State,
    response::{Sse, sse::Event as SseEvent},
    routing::post,
};
use futures_util::stream;
use hermes_engine::{CancellationToken, Config, Event, Session, Status, usage};
use serde_json::{Value, json};
use std::{
    convert::Infallible,
    sync::{Arc, Mutex},
};
use tempfile::tempdir;

type Requests = Arc<Mutex<Vec<Value>>>;

/// The first request asks for a tool and reports no usage; later ones answer and report it.
async fn model(
    State(requests): State<Requests>,
    Json(body): Json<Value>,
) -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let count = {
        let mut requests = requests.lock().unwrap();
        requests.push(body.clone());
        requests.len()
    };
    let mut frames = vec![];
    if count == 1 {
        frames.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"clock-1","type":"function",
            "function":{"name":"clock","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}));
    } else {
        frames.push(
            json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":"stop"}]}),
        );
        frames.push(
            json!({"choices":[],"usage":{"prompt_tokens":100 * count,"completion_tokens":count,
            "prompt_tokens_details":{"cached_tokens":50 * count}}}),
        );
    }
    let events = frames
        .into_iter()
        .map(|frame| Ok(SseEvent::default().data(frame.to_string())))
        .chain([Ok(SseEvent::default().data("[DONE]"))]);
    Sse::new(stream::iter(events.collect::<Vec<_>>()))
}

#[tokio::test]
async fn each_reported_request_is_kept_with_its_turn_and_route_and_sent_to_the_client() {
    let requests = Requests::default();
    let server = Router::new()
        .route("/v1/chat/completions", post(model))
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, server).await.unwrap();
    });
    let profile = tempdir().unwrap();
    let chat = tempdir().unwrap();
    let patch = json!({"approval_mode":"off"});
    hermes_engine::settings::ProfileSettings::update(profile.path(), patch.as_object().unwrap())
        .unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("{origin}/v1"),
        model: "fixture".into(),
        api_key: String::new(),
    };
    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    let (events, received) = async_channel::unbounded();
    for prompt in ["What time is it?", "Again"] {
        session
            .turn(
                config.clone(),
                prompt.into(),
                events.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            session.history().turns.last().unwrap().status,
            Status::Complete
        );
    }
    assert_eq!(
        requests.lock().unwrap().len(),
        3,
        "a tool round, its answer, then the second turn"
    );

    let sent: Vec<usage::Record> = std::iter::from_fn(|| received.try_recv().ok())
        .filter_map(|event| match event {
            Event::Usage(record) => Some(record),
            _ => None,
        })
        .collect();
    let saved = usage::read(chat.path()).unwrap();
    assert_eq!(sent, saved, "the client hears what was saved");
    let shape: Vec<_> = saved
        .iter()
        .map(|record| (record.turn, record.model.as_str(), record.usage))
        .collect();
    assert_eq!(
        shape,
        [
            (
                0,
                "fixture",
                usage::Usage {
                    input: 100,
                    output: 2,
                    cache_read: 100,
                    cache_write: 0
                }
            ),
            (
                1,
                "fixture",
                usage::Usage {
                    input: 150,
                    output: 3,
                    cache_read: 150,
                    cache_write: 0
                }
            ),
        ]
    );
    assert!(
        saved
            .iter()
            .all(|record| !record.route.is_empty() && record.at_ms > 0)
    );
    assert_eq!(usage::total(&saved).cache_hit_percent(), Some(50));
    std::fs::remove_file(chat.path().join("usage.jsonl")).unwrap();
    std::fs::create_dir(chat.path().join("usage.jsonl")).unwrap();
    session
        .turn(config, "Once more".into(), events, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        session.history().turns.last().unwrap().status,
        Status::Complete
    );
    assert!(std::iter::from_fn(|| received.try_recv().ok()).any(|event|
        matches!(event, Event::Warning(message) if message.contains("Could not record token usage"))));
    server.abort();
}

fn anthropic_reply() -> String {
    [
        json!({"type":"message_start","message":{"id":"m","type":"message","role":"assistant","content":[],"model":"fixture",
            "usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":0,"cache_creation_input_tokens":500}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"ok"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}),
        json!({"type":"message_stop"}),
    ]
    .iter()
    .map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
    .collect()
}

#[tokio::test]
async fn a_chat_paused_past_five_minutes_asks_the_cache_for_an_hour_and_keeps_it() {
    let requests = Requests::default();
    let seen = requests.clone();
    let server = Router::new().route(
        "/v1/messages",
        post(move |Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.lock().unwrap().push(body);
                (
                    [(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    anthropic_reply(),
                )
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, server).await.unwrap();
    });
    let profile = tempdir().unwrap();
    let chat = tempdir().unwrap();
    let config = Config {
        kind: Default::default(),
        commandcode_env_zdr: None,
        cliproxyapi: None,
        base_url: format!("{origin}/v1/messages"),
        model: "claude-fixture".into(),
        api_key: "fixture-key".into(),
    };
    let (events, _received) = async_channel::unbounded();
    let marks =
        |index: usize| requests.lock().unwrap()[index]["system"][0]["cache_control"].clone();

    let mut session = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    session
        .turn(
            config.clone(),
            "first".into(),
            events.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        marks(0),
        json!({"type":"ephemeral"}),
        "a new chat starts on five minutes"
    );

    // The last request finished ten minutes ago: this turn ends a pause past five minutes.
    let ledger = chat.path().join("usage.jsonl");
    let mut saved = usage::read(chat.path()).unwrap();
    assert_eq!(
        saved[0].cache_ttl,
        Some(hermes_engine::prompt_cache::Tier::FiveMinutes)
    );
    assert_eq!(saved[0].usage.cache_write, 500);
    saved[0].at_ms -= 10 * 60 * 1000;
    std::fs::write(
        &ledger,
        format!("{}\n", serde_json::to_string(&saved[0]).unwrap()),
    )
    .unwrap();
    for (index, prompt) in [(1, "after a break"), (2, "right away")] {
        session
            .turn(
                config.clone(),
                prompt.into(),
                events.clone(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            marks(index),
            json!({"type":"ephemeral","ttl":"1h"}),
            "{prompt}"
        );
    }
    let tiers: Vec<_> = usage::read(chat.path())
        .unwrap()
        .iter()
        .map(|record| record.cache_ttl)
        .collect();
    use hermes_engine::prompt_cache::Tier::{FiveMinutes, OneHour};
    assert_eq!(tiers, [Some(FiveMinutes), Some(OneHour), Some(OneHour)]);

    let job = tempdir().unwrap();
    std::fs::copy(&ledger, job.path().join("usage.jsonl")).unwrap();
    let mut scheduled = Session::open_scheduled(job.path(), job.path(), profile.path()).unwrap();
    scheduled
        .turn(
            config.clone(),
            "scheduled".into(),
            events.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        marks(3),
        json!({"type":"ephemeral"}),
        "scheduled turns stay at five minutes even with an earlier one-hour mark"
    );

    let patch = json!({"prompt_cache_ttl":"5m"});
    hermes_engine::settings::ProfileSettings::update(profile.path(), patch.as_object().unwrap())
        .unwrap();
    session
        .turn(
            config.clone(),
            "still open".into(),
            events.clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        marks(4),
        json!({"type":"ephemeral"}),
        "a live chat uses the new setting immediately"
    );
    drop(session);
    let mut pinned = Session::open_for_profile(chat.path(), None, profile.path()).unwrap();
    pinned
        .turn(config, "pinned".into(), events, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        marks(5),
        json!({"type":"ephemeral"}),
        "a pinned tier overrides the chat's move"
    );
    server.abort();
}

//! Turn fixtures for the optional `computer_use` tool: approval follows the action, and a
//! profile change while an approval is pending stops the call.
use super::*;
use std::{convert::Infallible, time::Duration};

async fn model(State(requests): State<Requests>, Json(body): Json<Value>)
    -> Sse<impl futures_util::Stream<Item = Result<SseEvent, Infallible>>> {
    let mut requests = requests.lock().unwrap();
    let messages = body["messages"].as_array().unwrap();
    let prior = messages.last().unwrap();
    let mut chunks = Vec::new();
    if prior["role"] == "tool" {
        chunks.push(json!({"choices":[{"index":0,"delta":{"content":"done"},"finish_reason":null}]}));
        chunks.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}));
    } else {
        let tools = body["tools"].as_array().unwrap();
        assert!(tools.iter().any(|tool| tool["function"]["name"] == "computer_use"), "the plugin's tool is advertised");
        let click = messages.iter().any(|message| message["content"].as_str().is_some_and(|text| text.contains("Click")));
        let arguments = if click { r#"{"action":"click","x":1,"y":1}"# } else { r#"{"action":"capture"}"# };
        chunks.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"cu-1","type":"function","function":{
            "name":"computer_use","arguments":arguments}}]},"finish_reason":"tool_calls"}]}));
    }
    requests.push(body);
    let events = chunks.into_iter().map(|data| Ok(SseEvent::default().data(data.to_string())))
        .chain(std::iter::once(Ok(SseEvent::default().data("[DONE]"))));
    Sse::new(stream::iter(events))
}

async fn start() -> (Config, Requests) { setup_with(axum::routing::post(model)).await }

fn settings(dir: &std::path::Path, mode: &str) {
    mercury_engine::settings::ProfileSettings::update(dir, json!({"approval_mode":mode,"terminal_tools":true}).as_object().unwrap()).unwrap();
}

#[tokio::test]
async fn capture_runs_without_approval_in_smart_mode() {
    let dir = tempdir().unwrap();
    settings(dir.path(), "smart");
    let (config, seen) = start().await;
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Capture the screen.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let mut approvals = 0;
    let drain = async {
        while let Ok(event) = rx.recv().await {
            if let Event::Approval { answer, .. } = event {
                approvals += 1;
                answer.send(false).await.unwrap();
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(10), drain).await.expect("a capture needs no approval");
    let session = task.await.unwrap();
    assert_eq!(approvals, 0, "capture only reads the screen");
    assert_eq!(seen.lock().unwrap().len(), 2);
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    let Entry::Tool { approved: true, result, .. } = &turn.entries[1] else { panic!("expected an approved tool result") };
    assert!(result.contains("not running") || result.contains("Linux hosts"), "{result}");
}

#[tokio::test]
async fn click_asks_for_approval_and_a_denial_never_reaches_the_screen() {
    let dir = tempdir().unwrap();
    settings(dir.path(), "manual");
    let (config, seen) = start().await;
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Click the screen.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    let mut asked = None;
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { call, answer, .. } = event {
            asked = Some(call.name);
            answer.send(false).await.unwrap();
        }
    }
    assert_eq!(asked.as_deref(), Some("computer_use"));
    let session = task.await.unwrap();
    assert_eq!(seen.lock().unwrap().len(), 2);
    let turn = &session.history().turns[0];
    assert_eq!(turn.status, Status::Complete);
    assert!(matches!(&turn.entries[1], Entry::Tool { approved: false, result, .. } if result.contains("denied")), "a denial never clicks");
}

#[tokio::test]
async fn computer_use_disabled_while_approval_is_pending_never_runs() {
    let dir = tempdir().unwrap();
    settings(dir.path(), "manual");
    let (config, _) = start().await;
    let mut session = Session::open(dir.path()).unwrap();
    let (tx, rx) = async_channel::unbounded();
    let task = tokio::spawn(async move {
        session.turn(config, "Click the screen.".into(), tx, CancellationToken::new()).await.unwrap();
        session
    });
    while let Ok(event) = rx.recv().await {
        if let Event::Approval { answer, .. } = event {
            mercury_engine::settings::ProfileSettings::update(dir.path(), json!({"terminal_tools":false}).as_object().unwrap()).unwrap();
            answer.send(true).await.unwrap();
        }
    }
    let session = task.await.unwrap();
    let turn = &session.history().turns[0];
    assert!(matches!(&turn.entries[1], Entry::Tool { approved: false, result, .. } if result.contains("unavailable")), "a revoked tool never clicks");
}

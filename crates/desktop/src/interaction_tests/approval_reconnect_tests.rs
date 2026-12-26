//! The sender has closed. A new viewer joins the pending turn from a snapshot.
use super::*;

pub(super) async fn rejoin(viewer: &Window) -> Window {
    let session = viewer.app.current.clone().unwrap();
    let sid = session.id.clone();
    let pending = &viewer.app.approvals[0];
    let mut late = Window::new();
    late.app.open_chat(session);
    let attach = Task::batch(std::mem::take(&mut late.app.chat.tasks));
    late.schedule(attach);
    late.until(|app| {
        app.chat.ready
            && app.current.as_ref().is_some_and(|s| s.id == sid)
            && app.approvals.len() == 1
    })
    .await;
    let captured = &late.app.approvals[0];
    assert_eq!(captured.call, pending.call);
    assert_eq!(captured.generation, pending.generation);
    late.dispatch(Message::OpenCommands);
    late.dispatch(Message::Commands(commands::Message::Query("Deny".into())));
    assert_eq!(
        late.app.commands.selected_command(),
        Some(commands::Command::Decide(false))
    );
    late
}

pub(super) async fn settled(mut late: Window, viewer: &Window) {
    let stale = &late.app.approvals[0];
    let (id, generation) = (stale.call.id.clone(), stale.generation);
    late.until(|app| {
        app.chat.ready
            && app.approvals.is_empty()
            && !app.running
            && app.history == viewer.app.history
    })
    .await;
    // The other window decided first. Neither the palette nor a queued click
    // may submit a second decision for the completed turn.
    let task = late.app.answer_gateway(id.clone(), generation, false);
    assert!(iced_runtime::task::into_stream(task).is_none());
    late.dispatch(Message::Approve(id, generation, false));
    assert_ne!(
        late.app.commands.selected_command(),
        Some(commands::Command::Decide(false))
    );
    late.dispatch(Message::Commands(commands::Message::Activate));
    assert_eq!(late.app.history, viewer.app.history);
    late.dispatch(Message::Close);
}

//! The composer's interrupt send: the turn it names, what it keeps until the gateway has
//! stored it, and the identity a retry after a lost acknowledgement reuses.
use super::*;
use iced::futures::StreamExt;

/// The app attached to a live local gateway, with `text` typed and `file` (when given) in the
/// draft. The submit itself is never drained: the params it would send are what these fixtures
/// assert, so no provider has to answer.
async fn attach(
    app: &mut Mercury,
    text: &str,
    file: Option<&str>,
) -> (Arc<remote::Connection>, mercury_gateway::GatewayHost) {
    let library = app.library.as_ref().unwrap().clone();
    let root = library.root().to_owned();
    let host = mercury_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    host.start_profile(mercury_gateway::GatewayConfig::new(root.clone(), app.config.clone())).await.unwrap();
    let conn = remote::Connection::new(root, remote::Route::Local, app.config.clone());
    let created = conn.request("session.create", json!({})).await.unwrap();
    let id = created["session_id"].as_str().unwrap().to_owned();
    let session = library.session(&id).unwrap();
    app.chat = View::default();
    app.chat.connection = Some(conn.clone());
    app.chat.sid = Some(id);
    app.chat.ready = true;
    app.current = Some(session.clone());
    app.composer = text_editor::Content::with_text(text);
    if let Some(name) = file {
        let attached = mercury_engine::Attachment::capture_bytes(&session.directory, name.into(), b"hello").unwrap();
        app.draft_files.replace(&session.directory, vec![attached]).unwrap();
        app.save_draft().unwrap();
    }
    (conn, host)
}

#[test]
fn an_interrupting_send_names_the_running_turn_and_never_queues() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let _task = app.update(Message::InterruptSend);
            let pending = app.chat.pending.as_ref().expect("the interrupt is journaled like any send");
            assert_eq!(pending.params["interrupt_admission_id"], json!("turn-one"));
            assert_eq!(pending.params["text"], json!("replace this"));
            assert_eq!(pending.params["attachments"][0]["name"], json!("layout.txt"));
            assert!(pending.params.get("queued").is_none(),
                "an interrupting send is a replacement, never one more queued batch member");
            // The reply is untouched until the gateway has stored the send.
            assert!(app.running);
            assert!(!app.stopping);
            assert_eq!(app.composer.text().trim(), "replace this");
            assert_eq!(app.draft_files.files.len(), 1);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_interrupting_send_reuses_its_submission_identity_after_a_lost_acknowledgement() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", Some("layout.txt")).await;
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());
            let _first = app.update(Message::InterruptSend);
            let first = app.chat.pending.as_ref().unwrap().id.clone();

            // The acknowledgement never arrived and the turn it named has ended, so the retry
            // names no admission at all: it is still the same submission.
            app.chat.submitting = false;
            app.chat.active_admission = None;
            let _retry = app.update(Message::InterruptSend);
            assert_eq!(app.chat.pending.as_ref().unwrap().id, first);

            // Another origin replays an old turn, so it never inherits this send's identity.
            app.chat.submitting = false;
            app.chat.pending.as_mut().unwrap().origin = Origin::Transcript;
            let _resend = app.update(Message::InterruptSend);
            assert_ne!(app.chat.pending.as_ref().unwrap().id, first);

            // Other words are another submission, not a retry of this one.
            app.composer = text_editor::Content::with_text("something else");
            app.chat.submitting = false;
            let _other = app.update(Message::InterruptSend);
            assert_ne!(app.chat.pending.as_ref().unwrap().id, first);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn an_interrupting_send_is_an_ordinary_send_when_no_turn_is_running() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "just send this", None).await;
            app.running = false;
            app.chat.active_admission = Some("turn-one".into());

            let _task = app.submit_gateway_interrupt("just send this".into());
            let pending = app.chat.pending.as_ref().expect("an idle send is still a send");
            assert!(pending.params.get("interrupt_admission_id").is_none(), "{:?}", pending.params);
            assert!(pending.params.get("queued").is_none(), "{:?}", pending.params);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_snapshot_names_the_turn_an_interrupt_would_replace() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Mercury::new();
        let _ = app.gateway_update(remote::Update::Snapshot(json!({
            "messages":[],
            "info":{},
            "running":true,
            "pending":[{"admission_id":"turn-started","status":"started","text":"slow","turn_index":0}]
        })));
        assert_eq!(app.chat.active_admission.as_deref(), Some("turn-started"));
        assert!(app.chat.pending_queue.iter().all(|entry| entry.id != "turn-started"),
            "the started turn is not a queued row");

        let _ = app.gateway_update(remote::Update::Snapshot(json!({
            "messages":[], "info":{}, "running":false, "pending":[]
        })));
        assert_eq!(app.chat.active_admission, None, "a finished turn leaves nothing to replace");
    });
}

#[test]
fn a_lost_connection_keeps_an_interrupt_and_drops_an_ordinary_send() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", None).await;
            let root = app.library.as_ref().unwrap().root().to_owned();
            app.chat.connection = Some(remote::Connection::new(
                root,
                remote::Route::Remote {
                    origin: "http://127.0.0.1:9".into(), stock_base: None, profile: None,
                    token: "fixture".into(), binding: "fixture".into(), tls_ca: None, tls_pin: None,
                },
                app.config.clone(),
            ));
            app.chat.pending = Some(PendingSubmission {
                id: "interrupt".into(),
                params: json!({"text":"replace this","interrupt_admission_id":"turn-one"}),
                origin: Origin::Composer,
            });
            let _ = app.gateway_update(remote::Update::Offline("connection lost".into()));
            assert_eq!(app.chat.pending.as_ref().map(|pending| pending.id.as_str()), Some("interrupt"),
                "the retry after a reconnect has to keep the interrupted send's identity");

            app.chat.pending = Some(PendingSubmission {
                id: "ordinary".into(),
                params: json!({"text":"ordinary"}),
                origin: Origin::Composer,
            });
            let _ = app.gateway_update(remote::Update::Offline("connection lost".into()));
            assert!(app.chat.pending.is_none(), "an ordinary send starts a new submission");
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

#[test]
fn a_refused_interrupt_keeps_the_reply_draft_and_files() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Mercury::new();
            let (conn, host) = attach(&mut app, "replace this", None).await;
            // An image on a model that cannot read one is refused while the reply runs.
            let directory = app.current.as_ref().unwrap().directory.clone();
            let png = [0x89u8, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
            let image = mercury_engine::Attachment::capture_bytes(&directory, "shot.png".into(), &png[..]).unwrap();
            app.draft_files.replace(&directory, vec![image.clone()]).unwrap();
            app.save_draft().unwrap();
            app.config.base_url = "http://127.0.0.1:9/v1".into();
            app.config.model = "fixture".into();
            let model = mercury_engine::models::Model { id: app.config.model.clone(), supports_vision: Some(false), ..Default::default() };
            app.models = models::State::default();
            let request = app.catalog_request();
            let endpoint = app.config.base_url.clone();
            let _ = app.update(Message::Models(models::Action::Loaded(request, Ok((endpoint, vec![model])))));
            app.running = true;
            app.chat.active_admission = Some("turn-one".into());

            let task = app.update(Message::InterruptSend);
            let mut stream = iced_runtime::task::into_stream(task).unwrap();
            let result = tokio::time::timeout(std::time::Duration::from_secs(30), async {
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action
                        && let Message::Gateway(_, remote::Update::Submitted(_, result)) = &message
                    {
                        let result = result.clone();
                        let _ = app.update(message);
                        return result;
                    }
                }
                panic!("the refused interrupt produced no submission response");
            }).await.unwrap();
            assert!(result.as_ref().unwrap_err().contains("does not support image attachments"), "{result:?}");
            // The reply, its draft and its file are still here for another try.
            assert!(app.running);
            assert!(!app.stopping);
            assert_eq!(app.composer.text().trim(), "replace this");
            assert_eq!(app.draft_files.files, vec![image]);
            conn.close();
            host.shutdown().await.unwrap();
        });
    });
}

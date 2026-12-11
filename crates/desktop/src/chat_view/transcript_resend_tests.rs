//! The transcript's resend path: what the app draws after a turn is resent, and the deltas it
//! paces while the reply streams.
use super::*;
use iced::futures::StreamExt;

#[test]
fn image_submission_uses_only_the_selected_route_verdict() {
    use axum::{Json, Router, http::StatusCode, routing::post};

    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Hermes::new();
            let library = app.library.as_ref().unwrap().clone();
            let root = library.root();
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
            let router = Router::new().route("/v1/chat/completions", post(move |Json(request): Json<Value>| {
                let requests = requests.clone();
                async move {
                    let _ = requests.send(request);
                    StatusCode::BAD_REQUEST
                }
            }));
            let selected = Config {
                base_url: format!("http://{}/v1", listener.local_addr().unwrap()),
                model: "shared".into(),
                ..Default::default()
            };
            let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap(); });
            let gateway = hermes_gateway::GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
            gateway.start_profile(
                hermes_gateway::GatewayConfig::new(root, selected.clone()),
            ).await.unwrap();
            let conn = remote::Connection::new(root.to_owned(), remote::Route::Local, selected.clone());
            let image = ("image.png", &b"\x89PNG\r\n\x1a\n"[..]);
            let cases = [
                ("vision", Some(true), image, None, None, false, false),
                ("text-only", Some(false), image, None, None, false, true),
                ("unknown", None, image, None, None, false, false),
                ("previous endpoint, same model", Some(false), image, Some("http://127.0.0.1:2/v1"), None, false, false),
                ("different effective endpoint", Some(false), image, None, Some("http://127.0.0.1:2/v1"), false, false),
                ("configured fallback", Some(false), image, None, None, true, false),
                ("text file", Some(false), ("notes.txt", &b"notes"[..]), None, None, false, false),
                ("PDF", Some(false), ("notes.pdf", &b"%PDF-1.7\n"[..]), None, None, false, false),
            ];
            for (name, vision, (file_name, contents), previous, effective, fallback, blocked) in cases {
                let routes = if fallback { json!([{"provider":"chat","model":"fallback"}]) } else { json!([]) };
                let settings = json!({"fallback_providers": routes});
                hermes_engine::settings::ProfileSettings::update(root, settings.as_object().unwrap()).unwrap();
                let created = conn.request("session.create", json!({})).await.unwrap();
                let id = created["session_id"].as_str().unwrap().to_owned();
                let session = library.session(&id).unwrap();
                app.chat = View::default();
                app.chat.connection = Some(conn.clone());
                app.chat.sid = Some(id);
                app.chat.ready = true;
                app.current = Some(session.clone());
                app.composer = text_editor::Content::with_text("Keep this draft");
                app.draft_files = Default::default();
                let file = hermes_engine::Attachment::capture_bytes(&session.directory, file_name.into(), contents).unwrap();
                app.draft_files.replace(&session.directory, vec![file.clone()]).unwrap();
                app.save_draft().unwrap();

                app.config = selected.clone();
                if let Some(previous) = previous { app.config.base_url = previous.into(); }
                let source = hermes_engine::credentials::scope_for(&app.config.base_url, app.config.kind).unwrap();
                let endpoint = effective.unwrap_or(&app.config.base_url).to_owned();
                let model = hermes_engine::models::Model {
                    id: app.config.model.clone(), supports_vision: vision, ..Default::default()
                };
                app.models = models::State::default();
                let _ = app.update(Message::Models(models::Action::Loaded(0, source, Ok((endpoint, vec![model])))));
                app.config = selected.clone();
                app.banner = None;
                let task = app.update(Message::Send);
                let mut stream = iced_runtime::task::into_stream(task).unwrap();
                let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
                    while let Some(action) = stream.next().await {
                        if let iced_runtime::Action::Output(message) = action
                            && let Message::Gateway(_, remote::Update::Submitted(_, result)) = &message
                        {
                            let result = result.clone();
                            let _ = app.update(message);
                            return result;
                        }
                    }
                    panic!("{name} produced no submission response");
                }).await.unwrap();
                if blocked {
                    assert!(result.unwrap_err().contains("does not support image attachments"), "{name}");
                    assert_eq!(app.composer.text().trim(), "Keep this draft");
                    assert_eq!(app.draft_files.files, vec![file.clone()]);
                    assert_eq!(attachments::DraftFiles::load(&session.directory).unwrap().files, vec![file]);
                    assert!(app.banner.as_ref().is_some_and(|banner| banner.text.contains("Choose an image-capable model")));
                } else {
                    assert!(result.unwrap_or_else(|error| panic!("{name}: {error}"))["admission_id"].is_string(), "{name}");
                    if name == "vision" {
                        let request = tokio::time::timeout(std::time::Duration::from_secs(10), received.recv())
                            .await.expect("the vision request reaches its provider").unwrap();
                        assert!(request["messages"].as_array().unwrap().iter()
                            .filter(|message| message["role"] == "user")
                            .flat_map(|message| message["content"].as_array().into_iter().flatten())
                            .any(|part| part["image_url"]["url"] == "data:image/png;base64,iVBORw0KGgo="));
                    }
                }
            }
            conn.close();
            gateway.shutdown().await.unwrap();
            server.abort();
        });
    });
}

#[test]
fn paced_deltas_respect_utf16_offsets_and_correction_boundaries() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Hermes::new();
        app.history.turns.push(hermes_engine::Turn {
            message_times: vec![],
            prompt: "question".into(), context: String::new(), model: "fixture".into(),
            attachments: vec![], entries: vec![], status: hermes_engine::Status::Running,
        });
        app.rebuild_markdown();
        let chunk = |offset, text| json!({"payload":{"offset":offset,"text":text}});
        let _ = app.gateway_update(remote::Update::Deltas(vec![chunk(0, "🌒"), chunk(1, "stale"), chunk(2, " reply")]));
        assert_eq!(app.statusbar.streamed_bytes(), "🌒 reply".len());
        let _ = app.gateway_update(remote::Update::Event(json!({"type":"message.correction","payload":{"text":"update"}})));
        let _ = app.gateway_update(remote::Update::Deltas(vec![chunk(0, "new")]));
        let entries = &app.history.turns.last().unwrap().entries;
        assert!(matches!(&entries[..], [Entry::Assistant { text: first, .. }, Entry::User { text: correction }, Entry::Assistant { text: next, .. }]
            if first == "🌒 reply" && correction == "update" && next == "new"));
    });
}

#[test]
fn the_first_remote_session_list_can_request_certificate_trust() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let origin = "https://stock-gateway.example";
        app.connections.config.mode = crate::connections::Mode::Remote;
        app.connections.config.url = origin.into();
        crate::gateway_oauth::save_stock_fixture_login(&root, origin);
        app.refresh_gateway_route();
        assert!(app.chat.is_remote() && !app.chat.connected());

        crate::tls_trust::save_pending(&root, origin, "fixture-fingerprint", b"fixture-cert").unwrap();
        let _ = app.gateway_update(remote::Update::Listed(Err(format!("TLS_CERT_REQUIRED:{origin}"))));
        assert!(app.tls_prompt.is_some());
        let _ = app.update(Message::Tls(crate::tls_prompt::Action::Accept));
        assert_eq!(crate::tls_trust::pin(&root, origin).as_deref(), Some(b"fixture-cert".as_slice()));
    });
}


#[test]
fn stock_profile_selection_keeps_sibling_connections_until_the_sign_in_changes() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _) = Hermes::new();
        let root = app.library.as_ref().unwrap().root().to_owned();
        let base = "https://cloud.example";
        let other = "https://unrelated.example";
        let stock = |origin: &str, dashboard: &str, binding: &str| remote::Route::Remote { profile: None,
            origin: origin.into(), stock_base: Some(dashboard.into()), token: String::new(),
            binding: binding.into(), tls_ca: None, tls_pin: None,
        };
        let default = stock(base, base, "first");
        let worker = stock(&format!("{base}/p/worker"), base, "first");
        let unrelated = stock(other, other, "first");
        let first = app.pooled_gateway(root.clone(), default.clone());
        app.pooled_gateway(root.clone(), worker.clone());
        let separate = app.pooled_gateway(root.clone(), unrelated.clone());
        assert!(Arc::ptr_eq(&app.pooled_gateway(root.clone(), default.clone()), &first));
        assert!(app.gateway_pool.contains_key(&worker));

        let renewed = stock(base, base, "second");
        app.pooled_gateway(root.clone(), renewed.clone());
        assert!(!app.gateway_pool.contains_key(&default));
        assert!(!app.gateway_pool.contains_key(&worker));
        let new_worker = stock(&format!("{base}/p/worker"), base, "second");
        app.pooled_gateway(root.clone(), new_worker.clone());
        let sibling = "https://another.example";
        app.pooled_gateway(root, stock(sibling, sibling, "different"));
        assert!(app.gateway_pool.contains_key(&new_worker));
        assert!(app.gateway_pool.contains_key(&renewed));

        let _ = app.update(Message::Connection(connections::Action::GatewaySignedOut(
            format!("{base}/"), Ok(()),
        )));
        assert!(!app.gateway_pool.contains_key(&new_worker));
        assert!(!app.gateway_pool.contains_key(&renewed));
        assert!(Arc::ptr_eq(&app.gateway_pool[&unrelated], &separate));
    });
}

#[test]
fn stock_chat_lists_use_local_search_and_report_errors_after_connecting() {
    use axum::{Json, Router, extract::WebSocketUpgrade, routing::{get, post}};

    crate::interaction_tests::isolated_ui_test(|| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let router = Router::new()
                    .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
                    .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                        ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                            while socket.recv().await.is_some() {}
                        })
                    }));
                axum::serve(listener, router).await.unwrap();
            });
            let (mut app, _) = Hermes::new();
            app.banner = None;
            let _ = app.gateway_update(remote::Update::Listed(Err("Local listing failed".into())));
            assert_eq!(app.banner.take().unwrap().text, "Local listing failed");

            let root = app.library.as_ref().unwrap().root().to_owned();
            gateway_oauth::save_stock_fixture_login(&root, &origin);
            app.connections.config.mode = connections::Mode::Remote;
            app.connections.config.url.clone_from(&origin);
            app.refresh_gateway_route();
            app.banner = None;
            let _ = app.gateway_update(remote::Update::Listed(Err("Remote not ready".into())));
            let _ = app.gateway_update(remote::Update::StockProfiles(Err("Profiles not ready".into())));
            assert!(app.banner.is_none());

            let connection = app.chat.connection().unwrap();
            connection.connect().await.unwrap();
            let _ = app.gateway_update(remote::Update::Listed(Err("Remote listing failed".into())));
            assert_eq!(app.banner.take().unwrap().text, "Remote listing failed");
            let _ = app.gateway_update(remote::Update::StockProfiles(Err("Profile listing failed".into())));
            assert_eq!(app.banner.take().unwrap().text, "Profile listing failed");
            let rows = json!({"sessions":[
                {"id":"title","title":"Matching KEY"},
                {"id":"preview","title":"Other","preview":"the key is here","archived":true},
                {"id":"ordinary","title":"Other"},
                {"id":"missing"}
            ]});
            app.chat.creating = true;
            app.search = " KEY ".into();
            for (filter, expected) in [
                (ArchiveFilter::Active, vec!["title"]),
                (ArchiveFilter::Archived, vec!["preview"]),
                (ArchiveFilter::All, vec!["title", "preview"]),
            ] {
                app.archive_filter = filter;
                let _ = app.gateway_update(remote::Update::Listed(Ok(rows.clone())));
                assert_eq!(app.sessions.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), expected);
            }
            app.search.clear();
            let _ = app.gateway_update(remote::Update::Listed(Ok(rows.clone())));
            assert_eq!(app.sessions.len(), 4);
            assert!(app.sessions.iter().any(|row| row.id == "missing"));

            let native = remote::Connection::new(root, remote::Route::Remote {
                profile: None,
                origin, stock_base: None, token: "native-fixture".into(),
                binding: "native".into(), tls_ca: None, tls_pin: None,
            }, Config::default());
            native.connect().await.unwrap();
            app.chat.connection = Some(native.clone());
            app.search = "unmatched".into();
            app.archive_filter = ArchiveFilter::Active;
            let _ = app.gateway_update(remote::Update::Listed(Ok(rows)));
            assert_eq!(app.sessions.len(), 4, "the native server controls its own filtering");
            native.close();
            connection.close();
            server.abort();
        });
    });
}

#[test]
fn a_listing_that_omits_the_chat_on_screen_leaves_its_row_alone() {
    use axum::{Json, Router, extract::WebSocketUpgrade, routing::{get, post}};

    crate::interaction_tests::isolated_ui_test(|| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let router = Router::new()
                    .route("/api/auth/ws-ticket", post(|| async { Json(json!({"ticket":"fixture"})) }))
                    .route("/api/ws", get(|ws: WebSocketUpgrade| async move {
                        ws.protocols(["hermes-gateway-v1"]).on_upgrade(|mut socket| async move {
                            while socket.recv().await.is_some() {}
                        })
                    }));
                axum::serve(listener, router).await.unwrap();
            });
            let (mut app, _) = Hermes::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            gateway_oauth::save_stock_fixture_login(&root, &origin);
            app.connections.config.mode = connections::Mode::Remote;
            app.connections.config.url.clone_from(&origin);
            app.refresh_gateway_route();
            let connection = app.chat.connection().unwrap();
            connection.connect().await.unwrap();

            let key = connection.route.view_key().unwrap();
            let open = remote::remote_summary(&root, &key, &json!({"id":"open-chat","title":"Open chat"})).unwrap();
            // A listing that holds another chat does not hide the row of the one being opened.
            let other = remote::remote_summary(&root, &key, &json!({"id":"other","title":"Other chat"})).unwrap();
            app.sessions = vec![other];
            app.open_gateway_chat(open);
            assert_eq!(app.sessions.iter().filter(|row| row.id == "open-chat").count(), 1,
                "opening an unlisted chat adds its row: {:?}",
                app.sessions.iter().map(|row| row.id.as_str()).collect::<Vec<_>>());
            app.chat.ready = true;
            app.search.clear();
            app.archive_filter = ArchiveFilter::Active;

            // A stored listing is a resume inventory: the chat on screen can be absent from it.
            let listing = json!({"sessions":[{"id":"other","title":"Other chat"}]});
            let _ = app.gateway_update(remote::Update::Listed(Ok(listing.clone())));
            let kept = app.sessions.iter().filter(|row| row.id == "open-chat").count();
            assert_eq!(kept, 1, "the chat on screen keeps its row: {:?}",
                app.sessions.iter().map(|row| row.id.as_str()).collect::<Vec<_>>());

            // The archive view and a search still decide what the list shows.
            app.archive_filter = ArchiveFilter::Archived;
            let _ = app.gateway_update(remote::Update::Listed(Ok(listing.clone())));
            assert_eq!(app.sessions.iter().filter(|row| row.id == "open-chat").count(), 0,
                "an unarchived chat stays out of the archived view");

            app.archive_filter = ArchiveFilter::Active;
            app.search = "nothing matches".into();
            let _ = app.gateway_update(remote::Update::Listed(Ok(listing.clone())));
            assert_eq!(app.sessions.iter().filter(|row| row.id == "open-chat").count(), 0,
                "a search decides the list");

            connection.close();
            server.abort();
        });
    });
}

#[test]
fn reply_pause_events_follow_the_gateway_and_drop_with_the_chat() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        let event = |kind: &str, payload: Value| remote::Update::Event(json!({"type": kind, "payload": payload, "execution_generation": 1}));
        let _ = app.gateway_update(event("message.complete", json!({"status": "interrupted"})));
        assert!(!app.chat.pause.active(), "a real stop is not a pause");
        let _ = app.gateway_update(event("message.complete", json!({"status": "interrupted", "paused": true})));
        assert!(app.chat.pause.active());
        let _ = app.gateway_update(event("message.start", json!({})));
        let _ = app.gateway_update(event("message.complete", json!({"status": "complete"})));
        assert!(!app.chat.pause.active(), "the continuation finished");

        app.chat.pause.completed(true, Some(1));
        app.chat.ready = false;
        let _ = app.submit_gateway_prompt("held".into(), false);
        let waiting = |app: &Hermes| app.banner.as_ref().is_some_and(|banner| banner.text.contains("Wait for the chat to connect"));
        assert!(!waiting(&app), "a paused chat holds the send");
        app.chat.pause = Default::default();
        let _ = app.submit_gateway_prompt("early".into(), false);
        assert!(waiting(&app));

        let root = app.library.as_ref().unwrap().root().to_owned();
        app.connections.config.mode = crate::connections::Mode::Remote;
        let origin = "http://127.0.0.1:1";
        app.connections.config.url = origin.into();
        crate::connections::save_test_token(&root, origin, "test-token").unwrap();
        app.refresh_gateway_route();
        let view_key = remote::Route::remote(&root, origin, "").unwrap().view_key().unwrap();
        let summary = remote::remote_summary(&root, &view_key, &json!({"id":"remote-a"})).unwrap();
        app.open_gateway_chat(summary.clone());
        app.chat.pending = Some(PendingSubmission { id: "held".into(), params: json!({}), from_composer: true });
        app.chat.pause.completed(true, Some(1));
        let _ = app.gateway_update(remote::Update::Offline("restarting".into()));
        assert!(app.chat.pending.is_some(), "a held message survives the gateway restart");
        app.chat.pause = Default::default();
        let _ = app.gateway_update(remote::Update::Offline("gone".into()));
        assert!(app.chat.pending.is_none());

        let group = hermes_library::RosterAudience::Group { group_id: "g1".into() };
        app.open_gateway_chat(summary.clone());
        app.chat.pause.completed(true, Some(1));
        app.open_remote_roster(hermes_library::SessionSummary { id: "group-chat".into(), roster_audience: Some(group.clone()), ..summary });
        assert_eq!(app.chat.roster_audience, Some(group));
        assert!(!app.chat.pause.active());
        app.chat.pause.completed(true, Some(1));
        app.close_deleted_roster();
        assert!(app.chat.roster_audience.is_none());
        assert!(!app.chat.pause.active());
    });
}

#[test]
fn a_late_completion_cannot_settle_the_next_turn() {
    crate::interaction_tests::isolated_ui_test(|| {
        let (mut app, _boot) = Hermes::new();
        app.chat.generation = 7;
        app.running = true;
        app.history.turns.push(hermes_engine::Turn { message_times: vec![],
            prompt: "next prompt".into(),
            context: String::new(),
            model: "fixture".into(),
            attachments: vec![],
            entries: vec![],
            status: hermes_engine::Status::Running,
        });
        let verdict = |generation, status, text| remote::Update::Event(json!({
            "type": "message.complete",
            "execution_generation": generation,
            "payload": { "status": status, "text": text, "error": text },
        }));
        let _ = app.gateway_update(verdict(json!(6), "error", "old turn failed"));
        assert_eq!(app.history.turns[0].status, hermes_engine::Status::Running);
        assert!(app.chat.terminal_status.is_none());

        let _ = app.gateway_update(verdict(json!(8), "complete", "a newer reply"));
        assert_eq!(app.history.turns[0].status, hermes_engine::Status::Running);
        assert_eq!(app.chat.terminal_status, Some((8, hermes_engine::Status::Complete)));

        let _ = app.gateway_update(verdict(json!(7), "complete", "HTTP 200 OK"));
        assert_eq!(app.history.turns[0].status, hermes_engine::Status::Complete);
        assert_eq!(app.chat.terminal_status, Some((8, hermes_engine::Status::Complete)));

        // Older gateways may omit the execution generation on a terminal frame.
        app.chat.generation = 9;
        let _ = app.gateway_update(verdict(Value::Null, "interrupted", ""));
        assert_eq!(app.history.turns[0].status, hermes_engine::Status::Interrupted);
        assert_eq!(app.chat.terminal_status, Some((9, hermes_engine::Status::Interrupted)));
    });
}

#[test]
fn resends_the_original_prompt_and_preserves_the_composer() {
    crate::interaction_tests::isolated_ui_test(|| {
        tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap().block_on(async {
            let (mut app, _boot) = Hermes::new();
            let root = app.library.as_ref().unwrap().root().to_owned();
            let config = Config { base_url: "http://127.0.0.1:1/v1".into(), model: "fixture".into(), api_key: String::new(), ..Default::default() };
            let gateway = hermes_gateway::Gateway::start(hermes_gateway::GatewayConfig::new(&root, config.clone())).await.unwrap();
            let origin = gateway.http_url();
            connections::save_test_token(&root, &origin, gateway.token()).unwrap();
            let route = remote::Route::remote(&root, &origin, "").unwrap();
            let connection = remote::Connection::new(root, route, config.clone());

            let created = connection.request("session.create", json!({})).await.unwrap();
            let id = created["session_id"].as_str().unwrap().to_owned();
            app.current = app.library.as_ref().unwrap().list_sessions(&SessionQuery::default()).unwrap()
                .into_iter().find(|session| session.id == id);
            assert!(app.current.is_some());
            app.config = config;
            app.chat.connection = Some(connection.clone());
            app.chat.sid = Some(id.clone());
            app.chat.ready = true;

            let prompt = "Repeat the prompt from the transcript";
            app.history.turns.push(hermes_engine::Turn { message_times: vec![],
                attachments: Vec::new(), prompt: prompt.into(), context: String::new(),
                model: "fixture".into(), entries: Vec::new(), status: hermes_engine::Status::Complete,
            });
            app.composer = text_editor::Content::with_text(prompt);
            let task = app.update(Message::Resend(app.run_id, 0));
            let pending = app.chat.pending.as_ref().expect("the transcript action submits a prompt");
            assert_eq!(pending.params["text"], prompt);
            assert!(!pending.from_composer);
            let mut admission = None;
            let mut stream = iced_runtime::task::into_stream(task).unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(10), async {
                while let Some(action) = stream.next().await {
                    if let iced_runtime::Action::Output(message) = action {
                        if let Message::Gateway(_, remote::Update::Submitted(_, result)) = &message {
                            let response = result.as_ref().expect("fixture gateway accepts the resend");
                            admission = response["admission_id"].as_str().map(str::to_owned);
                        }
                        let _ = app.update(message);
                    }
                }
            }).await.expect("transcript resend did not complete");
            assert!(!app.chat.submitting);
            assert!(app.chat.pending.is_none());
            assert_eq!(app.composer.text().trim(), prompt);
            let admission = admission.expect("the gateway acknowledges the prompt with an admission ID");
            let receipt = connection.request("prompt.receipt", json!({"session_id":id,"admission_id":admission})).await.unwrap();
            assert_eq!(receipt["admission_id"], admission);
            connection.close();
            gateway.shutdown().await.unwrap();
        });
    });
}

//! Local slash command for reviewing and approving the active PHY Identity.

use super::*;
use hermes_engine::settings::ProfileSettings;

impl Shared {
    pub(super) fn ego_available(&self) -> bool {
        stock_plugins::has_memory_plugin()
            && ProfileSettings::load(self.library.root()).is_ok_and(|settings| {
                settings.memory_ego_enabled
                    && settings.memory_provider.resolve(self.memory.active())
                        == hermes_engine::settings::MemoryProvider::Reliquary
            })
    }

    pub(super) async fn identity_command(
        self: &Arc<Self>,
        session: Arc<LiveSession>,
        peer: &Peer,
        arguments: &str,
    ) -> RpcResult {
        if !self.ego_available() {
            return Err(RpcError::new(
                4004,
                "ego_unavailable",
                "Enable Reliquary Ego for this profile.",
            ));
        }
        let ego = self
            .selected_memory()
            .await
            .ego(&self.library, &session)
            .map_err(RpcError::internal)?
            .ok_or_else(|| {
                RpcError::new(4004, "ego_unavailable", "The active PHY is unavailable.")
            })?;
        let text = arguments.trim_start();
        if text.trim().is_empty() {
            let current = tokio::task::spawn_blocking(move || ego.identity())
                .await
                .map_err(RpcError::internal)?
                .map_err(RpcError::internal)?;
            return Ok(json!({"type":"exec","output":current.unwrap_or_else(||
                "There is no active Ego Identity. Use /identity followed by the exact text to review a draft.".into())}));
        }
        let provider_key = lock(&session.config).api_key.clone();
        if text.len() > 8192
            || hermes_engine::memory_capture::contains_inline_data(text)
            || !provider_key.is_empty() && text.contains(&provider_key)
            || hermes_engine::native_memory::redact_text(text) != text
        {
            return Err(RpcError::invalid(
                "Enter a bounded Identity draft without credentials or attachments.",
            ));
        }
        let text = text.to_owned();
        let review = tokio::task::spawn_blocking(move || ego.prepare_identity(text))
            .await
            .map_err(RpcError::internal)?
            .map_err(RpcError::internal)?;
        let id = new_id();
        let timeout = CancellationToken::new();
        let session_id = lock(&session.summary).id.clone();
        {
            let mut view = lock(&session.view);
            if view.running || !view.approvals.is_empty() {
                return Err(RpcError::new(
                    4001,
                    "approval_busy",
                    "Finish the active turn or approval first.",
                ));
            }
            let payload = json!({
                "kind":"approval","prompt_id":id,"request_id":id,"execution_generation":view.generation,
                "choices":["once","deny"],"allow_session":false,"allow_permanent":false,
                "tool_name":"ego_identity","description":"Approve this exact active PHY Identity?",
                "command":review.review["text"],"identity_draft":review.review,"timeout_s":300
            });
            let stop = peer.stop.clone();
            let shutdown = self.shutdown.clone();
            let apply = review.apply;
            view.approvals.insert(
                id.clone(),
                Approval {
                    payload: payload.clone(),
                    tool: None,
                    expires_ms: chrono::Utc::now().timestamp_millis() + 300_000,
                    timeout: timeout.clone(),
                    identity: None,
                    action: ApprovalAction::Identity {
                        peer: peer.id.clone(),
                        apply: Box::new(move || {
                            ensure!(
                                !stop.is_cancelled() && !shutdown.is_cancelled(),
                                "Identity review expired"
                            );
                            apply()
                        }),
                    },
                },
            );
            self.emit_scoped_locked(
                &session, &session_id, &mut view, "approval.request", payload, EventScope::Session,
            );
        }
        let shared = self.clone();
        let disconnect = peer.stop.clone();
        self.gateway_tasks.spawn(async move {
            tokio::select! {
                _ = timeout.cancelled() => return,
                _ = disconnect.cancelled() => {},
                _ = shared.shutdown.cancelled() => {},
                _ = tokio::time::sleep(Duration::from_secs(300)) => {},
            }
            let mut view = lock(&session.view);
            if view.approvals.remove(&id).is_some() {
                shared.emit_scoped_locked(
                    &session,
                    &session_id,
                    &mut view,
                    "approval.settled",
                    json!({"prompt_id":id,"request_id":id,"status":"expired"}),
                    EventScope::Session,
                );
            }
        });
        Ok(json!({"type":"exec","output":"Review the active PHY Identity draft in Approvals."}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn review(session: &LiveSession, peer: &Peer, id: &str, applied: Arc<AtomicBool>) {
        let mut view = lock(&session.view);
        let payload = json!({"kind":"approval","prompt_id":id,"request_id":id,
            "execution_generation":view.generation,"tool_name":"ego_identity"});
        view.approvals.insert(id.into(), Approval {
            payload, tool: None, expires_ms: chrono::Utc::now().timestamp_millis() + 300_000,
            timeout: CancellationToken::new(), identity: None,
            action: ApprovalAction::Identity { peer: peer.id.clone(), apply: Box::new(move || {
                applied.store(true, Ordering::Release);
                Ok(())
            }) },
        });
    }

    #[tokio::test]
    async fn an_identity_review_outlives_a_turn_and_is_not_the_pending_tool_approval() {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, axum::Router::new().route("/v1/chat/completions", axum::routing::post(|| async {
                ([(axum::http::header::CONTENT_TYPE, "text/event-stream")],
                    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
            }))).await.unwrap();
        });
        let directory = tempfile::tempdir().unwrap();
        let gateway = Gateway::start(GatewayConfig::new(directory.path(), Config {
            kind: Default::default(),
            commandcode_env_zdr: None,
            cliproxyapi: None,
            base_url: format!("http://{address}/v1"), model: "fixture".into(), api_key: String::new(),
        })).await.unwrap();
        let peer = Peer { id: "desktop".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: true, local_native: true, provider_admin: true, verified_identity: None, member: None, principal: None, allow_unattached: false };
        let created = gateway.shared.create(&json!({"source":"gui"}), &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
        let sid = created["session_id"].as_str().unwrap().to_owned();
        let session = gateway.shared.session(&sid).await.unwrap_or_else(|e| panic!("{}", e.message));
        peer.subscribe(&session, &sid);
        let applied = Arc::new(AtomicBool::new(false));
        review(&session, &peer, "draft", applied.clone());
        let opened_at = lock(&session.view).generation;

        let before = gateway.shared.snapshot(&session, &peer, false);
        gateway.shared.submit(&json!({"session_id":sid,"text":"Carry on.","submission_id":"after-draft",
            "expected_instance_id":gateway.shared.instance_id,"expected_revision":before["revision"],
            "expected_generation":before["execution_generation"]}), &peer).await.unwrap_or_else(|e| panic!("{}", e.message));
        tokio::time::timeout(Duration::from_secs(10), async {
            while lock(&session.view).running || lock(&session.view).history.turns.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_ne!(lock(&session.view).generation, opened_at, "the turn moved the chat on");
        assert!(lock(&session.view).approvals.contains_key("draft"), "the turn did not cancel the review");

        gateway.shared.respond(&json!({"session_id":sid,"prompt_id":"draft","execution_generation":opened_at,"choice":"once"}), &peer)
            .await.unwrap_or_else(|e| panic!("{}", e.message));
        assert!(applied.load(Ordering::Acquire), "the reviewed draft is saved");

        // A client that answers "the pending approval" answers the tool, not a draft that sorts first.
        review(&session, &peer, "0-draft", Arc::new(AtomicBool::new(false)));
        let (answer, decided) = async_channel::bounded(1);
        lock(&session.view).approvals.insert("1-tool".into(), Approval {
            payload: json!({"prompt_id":"1-tool"}), tool: Some("terminal".into()),
            expires_ms: chrono::Utc::now().timestamp_millis() + 300_000, timeout: CancellationToken::new(), identity: None,
            action: ApprovalAction::Tool(answer),
        });
        let legacy = Peer { id: "legacy".into(), events: Arc::default(), stop: CancellationToken::new(), canonical: false, local_native: false, provider_admin: false, verified_identity: None, member: None, principal: None, allow_unattached: false };
        legacy.subscribe(&session, &sid);
        assert_eq!(gateway.shared.snapshot(&session, &legacy, false)["pending_approval"]["prompt_id"], "1-tool");
        let reply = gateway.shared.respond(&json!({"session_id":sid,"choice":"once"}), &legacy)
            .await.unwrap_or_else(|e| panic!("{}", e.message));
        assert_eq!(reply["resolved"], 1);
        assert_eq!(decided.try_recv(), Ok(true));
        assert!(lock(&session.view).approvals.contains_key("0-draft"));
        gateway.shutdown().await.unwrap();
        server.abort();
    }
}

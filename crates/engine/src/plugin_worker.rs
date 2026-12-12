//! Private stdio transport for an embedded Python plugin.
use crate::{inference::ProviderRoute, mcp::Stdio, plugin_inference, plugins::PluginAdmission};
use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::PathBuf, process::Stdio as Pipe, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader},
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const MAX_FRAME: usize = 2 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
/// A tool may legitimately work for a while (a download, a render) as long as a caller waits.
const TOOL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const DEADLINE_CHECK: Duration = Duration::from_secs(5);
const ABANDONED_CHECK: Duration = Duration::from_millis(250);
const MAX_REQUESTS: usize = 32;
const MAX_SERVICES: usize = 4;

tokio::task_local! { static CHAT_ROUTE: std::sync::Mutex<ProviderRoute>; }

pub(crate) async fn scope_route<F: std::future::Future>(route: ProviderRoute, future: F) -> F::Output {
    CHAT_ROUTE.scope(std::sync::Mutex::new(route), future).await
}

pub(crate) fn update_route(route: ProviderRoute) {
    let _ = CHAT_ROUTE.try_with(|current| *current.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = route);
}

#[derive(Clone)]
pub(crate) struct Worker {
    requests: mpsc::Sender<Request>,
    stop: CancellationToken,
    exited: watch::Receiver<Option<std::result::Result<(), String>>>,
    admission: Option<WorkerAdmission>,
}

#[derive(Clone)]
pub(crate) struct WorkerAdmission {
    pub(crate) plugin: PluginAdmission,
    pub(crate) retired: CancellationToken,
}

impl WorkerAdmission {
    fn check(&self) -> Result<()> {
        ensure!(!self.retired.is_cancelled(), "Plugin activation has ended");
        self.plugin.check()
    }

    async fn verify(&self) -> Result<()> {
        ensure!(!self.retired.is_cancelled(), "Plugin activation has ended");
        self.plugin.verify_for_dispatch().await?;
        ensure!(!self.retired.is_cancelled(), "Plugin activation has ended");
        Ok(())
    }
}

struct Request {
    method: String,
    chat: Option<ProviderRoute>,
    hosted_lease: Option<std::sync::Arc<crate::hosted_effects::Lease>>,
    params: Value,
    reply: oneshot::Sender<Result<Value>>,
    unloading: bool,
}

/// The worker owns this guard after accepting an effect for dispatch. Dropping the
/// exchange before a valid reply leaves the effect uncertain even on worker exit.
struct HostedReply(Option<std::sync::Arc<crate::hosted_effects::Lease>>);

impl Drop for HostedReply {
    fn drop(&mut self) {
        if let Some(lease) = &self.0 {
            lease.mark_unconfirmed();
        }
    }
}

struct Pending {
    tool: bool,
    chat: Option<ProviderRoute>,
    hosted_lease: Option<std::sync::Arc<crate::hosted_effects::Lease>>,
    /// When the host started on it. Tools start at once; other requests run one at a time in
    /// order, and those waiting must not use up their own time.
    since: Option<Instant>,
    /// Whether the plugin was told that nobody waits for this any more.
    cancelled: bool,
    // Mark the ledger before closing the reply channel and waking the caller.
    hosted_reply: HostedReply,
    reply: oneshot::Sender<Result<Value>>,
}

/// Tools whose caller has gone since the last check.
fn abandoned(pending: &mut BTreeMap<u64, Pending>) -> Vec<u64> {
    pending.iter_mut().filter(|(_, request)| request.tool && !request.cancelled && request.reply.is_closed())
        .map(|(id, request)| { request.cancelled = true; *id }).collect()
}

/// Whether the worker is stuck and has to be replaced.
fn stuck(pending: &mut BTreeMap<u64, Pending>, now: Instant) -> bool {
    if let Some(head) = pending.values_mut().find(|request| !request.tool) {
        let since = *head.since.get_or_insert(now);
        if now - since >= REQUEST_TIMEOUT {
            return true;
        }
    }
    // A tool nobody waits for any more is ended only when that interrupts no one else.
    let waiting = pending.values().any(|request| !request.reply.is_closed());
    pending.values().filter(|request| request.tool).any(|request| {
        let running = request.since.map_or(Duration::ZERO, |since| now - since);
        running >= TOOL_TIMEOUT || (!waiting && running >= REQUEST_TIMEOUT)
    })
}

impl Worker {
    pub(crate) fn start(spec: Stdio, root: PathBuf, config: Option<ProviderRoute>, admission: Option<WorkerAdmission>) -> Result<Self> {
        if let Some(admission) = &admission {
            admission.check()?;
        }
        let mut child = tokio::process::Command::new(&spec.command)
            .args(&spec.args)
            .envs(spec.env)
            .env_remove(crate::cliproxyapi::SETTINGS_ENV)
            .current_dir(spec.cwd)
            .stdin(Pipe::piped())
            .stdout(Pipe::piped())
            .stderr(Pipe::null())
            .kill_on_drop(true)
            .spawn()
            .context("Could not start the embedded Python host")?;
        let input = child.stdin.take().context("Python host input is unavailable")?;
        let output = child.stdout.take().context("Python host output is unavailable")?;
        let (requests, inbox) = mpsc::channel(MAX_REQUESTS);
        let stop = CancellationToken::new();
        let cancelled = stop.clone();
        let (exit, exited) = watch::channel(None);
        let exchange_admission = admission.clone();
        tokio::spawn(async move {
            let _ = exchange(input, output, inbox, root, config, &cancelled, exchange_admission).await;
            let exit_result = match child.try_wait() {
                Ok(Some(_)) => Ok(()),
                Ok(None) => match child.kill().await {
                    Ok(()) => child.wait().await.map(|_| ()).context("Could not confirm embedded Python host exit"),
                    Err(error) => match child.try_wait() {
                        Ok(Some(_)) => Ok(()),
                        Ok(None) => Err(error).context("Could not terminate the embedded Python host"),
                        Err(wait_error) => Err(wait_error).context("Could not confirm embedded Python host exit"),
                    },
                },
                Err(error) => Err(error).context("Could not inspect embedded Python host exit"),
            };
            cancelled.cancel();
            let result = exit_result.map_err(|error| format!("{error:#}"));
            let _ = exit.send(Some(result));
        });
        Ok(Self { requests, stop, exited, admission })
    }

    pub(crate) fn is_live(&self) -> bool {
        !self.stop.is_cancelled() && !self.requests.is_closed()
    }

    pub(crate) fn stop(&self) {
        self.stop.cancel();
    }

    pub(crate) async fn stop_and_wait(&self) -> Result<()> {
        self.stop();
        let mut exited = self.exited.clone();
        loop {
            if let Some(result) = exited.borrow().clone() {
                return result.map_err(anyhow::Error::msg);
            }
            exited.changed().await.context("Could not confirm embedded Python host exit")?;
        }
    }

    pub(crate) async fn request(&self, method: &str, params: Value) -> Result<Value> {
        self.check_admission()?;
        let response = self.send_request(method, params, false).await?;
        self.check_admission()?;
        Ok(response)
    }

    pub(crate) fn check_admission(&self) -> Result<()> {
        self.admission.as_ref().map_or(Ok(()), WorkerAdmission::check)
    }

    pub(crate) async fn unload(&self) -> Result<Value> {
        self.send_request("hermes/unload", json!({}), true).await
    }

    async fn send_request(&self, method: &str, params: Value, unloading: bool) -> Result<Value> {
        let (reply, response) = oneshot::channel();
        let chat = CHAT_ROUTE.try_with(|route| route.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()).ok();
        let request = Request {
            method: method.into(),
            chat,
            hosted_lease: crate::hosted_effects::current_lease(),
            params,
            reply,
            unloading,
        };
        // The exchange bounds the running callback and drops every reply when it stops.
        self.requests.send(request).await.map_err(|_| anyhow::anyhow!("Python host exited"))?;
        response.await.context("Python host exited before replying")?
    }
}

async fn exchange(
    mut input: impl AsyncWrite + Unpin,
    output: impl AsyncRead + Unpin,
    mut inbox: mpsc::Receiver<Request>,
    root: PathBuf,
    config: Option<ProviderRoute>,
    stop: &CancellationToken,
    admission: Option<WorkerAdmission>,
) -> Result<()> {
    let mut output = BufReader::new(output);
    let mut bytes = Vec::new();
    let mut pending = BTreeMap::<u64, Pending>::new();
    let mut next_id = 0_u64;
    let mut services = JoinSet::new();
    let mut check = tokio::time::interval(DEADLINE_CHECK);
    let mut callers = tokio::time::interval(ABANDONED_CHECK);
    loop {
        tokio::select! {
            _ = stop.cancelled() => return Ok(()),
            _ = check.tick(), if !pending.is_empty() => {
                ensure!(!stuck(&mut pending, Instant::now()), "A Python plugin callback exceeded its deadline");
            }
            _ = callers.tick(), if pending.values().any(|request| request.tool && !request.cancelled) => {
                if admission.as_ref().is_some_and(|admission| admission.check().is_err()) {
                    continue;
                }
                for id in abandoned(&mut pending) {
                    send(&mut input, json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}}), stop).await?;
                }
            }
            request = inbox.recv(), if pending.len() < MAX_REQUESTS => {
                let Some(request) = request else { return Ok(()) };
                if let Some(admission) = &admission {
                    let verify = async {
                        if request.unloading {
                            ensure_safe_unload(admission).await
                        } else {
                            admission.verify().await
                        }
                    };
                    let permitted = tokio::select! {
                        _ = stop.cancelled() => return Ok(()),
                        result = verify => result,
                    };
                    if let Err(error) = permitted {
                        let _ = request.reply.send(Err(error));
                        continue;
                    }
                }
                next_id += 1;
                let frame = json!({
                    "jsonrpc":"2.0", "id":next_id, "method":request.method, "params":request.params
                });
                // A request too large for the host fails alone; the worker and its other callers go on.
                let bytes = match encode(&frame) {
                    Ok(bytes) => bytes,
                    Err(error) => { let _ = request.reply.send(Err(error)); continue; }
                };
                if let Some(lease) = &request.hosted_lease && let Err(error) = lease.check() {
                    let _ = request.reply.send(Err(error));
                    continue;
                }
                let tool = crate::mcp::is_tool_method(&request.method);
                let effect = tool
                    || request.method == "hermes/hook"
                    || (request.method == "hermes/memory.call" && frame["params"]["method"] == "handle_tool_call");
                let hosted_reply = HostedReply(if effect { request.hosted_lease.clone() } else { None });
                pending.insert(next_id, Pending {
                    tool, chat:request.chat, hosted_lease: request.hosted_lease,
                    since:tool.then(Instant::now), cancelled:false, hosted_reply, reply:request.reply,
                });
                write(&mut input, &bytes, stop).await?;
            }
            message = receive(&mut output, &mut bytes) => {
                let Some(message) = message? else { return Ok(()) };
                if let Some(method) = message["method"].as_str() {
                    let Some(id) = message["id"].as_str().map(str::to_owned) else { continue };
                    if method != "hermes/service" || services.len() >= MAX_SERVICES {
                        send(&mut input, service_response(&id, Err(anyhow::anyhow!("Plugin service unavailable"))), stop).await?;
                        continue;
                    }
                    let profile = root.clone();
                    let service_admission = admission.clone();
                    let (chat, hosted_lease) = match message["params"].get("parent").filter(|id| !id.is_null()) {
                        Some(parent) => {
                            let Some(request) = parent.as_u64().and_then(|id| pending.get(&id)).filter(|request| !request.reply.is_closed()) else {
                                send(&mut input, service_response(&id, Err(anyhow::anyhow!("Plugin caller has ended"))), stop).await?;
                                continue;
                            };
                            (request.chat.clone().or_else(|| config.clone()), request.hosted_lease.clone())
                        }
                        None => (config.clone(), None),
                    };
                    services.spawn(async move {
                        let response = async {
                            if let Some(admission) = service_admission {
                                admission.verify().await?;
                            }
                            if let Some(lease) = hosted_lease {
                                lease.check()?;
                            }
                            plugin_inference::serve(&profile, chat.as_ref(), &message["params"]).await
                        }.await;
                        service_response(&id, response)
                    });
                } else if let Some(Pending { reply, mut hosted_reply, .. }) = message["id"].as_u64().and_then(|id| pending.remove(&id)) {
                    if crate::mcp::acknowledges_effect(&message) {
                        hosted_reply.0 = None;
                    }
                    drop(hosted_reply);
                    let result = if let Some(error) = message.get("error") {
                        Err(anyhow::anyhow!("{}", error["message"].as_str().unwrap_or("Plugin request failed")))
                    } else {
                        message.get("result").cloned().context("Missing Python host result")
                    };
                    let _ = reply.send(result);
                }
            }
            result = services.join_next(), if !services.is_empty() => {
                if let Some(Ok(response)) = result {
                    if admission.as_ref().is_some_and(|admission| admission.check().is_err()) {
                        continue;
                    }
                    // An answer too large for the host is replaced by an error the plugin can read.
                    let bytes = encode(&response).or_else(|_| encode(&service_response(
                        response["id"].as_str().unwrap_or_default(),
                        Err(anyhow::anyhow!("Plugin service result exceeds the frame limit")),
                    )))?;
                    write(&mut input, &bytes, stop).await?;
                }
            }
        }
    }
}

async fn ensure_safe_unload(admission: &WorkerAdmission) -> Result<()> {
    let plugin = admission.plugin.clone();
    let allowed = tokio::task::spawn_blocking(move || plugin.can_unload()).await?;
    ensure!(allowed, "Plugin is no longer trusted");
    Ok(())
}

fn service_response(id: &str, result: Result<Value>) -> Value {
    match result {
        Ok(value) => json!({"jsonrpc":"2.0", "id":id, "result":value}),
        Err(error) => json!({"jsonrpc":"2.0", "id":id, "error":{"code":-32000,"message":error.to_string()}}),
    }
}

/// One newline-terminated frame. The host's limit counts the newline too.
fn encode(message: &Value) -> Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(message)?;
    bytes.push(b'\n');
    ensure!(bytes.len() <= MAX_FRAME, "Python host request exceeds the frame limit");
    Ok(bytes)
}

async fn send(pipe: &mut (impl AsyncWrite + Unpin), message: Value, stop: &CancellationToken) -> Result<()> {
    write(pipe, &encode(&message)?, stop).await
}

async fn write(pipe: &mut (impl AsyncWrite + Unpin), bytes: &[u8], stop: &CancellationToken) -> Result<()> {
    tokio::select! {
        _ = stop.cancelled() => bail!("Python host stopped"),
        result = pipe.write_all(bytes) => result?,
    }
    Ok(())
}

async fn receive(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    partial: &mut Vec<u8>,
) -> Result<Option<Value>> {
    loop {
        let slice = reader.fill_buf().await?;
        if slice.is_empty() {
            return Ok(None);
        }
        let newline = slice.iter().position(|b| *b == b'\n');
        let size = newline.map_or(slice.len(), |position| position + 1);
        ensure!(partial.len() + size <= MAX_FRAME + 1, "Python host reply exceeds the frame limit");
        partial.extend_from_slice(&slice[..size]);
        reader.consume(size);
        if newline.is_some() {
            let frame = std::mem::take(partial);
            // A program the plugin runs can inherit the host's stdout. Its output is not a frame.
            if let Ok(message) = serde_json::from_slice::<Value>(&frame)
                && message["jsonrpc"] == "2.0"
            {
                return Ok(Some(message));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn a_queued_request_is_checked_when_the_worker_dispatches_it() {
        let home = tempfile::tempdir().unwrap();
        let record = crate::plugins::Installed {
            name: "missing".into(),
            enabled: true,
            ..Default::default()
        };
        let plugin = PluginAdmission::new(home.path(), &record);
        let expected = plugin.check().unwrap_err().to_string();
        let admission = WorkerAdmission { plugin, retired: CancellationToken::new() };
        let (engine_input, _plugin_input) = tokio::io::duplex(1024);
        let (_plugin_output, engine_output) = tokio::io::duplex(1024);
        let (requests, inbox) = mpsc::channel(1);
        let (reply, response) = oneshot::channel();
        requests.send(Request {
            method: "tools/list".into(),
            chat: None,
            hosted_lease: None,
            params: json!({}),
            reply,
            unloading: false,
        }).await.unwrap();
        drop(requests);

        exchange(engine_input, engine_output, inbox, home.path().into(), None,
            &CancellationToken::new(), Some(admission)).await.unwrap();
        assert_eq!(response.await.unwrap().unwrap_err().to_string(), expected);
    }

    #[test]
    fn a_frame_fits_the_host_limit_with_its_newline() {
        let sized = |length: usize| serde_json::Value::String("x".repeat(length - 2));
        assert_eq!(encode(&sized(MAX_FRAME - 1)).unwrap().len(), MAX_FRAME);
        assert!(encode(&sized(MAX_FRAME)).is_err(), "a frame one byte over the host limit is refused here");
    }

    #[tokio::test]
    async fn concurrent_plugin_callbacks_infer_with_their_calling_chat_models() {
        use axum::{Json, Router, routing::post};
        let home = tempfile::tempdir().unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let endpoint = |Json(body): Json<Value>| async move {
                Json(json!({"choices":[{"message":{"content":json!({"model": body["model"]}).to_string()}}]}))
            };
            axum::serve(listener, Router::new().route("/v1/chat/completions", post(endpoint))).await.unwrap();
        });
        let config = |model: &str| Config {base_url:base_url.clone(),model:model.into(),api_key:String::new(),kind:Default::default(),commandcode_env_zdr: None, cliproxyapi:None};
        let (engine_input, plugin_input) = tokio::io::duplex(65536);
        let (mut plugin_output, engine_output) = tokio::io::duplex(65536);
        let (requests,inbox) = mpsc::channel(MAX_REQUESTS);
        let (exit,exited) = watch::channel(None);
        let worker = Worker { requests, stop:CancellationToken::new(), exited, admission: None };
        let stop = worker.stop.clone();
        let directory = home.path().to_owned();
        let default = config("profile-default");
        let exchange = tokio::spawn(async move {
            let _exit = exit;
            exchange(engine_input,engine_output,inbox,directory,Some(ProviderRoute::new(default, None)),&stop,None).await.unwrap();
        });
        let host = tokio::spawn(async move {
            let mut lines = BufReader::new(plugin_input).lines();
            let mut parents = Vec::new();
            for _ in 0..2 {
                let call:Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                parents.push(call["id"].as_u64().unwrap());
            }
            for parent in parents.into_iter().rev() {
                let nested = json!({"jsonrpc":"2.0","id":format!("host:{parent}"),"method":"hermes/service","params":{
                    "parent":parent,"operation":"acomplete_structured","kwargs":{"instructions":"Return JSON",
                    "input":[{"type":"text","text":"check"}],"schema_name":"fixture","json_schema":{"type":"object"}}}});
                plugin_output.write_all(format!("{nested}\n").as_bytes()).await.unwrap();
                let generated:Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
                let answer = json!({"jsonrpc":"2.0","id":parent,"result":generated["result"]["parsed"]["model"]});
                plugin_output.write_all(format!("{answer}\n").as_bytes()).await.unwrap();
            }
        });
        let (one,two) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(
                scope_route(ProviderRoute::new(config("chat-one"), None),worker.request("tools/call",json!({}))),
                scope_route(ProviderRoute::new(config("chat-two"), None),worker.request("tools/call",json!({}))),
            )
        }).await.expect("both nested service calls must complete");
        assert_eq!(one.unwrap(),"chat-one");
        assert_eq!(two.unwrap(),"chat-two");
        host.await.unwrap();
        worker.stop();
        exchange.await.unwrap();
        server.abort();
    }

    #[tokio::test]
    async fn an_oversized_request_fails_alone_and_the_worker_keeps_serving() {
        let (engine_in, plugin_in) = tokio::io::duplex(64 * 1024);
        let (mut plugin_out, engine_out) = tokio::io::duplex(64 * 1024);
        let (requests, inbox) = mpsc::channel(MAX_REQUESTS);
        let stop = CancellationToken::new();
        let running = stop.clone();
        let worker = tokio::spawn(async move {
            exchange(engine_in, engine_out, inbox, PathBuf::new(), None, &running, None).await
        });
        let ask = |params: Value| {
            let requests = requests.clone();
            async move {
                let (reply, response) = oneshot::channel();
                requests.send(Request { method: "hooks/run".into(), chat:None, hosted_lease:None, params, reply, unloading: false }).await.unwrap();
                response.await.unwrap()
            }
        };
        let error = ask(json!("x".repeat(MAX_FRAME))).await.unwrap_err();
        assert!(error.to_string().contains("frame limit"), "{error:#}");
        let plugin = tokio::spawn(async move {
            let mut lines = BufReader::new(plugin_in).lines();
            let request: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
            let reply = json!({"jsonrpc":"2.0","id":request["id"],"result":request["params"]});
            plugin_out.write_all(format!("{reply}\n").as_bytes()).await.unwrap();
        });
        assert_eq!(ask(json!("small")).await.unwrap(), "small", "the next request is still answered");
        plugin.await.unwrap();
        stop.cancel();
        worker.await.unwrap().unwrap();
    }

    use super::*;
    use crate::Config;
    use fs2::FileExt;
    use std::{fs::OpenOptions, thread};

    #[tokio::test]
    async fn deadlines_follow_what_is_running_and_who_is_waiting() {
        let now = Instant::now();
        let mut pending = BTreeMap::new();
        let (reply, tool_caller) = oneshot::channel();
        pending.insert(1, Pending { tool: true, chat:None, hosted_lease:None, since: Some(now), cancelled: false, hosted_reply:HostedReply(None), reply });
        let (reply, _first) = oneshot::channel();
        pending.insert(2, Pending { tool: false, chat:None, hosted_lease:None, since: None, cancelled: false, hosted_reply:HostedReply(None), reply });
        let (reply, _second) = oneshot::channel();
        pending.insert(3, Pending { tool: false, chat:None, hosted_lease:None, since: None, cancelled: false, hosted_reply:HostedReply(None), reply });
        assert!(!stuck(&mut pending, now));
        // The second ordinary request has not started, so only the first one's time counts.
        pending.remove(&2);
        assert!(!stuck(&mut pending, now + REQUEST_TIMEOUT));
        assert!(stuck(&mut pending, now + REQUEST_TIMEOUT * 2));
        pending.remove(&3);
        // A slow tool may go on while its caller waits, and ends soon after everyone left.
        assert!(!stuck(&mut pending, now + REQUEST_TIMEOUT * 3));
        assert!(abandoned(&mut pending).is_empty());
        drop(tool_caller);
        assert_eq!(abandoned(&mut pending), [1]);
        assert!(abandoned(&mut pending).is_empty(), "told once");
        assert!(stuck(&mut pending, now + REQUEST_TIMEOUT * 3));
    }

    #[tokio::test]
    async fn stray_output_between_frames_is_skipped() {
        let (mut plugin, host) = tokio::io::duplex(256);
        plugin.write_all(b"Cloning into 'x'...\n42\n{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n").await.unwrap();
        let frame = receive(&mut BufReader::new(host), &mut Vec::new()).await.unwrap().unwrap();
        assert_eq!(frame["id"], 1);
    }

    #[tokio::test]
    async fn stop_and_wait_confirms_the_child_released_its_file_lock() {
        let directory = tempfile::tempdir().unwrap();
        let lock_path = directory.path().join("worker.lock");
        let ready_path = directory.path().join("worker.ready");
        let args = vec![
            "--exact".into(),
            "plugin_worker::tests::child_holds_file_lock_until_killed".into(),
            "--nocapture".into(),
        ];
        let worker = Worker::start(
            Stdio {
                command: std::env::current_exe().unwrap().to_string_lossy().into_owned(),
                args,
                env: vec![
                    ("HERMES_TEST_WORKER_LOCK".into(), lock_path.to_string_lossy().into_owned()),
                    ("HERMES_TEST_WORKER_READY".into(), ready_path.to_string_lossy().into_owned()),
                ],
                cwd: directory.path().to_owned(),
            },
            directory.path().to_owned(),
            None,
            None,
        )
        .unwrap();

        tokio::time::timeout(Duration::from_secs(10), async {
            while !ready_path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let probe = OpenOptions::new().read(true).write(true).open(&lock_path).unwrap();
        assert!(probe.try_lock_exclusive().is_err(), "child should still own the lock");

        worker.stop_and_wait().await.unwrap();
        probe.try_lock_exclusive().unwrap();
    }

    #[test]
    fn child_holds_file_lock_until_killed() {
        let (Ok(lock_path), Ok(ready_path)) = (
            std::env::var("HERMES_TEST_WORKER_LOCK"),
            std::env::var("HERMES_TEST_WORKER_READY"),
        ) else {
            return;
        };
        let lock = OpenOptions::new().create(true).truncate(false).read(true).write(true)
            .open(lock_path).unwrap();
        lock.lock_exclusive().unwrap();
        std::fs::write(ready_path, b"ready").unwrap();
        loop {
            thread::sleep(Duration::from_secs(60));
        }
    }
}

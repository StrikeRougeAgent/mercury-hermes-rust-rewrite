//! A disposable daemon that answers like signal-cli 0.14.10: accounts load when the event stream
//! names them, and an unlinked account keeps its open stream.
use super::*;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Query, State},
    http::StatusCode as Status,
    response::{IntoResponse, Response as Reply},
    routing::{get, post},
};
use futures_util::stream;
use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

const ACI: &str = "01234567-89ab-4def-8123-0123456789ab";
const NUMBER: &str = "+15550100";

/// Quick rechecks and retries. The silence limit stays long so a slow machine cannot trip it.
const FAST: Timing = Timing {
    request: Duration::from_secs(10),
    idle: Duration::from_secs(60),
    recheck: Duration::from_millis(60),
    retry: (Duration::from_millis(20), Duration::from_millis(80)),
};
/// Retries and rechecks only when asked, to tell a repair from the clock.
const MANUAL: Timing = Timing {
    recheck: Duration::from_secs(60),
    retry: (Duration::from_secs(60), Duration::from_secs(60)),
    ..FAST
};

#[derive(Default)]
struct Fixture {
    version: Mutex<String>,
    version_error: Mutex<bool>,
    single: Mutex<bool>,
    /// Pad the version reply to exactly this many bytes.
    reply_len: Mutex<Option<usize>>,
    /// End every stream as soon as it opens.
    drops: Mutex<bool>,
    /// Answer the event stream's address with an ordinary page.
    page: Mutex<bool>,
    /// Accounts on disk, and the ones the daemon has loaded.
    linked: Mutex<bool>,
    loaded: Mutex<bool>,
    streams: Mutex<Vec<mpsc::UnboundedSender<Bytes>>>,
    opened: AtomicUsize,
    lists: AtomicUsize,
}

type Shared = State<Arc<Fixture>>;

async fn rpc(State(daemon): Shared, Json(request): Json<Value>) -> Reply {
    let mut reply = json!({"jsonrpc":"2.0","id":request["id"]});
    if request["method"] == "listAccounts" {
        daemon.lists.fetch_add(1, Ordering::SeqCst);
    }
    match request["method"].as_str().unwrap() {
        "version" if *daemon.version_error.lock().unwrap() => {
            reply["error"] = json!({"code":-32603,"message":"temporarily unavailable"});
        }
        "version" => reply["result"] = json!({"version":*daemon.version.lock().unwrap()}),
        "listAccounts" if *daemon.single.lock().unwrap() => {
            reply["error"] = json!({"code":-32601,"message":"Method not implemented"});
        }
        "listAccounts" => {
            let mut accounts = vec![json!({"number":"+15550199","aci":Uuid::from_u128(7)})];
            if *daemon.loaded.lock().unwrap() {
                accounts.push(json!({"number":NUMBER,"aci":ACI}));
            }
            reply["result"] = json!(accounts);
        }
        other => panic!("unexpected method {other}"),
    }
    if let Some(len) = *daemon.reply_len.lock().unwrap() {
        reply["pad"] = json!("");
        reply["pad"] = json!("x".repeat(len - reply.to_string().len()));
    }
    Json(reply).into_response()
}

async fn events(State(daemon): Shared, Query(query): Query<BTreeMap<String, String>>) -> Reply {
    assert_eq!(query["account"], ACI);
    if !*daemon.linked.lock().unwrap() {
        return Status::BAD_REQUEST.into_response();
    }
    *daemon.loaded.lock().unwrap() = true;
    if *daemon.page.lock().unwrap() {
        return Json(json!({"ok":true})).into_response();
    }
    daemon.opened.fetch_add(1, Ordering::SeqCst);
    let (sender, receiver) = mpsc::unbounded_channel::<Bytes>();
    sender.send(Bytes::from_static(b":\n")).unwrap();
    if !*daemon.drops.lock().unwrap() {
        daemon.streams.lock().unwrap().push(sender);
    }
    let body = stream::unfold(receiver, |mut receiver| async {
        let chunk = receiver.recv().await?;
        Some((Ok::<_, std::io::Error>(chunk), receiver))
    });
    ([("content-type", "text/event-stream")], Body::from_stream(body)).into_response()
}

impl Fixture {
    async fn start() -> (Arc<Self>, String, Server) {
        let daemon = Arc::new(Self::default());
        *daemon.version.lock().unwrap() = "0.14.10".into();
        *daemon.linked.lock().unwrap() = true;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = serve(daemon.clone(), listener);
        (daemon, format!("http://{address}"), server)
    }

    fn say(&self, text: &'static str) {
        let streams = self.streams.lock().unwrap();
        streams.last().unwrap().send(Bytes::from_static(text.as_bytes())).unwrap();
    }

    /// Streams whose client is still connected.
    fn listening(&self) -> usize {
        self.streams.lock().unwrap().iter().filter(|stream| !stream.is_closed()).count()
    }

    fn unlink(&self) {
        *self.linked.lock().unwrap() = false;
        *self.loaded.lock().unwrap() = false;
    }
}

struct Server {
    daemon: Arc<Fixture>,
    stop: Arc<Notify>,
    task: JoinHandle<()>,
}

fn serve(daemon: Arc<Fixture>, listener: tokio::net::TcpListener) -> Server {
    let router = Router::new()
        .route("/api/v1/rpc", post(rpc))
        .route("/api/v1/events", get(events))
        .with_state(daemon.clone());
    let stop = Arc::new(Notify::new());
    let stopped = stop.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move { stopped.notified().await })
            .await
            .unwrap();
    });
    Server { daemon, stop, task }
}

impl Server {
    /// Close every connection, as a stopped daemon does. Loaded accounts are forgotten.
    async fn stop(self) {
        self.stop.notify_one();
        self.daemon.streams.lock().unwrap().clear();
        *self.daemon.loaded.lock().unwrap() = false;
        timeout(Duration::from_secs(10), self.task).await.unwrap().unwrap();
    }
}

struct Operator {
    link: Link,
    received: mpsc::Receiver<Received>,
}

fn connect(endpoint: &str, timing: Timing) -> Operator {
    let (sink, received) = mpsc::channel(16);
    let link = Link::with_timing(Device::new(endpoint, ACI).unwrap(), sink, timing).unwrap();
    Operator { link, received }
}

impl Operator {
    async fn until(&mut self, wanted: impl Fn(&Readiness) -> bool) -> Readiness {
        timeout(Duration::from_secs(10), async {
            loop {
                let state = self.link.state();
                if wanted(&state) {
                    return state;
                }
                self.link.changed().await.expect("the link is running");
            }
        })
        .await
        .unwrap_or_else(|_| panic!("still {:?}", self.link.state()))
    }

    async fn ready(&mut self) {
        self.until(|state| matches!(state, Readiness::Ready { .. })).await;
    }

    /// Read and discard the stream, so a full sink never holds the link back.
    fn drain(mut self) -> Self {
        let mut received = std::mem::replace(&mut self.received, mpsc::channel(1).1);
        tokio::spawn(async move { while received.recv().await.is_some() {} });
        self
    }

    async fn next(&mut self) -> Received {
        timeout(Duration::from_secs(10), self.received.recv()).await.unwrap().unwrap()
    }
}

#[tokio::test]
async fn each_state_is_told_apart_and_names_a_repair() {
    let vacant = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let mut operator = connect(&vacant, MANUAL);
    let state = operator.until(|state| *state != Readiness::Checking).await;
    assert_eq!(state, Readiness::DaemonUnavailable);

    type Setup = fn(&Fixture);
    let cases: [(Setup, Readiness); 6] = [
        (|_| {}, Readiness::Ready { version: "0.14.10".into() }),
        (|daemon| *daemon.version.lock().unwrap() = "0.14.9".into(), Readiness::UnsupportedVersion { found: "0.14.9".into() }),
        (|daemon| *daemon.version.lock().unwrap() = "0.15.0".into(), Readiness::UnsupportedVersion { found: "0.15.0".into() }),
        (|daemon| *daemon.single.lock().unwrap() = true, Readiness::SingleAccountDaemon),
        (|daemon| *daemon.linked.lock().unwrap() = false, Readiness::AccountMissing),
        (|daemon| *daemon.page.lock().unwrap() = true, Readiness::DaemonUnavailable),
    ];
    let mut actions = vec![Readiness::StreamInterrupted.action()];
    for (setup, expected) in cases {
        let (daemon, endpoint, _server) = Fixture::start().await;
        setup(&daemon);
        let mut operator = connect(&endpoint, MANUAL);
        assert_eq!(operator.until(|state| *state != Readiness::Checking).await, expected);
        let ready = matches!(expected, Readiness::Ready { .. });
        // An account that is not confirmed never has its messages received.
        assert_eq!(daemon.opened.load(Ordering::SeqCst), usize::from(ready), "{expected:?}");
        assert_eq!(expected.action().is_none(), ready);
        let shown = serde_json::to_string(&expected).unwrap() + expected.action().unwrap_or_default();
        assert!(!shown.contains(ACI) && !shown.contains(NUMBER));
        if !matches!(&expected, Readiness::UnsupportedVersion { found } if found == "0.15.0") {
            actions.push(expected.action());
        }
    }
    let distinct: std::collections::BTreeSet<_> = actions.iter().collect();
    assert_eq!(distinct.len(), actions.len(), "every problem has its own instruction");
    assert_eq!(Readiness::Checking.action(), None);
}

#[tokio::test]
async fn unlink_restart_and_repair_never_add_a_second_listener() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let mut operator = connect(&endpoint, FAST);
    operator.ready().await;
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (1, 1));

    // The daemon leaves the stream open when the phone removes the device.
    daemon.unlink();
    operator.until(|state| *state == Readiness::AccountMissing).await;
    *daemon.linked.lock().unwrap() = true;
    operator.ready().await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 2);

    // Asking for a repair while everything works keeps the current stream.
    for _ in 0..5 {
        operator.link.repair();
        sleep(Duration::from_millis(30)).await;
    }
    assert!(matches!(operator.link.state(), Readiness::Ready { .. }));
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (2, 1));

    server.stop().await;
    operator.until(|state| *state == Readiness::DaemonUnavailable).await;
    let address = endpoint.strip_prefix("http://").unwrap();
    let listener = tokio::net::TcpListener::bind(address).await.unwrap();
    let _server = serve(daemon.clone(), listener);
    operator.ready().await;
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (3, 1));
}

#[tokio::test]
async fn a_repair_checks_at_once_instead_of_waiting_for_the_next_retry() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    daemon.unlink();
    let mut operator = connect(&endpoint, MANUAL);
    operator.until(|state| *state == Readiness::AccountMissing).await;
    *daemon.linked.lock().unwrap() = true;
    operator.link.repair();
    operator.ready().await;

    // The same request while ready finds an account that has since gone.
    daemon.unlink();
    operator.link.repair();
    operator.until(|state| *state == Readiness::AccountMissing).await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn bytes_arrive_in_order_and_a_new_stream_is_marked() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let mut operator = connect(&endpoint, FAST);
    assert_eq!(operator.next().await, Received::Opened);
    assert_eq!(operator.next().await, Received::Bytes(b":\n".to_vec()));
    daemon.say("id:1\n");
    assert_eq!(operator.next().await, Received::Bytes(b"id:1\n".to_vec()));
    daemon.say("data:{}\n\n");
    assert_eq!(operator.next().await, Received::Bytes(b"data:{}\n\n".to_vec()));
    // A daemon that ends the stream halfway through an event.
    daemon.say("id:2\n");
    daemon.streams.lock().unwrap().clear();
    assert_eq!(operator.next().await, Received::Bytes(b"id:2\n".to_vec()));
    assert_eq!(operator.next().await, Received::Opened);
    operator.ready().await;
    assert_eq!(daemon.listening(), 1);
}

#[tokio::test]
async fn a_silent_stream_is_interrupted_and_reopened() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let silent = Timing { idle: Duration::from_millis(300), recheck: Duration::from_secs(60), ..FAST };
    let mut operator = connect(&endpoint, silent);
    operator.ready().await;
    // No keepalive follows, while the daemon still answers everything else.
    operator.until(|state| *state == Readiness::StreamInterrupted).await;
    operator.ready().await;
    assert!(daemon.opened.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn closing_the_link_or_its_sink_stops_listening() {
    for close_sink in [false, true] {
        let (daemon, endpoint, _server) = Fixture::start().await;
        let mut operator = connect(&endpoint, MANUAL);
        operator.ready().await;
        let Operator { mut link, received } = operator;
        if close_sink {
            drop(received);
            timeout(Duration::from_secs(10), async { while link.changed().await.is_some() {} })
                .await
                .expect("the link ends with its sink");
        } else {
            drop(link);
        }
        timeout(Duration::from_secs(10), async {
            while daemon.listening() > 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the stream closes");
    }
}

#[tokio::test]
async fn a_failed_rpc_check_recovers_without_replacing_the_receive_stream() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let mut operator = connect(&endpoint, MANUAL);
    operator.ready().await;
    assert_eq!(operator.next().await, Received::Opened);
    assert_eq!(operator.next().await, Received::Bytes(b":\n".to_vec()));

    *daemon.reply_len.lock().unwrap() = Some(MAX_REPLY + 1);
    operator.link.repair();
    operator.until(|state| *state == Readiness::DaemonUnavailable).await;
    daemon.say(": still connected\n");
    assert_eq!(operator.next().await, Received::Bytes(b": still connected\n".to_vec()));

    *daemon.reply_len.lock().unwrap() = None;
    *daemon.version.lock().unwrap() = "0.14.11".into();
    operator.link.repair();
    operator.ready().await;
    assert_eq!(operator.link.state(), Readiness::Ready { version: "0.14.11".into() });
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (1, 1));

    *daemon.version_error.lock().unwrap() = true;
    operator.link.repair();
    operator.until(|state| *state == Readiness::DaemonUnavailable).await;
    daemon.say(": version check failed\n");
    assert_eq!(operator.next().await, Received::Bytes(b": version check failed\n".to_vec()));
    *daemon.version_error.lock().unwrap() = false;
    operator.link.repair();
    operator.ready().await;

    *daemon.version.lock().unwrap() = "0.14.9".into();
    operator.link.repair();
    operator.until(|state| matches!(state, Readiness::UnsupportedVersion { .. })).await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_open_stream_is_rechecked_at_its_interval_and_once_per_repair() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let mut operator = connect(&endpoint, MANUAL);
    operator.ready().await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(daemon.lists.load(Ordering::SeqCst), 2, "one listing on each side of opening the stream");
    operator.link.repair();
    sleep(Duration::from_millis(300)).await;
    assert_eq!(daemon.lists.load(Ordering::SeqCst), 3);

    let (daemon, endpoint, _server) = Fixture::start().await;
    let mut operator = connect(&endpoint, FAST);
    operator.ready().await;
    timeout(Duration::from_secs(10), async {
        while daemon.lists.load(Ordering::SeqCst) < 5 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("rechecks repeat");
}

#[tokio::test]
async fn a_stream_that_keeps_dropping_backs_off_and_one_that_lasted_retries_soon() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    *daemon.drops.lock().unwrap() = true;
    let slowing = Timing { retry: (Duration::from_millis(10), Duration::from_secs(30)), ..FAST };
    let _operator = connect(&endpoint, slowing).drain();
    sleep(Duration::from_millis(1500)).await;
    // Each wait is at least half of 10, 20, 40, 80, 160, 320, 640 and 1280 ms.
    let opened = daemon.opened.load(Ordering::SeqCst);
    assert!((2..=9).contains(&opened), "{opened} streams");

    // Grow the delay to its limit, then let one stream last that long.
    let limit = Duration::from_secs(2);
    let (daemon, endpoint, _server) = Fixture::start().await;
    *daemon.drops.lock().unwrap() = true;
    let mut operator = connect(&endpoint, Timing { retry: (Duration::from_millis(10), limit), ..FAST }).drain();
    timeout(Duration::from_secs(30), async {
        while daemon.opened.load(Ordering::SeqCst) < 9 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retries continue");
    *daemon.drops.lock().unwrap() = false;
    operator.ready().await;
    timeout(Duration::from_secs(30), async {
        while daemon.listening() == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a lasting stream opens");
    sleep(limit + Duration::from_millis(100)).await;
    let before = daemon.opened.load(Ordering::SeqCst);
    daemon.streams.lock().unwrap().clear();
    let ended = Instant::now();
    while daemon.opened.load(Ordering::SeqCst) == before {
        assert!(ended.elapsed() < limit / 2, "a lasting stream resets the delay");
        sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn an_oversized_reply_is_not_read_as_a_ready_daemon() {
    // 256 KiB written out, so the test does not move with the constant.
    for (len, ready) in [(262_144, true), (262_145, false)] {
        let (daemon, endpoint, _server) = Fixture::start().await;
        *daemon.reply_len.lock().unwrap() = Some(len);
        let mut operator = connect(&endpoint, MANUAL);
        let state = operator.until(|state| *state != Readiness::Checking).await;
        assert_eq!(matches!(state, Readiness::Ready { .. }), ready, "{len}: {state:?}");
        assert_eq!(state == Readiness::DaemonUnavailable, !ready);
    }
}

#[test]
fn a_device_is_a_loopback_daemon_and_a_service_id() {
    for endpoint in ["http://127.0.0.1:8080", "http://localhost:8080/", "http://[::1]:8080"] {
        assert!(Device::new(endpoint, ACI).is_ok(), "{endpoint}");
    }
    for endpoint in [
        "https://127.0.0.1:8080",
        "http://192.168.1.5:8080",
        "http://signal.example:8080",
        "http://localhost.example:8080",
        "http://127.0.0.1:8080/api",
        "http://127.0.0.1:8080/?account=1",
        "http://127.0.0.1:8080/#here",
        "http://user@127.0.0.1:8080",
        "http://:secret@127.0.0.1:8080",
        "not an address",
    ] {
        assert!(Device::new(endpoint, ACI).is_err(), "{endpoint}");
    }
    for aci in ["", NUMBER, "00000000-0000-0000-0000-000000000000"] {
        assert!(Device::new("http://127.0.0.1:8080", aci).is_err(), "{aci}");
    }
    let shown = format!("{:?}", Device::new("http://127.0.0.1:8080", ACI).unwrap());
    assert!(shown.contains("127.0.0.1:8080") && !shown.contains(ACI));
}

#[test]
fn only_the_checked_release_series_is_supported() {
    for version in ["0.14.10", "0.14.11", "0.14.100"] {
        assert!(supported(version), "{version}");
    }
    for version in ["", "0.14.9", "0.14", "0.14.10-SNAPSHOT", "0.15.10", "1.0.0", "10.14.10", "0.14.+10", "0.14.15555550100", "0.14.10.1"] {
        assert!(!supported(version), "{version}");
    }
    assert_eq!(printable("0.13.24"), "0.13.24");
    assert_eq!(printable("99.99.999"), "99.99.999");
    for text in ["", "\u{202e}", "<b>1</b>", "0.14", "..", "+15555550100", "555.555.0100", "100.1.1", "1.100.1", "1.1.1000", ACI] {
        assert_eq!(printable(text), "unknown", "{text}");
    }
}

#[tokio::test]
async fn a_status_never_repeats_an_account_the_daemon_puts_in_its_version() {
    for leak in ["+15555550100", "555.555.0100", "0.14.15555550100", ACI] {
        let (daemon, endpoint, _server) = Fixture::start().await;
        *daemon.version.lock().unwrap() = leak.into();
        let mut operator = connect(&endpoint, MANUAL);
        let state = operator.until(|state| *state != Readiness::Checking).await;
        let shown = serde_json::to_string(&state).unwrap();
        assert_eq!(shown, r#"{"state":"unsupported_version","found":"unknown"}"#, "{leak}");
    }
}

#[tokio::test]
async fn a_full_sink_delays_neither_the_account_check_nor_a_repair() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let (sink, received) = mpsc::channel(1);
    let link = Link::with_timing(Device::new(&endpoint, ACI).unwrap(), sink, MANUAL).unwrap();
    let mut operator = Operator { link, received };
    operator.ready().await;
    // The mark fills the sink, so the first keepalive has nowhere to go and nobody reads.
    timeout(Duration::from_secs(10), async {
        while operator.received.is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the stream is marked");
    sleep(Duration::from_millis(100)).await;

    daemon.unlink();
    operator.link.repair();
    operator.until(|state| *state == Readiness::AccountMissing).await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 1, "no second stream");

    *daemon.linked.lock().unwrap() = true;
    operator.link.repair();
    operator.ready().await;
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (2, 1));
    // What the first stream had already delivered still arrives, before the second one's mark.
    for _ in 0..2 {
        assert_eq!(operator.next().await, Received::Opened);
        assert_eq!(operator.next().await, Received::Bytes(b":\n".to_vec()));
    }
}

#[tokio::test]
async fn what_a_lost_stream_left_behind_is_delivered_while_disconnected() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let (sink, received) = mpsc::channel(1);
    let link = Link::with_timing(Device::new(&endpoint, ACI).unwrap(), sink, MANUAL).unwrap();
    let mut operator = Operator { link, received };
    operator.ready().await;
    sleep(Duration::from_millis(100)).await;
    daemon.unlink();
    operator.link.repair();
    operator.until(|state| *state == Readiness::AccountMissing).await;
    assert_eq!(operator.next().await, Received::Opened);
    assert_eq!(operator.next().await, Received::Bytes(b":\n".to_vec()));
    assert_eq!(operator.link.state(), Readiness::AccountMissing);
}

#[test]
fn retries_spread_between_half_and_the_whole_delay() {
    let delay = Duration::from_secs(8);
    let waits: std::collections::BTreeSet<_> = (0..64).map(|_| jittered(delay)).collect();
    assert!(waits.iter().all(|wait| (delay / 2..=delay).contains(wait)));
    assert!(waits.len() > 1);
}

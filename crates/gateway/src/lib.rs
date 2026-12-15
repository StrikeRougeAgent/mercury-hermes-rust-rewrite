//! Authenticated loopback WebSocket gateway for the native Rust engine.
//!
//! This is a documented subset of the upstream legacy and `hermes-gateway-v1` wires,
//! not an implementation of the entire upstream dashboard or session authority.

pub mod client;
pub mod messaging;
pub mod owner;
pub mod replay;
pub mod stock_plugins;
mod memory_capture;
mod memory_move;
mod profile_memory;
mod governed_memory;
mod python_history;
mod python_memory;
mod slash_commands;
mod native_commands;
mod native_command_runner;
mod cpa_status;
mod ego_commands;
mod methods;
mod permissions;
mod peer_routes;
pub use permissions::{SessionGrant, SessionOperation};
pub use peer_routes::{HostedRoomLease, PeerIdentity, SessionRoute};
use permissions::{EffectActor, EffectIdentity, Principal, Refusal};
mod provider;
mod provider_catalog;
mod skill_commands;
mod skill_consolidation;
mod skill_curator;
mod skill_reviews;
mod tls;

pub use tls::TlsConfig;

mod auth;
mod http_runs;
mod rest;
mod run_projection;
mod teams;
mod roster_sessions;
mod shell_exec;
mod workspace_recovery;
mod transcript_page;
mod tool_preview;
mod upload;
mod webhooks;
mod terminal;
mod archived_tools;
mod authority;
mod plugin_updates;
mod scheduler;
mod session_stats;
mod session_loop;
mod catalog;
mod drain;
mod host;
mod shutdown_bound;
mod readiness;
mod storage_notice;
mod status_report;
pub use status_report::capture_report_environment;
mod socket_events;
mod turn_control;
mod client_hello;
mod worker_executions;
use authority::{Authority, Receipt};
pub use host::GatewayHost;
use shutdown_bound::{
    SHUTDOWN_PHASE_TIMEOUT, ShutdownFuture, await_profile_released, await_shutdown_group,
    await_shutdown_phase, await_shutdown_task,
};
mod telegram_host;
use mercury_engine::{
    Attachment, ConversationWriter,
    memory_capture::{CaptureBinding, PendingMemoryCapture},
    models::{GenerationOptions, NativeRoute},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    extract::{
        ConnectInfo, Query, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::{Sink, SinkExt, StreamExt};
use mercury_engine::{CancellationToken, Config, Entry, Event, History, Session, Status};
use mercury_library::{Library, SessionSummary};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    fs::{self, File},
    io::Write,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, OnceLock,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tempfile::NamedTempFile;
use tokio::{
    net::TcpListener,
    sync::{Mutex, RwLock, mpsc, OwnedRwLockReadGuard, OwnedRwLockWriteGuard},
    task::JoinHandle,
};
use uuid::Uuid;

const PROTOCOL: &str = "hermes-gateway-v1";
const RUNTIME_CAPABILITIES: &[&str] = &["session-authority-v1", "rust-engine-subset-v1", "event-replay-v1", "session-recovery-v1"];
const TICKET_PREFIX: &str = "hermes-gateway-ticket.";
const TICKET_TTL: Duration = Duration::from_secs(30);
const MAX_SESSIONS: usize = 64;
const MAX_CONNECTIONS: usize = 32;
const MAX_REPLAY_EVENTS: usize = 512;
const MAX_REPLAY_BYTES: usize = 524_288;
const MAX_PROMPT_BYTES: usize = mercury_engine::MAX_PROMPT_BYTES;

/// Methods implemented by this crate. Other methods return JSON-RPC -32601.
pub const METHODS: &[&str] = &[
    "ping",
    "gateway.ping",
    "rpc.discover",
    "runtime.describe",
    "gateway.capabilities",
    "client.capabilities",
    "client.hello",
    "session.create",
    "session.route",
    "session.handoff",
    "room.handoff",
    "peer.submit",
    "peer.result",
    "session.resume",
    "session.activate",
    "session.branch",
    "session.branch_whole",
    "session.list",
    "session.active_list",
    "session.history",
    "session.info",
    "session.status",
    "session.export",
    "session.transcript",
    "session.stats",
    "session.events.since",
    "session.events.stats",
    "session.interrupt",
    "session.close",
    "session.detach",
    "session.account_usage",
    "session.title",
    "session.mutate",
    "session.cwd.set",
    "session.rewind.preview",
    "cron.chat",
    "cron.trigger",
    "prompt.submit",
    "prompt.background",
    "prompt.receipt",
    "prompt.cancel",
    "prompt.replace_queued",
    "session.steer",
    "session.redirect",
    "clarify.respond",
    "request.answer",
    "session.control",
    "session.control.read",
    "catalog.session.set",
    "catalog.session.move",
    "catalog.session.move_pin",
    "catalog.session.delete",
    "catalog.bot.delete",
    "catalog.archive_inactive",
    "plugins.memory.sync",
    "plugins.memory.archive_search",
    "commands.catalog",
    "slash.exec",
    "memory.providers",
    "memory.provider.set",
    "provider.get",
    "provider.set",
    "provider.usage",
    "process.list",
    "process.kill",
    "process.stop",
    "delegation.list",
    "delegation.cancel",
    "prompt.resolve_unknown",
    "prompt.resume_parked",
    "prompt.resume_queue",
    "prompt.steer_queued",
    "file.attach",
    "shell.exec",
    "approval.pending",
    "approval.received",
    "approval.respond",
    "telegram.status",
    "telegram.connect",
    "telegram.disconnect",
    "telegram.send",
    "telegram.resolve_delivery",
    "messaging.status",
    "messaging.resolve_delivery",
    "messaging.restore_route",
    "messaging.bind_conversation",
    "messaging.bind_provisioned_destination",
    "messaging.wake_target",
    "messaging.send",
    "messaging.profile.settings",
    "messaging.profile.enrollment_begin",
    "messaging.profile.enrollment_complete",
    "messaging.profile.enable",
    "messaging.profile.policy",
    "messaging.profile.pair",
    "messaging.profile.pending_pairings",
    "messaging.profile.unpair",
];

// Keep discovery and the default-build inventory on the same compiled registrations.
fn static_methods() -> impl Iterator<Item = &'static str> {
    METHODS.iter()
        .chain(methods::METHODS)
        .chain(teams::METHODS)
        .chain(roster_sessions::METHODS)
        .chain(governed_memory::METHODS)
        .copied()
}

#[cfg(all(test, feature = "reliquary"))]
mod gateway_inventory;

/// Gateway settings. The provider key stays in memory and is never sent to clients.
pub struct GatewayConfig {
    pub bind: SocketAddr,
    pub library_root: PathBuf,
    /// Empty generates a random 256-bit token. Supply a saved token for native clients.
    pub token: String,
    /// Explicit opt-in to serve non-loopback peers. A remote credential is required.
    pub allow_remote: bool,
    /// TLS certificate and key. Required for every non-loopback bind.
    pub tls: Option<TlsConfig>,
    pub provider: Config,
    /// Enables hosted-room execution for callers with native or hosted-peer authority.
    pub hosted_rooms: bool,
    pub adapters: Vec<messaging::AdapterConfig>,
    pub stock_adapters: Vec<messaging::StockAdapter>,
    pub teams_plugin: Option<stock_plugins::TeamsPlugin>,
    pub messaging_audio: Option<Arc<dyn messaging::AudioService>>,
    #[cfg(any(test, feature = "test-support"))]
    telegram_transport: Option<Arc<dyn mercury_telegram::Transport>>,
    #[cfg(test)]
    oauth_fixture: Option<String>,
}

impl GatewayConfig {
    pub fn new(library_root: impl Into<PathBuf>, provider: Config) -> Self {
        Self {
            bind: ([127, 0, 0, 1], 0).into(),
            library_root: library_root.into(),
            token: String::new(),
            allow_remote: false,
            tls: None,
            provider,
            hosted_rooms: false,
            adapters: Vec::new(),
            stock_adapters: Vec::new(),
            teams_plugin: None,
            messaging_audio: None,
            #[cfg(any(test, feature = "test-support"))]
            telegram_transport: None,
            #[cfg(test)]
            oauth_fixture: None,
        }
    }
}

pub struct Gateway;

/// A running listener. Drop cancels its listener and active turns.
pub struct RunningGateway {
    address: SocketAddr,
    tls: bool,
    shared: Arc<Shared>,
    task: Option<JoinHandle<Result<()>>>,
    scheduler_task: Option<JoinHandle<()>>,
    services_task: Option<JoinHandle<()>>,
    profile_released: CancellationToken,
}

impl RunningGateway {
    pub fn address(&self) -> SocketAddr {
        self.address
    }
    pub fn token(&self) -> &str {
        &self.shared.token
    }
    pub fn http_url(&self) -> String {
        format!("{}://{}", if self.tls { "https" } else { "http" }, self.address)
    }
    pub fn websocket_url(&self) -> String {
        format!("{}://{}/api/ws", if self.tls { "wss" } else { "ws" }, self.address)
    }
    pub async fn configure_adapter(&self, config: messaging::AdapterConfig) -> Result<()> {
        self.shared.messaging.configure(&self.shared, config).await
    }
    pub async fn set_adapter_policy(&self, name: &str, policy: messaging::AccessPolicy) -> Result<()> {
        self.shared.messaging.policy(name, policy).await
    }
    pub async fn stop_adapter(&self, name: &str) -> bool {
        self.shared.messaging.stop(name).await
    }
    pub async fn adapter_settings(&self) -> Result<Vec<messaging::ConnectionSettings>> {
        self.shared.messaging.settings().await
    }
    pub async fn begin_adapter_enrollment(&self, name: &str, ttl: Duration) -> Result<messaging::EnrollmentLease> {
        self.shared.messaging.begin_enrollment(name, ttl.as_millis().try_into()?).await
    }
    pub async fn complete_adapter_enrollment(
        &self, name: &str, lease: &str, credential: messaging::EnrollmentCredential,
    ) -> Result<()> {
        self.shared.messaging.complete_enrollment(&self.shared, name, lease, credential).await
    }
    pub async fn enable_adapter(&self, name: &str, enabled: bool) -> Result<()> {
        self.shared.messaging.enable(&self.shared, name, enabled).await
    }
    pub async fn bind_adapter_receiver(&self, receiver: &str, names: &[String]) -> Result<messaging::SharedReceiver> {
        self.shared.messaging.bind_receiver(self.shared.library.root(), receiver, names).await
    }
    pub async fn messaging_status(&self) -> Result<Value> {
        self.shared.messaging.status(&self.shared.profile_id).await
    }
    pub async fn resolve_delivery(
        &self, connection: String, delivery: String, part: u32, attempt: u32,
        resolution: messaging::DeliveryResolution,
    ) -> Result<bool> {
        self.shared.messaging.resolve(connection, delivery, part, attempt, resolution).await
    }
    pub async fn bind_messaging_conversation(&self, destination: &str, binding: &str) -> Result<()> {
        self.shared.messaging.bind_conversation(destination,binding).await
    }
    pub async fn bind_messaging_provisioned_destination(
        &self,
        connection: &str,
        delivery: &str,
        part: u32,
        attempt: u32,
    ) -> Result<String> {
        self.shared.messaging.bind_provisioned_destination(
            self.shared.library.root(), connection, delivery, part, attempt,
        ).await
    }
    pub async fn set_messaging_wake_target(&self, connection: &str, target: messaging::WakeTarget) -> Result<()> {
        self.shared.messaging.set_wake_target(connection,target).await
    }
    pub fn send_messaging_notification(&self, route: &str, request: &str, text: String) -> Result<String> {
        let _operation = self.shared.admit_operation().map_err(|error| anyhow::Error::msg(error.message))?;
        self.shared.messaging.manual_notification(route,request,text)
    }
    /// Publish a committed native reply with its source and audience retained.
    pub fn publish_messaging_result(&self, source: &str, route: &str, request: &str) -> Result<String> {
        let _operation = self.shared.admit_operation().map_err(|error| anyhow::Error::msg(error.message))?;
        self.shared.messaging.attributed_result(source, route, request)
    }
    pub async fn restore_messaging_route(&self, route: String) -> Result<bool> {
        self.shared.messaging.restore_route(route).await
    }
    /// Stop the gateway immediately and wait for its profile lock to be released.
    /// Fails when the profile was not released within the phase bound, so a
    /// caller never reads success while other clones still hold the lock.
    pub async fn shutdown(mut self) -> Result<()> {
        self.shared.stop_now();
        if let Some(mut task) = self.scheduler_task.take() {
            if let Err(error) = await_shutdown_task(
                "scheduler",
                "Scheduler task stopped unexpectedly",
                &mut task,
            )
            .await
            {
                eprintln!("gateway shutdown phase scheduler task failed: {error:#}");
            }
        }
        let listener_result = match self.task.take() {
            Some(mut task) => {
                match await_shutdown_task(
                    "listener",
                    "Gateway task stopped unexpectedly",
                    &mut task,
                )
                .await
                {
                    Ok(Some(result)) => result,
                    Ok(None) => Ok(()),
                    Err(error) => Err(error),
                }
            }
            None => Ok(()),
        };
        // On timeout the services task is aborted (see `stop_turns`):
        // futures drop at their await points, so processes a turn
        // itself spawned (shell capture, cron scripts) are killed on
        // drop. Plugin workers and MCP stdio servers are runtime-owned:
        // they survive a turn abort and die at plugins close or
        // process exit. Effects a turn already performed outside the
        // process are not undone.
        let services_result = match self.services_task.take() {
            Some(mut task) => {
                match await_shutdown_task(
                    "services",
                    "Profile services stopped unexpectedly",
                    &mut task,
                )
                .await
                {
                    Ok(_) => Ok(()),
                    Err(error) => Err(error),
                }
            }
            None => Ok(()),
        };
        // Closing HTTP connections can still hold the router state after the listener finishes.
        let profile_released = self.profile_released.clone();
        let shared_weak = Arc::downgrade(&self.shared);
        drop(self);
        let released = await_profile_released(&profile_released, || {
            shared_weak
                .upgrade()
                .map_or(0, |shared| Arc::strong_count(&shared).saturating_sub(1))
        })
        .await;
        let result = listener_result.and(services_result);
        match result {
            Err(error) => Err(error),
            Ok(()) if released => Ok(()),
            Ok(()) => Err(anyhow::anyhow!(
                "gateway profile was not released within {SHUTDOWN_PHASE_TIMEOUT:?}; \
                 other Shared clones still hold the profile lock"
            )),
        }
    }
}

impl Drop for RunningGateway {
    fn drop(&mut self) {
        self.shared.stop_now();
    }
}

impl Gateway {
    pub async fn start(config: GatewayConfig) -> Result<RunningGateway> {
        fs::create_dir_all(&config.library_root)?;
        let lock = owner::try_profile_lock(&config.library_root)?.context("An owner is running for this profile")?;
        let name = mercury_library::profiles::name_for_home(&config.library_root).to_owned();
        Self::start_profile(config, "default".into(), name, lock).await
    }
    async fn start_profile(
        config: GatewayConfig,
        profile_id: String,
        profile_name: String,
        owner_lock: owner::ProfileLock,
    ) -> Result<RunningGateway> {
        ensure!(
            config.bind.ip().is_loopback() || config.allow_remote,
            "The Rust gateway only binds to a loopback address unless remote mode is explicitly enabled"
        );
        ensure!(
            config.bind.ip().is_loopback() || config.tls.is_some(),
            "Remote mode requires TLS: pass --tls-cert and --tls-key"
        );
        let tls_config = match config.tls.as_ref() {
            Some(tls) => Some(tls::config(tls).await?),
            None => None,
        };
        let listener = bind_gateway(config.bind, &config.library_root).await?;
        let bound = listener.local_addr()?;
        let (mut runtime, router) = Self::build_profile(
            config, profile_id, profile_name, owner_lock, bound, String::new(),
        ).await?;
        let stop = runtime.shared.shutdown.clone();
        runtime.task = Some(tokio::spawn(async move {
            let _cancel_profile = stop.clone().drop_guard();
            match tls_config {
                Some(tls) => {
                    let handle: axum_server::Handle<SocketAddr> = axum_server::Handle::new();
                    let shutdown = handle.clone();
                    let stop = stop.clone();
                    tokio::spawn(async move {
                        stop.cancelled().await;
                        shutdown.graceful_shutdown(Some(Duration::from_secs(5)));
                    });
                    match listener.into_std().and_then(|listener| {
                        axum_server::tls_rustls::from_tcp_rustls(listener, tls)
                    }) {
                        Ok(server) => {
                            server
                                .handle(handle)
                                .serve(router.into_make_service_with_connect_info::<SocketAddr>())
                                .await
                        }
                        Err(error) => Err(error),
                    }
                }
                None => {
                    axum::serve(
                        listener,
                        router.into_make_service_with_connect_info::<SocketAddr>(),
                    )
                    .with_graceful_shutdown(stop.cancelled_owned())
                    .await
                }
            }
            .context("Gateway listener failed")
        }));
        Ok(runtime)
    }

    async fn build_profile(
        mut config: GatewayConfig,
        profile_id: String,
        profile_name: String,
        owner_lock: owner::ProfileLock,
        bound: SocketAddr,
        mount: String,
    ) -> Result<(RunningGateway, Router)> {
        ensure!(mount.is_empty() || (!config.allow_remote && config.tls.is_none()),
            "Hosted profiles use the shared loopback listener");
        let tls_enabled = config.tls.is_some();
        if config.token.is_empty() {
            config.token = format!("{}{}", new_id(), new_id());
        }
        ensure!(
            config.token.len() >= 32
                && config.token.len() <= 512
                && config.token.bytes().all(|b| b.is_ascii_graphic()),
            "Gateway token must be 32-512 printable ASCII characters without spaces"
        );
        let mut names = std::collections::HashSet::new();
        for adapter in &config.adapters {
            messaging::Host::validate(adapter)?;
            ensure!(names.insert(adapter.name.clone()), "Duplicate messaging connection name");
        }
        let library = Library::open(&config.library_root)?;
        let saved_provider = if config.allow_remote {
            provider::load(library.root())?
        } else {
            None
        };
        let provider_source = if saved_provider.is_some() {
            provider::Source::Profile
        } else {
            provider::Source::Environment
        };
        let (provider_config, provider_route) =
            saved_provider.unwrap_or_else(|| (config.provider.clone(), Default::default()));
        let messaging = messaging::Host::open(library.root(), config.messaging_audio, config.stock_adapters)?;
        let scheduler_store = mercury_engine::cron::Store::open_gateway(library.root())?;
        // A wildcard bind serves remote peers, but the local control plane and
        // native clients still address loopback.
        let address = if bound.ip().is_unspecified() {
            let ip = if bound.is_ipv4() {
                IpAddr::V4(Ipv4Addr::LOCALHOST)
            } else {
                IpAddr::V6(Ipv6Addr::LOCALHOST)
            };
            SocketAddr::new(ip, bound.port())
        } else {
            bound
        };
        let mut auth = auth::Auth::load(
            library.root(),
            &config.token,
            address,
            config.allow_remote,
            config.teams_plugin,
            #[cfg(test)]
            config.oauth_fixture.as_deref(),
        )?;
        if !mount.is_empty() {
            auth.use_local_origin();
        }
        ensure!(
            bound.ip().is_loopback() || auth.has_remote_credential(),
            "Remote mode requires MERCURY_DASHBOARD_SESSION_TOKEN or dashboard basic-auth credentials"
        );
        let shutdown = CancellationToken::new();
        let profile_released = CancellationToken::new();
        #[cfg(not(any(test, feature = "test-support")))]
        let telegram = telegram_host::Host::new(library.root(), shutdown.clone());
        #[cfg(any(test, feature = "test-support"))]
        let telegram = match config.telegram_transport.take() {
            Some(transport) => telegram_host::Host::with_transport(library.root(), shutdown.clone(), transport),
            None => telegram_host::Host::new(library.root(), shutdown.clone()),
        };
        let authority_epoch = owner::advance_authority_epoch(library.root())?;
        let provider = Arc::new(StdMutex::new(provider::ProviderState {
            config: provider_config.clone(),
            route: provider_route,
            source: provider_source,
        }));
        let shared = Arc::new(Shared {
            _owner_lock: owner_lock,
            _signal_profile_release: profile_released.clone().drop_guard(),
            authority_epoch,
            hosted_rooms: config.hosted_rooms,
            profile_id,
            memory: profile_memory::NativeSlot::new(library.clone(), &profile_name, provider.clone()),
            plugins: mercury_engine::plugins::PluginRuntime::for_profile(
                library.root().to_owned(), profile_name.clone(), Some(provider_config),
            ),
            other_plugin_profiles: Mutex::new(HashMap::new()),
            python_memory: python_memory::PythonSlot::default(),
            profile_name,
            memory_task: StdMutex::new(None),
            library,
            provider,
            token: config.token,
            address,
            listen: bound,
            mount,
            tls: tls_enabled,
            epoch: new_id(),
            instance_id: new_id(),
            shutdown,
            admission_paused: CancellationToken::new(),
            drain_deadline: OnceLock::new(),
            admitted_operations: tokio_util::task::TaskTracker::new(),
            readiness: readiness::Readiness::new(),
            sessions: Mutex::new(HashMap::new()),
            bot_lifecycle_locks: Mutex::new(HashMap::new()),
            tickets: auth::Tickets::default(),
            auth,
            terminal: terminal::Host::new(),
            telegram,
            messaging,
            creates: Mutex::new(HashMap::new()),
            catalog_edits: Mutex::new(()),
            dotenv_fingerprints: Mutex::new(HashMap::new()),
            admissions: StdMutex::new(()),
            active_cron_runs: StdMutex::new(std::collections::HashSet::new()),
            turns: StdMutex::new(Vec::new()),
            connections: AtomicUsize::new(0),
            gateway_tasks: tokio_util::task::TaskTracker::new(),
            scheduler: scheduler_store.clone(),
            scheduler_notify: tokio::sync::Notify::new(),
            catalog_changed: tokio::sync::broadcast::channel(8).0,
            skill_curator: skill_curator::SkillCurator::new(),
            webhook_watches: Mutex::new(std::collections::HashSet::new()),
            webhook_coalescer: Mutex::new(webhooks::Coalescer::default()),
        });
        let restored: Result<()> = async {
            shared.recover_queued().await?;
            shared.start_python_memory();
            webhooks::recover(&shared).await?;
            shared.telegram.restore(Some(Arc::downgrade(&shared)));
            for adapter in config.adapters {
                shared.messaging.restore(&shared, adapter).await?;
            }
            shared.messaging.restore_stock(&shared).await
        }.await;
        if let Err(error) = restored {
            // Restoration can already have started workers which own the profile lock.
            shared.stop_now();
            shared.stop_services().await;
            let shared_weak = Arc::downgrade(&shared);
            drop(shared);
            let released = await_profile_released(&profile_released, || {
                shared_weak
                    .upgrade()
                    .map_or(0, |shared| Arc::strong_count(&shared).saturating_sub(1))
            })
            .await;
            return if released {
                Err(error)
            } else {
                Err(error.context(
                    "gateway profile was not released during startup-failure cleanup",
                ))
            };
        }
        let scheduler_task = scheduler::start(shared.clone(), scheduler_store);
        shared.skill_curator.note_activity();
        shared.gateway_tasks.spawn(skill_curator::run(shared.clone()));
        plugin_updates::start(shared.clone());
        if stock_plugins::has_memory_plugin() {
            let owner = shared.clone();
            *lock(&shared.memory_task) = Some(tokio::spawn(owner.run_memory_capture()));
            shared.selected_memory().await;
            shared.memory.wake.notify_one();
        }
        readiness::Readiness::start(&shared).await;
        let router = profile_router(shared.clone());
        let services = shared.clone();
        let services_task = tokio::spawn(async move {
            services.shutdown.cancelled().await;
            services.stop_services().await;
        });
        Ok((RunningGateway {
            address,
            tls: tls_enabled,
            shared,
            task: None,
            scheduler_task: Some(scheduler_task),
            services_task: Some(services_task),
            profile_released,
        }, router))
    }
}

async fn bind_listener(bind: SocketAddr) -> Result<TcpListener> {
    ensure!(bind.ip().is_loopback(), "The Rust gateway only binds to a loopback address");
    TcpListener::bind(bind).await.map_err(|error| owner::bind_error(bind, error, None))
}

/// Bind a profile's listener. An address conflict also names the Mercury owner
/// that holds it, when the profile store's private identity proves one does.
async fn bind_gateway(bind: SocketAddr, home: &Path) -> Result<TcpListener> {
    match TcpListener::bind(bind).await {
        Ok(listener) => Ok(listener),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            let holder = owner::address_holder(home, bind).await;
            Err(owner::bind_error(bind, error, holder.as_ref()))
        }
        Err(error) => Err(owner::bind_error(bind, error, None)),
    }
}

async fn serve_listener(listener: TcpListener, router: Router, stop: CancellationToken) -> Result<()> {
    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(stop.cancelled_owned())
        .await
        .context("Gateway listener failed")
}

fn profile_router(shared: Arc<Shared>) -> Router {
    Router::new()
            .route("/health", get(health))
            .route("/", get(auth::landing))
            .route("/api/status", get(auth::status))
            .route("/api/chat/file-upload", post(upload::receive).layer(axum::extract::DefaultBodyLimit::max(upload::MAX_BYTES + 65536)))
            .route("/api/auth/ws-ticket", post(mint_ticket))
            .route("/api/auth/providers", get(auth::providers))
            .route("/api/auth/me", get(auth::me))
            .route("/login", get(auth::login))
            .route("/auth/password-login", post(auth::password_login).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/native/authorize", get(auth::native_authorize))
            .route("/auth/native/token", post(auth::native_token).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/native/refresh", post(auth::native_refresh).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/mercury/start", post(auth::mercury::start).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/mercury/token", post(auth::mercury::token).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/mercury/revoke", post(auth::mercury::revoke).layer(axum::extract::DefaultBodyLimit::max(16_384)))
            .route("/auth/mercury/handoff/start", post(auth::mercury::handoff_start).layer(axum::extract::DefaultBodyLimit::max(1024)))
            .route("/auth/mercury/handoff/approve", post(auth::mercury::handoff_approve).layer(axum::extract::DefaultBodyLimit::max(1024)))
            .route("/auth/mercury/handoff/redeem", post(auth::mercury::handoff_redeem).layer(axum::extract::DefaultBodyLimit::max(1024)))
            .route("/auth/logout", post(auth::logout))
            .route("/api/profiles", get(rest::profiles))
            .route("/api/profiles/active", get(rest::active))
            .route("/api/profiles/sessions", get(rest::profile_sessions))
            .route("/api/profiles/sessions/sidebar", get(rest::sidebar))
            .route("/api/sessions", get(rest::sessions))
            .route("/api/sessions/{session_id}/messages", get(rest::history))
            .route("/api/sessions/{session_id}/messages/{message_id}", get(rest::history))
            .merge(http_runs::routes())
            .route("/api/ws", get(upgrade))
            .route("/api/webapp/socket-ticket", post(terminal::ticket))
            .route("/api/host-terminal", get(terminal::upgrade))
            .route("/webhooks/{name}", post(webhooks::receive))
            .route("/api/messaging/webhooks/{key}", get(messaging::webhook_receiver::challenge).post(messaging::webhook_receiver::receive))
            .layer(axum::middleware::from_fn(restore_authority_host))
            .with_state(shared)
}

/// HTTP/2 carries the requested authority in `:authority`, not a `Host`
/// header. Authentication and origin checks use `Host`, so put it back.
async fn restore_authority_host(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if !request.headers().contains_key(header::HOST)
        && let Some(authority) = request.uri().authority()
        && let Ok(value) = axum::http::HeaderValue::from_str(authority.as_str())
    {
        request.headers_mut().insert(header::HOST, value);
    }
    next.run(request).await
}

fn new_id() -> String {
    Uuid::new_v4().simple().to_string()
}
/// Token counts under the names the stock gateway uses in `usage`. `prompt` counts every prompt token,
/// and `cache_hit_pct` is left out when nothing was read from the cache.
fn usage_fields(model: &str, usage: &mercury_engine::usage::Usage) -> Value {
    let mut fields = json!({"model":model,"input":usage.input,"output":usage.output,"cache_read":usage.cache_read,
        "cache_write":usage.cache_write,"prompt":usage.prompt(),"completion":usage.output,"total":usage.prompt().saturating_add(usage.output)});
    if let Some(percent) = usage.cache_hit_percent() {
        fields["cache_hit_pct"] = json!(percent);
    }
    fields
}
fn lock<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}
fn now() -> f64 {
    chrono::Utc::now().timestamp_millis() as f64 / 1000.0
}
fn epoch_time(value: &str) -> f64 {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|v| v.timestamp_millis() as f64 / 1000.0)
        .unwrap_or(0.0)
}
fn same_secret(left: &str, right: &str) -> bool {
    let mut difference = left.len() ^ right.len();
    for (a, b) in left.bytes().zip(right.bytes()) {
        difference |= (a ^ b) as usize;
    }
    difference == 0
}

struct ListFilter {
    limit: usize,
    title: Option<String>,
    query: Option<String>,
    workspace: Option<PathBuf>,
    archive: mercury_library::ArchiveFilter,
    live_only: bool,
    canonical: bool,
    compact: bool,
    scoped_sessions: Option<std::collections::BTreeSet<String>>,
}

struct Shared {
    authority_epoch: u64,
    hosted_rooms: bool,
    profile_id: String,
    profile_name: String,
    memory: Arc<profile_memory::NativeSlot>,
    plugins: Arc<mercury_engine::plugins::PluginRuntime>,
    other_plugin_profiles: Mutex<HashMap<PathBuf, Arc<mercury_engine::plugins::PluginRuntime>>>,
    python_memory: python_memory::PythonSlot,
    memory_task: StdMutex<Option<JoinHandle<()>>>,
    library: Library,
    provider: Arc<StdMutex<provider::ProviderState>>,
    token: String,
    address: SocketAddr,
    /// The address the listener really bound; `address` is the loopback
    /// projection clients dial when that bind is a wildcard.
    listen: SocketAddr,
    mount: String,
    tls: bool,
    epoch: String,
    instance_id: String,
    shutdown: CancellationToken,
    admission_paused: CancellationToken,
    drain_deadline: OnceLock<tokio::time::Instant>,
    admitted_operations: tokio_util::task::TaskTracker,
    readiness: readiness::Readiness,
    sessions: Mutex<HashMap<String, Arc<LiveSession>>>,
    bot_lifecycle_locks: Mutex<HashMap<String, Arc<RwLock<()>>>>,
    tickets: auth::Tickets,
    auth: auth::Auth,
    terminal: terminal::Host,
    telegram: Arc<telegram_host::Host>,
    messaging: messaging::Host,
    creates: Mutex<HashMap<String, (String, String)>>,
    catalog_edits: Mutex<()>,
    dotenv_fingerprints: Mutex<HashMap<String, ring::digest::Digest>>,
    // Serialize admission with drain, provider restart, and idle-only profile operations.
    admissions: StdMutex<()>,
    // Cron runs this process's scheduler tasks are executing right now;
    // recovery scans must never settle these as abandoned.
    active_cron_runs: StdMutex<std::collections::HashSet<String>>,
    turns: StdMutex<Vec<JoinHandle<()>>>,
    connections: AtomicUsize,
    gateway_tasks: tokio_util::task::TaskTracker,
    scheduler: mercury_engine::cron::Store,
    scheduler_notify: tokio::sync::Notify,
    /// Every connected client re-reads the model list when this profile's provider record is
    /// replaced, so an open picker does not keep showing the previous owner's models.
    catalog_changed: tokio::sync::broadcast::Sender<()>,
    skill_curator: skill_curator::SkillCurator,
    webhook_watches: Mutex<std::collections::HashSet<(String, String)>>,
    webhook_coalescer: Mutex<webhooks::Coalescer>,
    // Drop the scheduler and other owned resources before the profile becomes available.
    _owner_lock: owner::ProfileLock,
    // Fields drop in declaration order. Notify shutdown only after releasing the lock.
    _signal_profile_release: tokio_util::sync::DropGuard,
}

struct OutgoingFrame {
    value: Value,
    revision: Option<reliquary_governance::PolicyRevision>,
}

impl From<Value> for OutgoingFrame {
    fn from(value: Value) -> Self {
        Self { value, revision: None }
    }
}

#[derive(Clone)]
struct Peer {
    id: String,
    events: Arc<socket_events::SocketEvents>,
    stop: CancellationToken,
    canonical: bool,
    // A private local control-socket grant establishes native caller provenance.
    pub(crate) local_native: bool,
    principal: Option<Principal>,
    allow_unattached: bool,
    verified_identity: Option<auth::mercury::VerifiedLogin>,
    member: Option<teams::PolicyActor>,
    // The credential that opened this socket may change gateway settings.
    provider_admin: bool,
}

impl Peer {
    fn grant(&self) -> Option<&SessionGrant> {
        self.principal.as_ref().and_then(|principal| principal.grant.as_deref())
    }

    fn peer_route(&self) -> Option<&crate::peer_routes::PeerRouteGrant> {
        self.principal.as_ref().and_then(|principal| principal.peer_route.as_deref())
    }

    fn native_route_generation(&self) -> Option<u64> {
        self.principal.as_ref().and_then(|principal| principal.native_route_generation)
    }

    fn check_native_route(&self, view: &View) -> Result<(), RpcError> {
        if let Some(generation) = self.native_route_generation()
            && (view.authority.route.peer.is_some() || view.authority.route.generation != generation)
        {
            return Err(RpcError::new(4001, "stale_route", "The scoped native route has changed"));
        }
        Ok(())
    }

    fn scoped(&self) -> bool {
        self.grant().is_some()
    }

    /// The actor this connection speaks for. A peer route is never an operator,
    /// and a member keeps its own account instead of borrowing the profile's.
    fn effect_actor(&self) -> EffectActor {
        if let Some(route) = self.peer_route() {
            return EffectActor::Peer { actor: route.identity.actor.clone() };
        }
        if let Some(grant) = self.grant() {
            return EffectActor::Scoped { actor: grant.actor.clone() };
        }
        let account = self.verified_identity.as_ref().map(|login| EffectActor::account(login.identity()));
        if self.member.is_some() {
            return EffectActor::Member { account: account.unwrap_or_default() };
        }
        EffectActor::operator(account)
    }

    fn subscribe(&self, session: &LiveSession, sid: &str) {
        let mut peers = lock(&session.peers);
        self.events.ensure_attached(sid);
        peers.insert(self.id.clone(), self.clone());
    }

    fn unsubscribe(&self, session: &LiveSession, sid: &str) {
        let mut peers = lock(&session.peers);
        if peers.remove(&self.id).is_some() {
            self.events.remove(sid);
        }
    }
}

// Keep the sequence position so replay cursors and the live stream agree, but
// never send the identity review payload to a session-scoped principal.
fn project_event(event: &Value, scoped: bool) -> Value {
    let payload = &event["payload"];
    if scoped && event["type"] == "approval.request"
        && (payload.get("identity_draft").is_some() || payload["tool_name"] == "ego_identity")
    {
        let mut projected = event.clone();
        projected["type"] = json!("event.redacted");
        projected["payload"] = Value::Null;
        projected
    } else {
        event.clone()
    }
}

const TELEGRAM_SOURCE: &str = "telegram";
const TELEGRAM_ROUTE_PREFIX: &str = "telegram-route:";

#[derive(Clone, Default, Serialize, Deserialize)]
struct Settings {
    #[serde(default)]
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    channel_route: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model_endpoint: Option<provider_catalog::ModelEndpoint>,
    #[serde(default)]
    cwd: Option<PathBuf>,
    /// A deliberate `session.cwd.set` choice. On reopen it wins over the
    /// project workspace, matching upstream's pinned session cwd.
    #[serde(default)]
    cwd_explicit: bool,
    /// The client column width last recorded by `terminal.resize`.
    /// Absent until a client names one. Recorded only: no server-side
    /// renderer reads this value at this revision (host-terminal attach
    /// uses its own per-request cols).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cols: Option<u16>,
    #[serde(default)]
    creation_key: Option<String>,
    #[serde(default)]
    creation_fingerprint: Option<String>,
    #[serde(default)]
    metadata_revision: u64,
    #[serde(default)]
    execution_generation: u64,
    #[serde(default)]
    generation_options: GenerationOptions,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    memory_binding: Option<CaptureBinding>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    governed_memory: Option<governed_memory::ProtectedRoute>,
    #[serde(default)]
    shell_policy: Option<shell_exec::Policy>,
}

impl Settings {
    fn accepts_profile_memory(&self) -> bool {
        !matches!(self.source.as_str(), "subagent" | "recovered" | "import")
    }

    fn is_telegram_session(&self) -> bool {
        self.source == TELEGRAM_SOURCE && self.creation_fingerprint.is_none()
            && self.creation_key.as_deref().is_some_and(|key| key.starts_with(TELEGRAM_ROUTE_PREFIX))
    }

    fn read(dir: &Path) -> Result<Self> {
        ensure!(!memory_move::pending(dir)?, "Conversation move pending. Retry moving it to the same project.");
        Self::read_for_move(dir)
    }
    fn read_for_move(dir: &Path) -> Result<Self> {
        match File::open(dir.join("gateway.json")) {
            Ok(file) => serde_json::from_reader(file).context("Invalid gateway session settings"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }
    fn save(&self, dir: &Path) -> Result<()> {
        let mut file = NamedTempFile::new_in(dir)?;
        serde_json::to_writer_pretty(&mut file, self)?;
        file.write_all(b"\n")?;
        file.as_file().sync_all()?;
        mercury_engine::persist_with_retry(file, &dir.join("gateway.json"))
            .context("Could not save gateway settings")?;
        Ok(())
    }
}

struct LiveSession {
    summary: StdMutex<SessionSummary>,
    dir: PathBuf,
    profile_root: PathBuf,
    settings: StdMutex<Settings>,
    config: StdMutex<Config>,
    engine: Arc<Mutex<Session>>,
    processes: mercury_engine::ProcessControls,
    delegations: mercury_engine::subagents::DelegationControls,
    member_engines: Mutex<HashMap<String, Session>>,
    member_controls: StdMutex<HashMap<String, mercury_engine::ProcessControls>>,
    writer: Arc<ConversationWriter>,
    view: StdMutex<View>,
    peers: StdMutex<HashMap<String, Peer>>,
}

fn operator_conversation(summary: &SessionSummary, settings: &Settings) -> bool {
    matches!(summary.source, mercury_library::SessionSource::Native)
        && !summary.archived
        && summary.bot.is_none()
        && settings.channel_route.is_none()
        && matches!(settings.source.as_str(), "" | "rust" | "native" | "cli" | "tui" | "gui" | "acp" | "tool" | "oneshot")
}

fn require_recovery_owner(peer: &Peer) -> Result<(), RpcError> {
    if peer.canonical && peer.local_native {
        Ok(())
    } else {
        Err(RpcError::new(4403, "permission_denied", "Session recovery needs the private native profile client"))
    }
}

fn can_read_delegations(peer: &Peer) -> bool {
    peer.canonical && !peer.scoped() && peer.member.is_none()
}

fn delegation_snapshot(session: &LiveSession, peer: &Peer, snapshot: &mut Value) {
    if can_read_delegations(peer) {
        let rows = session.delegations.list(None);
        snapshot["delegations"] = if peer.local_native {
            json!(rows)
        } else {
            json!(rows.iter().map(mercury_engine::subagents::outcome).collect::<Vec<_>>())
        };
    }
}

impl LiveSession {
    // Read the saved fallback before taking session locks.
    fn configured_approval_mode(&self) -> String {
        mercury_engine::settings::ProfileSettings::load(&self.profile_root)
            .map(|settings| settings.approval_mode)
            .unwrap_or_else(|_| "unknown".into())
    }
}

fn with_approval_mode(mut info: Value, view: &View, configured: &str) -> Value {
    let mode = if view.running {
        view.turn_approval_mode.as_deref().unwrap_or("unknown")
    } else {
        configured
    };
    info["approval_mode"] = json!(mode);
    info
}

// This hint is specific to the requesting socket. Never put it in a shared
// replay event. A bot's effective policy may come from a different profile.
fn approval_hint(info: &mut Value, peer: &Peer, summary: &SessionSummary, settings: &Settings) {
    info["approval_mode_editable"] = json!(peer.canonical && peer.local_native
        && peer.member.is_none() && !peer.scoped() && peer.peer_route().is_none()
        && summary.roster_audience.is_none() && operator_conversation(summary, settings));
}

struct View {
    /// Identifies this in-memory event buffer, rather than the gateway process.
    /// Reopening an evicted conversation starts a new sequence space.
    replay_epoch: String,
    history: History,
    running: bool,
    generation: u64,
    revision: u64,
    started: Option<f64>,
    cancel: Option<CancellationToken>,
    current_admission: Option<String>,
    // Current idle queue blocker, scoped to this live view and never persisted.
    queued_claim_failure: Option<Value>,
    turn_approval_mode: Option<String>,
    corrections: Option<(async_channel::Sender<mercury_engine::TurnCorrection>, async_channel::Receiver<mercury_engine::TurnCorrection>)>,
    correction_receipts: VecDeque<(String, ring::digest::Digest)>,
    clarifications: BTreeMap<String, Clarification>,
    approvals: BTreeMap<String, Approval>,
    authority: Authority,
    sequence: u64,
    replay: VecDeque<Value>,
    replay_bytes: usize,
    evicted_through: u64,
    mutations: VecDeque<(String, String, Value)>,
}

struct GroupRoundOutcome<'a> {
    status: &'a str,
    error: Option<&'a str>,
}

impl<'a> GroupRoundOutcome<'a> {
    fn settled(&self) -> bool {
        !matches!(self.status, "pending" | "parked" | "unknown")
    }

    fn value(&self, round: &str) -> Value {
        json!({"group_round_id":round,"status":self.status,"error":self.error})
    }
}

struct OpenGroupRound<'a>(&'a str);

impl View {
    fn open_group_round<'a>(&self, round: Option<&'a str>) -> Option<OpenGroupRound<'a>> {
        round.filter(|round| {
            self.authority.group_round(round, self.running)
                .is_some_and(|outcome| matches!(outcome.status, "pending" | "parked"))
        }).map(OpenGroupRound)
    }

    fn queued_claim_failure(&self) -> Option<&Value> {
        let failure = self.queued_claim_failure.as_ref()?;
        let head = self.authority.receipts.iter().find(|receipt| receipt.status != "terminal")?;
        (!self.running && self.authority.route.is_native() && self.authority.route.matches_receipt(head)
            && head.status == "queued" && failure["admission_id"] == head.id.as_str()).then_some(failure)
    }

    fn clear_claim_failure_for(&mut self, admission: &str) {
        if self.queued_claim_failure.as_ref().is_some_and(|failure| failure["admission_id"] == admission) {
            self.queued_claim_failure = None;
        }
    }

    fn replay_requires_snapshot(&self, cursor: u64, epoch: Option<&str>) -> bool {
        epoch.is_some_and(|epoch| epoch != self.replay_epoch)
            || (cursor != 0 && epoch.is_none())
            || cursor > self.sequence
            || cursor < self.evicted_through
    }

    fn replay_after(&self, cursor: u64) -> impl Iterator<Item = &Value> {
        self.replay.iter().filter(move |event| {
            event["seq"].as_u64().is_some_and(|seq| seq > cursor)
        })
    }
}

struct Clarification {
    payload: Value,
    expires_ms: i64,
    answer: async_channel::Sender<String>,
}
struct Approval {
    payload: Value,
    action: ApprovalAction,
    tool: Option<String>,
    expires_ms: i64,
    timeout: CancellationToken,
    /// Who asked for the tool, on which profile, session, workspace and turn.
    /// A settle must speak for that identity before the tool may run.
    identity: Option<EffectIdentity>,
}

enum ApprovalAction {
    Tool(async_channel::Sender<bool>),
    Identity { peer: String, apply: Box<dyn FnOnce() -> Result<()> + Send> },
}

enum EventScope {
    ActiveAdmission,
    Session,
}

fn live_tool_approvals(approvals: &BTreeMap<String, Approval>) -> impl Iterator<Item = (&String, &Approval)> {
    approvals.iter().filter(|(_, approval)| approval.tool_is_live())
}

impl Approval {
    fn tool_is_live(&self) -> bool {
        matches!(&self.action, ApprovalAction::Tool(answer) if !answer.is_closed())
            && self.expires_ms > chrono::Utc::now().timestamp_millis()
    }

    /// Whether this approval belongs to the given actor and turn.
    fn settles(&self, settler: &EffectActor, profile: &str, session: &str, generation: u64) -> bool {
        self.identity.as_ref().is_none_or(|identity| {
            identity.admit_settlement(settler, profile, session, generation).is_ok()
        })
    }

    fn decline(&self) {
        if let ApprovalAction::Tool(answer) = &self.action {
            let _ = answer.try_send(false);
        }
    }
}

#[derive(Debug)]
struct RpcError {
    code: i64,
    message: String,
    data: Value,
}
type RpcResult = std::result::Result<Value, RpcError>;
impl RpcError {
    fn new(code: i64, reason: &str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: json!({"reason":reason}),
        }
    }
    fn invalid(message: impl Into<String>) -> Self {
        Self::new(-32602, "invalid_params", message)
    }
    fn unsupported(message: impl Into<String>) -> Self {
        Self::new(4001, "unsupported_control", message)
    }
    fn internal(error: impl std::fmt::Display) -> Self {
        Self::new(-32603, "internal_error", error.to_string())
    }
    fn fenced(reason: &str, message: &str, view: &View) -> Self {
        Self {
            code: 4001,
            message: message.into(),
            data: json!({"reason":reason,"revision":view.revision,"execution_generation":view.generation}),
        }
    }
    fn value(self) -> Value {
        json!({"code":self.code,"message":self.message,"data":self.data})
    }
}

impl Shared {
    async fn bot_lifecycle_lock(&self, name: &str) -> Arc<RwLock<()>> {
        self.bot_lifecycle_locks.lock().await
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(RwLock::new(())))
            .clone()
    }

    async fn bot_read_guard(&self, name: &str) -> OwnedRwLockReadGuard<()> {
        self.bot_lifecycle_lock(name).await.read_owned().await
    }

    async fn try_bot_read_guard(&self, name: &str) -> Option<OwnedRwLockReadGuard<()>> {
        self.bot_lifecycle_lock(name).await.try_read_owned().ok()
    }

    async fn bot_read_guards(&self, names: &[String]) -> Vec<OwnedRwLockReadGuard<()>> {
        let mut names = names.to_vec();
        names.sort();
        names.dedup();
        let mut guards = Vec::with_capacity(names.len());
        for name in names {
            guards.push(self.bot_read_guard(&name).await);
        }
        guards
    }

    async fn bot_write_guard(&self, name: &str) -> OwnedRwLockWriteGuard<()> {
        self.bot_lifecycle_lock(name).await.write_owned().await
    }

    async fn stop_services(&self) {
        self.shutdown.cancel();
        self.stop_turns().await;
        let _ = await_shutdown_phase("webhook_coalescer", async {
            self.webhook_coalescer.lock().await.abort_all();
        })
        .await;
        let _ = await_shutdown_phase("telegram", self.telegram.shutdown()).await;
        let _ = await_shutdown_phase("messaging", self.messaging.shutdown()).await;
        self.stop_turns().await;
        self.gateway_tasks.close();
        let _ = await_shutdown_phase("gateway_tasks", self.gateway_tasks.wait()).await;
        self.admitted_operations.close();
        let _ = await_shutdown_phase("admitted_operations", self.admitted_operations.wait()).await;
    }

    async fn stop_turns(&self) {
        use futures_util::stream::{FuturesUnordered, StreamExt};
        use tokio_util::task::AbortOnDropHandle;

        // Own every worker before waiting for sessions. Memory workers also
        // hold Shared, so detaching either one would keep the profile locked.
        // Share one deadline and leave two seconds for service cleanup.
        let worker_budget = SHUTDOWN_PHASE_TIMEOUT - Duration::from_secs(2);
        let deadline = tokio::time::Instant::now() + worker_budget;
        let mut tasks: FuturesUnordered<_> = std::mem::take(&mut *lock(&self.turns))
            .into_iter()
            .chain(lock(&self.memory_task).take())
            .chain(lock(&self.python_memory.task).take())
            .map(AbortOnDropHandle::new)
            .collect();
        let mut delegations = Vec::new();
        for session in self.sessions.lock().await.values() {
            if let Some(cancel) = &lock(&session.view).cancel {
                cancel.cancel();
            }
            for peer in lock(&session.peers).values() {
                peer.stop.cancel();
            }
            session.delegations.interrupt_all();
            delegations.push(session.delegations.clone());
        }
        // Consume each completion once. Dropping the remaining handles on
        // timeout or supervisor cancellation aborts every unfinished worker.
        loop {
            match tokio::time::timeout_at(deadline, tasks.next()).await {
                Ok(Some(Ok(()))) => {}
                Ok(Some(Err(error))) => eprintln!("gateway shutdown turn or memory worker failed: {error}"),
                Ok(None) => break,
                Err(_) => {
                    eprintln!("gateway shutdown timed out; aborting unfinished turn and memory workers");
                    break;
                }
            }
        }
        drop(tasks);
        let delegation_items: Vec<(String, ShutdownFuture)> = delegations
            .into_iter()
            .enumerate()
            .map(|(index, controls)| {
                (
                    format!("delegations[{index}]"),
                    Box::pin(async move {
                        controls.wait_idle().await;
                    }) as ShutdownFuture,
                )
            })
            .collect();
        let _ = await_shutdown_group(
            "delegations",
            SHUTDOWN_PHASE_TIMEOUT,
            delegation_items,
        )
        .await;
        self.close_python_memory_sessions().await;
        let _ = await_shutdown_phase("plugins", self.plugins.close()).await;
        // A concurrent bot deletion can still find each profile's workers
        // here until their exits have been confirmed.
        let profiles: Vec<_> = self.other_plugin_profiles.lock().await.values().cloned().collect();
        let profile_items: Vec<(String, ShutdownFuture)> = profiles
            .into_iter()
            .enumerate()
            .map(|(index, runtime)| {
                (
                    format!("other_plugin_profiles[{index}]"),
                    Box::pin(async move {
                        let _ = runtime.close().await;
                    }) as ShutdownFuture,
                )
            })
            .collect();
        let _ = await_shutdown_group(
            "other_plugin_profiles",
            SHUTDOWN_PHASE_TIMEOUT,
            profile_items,
        )
        .await;
    }

    /// Stop plugins of bots that were deleted, so their folders can be removed, and disabled ones.
    async fn retire_other_plugin_profiles(&self) {
        let roster = self.library.bots().ok().map(|bots| {
            bots.iter().filter_map(|bot| self.library.bot_profile(&bot.name).ok()).collect::<std::collections::HashSet<_>>()
        });
        let mut live = Vec::new();
        let mut gone = Vec::new();
        // An unreadable roster says nothing about which bots exist.
        self.other_plugin_profiles.lock().await.retain(|path, runtime| {
            let keep = roster.as_ref().is_none_or(|roster| roster.contains(path));
            if keep { live.push(runtime.clone()) } else { gone.push(runtime.clone()) }
            keep
        });
        for runtime in gone { runtime.unload().await; }
        for runtime in live { runtime.retire_stale().await; }
    }

    async fn plugin_runtime(&self, profile: &Path) -> Arc<mercury_engine::plugins::PluginRuntime> {
        if profile == self.library.root() {
            return self.plugins.clone();
        }
        self.other_plugin_profiles.lock().await.entry(profile.to_owned()).or_insert_with(|| {
            mercury_engine::plugins::PluginRuntime::new(profile.to_owned(), Some(self.provider()))
        }).clone()
    }

    fn has_session_capacity(sessions: &mut HashMap<String, Arc<LiveSession>>) -> bool {
        if sessions.len() >= MAX_SESSIONS {
            sessions.retain(|_, session| Arc::strong_count(session) > 1 || !Self::detached_idle(session));
        }
        sessions.len() < MAX_SESSIONS
    }

    fn detached_idle(session: &LiveSession) -> bool {
        !lock(&session.view).running && lock(&session.peers).is_empty() && !session.processes.has_running_jobs()
            && !session.delegations.has_running_jobs()
            && !lock(&session.member_controls).values().any(|controls| controls.has_running_jobs())
    }

    fn staged_switch_slot(session: &Arc<LiveSession>, peer: &Peer) -> bool {
        if Arc::strong_count(session) != 1 || lock(&session.view).running || session.processes.has_running_jobs()
            || session.delegations.has_running_jobs()
        {
            return false;
        }
        let peers = lock(&session.peers);
        let sole_peer = peers.len() == 1 && peers.contains_key(&peer.id);
        drop(peers);
        sole_peer
            && !lock(&session.member_controls)
                .values()
                .any(|controls| controls.has_running_jobs())
    }

    async fn session(&self, id: &str) -> std::result::Result<Arc<LiveSession>, RpcError> {
        let mut sessions = self.sessions.lock().await;
        self.open_session_locked(&mut sessions, id, None).await.map(|(session, _)| session)
    }

    async fn open_session_locked(
        &self,
        sessions: &mut HashMap<String, Arc<LiveSession>>,
        id: &str,
        staged_peer: Option<&Peer>,
    ) -> std::result::Result<(Arc<LiveSession>, Option<String>), RpcError> {
        if let Some(session) = sessions.get(id) {
            let bot = lock(&session.summary).bot.clone().filter(|name| !name.starts_with("group:"));
            let _bot_guard = if let Some(name) = bot.as_deref() {
                Some(self.try_bot_read_guard(name).await.ok_or_else(|| RpcError::new(
                    4001, "bot_deleting", "This bot is being deleted; retry after the operation completes",
                ))?)
            } else { None };
            return Ok((session.clone(), None));
        }
        let staged_slot = if !Self::has_session_capacity(sessions) && sessions.len() == MAX_SESSIONS {
            staged_peer.and_then(|peer| {
                sessions
                    .iter()
                    .find(|(_, session)| Self::staged_switch_slot(session, peer))
                    .map(|(id, _)| id.clone())
            })
        } else {
            None
        };
        if sessions.len() >= MAX_SESSIONS && staged_slot.is_none() {
            return Err(RpcError::new(
                4001,
                "session_limit",
                "Close an idle session before opening another (limit 64)",
            ));
        }
        let summary = self.library.session(id).map_err(|error|
            RpcError::new(4004, "not_found", format!("Cannot open session: {error:#}")))?;
        let bot = summary.bot.as_deref().filter(|name| !name.starts_with("group:"));
        let _bot_guard = if let Some(name) = bot {
            let guard = self.try_bot_read_guard(name).await.ok_or_else(|| RpcError::new(
                4001, "bot_deleting", "This bot is being deleted; retry after the operation completes",
            ))?;
            if !self.library.bots().map_err(RpcError::internal)?.iter().any(|bot| bot.name == name) {
                return Err(RpcError::new(4004, "not_found", "This bot no longer exists"));
            }
            Some(guard)
        } else { None };
        let dir = self.library.session_dir(id).map_err(|error| {
            if error.downcast_ref::<std::io::Error>().is_some_and(|error| error.kind() == std::io::ErrorKind::NotFound) {
                return RpcError::new(4004, "not_found", "The conversation directory is missing");
            }
            RpcError::internal(error)
        })?;
        let mut settings = Settings::read(&dir).map_err(RpcError::internal)?;
        // A chat's own workspace moves with its profile folder (a profile rename moves the whole
        // folder), so a saved absolute path to it is rebased onto where the chat is now.
        if settings.cwd.as_ref().is_some_and(|cwd| {
            cwd.is_absolute() && !cwd.exists() && cwd.ends_with(Path::new("sessions").join(id).join("workspace"))
        }) {
            settings.cwd = Some(dir.join("workspace"));
        }
        let changed = || provider_catalog::changed_provider(settings.model.clone().unwrap_or_default());
        let mut config = match &settings.model_endpoint {
            Some(selection) => selection.load(self.library.root(), &self.provider())
                .unwrap_or_else(|_| changed()),
            // Older grouped choices have no proof of their original billing scope.
            None if settings.generation_options.provider_group.is_some() => changed(),
            None => {
                let route = self.profile_model();
                settings.generation_options.provider_group = route.group;
                route.config
            }
        };
        // A Go session that carries no explicit selection (an older or non-desktop remote
        // client) takes the complete route saved with the active endpoint: protocol, catalog
        // base URL, reasoning field and reasoning efforts. A desktop-owned selection keeps its
        // protocol and only gains metadata it did not save.
        if config.kind.uses_catalog_route() {
            let route = self.provider_route();
            if settings.generation_options.api_protocol.is_none() {
                settings.generation_options.set_native_route(&route);
            } else {
                settings.generation_options.fill_native_route(&route);
            }
        }
        // A scheduled job names its own working directory; a project the chat belongs to must not
        // move its tools somewhere else.
        let workspace = match settings.cwd.clone().filter(|_| settings.source == "scheduled" || settings.cwd_explicit) {
            // Heal a deleted explicit cwd to its nearest existing ancestor so
            // resume never bricks; recreating the directory restores it.
            // Scheduled sessions are exempt: their uncertain-admission
            // recovery must keep failing to open on a missing workdir rather
            // than resubmit against the wrong directory.
            Some(cwd) => Some(if settings.source == "scheduled" {
                cwd
            } else {
                cwd.ancestors().find(|a| a.is_dir()).map(std::path::Path::to_path_buf).unwrap_or(cwd)
            }),
            None => self.library.workspace_for_session(id).map_err(RpcError::internal)?.or_else(|| settings.cwd.clone()),
        };
        let actual_workspace = workspace.clone().unwrap_or_else(|| dir.join("workspace"));
        let profile = match summary.bot.as_deref() {
            Some(name) if !name.starts_with("group:") => self.library.bot_profile(name).map_err(RpcError::internal)?,
            _ => self.library.root().to_owned(),
        };
        let engine = if settings.channel_route.is_some() {
            if !mercury_engine::has_conversation(&dir).map_err(RpcError::internal)? {
                return Err(RpcError::new(4004, "not_found", "The channel conversation is missing"));
            }
            Session::open_channel(&dir, &profile)
        } else if settings.is_telegram_session() {
            Session::open_text_only(&dir, workspace.as_deref(), &profile)
        } else if settings.source == "scheduled" {
            Session::open_scheduled(&dir, &actual_workspace, &profile)
        } else {
            let enrolled = self.selected_memory_for(&summary).await.native();
            Session::open_for_profile_with_enrollment(&dir, workspace.as_deref(), &profile, enrolled)
        };
        let mut engine = engine.map_err(|e| {
                RpcError::new(
                    4001,
                    "session_busy",
                    format!("Could not open session: {e:#}"),
                )
            })?;
        // Opening the engine now holds the same conversation lock as workspace remapping.
        if matches!(&summary.source, mercury_library::SessionSource::Upstream { .. }) && settings.source != "scheduled"
            && self.library.workspace_for_session(id).map_err(RpcError::internal)?.or_else(|| settings.cwd.clone()) != workspace
        {
            return Err(RpcError::new(4001, "session_busy", "The imported chat's workspace changed while opening. Open it again."));
        }
        let processes = engine.enable_local_processes(id).map_err(RpcError::internal)?;
        let delegations = engine.delegation_controls();
        if operator_conversation(&summary, &settings) {
            engine.allow_terminal_checkpoints(id);
        }
        if !settings.is_telegram_session() {
            engine.set_plugin_runtime(self.plugin_runtime(&profile).await);
        }
        // Canonical Bot Chat: roster protocol + message_agent DM tool gate.
        if summary.title == mercury_library::BOT_CHAT_TITLE
            && let Some(name) = summary.bot.as_deref().filter(|name| !name.starts_with("group:"))
        {
            engine.set_bot_chat(name.to_owned());
        }
        settings.cwd = Some(actual_workspace);
        if settings.source.is_empty() {
            settings.source = "rust".into();
        }
        let history = engine.history().clone();
        let writer = engine.writer();
        let authority = Authority::recover(&writer, &dir, &settings, history.turns.len(), self.hosted_rooms).map_err(RpcError::internal)?;
        let process_epoch = authority.source_rewinds.iter().rev().find_map(|rewind| rewind.process_epoch()).unwrap_or(0);
        engine.set_process_rewind_epoch(process_epoch);
        let generation = authority.generation.max(history.turns.len() as u64).max(settings.execution_generation);
        if let Some(model) = &settings.model {
            config.model.clone_from(model);
        }
        let session = Arc::new(LiveSession {
            summary: StdMutex::new(summary),
            dir,
            profile_root: profile,
            settings: StdMutex::new(settings.clone()),
            config: StdMutex::new(config),
            writer,
            engine: Arc::new(Mutex::new(engine)),
            processes,
            delegations,
            member_engines: Mutex::new(HashMap::new()),
            member_controls: StdMutex::new(HashMap::new()),
            peers: StdMutex::new(HashMap::new()),
            view: StdMutex::new(View {
                history,
                running: false,
                generation,
                revision: generation * 2 + settings.metadata_revision,
                started: None,
                cancel: None,
                current_admission: None,
                queued_claim_failure: None,
                turn_approval_mode: None,
                corrections: None,
                correction_receipts: VecDeque::new(),
                clarifications: BTreeMap::new(),
                approvals: BTreeMap::new(),
                authority,
                replay_epoch: new_id(),
                sequence: 0,
                replay: VecDeque::new(),
                replay_bytes: 0,
                evicted_through: 0,
                mutations: VecDeque::new(),
            }),
        });
        sessions.insert(id.into(), session.clone());
        Ok((session, staged_slot))
    }

    fn emit(&self, session: &LiveSession, kind: &str, payload: Value) {
        let id = lock(&session.summary).id.clone();
        let mut view = lock(&session.view);
        self.emit_locked(session, &id, &mut view, kind, payload);
    }

    fn emit_locked(&self, session: &LiveSession, id: &str, view: &mut View, kind: &str, payload: Value) {
        self.emit_scoped_locked(session, id, view, kind, payload, EventScope::ActiveAdmission);
    }

    fn emit_group_round_settlement_locked(
        &self, session: &LiveSession, id: &str, view: &mut View, round: Option<OpenGroupRound<'_>>,
    ) {
        if let Some(OpenGroupRound(round)) = round
            && let Some(outcome) = view.authority.group_round(round, view.running)
            && outcome.settled()
        {
            self.emit_scoped_locked(session, id, view, "group.round.settled", outcome.value(round), EventScope::Session);
        }
    }

    fn emit_scoped_locked(
        &self,
        session: &LiveSession,
        id: &str,
        view: &mut View,
        kind: &str,
        payload: Value,
        scope: EventScope,
    ) {
        // Every way a native request ends is announced here; a remote prompt for it must end too.
        let ended: Vec<String> = match kind {
            "approval.settled" | "clarify.settled" => payload["request_id"].as_str().map(str::to_owned).into_iter().collect(),
            "approval.cancelled" => payload["request_ids"].as_array().into_iter().flatten()
                .filter_map(|id| id.as_str().map(str::to_owned)).collect(),
            _ => Vec::new(),
        };
        self.messaging.close_requests(id, &ended);
        view.sequence += 1;
        let mut params = json!({"type":kind,"session_id":id,"payload":payload,
            "seq":view.sequence,"replay_epoch":view.replay_epoch,"authority_epoch":self.authority_epoch,"execution_generation":view.generation});
        if matches!(scope, EventScope::ActiveAdmission)
            && let Some(admission) = &view.current_admission
        {
            params["admission_id"] = json!(admission);
        }
        let size = params.to_string().len();
        if size <= MAX_REPLAY_BYTES {
            view.replay_bytes += size;
            view.replay.push_back(params.clone());
        } else {
            view.evicted_through = view.sequence;
        }
        while view.replay.len() > MAX_REPLAY_EVENTS || view.replay_bytes > MAX_REPLAY_BYTES {
            if let Some(event) = view.replay.pop_front() {
                view.replay_bytes -= event.to_string().len();
                view.evicted_through = view.evicted_through.max(event["seq"].as_u64().unwrap_or(0));
            }
        }
        let frame: Arc<str> = json!({"jsonrpc":"2.0","method":"event","params":params}).to_string().into();
        // Queueing is synchronous and ordered with the view.  A lagging subscription
        // is isolated by SocketEvents; it must not close the whole peer connection.
        for peer in lock(&session.peers).values() {
            let frame = if peer.scoped() {
                json!({"jsonrpc":"2.0","method":"event","params":project_event(&params, true)}).to_string().into()
            } else {
                frame.clone()
            };
            peer.events.publish(id, frame, || {
                json!({"jsonrpc":"2.0","method":"event","params":{
                    "type":"session.replay_gap","session_id":id,
                    "payload":{"latest_seq":view.sequence,"replay_epoch":view.replay_epoch,
                        "snapshot_required":true,"reason":"backpressure"}
                }}).to_string().into()
            });
        }
    }

    fn session_audience(&self, summary: &SessionSummary) -> Value {
        if summary.member_readable == Some(false) {
            return json!({"kind":"retired"});
        }
        match self.library.active_roster_audience(summary) {
            Ok(Some(audience)) => json!(audience),
            Err(_) => json!({"kind":"retired"}),
            Ok(None) => match &summary.project_id {
                Some(project) => json!({"kind":"project","project_id":project}),
                None => json!({"kind":"general"}),
            },
        }
    }

    fn info(&self, session: &LiveSession) -> Value {
        self.info_for(session, None)
    }

    fn info_for(&self, session: &LiveSession, peer: Option<&Peer>) -> Value {
        let configured_approval_mode = session.configured_approval_mode();
        let summary = lock(&session.summary);
        let settings = lock(&session.settings);
        let config = lock(&session.config);
        let view = lock(&session.view);
        let mut info = self.session_info(&summary, &settings, &config, &view);
        if let Some(peer) = peer {
            approval_hint(&mut info, peer, &summary, &settings);
        }
        with_approval_mode(info, &view, &configured_approval_mode)
    }

    fn session_info(&self, summary: &SessionSummary, settings: &Settings, config: &Config, view: &View) -> Value {
        let endpoint = settings.model_endpoint.as_ref().and_then(|endpoint| endpoint.id.as_deref());
        let group = settings.generation_options.provider_group.as_deref();
        let provider = match (endpoint, group) {
            (Some(id), Some(group)) => format!("{id}-{group}"),
            (Some(id), None) => id.to_owned(),
            (None, Some(group)) if config.kind == mercury_engine::ProviderKind::CliProxyApi => {
                format!("cpa-current-{group}")
            }
            _ => provider_label(config).to_owned(),
        };
        let provider_changed = config.cliproxyapi.as_ref()
            .and_then(|options| options.imported.as_ref())
            .and_then(|profile| profile.error.as_deref()) == Some(provider_catalog::PROVIDER_CHANGED);
        json!({ "desktop_protocol":PROTOCOL,"version":concat!(env!("CARGO_PKG_VERSION"),"-rust"),
            "model":config.model,"provider":provider,"provider_kind":config.kind,"profile_id":self.profile_id,"profile_name":self.profile_name,
            "title":summary.title,"source":settings.source,"stored_session_id":summary.id,
            "project_id":summary.project_id,"generation_options":settings.generation_options,"cwd":settings.cwd.as_ref().map(|p|p.to_string_lossy().to_string()).unwrap_or_default(),
            "running":view.running,"pending":view.authority.pending(&self.profile_id, &summary.id, self.authority_epoch),"execution_generation":view.generation,"revision":view.revision,
            "turn_started_at":view.started,"started_at":epoch_time(&summary.created_at),
            "yolo":false,"tools":{"rust":if settings.is_telegram_session() { vec![] } else { tool_names() }},"skills":{},"mcp_servers":[],
            "terminal_backend":"rust","replay_epoch":view.replay_epoch,"last_sequence":view.sequence,
            "credential_warning": if provider_changed {
                Some(provider_catalog::PROVIDER_CHANGED)
            } else if config.api_key.is_empty() && config.base_url.contains("openrouter.ai") {
                Some("Set MERCURY_API_KEY or OPENROUTER_API_KEY before starting the gateway")
            } else { None }
        })
    }

    fn snapshot(&self, session: &LiveSession, peer: &Peer, omit: bool) -> Value {
        let configured_approval_mode = session.configured_approval_mode();
        let summary = lock(&session.summary);
        let settings = lock(&session.settings);
        let config = lock(&session.config);
        let view = lock(&session.view);
        let mut snapshot = self.snapshot_locked(peer, omit, &configured_approval_mode, &summary, &settings, &config, &view);
        delegation_snapshot(session, peer, &mut snapshot);
        snapshot
    }

    /// The resume path already owns the locks through `view`; do not reacquire
    /// them between choosing a replay cut and registering the subscription. The saved
    /// approval mode is read before those locks are taken.
    fn snapshot_locked(
        &self,
        peer: &Peer,
        omit: bool,
        configured_approval_mode: &str,
        summary: &SessionSummary,
        settings: &Settings,
        config: &Config,
        view: &View,
    ) -> Value {
        let mut info = self.session_info(summary, settings, config, view);
        approval_hint(&mut info, peer, summary, settings);
        let info = with_approval_mode(info, view, configured_approval_mode);
        let id = summary.id.clone();
        let messages = transcript(&id, &view.history, Some(&view.authority));
        let can_view_requests = self.can_view_replay_approvals(peer, summary);
        let prompts: Vec<_> = view.approvals.values()
            .filter(|approval| can_view_requests && (!peer.scoped() || !matches!(&approval.action, ApprovalAction::Identity { .. })))
            .map(|approval| approval.payload.clone()).collect();
        let pending = can_view_requests.then(|| live_tool_approvals(&view.approvals).next().map(|(_, approval)| &approval.payload)).flatten();
        let mut result = json!({"session_id":id,"stored_session_id":id,"message_count":messages.len(),
            "messages":if omit {vec![]} else {messages},"info":info,"running":view.running,
            "messages_omitted":omit,"open_requests":view.clarifications.values().filter(|_| can_view_requests).map(|question|&question.payload).collect::<Vec<_>>(),"pending_approval":pending,
            "turn_started_at":view.started});
        if peer.canonical {
            result["authority_epoch"] = json!(self.authority_epoch);
            result["project_id"] = json!(summary.project_id);
            result["audience"] = self.session_audience(&summary);
            result["roster_audience"] = json!(summary.roster_audience);
            if let Some(actor) = peer.member {
                result["scope_id"] = json!(self.member_session_scope(actor.profile(), &summary).ok());
            }
            result["replay_epoch"] = json!(view.replay_epoch);
            result["last_sequence"] = json!(view.sequence);
            result["subscription_id"] = json!(format!("{}:{id}", peer.id));
            result["revision"] = json!(view.revision);
            result["execution_generation"] = json!(view.generation);
            result["pending"] = view.authority.pending(&self.profile_id, &id, self.authority_epoch);
            result["latest_receipt"] = json!(view.authority.receipts.iter().rev().find(|r| r.status == "terminal").map(|r| r.value(&self.profile_id, &id, self.authority_epoch, true)));
            if !omit {
                let mut history = view.history.clone();
                history.clear_provider_continuations();
                for turn in &mut history.turns { turn.context.clear(); }
                result["native_history"] = json!(history);
            }
            result["prompts"] = json!(prompts);
        }
        result
    }

    async fn can_execute_hosted_rooms(&self, peer: &Peer) -> bool {
        if !self.hosted_rooms {
            return false;
        }
        if peer.canonical && peer.local_native && !peer.scoped() {
            return true;
        }
        let Some(grant) = peer.peer_route().filter(|grant| grant.hosted_room) else {
            return false;
        };
        let Ok(session) = self.session(&grant.session_id).await else {
            return false;
        };
        lock(&session.view).authority.route.check_peer(grant, self.hosted_rooms).is_ok()
    }

    fn allows_method(&self, peer: &Peer, method: &str) -> bool {
        if peer.peer_route().is_some() {
            return permissions::handshake(method)
                || matches!(method, "rpc.discover" | "runtime.describe" | "peer.submit" | "peer.result");
        }
        if matches!(method, "peer.submit" | "peer.result") {
            return false;
        }
        if matches!(method, "delegation.list" | "delegation.cancel") {
            return can_read_delegations(peer);
        }
        if matches!(method, "session.route" | "session.handoff" | "room.handoff") {
            return peer.canonical && peer.local_native && !peer.scoped()
                && (method != "room.handoff" || self.hosted_rooms);
        }
        (self.mount.is_empty() || method != "profiles.create")
            && peer.grant().is_none_or(|grant| {
                permissions::handshake(method) || permissions::operation(method)
                    .is_some_and(|op| grant.operations.contains(&op))
            })
    }

    async fn dispatch(self: &Arc<Self>, method: &str, params: &Value, peer: &Peer) -> RpcResult {
        let denied = || RpcError::new(4403, "permission_denied", "Permission denied");
        let bound_profile = peer.principal.as_ref()
            .map_or(cfg!(test), |principal| principal.profile == self.profile_id);
        if !bound_profile || !self.allows_method(peer, method) {
            return Err(denied());
        }
        if teams::METHODS.contains(&method) {
            return self.teams_method(method, params, peer).await;
        }
        let roster = roster_sessions::METHODS.contains(&method);
        if let Some(actor) = peer.member && !roster {
            self.authorize_member_rpc(&actor, method, params)?;
        }
        params
            .as_object()
            .ok_or_else(|| RpcError::invalid("params must be an object"))?;
        let operation = permissions::operation(method);
        if let Some(grant) = peer.grant() && operation.is_some_and(|op| op != SessionOperation::Discover) {
            let id = required_string(params, "session_id")?;
            let nested = optional_string(&params["ref"], "session_id")?;
            if !grant.sessions.contains(id) || nested.is_some_and(|session| session != id) {
                return Err(denied());
            }
        }
        let label = optional_string(params, "profile")?;
        let explicit = optional_string(params, "profile_id")?;
        let nested = optional_string(&params["ref"], "profile_id")?;
        // bot_relay.deliver names its target profile and bot_delivery.list its
        // sender profile; bot_relay.cancel/settle name the target home the
        // receipt lives under. None is this gateway's routing label, so the
        // label check would refuse every cross-profile relay call before its
        // handler resolves the name (unknown names still answer 4092 there).
        // `worker.*` likewise names its serving profile as a claim field;
        // the handler answers `profile_mismatch` for a foreign profile.
        if !matches!(method, "bot_relay.deliver" | "bot_delivery.list" | "bot_relay.cancel" | "bot_relay.settle" | "worker.register" | "worker.adopt" | "worker.persist")
            && (label.is_some_and(|p| p != self.profile_name && p != self.profile_id)
                || [explicit, nested].into_iter().flatten().any(|p| p != self.profile_id))
        {
            return Err(RpcError::new(4001, "unsupported_profile", "This gateway serves a different profile"));
        }
        let scoped_action = peer.scoped()
            && matches!(operation, Some(SessionOperation::Submit | SessionOperation::Control));
        let scoped_peer = scoped_action.then(|| Peer { allow_unattached: true, ..peer.clone() });
        let peer = scoped_peer.as_ref().unwrap_or(peer);
        let _operation = drain::starts_operation(method, params["action"].as_str())
            .then(|| self.admit_operation()).transpose()?;
        if roster {
            return self.roster_method(method, params, peer).await;
        }
        if method == "shell.exec" {
            return shell_exec::exec(self, params, peer).await;
        }
        match method {
            "ping" => Ok(json!({"pong":true})),
            "gateway.ping" => Ok(json!({"ok":true})),
            "runtime.describe" => {
                let mut result = json!({"instance_id":self.instance_id,"profile_id":self.profile_id,"authority_epoch":self.authority_epoch,"capabilities":RUNTIME_CAPABILITIES,"skin":{}});
                result["hosted_room_execution"] = json!(self.can_execute_hosted_rooms(peer).await);
                if !peer.scoped() {
                    result["session_create"] = json!({"sources":["cli","tui","gui","acp","tool","oneshot"],"parameters":["request_id","source","cwd","model","provider","title","cols"]});
                }
                Ok(result)
            },
            "rpc.discover" => {
                let protocols = if peer.scoped() { vec![PROTOCOL] } else { vec!["legacy", PROTOCOL] };
                let methods: Vec<_> = static_methods()
                    .filter(|method| peer.member.is_none_or(|actor| self.member_discovers(&actor, method)))
                    .map(str::to_owned)
                    .chain(self.messaging.stock_methods().into_iter().filter(|_| peer.member.is_none()))
                    .filter(|method| self.allows_method(peer, method)).collect();
                Ok(json!({"implementation":"mercury","version":env!("CARGO_PKG_VERSION"),"protocols":protocols,
                    "methods":methods,"limitations":["one running turn per session","event replay is bounded to the current process"]}))
            }
            "gateway.capabilities" => Ok(json!({"per_session_exclusive_submit":true,
                "hosted_room_execution":self.can_execute_hosted_rooms(peer).await})),
            "client.capabilities" => Ok(
                json!({"server_requests":[],"declines_not_shown":false,"canonical_clarify_batch":false}),
            ),
            "client.hello" => self.client_hello(params, peer).await,
            "cron.chat" => {
                if !peer.canonical { return Err(RpcError::unsupported("A native session is required")); }
                let id = required_string(params, "job_id")?;
                let job = self.scheduler.jobs().map_err(RpcError::internal)?.into_iter().find(|job| job.id == id)
                    .ok_or_else(|| RpcError::new(4004, "not_found", "Scheduled job not found"))?;
                let session = scheduler::routine_for(self, &job.id, job.title()).await.map_err(RpcError::internal)?;
                let sid = lock(&session.summary).id.clone();
                Ok(json!({"session_id":sid}))
            }
            "cron.trigger" => {
                if !peer.canonical { return Err(RpcError::unsupported("A native session is required")); }
                let id = required_string(params, "job_id")?;
                let request_id = required_string(params, "request_id")?;
                let claim = {
                    let _admissions = lock(&self.admissions);
                    self.require_admission()?;
                    self.scheduler.claim_gateway_now(id, request_id, chrono::Utc::now()).map_err(RpcError::internal)?
                };
                self.scheduler_notify.notify_one();
                let run = tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let run = self.scheduler.runs(id)?.into_iter().find(|run| run.id == claim.run.id).context("Run no longer exists")?;
                        if run.gateway_session.is_some() || !run.status.live() { return Ok::<_, anyhow::Error>(run); }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }).await.map_err(|_| RpcError::internal("Scheduler has not bound this run yet; retry with the same request_id"))?.map_err(RpcError::internal)?;
                Ok(json!({"run_id":run.id,"session_id":run.gateway_session,"status":run.status,"error":run.error,
                    "delivery":run.delivery}))
            }
            "peer.submit" => self.submit_peer(params, peer.peer_route().ok_or_else(denied)?).await,
            "peer.result" => self.peer_result(params, peer.peer_route().ok_or_else(denied)?).await,
            "session.route" => self.session_route_rpc(params).await,
            "session.handoff" => self.handoff_route(params).await,
            "room.handoff" => self.handoff_hosted_room(params).await,
            "session.create" => self.create(params, peer).await,
            "session.list" | "session.active_list" => {
                self.list(params, peer, method == "session.active_list")
                    .await
            }
            "session.resume" | "session.activate" => self.resume(params, peer).await,
            "session.branch" => self.branch(params, peer, false).await,
            "session.branch_whole" => self.branch(params, peer, true).await,
            "session.history" => {
                let session = self.resolve(params).await?;
                let sid = lock(&session.summary).id.clone();
                let view = lock(&session.view);
                let messages = transcript(&sid, &view.history, Some(&view.authority));
                Ok(json!({"count":messages.len(),"messages":messages}))
            }
            "session.info" => {
                let session = self.resolve(params).await?;
                Ok(self.info_for(&session, Some(peer)))
            }
            "session.status" => {
                let session = self.resolve(params).await?;
                let view = lock(&session.view);
                Ok(json!({"output":if view.running {"Running"} else {"Idle"}}))
            }
            "session.transcript" if params["archived_tools"] == true || params.get("tool_result_ref").is_some() => {
                let session = self.resolve(params).await?;
                let sid = lock(&session.summary).id.clone();
                let view = lock(&session.view);
                archived_tools::page(&self.profile_id, &sid, &view.history, &view.authority.transcript_gaps(), params)
            }
            "session.export" => {
                let format = export_format(params)?;
                let redact = match params.get("redact") {
                    None | Some(Value::Null) => false,
                    Some(value) => value
                        .as_bool()
                        .ok_or_else(|| RpcError::invalid("redact must be a boolean"))?,
                };
                let session = self.resolve(params).await?;
                let info = self.info(&session);
                let sid = lock(&session.summary).id.clone();
                let messages = {
                    let view = lock(&session.view);
                    transcript(&sid, &view.history, Some(&view.authority))
                };
                let mut document = session_export_document(&sid, &info, messages);
                if redact {
                    redact_export_document(&mut document);
                }
                let content = match format {
                    ExportFormat::Jsonl => {
                        format!("{}\n", serde_json::to_string(&document).unwrap_or_default())
                    }
                    ExportFormat::Json => serde_json::to_string_pretty(&document).unwrap_or_default(),
                    ExportFormat::Markdown => render_session_export_markdown(&document),
                };
                let filename = export_filename(&sid, format);
                Ok(json!({"session_id":sid,"format":format.normalized(),"filename":filename,
                    "content":content,"message_count":document["message_count"]}))
            }
            "session.transcript" => {
                let session = self.resolve(params).await?;
                let sid = lock(&session.summary).id.clone();
                stored_transcript_page(&sid, params, &session)
            }
            "session.stats" => {
                let session = self.resolve(params).await?;
                let info = self.info(&session);
                let sid = lock(&session.summary).id.clone();
                let counts = {
                    let view = lock(&session.view);
                    session_stats::Counts::read(&view.history, &view.authority)
                };
                Ok(counts.document(&sid, &info))
            }
            "session.events.since" => self.replay(params, peer).await,
            "session.events.stats" => self.events_stats().await,
            "file.attach" => self.attach_file(params,peer).await,
            "prompt.submit" => self.submit(params, peer).await,
            "prompt.background" => self.submit_background_rpc(params, peer).await,
            "prompt.resume_parked" => self.resume_parked(params, peer).await,
            "prompt.resume_queue" => self.resume_queue(params, peer).await,
            "prompt.resolve_unknown" => self.resolve_unknown(params, peer).await,
            "prompt.replace_queued" | "prompt.steer_queued" | "session.steer" | "session.redirect" | "clarify.respond" => {
                self.native_turn_control(method, params, peer).await
            }
            "session.control" => self.session_control(params, peer).await,
            "session.control.read" => self.session_control_read(params, peer).await,
            "prompt.receipt" => {
                let session = self.attached(params, peer).await?;
                let id = required_string(params, "admission_id")?;
                let sid = lock(&session.summary).id.clone();
                let receipt = lock(&session.view).authority.receipts.iter().find(|r| r.id == id).cloned()
                    .ok_or_else(|| RpcError::new(4004, "not_found", "Admission not retained; refetch session history"))?;
                let include = params["include_result"].as_bool().unwrap_or(false);
                let mut value = receipt.value(&self.profile_id, &sid, self.authority_epoch, include);
                if include && let Some(retention) = receipt.memory_retention {
                    let status = if let Some(capture) = receipt.capture.as_ref().filter(|capture| capture.memory_retention == Some(retention)) {
                        let summary = lock(&session.summary).clone();
                        let selected = self.selected_memory_for(&summary).await;
                        let active = lock(&session.view)
                            .authority
                            .source_moves
                            .last()
                            .and_then(|m| m.binding.clone())
                            .filter(|_| capture.receipt.is_some());
                        selected
                            .memory_retention_status(
                                active.as_ref().unwrap_or(&capture.binding),
                                &sid,
                                retention.request_id,
                            )
                            .unwrap_or(Some(
                                json!({"status":"unavailable","reason":"source_unavailable"}),
                            ))
                            .unwrap_or_else(|| json!({"status":"pending_source"}))
                    } else if receipt.status == "terminal" {
                        json!({"status":"unavailable","reason":"source_unavailable"})
                    } else {
                        json!({"status":"pending_source"})
                    };
                    value["memory_retention"] = status;
                }
                Ok(value)
            }
            "session.interrupt" | "prompt.cancel" => {
                self.interrupt(params, peer, method == "prompt.cancel")
                    .await
            }
            "catalog.session.set" | "catalog.session.move" | "catalog.session.move_pin" | "catalog.session.delete" | "catalog.archive_inactive" | "catalog.bot.delete" => self.catalog_edit(method,params,peer).await,
            "plugins.memory.sync" => self.sync_memory_plugin(peer).await,
            "plugins.memory.archive_search" => self.user_archive_search(params, peer).await,
            #[cfg(feature = "reliquary")]
            "plugins.memory.source_read" => self.read_protected_source(params, peer).await,
            "commands.catalog" => self.commands_catalog(params, peer).await,
            "slash.exec" => self.slash_exec(params, peer).await,
            "memory.providers" => self.python_memory_providers(peer).await,
            "memory.provider.set" => self.set_python_memory_provider(params, peer).await,
            "provider.get" => Ok(provider::get(self)),
            "provider.usage" => provider::usage(self).await,
            "provider.set" => {
                if !peer.provider_admin {
                    return Err(RpcError::new(
                        4403,
                        "permission_denied",
                        "Provider changes require the deployment token",
                    ));
                }
                provider::set(self, params).await
            }
            "process.list" | "process.kill" | "process.stop" => {
                let session = self.attached(params, peer).await?;
                let mut controls = vec![session.processes.clone()];
                controls.extend(lock(&session.member_controls).values().cloned());
                match method {
                    "process.list" => {
                        let mut rows: Vec<Value> = Vec::new();
                        for control in controls {
                            for row in control.list().await.map_err(RpcError::internal)? {
                                if !rows.iter().any(|existing| existing["session_id"] == row["session_id"]) { rows.push(row); }
                            }
                        }
                        Ok(json!({"processes":rows}))
                    }
                    "process.stop" => {
                        let mut ids = std::collections::BTreeSet::new();
                        for control in &controls {
                            for row in control.list().await.map_err(RpcError::internal)? {
                                if row["status"] == "running" && let Some(id) = row["session_id"].as_str() { ids.insert(id.to_owned()); }
                            }
                        }
                        let mut killed = 0;
                        for id in ids {
                            for control in &controls {
                                if let Some(result) = control.kill(&id).await.map_err(RpcError::internal)? {
                                    if result["status"] == "killed" { killed += 1; }
                                    break;
                                }
                            }
                        }
                        let delegations = if can_read_delegations(peer) {
                            session.delegations.cancel(None).map_err(RpcError::internal)?
                        } else { 0 };
                        Ok(json!({"killed":killed,"delegations":delegations}))
                    }
                    _ => {
                        let id = required_string(params, "process_id")?;
                        for control in controls {
                            if let Some(result) = control.kill(id).await.map_err(RpcError::internal)? { return Ok(result); }
                        }
                        Err(RpcError::new(4044, "not_found", "No such process in this conversation"))
                    }
                }
            }
            "delegation.list" | "delegation.cancel" => {
                let session = self.attached(params, peer).await?;
                let id = optional_string(params, "id")?;
                let cancelled = if method == "delegation.cancel" {
                    let id = required_string(params, "id")?;
                    session.delegations.cancel(Some(id)).map_err(RpcError::internal)?
                } else {
                    0
                };
                let results = session.delegations.list(id).iter().map(mercury_engine::subagents::outcome).collect::<Vec<_>>();
                Ok(json!({"results":results,"cancelled":cancelled}))
            }
            "approval.pending" => {
                let session = self.attached(params, peer).await?;
                let approvals: Vec<_> = lock(&session.view)
                    .approvals
                    .values()
                    .filter(|approval| !peer.scoped() || !matches!(&approval.action, ApprovalAction::Identity { .. }))
                    .map(|a| a.payload.clone())
                    .collect();
                Ok(json!({"approvals":approvals}))
            }
            "approval.received" => {
                let session = self.attached(params, peer).await?;
                let id = required_string(params, "request_id")?;
                let acknowledged = lock(&session.view).approvals.get(id).is_some_and(|approval| {
                    !peer.scoped() || !matches!(&approval.action, ApprovalAction::Identity { .. })
                });
                Ok(json!({"acknowledged":acknowledged}))
            }
            "approval.respond" => self.respond(params, peer).await,
            "request.answer" => self.request_answer(params, peer).await,
            method if method.starts_with("messaging.") && !peer.local_native => {
                Err(RpcError::new(4403, "permission_denied", "Messaging operations require the private profile client"))
            }
            "messaging.profile.settings" => Ok(json!({"connections":self.messaging.settings().await.map_err(RpcError::internal)?})),
            "messaging.profile.enrollment_begin" => {
                let name = required_string(params, "name")?;
                let ttl = params["ttl_ms"].as_i64().unwrap_or(300_000);
                Ok(json!(self.messaging.begin_enrollment(name, ttl).await.map_err(RpcError::internal)?))
            }
            "messaging.profile.enrollment_complete" => {
                let name = required_string(params, "name")?;
                let lease = required_string(params, "lease")?;
                let credential = messaging::EnrollmentCredential::new(required_string(params, "credential")?.to_owned())
                    .map_err(|_| RpcError::invalid("Invalid adapter credential"))?;
                self.messaging.complete_enrollment(self, name, lease, credential).await.map_err(RpcError::internal)?;
                Ok(json!({"verified":true}))
            }
            "messaging.profile.enable" => {
                let name = required_string(params, "name")?;
                let enabled = params["enabled"].as_bool().ok_or_else(|| RpcError::invalid("enabled is required"))?;
                self.messaging.enable(self, name, enabled).await.map_err(RpcError::internal)?;
                Ok(json!({"enabled":enabled}))
            }
            "messaging.profile.policy" => {
                let name = required_string(params, "name")?;
                let policy = serde_json::from_value(params["policy"].clone())
                    .map_err(|_| RpcError::invalid("Invalid adapter policy"))?;
                self.messaging.policy(name, policy).await.map_err(RpcError::internal)?;
                Ok(json!({"saved":true}))
            }
            "messaging.profile.pair" => {
                let paired = self.messaging.pairing(required_string(params, "name")?,
                    required_string(params, "code")?, None).await.map_err(RpcError::internal)?;
                Ok(json!({"paired":paired}))
            }
            "messaging.profile.pending_pairings" => {
                let name = required_string(params, "name")?;
                let pending = self.messaging.pending_pairings(name).await.map_err(RpcError::internal)?;
                Ok(json!({"pairings":pending}))
            }
            "messaging.profile.unpair" => {
                let removed = self.messaging.pairing(required_string(params, "name")?,
                    required_string(params, "actor")?, Some(required_string(params, "room")?))
                    .await.map_err(RpcError::internal)?;
                Ok(json!({"removed":removed}))
            }
            "messaging.status" => self.messaging.status(&self.profile_id).await.map_err(RpcError::internal),
            "messaging.bind_conversation" => {
                self.messaging.bind_conversation(required_string(params,"destination")?, required_string(params,"binding")?)
                    .await.map_err(RpcError::internal)?;
                Ok(json!({"bound":true}))
            }
            "messaging.bind_provisioned_destination" => {
                let id = |name| params[name].as_u64().and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| RpcError::invalid(format!("{name} is required")));
                let route = self.messaging.bind_provisioned_destination(
                    self.library.root(), required_string(params, "connection")?,
                    required_string(params, "delivery")?, id("part")?, id("attempt")?,
                ).await.map_err(RpcError::internal)?;
                Ok(json!({"route":route}))
            }
            "messaging.wake_target" => {
                let target = serde_json::from_value(params["target"].clone())
                    .map_err(|error| RpcError::invalid(error.to_string()))?;
                self.messaging.set_wake_target(required_string(params,"connection")?, target)
                    .await.map_err(RpcError::internal)?;
                Ok(json!({"configured":true}))
            }
            "messaging.send" => {
                let id = self.messaging.manual_notification(required_string(params,"route")?,
                    required_string(params,"request_id")?, required_string(params,"text")?.to_owned())
                    .map_err(RpcError::internal)?;
                Ok(json!({"delivery_id":id}))
            }
            "messaging.restore_route" => {
                let route = required_string(params, "route")?.to_owned();
                let restored = self.messaging.restore_route(route).await.map_err(RpcError::internal)?;
                Ok(json!({"restored":restored}))
            }
            "messaging.resolve_delivery" => {
                let connection = required_string(params, "connection")?.to_owned();
                let delivery = required_string(params, "delivery")?.to_owned();
                let id = |name| params[name].as_u64().and_then(|n| u32::try_from(n).ok())
                    .ok_or_else(|| RpcError::invalid(format!("{name} is required")));
                let resolution = match required_string(params, "resolution")? {
                    "delivered" => messaging::DeliveryResolution::Delivered,
                    "discard" => messaging::DeliveryResolution::Discard,
                    _ => return Err(RpcError::invalid("resolution must be delivered or discard")),
                };
                let resolved = self.messaging.resolve(connection, delivery, id("part")?, id("attempt")?, resolution)
                    .await.map_err(RpcError::internal)?;
                Ok(json!({"resolved":resolved}))
            }
            "telegram.status" | "telegram.connect" | "telegram.disconnect" | "telegram.send" | "telegram.resolve_delivery" if !peer.local_native => {
                Err(RpcError::new(4403, "permission_denied", "Telegram setup and manual replies require the private profile client"))
            }
            "telegram.status" => {
                let mut status = self.telegram.status().await.map_err(RpcError::internal)?;
                if let Some(bot) = status["bot"]["id"].as_i64()
                    && let Some(issues) = status["work"]["issues"].as_array_mut()
                {
                    for issue in issues.iter_mut().filter(|issue| issue["stage"] == "turn_unknown") {
                        if let (Some(session), Some(update), Some(message)) = (issue["session_id"].as_str(), issue["update_id"].as_i64(), issue["message"].as_str())
                            && let Ok(session) = self.session(session).await
                            && let Some(receipt) = self.submission_receipt(&session, &telegram_host::submission_key(bot, update, message))
                                .or_else(|| self.submission_receipt(&session, &telegram_host::legacy_submission_key(bot, update)))
                        {
                            issue["admission_id"] = receipt["admission_id"].clone();
                            issue["execution_generation"] = receipt["execution_generation"].clone();
                        }
                    }
                }
                Ok(status)
            }
            "telegram.connect" => self.telegram.connect(Some(Arc::downgrade(self))).await.map_err(RpcError::internal),
            "telegram.disconnect" => self.telegram.disconnect().await.map_err(RpcError::internal),
            "telegram.resolve_delivery" => {
                let bot_id = params["bot_id"].as_i64().filter(|id| *id > 0)
                    .ok_or_else(|| RpcError::invalid("A positive bot_id is required"))?;
                let update_id = params["update_id"].as_i64().filter(|id| *id >= 0)
                    .ok_or_else(|| RpcError::invalid("A nonnegative update_id is required"))?;
                let attempt = params["attempt"].as_i64().filter(|n| *n > 0)
                    .ok_or_else(|| RpcError::invalid("A positive attempt is required"))?;
                let resolution = match required_string(params, "resolution")? {
                    "delivered" => mercury_telegram::DeliveryResolution::Delivered,
                    "discard" => mercury_telegram::DeliveryResolution::Discard,
                    _ => return Err(RpcError::invalid("resolution must be delivered or discard")),
                };
                if !self.telegram.resolve_delivery(bot_id, update_id, attempt, resolution).await.map_err(RpcError::internal)? {
                    return Err(RpcError::new(4001, "stale_delivery", "No uncertain Telegram delivery matches this attempt"));
                }
                Ok(json!({"resolved":true}))
            }
            "telegram.send" => {
                let user_id = params["user_id"].as_i64().filter(|id| *id > 0)
                    .ok_or_else(|| RpcError::invalid("user_id must be a positive Telegram user ID"))?;
                let text = required_string(params, "text")?;
                self.telegram.send(user_id, text.to_owned()).await.map_err(RpcError::internal)
            },
            "session.title" | "session.mutate" => {
                self.mutate(params, peer, method == "session.mutate").await
            }
            "session.cwd.set" => self.set_session_cwd(params, peer).await,
            "session.rewind.preview" => {
                require_recovery_owner(peer)?;
                let session = self.attached(params, peer).await?;
                self.rewind_preview(&session, params, peer).await
            }
            "session.close" => {
                let id = required_string(params, "session_id")?;
                let session = self.attached(params, peer).await?;
                let mut sessions = self.sessions.lock().await;
                peer.unsubscribe(&session, id);
                if Arc::strong_count(&session) == 2 && Self::detached_idle(&session) {
                    sessions.remove(id);
                }
                Ok(json!({"closed":true}))
            }
            "session.detach" => self.detach_session(params, peer).await,
            "session.account_usage" => self.account_usage(params).await,
            _ => {
                let Some((adapter, operation)) = self.messaging.stock_method(method) else {
                    return self.profile_method(method, params, peer).await;
                };
                if operation == "list" {
                    let connections = self.messaging.stock_connections(adapter).await.map_err(RpcError::internal)?;
                    return Ok(json!({"connections":connections}));
                }
                let _operation = self.admit_operation()?;
                let name = required_string(params, "name")?;
                let configuration = (adapter.configure)(self.library.root(), params["settings"].clone())
                    .map_err(|_| RpcError::invalid("Invalid messaging adapter settings"))?;
                let (revision, enabled) = if operation == "create" {
                    let enabled = match params.get("enabled") {
                        Some(value) => value.as_bool().ok_or_else(|| RpcError::invalid("Invalid enabled state"))?,
                        None => false,
                    };
                    (None, enabled)
                } else {
                    let revision = params["revision"].as_u64().ok_or_else(|| RpcError::invalid("revision is required"))?;
                    (Some(revision), false)
                };
                let connection = self.messaging
                    .save_stock(self, adapter, name, revision, enabled, configuration)
                    .await.map_err(RpcError::internal)?;
                Ok(json!(connection))
            }
        }
    }

    async fn resolve(&self, params: &Value) -> std::result::Result<Arc<LiveSession>, RpcError> {
        let id = required_string(params, "session_id")?;
        self.session(id).await
    }

    async fn resume(&self, params: &Value, peer: &Peer) -> RpcResult {
        let id = required_string(params, "session_id")?;
        let supplied_cursor = params["last_sequence"]
            .as_u64()
            .or_else(|| params["last_seen"].as_u64());
        let supplied_epoch = optional_string(params, "replay_epoch")?;
        let group_round = optional_string(params, "group_round_id")?;
        let omit = params["omit_messages"].as_bool().unwrap_or(false);
        let detach_others = params["detach_others"] == true;
        // The table stays locked while the destination and any reclaimed slot
        // change ownership. Request validation is complete before opening either.
        let mut sessions = self.sessions.lock().await;
        let (session, staged_slot) = self
            .open_session_locked(&mut sessions, id, detach_others.then_some(peer))
            .await?;
        let configured_approval_mode = session.configured_approval_mode();
        let snapshot = {
            let summary = lock(&session.summary);
            if let Some(actor) = peer.member {
                self.authorize_member_session(&actor, &summary, &["view_session"])?;
            }
            let can_view_requests = self.can_view_replay_approvals(peer, &summary);
            let settings = lock(&session.settings);
            let config = lock(&session.config);
            let view = lock(&session.view);
            let already_live = peer.events.is_live(id);
            let (remembered, missing_cutoff) = peer.events.take_replay(id);
            let (cursor, epoch, gap) = match (supplied_cursor, remembered.as_ref()) {
                (Some(cursor), _) => (Some(cursor), supplied_epoch, false),
                (None, _) if already_live => (None, None, false),
                (None, Some(position)) => (
                    Some(position.sequence), Some(position.epoch.as_str()), position.snapshot_required,
                ),
                (None, None) => (None, None, missing_cutoff || peer.events.has_gap(id)),
            };
            let mut snapshot_required = gap
                || cursor.is_some_and(|cursor| view.replay_requires_snapshot(cursor, epoch));
            let mut snapshot = self.snapshot_locked(peer, omit, &configured_approval_mode, &summary, &settings, &config, &view);
            if peer.canonical
                && let Some(round) = group_round.or_else(|| {
                    view.authority.implicit_group_round(view.current_admission.as_deref().filter(|_| view.running))
                })
                && let Some(outcome) = view.authority.group_round(round, view.running)
            {
                snapshot["group_round"] = outcome.value(round);
            }
            if peer.canonical && peer.check_native_route(&view).is_ok()
                && let Some(failure) = view.queued_claim_failure()
            {
                snapshot["queued_claim_failure"] = failure.clone();
            }
            if !already_live {
                let frames = match cursor {
                    Some(cursor) if !snapshot_required => view.replay_after(cursor).map(|event| {
                        let mut event = project_event(&visible_replay_event(event, can_view_requests), peer.scoped());
                        event["replayed"] = json!(true);
                        json!({"jsonrpc":"2.0","method":"event","params":event}).to_string().into()
                    }).collect::<Vec<Arc<str>>>(),
                    _ => Vec::new(),
                };
                let has_tail = !frames.is_empty();
                // Publication takes the same view lock. The writer releases
                // the new lane only after it sends the snapshot response.
                peer.subscribe(&session, id);
                if !peer.events.attach(id, frames) {
                    snapshot_required = true;
                } else if has_tail {
                    snapshot["replay_from_sequence"] = json!(cursor);
                }
            }
            if snapshot_required {
                snapshot["snapshot_required"] = json!(true);
                snapshot["truncated"] = json!(true);
            }
            delegation_snapshot(&session, peer, &mut snapshot);
            snapshot
        };

        if detach_others {
            for (previous, other) in sessions.iter().filter(|(previous, _)| previous.as_str() != id) {
                peer.unsubscribe(other, previous);
            }
            if let Some(staged) = staged_slot {
                sessions.remove(&staged);
            }
        }
        Ok(snapshot)
    }

    async fn attached(
        &self,
        params: &Value,
        peer: &Peer,
    ) -> std::result::Result<Arc<LiveSession>, RpcError> {
        let session = self.resolve(params).await?;
        if peer.canonical && !peer.allow_unattached && !lock(&session.peers).contains_key(&peer.id) {
            return Err(RpcError::new(
                4001,
                "not_attached",
                "Resume the session on this socket before controlling it",
            ));
        }
        Ok(session)
    }

    /// `session.detach {session_id, subscription_id, end_reason?}`: this peer hands the
    /// session back without closing it. A subscription this peer does not hold answers
    /// `detached:false` (upstream's mismatch verdict, never an error); a held one is
    /// dropped, so the peer can no longer submit, while the session keeps running for
    /// its other viewers or the next peer to resume it. With `end_reason` (a short
    /// snake_case label, as upstream stamps on the row) and no viewer left, an idle
    /// session is evicted like `session.close` — its stored row stays resumable.
    async fn detach_session(&self, params: &Value, peer: &Peer) -> RpcResult {
        let id = required_string(params, "session_id")?.to_owned();
        let subscription_id = required_string(params, "subscription_id")?.to_owned();
        let end_reason = optional_string(params, "end_reason")?;
        if let Some(reason) = end_reason {
            let valid = reason.len() <= 32
                && reason.chars().next().is_some_and(|c| c.is_ascii_lowercase())
                && reason.chars().all(|c| c.is_ascii_lowercase() || c == '_');
            if !valid {
                return Err(RpcError::invalid("end_reason must be a short snake_case label"));
            }
        }
        let refused = json!({"session_id":id,"subscription_id":subscription_id,"detached":false});
        // Hold the session-table lock across the subscription check, the
        // unsubscribe, and the idle check + removal (as `session.close`
        // does). `session.resume` opens sessions under the same lock, so
        // another client cannot resume the session between the idle check
        // and the removal and then lose its live object to the eviction.
        let mut sessions = self.sessions.lock().await;
        let Some(session) = sessions.get(&id).cloned() else {
            return Ok(refused);
        };
        if subscription_id != format!("{}:{id}", peer.id)
            || !lock(&session.peers).contains_key(&peer.id)
        {
            return Ok(refused);
        }
        peer.unsubscribe(&session, &id);
        if end_reason.is_some()
            && Arc::strong_count(&session) == 2
            && Self::detached_idle(&session)
        {
            sessions.remove(&id);
        }
        Ok(json!({"session_id":id,"subscription_id":subscription_id,"detached":true}))
    }

    /// `session.account_usage {session_id}`: the account blocks for the route this
    /// session runs, in upstream's `SessionAccountUsage` shape. Mercury tracks no
    /// per-session provider usage and has no Nous account view, so only fields the
    /// session's own route can source are filled: OpenCode Go window lines when the
    /// route is OpenCode Go, and `nous_route` from the route itself (a `nous/` model
    /// or the Nous inference host, upstream's rule). Everything else stays empty or
    /// null rather than a fabricated zero.
    async fn account_usage(&self, params: &Value) -> RpcResult {
        let session = self.resolve(params).await?;
        let config = lock(&session.config).clone();
        let nous_route = config.model.starts_with("nous/")
            || config.base_url.to_ascii_lowercase().contains("inference-api.nousresearch.com");
        let mut lines = Vec::new();
        if config.kind.is_opencode_go()
            && let Ok(usage) = mercury_engine::models::opencode_go_usage(config).await
        {
            for (label, window) in [
                ("Rolling", usage.rolling),
                ("Weekly", usage.weekly),
                ("Monthly", usage.monthly),
            ] {
                if let Some(window) = window {
                    let mut line = format!("{label} window");
                    if let Some(percent) = window.percent {
                        line.push_str(&format!(": {percent:.0}% used"));
                    }
                    if let Some(resets_at) = &window.resets_at {
                        line.push_str(&format!(" (resets {resets_at})"));
                    }
                    if window.percent.is_some() || window.resets_at.is_some() {
                        lines.push(line);
                    }
                }
            }
        }
        Ok(json!({"lines":lines,"nous_lines":[],"nous_route":nous_route,"nous_usage":Value::Null}))
    }

    async fn create(self: &Arc<Self>, params: &Value, peer: &Peer) -> RpcResult {
        reject_options(
            params,
            &[
                "messages",
                "parent_session_id",
                "reasoning",
                "toolsets",
                "skills",
                "base_url",
                "api_key",
                "max_turns",
                "client_env",
                "editor",
                "run_budget",
                "row_cwd",
            ],
        )?;
        for name in [
            "hidden",
            "room_plumbing",
            "follow_profile_config",
            "yolo",
            "safe_mode",
            "ignore_rules",
            "ignore_user_config",
            "checkpoints",
            "accept_hooks",
            "pass_session_id",
            "close_on_disconnect",
        ] {
            if params[name].as_bool() == Some(true) {
                return Err(RpcError::unsupported(format!(
                    "session.create option {name} is not supported"
                )));
            }
        }
        if params["fast"].as_bool() == Some(true)
            || optional_string(params, "service_tier")?.is_some()
        {
            return Err(RpcError::unsupported(
                "Service tier selection is not implemented by this provider runtime",
            ));
        }
        let provider_name = optional_string(params, "provider")?.unwrap_or_default();
        let mut provider = self.select_model_provider(provider_name, peer.local_native)?;
        let title = optional_string(params, "title")?
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("New conversation");
        if title.chars().count() > 200 {
            return Err(RpcError::invalid("title is limited to 200 characters"));
        }
        let model = optional_string(params, "model")?.map(str::to_owned);
        if matches!(&model,Some(s) if s.trim().is_empty() || s.len()>256) {
            return Err(RpcError::invalid("model must contain 1-256 bytes"));
        }
        let cwd = optional_string(params, "cwd")?
            .filter(|s| !s.is_empty())
            .map(|s| {
                let path = fs::canonicalize(s)
                    .map_err(|e| RpcError::invalid(format!("cwd cannot be opened: {e}")))?;
                if !path.is_dir() {
                    return Err(RpcError::invalid("cwd must be an existing directory"));
                }
                Ok(path)
            })
            .transpose()?;
        let source = optional_string(params, "source")?.unwrap_or(if peer.canonical {
            "gui"
        } else {
            "desktop"
        });
        if peer.member.is_some() && !matches!(source, "gui" | "desktop" | "webui" | "cli" | "tui") {
            return Err(teams::denied());
        }
        if source.len() > 64 {
            return Err(RpcError::invalid("source is limited to 64 bytes"));
        }
        if source == "channel" {
            return Err(RpcError::invalid("Channel sessions are created by the messaging gateway"));
        }
        let key = optional_string(params, "request_id")?
            .or(optional_string(params, "idempotency_key")?)
            .map(str::to_owned);
        if key.as_deref().is_some_and(|id| id.starts_with("channel-session-")) {
            return Err(RpcError::invalid("Request identity is reserved by the messaging gateway"));
        }
        if matches!(&key,Some(k) if k.is_empty() || k.len()>256) {
            return Err(RpcError::invalid(
                "request identity must contain 1-256 bytes",
            ));
        }
        if source == TELEGRAM_SOURCE || key.as_deref().is_some_and(|key| key.starts_with(TELEGRAM_ROUTE_PREFIX)) {
            return Err(RpcError::invalid("Telegram route identities are owned by the connector"));
        }
        let project = optional_string(params, "project_id")?;
        let key = peer.member.zip(key.as_deref()).map_or(key.clone(), |(actor, key)| {
            Some(format!("teams:{}:{key}", actor.member()))
        });
        let mut options: GenerationOptions = match params.get("generation_options") {
            Some(value) => serde_json::from_value(value.clone()).map_err(|e| RpcError::invalid(e.to_string()))?,
            None => GenerationOptions::default(),
        };
        if let Some(effort) = optional_string(params, "reasoning_effort")? { options.reasoning_effort = Some(effort.into()); }
        if let Some(group) = &provider.group { options.provider_group = Some(group.clone()); }
        options.validate().map_err(|e| RpcError::invalid(e.to_string()))?;
        if provider.config.kind == mercury_engine::ProviderKind::CliProxyApi {
            let mut config = provider.config.clone();
            if let Some(model) = &model {
                config.model.clone_from(model);
            } else if config.model.is_empty() {
                config.model = "catalog-selection".into();
            }
            config.validate_model_route(options.provider_group.as_deref())
                .map_err(|error| RpcError::invalid(error.to_string()))?;
            if provider.endpoint.is_none() && (!provider_name.is_empty() || options.provider_group.is_some()) {
                provider.endpoint = Some(provider_catalog::ModelEndpoint::new(None, &config).map_err(RpcError::internal)?);
            }
        } else if options.provider_group.is_some() {
            return Err(RpcError::invalid("Provider groups require CLIProxyAPI"));
        }
        let mut creation = json!({"title":title,"model":model,"cwd":cwd,"source":source});
        if let Some(endpoint) = &provider.endpoint { creation["provider"] = json!(endpoint); }
        if let Some(project) = project { creation["project_id"] = json!(project); }
        if params.get("generation_options").is_some() || params.get("reasoning_effort").is_some() || provider.group.is_some() {
            creation["generation_options"] = json!(options);
        }
        let fingerprint = creation.to_string();
        // One admission lock covers durable lookup and creation, including reconnect retries.
        let mut creates = self.creates.lock().await;
        let mut existing = None;
        if let Some(key) = &key {
            if let Some((old_fingerprint, id)) = creates.get(key) {
                if old_fingerprint != &fingerprint {
                    return Err(RpcError::new(
                        4001,
                        "request_conflict",
                        "Creation request identity was reused with different options",
                    ));
                }
                existing = Some(id.clone());
            } else {
                for summary in self.library.sessions(None).map_err(RpcError::internal)? {
                    // An unreadable file cannot prove a match; the catalog's key still
                    // fences a duplicate, and the create below then reports the damage.
                    let Ok(settings) = Settings::read(&summary.directory) else {
                        continue;
                    };
                    if settings.creation_key.as_ref() == Some(key) {
                        if settings.creation_fingerprint.as_ref() != Some(&fingerprint) {
                            return Err(RpcError::new(
                                4001,
                                "request_conflict",
                                "Creation request identity was reused with different options",
                            ));
                        }
                        existing = Some(summary.id);
                        break;
                    }
                }
            }
        }
        let id = if let Some(id) = existing {
            id
        } else {
            if !Self::has_session_capacity(&mut *self.sessions.lock().await) {
                return Err(RpcError::new(
                    4001,
                    "session_limit",
                    "Close an idle session before creating another",
                ));
            }
            let model = model.or_else(|| provider.endpoint.as_ref().map(|_| provider.config.model));
            let mut prepared = Settings {
                source: source.into(), channel_route: None, model, model_endpoint: provider.endpoint, cwd, cwd_explicit: false, cols: None, creation_key: key.clone(),
                creation_fingerprint: Some(fingerprint.clone()), metadata_revision: 0,
                execution_generation: 0, generation_options: options, memory_binding: None, governed_memory: None, shell_policy: None,
            };
            let default_project = if project.is_none() && peer.member.is_none() {
                self.library.default_project().map_err(RpcError::internal)?
            } else {
                None
            };
            let project = project.or_else(|| default_project.as_ref().map(|project| project.id.as_str()));
            let selected_memory = if peer.member.is_none() {
                Some(self.refresh_memory().await.map_err(RpcError::internal)?)
            } else {
                None
            };
            let local_backend = (peer.local_native && matches!(source, "cli" | "tui" | "gui"))
                .then(|| shell_exec::backend(self.library.root()));
            let summary = self.member_create_publication(peer.member, project, || {
                self.library.create_initialized_session_with_workspace(project, Some(title), key.as_deref(), |summary, project_workspace| {
                if summary.directory.join("gateway.json").exists() {
                    let existing = Settings::read(&summary.directory)?;
                    ensure!(existing.creation_key == prepared.creation_key && existing.creation_fingerprint == prepared.creation_fingerprint,
                        "Creation identity was previously used with different options");
                } else {
                    if prepared.accepts_profile_memory() && let Some(memory) = &selected_memory {
                        prepared.memory_binding = memory.binding(summary)?;
                    }
                    if let Some(backend) = local_backend {
                        let cwd = project_workspace.map(Path::to_owned)
                            .or_else(|| prepared.cwd.clone())
                            .unwrap_or_else(|| summary.directory.join("workspace"));
                        prepared.shell_policy = Some(shell_exec::Policy { cwd, backend });
                    }
                    prepared.save(&summary.directory)?;
                }
                Ok(())
            }).map_err(RpcError::internal) })?;
            summary.id
        };
        if let Some(key) = key {
            if creates.len() >= 1024 {
                creates.clear();
            }
            creates.insert(key, (fingerprint, id.clone()));
        }
        let session = self.session(&id).await?;
        // Keep registry membership through the first subscription. A concurrent
        // catalog eviction must not leave a new lane on an orphaned Arc.
        let sessions = self.sessions.lock().await;
        if !sessions.get(&id).is_some_and(|live| Arc::ptr_eq(live, &session)) {
            return Err(RpcError::new(4004, "not_found", "The conversation was removed while opening it"));
        }
        if let Some(actor) = peer.member {
            let summary = lock(&session.summary).clone();
            self.authorize_member_session(&actor, &summary, &["view_session"])?;
        }
        peer.subscribe(&session, &id);
        let snapshot = self.snapshot(&session, peer, false);
        drop(sessions);
        Ok(snapshot)
    }

    /// `session.branch` (and `session.branch_whole` with `omit_messages`):
    /// fork a live session into a stored child that shares the parent's
    /// transcript so far. The result is the child's snapshot plus the
    /// upstream `title` and `parent` (the source session id) fields.
    async fn branch(self: &Arc<Self>, params: &Value, peer: &Peer, omit_messages: bool) -> RpcResult {
        let source_id = required_string(params, "session_id")?;
        let name = optional_string(params, "name")?.filter(|s| !s.trim().is_empty());
        if name.is_some_and(|name| name.chars().count() > 200) {
            return Err(RpcError::invalid("name is limited to 200 characters"));
        }
        // Upstream counts visible history rows; Mercury's transcript unit is
        // the turn, so `count` keeps the first `count` turns. A count of 0
        // copies the whole history, exactly as upstream treats it.
        let count = if omit_messages {
            None
        } else {
            match params.get("count") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .ok_or_else(|| RpcError::invalid("count must be a positive integer"))?,
                ),
            }
        };
        let key = optional_string(params, "idempotency_key")?.map(str::to_owned);
        if matches!(&key, Some(k) if k.is_empty() || k.len() > 256) {
            return Err(RpcError::invalid(
                "request identity must contain 1-256 bytes",
            ));
        }
        let source = self.resolve(params).await?;
        if let Some(actor) = peer.member {
            let summary = lock(&source.summary).clone();
            self.authorize_member_session(&actor, &summary, &["view_session"])?;
        }
        if lock(&source.view).history.turns.is_empty() {
            return Err(RpcError::new(
                4008,
                "nothing_to_branch",
                "nothing to branch — send a message first",
            ));
        }
        if !Self::has_session_capacity(&mut *self.sessions.lock().await) {
            return Err(RpcError::new(
                4001,
                "session_limit",
                "Close an idle session before creating another",
            ));
        }
        let key = peer.member.zip(key.as_deref()).map_or(key.clone(), |(actor, key)| {
            Some(format!("teams:{}:{key}", actor.member()))
        });
        let summary = self
            .library
            .branch_session_keyed(
                source_id,
                name,
                count.map(|count| count as usize),
                key.as_deref(),
            )
            .map_err(RpcError::internal)?;
        if !summary.directory.join("gateway.json").exists() {
            // The child inherits the parent's route and workspace; its
            // creation identity and memory binding stay its own.
            let mut settings = lock(&source.settings).clone();
            settings.creation_key = None;
            settings.creation_fingerprint = None;
            settings.memory_binding = None;
            settings.governed_memory = None;
            settings.metadata_revision = 0;
            settings.execution_generation = 0;
            settings.save(&summary.directory).map_err(RpcError::internal)?;
        }
        let session = self.session(&summary.id).await?;
        // Keep registry membership through the first subscription, as create does.
        let sessions = self.sessions.lock().await;
        if !sessions.get(&summary.id).is_some_and(|live| Arc::ptr_eq(live, &session)) {
            return Err(RpcError::new(4004, "not_found", "The conversation was removed while opening it"));
        }
        if let Some(actor) = peer.member {
            let child = lock(&session.summary).clone();
            self.authorize_member_session(&actor, &child, &["view_session"])?;
        }
        peer.subscribe(&session, &summary.id);
        let mut result = self.snapshot(&session, peer, omit_messages);
        drop(sessions);
        result["title"] = json!(summary.title);
        result["parent"] = json!(source_id);
        Ok(result)
    }

    async fn list(self: &Arc<Self>, params: &Value, peer: &Peer, active: bool) -> RpcResult {
        if params["cursor"].is_string() {
            return Err(RpcError::unsupported(
                "Cursor pagination is not implemented; use limit",
            ));
        }
        let limit = params["limit"].as_u64().unwrap_or(200).min(1000) as usize;
        let title = optional_string(params, "title")?;
        let query = optional_string(params, "query")?.map(str::to_lowercase);
        let workspace = optional_string(params, "workspace")?.map(PathBuf::from);
        let scope = optional_string(params, "scope")?.unwrap_or(if peer.canonical {
            "live"
        } else {
            "stored"
        });
        if !matches!(scope, "live" | "stored") {
            return Err(RpcError::invalid("scope must be live or stored"));
        }
        let archive = match optional_string(params, "archive")? {
            None | Some("active") => mercury_library::ArchiveFilter::Active,
            Some("archived") => mercury_library::ArchiveFilter::Archived,
            Some("all") => mercury_library::ArchiveFilter::All,
            Some(_) => return Err(RpcError::invalid("archive must be active, archived, or all")),
        };
        let filter = ListFilter {
            limit,
            title: title.map(str::to_owned),
            query,
            workspace,
            archive,
            live_only: active || (peer.canonical && scope == "live"),
            canonical: peer.canonical,
            compact: active && !peer.canonical,
            scoped_sessions: peer.principal.as_ref().and_then(|p| p.grant.as_ref()).map(|g| g.sessions.clone()),
        };
        // Snapshot the live table so disk reads never hold the gateway-wide session lock.
        let sessions: HashMap<String, Arc<LiveSession>> = self.sessions.lock().await.clone();
        let shared = Arc::clone(self);
        let member = peer.member;
        let rows = tokio::task::spawn_blocking(move || shared.list_rows(&sessions, &filter, member.as_ref()))
            .await
            .map_err(RpcError::internal)??;
        if peer.canonical {
            Ok(json!({"sessions":rows,"scope":scope,"profile_name":self.profile_name,
                "next_cursor":null,"project_scope_available":true,"audience_available":true}))
        } else {
            Ok(json!({"sessions":rows}))
        }
    }

    /// One unreadable conversation is left out rather than hiding every other row.
    fn list_rows(
        &self,
        sessions: &HashMap<String, Arc<LiveSession>>,
        filter: &ListFilter,
        member: Option<&teams::PolicyActor>,
    ) -> Result<Vec<Value>, RpcError> {
        let mut rows = Vec::new();
        for summary in self
            .library
            .list_sessions(&mercury_library::SessionQuery {
                archive: filter.archive,
                ..Default::default()
            })
            .map_err(RpcError::internal)?
        {
            if filter.scoped_sessions.as_ref().is_some_and(|ids| !ids.contains(&summary.id)) { continue; }
            if rows.len() >= filter.limit {
                break;
            }
            if member.is_some_and(|actor| !self.member_views_session(actor, &summary)) {
                continue;
            }
            if filter.live_only && !sessions.contains_key(&summary.id) {
                continue;
            }
            if filter.title.as_ref().is_some_and(|t| t != &summary.title) {
                continue;
            }
            if filter.query.as_ref().is_some_and(|q| {
                !summary.title.to_lowercase().contains(q) && !summary.id.contains(q)
            }) {
                continue;
            }
            let Ok(settings) = Settings::read(&summary.directory) else {
                eprintln!("Skipped conversation {} with unreadable gateway settings", summary.id);
                continue;
            };
            let cwd = self
                .library
                .workspace_for_session(&summary.id)
                .map_err(RpcError::internal)?
                .or(settings.cwd);
            if filter
                .workspace
                .as_ref()
                .is_some_and(|w| cwd.as_ref().is_none_or(|c| !c.starts_with(w)))
            {
                continue;
            }
            if filter.scoped_sessions.is_some() {
                rows.push(json!({"id":summary.id,"session_id":summary.id,"title":summary.title,"archived":summary.archived}));
                continue;
            }
            let (history, running) = if let Some(session) = sessions.get(&summary.id) {
                let view = lock(&session.view);
                (view.history.clone(), view.running)
            } else {
                match read_history(&summary.directory) {
                    Ok(history) => (history, false),
                    Err(_) => {
                        eprintln!("Skipped conversation {} with an unreadable transcript", summary.id);
                        continue;
                    }
                }
            };
            let message_count = message_count(&history);
            let model = settings
                .model
                .unwrap_or_else(|| self.provider().model.clone());
            let preview = history
                .turns
                .first()
                .map(|t| shorten(&t.prompt, 160))
                .unwrap_or_default();
            let last_reply = history.turns.last().and_then(|t| {
                t.entries.iter().rev().find_map(|e| match e {
                    Entry::Assistant { text, .. } => Some(shorten(text, 160)),
                    _ => None,
                })
            });
            if filter.compact {
                rows.push(json!({"current":false,"id":summary.id,"last_active":epoch_time(&summary.updated_at),
                    "message_count":message_count,"model":model,"preview":preview,"session_key":summary.id,
                    "source":settings.source,"started_at":epoch_time(&summary.created_at),"status":if running {"running"} else {"idle"},"title":summary.title}));
            } else {
                let mut row = json!({"id":summary.id,"title":summary.title,"preview":preview,"started_at":epoch_time(&summary.created_at),"message_count":message_count,"source":settings.source,"archived":summary.archived,"pinned":summary.pinned});
                if filter.canonical {
                    row["session_id"] = json!(summary.id);
                    row["project_id"] = json!(summary.project_id);
                    row["audience"] = self.session_audience(&summary);
                    row["roster_audience"] = json!(summary.roster_audience);
                    if let Some(actor) = member {
                        row["scope_id"] = json!(self.member_session_scope(actor.profile(), &summary).ok());
                    }
                    row["running"] = json!(running);
                    row["model"] = json!(model);
                    row["last_reply"] = json!(last_reply);
                    row["cwd"] = json!(cwd);
                    row["workspace"] = row["cwd"].clone();
                    // Conversation activity, as the library orders chats: a rename or a pin changes
                    // `updated_at` but is not activity.
                    row["last_active_at"] = json!(epoch_time(summary.recency()));
                }
                rows.push(row);
            }
        }
        Ok(rows)
    }

    fn can_view_replay_approvals(&self, peer: &Peer, summary: &SessionSummary) -> bool {
        peer.member.is_none_or(|actor| {
            self.authorize_member_session(&actor, summary, &["view_approvals"]).is_ok()
        })
    }
    async fn events_stats(&self) -> RpcResult {
        // Stock ``event_replay.replay_stats``: process-wide replay-buffer
        // occupancy. Mercury has no separate process cap; the process bound
        // is the per-session cap times the session cap.
        let sessions: Vec<_> = self.sessions.lock().await.values().cloned().collect();
        let (mut counted, mut events, mut bytes) = (0usize, 0usize, 0usize);
        for session in &sessions {
            let view = lock(&session.view);
            if view.sequence > 0 {
                counted += 1;
            }
            events += view.replay.len();
            bytes += view.replay_bytes;
        }
        Ok(json!({"sessions":counted,"events":events,"bytes":bytes,
            "max_per_session":MAX_REPLAY_EVENTS,"max_bytes_per_session":MAX_REPLAY_BYTES,
            "max_bytes_process":MAX_SESSIONS * MAX_REPLAY_BYTES}))
    }

    async fn replay(&self, params: &Value, peer: &Peer) -> RpcResult {
        // Like the upstream shared client, reconnect replay can precede resume.
        let session = self.resolve(params).await?;
        let id = lock(&session.summary).id.clone();
        let cursor = params["last_sequence"]
            .as_u64()
            .or_else(|| params["last_seen"].as_u64())
            .unwrap_or(0);
        let cursor_epoch = optional_string(params, "replay_epoch")?;
        let summary = lock(&session.summary).clone();
        let can_view_requests = self.can_view_replay_approvals(peer, &summary);
        let view = lock(&session.view);
        let truncated = view.replay_requires_snapshot(cursor, cursor_epoch);
        let events = if truncated {
            Vec::new()
        } else {
            view.replay_after(cursor)
                .map(|event| project_event(&visible_replay_event(event, can_view_requests), peer.scoped()))
                .collect::<Vec<_>>()
        };
        // A later resume can bridge events published beyond this reply's cutoff.
        if !peer.events.is_live(&id) {
            peer.events.remember_replay(
                &id,
                socket_events::ReplayPosition {
                    epoch: view.replay_epoch.clone(),
                    sequence: view.sequence,
                    snapshot_required: truncated,
                },
            );
        }
        Ok(
            json!({"count":events.len(),"events":events,"latest_seq":view.sequence,"last_sequence":view.sequence,
            "truncated":truncated,"snapshot_required":truncated,"epoch":self.epoch,"replay_epoch":view.replay_epoch,"open_requests":[]}),
        )
    }

    async fn interrupt(self: &Arc<Self>, params: &Value, peer: &Peer, admission: bool) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let summary = lock(&session.summary).clone();
        let id = summary.id.clone();
        let action = if admission { "cancel_turn" } else { "interrupt_turn" };
        let mut view = lock(&session.view);
        peer.check_native_route(&view)?;
        if admission {
            let admission_id = required_string(params, "admission_id")?;
            let receipt = view.authority
                .receipts
                .iter()
                .find(|r| r.id == admission_id)
                .ok_or_else(|| RpcError::new(4004, "not_found", "Admission is not retained"))?;
            if receipt.status == "terminal" {
                return Ok(receipt.value(&self.profile_id, &id, self.authority_epoch, false));
            }
            if matches!(receipt.status.as_str(), "queued" | "parked") {
                let mut next = view.authority.clone();
                let pending = next.receipts.iter_mut().find(|r| r.id == admission_id).expect("found admission");
                pending.status = "terminal".into();
                pending.outcome = Some("cancelled".into());
                let result = pending.value(&self.profile_id, &id, self.authority_epoch, false);
                let round = pending.group.as_ref().map(|group| group.round.clone());
                let open_round = view.open_group_round(round.as_deref());
                let occurrence = pending.loop_occurrence.clone();
                if let Some(round) = &round { next.cancel_group(round); }
                if let Some(occurrence) = occurrence
                    && let Some(state) = next.session_loop.as_mut()
                {
                    state.settle(&occurrence, "cancelled", "", None, chrono::Utc::now().timestamp_millis());
                }
                self.member_session_publication(peer.member, &summary, &[action], || {
                    next.persist(&session.writer, None).map_err(RpcError::internal)
                })?;
                view.authority = next;
                view.clear_claim_failure_for(admission_id);
                view.revision += 1;
                self.emit_group_round_settlement_locked(&session, &id, &mut view, open_round);
                drop(view);
                self.scheduler_notify.notify_one();
                self.emit(&session,"session.info",self.info(&session));
                if let Err(error) = self.start_next(session.clone()) {
                    self.emit(&session,"error",json!({"message":error.to_string()}));
                }
                return Ok(result);
            }
            if view.current_admission.as_deref() != Some(admission_id) {
                return Err(RpcError::new(
                    4001,
                    "admission_started",
                    "The requested admission is not the active turn",
                ));
            }
        } else if peer.canonical {
            let generation = params["execution_generation"].as_u64().ok_or_else(|| {
                RpcError::invalid("execution_generation is required on native controls")
            })?;
            if generation != view.generation {
                return Err(RpcError::fenced(
                    "stale_generation",
                    "This control refers to an older turn",
                    &view,
                ));
            }
        }
        let interrupted = view.running;
        self.member_session_publication(peer.member, &summary, &[action], || {
            Self::stop_active_turn(&session, &mut view, !admission)
        })?;
        if admission {
            let receipt = view.authority
                .receipts
                .iter()
                .find(|r| Some(&r.id) == view.current_admission.as_ref())
                .expect("active admission retained");
            return Ok(receipt.value(&self.profile_id, &id, self.authority_epoch, false));
        }
        if peer.canonical {
            Ok(
                json!({"ref":{"profile_id":self.profile_id,"session_id":id},"instance_id":self.instance_id,"authority_epoch":self.authority_epoch,
                "revision":view.revision,"execution_generation":view.generation,"execution_state":if view.running {"running"} else {"idle"}}),
            )
        } else {
            Ok(
                json!({"status":if interrupted {"interrupted"} else {"not_interrupted"},"interrupted":interrupted}),
            )
        }
    }

    async fn respond(&self, params: &Value, peer: &Peer) -> RpcResult {
        let session = self.attached(params, peer).await?;
        let _settlement = self.admitted_operations.token();
        let choice = optional_string(params, "choice")?.unwrap_or("deny");
        if !matches!(choice, "once" | "deny") {
            return Err(RpcError::invalid(
                "Only the offered once and deny choices are supported",
            ));
        }
        let requested =
            optional_string(params, "prompt_id")?.or(optional_string(params, "request_id")?);
        if peer.canonical && requested.is_none() {
            return Err(RpcError::invalid("prompt_id is required"));
        }
        let all = params["all"].as_bool() == Some(true);
        let session_id = lock(&session.summary).id.clone();
        let settler = peer.effect_actor();
        let mut resolved = 0;
        let mut identity = Vec::new();
        {
            let mut view = lock(&session.view);
            peer.check_native_route(&view)?;
            if peer.canonical {
                let generation = params["execution_generation"]
                    .as_u64()
                    .ok_or_else(|| RpcError::invalid("execution_generation is required"))?;
                // A draft review belongs to the chat, not a turn: it is fenced by the
                // generation it was opened at, so a turn started meanwhile does not strand it.
                let fence = requested
                    .filter(|_| !all)
                    .and_then(|id| view.approvals.get(id))
                    .filter(|approval| matches!(approval.action, ApprovalAction::Identity { .. }))
                    .and_then(|approval| approval.payload["execution_generation"].as_u64())
                    .unwrap_or(view.generation);
                if generation != fence {
                    return Err(RpcError::fenced(
                        "stale_generation",
                        "This approval belongs to an older turn",
                        &view,
                    ));
                }
            }
            let ids: Vec<_> = if all {
                live_tool_approvals(&view.approvals).map(|(id, _)| id.clone()).collect()
            } else if let Some(id) = requested {
                vec![id.to_owned()]
            } else {
                // "The pending approval" means this actor's live tool approval; a draft
                // review and another actor's request are answered only by id.
                live_tool_approvals(&view.approvals)
                    .find(|(_, approval)| approval.settles(&settler, &self.profile_id, &session_id, view.generation))
                    .map(|(id, _)| id.clone()).into_iter().collect()
            };
            for id in ids {
                if self.answer_tool_approval(&session, &session_id, &mut view, &id, choice == "once", &settler)? {
                    resolved += 1;
                    continue;
                }
                let can_review = view.approvals.get(&id).is_some_and(|approval| {
                    matches!(&approval.action, ApprovalAction::Identity { peer: actor, .. }
                        if actor == &peer.id && requested == Some(id.as_str()) && peer.local_native
                            && approval.expires_ms > chrono::Utc::now().timestamp_millis())
                });
                if can_review
                    && let Some(Approval { action: ApprovalAction::Identity { apply, .. }, timeout, .. }) =
                        view.approvals.remove(&id)
                {
                    timeout.cancel();
                    if choice == "once" {
                        identity.push((id, apply));
                    } else {
                        resolved += 1;
                        self.emit_scoped_locked(
                            &session, &session_id, &mut view, "approval.settled",
                            json!({"prompt_id":id,"request_id":id,"status":"resolved"}),
                            EventScope::Session,
                        );
                    }
                }
            }
        }
        let mut identity_failed = false;
        for (id, apply) in identity {
            let settlement = self.admitted_operations.token();
            let apply = tokio::task::spawn_blocking(move || {
                let _settlement = settlement;
                apply()
            });
            let status = if apply.await.is_ok_and(|result| result.is_ok()) {
                resolved += 1;
                "resolved"
            } else {
                identity_failed = true;
                "failed"
            };
            self.emit_scoped_locked(
                &session, &session_id, &mut lock(&session.view), "approval.settled",
                json!({"prompt_id":id,"request_id":id,"status":status}),
                EventScope::Session,
            );
        }
        if identity_failed {
            return Err(RpcError::new(4001, "ego_identity_stale", "The Identity draft could not be saved. Review it again."));
        }
        if peer.canonical && resolved == 0 {
            return Err(RpcError::new(
                4001,
                "prompt_stale",
                "Approval is no longer waiting; resume to refresh",
            ));
        }
        if peer.canonical {
            Ok(json!({"status":"resolved"}))
        } else {
            Ok(json!({"resolved":resolved}))
        }
    }

    async fn mutate(&self, params: &Value, peer: &Peer, canonical_method: bool) -> RpcResult {
        let operation = if canonical_method {
            required_string(params, "operation")?
        } else {
            "rename"
        };
        if operation == "rewind" {
            let session = self.attached(params, peer).await?;
            return self.rewind_committed(&session, params, peer).await;
        }
        let session = self.attached(params, peer).await?;
        if !matches!(operation, "rename" | "model") {
            return Err(RpcError::unsupported(format!(
                "session.mutate operation {operation} is not implemented"
            )));
        }
        let payload = if canonical_method {
            &params["payload"]
        } else {
            params
        };
        if !payload.is_object() {
            return Err(RpcError::invalid("payload must be an object"));
        }
        let request_id = if canonical_method {
            Some(required_string(params, "request_id")?)
        } else {
            None
        };
        if request_id.is_some_and(|s| s.is_empty() || s.len() > 256) {
            return Err(RpcError::invalid("request_id must contain 1-256 bytes"));
        }
        let fingerprint=json!({"operation":operation,"payload":payload,"expected_revision":params["expected_revision"],"expected_generation":params["expected_generation"]}).to_string();
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        // The lock order is shared with info(): summary, settings, config, view.
        let mut summary = lock(&session.summary);
        let mut settings = lock(&session.settings);
        let mut config = lock(&session.config);
        let mut view = lock(&session.view);
        let id = summary.id.clone();
        if let Some(request_id) = request_id {
            if let Some((_, old, value)) =
                view.mutations.iter().find(|(key, _, _)| key == request_id)
            {
                if old != &fingerprint {
                    return Err(RpcError::new(
                        4001,
                        "request_conflict",
                        "Mutation request identity was reused with different options",
                    ));
                }
                return Ok(value.clone());
            }
            let expected = params["expected_revision"]
                .as_u64()
                .ok_or_else(|| RpcError::invalid("expected_revision is required"))?;
            if expected != view.revision {
                return Err(RpcError::fenced(
                    "revision_conflict",
                    "Session changed; resume before editing",
                    &view,
                ));
            }
        }
        let action = if operation == "model" { "set_session_model" } else { "rename_session" };
        let authorized_summary = summary.clone();
        self.member_session_publication(peer.member, &authorized_summary, &[action], || {
            if operation == "model" {
                if view.running {
                    return Err(RpcError::fenced(
                        "session_busy",
                        "Change the model after the turn finishes",
                        &view,
                    ));
                }
                let expected = params["expected_generation"]
                    .as_u64()
                    .ok_or_else(|| RpcError::invalid("expected_generation is required"))?;
                if expected != view.generation {
                    return Err(RpcError::fenced(
                        "stale_generation",
                        "Session execution changed",
                        &view,
                    ));
                }
                let provider_name = optional_string(payload, "provider")?;
                if peer.member.is_some() && provider_name.is_some_and(|name| {
                    !matches!(name, "" | "current") && name != provider_label(&self.provider())
                }) {
                    return Err(RpcError::unsupported("Only the gateway’s configured provider is available"));
                }
                let selected = provider_name.map(|provider| {
                    self.select_model_provider(provider, peer.local_native)
                }).transpose()?;
                reject_options(payload, &["reasoning", "confirm"])?;
                let model = required_string(payload, "model")?;
                if model.trim().is_empty() || model.len() > 256 {
                    return Err(RpcError::invalid("model must contain 1-256 bytes"));
                }
                let mut saved = settings.clone();
                if config.model != model {
                    saved.generation_options.provider_group = None;
                }
                if let Some(route) = &selected {
                    saved.model_endpoint.clone_from(&route.endpoint);
                    saved.generation_options.provider_group.clone_from(&route.group);
                }
                saved.model = Some(model.into());
                if let Some(value) = payload.get("generation_options") {
                    saved.generation_options = serde_json::from_value(value.clone()).map_err(|e| RpcError::invalid(e.to_string()))?;
                    saved.generation_options.validate().map_err(|e| RpcError::invalid(e.to_string()))?;
                }
                if let Some(group) = selected.as_ref().and_then(|route| route.group.as_ref()) {
                    saved.generation_options.provider_group = Some(group.clone());
                }
                let target = selected.as_ref().map_or(&*config, |route| &route.config);
                let group = saved.generation_options.provider_group.as_deref();
                if peer.member.is_some() && group != settings.generation_options.provider_group.as_deref() && group.is_some() {
                    return Err(RpcError::unsupported("Provider group changes require the private profile client"));
                }
                if target.kind == mercury_engine::ProviderKind::CliProxyApi {
                    let mut target = target.clone();
                    target.model = model.into();
                    target.validate_model_route(group)
                        .map_err(|error| RpcError::invalid(error.to_string()))?;
                    if saved.model_endpoint.is_none()
                        && (provider_name.is_some_and(|name| !name.is_empty()) || group.is_some())
                    {
                        saved.model_endpoint = Some(provider_catalog::ModelEndpoint::new(None, &target).map_err(RpcError::internal)?);
                    }
                } else if group.is_some() {
                    return Err(RpcError::invalid("Provider groups require CLIProxyAPI"));
                }
                if saved.model_endpoint != settings.model_endpoint
                    && view.authority.receipts.iter().any(|receipt| receipt.status != "terminal")
                {
                    return Err(RpcError::fenced("session_busy", "Settle queued turns before changing providers", &view));
                }
                saved.metadata_revision += 1;
                saved.save(&session.dir).map_err(RpcError::internal)?;
                *settings = saved;
                if let Some(route) = selected { *config = route.config; }
                config.model = model.into();
            } else {
                let title = required_string(payload, "title")?;
                if title.trim().is_empty() || title.chars().count() > 200 {
                    return Err(RpcError::invalid("title must contain 1-200 characters"));
                }
                let mut saved = settings.clone();
                saved.metadata_revision += 1;
                if saved.model_endpoint.is_none() && saved.generation_options.provider_group.is_some() {
                    // An unbound chat can inherit a group on reopen. Keep its stored choice on rename.
                    saved.generation_options.provider_group =
                        Settings::read(&session.dir).map_err(RpcError::internal)?.generation_options.provider_group;
                }
                saved.save(&session.dir).map_err(RpcError::internal)?;
                settings.metadata_revision = saved.metadata_revision;
                *summary = self
                    .library
                    .rename_session(&id, title)
                    .map_err(RpcError::internal)?;
            }
            Ok(())
        })?;
        view.revision += 1;
        let receipt = json!({"session_id":id,"operation":operation,"revision":view.revision,"execution_generation":view.generation,"ok":true});
        if let Some(request_id) = request_id {
            view.mutations
                .push_back((request_id.into(), fingerprint, receipt.clone()));
            while view.mutations.len() > 256 {
                view.mutations.pop_front();
            }
        }
        drop(view);
        drop(config);
        drop(settings);
        drop(summary);
        self.emit(&session, "session.updated", receipt.clone());
        self.emit(&session, "session.info", self.info(&session));
        Ok(receipt)
    }

    /// `session.cwd.set`: re-root an idle session's file tools at a new
    /// directory. The live engine (and cached member variants) move first,
    /// then the persisted settings, so tools never run from a directory the
    /// saved session does not name. Refresh the `session.info` view after.
    async fn set_session_cwd(&self, params: &Value, peer: &Peer) -> RpcResult {
        let raw = required_string(params, "cwd")?;
        let raw = raw.trim();
        if raw.is_empty() {
            return Err(RpcError::invalid("cwd required"));
        }
        let expanded = if raw == "~" {
            std::env::var_os("HOME").map(std::path::PathBuf::from)
        } else if let Some(rest) = raw.strip_prefix("~/") {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(rest))
        } else {
            Some(std::path::PathBuf::from(raw))
        };
        let Some(candidate) = expanded else {
            return Err(RpcError::invalid("cwd home directory is not available"));
        };
        if !candidate.is_absolute() {
            return Err(RpcError::invalid("cwd must be an absolute path"));
        }
        let target = fs::canonicalize(&candidate)
            .map_err(|error| RpcError::invalid(format!("cwd cannot be opened: {error}")))?;
        if !target.is_dir() {
            return Err(RpcError::invalid("cwd must be an existing directory"));
        }
        let session = self.attached(params, peer).await?;
        self.require_admission()?;
        {
            let view = lock(&session.view);
            if view.running {
                return Err(RpcError::fenced(
                    "session_busy",
                    "Change the working directory after the turn finishes",
                    &view,
                ));
            }
        }
        let previous = lock(&session.settings).cwd.clone();
        {
            // Lock order matches run_turn: engine, then member engines, then
            // view. A turn admitted in the gap is refused here, before tools
            // move, instead of running from the old root.
            let mut engine = session.engine.lock().await;
            {
                let view = lock(&session.view);
                if view.running {
                    return Err(RpcError::fenced(
                        "session_busy",
                        "Change the working directory after the turn finishes",
                        &view,
                    ));
                }
            }
            engine.set_workspace_root(&target).map_err(RpcError::internal)?;
            let mut members = session.member_engines.lock().await;
            for variant in members.values_mut() {
                variant.set_workspace_root(&target).map_err(RpcError::internal)?;
            }
        }
        // The lock order is shared with info(): summary, settings, config, view.
        let save_result = {
            let _summary = lock(&session.summary);
            let mut settings = lock(&session.settings);
            let _config = lock(&session.config);
            let mut view = lock(&session.view);
            let mut saved = settings.clone();
            saved.cwd = Some(target.clone());
            saved.cwd_explicit = true;
            saved.metadata_revision += 1;
            if let Some(policy) = &mut saved.shell_policy {
                policy.cwd = target.clone();
            }
            let result = saved.save(&session.dir);
            if result.is_ok() {
                *settings = saved;
                view.revision += 1;
            }
            result
        };
        if let Err(error) = save_result {
            if let Some(previous) = previous {
                let mut engine = session.engine.lock().await;
                let _ = engine.set_workspace_root(&previous);
                let mut members = session.member_engines.lock().await;
                for variant in members.values_mut() {
                    let _ = variant.set_workspace_root(&previous);
                }
            }
            return Err(RpcError::internal(error));
        }
        let info = self.info(&session);
        self.emit(&session, "session.info", info.clone());
        Ok(info)
    }

    fn hold_hosted_turn_unknown(
        &self,
        session: &LiveSession,
        id: &str,
        view: &mut View,
        admission: &Receipt,
        cause: HostedTurnUncertainty,
    ) {
        let Some(claim) = peer_routes::active_claim(view, admission) else {
            return;
        };
        let (reason, message) = match cause {
            HostedTurnUncertainty::LeaseExpired => ("room_lease_expired", "The hosted room execution lease ended"),
            HostedTurnUncertainty::EffectUnconfirmed => ("hosted_effect_unconfirmed", "A dispatched tool has an unconfirmed outcome"),
        };
        let mut authority = view.authority.clone();
        let receipt = &mut authority.receipts[claim];
        receipt.status = "unknown".into();
        receipt.turn_index = None;
        receipt.result = Some(json!({"status":"unknown","reason":reason,"unknown_execution":true}));
        authority.cancel_unavailable_hosted_queue(self.hosted_rooms);
        let failed = authority.persist(&session.writer, None).err();
        // A failed write leaves the started claim on disk. Recovery also marks it unknown.
        view.authority = authority;
        view.revision += 1;
        view.running = false;
        view.started = None;
        view.cancel = None;
        view.current_admission = None;
        view.corrections = None;
        view.correction_receipts.clear();
        if let Some(error) = failed {
            self.emit_locked(session, id, view, "error", json!({"message":format!("Could not save unknown room execution: {error:#}")}));
        }
        self.emit_locked(
            session, id, view, "message.complete",
            json!({"text":"","status":"unknown","error":message,"partial":true}),
        );
    }

    async fn run_turn(
        self: Arc<Self>,
        session: Arc<LiveSession>,
        mut config: Config,
        mut admission: Receipt,
        cancel: CancellationToken,
    ) -> bool {
        let governed = self.governed_memory_selected().unwrap_or(true);
        let restricted = admission.member_turn.is_some() || governed;
        let summary = lock(&session.summary).clone();
        let id = summary.id.clone();
        if self.publish_member_turn(admission.member_turn.as_ref(), || ()).is_err() {
            let mut view = lock(&session.view);
            let mut authority = view.authority.clone();
            if let Some(receipt) = authority.receipts.iter_mut().find(|receipt| receipt.id == admission.id) {
                receipt.status = "parked".into();
                receipt.turn_index = None;
                if let Some(group) = &admission.group {
                    authority.cancel_group(&group.round);
                }
                match authority.persist(&session.writer, None) {
                    Ok(()) => {
                        view.authority = authority;
                        view.revision += 1;
                    }
                    Err(error) => {
                        eprintln!("Could not park turn {}: {error:#}", admission.id);
                        self.emit_locked(&session, &id, &mut view, "error",
                            json!({"message":"Could not save parked turn"}));
                    }
                }
            }
            view.running = false;
            view.current_admission = None;
            view.cancel = None;
            view.started = None;
            view.corrections = None;
            drop(view);
            self.emit(&session, "session.info", self.info(&session));
            return false;
        }
        config.model.clone_from(&admission.model);
        let judge_config = admission.loop_occurrence.as_ref().map(|_| config.clone());
        let selected_memory = if restricted {
            profile_memory::Selected::default()
        } else {
            self.selected_memory_for(&summary).await
        };
        #[cfg(feature = "reliquary")]
        let governed_query = governed.then(|| governed_memory::turn_query(&self, &session, &admission)).flatten();
        #[cfg(feature = "reliquary")]
        let governed_revision = governed_query.as_ref().map(|(_, revision)| *revision);
        let hosted_lease_expires_at_ms = {
            let mut view = lock(&session.view);
            if peer_routes::active_claim(&view, &admission).is_none() {
                eprintln!("Cannot start stale turn {}", admission.id);
                return false;
            }
            if view.authority.route.check_hosted_execution(self.hosted_rooms).is_err() {
                self.hold_hosted_turn_unknown(&session, &id, &mut view, &admission, HostedTurnUncertainty::LeaseExpired);
                return false;
            }
            view.authority.route.hosted_room.as_ref().map(|lease| lease.expires_at_ms)
        };
        let deadline = hosted_lease_expires_at_ms.map(|expires_at_ms| {
            let millis = expires_at_ms.saturating_sub(chrono::Utc::now().timestamp_millis());
            tokio::time::Instant::now() + Duration::from_millis(millis.max(0) as u64)
        });
        let hosted = deadline.is_some();
        let deadline_elapsed = || deadline.is_some_and(|at| tokio::time::Instant::now() >= at);
        let timer_lifetime = CancellationToken::new();
        let _stop_timer = timer_lifetime.clone().drop_guard();
        if let Some(deadline) = deadline {
            let cancel = cancel.clone();
            self.gateway_tasks.spawn(async move {
                tokio::select! {
                    _ = timer_lifetime.cancelled() => {},
                    _ = tokio::time::sleep_until(deadline) => cancel.cancel(),
                }
            });
        }
        let controls = mercury_engine::TurnControls {
            restricted,
            unattended: admission.unattended,
            corrections: lock(&session.view).corrections.as_ref().map(|(_, receiver)| receiver.clone()),
            clarify: admission.channel.as_ref().is_some_and(|policy| policy.interactive),
            volatile_history: hosted,
            hosted_lease_expires_at_ms,
            channel_tools: admission.channel.as_ref().is_some_and(|policy| policy.tools),
            model_route_pinned: admission.model_route_pinned.unwrap_or_else(|| {
                // Scheduled receipts from before fallback support keep their original route policy.
                admission.input_id.as_deref().is_some_and(|id| id.starts_with("cron:"))
                    && lock(&session.settings).source == "scheduled"
            }) || admission.channel.as_ref().is_some_and(|channel| channel.model_route_pinned),
            delegate_wire: None,
            channel_policy: admission.channel.as_ref().map(|channel| channel.policy.clone()).unwrap_or_default(),
            on_approval_mode: Some(Box::new({
                let shared = self.clone();
                let session = session.clone();
                let admission_id = admission.id.clone();
                move |mode: &str| {
                    let mut view = lock(&session.view);
                    if !view.running || view.current_admission.as_deref() != Some(admission_id.as_str()) {
                        return;
                    }
                    view.turn_approval_mode = Some(mode.to_owned());
                    drop(view);
                    shared.emit(&session, "session.info", shared.info(&session));
                }
            })),
        };
        let feedback_stop = cancel.child_token();
        let _feedback_lifetime = feedback_stop.clone().drop_guard();
        let mut stream = TurnStream {
            actor: admission.actor.clone().unwrap_or_else(|| EffectActor::producer("recovered")),
            workspace: admission.workspace.clone(),
            first_tool_feedback: admission.channel.as_mut()
                .and_then(|channel| channel.first_tool_feedback.take())
                .map(|feedback| (feedback, feedback_stop.clone())),
            approval_context: admission.channel.as_ref().and_then(|channel| channel.approval_context.clone()),
            unattended: admission.unattended || admission.channel.as_ref().is_some_and(|policy| !policy.interactive),
            id: admission.id.clone(),
            segment: 0,
            offset: 0,
            sealed: std::collections::HashSet::new(),
            tools: std::collections::HashSet::new(),
            results: std::collections::HashSet::new(),
        };
        self.emit(&session, "message.start", json!({"turn_id":stream.id}));
        self.emit(&session, "session.info", self.info(&session));
        let (tx, rx) = async_channel::bounded(1024);
        let python = if restricted { None } else { tokio::select! {
            biased;
            _ = cancel.cancelled() => None,
            memory = self.prepare_python_memory(&session, &admission) => memory,
            // The provider may be busy in another chat. Run this turn without recall.
            _ = tokio::time::sleep(Duration::from_secs(60)) => None,
        }};
        let mut engine = session.engine.lock().await;
        let initial_count = engine.history().turns.len();
        let mut members = session.member_engines.lock().await;
        let preparation: Result<()> = (|| {
            if let Some(member) = &admission.group {
                ensure!(self.library.bots()?.iter().any(|bot| bot.name == member.name), "Group member no longer exists");
                if !members.contains_key(&member.name) {
                    let profile = self.library.bot_profile(&member.name)?;
                    let variant = engine.profile_variant(&profile, &id)?;
                    if let Some(controls) = variant.process_controls() { lock(&session.member_controls).insert(member.name.clone(), controls); }
                    members.insert(member.name.clone(), variant);
                }
            }
            Ok(())
        })();
        if let Some(member) = &admission.group
            && let Some(target) = members.get_mut(&member.name)
            && let Ok(profile) = self.library.bot_profile(&member.name)
        {
            target.set_plugin_runtime(self.plugin_runtime(&profile).await);
        }
        let prior = engine.history().clone();
        let (result, mut history, reasoning_summaries, effective_route) = if let Err(error) = preparation {
            (Err(error), prior.clone(), Vec::new(), None)
        } else {
            let target = if let Some(member) = &admission.group {
                let target = members.get_mut(&member.name).expect("prepared member");
                target.accept_committed_history(prior.clone());
                target
            } else { &mut *engine };
            let prompt = match &admission.group {
                Some(member) if member.first => format!("{}\u{2063}{}\u{2063}\n\n(Group chat \"{}\": you are {}. Reply in your own voice; the other members answer after you.)", admission.text, member.display, member.title, member.display),
                _ if admission.peer_admission.is_some() => mercury_engine::references::inert(&admission.text),
                _ => admission.text.clone(),
            };
            if restricted {
                let mut visible = prior.clone();
                visible.restrict_to_text();
                target.accept_committed_history(visible);
                target.clear_native_query();
                target.set_python_memory(None);
                #[cfg(feature = "reliquary")]
                if let Some((query, _)) = &governed_query {
                    target.set_native_memory(true, Some(query.clone()));
                }
            }
            if !restricted && !lock(&session.settings).is_telegram_session() {
                selected_memory.configure_turn(target, &self.library, &session, &mut admission);
                target.set_python_memory(python.clone());
            }
            if hosted {
                let mut view = lock(&session.view);
                if peer_routes::active_claim(&view, &admission).is_none() {
                    return false;
                }
                if deadline_elapsed() || view.authority.route.check_hosted_execution(self.hosted_rooms).is_err() {
                    target.clear_native_query();
                    target.set_python_memory(None);
                    self.hold_hosted_turn_unknown(&session, &id, &mut view, &admission, HostedTurnUncertainty::LeaseExpired);
                    return false;
                }
            }
            let mut result = {
                let future = target.run_controlled_turn(config, admission.options.clone(), prompt, admission.attachments.clone(), tx, cancel.clone(), controls);
                tokio::pin!(future);
                let mut recheck = tokio::time::interval(Duration::from_millis(200));
                loop {
                    tokio::select! {
                        result=&mut future => break result,
                        _=recheck.tick(), if restricted => {
                            if self.publish_member_turn(admission.member_turn.as_ref(), || ()).is_err() {
                                cancel.cancel();
                            }
                            #[cfg(feature = "reliquary")]
                            if admission.member_turn.is_none()
                                && let (Some(route), Some(login), Some(revision)) = (
                                    admission.governed_memory.as_ref(), admission.verified_login.as_ref(), governed_revision
                                )
                                && self.check_protected(route, login, reliquary_governance::Permission::Recall).ok()
                                    != Some(revision)
                            {
                                cancel.cancel();
                            }
                        },
                        event=rx.recv() => if !restricted && let Ok(event)=event {
                            self.handle_worker_event(&session, event, &mut stream, &cancel, hosted);
                        },
                    }
                }
            };
            target.clear_native_query();
            target.set_python_memory(None);
            let abandoned = result.is_err() || target.history().turns.get(initial_count).is_some_and(|turn|
                matches!(turn.status, Status::Interrupted | Status::Failed(_)));
            if (hosted || (!restricted && abandoned && !self.shutdown.is_cancelled()))
                && let Err(error) = target.release_abandoned_turn(initial_count).await
            {
                if hosted {
                    result = Err(anyhow::Error::new(mercury_engine::HostedEffectUnconfirmed)
                        .context(format!("Could not settle hosted processes: {error:#}")));
                } else {
                    self.emit(&session, "error", json!({"message":format!("Could not release abandoned processes: {error:#}")}));
                }
            }
            (
                result,
                target.history().clone(),
                target.take_reasoning_summaries(),
                target.effective_route().cloned(),
            )
        };
        feedback_stop.cancel();
        while let Ok(event) = rx.try_recv() {
            if !restricted {
                self.handle_worker_event(&session, event, &mut stream, &cancel, hosted);
            }
        }
        if restricted {
            let turn = history.turns.get(initial_count).cloned();
            history = prior.clone();
            history.turns.extend(turn);
            engine.accept_committed_history(prior.clone());
        } else if admission.group.is_some() {
            engine.accept_committed_history(history.clone());
        }
        drop(members);
        let mut committing_engine = (hosted || admission.loop_occurrence.is_some()).then_some(engine);
        let unconfirmed_effect = result.as_ref().is_err_and(|error| error.is::<mercury_engine::HostedEffectUnconfirmed>());
        let (status, error) = match result {
            Err(error) => ("error", Some(format!("{error:#}"))),
            Ok(()) => match history.turns.get(initial_count).map(|t| &t.status) {
                None if cancel.is_cancelled() => ("interrupted", None),
                Some(Status::Complete) => ("complete", None),
                Some(Status::Interrupted) => ("interrupted", None),
                Some(Status::Failed(message)) => ("error", Some(message.clone())),
                _ => (
                    "error",
                    Some("The Rust runtime ended without a terminal status".into()),
                ),
            },
        };
        let text = history
            .turns
            .get(initial_count)
            .and_then(|turn| {
                turn.entries.iter().rev().find_map(|entry| match entry {
                    Entry::Assistant { text, .. } => Some(text.clone()),
                    _ => None,
                })
            })
            .unwrap_or_default();
        let verdict = if status == "complete" && let Some(config) = &judge_config {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => None,
                verdict = self.loop_until_verdict(&session, &admission, config, &text) => verdict,
            }
        } else {
            None
        };
        let error = if restricted {
            error.map(|_| "The configured model did not complete this turn".to_owned())
        } else {
            error
        };
        let mut payload =
            json!({"text":text,"status":status,"error":error,"partial":status!="complete"});
        if !restricted && let Some(route) = effective_route {
            payload["route"] = json!(route);
        }
        let mut capture = if admission.ordinary_chat && (selected_memory.native() || admission.governed_memory.is_some()) {
            self.pending_memory_capture(&session, &admission, initial_count, &history, reasoning_summaries)
        } else { None };
        if status != "complete" && let Some(capture) = capture.as_mut() {
            capture.memory_retention = None;
        }
        let has_capture = capture.is_some();
        let committed_ns = if status == "complete" {
            chrono::Utc::now().timestamp_nanos_opt().map(|ns| ns.max(admission.admitted_ns))
        } else {
            None
        };
        let python_capture = self.pending_python_delivery(
            &session, &admission, initial_count, &history, committed_ns, python.as_ref(),
        );
        let has_python_capture = python_capture.is_some();
        {
            let mut view = lock(&session.view);
            let Some(claim) = peer_routes::active_claim(&view, &admission) else {
                if let Some(engine) = committing_engine.as_mut() {
                    engine.accept_committed_history(prior);
                }
                eprintln!("Discarded completion for stale turn {}", admission.id);
                return false;
            };
            if hosted && (unconfirmed_effect || deadline_elapsed() || view.authority.route.check_hosted_execution(self.hosted_rooms).is_err()) {
                if let Some(engine) = committing_engine.as_mut() {
                    engine.accept_committed_history(prior);
                }
                let cause = if unconfirmed_effect { HostedTurnUncertainty::EffectUnconfirmed } else { HostedTurnUncertainty::LeaseExpired };
                self.hold_hosted_turn_unknown(&session, &id, &mut view, &admission, cause);
                return false;
            }
            let open_round = view.open_group_round(admission.group.as_ref().map(|group| group.round.as_str()));
            let mut authority = view.authority.clone();
            view.revision += 1;
            let receipt = &mut authority.receipts[claim];
            if let Some(channel) = &mut receipt.channel {
                channel.first_tool_feedback = None;
            }
            receipt.status = "terminal".into();
            receipt.outcome = Some(status.into());
            receipt.result = Some(payload.clone());
            receipt.capture = capture;
            receipt.committed_ns = committed_ns;
            receipt.python_delivery = python_capture;
            if status != "complete" && let Some(group) = &admission.group { authority.cancel_group(&group.round); }
            if let Some(occurrence) = &admission.loop_occurrence
                && let Some(state) = authority.session_loop.as_mut()
            {
                let outcome = if cancel.is_cancelled() { "interrupted" } else { status };
                let verdict = verdict.map(|mut judgment| {
                    judgment.admission_floor = Some(authority.receipts.len());
                    judgment
                });
                state.settle(occurrence, outcome, &text, verdict, chrono::Utc::now().timestamp_millis());
            }
            let route = authority.route.clone();
            let check_hosted_commit = || {
                ensure!(
                    !deadline_elapsed() && route.check_hosted_execution(self.hosted_rooms).is_ok(),
                    peer_routes::HostedCommitExpired,
                );
                Ok(())
            };
            let publish = || {
                if hosted {
                    authority.persist_checked(&session.writer, &history, &check_hosted_commit)
                } else {
                    authority.persist(&session.writer, Some(&history))
                }
            };
            #[cfg(feature = "reliquary")]
            let publication = if admission.member_turn.is_none()
                && let (Some(route), Some(login), Some(revision)) = (
                    admission.governed_memory.as_ref(), admission.verified_login.as_ref(), governed_revision
                )
            {
                self.publish_protected_turn(route, login, revision, publish)
            } else {
                self.publish_member_turn(admission.member_turn.as_ref(), publish).map_err(anyhow::Error::from)
            };
            #[cfg(not(feature = "reliquary"))]
            let publication = self.publish_member_turn(admission.member_turn.as_ref(), publish).map_err(anyhow::Error::from);
            let commit = match publication {
                Ok(result) => result,
                Err(_) => {
                    payload = json!({"text":"","status":"interrupted","error":"Teams access changed","partial":true});
                    if let Some(receipt) = authority.receipts.iter_mut().find(|receipt| receipt.id == admission.id) {
                        receipt.outcome = Some("interrupted".into());
                        receipt.turn_index = None;
                        receipt.committed_ns = None;
                        receipt.capture = None;
                        receipt.python_delivery = None;
                        receipt.result = Some(payload.clone());
                    }
                    if let Some(group) = &admission.group { authority.cancel_group(&group.round); }
                    history = prior.clone();
                    if hosted {
                        authority.persist_checked(&session.writer, &history, &check_hosted_commit)
                    } else {
                        authority.persist(&session.writer, None)
                    }
                }
            };
            if let Err(error) = commit {
                if let Some(engine) = committing_engine.as_mut() {
                    engine.accept_committed_history(prior);
                }
                if error.is::<peer_routes::HostedCommitExpired>() {
                    self.hold_hosted_turn_unknown(&session, &id, &mut view, &admission, HostedTurnUncertainty::LeaseExpired);
                    return false;
                }
                // A failed commit leaves the on-disk claim uncertain. Fence this
                // session until the owner reopens and reconciles it: the reopen
                // marks the started receipt unknown instead of retrying the turn.
                let cause = storage_notice::cause(&error);
                eprintln!("Could not commit turn {}: {error:#}", admission.id);
                if let Some(receipt) = view.authority.receipts.iter_mut().find(|receipt| receipt.id == admission.id) {
                    receipt.status = "unknown".into();
                }
                view.running = false;
                view.cancel = None;
                // The reply already streamed to the client is real output, but it is not
                // durable. Say so on the terminal frame rather than a bare error, and never
                // offer a resume that would come back without it.
                self.emit_scoped_locked(&session, &id, &mut view, "message.complete", json!({
                    "text": payload["text"].clone(),
                    "status": "error",
                    "error": storage_notice::unsaved_warning(cause),
                    "partial": true,
                    "saved": false,
                    "code": cause.code(),
                    "turn_id": admission.id,
                }), EventScope::Session);
                drop(view);
                self.emit(&session, "session.info", self.info(&session));
                return false;
            }
            view.history = history.clone();
            view.authority = authority;
            let questions: Vec<_> = std::mem::take(&mut view.clarifications).into_keys().collect();
            self.messaging.close_requests(&id, &questions);
            view.corrections = None;
            // The turn's tool approvals end with it. A draft review outlives it until answered or expired.
            let (reviews, approvals): (BTreeMap<_, _>, BTreeMap<_, _>) = std::mem::take(&mut view.approvals)
                .into_iter()
                .partition(|(_, approval)| matches!(approval.action, ApprovalAction::Identity { .. }));
            view.approvals = reviews;
            for approval in approvals.values() {
                approval.timeout.cancel();
                approval.decline();
            }
            let cancelled: Vec<_> = approvals.into_keys().collect();
            if !cancelled.is_empty() {
                self.emit_locked(&session, &id, &mut view, "approval.cancelled",
                    json!({"session_id":id,"stored_session_id":id,"reason":status,"cancelled_count":cancelled.len(),"request_ids":cancelled}));
            }
            self.skill_curator.note_activity();
            view.running = false;
            view.cancel = None;
            view.started = None;
            // Publish under the same lock as the idle transition. A client reacting
            // to completion must see the committed receipt and consistent snapshot.
            self.emit_locked(&session, &id, &mut view, "message.complete", payload);
            view.current_admission = None;
            self.emit_group_round_settlement_locked(&session, &id, &mut view, open_round);
        }
        drop(committing_engine);
        if restricted { session.engine.lock().await.accept_committed_history(history); }
        if admission.loop_occurrence.is_some() { self.scheduler_notify.notify_one(); }
        if has_capture { self.memory.wake.notify_one(); }
        if has_python_capture { self.schedule_python_delivery(&id); }
        match self.library.touch_session(&id) {
            Ok(summary)=>*lock(&session.summary)=summary,
            Err(error)=>{
                // The conversation above is durable; only the catalog row lagged. Report it as a
                // warning so a client keeps showing the saved reply, and keep the raw cause in
                // the operator log instead of the client frame (it can name storage paths).
                eprintln!("Catalog update failed for {id}: {error:#}");
                self.emit(&session,"message.warning",json!({
                    "message":storage_notice::catalog_warning(),
                    "code":"catalog_update_failed",
                    "saved":true,
                    "session_id":id.as_str(),
                }));
            }
        }
        self.emit(&session, "session.info", self.info(&session));
        true
    }

    fn handle_worker_event(
        self: &Arc<Self>,
        session: &Arc<LiveSession>,
        event: Event,
        stream: &mut TurnStream,
        cancel: &CancellationToken,
        hosted: bool,
    ) {
        // A hosted result becomes visible when the current lease commits it.
        // Hosted work runs unattended, so tool approval is still declined.
        if hosted {
            if let Event::Approval { answer, .. } = event {
                let _ = answer.try_send(false);
            }
        } else {
            self.handle_event(session, event, stream, cancel);
        }
    }

    fn handle_event(
        self: &Arc<Self>,
        session: &Arc<LiveSession>,
        event: Event,
        stream: &mut TurnStream,
        cancel: &CancellationToken,
    ) {
        match event {
            Event::Subagent(progress) => self.emit(session, "subagent.progress", serde_json::to_value(&progress).unwrap_or_default()),
            Event::MemoryRecall(status) => self.emit(session, "memory.recall", serde_json::to_value(status).unwrap_or_default()),
            // The stock gateway sends `session.usage` with a `usage` object; this one describes the latest request.
            Event::Usage(record) => {
                let mut usage = usage_fields(&record.model, &record.usage);
                if let Some(tier) = record.cache_ttl {
                    usage["cache_ttl"] = json!(tier);
                }
                self.emit(session, "session.usage", json!({"usage": usage, "latest": true}))
            }
            Event::Warning(message) => self.emit(session, "message.warning", json!({"message":message})),
            Event::Clarification { question, choices, answer } => {
                if stream.unattended {
                    return;
                }
                let request = new_id();
                let id = lock(&session.summary).id.clone();
                let mut view = lock(&session.view);
                let payload = json!({"kind":"clarification","request_id":request,"execution_generation":view.generation,
                    "question":question,"choices":choices});
                view.clarifications.insert(request, Clarification {
                    payload:payload.clone(), expires_ms:chrono::Utc::now().timestamp_millis() + 300_000, answer,
                });
                self.emit_locked(session, &id, &mut view, "clarify.request", payload);
            }
            Event::Correction { text } => {
                self.emit(session,"message.correction",json!({"text":text,"turn_id":stream.id,"segment":stream.segment}));
                stream.segment += 1;
                stream.offset = 0;
            }
            Event::Text(text) => {
                let id = lock(&session.summary).id.clone();
                let mut view = lock(&session.view);
                // A resume at this sequence must include the text that the peer will skip on replay.
                if let Some(Entry::Assistant { text: partial, .. }) = view.history.turns.last_mut().and_then(|turn| turn.entries.last_mut()) {
                    partial.push_str(&text);
                }
                self.emit_locked(session, &id, &mut view, "message.delta", json!({"text":text,"turn_id":stream.id,"segment":stream.segment,"offset":stream.offset}));
                stream.offset += text.encode_utf16().count();
            }
            Event::Snapshot(history) => {
                if let Some(turn) = history.turns.last() {
                    for (index, entry) in turn.entries.iter().enumerate() {
                        match entry {
                            Entry::User { .. } => {}
                            Entry::Assistant { text, calls, .. } => {
                                if !calls.is_empty()
                                    && !text.is_empty()
                                    && stream.sealed.insert(index)
                                {
                                    self.emit(session,"message.interim",json!({"text":text,"already_streamed":true,"turn_id":stream.id,"segment":stream.segment}));
                                    stream.segment += 1;
                                    stream.offset = 0;
                                }
                                for call in calls {
                                    if stream.tools.insert(call.id.clone()) {
                                        if let Some((feedback, stop)) = stream.first_tool_feedback.take()
                                            && !stop.is_cancelled()
                                        {
                                            feedback(stop);
                                        }
                                        self.emit(session,"tool.start",json!({"tool_id":call.id,"name":call.name,"args":serde_json::from_str::<Value>(&call.arguments).unwrap_or(Value::Null),"args_text":call.arguments}));
                                    }
                                }
                            }
                            Entry::Tool {
                                id, name, result, ..
                            } => {
                                if stream.results.insert(id.clone()) {
                                    self.emit(session,"tool.complete",json!({"tool_id":id,"name":name,"result":serde_json::from_str::<Value>(result).unwrap_or_else(|_|json!(result)),"result_text":result}));
                                }
                            }
                        }
                    }
                }
                lock(&session.view).history = history;
            }
            Event::Approval { call, answer } => {
                if stream.unattended { let _ = answer.try_send(false); return; }
                let tool = messaging::tool_key(&call.name, &call.arguments).ok();
                if let (Some(context), Some(tool)) = (&stream.approval_context, &tool)
                    && context.authorized(tool)
                {
                    let _ = answer.try_send(true);
                    return;
                }
                let expires_ms = chrono::Utc::now().timestamp_millis() + 300_000;
                let id = new_id();
                let timeout = CancellationToken::new();
                let mut command = format!("{}({})", call.name, call.arguments);
                let key = lock(&session.config).api_key.clone();
                if !key.is_empty() {
                    command = command.replace(&key, "[redacted]");
                }
                let session_id = lock(&session.summary).id.clone();
                {
                    let mut view = lock(&session.view);
                    let identity = view.authority.receipts.iter()
                        .find(|receipt| receipt.id == stream.id)
                        .and_then(|receipt| receipt.effect_identity(&self.profile_id, &session_id, view.authority.route.generation))
                        .unwrap_or_else(|| EffectIdentity {
                            profile: self.profile_id.clone(),
                            session: session_id.clone(),
                            workspace: stream.workspace.clone(),
                            actor: stream.actor.clone(),
                            execution_generation: view.generation,
                            route_generation: Some(view.authority.route.generation),
                        });
                    let payload = json!({"kind":"approval","prompt_id":id,"request_id":id,"execution_generation":view.generation,
                        "choices":["once","deny"],"allow_session":false,"allow_permanent":false,"tool_name":call.name,
                        "command":command,"description":"Approve this Rust tool call once?","timeout_s":300});
                    view.approvals.insert(
                        id.clone(),
                        Approval {
                            payload: payload.clone(),
                            action: ApprovalAction::Tool(answer),
                            tool,
                            expires_ms,
                            timeout: timeout.clone(),
                            identity: Some(identity),
                        },
                    );
                    self.emit_locked(session, &session_id, &mut view, "approval.request", payload);
                }
                // Legacy Desktop refreshes pending approval cards on session.info.
                self.emit(session, "session.info", self.info(session));
                let shared = self.clone();
                let session = session.clone();
                let cancel = cancel.clone();
                self.gateway_tasks.spawn(async move {
                    tokio::select! {
                        _=timeout.cancelled()=>return,
                        _=cancel.cancelled()=>return,
                        _=tokio::time::sleep(Duration::from_secs(300))=>{},
                    }
                    let mut view = lock(&session.view);
                    if let Some(approval) = view.approvals.remove(&id) {
                        approval.decline();
                        shared.emit_locked(
                            &session,
                            &session_id,
                            &mut view,
                            "approval.settled",
                            json!({"prompt_id":id,"request_id":id,"status":"expired"}),
                        );
                    }
                });
            }
        }
    }
}

enum HostedTurnUncertainty {
    LeaseExpired,
    EffectUnconfirmed,
}

struct TurnStream {
    first_tool_feedback: Option<(messaging::FirstToolFeedback, CancellationToken)>,
    unattended: bool,
    /// Carried from the admission so each approval names the actor that asked.
    actor: EffectActor,
    workspace: Option<String>,
    approval_context: Option<messaging::ToolApprovalContext>,
    id: String,
    segment: u64,
    offset: usize,
    sealed: std::collections::HashSet<usize>,
    tools: std::collections::HashSet<String>,
    results: std::collections::HashSet<String>,
}

fn required_string<'a>(params: &'a Value, name: &str) -> std::result::Result<&'a str, RpcError> {
    params[name]
        .as_str()
        .ok_or_else(|| RpcError::invalid(format!("{name} must be a string")))
}
fn optional_string<'a>(
    params: &'a Value,
    name: &str,
) -> std::result::Result<Option<&'a str>, RpcError> {
    if params[name].is_null() {
        Ok(None)
    } else {
        required_string(params, name).map(Some)
    }
}
fn reject_options(params: &Value, names: &[&str]) -> std::result::Result<(), RpcError> {
    for name in names {
        if let Some(value) = params.get(name)
            && !value.is_null()
            && value != &json!(false)
            && value != &json!([])
            && value != &json!("")
        {
            return Err(RpcError::unsupported(format!(
                "Explicit option {name} is not implemented by the Rust gateway"
            )));
        }
    }
    Ok(())
}

fn provider_label(config: &Config) -> &'static str {
    if config.kind == mercury_engine::ProviderKind::CliProxyApi {
        return config.kind.as_str();
    }
    if config.kind.is_commandcode() {
        return "commandcode";
    }
    let base = config.base_url.trim_end_matches('/');
    if mercury_engine::portal::is_portal(base) {
        "nous"
    } else if base == mercury_engine::OPENROUTER {
        "openrouter"
    } else if base.starts_with("https://api.anthropic.com/") || base.ends_with("/messages") {
        "anthropic"
    } else if base.starts_with("https://api.openai.com/") {
        "openai"
    } else {
        "openai-compatible"
    }
}
fn tool_names() -> Vec<String> {
    mercury_engine::tools::tool_specs()
        .iter()
        .filter_map(|tool| {
            tool.pointer("/function/name")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect()
}

fn shorten(value: &str, maximum: usize) -> String {
    value.chars().take(maximum).collect()
}
struct StoredConversation {
    history: History,
    authority: Option<Authority>,
}

fn read_record(dir: &Path) -> Result<StoredConversation> {
    let (history, authority) = mercury_engine::read_conversation(dir)?;
    let authority = authority.map(serde_json::from_value).transpose().context("Could not read conversation state")?;
    Ok(StoredConversation { history, authority })
}

fn read_history(dir: &Path) -> Result<History> {
    Ok(read_record(dir)?.history)
}
fn transcript_turn_id(sid: &str, turn_index: usize, receipt: Option<&Receipt>) -> String {
    receipt.map(|receipt| receipt.id.clone()).unwrap_or_else(|| format!("{sid}-turn-{turn_index}"))
}

// The transcript emits one prompt row per turn and one row per entry.
fn message_count(history: &History) -> usize {
    history.turns.iter().map(|turn| 1 + turn.entries.len()).sum()
}

fn transcript(sid: &str, history: &History, authority: Option<&Authority>) -> Vec<Value> {
    transcript_page::project(sid, history, authority, 0..message_count(history))
}

fn turn_transcript<'a>(
    history: &'a History, turn_index: usize, turn_id: &'a str, receipt: Option<&'a Receipt>,
    restored_at: Option<i64>, row_offset: usize, ordinals: std::ops::Range<usize>,
) -> impl Iterator<Item = Value> + 'a {
    let turn = &history.turns[turn_index];
    let compacted = u8::from(history.active_summary().is_some_and(|summary| turn_index < summary.through));
    transcript_page::entries(turn, receipt, restored_at, ordinals).map(move |(ordinal, entry, timestamp)| {
        #[cfg(test)]
        transcript_page::PROJECTED.set(transcript_page::PROJECTED.get() + 1);
        let mut message = match entry {
            None => json!({"role":"user","text":turn.prompt,"content":turn.prompt,
                "turn_index":turn_index,"attachments":turn.attachments,"model":turn.model,"status":turn.status}),
            Some(Entry::User { text }) => json!({"role":"user","text":text,"content":text}),
            Some(Entry::Assistant { text, calls, .. }) => {
                let mut message = json!({"role":"assistant","text":text,"content":text});
                if !calls.is_empty() {
                    message["tool_calls"] = json!(calls.iter().map(|call|json!({"id":call.id,"type":"function",
                        "function":{"name":call.name,"arguments":call.arguments}})).collect::<Vec<_>>());
                }
                message
            }
            Some(Entry::Tool { id, name, result, approved, .. }) => {
                json!({"role":"tool","text":result,"content":result,"tool_call_id":id,"name":name,"approved":approved})
            }
        };
        message["row_id"] = json!(row_offset + ordinal + 1);
        message["turn_id"] = json!(turn_id);
        message["message_id"] = json!(format!("{turn_id}-row-{ordinal}"));
        message["model"] = json!(turn.model);
        if let Some(timestamp) = timestamp {
            message["timestamp"] = json!(timestamp);
        }
        message["turn_status"] = receipt.map(|r| json!(r.outcome.as_deref().unwrap_or(&r.status))).unwrap_or_else(||json!(turn.status));
        message["compacted"] = json!(compacted);
        message
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExportFormat {
    Jsonl,
    Json,
    Markdown,
}

impl ExportFormat {
    fn normalized(self) -> &'static str {
        match self {
            Self::Jsonl => "jsonl",
            Self::Json => "json",
            Self::Markdown => "md",
        }
    }
}

fn export_format(params: &Value) -> std::result::Result<ExportFormat, RpcError> {
    match params.get("format") {
        None | Some(Value::Null) => Ok(ExportFormat::Json),
        Some(value) => {
            let raw = value
                .as_str()
                .ok_or_else(|| RpcError::invalid("format must be a string"))?;
            match raw.trim().to_ascii_lowercase().as_str() {
                "" | "jsonl" => Ok(if raw.trim().is_empty() { ExportFormat::Json } else { ExportFormat::Jsonl }),
                "json" | "snapshot" => Ok(ExportFormat::Json),
                "md" | "markdown" => Ok(ExportFormat::Markdown),
                token => Err(RpcError::invalid(format!(
                    "Unknown format '{token}' - expected one of: jsonl, json, md"
                ))),
            }
        }
    }
}

fn export_filename(session_id: &str, format: ExportFormat) -> String {
    let safe: String = session_id
        .chars()
        .filter(|ch| ch.is_alphanumeric() || *ch == '-' || *ch == '_')
        .collect();
    let safe = if safe.is_empty() { "session".to_owned() } else { safe };
    format!("hermes_session_{safe}.{}", format.normalized())
}

fn session_export_document(session_id: &str, info: &Value, messages: Vec<Value>) -> Value {
    json!({"id":session_id,"title":info["title"],"source":info["source"],"model":info["model"],
        "started_at":info["started_at"],"message_count":messages.len(),"messages":messages})
}

/// One page of the live transcript in the upstream `StoredTranscriptResult` shape.
/// Mercury pages its in-memory transcript by decimal-offset cursor (upstream cursors are
/// opaque lineage cursors); `reset` stays false because this live view has no rotated
/// segment. A `subagent_id` names a child this verb does not read here, so it answers
/// `available: false` with no rows, as upstream does for a foreign child.
fn stored_transcript_page(
    session_id: &str,
    params: &Value,
    session: &LiveSession,
) -> std::result::Result<Value, RpcError> {
    let limit = match params.get("limit") {
        None | Some(Value::Null) => 100usize,
        Some(value) => {
            let limit = value
                .as_u64()
                .ok_or_else(|| RpcError::invalid("limit must be an integer"))?;
            usize::try_from(limit)
                .ok()
                .filter(|limit| (1..=500).contains(limit))
                .ok_or_else(|| RpcError::invalid("limit must be between 1 and 500"))?
        }
    };
    let order = match params.get("order") {
        None | Some(Value::Null) => "oldest",
        Some(value) => match value.as_str() {
            Some(order @ ("oldest" | "latest")) => order,
            _ => return Err(RpcError::invalid("order must be oldest or latest")),
        },
    };
    if let Some(inline) = params.get("inline_images")
        && !inline.is_null()
        && !inline.is_boolean()
    {
        return Err(RpcError::invalid("inline_images must be a boolean"));
    }
    if let Some(subagent_id) = optional_string(params, "subagent_id")? {
        return Ok(json!({"session_id":session_id,"rows":[],"messages":[],"count":0,
            "next_cursor":null,"reset":false,"subagent_id":subagent_id,"available":false}));
    }
    let offset = match optional_string(params, "cursor")? {
        None => 0usize,
        Some(cursor) => cursor
            .parse::<usize>()
            .map_err(|_| RpcError::invalid("cursor was not issued by this read"))?,
    };
    let view = lock(&session.view);
    let total = message_count(&view.history);
    if offset > total {
        return Err(RpcError::invalid("cursor was not issued by this read"));
    }
    let end = offset.saturating_add(limit).min(total);
    let range = if order == "latest" { total - end..total - offset } else { offset..end };
    let mut rows = transcript_page::project(session_id, &view.history, Some(&view.authority), range);
    drop(view);
    if order == "latest" {
        rows.reverse();
    }
    for row in &mut rows {
        row["row_kind"] = json!("message");
    }
    let next_cursor = (end < total).then(|| end.to_string());
    let mut result = json!({"session_id":session_id,"count":rows.len(),
        "next_cursor":next_cursor,"reset":false});
    result["rows"] = Value::Array(rows);
    result["messages"] = result["rows"].clone();
    Ok(result)
}

/// Whether a settings/object key names a credential, so its string value
/// is scrubbed wholesale in a redacted export.
fn secret_named_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    ["password", "passwd", "passphrase", "secret", "token", "api_key", "apikey", "api-key",
        "access_key", "private_key", "authorization", "credential", "cookie"]
        .iter().any(|word| key.contains(word))
}

fn is_export_token_char(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')
}

/// Scrub common credential shapes from one export string: secret-named
/// `key=value` assignments, `<secret keyword> is <value>` prose, Bearer
/// tokens, and known token prefixes (`sk-`, `ghp_`, `AKIA…`). This is a
/// subset of upstream `agent.redact` force mode, applied only when the
/// caller asked for `redact: true`.
fn redact_export_text(text: &str) -> String {
    scrub_secret_keyword_values(&scrub_secret_assignments(text))
}

/// Opening quote of a scrubbed value, allowing JSON-escaped quotes (`\"v\"`).
/// Returns the quote byte and whether it was escape-prefixed.
fn value_quote(bytes: &[u8], at: usize) -> Option<(u8, bool)> {
    match bytes.get(at) {
        Some(q @ (b'"' | b'\'')) => Some((*q, false)),
        Some(b'\\') => match bytes.get(at + 1) {
            Some(q @ (b'"' | b'\'')) => Some((*q, true)),
            _ => None,
        },
        _ => None,
    }
}

/// Skip the rest of a compound key token (`password` in `password_hash`).
fn skip_key_tail(bytes: &[u8], mut probe: usize) -> usize {
    while probe < bytes.len()
        && (bytes[probe].is_ascii_alphanumeric() || matches!(bytes[probe], b'_' | b'-' | b'.')) {
        probe += 1;
    }
    probe
}

/// Content end and closer-quote index for a quoted value starting just past
/// its opener. Plain openers close at the next unescaped quote, so an
/// interior `\"` stays content. Escaped openers (`\"v\"`, JSON embedded in
/// text) close at an escaped quote followed by a non-word byte (delimiter
/// or end), so an interior `\"bravo` stays content without eating the text
/// after the real closer; absent such a closer, the first escaped quote is
/// the fallback so following text still survives.
fn scan_quoted_value(bytes: &[u8], mut value: usize, quote: u8, escaped_opener: bool) -> (usize, Option<usize>) {
    let mut fallback: Option<usize> = None;
    while value < bytes.len() {
        if bytes[value] == b'\\' {
            if escaped_opener && bytes.get(value + 1) == Some(&quote) {
                let after = bytes.get(value + 2);
                if after.is_none_or(|byte| !byte.is_ascii_alphanumeric() && *byte != b'_') {
                    return (value, Some(value + 1));
                }
                if fallback.is_none() { fallback = Some(value); }
            }
            value += 2;
        } else if bytes[value] == quote {
            return (value, Some(value));
        } else {
            value += 1;
        }
    }
    match fallback {
        Some(at) => (at, Some(at + 1)),
        None => (bytes.len(), None),
    }
}

fn scrub_secret_assignments(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(eq_rel) = text[cursor..].find('=') {
        let eq = cursor + eq_rel;
        let mut key_end = eq;
        while key_end > cursor && bytes[key_end - 1].is_ascii_whitespace() { key_end -= 1; }
        let mut key_start = key_end;
        while key_start > cursor && (bytes[key_start - 1].is_ascii_alphanumeric() || matches!(bytes[key_start - 1], b'_' | b'-' | b'.')) {
            key_start -= 1;
        }
        if !secret_named_key(&text[key_start..key_end]) {
            out.push_str(&text[cursor..=eq]);
            cursor = eq + 1;
            continue;
        }
        out.push_str(&text[cursor..=eq]);
        let mut value = eq + 1;
        while value < bytes.len() && bytes[value].is_ascii_whitespace() { value += 1; }
        let (quote, escaped) = match value_quote(bytes, value) {
            Some((quote, escaped)) => (Some(quote), escaped),
            None => (None, false),
        };
        if quote.is_some() { value += if escaped { 2 } else { 1 }; }
        let start = value;
        if let Some(quote) = quote {
            // Quoted values may contain spaces: scan to the matching closer
            // (see scan_quoted_value), so `password="alpha\"bravo secret"`
            // cannot leak its tail and following text survives.
            let (content_end, closer) = scan_quoted_value(bytes, value, quote, escaped);
            value = content_end;
            if closer.is_some() || value > start {
                if escaped { out.push('\\'); }
                out.push(quote as char);
            }
            if value > start {
                out.push_str("***");
            }
            if let Some(quote_at) = closer {
                if escaped { out.push('\\'); }
                out.push(quote as char);
                value = quote_at + 1;
            }
        } else {
            while value < bytes.len() && !bytes[value].is_ascii_whitespace() && !matches!(bytes[value], b'"' | b'\'' | b',' | b'}' | b']') {
                value += 1;
            }
            if value > start {
                out.push_str("***");
            }
        }
        cursor = value.min(bytes.len());
    }
    out.push_str(&text[cursor..]);
    out
}

/// Skip whitespace and JSON key quoting (`"key"`, `'key'`, `\"key\"`) between
/// a secret keyword and its separator.
fn skip_spaces_and_key_quotes(bytes: &[u8], mut probe: usize) -> usize {
    loop {
        while probe < bytes.len() && bytes[probe].is_ascii_whitespace() { probe += 1; }
        match bytes.get(probe) {
            Some(b'"' | b'\'') => probe += 1,
            Some(b'\\') if matches!(bytes.get(probe + 1), Some(b'"' | b'\'')) => probe += 2,
            _ => break,
        }
    }
    probe
}

fn scrub_secret_keyword_values(text: &str) -> String {
    const KEYWORDS: [&str; 15] = ["password", "passwd", "passphrase", "token", "secret",
        "authorization", "credential", "cookie", "api_key", "api-key", "apikey",
        "access_token", "auth_token", "access_key", "private_key"];
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        let mut matched: Option<(usize, usize)> = None;
        for keyword in KEYWORDS {
            let mut search = cursor;
            while let Some(rel) = lower[search..].find(keyword) {
                let start = search + rel;
                // Segment boundaries count: `_`, camelCase humps, and
                // non-alphanumerics all separate a credential keyword from
                // surrounding compound key text (`refresh_token`, `accessToken`).
                let before_ok = start == 0 || bytes[start - 1] == b'_'
                    || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'_')
                    || (bytes[start - 1].is_ascii_lowercase() && bytes[start].is_ascii_uppercase());
                let after = start + keyword.len();
                let after_ok = bytes.get(after).is_none_or(|byte| *byte == b'_'
                    || (!byte.is_ascii_alphanumeric() && *byte != b'_')
                    || (byte.is_ascii_uppercase() && bytes[after - 1].is_ascii_lowercase()));
                // A bare keyword (no value separator) is prose, not a credential.
                // A JSON key adds its closing quote before the colon.
                let probe = skip_spaces_and_key_quotes(bytes, skip_key_tail(bytes, after));
                let has_separator = bytes.get(probe).is_some_and(|byte| matches!(byte, b':' | b'='))
                    || lower[probe..].starts_with("is")
                        && bytes.get(probe + 2).is_none_or(|byte| !byte.is_ascii_alphanumeric());
                if before_ok && after_ok && has_separator {
                    if matched.is_none_or(|(best, _)| start < best) {
                        matched = Some((start, after));
                    }
                    break;
                }
                search = start + keyword.len();
            }
        }
        let Some((_start, after)) = matched else { break };
        let mut probe = skip_spaces_and_key_quotes(bytes, skip_key_tail(bytes, after));
        if lower[probe..].starts_with("is") {
            probe += 2;
            while probe < bytes.len() && bytes[probe].is_ascii_whitespace() { probe += 1; }
        }
        if matches!(bytes.get(probe), Some(b':' | b'=')) {
            probe += 1;
            while probe < bytes.len() && bytes[probe].is_ascii_whitespace() { probe += 1; }
        }
        let (quote, escaped) = match value_quote(bytes, probe) {
            Some((quote, escaped)) => (Some(quote), escaped),
            None => (None, false),
        };
        if quote.is_some() { probe += if escaped { 2 } else { 1 }; }
        let value_start = probe;
        let mut closer: Option<usize> = None;
        if let Some(quote) = quote {
            // Quoted values may contain spaces: scan to the matching closer
            // (see scan_quoted_value), so `{"password":"alpha\"bravo
            // secret"}` cannot leak its tail and following text survives.
            let (content_end, found) = scan_quoted_value(bytes, probe, quote, escaped);
            probe = content_end;
            closer = found;
        } else {
            while probe < bytes.len() && !bytes[probe].is_ascii_whitespace() && !matches!(bytes[probe], b'"' | b'\'' | b',' | b'}' | b']') {
                probe += 1;
            }
        }
        if probe == value_start {
            out.push_str(&text[cursor..after]);
            cursor = after;
            continue;
        }
        out.push_str(&text[cursor..value_start]);
        out.push_str("***");
        if let Some(quote) = quote
            && let Some(quote_at) = closer
        {
            if escaped { out.push('\\'); }
            out.push(quote as char);
            probe = quote_at + 1;
        }
        cursor = probe.min(bytes.len());
    }
    out.push_str(&text[cursor..]);
    scrub_bearer_and_known_tokens(&out)
}

fn scrub_bearer_and_known_tokens(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < bytes.len() {
        // Bearer tokens first: keep the scheme word, replace the credential.
        // Any whitespace run (or a colon) may separate scheme and token.
        if lower[cursor..].starts_with("bearer")
            && (cursor == 0 || !(bytes[cursor - 1].is_ascii_alphanumeric() || bytes[cursor - 1] == b'_'))
        {
            let mut value = cursor + "bearer".len();
            let mut separated = false;
            while value < bytes.len() && bytes[value].is_ascii_whitespace() { value += 1; separated = true; }
            if bytes.get(value) == Some(&b':') {
                value += 1;
                while value < bytes.len() && bytes[value].is_ascii_whitespace() { value += 1; }
                separated = true;
            }
            let start = value;
            while value < bytes.len() && (bytes[value].is_ascii_alphanumeric() || matches!(bytes[value], b'_' | b'-' | b'.' | b'~' | b'+' | b'/' | b'=')) {
                value += 1;
            }
            if separated && value >= start + 8 {
                out.push_str(&text[cursor..start]);
                out.push_str("***");
                cursor = value;
                continue;
            }
        }
        if is_export_token_char(bytes[cursor]) {
            let mut end = cursor;
            while end < bytes.len() && (is_export_token_char(bytes[end]) || matches!(bytes[end], b'.' | b'+' | b'/' | b'=')) { end += 1; }
            let run = &text[cursor..end];
            let known = run.len() >= 16 && (run.starts_with("sk-") || run.starts_with("sk-proj-") || run.starts_with("sk_live_") || run.starts_with("SK-")
                || run.starts_with("ghp_") || run.starts_with("gho_") || run.starts_with("ghs_") || run.starts_with("github_pat_")
                || run.starts_with("xoxb-") || run.starts_with("xoxp-") || run.starts_with("xoxa-")
                || run.starts_with("xoxr-") || run.starts_with("AKIA") || run.starts_with("ASIA") || run.starts_with("AIza")
                || (run.starts_with("eyJ") && run.contains('.')));
            if known {
                out.push_str("***");
            } else {
                out.push_str(run);
            }
            cursor = end;
            continue;
        }
        let next = text[cursor..].chars().next().unwrap_or_default();
        out.push(next);
        cursor += next.len_utf8();
    }
    out
}

/// Scrub every string (and object key) in an export document, mirroring
/// upstream `redact_session_data`: secret-named string values are replaced
/// wholesale, keys that mask to the same text gain a numeric suffix.
fn redact_export_document(document: &mut Value) {
    match document {
        Value::String(text) => *text = redact_export_text(text),
        Value::Array(items) => {
            for item in items {
                redact_export_document(item);
            }
        }
        Value::Object(fields) => {
            let mut cleaned = serde_json::Map::new();
            for (key, mut value) in std::mem::take(fields) {
                if secret_named_key(&key) && !value.is_null() {
                    value = json!("***");
                } else {
                    redact_export_document(&mut value);
                }
                let base = redact_export_text(&key);
                let mut unique = base.clone();
                let mut suffix = 2;
                while cleaned.contains_key(&unique) {
                    unique = format!("{base}#{suffix}");
                    suffix += 1;
                }
                cleaned.insert(unique, value);
            }
            *fields = cleaned;
        }
        _ => {}
    }
}

#[cfg(test)]
#[test]
fn redact_export_text_covers_compound_quoted_and_whitespace_forms() {
    let cases = [
        ("{\"refresh_token\":\"refreshsecretvalue\"}", "refreshsecretvalue"),
        ("{\"accessToken\":\"tokvalue123456\"}", "tokvalue123456"),
        ("{\"password_hash\":\"hashvalue123456\"}", "hashvalue123456"),
        ("password:\nnewlinevalsecret", "newlinevalsecret"),
        ("password\t=\ttabeqsecret", "tabeqsecret"),
        ("password\tis\ttabsecretvalue", "tabsecretvalue"),
        ("{'password':'sqkeydqval'}", "sqkeydqval"),
        ("{\\\"password\\\":\\\"deepsecretvalue\\\"}", "deepsecretvalue"),
        ("Authorization: opaqueheadervalue123", "opaqueheadervalue123"),
        ("custom credential: credvalue123456", "credvalue123456"),
        ("Bearer  abcdefgh12345678", "abcdefgh12345678"),
        ("Bearer\tabcdefgh12345678", "abcdefgh12345678"),
        ("Bearer: abcdefgh12345678", "abcdefgh12345678"),
        ("{\"password\":\"alpha\\\"bravotail secret\"}", "bravotail secret"),
        ("password=\"alpha\\\"bravotail secret\"", "bravotail secret"),
        ("{\\\"password\\\":\\\"alpha\\\"bravotail secret\\\"}", "bravotail secret"),
    ];
    for (index, (input, secret)) in cases.iter().enumerate() {
        let out = redact_export_text(input);
        assert!(!out.contains(secret), "redaction must hide the secret (case {index})");
        assert!(out.contains("***"), "redaction must mark the scrub (case {index})");
    }
    // Text after an escaped-JSON password must survive the scrub.
    let preserved = redact_export_text("{\\\"password\\\":\\\"hunter2secret\\\"} keep this tail text");
    assert!(!preserved.contains("hunter2secret"), "escaped-JSON password must be scrubbed");
    assert!(preserved.contains("keep this tail text"), "following text must survive the scrub");
    let preserved = redact_export_text("{\"password\":\"alpha\\\"bravotail secret\"} and schema note");
    assert!(!preserved.contains("bravotail"), "escaped-quote tail must be scrubbed");
    assert!(preserved.contains("and schema note"), "following text must survive the scrub");
    let mut document = json!({"token": 123456789012u64, "cookie": "session=cookvalue123",
        "nested": {"password_hash": "$2b$10$abcdefvalue"}});
    redact_export_document(&mut document);
    let rendered = document.to_string();
    assert!(!rendered.contains("123456789012"), "numeric secret field must be scrubbed");
    assert!(!rendered.contains("cookvalue123"), "cookie secret must be scrubbed");
    assert!(!rendered.contains("abcdefvalue"), "nested password hash must be scrubbed");
}

fn export_heading_text(value: &str) -> String {
    let text = value.lines().collect::<Vec<_>>().join(" ").trim().to_owned();
    if text.is_empty() { "unknown".to_owned() } else { text }
}

fn export_html_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

fn export_fenced_text(text: &str) -> String {
    let mut fence = "```".to_owned();
    while text.contains(&fence) {
        fence.push('`');
    }
    format!("{fence}text\n{text}\n{fence}")
}

fn export_epoch_text(seconds: f64) -> Option<String> {
    chrono::DateTime::from_timestamp(seconds.floor() as i64, 0)
        .map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
}

fn export_value_timestamp(value: &Value) -> Option<String> {
    if let Some(seconds) = value.as_f64() {
        export_epoch_text(seconds)
    } else {
        value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
    }
}

fn export_message_text(message: &Value) -> String {
    if let Some(parts) = message["content"].as_array() {
        return parts
            .iter()
            .filter_map(|part| {
                part.as_str()
                    .or_else(|| part["text"].as_str())
                    .or_else(|| part["content"].as_str())
                    .filter(|text| !text.is_empty())
                    .map(str::to_owned)
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(text) = message["content"].as_str().or_else(|| message["text"].as_str()) {
        return text.to_owned();
    }
    match message.get("content") {
        Some(value) if !value.is_null() => serde_json::to_string(value).unwrap_or_default(),
        _ => String::new(),
    }
}

fn export_role_label(role: &str) -> String {
    match role {
        "user" => "User".to_owned(),
        "assistant" => "Assistant".to_owned(),
        _ => {
            let mut chars = role.chars();
            match chars.next() {
                Some(first) => {
                    first.to_uppercase().collect::<String>() + &chars.as_str().to_ascii_lowercase()
                }
                None => "Unknown".to_owned(),
            }
        }
    }
}

fn render_session_export_markdown(session: &Value) -> String {
    let session_id = session["id"].as_str().filter(|id| !id.is_empty()).unwrap_or("unknown");
    let title = session["title"]
        .as_str()
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .unwrap_or(session_id);
    let mut lines = vec![format!("# Session: {}", export_heading_text(title))];
    lines.push(format!("- Session ID: `{session_id}`"));
    for (key, label) in [("source", "Source"), ("model", "Model")] {
        if let Some(value) = session[key].as_str().filter(|value| !value.is_empty()) {
            lines.push(format!("- {label}: `{value}`"));
        }
    }
    if let Some(title) = session["title"]
        .as_str()
        .map(|title| title.lines().collect::<Vec<_>>().join(" ").trim().to_owned())
        .filter(|title| !title.is_empty())
    {
        lines.push(format!("- Title: {title}"));
    }
    if let Some(started) = session["started_at"]
        .as_f64()
        .filter(|seconds| *seconds > 0.0)
        .and_then(export_epoch_text)
    {
        lines.push(format!("- Started: {started}"));
    }
    if let Some(count) = session["message_count"].as_u64() {
        lines.push(format!("- Messages: {count}"));
    }
    lines.push(String::new());
    let visible: Vec<&Value> = session["messages"]
        .as_array()
        .map(|messages| {
            messages
                .iter()
                .filter(|message| message["role"].as_str() != Some("system"))
                .collect()
        })
        .unwrap_or_default();
    if visible.is_empty() {
        lines.push("_No messages found._".to_owned());
        lines.push(String::new());
    }
    for message in visible {
        let role = message["role"].as_str().unwrap_or("unknown");
        let suffix = export_value_timestamp(&message["timestamp"])
            .map(|timestamp| format!(" - {timestamp}"))
            .unwrap_or_default();
        let text = export_message_text(message);
        if role == "tool" {
            let tool_name = message["tool_name"]
                .as_str()
                .or_else(|| message["name"].as_str())
                .filter(|name| !name.is_empty())
                .unwrap_or("tool");
            lines.push(format!("## Tool: {}{suffix}", export_heading_text(tool_name)));
            lines.push(String::new());
            lines.push(format!("<details><summary>{}</summary>", export_html_escape(tool_name)));
            lines.push(String::new());
            lines.push(export_fenced_text(&text));
            lines.push(String::new());
            lines.push("</details>".to_owned());
            lines.push(String::new());
        } else {
            lines.push(format!("## {}{suffix}", export_role_label(role)));
            lines.push(String::new());
            lines.push(text);
            lines.push(String::new());
        }
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n") + "\n"
}

// HTTP/upgrade auth. No proxy or forwarded headers can widen the local authority.
fn header_token(headers: &HeaderMap) -> Option<&str> {
    let bearer = headers
        .get(header::AUTHORIZATION)
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "));
    let session = headers
        .get("x-hermes-session-token")
        .and_then(|h| h.to_str().ok());
    match (bearer, session) {
        (Some(_), Some(_)) => None,
        (Some(token), None) | (None, Some(token)) => Some(token),
        _ => None,
    }
}
async fn health(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    match shared.auth.audience(shared.address, &headers, remote) {
        Ok(auth::Audience::Local) => {}
        Ok(auth::Audience::Remote) => {
            if let Err(response) =
                shared
                    .auth
                    .authorize(&shared.token, shared.address, &headers, remote)
            {
                return response;
            }
        }
        Err(status) => return status.into_response(),
    }
    let state = shared.readiness_snapshot().state;
    let (code, status) = if state == readiness::State::Ready {
        (StatusCode::OK, "ok")
    } else {
        (StatusCode::SERVICE_UNAVAILABLE, state.as_str())
    };
    let accepting_work = state != readiness::State::Draining;
    (code, Json(json!({"state":state,"status":status,"accepting_work":accepting_work,"implementation":"mercury","version":env!("CARGO_PKG_VERSION")}))).into_response()
}
impl Shared {
    fn issue_ticket(&self) -> Option<String> {
        self.tickets.issue_owner(&self.profile_id)
    }

    pub(crate) fn issue_scoped_ticket(&self, grant: SessionGrant) -> Option<String> {
        if grant.validate().is_err() { return None; }
        self.tickets.issue_scoped(Principal::scoped(self.profile_id.clone(), grant))
    }
    fn provider(&self) -> Config {
        lock(&self.provider).config.clone()
    }
    #[cfg(test)]
    fn provider_protocol(&self) -> Option<String> {
        lock(&self.provider).route.protocol.clone()
    }
    fn provider_route(&self) -> NativeRoute {
        lock(&self.provider).route.clone()
    }
    fn replace_provider(&self, config: Config, route: NativeRoute) -> (Config, NativeRoute, bool) {
        let mut state = lock(&self.provider);
        // The model catalog belongs to the provider record, not to the selected model: writing
        // the same endpoint, credential and route again (or only moving the selection) leaves
        // the list every picker already holds valid.
        let catalog_changed = state.source != provider::Source::Profile
            || state.config.kind != config.kind
            || state.config.base_url != config.base_url
            || state.config.api_key != config.api_key
            || state.config.cliproxyapi != config.cliproxyapi
            || state.route != route;
        let old = std::mem::replace(&mut state.config, config);
        let old_route = std::mem::replace(&mut state.route, route);
        state.source = provider::Source::Profile;
        (old, old_route, catalog_changed)
    }

    /// Announce that this profile's model catalog owner changed, so every connected client
    /// re-reads the model list instead of keeping the replaced provider's models. The payload is
    /// empty like the stock gateway's: the notification names nothing a client must trust.
    pub(crate) fn announce_catalog_change(&self) {
        let _ = self.catalog_changed.send(());
    }
}

#[derive(Deserialize)]
struct TicketQuery {
    profile: Option<String>,
}

async fn mint_ticket(
    access: auth::Access,
    State(shared): State<Arc<Shared>>,
    Query(query): Query<TicketQuery>,
) -> Response {
    if !rest::profile_matches(&shared, query.profile.as_deref(), false) {
        return auth::error(StatusCode::FORBIDDEN, "This gateway serves a different profile");
    }
    shared.tickets.mint(access, &shared.profile_id)
}
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct WsQuery {
    token: Option<String>,
    ticket: Option<String>,
    native_dial: Option<String>,
    profile: Option<String>,
}
async fn upgrade(
    State(shared): State<Arc<Shared>>,
    ConnectInfo(remote): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    Query(query): Query<WsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let (audience, desktop_access) = match shared.auth.audience(shared.address, &headers, remote) {
        Ok(audience) => (audience, None),
        Err(status) => {
            // Stock Desktop's file-origin socket uses a single query token and the legacy protocol.
            let access = if query.ticket.is_none()
                && query.native_dial.is_none()
                && !headers.contains_key(header::SEC_WEBSOCKET_PROTOCOL)
                && auth::credential_count(&headers) == 0
                && let Some(token) = query.token.as_deref()
            {
                shared.auth.authorize_stock_desktop_socket(&headers, remote, token)
            } else {
                None
            };
            let Some(access) = access else {
                return status.into_response();
            };
            (access.audience, Some(access))
        }
    };
    if !rest::profile_matches(&shared, query.profile.as_deref(), false) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let offered = headers.get_all(header::SEC_WEBSOCKET_PROTOCOL);
    if offered.iter().any(|value| value.to_str().is_err()) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let protocols: Vec<_> = offered.iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let protocol_tickets: Vec<_> = protocols
        .iter()
        .filter_map(|p| p.strip_prefix(TICKET_PREFIX))
        .collect();
    let canonical = query.native_dial.is_some() || protocols.contains(&PROTOCOL);
    if !protocol_tickets.is_empty()
        && (protocol_tickets.len() != 1 || !protocols.contains(&PROTOCOL))
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let credentials = if audience == auth::Audience::Remote {
        auth::credential_count(&headers)
    } else {
        headers.get_all(header::AUTHORIZATION).iter().count()
            + headers.get_all("x-hermes-session-token").iter().count()
    };
    let sources = usize::from(query.token.is_some())
        + usize::from(query.ticket.is_some())
        + credentials
        + protocol_tickets.len();
    if sources != 1 {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let ticket = if let Some(access) = desktop_access {
        Some(auth::Ticket::from_access(access, &shared.profile_id))
    } else if let Some(ticket) = query.ticket.as_deref().or_else(|| protocol_tickets.first().copied()) {
        let Some(ticket) = shared.tickets.redeem(ticket, audience, &shared.profile_id, query.native_dial.is_some() && protocols.contains(&PROTOCOL)).filter(|ticket| shared.auth.permits_ticket(ticket)) else {
            return StatusCode::UNAUTHORIZED.into_response();
        };
        Some(ticket)
    } else if audience == auth::Audience::Local && !canonical
        && query.token.as_deref().or_else(|| header_token(&headers))
            .is_some_and(|token| same_secret(token, &shared.token))
    {
        None
    } else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if shared.connections.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
        shared.connections.fetch_sub(1, Ordering::AcqRel);
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    }
    let upgraded = ws.max_message_size(6 * 1024 * 1024).max_frame_size(6 * 1024 * 1024);
    let upgraded = if protocols.contains(&PROTOCOL) {
        upgraded.protocols([PROTOCOL])
    } else {
        upgraded
    };
    let handler = shared.gateway_tasks.token();
    let failed = Arc::downgrade(&shared);
    upgraded
        .on_failed_upgrade(move |_| {
            if let Some(shared) = failed.upgrade() { shared.connections.fetch_sub(1, Ordering::AcqRel); }
        })
        .on_upgrade(move |socket| async move {
            let (revoked, _finished) = ticket.as_ref().map_or_else(|| {
                let cancelled = CancellationToken::new();
                (cancelled.clone(), cancelled.drop_guard())
            }, auth::Ticket::watch_session);
            serve_socket(shared, socket, canonical, ticket.as_ref(), revoked).await;
            drop(handler);
        })
        .into_response()
}

const SOCKET_CLOSE_TIMEOUT: Duration = Duration::from_secs(1);

async fn close_websocket<S, Item>(sink: &mut S)
where
    S: futures_util::Sink<Item> + Unpin,
{
    // Closing flushes buffered output too, including a write that already
    // timed out. A stalled peer must not keep the owner alive during teardown.
    let _ = tokio::time::timeout(SOCKET_CLOSE_TIMEOUT, sink.close()).await;
}

async fn serve_socket(shared: Arc<Shared>, socket: WebSocket, canonical: bool, ticket: Option<&auth::Ticket>, revoked: CancellationToken) {
    let (mut sink, mut source) = socket.split();
    let (tx, mut rx) = mpsc::channel::<SocketReply>(256);
    let stop = shared.shutdown.child_token();
    let peer = Peer {
        id: new_id(),
        events: Arc::default(),
        stop: stop.clone(),
        canonical,
        local_native: canonical && ticket.is_some_and(auth::Ticket::local_native),
        provider_admin: ticket.is_none_or(auth::Ticket::provider_admin),
        verified_identity: ticket.and_then(auth::Ticket::verified_identity).cloned(),
        member: ticket.and_then(auth::Ticket::member),
        principal: Some(ticket.and_then(auth::Ticket::principal).unwrap_or_else(|| Principal::full(shared.profile_id.clone(), "legacy".into()))),
        allow_unattached: false,
    };
    let mut ready = json!({"jsonrpc":"2.0","method":"event","params":{"type":"gateway.ready","payload":{
        "skin":{},"change_events":false,"heartbeat":true,"replay_epoch":shared.epoch,"session_authority":canonical,
        "instance_id":shared.instance_id,"profile_id":shared.profile_id,"authority_epoch":shared.authority_epoch,
        "actor_id":peer.principal.as_ref().map(|principal| &principal.actor)}}});
    if let Some(identity) = &peer.verified_identity {
        ready["params"]["payload"]["identity"] = json!(identity.identity());
    }
    if let Some(actor) = peer.member {
        ready["params"]["payload"]["member_id"] = json!(actor.member());
        ready["params"]["payload"]["policy_profile_id"] = json!(actor.profile());
    }
    let _ = tx.try_send(SocketReply { frame: ready.into(), resume: None });
    let writer_stop = stop.clone();
    let writer_revoked = revoked.clone();
    let writer_shared = Arc::clone(&shared);
    let writer_peer = peer.clone();
    let events = peer.events.clone();
    let mut catalog_changed = shared.catalog_changed.subscribe();
    let writer = tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let mut observed = writer_peer.member.and_then(|actor| writer_shared.auth.teams.current(&actor).ok());
        loop {
            tokio::select! {
                _ = writer_revoked.cancelled() => break,
                _ = writer_stop.cancelled() => break,
                _ = tick.tick(), if writer_peer.member.is_some() => {
                    let actor = writer_peer.member.expect("member timer is enabled");
                    let Ok(revision) = writer_shared.auth.teams.current(&actor) else { break };
                    if observed != Some(revision) {
                        observed = Some(revision);
                        writer_shared.detach_withdrawn_access(&writer_peer, &actor).await;
                        let notice = json!({"jsonrpc":"2.0","method":"event","params":{
                            "type":"teams.policy.changed","payload":{"revision":revision}
                        }});
                        if publish_socket_frame(
                            &writer_shared, &mut sink, &writer_peer, notice.into(), &writer_revoked,
                        ).await.is_err() {
                            break;
                        }
                    }
                }
                reply = rx.recv() => {
                    let Some(reply) = reply else { break };
                    let delivered = publish_socket_frame(
                        &writer_shared, &mut sink, &writer_peer, reply.frame, &writer_revoked,
                    ).await;
                    let Ok(delivered) = delivered else { break };
                    // A reply superseded by a policy change cannot release its stream.
                    if delivered && let Some((sid, generation)) = reply.resume {
                        events.unpause(&sid, generation);
                    }
                }
                event = events.next() => {
                    if publish_socket_event(
                        &writer_shared, &mut sink, &writer_peer, &event, &writer_revoked,
                    ).await.is_err() {
                        break;
                    }
                }
                // A replaced catalog is not session-scoped: every socket on this profile hears it,
                // and a client on a backend that never sends it simply revalidates on open.
                changed = catalog_changed.recv() => {
                    if changed.is_ok() {
                        let notice = json!({"jsonrpc":"2.0","method":"event","params":{
                            "type":"model_catalog.changed","payload":{}}});
                        if publish_socket_frame(
                            &writer_shared, &mut sink, &writer_peer, notice.into(), &writer_revoked,
                        ).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        rx.close();
        writer_stop.cancel();
        if writer_peer.member.is_some_and(|actor| matches!(
            writer_shared.auth.teams.current(&actor),
            Err(reliquary_governance::PolicyError::Denied)
        )) {
            let close = axum::extract::ws::CloseFrame { code: 4403, reason: "teams_membership_withdrawn".into() };
            let _ = tokio::time::timeout(SOCKET_CLOSE_TIMEOUT, sink.send(Message::Close(Some(close)))).await;
        }
        close_websocket(&mut sink).await;
    });
    // Keep dispatch ordered while the reader continues polling WebSocket
    // control frames. The bounded queue applies backpressure during bursts.
    let (requests, mut queued) = mpsc::channel(8);
    let read = async {
        loop {
            let incoming = tokio::select! {
                biased;
                _ = revoked.cancelled() => break,
                _ = stop.cancelled() => break,
                frame = source.next() => frame,
            };
            match incoming {
                Some(Ok(Message::Text(raw))) => {
                    let parsed = serde_json::from_str::<Value>(&raw);
                    let enqueue = async {
                        // This endpoint is stateless. Its client uses it for
                        // liveness while ordinary requests are queued.
                        if parsed.as_ref().is_ok_and(|frame| {
                            frame["jsonrpc"] == "2.0" && frame["method"] == "gateway.ping"
                        }) {
                            match socket_reply(&shared, &peer, parsed).await {
                                Some(reply) => tx.send(reply).await.is_ok(),
                                None => true,
                            }
                        } else {
                            requests.send(parsed).await.is_ok()
                        }
                    };
                    let accepted = tokio::select! {
                        biased;
                        _ = revoked.cancelled() => false,
                        _ = stop.cancelled() => false,
                        accepted = enqueue => accepted,
                    };
                    if !accepted {
                        break;
                    }
                }
                Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                Some(Ok(_)) => {}
            }
        }
        stop.cancel();
    };
    let dispatch = async {
        loop {
            let request = tokio::select! {
                biased;
                _ = stop.cancelled() => break,
                request = queued.recv() => request,
            };
            let Some(request) = request else { break };
            if let Some(reply) = socket_reply(&shared, &peer, request).await
                && tx.send(reply).await.is_err()
            {
                break;
            }
        }
    };
    tokio::join!(read, dispatch);
    stop.cancel();
    for (sid, session) in shared.sessions.lock().await.iter() {
        peer.unsubscribe(session, sid);
    }
    let _ = writer.await;
    shared.connections.fetch_sub(1, Ordering::AcqRel);
}

fn visible_replay_event(event: &Value, can_view_requests: bool) -> Value {
    if can_view_requests || !teams::is_approval_event(event) {
        return event.clone();
    }
    json!({
        "type":"session.event_redacted",
        "seq":event["seq"],
        "session_id":event["session_id"],
        "replay_epoch":event["replay_epoch"],
        "authority_epoch":event["authority_epoch"],
    })
}

struct SocketReply {
    frame: OutgoingFrame,
    resume: Option<(String, u64)>,
}

async fn publish_socket_event<S>(
    shared: &Shared,
    sink: &mut S,
    peer: &Peer,
    event: &str,
    revoked: &CancellationToken,
) -> Result<(), ()>
where
    S: Sink<Message> + Unpin,
{
    if peer.member.is_some() {
        let value: Value = serde_json::from_str(event).map_err(|_| ())?;
        return publish_socket_frame(shared, sink, peer, value.into(), revoked)
            .await
            .map(|_| ());
    }
    // Native and verified-owner sessions can send the shared, already encoded event.
    tokio::select! {
        biased;
        _ = revoked.cancelled() => Err(()),
        _ = peer.stop.cancelled() => Err(()),
        result = tokio::time::timeout(Duration::from_secs(10), sink.send(Message::Text(event.into()))) => {
            result.map_err(|_| ())?.map_err(|_| ())
        }
    }
}

async fn publish_socket_frame<S>(
    shared: &Shared,
    sink: &mut S,
    peer: &Peer,
    frame: OutgoingFrame,
    revoked: &CancellationToken,
) -> Result<bool, ()>
where
    S: Sink<Message> + Unpin,
{
    let publish = async {
        futures_util::future::poll_fn(|cx| std::pin::Pin::new(&mut *sink).poll_ready(cx))
            .await.map_err(|_| ())?;
        let send = |sink: &mut S, value: &Value| {
            std::pin::Pin::new(sink).start_send(Message::Text(value.to_string().into())).map_err(|_| ())
        };
        let delivered = if let Some(actor) = peer.member {
            let scope = match frame.value["params"]["session_id"].as_str() {
                Some(id) => {
                    let Ok(summary) = shared.library.session(id) else { return Ok(false) };
                    let Ok(scope) = shared.member_session_scope(actor.profile(), &summary) else { return Ok(false) };
                    Some(scope)
                }
                None => None,
            };
            shared.publish_member_frame(&actor, scope, frame, |value| send(sink, value))?
        } else {
            #[cfg(feature = "reliquary")]
            let delivered = if frame.revision.is_some() {
                let actor = peer.verified_identity.as_ref().and_then(|login| shared.protected_reply_actor(login)).ok_or(())?;
                shared.publish_member_frame(&actor, None, frame, |value| send(sink, value))?
            } else {
                send(sink, &frame.value)?;
                true
            };
            #[cfg(not(feature = "reliquary"))]
            let delivered = {
                send(sink, &frame.value)?;
                true
            };
            delivered
        };
        sink.flush().await.map_err(|_| ())?;
        Ok(delivered)
    };
    tokio::select! {
        biased;
        _ = revoked.cancelled() => Err(()),
        _ = peer.stop.cancelled() => Err(()),
        result = tokio::time::timeout(Duration::from_secs(10), publish) => result.unwrap_or(Err(())),
    }
}

async fn socket_reply(
    shared: &Arc<Shared>,
    peer: &Peer,
    parsed: serde_json::Result<Value>,
) -> Option<SocketReply> {
    let mut revision = None;
    let (id, result, resume) = match parsed {
        Err(_) => (
            Value::Null,
            Err(RpcError::new(-32700, "parse_error", "Invalid JSON")),
            None,
        ),
        Ok(frame) => {
            let id = frame.get("id").cloned().unwrap_or(Value::Null);
            if frame.get("id").is_none() && frame.get("method").is_none() {
                return None;
            }
            if frame["jsonrpc"] != "2.0"
                || !frame["method"].is_string()
                || !(id.is_null() || id.is_string() || id.is_number())
            {
                (
                    id,
                    Err(RpcError::new(
                        -32600,
                        "invalid_request",
                        "Expected a JSON-RPC 2.0 method request",
                    )),
                    None,
                )
            } else {
                let method = frame["method"].as_str().unwrap_or("");
                if frame.get("id").is_none()
                    && matches!(method, "session.resume" | "session.activate" | "session.events.since")
                {
                    return None;
                }
                let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));
                let protected_read = governed_memory::METHODS.contains(&method)
                    || (method == "plugins.memory.archive_search"
                        && shared.requires_governed_memory().unwrap_or(true));
                let before = peer.member.and_then(|actor| shared.auth.teams.current(&actor).ok());
                #[cfg(feature = "reliquary")]
                let before = if protected_read && peer.member.is_none() {
                    peer.verified_identity.as_ref().and_then(|login| shared.protected_reply_actor(login))
                        .and_then(|actor| shared.auth.teams.current(&actor).ok())
                } else { before };
                let result = if (peer.member.is_some() || protected_read) && before.is_none() {
                    Err(teams::denied())
                } else {
                    shared.dispatch(method, &params, peer).await.map_err(|error| {
                        if peer.member.is_some() && error.code == -32603 {
                            RpcError::internal("The gateway could not complete this operation")
                        } else {
                            error
                        }
                    })
                };
                if result.is_ok() {
                    revision = if method == "teams.apply" {
                        peer.member.and_then(|_| serde_json::from_value(result.as_ref().ok()?["revision"].clone()).ok())
                    } else {
                        before
                    };
                }
                let resume = if result.is_ok() && matches!(method, "session.resume" | "session.activate") {
                    params["session_id"].as_str().and_then(|sid| {
                        peer.events.paused_generation(sid).map(|generation| (sid.to_owned(), generation))
                    })
                } else {
                    None
                };
                frame.get("id")?;
                (id, result, resume)
            }
        }
    };
    let value = match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err(error) => json!({"jsonrpc":"2.0","id":id,"error":error.value()}),
    };
    Some(SocketReply { frame: OutgoingFrame { value, revision }, resume })
}

#[cfg(test)]
mod socket_tests;

#[cfg(test)]
mod scoped_projection_tests {
    use super::*;

    #[test]
    fn identity_event_is_opaque_for_scoped_readers_at_the_same_sequence() {
        let identity = json!({"type":"approval.request", "seq":17, "session_id":"s",
            "replay_epoch":"epoch", "payload":{"tool_name":"ego_identity", "identity_draft":{"text":"private"}}});
        let projected = project_event(&identity, true);
        assert_eq!(projected["type"], "event.redacted");
        assert!(projected["payload"].is_null());
        assert_eq!(projected["seq"], 17);
        assert_eq!(projected["replay_epoch"], "epoch");
        assert_eq!(project_event(&identity, false), identity);
        let marker_only = json!({"type":"approval.request", "seq":18, "payload":{"identity_draft":"private"}});
        assert_eq!(project_event(&marker_only, true)["type"], "event.redacted");
        let ordinary = json!({"type":"approval.request", "seq":19, "payload":{"tool_name":"terminal"}});
        assert_eq!(project_event(&ordinary, true), ordinary);
    }

    #[test]
    fn message_count_matches_transcript_row_count() {
        let empty = History::default();
        assert_eq!(message_count(&empty), 0);
        assert_eq!(message_count(&empty), transcript("sid", &empty, None).len());

        let mut single_prompt = History::default();
        single_prompt.turns.push(mercury_engine::Turn {
            prompt: "hello".into(),
            attachments: Vec::new(),
            context: String::new(),
            model: "test".into(),
            entries: Vec::new(),
            status: mercury_engine::Status::Complete,
            message_times: Vec::new(),
        });
        assert_eq!(message_count(&single_prompt), 1);
        assert_eq!(message_count(&single_prompt), transcript("sid", &single_prompt, None).len());

        let mut multi = single_prompt.clone();
        multi.turns.push(mercury_engine::Turn {
            prompt: "next".into(),
            attachments: Vec::new(),
            context: String::new(),
            model: "test".into(),
            entries: vec![
                Entry::Assistant { text: "reply".into(), calls: Vec::new(), continuation: None },
                Entry::Tool {
                    id: "call-1".into(),
                    name: "echo".into(),
                    result: "ok".into(),
                    approved: true,
                    content: None,
                },
            ],
            status: mercury_engine::Status::Complete,
            message_times: Vec::new(),
        });
        assert_eq!(message_count(&multi), 4);
        assert_eq!(message_count(&multi), transcript("sid", &multi, None).len());
    }
}

#[cfg(test)]
fn install_python_fixture(root: &Path, mut record: mercury_engine::plugins::Installed) {
    use mercury_engine::plugins::{CatalogEntry, PluginProvenance, PluginSource};
    let generation = "generation-0000000000000000";
    let packages = root.join("plugin-data").join(&record.name)
        .join("python-package-generations").join(generation);
    fs::create_dir_all(&packages).unwrap();
    let source = PluginSource::from_catalog(&CatalogEntry {
        repo: "https://example.test/fixtures/plugins".into(), sha: "f".repeat(40), ..Default::default()
    }).unwrap();
    record.sha = source.commit.clone();
    record.python_package_generation = Some(generation.into());
    record.provenance = Some(PluginProvenance::capture(
        source, &root.join("plugins").join(&record.name), &[], Some(&packages),
    ).unwrap());
    fs::write(root.join("plugins/installed.json"), serde_json::to_vec(&[record]).unwrap()).unwrap();
}

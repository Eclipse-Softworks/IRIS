//! A program served over HTTP/1.1 or TLS/mTLS while new versions of it are
//! promoted in place.
//!
//! `iris evolve-serve` installs a baseline program under a
//! [`ProgramCoordinator`] and serves its gateways natively. A new version is
//! offered as IRIS source; it runs through the seven gates against the
//! operator's scenarios while traffic keeps flowing, and on promotion takes
//! over the live program state. Persistent HTTP/1.1 Keep-Alive connections
//! stay open across upgrades: each request leases the currently active
//! generation (`ProgramLease`), so generations switch atomically between
//! requests without dropping TCP/TLS connections.
//!
//! | Request | Meaning |
//! | --- | --- |
//! | `POST /call/<gateway>` | JSON or `application/octet-stream` (`bytes_v1`/`batch_f64_v1`); `X-Iris-Generation` names the version that served it |
//! | `GET /status` | Generation, request counts per generation, live state, decisions |
//! | `GET /health` | Liveness/readiness JSON with active connections, TLS, and uptime |
//! | `GET /metrics` | Prometheus exposition gauges and counters |
//! | `POST /upgrade` | Candidate source: 200 with receipt, 409 naming refusing gate, 422 on compile error |
//! | `POST /rollback` | Restore the generation the last promotion replaced, carrying live state back |
//! | `POST /shutdown` | Stop accepting connections, drain active connections cleanly |

use std::collections::{BTreeMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{json, Value};

use super::audit::{EvolutionAuditLog, EvolutionEvent, EvolutionEventKind};
use super::auth::{AuthIdentity, AuthVerifier, ControlPlaneAuth};
use super::constitution::CompiledConstitution;
use super::judge::Judge;
use super::live_worker::SandboxedProgramHost;
use super::manifest::HostAbi;
use super::program::{ProgramCoordinator, ProgramPolicy, ProgramPromotionReceipt, Scenario};
use super::tls::{TlsServerConfig, TransportStream};
use super::watch::OutcomeWatch;
use super::{EvolutionError, TrustedConstitution};
use crate::ir::module::IrModule;

/// Live post-activation watchdog thresholds for automatic generation rollback.
#[derive(Debug, Clone, PartialEq)]
pub struct LiveWatchdogConfig {
    pub enabled: bool,
    /// Roll back if error ratio over the rolling window exceeds this (`1.0` disables rate check).
    pub max_error_rate: f64,
    /// Roll back if p99 latency in ms over the rolling window exceeds this (`0.0` disables p99 check).
    pub max_p99_ms: f64,
    pub window_size: usize,
    /// Roll back after this many consecutive traps/constitution failures on a promoted generation.
    pub max_consecutive_traps: u32,
}

impl Default for LiveWatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_error_rate: 1.0,
            max_p99_ms: 0.0,
            window_size: 32,
            max_consecutive_traps: 1,
        }
    }
}

/// Network, TLS, authentication, keep-alive, constitution, and watchdog options.
#[derive(Clone)]
pub struct ServeOptions {
    pub bind: String,
    pub admin_bind: Option<String>,
    pub admin_port: Option<u16>,
    pub admin_port_file: Option<PathBuf>,
    pub allow_insecure_bind: bool,
    pub tls: Option<TlsServerConfig>,
    pub control_auth: ControlPlaneAuth,
    pub keep_alive_timeout_ms: u64,
    pub max_keep_alive_requests: usize,
    /// Scenario steps on which an upgrade must do better.
    pub min_improved_steps: usize,
    pub compiled_constitution: Option<Arc<CompiledConstitution>>,
    pub watchdog: LiveWatchdogConfig,
    /// Sets fresh tasks for every upgrade. With `rate` it also gives each live
    /// reply a cost, and an upgrade whose replies cost more is undone.
    pub judge: Option<Arc<Judge>>,
    pub live_sandbox: Option<crate::sandbox::ResourceLimits>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            bind: "127.0.0.1".to_owned(),
            admin_bind: None,
            admin_port: None,
            admin_port_file: None,
            allow_insecure_bind: false,
            tls: None,
            control_auth: ControlPlaneAuth::Open,
            keep_alive_timeout_ms: 30_000,
            max_keep_alive_requests: 1000,
            min_improved_steps: ProgramPolicy::default().min_improved_steps,
            compiled_constitution: None,
            watchdog: LiveWatchdogConfig::default(),
            judge: None,
            live_sandbox: None,
        }
    }
}

/// Everything `serve` needs besides the audit log.
pub struct ServeConfig {
    pub manifest: ProgramManifestRef,
    pub baseline: IrModule,
    pub scenarios: Vec<Scenario>,
    pub constitution: TrustedConstitution,
    /// Every number in every scenario result must lie in this range.
    pub min_output: f64,
    pub max_output: f64,
    /// Required test functions; `test_program` when empty.
    pub tests: Vec<String>,
    /// 0 picks a free port.
    pub port: u16,
    pub max_body_bytes: usize,
    pub options: ServeOptions,
}

type ProgramManifestRef = super::manifest::ProgramManifest;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServeEventKind {
    Installed,
    Promoted,
    Rejected,
    RolledBack,
}

impl ServeEventKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Promoted => "promoted",
            Self::Rejected => "rejected",
            Self::RolledBack => "rolled back",
        }
    }
}

/// One decision, with the request count at the moment it took effect.
#[derive(Debug, Clone, Serialize)]
pub struct ServeEvent {
    pub kind: ServeEventKind,
    pub at_ms: u64,
    pub requests: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    pub detail: String,
}

#[derive(Debug, Clone)]
pub struct ServeReport {
    pub requests: u64,
    /// Requests served by each generation.
    pub served_by: BTreeMap<u64, u64>,
    pub events: Vec<ServeEvent>,
    pub generation: u64,
    pub state: serde_json::Map<String, Value>,
}

#[derive(Default)]
struct WatchdogWindow {
    generation: u64,
    latencies_ms: VecDeque<f64>,
    outcomes: VecDeque<bool>,
    consecutive_traps: u32,
}

impl WatchdogWindow {
    fn reset_for(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.latencies_ms.clear();
            self.outcomes.clear();
            self.consecutive_traps = 0;
        }
    }

    fn record(&mut self, generation: u64, latency_ms: f64, ok: bool, is_trap: bool, cap: usize) {
        self.reset_for(generation);
        let cap = cap.max(1);
        if self.latencies_ms.len() >= cap {
            self.latencies_ms.pop_front();
        }
        self.latencies_ms.push_back(latency_ms);
        if self.outcomes.len() >= cap {
            self.outcomes.pop_front();
        }
        self.outcomes.push_back(ok);
        if is_trap || !ok {
            self.consecutive_traps = self.consecutive_traps.saturating_add(1);
        } else {
            self.consecutive_traps = 0;
        }
    }

    fn p99_ms(&self) -> f64 {
        if self.latencies_ms.is_empty() {
            return 0.0;
        }
        let mut sorted: Vec<f64> = self.latencies_ms.iter().copied().collect();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let rank = ((0.99 * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
        sorted[rank - 1]
    }

    fn error_rate(&self) -> f64 {
        if self.outcomes.is_empty() {
            return 0.0;
        }
        let failed = self.outcomes.iter().filter(|&&ok| !ok).count();
        failed as f64 / self.outcomes.len() as f64
    }
}

struct Metrics {
    requests_total: AtomicU64,
    errors_total: AtomicU64,
    traps_total: AtomicU64,
    promotions_total: AtomicU64,
    rejections_total: AtomicU64,
    rollbacks_total: AtomicU64,
    auto_rollbacks_total: AtomicU64,
    active_connections: AtomicUsize,
    keepalive_reused_total: AtomicU64,
    h2_streams_total: AtomicU64,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            requests_total: AtomicU64::new(0),
            errors_total: AtomicU64::new(0),
            traps_total: AtomicU64::new(0),
            promotions_total: AtomicU64::new(0),
            rejections_total: AtomicU64::new(0),
            rollbacks_total: AtomicU64::new(0),
            auto_rollbacks_total: AtomicU64::new(0),
            active_connections: AtomicUsize::new(0),
            keepalive_reused_total: AtomicU64::new(0),
            h2_streams_total: AtomicU64::new(0),
        }
    }
}

struct Shared {
    coordinator: ProgramCoordinator,
    live_host: Option<SandboxedProgramHost>,
    scenarios: Vec<Scenario>,
    constitution: TrustedConstitution,
    compiled_constitution: Option<Arc<CompiledConstitution>>,
    min_output: f64,
    max_output: f64,
    max_body_bytes: usize,
    keep_alive_timeout: Duration,
    max_keep_alive_requests: usize,
    watchdog_cfg: LiveWatchdogConfig,
    watchdog: Mutex<WatchdogWindow>,
    outcomes: Mutex<OutcomeWatch>,
    auth: AuthVerifier,
    tls_enabled: bool,
    live_sandbox_enabled: bool,
    started: Instant,
    admin: Mutex<Admin>,
    counts: Mutex<BTreeMap<u64, u64>>,
    events: Mutex<Vec<ServeEvent>>,
    metrics: Metrics,
    stopping: AtomicBool,
    on_event: Box<dyn Fn(&ServeEvent) + Send + Sync>,
}

struct Admin {
    audit: EvolutionAuditLog,
    promotions: Vec<ProgramPromotionReceipt>,
    upgrades: usize,
}

impl Shared {
    fn requests(&self) -> u64 {
        self.counts
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .sum()
    }

    fn record(&self, kind: ServeEventKind, generation: Option<u64>, detail: String) -> ServeEvent {
        let event = ServeEvent {
            kind,
            at_ms: self.started.elapsed().as_millis() as u64,
            requests: self.requests(),
            generation,
            detail,
        };
        (self.on_event)(&event);
        self.events
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(event.clone());
        event
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListenerRole {
    Combined,
    DataOnly,
    AdminOnly,
}

fn is_loopback_bind(bind: &str) -> bool {
    matches!(bind.trim(), "127.0.0.1" | "::1" | "localhost")
}

/// Serve `config.baseline` until `POST /shutdown`. `on_ready` receives the
/// bound address once the listener is up; `on_event` sees every decision.
pub fn serve(
    config: ServeConfig,
    audit: EvolutionAuditLog,
    on_ready: impl FnOnce(SocketAddr),
    on_event: impl Fn(&ServeEvent) + Send + Sync + 'static,
) -> Result<ServeReport, EvolutionError> {
    serve_with_hot_swap(
        config,
        audit,
        crate::codegen::hot_swap::HotSwapConfig::from_env(),
        on_ready,
        on_event,
    )
}

/// Serve `config.baseline` with an explicit hot-swap retention/archiving policy.
pub fn serve_with_hot_swap(
    config: ServeConfig,
    audit: EvolutionAuditLog,
    hot_swap: crate::codegen::hot_swap::HotSwapConfig,
    on_ready: impl FnOnce(SocketAddr),
    on_event: impl Fn(&ServeEvent) + Send + Sync + 'static,
) -> Result<ServeReport, EvolutionError> {
    let options = config.options;
    if !options.allow_insecure_bind {
        if !is_loopback_bind(&options.bind)
            && (options.tls.is_none() || options.control_auth.is_open())
        {
            return Err(EvolutionError::InvalidPolicy(format!(
                "refusing non-loopback bind '{}' without TLS and control-plane authentication",
                options.bind
            )));
        }
        if let Some(admin_bind) = &options.admin_bind {
            if !is_loopback_bind(admin_bind)
                && (options.tls.is_none() || options.control_auth.is_open())
            {
                return Err(EvolutionError::InvalidPolicy(format!(
                    "refusing non-loopback admin bind '{admin_bind}' without TLS and control-plane authentication"
                )));
            }
        }
    }
    if options.control_auth.requires_mtls() && options.tls.is_none() {
        return Err(EvolutionError::InvalidPolicy(
            "mTLS pinning requires TLS to be configured".into(),
        ));
    }

    let tls_server_cfg = match &options.tls {
        Some(cfg) => Some(
            cfg.build_server_config()
                .map_err(EvolutionError::InvalidPolicy)?,
        ),
        None => None,
    };

    let mut policy = ProgramPolicy {
        min_improved_steps: options.min_improved_steps,
        ..ProgramPolicy::default()
    };
    if !config.tests.is_empty() {
        policy.required_tests = config.tests;
    }
    let live_host = if let Some(limits) = options.live_sandbox {
        let host = SandboxedProgramHost::new(config.manifest.clone(), limits);
        host.install_baseline(&config.baseline)?;
        Some(host)
    } else {
        None
    };
    let mut coordinator =
        ProgramCoordinator::with_hot_swap_config(policy, config.manifest, hot_swap)?;
    if let Some(judge) = options.judge {
        coordinator.set_judge(judge)?;
    }
    let installed = coordinator.install_baseline(config.baseline)?;

    let listener = TcpListener::bind((options.bind.as_str(), config.port))
        .map_err(|error| EvolutionError::Runtime(format!("cannot listen: {error}")))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| EvolutionError::Runtime(error.to_string()))?;
    let address = listener
        .local_addr()
        .map_err(|error| EvolutionError::Runtime(error.to_string()))?;

    let admin_listener = if let Some(admin_port) = options.admin_port {
        let admin_bind = options
            .admin_bind
            .as_deref()
            .unwrap_or(options.bind.as_str());
        let l = TcpListener::bind((admin_bind, admin_port)).map_err(|error| {
            EvolutionError::Runtime(format!("cannot listen on admin port: {error}"))
        })?;
        l.set_nonblocking(true)
            .map_err(|error| EvolutionError::Runtime(error.to_string()))?;
        let admin_addr = l
            .local_addr()
            .map_err(|error| EvolutionError::Runtime(error.to_string()))?;
        if let Some(port_file) = &options.admin_port_file {
            std::fs::write(port_file, admin_addr.port().to_string()).map_err(|e| {
                EvolutionError::Runtime(format!("admin port file '{}': {e}", port_file.display()))
            })?;
        }
        Some(l)
    } else {
        None
    };

    let scheme = if tls_server_cfg.is_some() {
        "https"
    } else {
        "http"
    };

    let shared = Arc::new(Shared {
        coordinator,
        live_host,
        scenarios: config.scenarios,
        constitution: config.constitution,
        compiled_constitution: options.compiled_constitution,
        min_output: config.min_output,
        max_output: config.max_output,
        max_body_bytes: config.max_body_bytes,
        keep_alive_timeout: Duration::from_millis(options.keep_alive_timeout_ms.max(100)),
        max_keep_alive_requests: options.max_keep_alive_requests.max(1),
        watchdog_cfg: options.watchdog,
        watchdog: Mutex::new(WatchdogWindow {
            generation: installed.generation,
            ..Default::default()
        }),
        outcomes: Mutex::new(OutcomeWatch::new(installed.generation)),
        auth: AuthVerifier::new(options.control_auth),
        tls_enabled: tls_server_cfg.is_some(),
        live_sandbox_enabled: options.live_sandbox.is_some(),
        started: Instant::now(),
        admin: Mutex::new(Admin {
            audit,
            promotions: Vec::new(),
            upgrades: 0,
        }),
        counts: Mutex::new(BTreeMap::new()),
        events: Mutex::new(Vec::new()),
        metrics: Metrics::default(),
        stopping: AtomicBool::new(false),
        on_event: Box::new(on_event),
    });
    shared.record(
        ServeEventKind::Installed,
        Some(installed.generation),
        format!("baseline, serving on {scheme}://{address}"),
    );
    on_ready(address);

    let admin_handle = admin_listener.map(|l| {
        let shared = Arc::clone(&shared);
        let tls = tls_server_cfg.clone();
        std::thread::Builder::new()
            .stack_size(64 << 20)
            .spawn(move || accept_loop(l, tls, ListenerRole::AdminOnly, &shared))
            .expect("spawn admin accept thread")
    });

    let primary_role = if admin_handle.is_some() {
        ListenerRole::DataOnly
    } else {
        ListenerRole::Combined
    };
    accept_loop(listener, tls_server_cfg, primary_role, &shared)?;
    if let Some(handle) = admin_handle {
        let _ = handle
            .join()
            .map_err(|_| EvolutionError::Runtime("admin listener thread panicked".to_owned()))?;
    }

    let (generation, state) = if let Some(host) = &shared.live_host {
        let snap = host.snapshot_state()?;
        host.shutdown();
        snap
    } else {
        shared.coordinator.snapshot_state()?
    };
    let served_by = shared
        .counts
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let events = shared
        .events
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    Ok(ServeReport {
        requests: served_by.values().sum(),
        served_by,
        events,
        generation,
        state,
    })
}

fn accept_loop(
    listener: TcpListener,
    tls: Option<Arc<rustls::ServerConfig>>,
    role: ListenerRole,
    shared: &Arc<Shared>,
) -> Result<(), EvolutionError> {
    let mut workers = Vec::new();
    while !shared.stopping.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let shared = Arc::clone(shared);
                let tls = tls.clone();
                let worker = std::thread::Builder::new()
                    .stack_size(64 << 20)
                    .spawn(move || {
                        let transport = match tls {
                            Some(cfg) => match TransportStream::accept_tls(stream, cfg) {
                                Ok(t) => t,
                                Err(_) => return,
                            },
                            None => TransportStream::plain(stream),
                        };
                        handle(transport, role, &shared);
                    })
                    .map_err(|error| EvolutionError::Runtime(error.to_string()))?;
                workers.push(worker);
                workers.retain(|worker| !worker.is_finished());
            }
            Err(ref e) if e.kind() == ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                if shared.stopping.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
    for worker in workers {
        let _ = worker.join();
    }
    Ok(())
}

struct Request {
    method: String,
    path: String,
    version: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

enum ResponseBody {
    Json(Value),
    Text(String),
    Bytes(Vec<u8>),
}

struct Response {
    status: u16,
    content_type: &'static str,
    body: ResponseBody,
    generation: Option<u64>,
}

fn reply(status: u16, body: Value) -> Response {
    Response {
        status,
        content_type: "application/json",
        body: ResponseBody::Json(body),
        generation: None,
    }
}

fn reply_text(status: u16, content_type: &'static str, text: String) -> Response {
    Response {
        status,
        content_type,
        body: ResponseBody::Text(text),
        generation: None,
    }
}

fn handle_h2(
    stream: &mut TransportStream,
    initial_buf: Vec<u8>,
    preface_consumed: bool,
    role: ListenerRole,
    peer_cert_sha256: Option<&str>,
    shared: &Shared,
) {
    use super::http2::{serve_h2_connection, H2Response};
    serve_h2_connection(
        stream,
        initial_buf,
        preface_consumed,
        shared.max_body_bytes,
        &shared.stopping,
        || {
            shared
                .metrics
                .h2_streams_total
                .fetch_add(1, Ordering::Relaxed);
        },
        |req| {
            let http_req = Request {
                method: req.method,
                path: req.path,
                version: "HTTP/2.0".to_owned(),
                headers: req.headers,
                body: req.body,
            };
            let resp = route(http_req, role, peer_cert_sha256, shared);
            let body = match resp.body {
                ResponseBody::Json(v) => v.to_string().into_bytes(),
                ResponseBody::Text(s) => s.into_bytes(),
                ResponseBody::Bytes(b) => b,
            };
            H2Response {
                status: resp.status,
                content_type: resp.content_type,
                body,
                generation: resp.generation,
            }
        },
    );
}

fn handle(mut stream: TransportStream, role: ListenerRole, shared: &Shared) {
    shared
        .metrics
        .active_connections
        .fetch_add(1, Ordering::Relaxed);
    let _guard = ActiveConnDrop(shared);
    let peer_cert_sha256 = stream.peer_cert_sha256();
    let _ = stream.set_read_timeout(Some(shared.keep_alive_timeout));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    if stream.alpn_protocol() == Some(b"h2") {
        handle_h2(
            &mut stream,
            Vec::new(),
            false,
            role,
            peer_cert_sha256.as_deref(),
            shared,
        );
        return;
    }

    let mut requests_on_conn = 0usize;
    let mut leftover = Vec::new();
    // Detect cleartext HTTP/2 (`h2c` prior knowledge) before HTTP/1.1 parsing.
    let mut chunk = [0u8; 4096];
    while leftover.len() < super::http2::H2_PREFACE.len() {
        match stream.read(&mut chunk) {
            Ok(0) => return,
            Ok(n) => {
                leftover.extend_from_slice(&chunk[..n]);
                let cmp_len = leftover.len().min(super::http2::H2_PREFACE.len());
                if !super::http2::H2_PREFACE[..cmp_len].eq(&leftover[..cmp_len]) {
                    break;
                }
            }
            Err(ref e)
                if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
                    && leftover.is_empty() =>
            {
                return;
            }
            Err(_) => break,
        }
    }
    if leftover.starts_with(super::http2::H2_PREFACE) {
        let rest = leftover.split_off(super::http2::H2_PREFACE.len());
        handle_h2(
            &mut stream,
            rest,
            true,
            role,
            peer_cert_sha256.as_deref(),
            shared,
        );
        return;
    }

    loop {
        if shared.stopping.load(Ordering::SeqCst) {
            break;
        }
        let parsed = match read_request(&mut stream, &mut leftover, shared.max_body_bytes) {
            Ok(Some(req)) => Ok(req),
            Ok(None) => break,
            Err(err) => Err(err),
        };
        requests_on_conn += 1;
        if requests_on_conn > 1 {
            shared
                .metrics
                .keepalive_reused_total
                .fetch_add(1, Ordering::Relaxed);
        }

        let (response, mut keep_alive) = match parsed {
            Ok(request) => {
                let client_wants_close = request
                    .headers
                    .get("connection")
                    .is_some_and(|v| v.split(',').any(|p| p.trim().eq_ignore_ascii_case("close")));
                let http_10_keep_alive = request.version == "HTTP/1.0"
                    && request.headers.get("connection").is_some_and(|v| {
                        v.split(',')
                            .any(|p| p.trim().eq_ignore_ascii_case("keep-alive"))
                    });
                let can_keep_alive =
                    (request.version == "HTTP/1.1" && !client_wants_close) || http_10_keep_alive;
                let resp = route(request, role, peer_cert_sha256.as_deref(), shared);
                (resp, can_keep_alive)
            }
            Err((status, detail)) => (reply(status, json!({ "error": detail })), false),
        };

        if shared.stopping.load(Ordering::SeqCst)
            || requests_on_conn >= shared.max_keep_alive_requests
        {
            keep_alive = false;
        }

        let body_bytes: Vec<u8> = match response.body {
            ResponseBody::Json(v) => v.to_string().into_bytes(),
            ResponseBody::Text(s) => s.into_bytes(),
            ResponseBody::Bytes(b) => b,
        };
        let reason = match response.status {
            200 => "OK",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            409 => "Conflict",
            413 => "Payload Too Large",
            422 => "Unprocessable Entity",
            _ => "Internal Server Error",
        };
        let generation = response
            .generation
            .map(|generation| format!("X-Iris-Generation: {generation}\r\n"))
            .unwrap_or_default();
        let conn_hdr = if keep_alive {
            format!(
                "Connection: keep-alive\r\nKeep-Alive: timeout={}\r\n",
                shared.keep_alive_timeout.as_secs().max(1)
            )
        } else {
            "Connection: close\r\n".to_owned()
        };
        let head = format!(
            "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{generation}{conn_hdr}\r\n",
            response.status,
            response.content_type,
            body_bytes.len()
        );
        if stream.write_all(head.as_bytes()).is_err()
            || stream.write_all(&body_bytes).is_err()
            || stream.flush().is_err()
        {
            break;
        }
        if !keep_alive {
            break;
        }
    }
}

struct ActiveConnDrop<'a>(&'a Shared);
impl Drop for ActiveConnDrop<'_> {
    fn drop(&mut self) {
        self.0
            .metrics
            .active_connections
            .fetch_sub(1, Ordering::Relaxed);
    }
}

fn read_request(
    stream: &mut TransportStream,
    buffer: &mut Vec<u8>,
    max_body: usize,
) -> Result<Option<Request>, (u16, String)> {
    let bad = |detail: &str| (400, detail.to_owned());
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(at) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            break at;
        }
        if buffer.len() > 16 * 1024 {
            return Err(bad("request headers exceed 16 KiB"));
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                if buffer.is_empty() {
                    return Ok(None);
                }
                return Err(bad("the connection closed before the headers ended"));
            }
            Ok(read) => buffer.extend_from_slice(&chunk[..read]),
            Err(ref e)
                if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
                    && buffer.is_empty() =>
            {
                return Ok(None);
            }
            Err(error) => return Err(bad(&format!("cannot read the request: {error}"))),
        }
    };

    let head = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or_default().split_whitespace();
    let method = request_line.next().unwrap_or_default().to_owned();
    let path = request_line.next().unwrap_or_default().to_owned();
    let version = request_line.next().unwrap_or("HTTP/1.1").to_owned();
    if method.is_empty() || !path.starts_with('/') {
        return Err(bad("malformed request line"));
    }

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    let mut remainder = buffer.split_off(header_end + 4);
    buffer.clear();

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let body = if is_chunked {
        decode_chunked_body(stream, &mut remainder, max_body)?
    } else {
        let length = match headers.get("content-length") {
            Some(v) => v
                .parse::<usize>()
                .map_err(|_| bad("Content-Length is not a number"))?,
            None => 0,
        };
        if length > max_body {
            return Err((413, format!("the body exceeds {max_body} bytes")));
        }
        while remainder.len() < length {
            let read = stream
                .read(&mut chunk)
                .map_err(|error| bad(&format!("cannot read the body: {error}")))?;
            if read == 0 {
                return Err(bad("the connection closed before the body ended"));
            }
            remainder.extend_from_slice(&chunk[..read]);
        }
        let body = remainder[..length].to_vec();
        remainder.drain(..length);
        body
    };

    *buffer = remainder;
    Ok(Some(Request {
        method,
        path,
        version,
        headers,
        body,
    }))
}

fn ensure_chunk_bytes(
    stream: &mut TransportStream,
    buf: &mut Vec<u8>,
    needed: usize,
) -> Result<(), (u16, String)> {
    let mut tmp = [0u8; 4096];
    while buf.len() < needed {
        let n = stream
            .read(&mut tmp)
            .map_err(|e| (400, format!("chunked read failed: {e}")))?;
        if n == 0 {
            return Err((400, "unexpected EOF in chunked body".to_owned()));
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Ok(())
}

fn decode_chunked_body(
    stream: &mut TransportStream,
    buf: &mut Vec<u8>,
    max_body: usize,
) -> Result<Vec<u8>, (u16, String)> {
    let bad = |detail: &str| (400, detail.to_owned());
    let mut out = Vec::new();
    let mut tmp = [0u8; 4096];
    loop {
        let line_end = loop {
            if let Some(pos) = buf.windows(2).position(|w| w == b"\r\n") {
                break pos;
            }
            if buf.len() > 4096 {
                return Err(bad("chunk header line too long"));
            }
            let n = stream
                .read(&mut tmp)
                .map_err(|e| bad(&format!("chunked read failed: {e}")))?;
            if n == 0 {
                return Err(bad("unexpected EOF reading chunk size"));
            }
            buf.extend_from_slice(&tmp[..n]);
        };
        let size_line = String::from_utf8_lossy(&buf[..line_end]);
        let hex_part = size_line.split(';').next().unwrap_or("").trim();
        let chunk_len =
            usize::from_str_radix(hex_part, 16).map_err(|_| bad("invalid chunk size"))?;
        buf.drain(..line_end + 2);
        if chunk_len == 0 {
            ensure_chunk_bytes(stream, buf, 2)?;
            if &buf[..2] != b"\r\n" {
                return Err(bad("missing CRLF after terminating chunk"));
            }
            buf.drain(..2);
            break;
        }
        if out.len().saturating_add(chunk_len) > max_body {
            return Err((413, format!("the body exceeds {max_body} bytes")));
        }
        ensure_chunk_bytes(stream, buf, chunk_len + 2)?;
        out.extend_from_slice(&buf[..chunk_len]);
        if &buf[chunk_len..chunk_len + 2] != b"\r\n" {
            return Err(bad("missing CRLF after chunk payload"));
        }
        buf.drain(..chunk_len + 2);
    }
    Ok(out)
}

fn route(
    request: Request,
    role: ListenerRole,
    peer_cert_sha256: Option<&str>,
    shared: &Shared,
) -> Response {
    let path = request.path.split('?').next().unwrap_or_default();
    let is_data_route = request.method == "POST" && path.starts_with("/call/");
    let is_admin_route = matches!(
        (request.method.as_str(), path),
        ("GET", "/status")
            | ("POST", "/upgrade")
            | ("POST", "/rollback")
            | ("POST", "/outcome")
            | ("POST", "/shutdown")
    );
    match role {
        ListenerRole::DataOnly if is_admin_route => {
            return reply(
                403,
                json!({ "error": "control-plane endpoints are restricted to the admin listener" }),
            );
        }
        ListenerRole::AdminOnly if is_data_route => {
            return reply(
                403,
                json!({ "error": "data-plane /call endpoints are not served on the admin listener" }),
            );
        }
        _ => {}
    }

    match (request.method.as_str(), path) {
        ("POST", path) if path.starts_with("/call/") => call(
            &path["/call/".len()..],
            &request.headers,
            &request.body,
            shared,
        ),
        ("GET", "/status") => status(shared),
        ("GET", "/health") => health(shared),
        ("GET", "/metrics") => metrics(shared),
        ("POST", "/upgrade") => {
            match shared.auth.verify(
                &request.method,
                path,
                &request.headers,
                &request.body,
                peer_cert_sha256,
            ) {
                Ok(identity) => upgrade(&request.body, &identity, shared),
                Err(err) => reply(err.status, json!({ "error": err.detail })),
            }
        }
        ("POST", "/rollback") => {
            match shared.auth.verify(
                &request.method,
                path,
                &request.headers,
                &request.body,
                peer_cert_sha256,
            ) {
                Ok(identity) => rollback(&identity, shared),
                Err(err) => reply(err.status, json!({ "error": err.detail })),
            }
        }
        ("POST", "/outcome") => {
            match shared.auth.verify(
                &request.method,
                path,
                &request.headers,
                &request.body,
                peer_cert_sha256,
            ) {
                Ok(_) => outcome(&request.body, shared),
                Err(err) => reply(err.status, json!({ "error": err.detail })),
            }
        }
        ("POST", "/shutdown") => {
            if let Err(err) = shared.auth.verify(
                &request.method,
                path,
                &request.headers,
                &request.body,
                peer_cert_sha256,
            ) {
                return reply(err.status, json!({ "error": err.detail }));
            }
            shared.stopping.store(true, Ordering::SeqCst);
            reply(200, json!({ "stopping": true }))
        }
        _ => reply(
            404,
            json!({ "error": format!("no route for {} {}", request.method, request.path) }),
        ),
    }
}

fn call(
    gateway: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    shared: &Shared,
) -> Response {
    shared
        .metrics
        .requests_total
        .fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();
    let entry_abi = shared
        .coordinator
        .manifest()
        .entrypoints
        .iter()
        .find(|e| e.gateway == gateway)
        .map(|e| e.abi);
    let is_octet_stream = headers.get("content-type").is_some_and(|ct| {
        ct.to_ascii_lowercase()
            .starts_with("application/octet-stream")
    });

    if is_octet_stream {
        match entry_abi {
            Some(HostAbi::BytesV1) => {
                let res = if let Some(host) = &shared.live_host {
                    host.call_bytes(gateway, body)
                } else {
                    shared.coordinator.call_bytes(gateway, body)
                };
                return match res {
                    Ok((generation, out)) => {
                        let ms = started.elapsed().as_secs_f64() * 1000.0;
                        record_call_count(shared, generation);
                        let summary = json!(out.iter().copied().map(i64::from).collect::<Vec<_>>());
                        let input_summary = json!({ "bytes": body.len() });
                        observe_live_outcome(
                            shared,
                            generation,
                            gateway,
                            &input_summary,
                            &summary,
                            ms,
                            true,
                            false,
                        );
                        Response {
                            status: 200,
                            content_type: "application/octet-stream",
                            body: ResponseBody::Bytes(out),
                            generation: Some(generation),
                        }
                    }
                    Err(error) => handle_call_error(shared, gateway, &Value::Null, started, error),
                };
            }
            Some(HostAbi::BatchF64V1) => {
                if !body.len().is_multiple_of(8) {
                    shared.metrics.errors_total.fetch_add(1, Ordering::Relaxed);
                    return reply(
                        400,
                        json!({ "error": "batch_f64_v1 octet-stream body length must be a multiple of 8 bytes" }),
                    );
                }
                let mut floats = Vec::with_capacity(body.len() / 8);
                for chunk in body.as_chunks::<8>().0 {
                    floats.push(f64::from_le_bytes(*chunk));
                }
                let res = if let Some(host) = &shared.live_host {
                    host.call_f64_batch(gateway, &floats)
                } else {
                    shared.coordinator.call_f64_batch(gateway, &floats)
                };
                return match res {
                    Ok((generation, out)) => {
                        let ms = started.elapsed().as_secs_f64() * 1000.0;
                        record_call_count(shared, generation);
                        let summary = json!(out);
                        let input_summary = json!({ "count": floats.len() });
                        observe_live_outcome(
                            shared,
                            generation,
                            gateway,
                            &input_summary,
                            &summary,
                            ms,
                            true,
                            false,
                        );
                        let mut bytes = Vec::with_capacity(out.len() * 8);
                        for v in out {
                            bytes.extend_from_slice(&v.to_le_bytes());
                        }
                        Response {
                            status: 200,
                            content_type: "application/octet-stream",
                            body: ResponseBody::Bytes(bytes),
                            generation: Some(generation),
                        }
                    }
                    Err(error) => handle_call_error(shared, gateway, &Value::Null, started, error),
                };
            }
            _ => {}
        }
    }

    let text = String::from_utf8_lossy(body);
    let input = if text.trim().is_empty() {
        Value::Null
    } else {
        match serde_json::from_str::<Value>(&text) {
            Ok(input) => input,
            Err(error) => {
                shared.metrics.errors_total.fetch_add(1, Ordering::Relaxed);
                return reply(
                    400,
                    json!({ "error": format!("the body is not JSON: {error}") }),
                );
            }
        }
    };
    let res = if let Some(host) = &shared.live_host {
        host.call(gateway, &input)
    } else {
        shared.coordinator.call(gateway, &input)
    };
    match res {
        Ok((generation, result)) => {
            let ms = started.elapsed().as_secs_f64() * 1000.0;
            record_call_count(shared, generation);
            observe_live_outcome(
                shared, generation, gateway, &input, &result, ms, true, false,
            );
            Response {
                status: 200,
                content_type: "application/json",
                body: ResponseBody::Json(result),
                generation: Some(generation),
            }
        }
        Err(error) => handle_call_error(shared, gateway, &input, started, error),
    }
}

fn record_call_count(shared: &Shared, generation: u64) {
    *shared
        .counts
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(generation)
        .or_insert(0) += 1;
}

fn handle_call_error(
    shared: &Shared,
    gateway: &str,
    input: &Value,
    started: Instant,
    error: EvolutionError,
) -> Response {
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    shared.metrics.errors_total.fetch_add(1, Ordering::Relaxed);
    let msg = error.to_string();
    let is_trap =
        matches!(error, EvolutionError::RuntimeTrap { .. }) || msg.contains("runtime trap");
    if is_trap {
        shared.metrics.traps_total.fetch_add(1, Ordering::Relaxed);
    }
    let current_gen = shared
        .live_host
        .as_ref()
        .and_then(|h| h.generation().ok())
        .or_else(|| shared.coordinator.lease().ok().map(|l| l.generation()));
    if let Some(gen) = current_gen {
        observe_live_outcome(
            shared,
            gen,
            gateway,
            input,
            &json!({ "error": msg }),
            ms,
            false,
            is_trap,
        );
    }
    reply(500, json!({ "error": error.to_string() }))
}

#[allow(clippy::too_many_arguments)]
fn observe_live_outcome(
    shared: &Shared,
    generation: u64,
    gateway: &str,
    input: &Value,
    output: &Value,
    latency_ms: f64,
    call_ok: bool,
    is_trap: bool,
) {
    if !shared.watchdog_cfg.enabled {
        return;
    }
    let constitution_ok = if call_ok {
        let bounds_ok = within(output, shared.min_output, shared.max_output);
        let iris_ok = match &shared.compiled_constitution {
            Some(c) => c.allows(gateway, input, output, true).unwrap_or(false),
            None => true,
        };
        bounds_ok && iris_ok
    } else {
        true
    };

    let overall_ok = call_ok && constitution_ok;
    let trigger_reason = {
        let mut win = shared.watchdog.lock().unwrap_or_else(|p| p.into_inner());
        win.record(
            generation,
            latency_ms,
            overall_ok,
            is_trap || !constitution_ok,
            shared.watchdog_cfg.window_size,
        );
        if generation <= 1 {
            None
        } else if !constitution_ok {
            Some("live constitution violation".to_owned())
        } else if win.consecutive_traps >= shared.watchdog_cfg.max_consecutive_traps {
            Some(format!(
                "consecutive live faults ({}) reached threshold {}",
                win.consecutive_traps, shared.watchdog_cfg.max_consecutive_traps
            ))
        } else if shared.watchdog_cfg.max_error_rate < 1.0
            && win.outcomes.len() >= shared.watchdog_cfg.window_size.min(4)
            && win.error_rate() > shared.watchdog_cfg.max_error_rate
        {
            Some(format!(
                "live error rate {:.3} exceeded threshold {:.3}",
                win.error_rate(),
                shared.watchdog_cfg.max_error_rate
            ))
        } else if shared.watchdog_cfg.max_p99_ms > 0.0
            && win.latencies_ms.len() >= shared.watchdog_cfg.window_size.min(4)
            && win.p99_ms() > shared.watchdog_cfg.max_p99_ms
        {
            Some(format!(
                "live p99 latency {:.2}ms exceeded threshold {:.2}ms",
                win.p99_ms(),
                shared.watchdog_cfg.max_p99_ms
            ))
        } else {
            None
        }
    };

    if let Some(reason) = trigger_reason {
        undo_generation(shared, generation, gateway, constitution_ok, &reason);
        return;
    }
    // Nothing is broken; is the result as good as before?
    let rated = shared
        .coordinator
        .judge()
        .filter(|_| overall_ok)
        .and_then(|judge| judge.rate(gateway, input, output));
    if let Some(Ok(cost)) = rated {
        let _ = note_outcome(shared, generation, gateway, cost);
    }
}

/// Takes the cost of a piece of work that `generation` did. When it shows that
/// the last upgrade made things worse, that is undone, and the reason returned.
fn note_outcome(
    shared: &Shared,
    generation: u64,
    source: &str,
    cost: f64,
) -> Result<Option<String>, String> {
    let worse = shared
        .outcomes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .record(generation, cost)?;
    Ok(worse.filter(|reason| undo_generation(shared, generation, source, true, reason)))
}

/// `POST /outcome` with `{"cost": 1.5, "generation": 2}`: what came of earlier
/// work, told by whoever learns of it. Without a generation it is the running one.
fn outcome(body: &[u8], shared: &Shared) -> Response {
    let told: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let Some(cost) = told["cost"].as_f64() else {
        return reply(
            400,
            json!({ "error": "expected {\"cost\": number, \"generation\": number}" }),
        );
    };
    let running = || shared.coordinator.lease().ok().map(|l| l.generation());
    let generation = match &told["generation"] {
        Value::Null => running(),
        given => given.as_u64().filter(|given| {
            shared
                .outcomes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .knows(*given)
        }),
    };
    let Some(generation) = generation else {
        return reply(400, json!({ "error": "there is no such generation" }));
    };
    if !shared.watchdog_cfg.enabled {
        return reply(409, json!({ "error": "the watchdog is off" }));
    }
    match note_outcome(shared, generation, "outcome", cost) {
        Ok(reason) => reply(
            200,
            json!({
                "undone": reason.is_some(),
                "reason": reason,
                "generation": running(),
            }),
        ),
        Err(error) => reply(400, json!({ "error": error })),
    }
}

/// Rolls `generation` back if it is still the active one.
fn undo_generation(
    shared: &Shared,
    generation: u64,
    gateway: &str,
    allowed: bool,
    reason: &str,
) -> bool {
    let mut admin = shared.admin.lock().unwrap_or_else(|p| p.into_inner());
    let Some(pos) = admin
        .promotions
        .iter()
        .rposition(|r| r.swap.generation == generation)
    else {
        return false;
    };
    let receipt = admin.promotions[pos].clone();
    let mut obs = EvolutionEvent::new(EvolutionEventKind::Observation, &receipt.candidate_hash);
    obs.generation = Some(generation);
    obs.constitution_hash = Some(receipt.constitution_hash.clone());
    obs.policy_hash = Some(receipt.policy_hash.clone());
    obs.decision = Some(format!("watchdog triggered rollback: {reason}"));
    obs.evidence.insert("gateway".into(), gateway.to_owned());
    obs.evidence.insert("reason".into(), reason.to_owned());
    obs.evidence.insert("allowed".into(), allowed.to_string());
    let _ = admin.audit.append(obs);

    let Ok(Some((restored_gen, handoff))) = shared
        .coordinator
        .rollback_if_active_generation(generation, &receipt)
    else {
        return false;
    };
    if let Some(host) = &shared.live_host {
        let _ = host.rollback_if_active_generation(generation);
    }
    shared
        .outcomes
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .rolled_back(restored_gen);
    admin.promotions.remove(pos);
    let _ = admin
        .audit
        .append(receipt.undone_event(restored_gen, &handoff, reason));
    shared
        .metrics
        .rollbacks_total
        .fetch_add(1, Ordering::Relaxed);
    shared
        .metrics
        .auto_rollbacks_total
        .fetch_add(1, Ordering::Relaxed);
    shared.record(
        ServeEventKind::RolledBack,
        Some(restored_gen),
        format!("generation {generation} auto-rolled back to generation {restored_gen}: {reason}"),
    );
    true
}

fn status(shared: &Shared) -> Response {
    let snap = if let Some(host) = &shared.live_host {
        host.snapshot_state()
    } else {
        shared.coordinator.snapshot_state()
    };
    let (generation, state) = match snap {
        Ok(snapshot) => snapshot,
        Err(error) => return reply(500, json!({ "error": error.to_string() })),
    };
    let served_by: serde_json::Map<String, Value> = shared
        .counts
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .map(|(generation, count)| (generation.to_string(), Value::from(*count)))
        .collect();
    let events = shared
        .events
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    Response {
        status: 200,
        content_type: "application/json",
        body: ResponseBody::Json(json!({
            "program": shared.coordinator.manifest().program_id,
            "generation": generation,
            "requests": shared.requests(),
            "served_by": served_by,
            "state": state,
            "events": events,
            "tls": shared.tls_enabled,
            "live_sandbox": shared.live_sandbox_enabled,
        })),
        generation: Some(generation),
    }
}

fn health(shared: &Shared) -> Response {
    let generation = shared
        .live_host
        .as_ref()
        .and_then(|h| h.generation().ok())
        .or_else(|| shared.coordinator.lease().ok().map(|l| l.generation()))
        .unwrap_or(0);
    let stopping = shared.stopping.load(Ordering::SeqCst);
    Response {
        status: 200,
        content_type: "application/json",
        body: ResponseBody::Json(json!({
            "status": if stopping { "draining" } else { "healthy" },
            "program": shared.coordinator.manifest().program_id,
            "generation": generation,
            "active_connections": shared.metrics.active_connections.load(Ordering::Relaxed),
            "tls": shared.tls_enabled,
            "live_sandbox": shared.live_sandbox_enabled,
            "uptime_ms": shared.started.elapsed().as_millis() as u64,
        })),
        generation: Some(generation),
    }
}

fn metrics(shared: &Shared) -> Response {
    let generation = shared
        .live_host
        .as_ref()
        .and_then(|h| h.generation().ok())
        .or_else(|| shared.coordinator.lease().ok().map(|l| l.generation()))
        .unwrap_or(0);
    let p99 = shared
        .watchdog
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .p99_ms();
    let body = format!(
        "# HELP iris_evolve_requests_total Total gateway requests received\n\
# TYPE iris_evolve_requests_total counter\n\
iris_evolve_requests_total {}\n\
# HELP iris_evolve_errors_total Total failed gateway calls\n\
# TYPE iris_evolve_errors_total counter\n\
iris_evolve_errors_total {}\n\
# HELP iris_evolve_traps_total Total runtime traps caught across ORC boundary\n\
# TYPE iris_evolve_traps_total counter\n\
iris_evolve_traps_total {}\n\
# HELP iris_evolve_promotions_total Total promoted candidate generations\n\
# TYPE iris_evolve_promotions_total counter\n\
iris_evolve_promotions_total {}\n\
# HELP iris_evolve_rejections_total Total rejected candidate promotions\n\
# TYPE iris_evolve_rejections_total counter\n\
iris_evolve_rejections_total {}\n\
# HELP iris_evolve_rollbacks_total Total rollbacks executed\n\
# TYPE iris_evolve_rollbacks_total counter\n\
iris_evolve_rollbacks_total {}\n\
# HELP iris_evolve_auto_rollbacks_total Total automatic watchdog rollbacks\n\
# TYPE iris_evolve_auto_rollbacks_total counter\n\
iris_evolve_auto_rollbacks_total {}\n\
# HELP iris_evolve_active_generation Active program generation\n\
# TYPE iris_evolve_active_generation gauge\n\
iris_evolve_active_generation {}\n\
# HELP iris_evolve_active_connections Currently open HTTP/TLS connections\n\
# TYPE iris_evolve_active_connections gauge\n\
iris_evolve_active_connections {}\n\
# HELP iris_evolve_keepalive_reused_total Requests served on reused keep-alive connections\n\
# TYPE iris_evolve_keepalive_reused_total counter\n\
iris_evolve_keepalive_reused_total {}\n\
# HELP iris_evolve_h2_streams_total HTTP/2 streams served\n\
# TYPE iris_evolve_h2_streams_total counter\n\
iris_evolve_h2_streams_total {}\n\
# HELP iris_evolve_p99_latency_ms Rolling p99 gateway latency in ms\n\
# TYPE iris_evolve_p99_latency_ms gauge\n\
iris_evolve_p99_latency_ms {:.3}\n",
        shared.metrics.requests_total.load(Ordering::Relaxed),
        shared.metrics.errors_total.load(Ordering::Relaxed),
        shared.metrics.traps_total.load(Ordering::Relaxed),
        shared.metrics.promotions_total.load(Ordering::Relaxed),
        shared.metrics.rejections_total.load(Ordering::Relaxed),
        shared.metrics.rollbacks_total.load(Ordering::Relaxed),
        shared.metrics.auto_rollbacks_total.load(Ordering::Relaxed),
        generation,
        shared.metrics.active_connections.load(Ordering::Relaxed),
        shared
            .metrics
            .keepalive_reused_total
            .load(Ordering::Relaxed),
        shared.metrics.h2_streams_total.load(Ordering::Relaxed),
        p99,
    );
    reply_text(200, "text/plain; version=0.0.4; charset=utf-8", body)
}

/// Every number in `value` lies in `[low, high]`.
fn within(value: &Value, low: f64, high: f64) -> bool {
    match value {
        Value::Number(number) => number.as_f64().is_some_and(|v| v >= low && v <= high),
        Value::Array(items) => items.iter().all(|item| within(item, low, high)),
        Value::Object(map) => map.values().all(|item| within(item, low, high)),
        _ => true,
    }
}

fn attach_identity_evidence(event: &mut EvolutionEvent, identity: &AuthIdentity) {
    event
        .evidence
        .insert("principal".into(), identity.principal.clone());
    event
        .evidence
        .insert("auth_method".into(), identity.method.to_owned());
    if let Some(fp) = &identity.peer_cert_sha256 {
        event.evidence.insert("peer_cert_sha256".into(), fp.clone());
    }
    if let Some(nonce) = &identity.nonce {
        event.evidence.insert("nonce".into(), nonce.clone());
    }
}

fn upgrade(body: &[u8], identity: &AuthIdentity, shared: &Shared) -> Response {
    let Ok(source) = std::str::from_utf8(body) else {
        return reply(400, json!({ "error": "the candidate is not UTF-8" }));
    };
    let mut admin = shared.admin.lock().unwrap_or_else(|p| p.into_inner());
    admin.upgrades += 1;
    let name = format!("upgrade_{}", admin.upgrades);
    let module = match super::compile_candidate(source, &name) {
        Ok(module) => module,
        Err(error) => {
            shared
                .metrics
                .rejections_total
                .fetch_add(1, Ordering::Relaxed);
            let event = shared.record(ServeEventKind::Rejected, None, format!("{name}: {error}"));
            return reply(
                422,
                json!({ "promoted": false, "gate": "compile", "detail": event.detail }),
            );
        }
    };
    let mut auth_obs = EvolutionEvent::new(
        EvolutionEventKind::Observation,
        super::sha256_hex(source.as_bytes()),
    );
    auth_obs.decision = Some("authenticated upgrade offered".into());
    attach_identity_evidence(&mut auth_obs, identity);
    let _ = admin.audit.append(auth_obs);

    let (low, high) = (shared.min_output, shared.max_output);
    let compiled_const = shared.compiled_constitution.clone();
    let sandbox_module = shared.live_host.is_some().then(|| module.clone());
    let outcome = shared.coordinator.evaluate_and_promote(
        source,
        module,
        &shared.scenarios,
        &shared.constitution,
        |step, output| {
            if !within(output, low, high) {
                return false;
            }
            if let Some(c) = &compiled_const {
                return c
                    .allows(&step.gateway, &step.input, output, false)
                    .unwrap_or(false);
            }
            true
        },
        Some(&mut admin.audit),
    );
    match outcome {
        Ok(receipt) => {
            if let (Some(host), Some(s_mod)) = (&shared.live_host, sandbox_module) {
                if let Err(err) = host.promote(receipt.swap.generation, &s_mod) {
                    let _ = shared.coordinator.rollback_carrying_state(&receipt);
                    shared
                        .metrics
                        .rejections_total
                        .fetch_add(1, Ordering::Relaxed);
                    let event =
                        shared.record(ServeEventKind::Rejected, None, format!("{name}: {err}"));
                    return reply(
                        500,
                        json!({ "promoted": false, "gate": "live_sandbox", "detail": event.detail }),
                    );
                }
            }
            shared
                .outcomes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .promoted(receipt.swap.generation);
            shared
                .metrics
                .promotions_total
                .fetch_add(1, Ordering::Relaxed);
            let handoff = &receipt.handoff;
            let detail = format!(
                "{name}: generation {} after {}/7 gates; carries {}{}{}",
                receipt.swap.generation,
                receipt.gates.len(),
                list(&handoff.carried),
                if handoff.initialised.is_empty() {
                    String::new()
                } else {
                    format!(", initialises {}", list(&handoff.initialised))
                },
                if handoff.dropped.is_empty() {
                    String::new()
                } else {
                    format!(", drops {}", list(&handoff.dropped))
                },
            );
            shared.record(
                ServeEventKind::Promoted,
                Some(receipt.swap.generation),
                detail,
            );
            let body = json!({
                "promoted": true,
                "generation": receipt.swap.generation,
                "replaced": receipt.swap.replaced_generation,
                "principal": identity.principal,
                "gates": receipt.gates.iter().map(|evidence| json!({
                    "gate": evidence.gate.name(),
                    "detail": evidence.detail,
                })).collect::<Vec<_>>(),
                "carried": handoff.carried,
                "initialised": handoff.initialised,
                "reinitialised": handoff.reinitialised,
                "dropped": handoff.dropped,
                "canary": {
                    "compared": receipt.metrics.compared_steps,
                    "candidate_exact": receipt.metrics.candidate_exact,
                    "baseline_exact": receipt.metrics.baseline_exact,
                },
                "fresh": receipt.fresh,
            });
            let generation = receipt.swap.generation;
            admin.promotions.push(receipt);
            Response {
                status: 200,
                content_type: "application/json",
                body: ResponseBody::Json(body),
                generation: Some(generation),
            }
        }
        Err(error) => {
            shared
                .metrics
                .rejections_total
                .fetch_add(1, Ordering::Relaxed);
            let gate = match &error {
                EvolutionError::Gate { gate, .. } => gate.name(),
                EvolutionError::Compile(_) => "compile",
                _ => "runtime",
            };
            let event = shared.record(ServeEventKind::Rejected, None, format!("{name}: {error}"));
            reply(
                409,
                json!({ "promoted": false, "gate": gate, "detail": event.detail }),
            )
        }
    }
}

fn rollback(identity: &AuthIdentity, shared: &Shared) -> Response {
    let mut admin = shared.admin.lock().unwrap_or_else(|p| p.into_inner());
    let Some(receipt) = admin.promotions.pop() else {
        return reply(409, json!({ "error": "no promotion to roll back" }));
    };
    match shared.coordinator.rollback_carrying_state(&receipt) {
        Ok((generation, handoff)) => {
            if let Some(host) = &shared.live_host {
                if let Err(err) = host.rollback_if_active_generation(receipt.swap.generation) {
                    admin.promotions.push(receipt);
                    return reply(500, json!({ "error": err.to_string() }));
                }
            }
            shared
                .outcomes
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .rolled_back(generation);
            let mut event =
                EvolutionEvent::new(EvolutionEventKind::RolledBack, &receipt.candidate_hash);
            event.generation = Some(generation);
            event.policy_hash = Some(receipt.policy_hash.clone());
            event.decision = Some("operator rollback".into());
            event.evidence.insert(
                "rolled_back_generation".into(),
                receipt.swap.generation.to_string(),
            );
            event
                .evidence
                .insert("carried".into(), handoff.carried.join(","));
            attach_identity_evidence(&mut event, identity);
            if let Err(error) = admin.audit.append(event) {
                return reply(500, json!({ "error": format!("audit: {error}") }));
            }
            shared
                .metrics
                .rollbacks_total
                .fetch_add(1, Ordering::Relaxed);
            shared.record(
                ServeEventKind::RolledBack,
                Some(generation),
                format!(
                    "generation {} replaced by generation {generation}; carries {}",
                    receipt.swap.generation,
                    list(&handoff.carried)
                ),
            );
            Response {
                status: 200,
                content_type: "application/json",
                body: ResponseBody::Json(json!({
                    "generation": generation,
                    "rolled_back": receipt.swap.generation,
                    "carried": handoff.carried,
                    "kept": handoff.initialised,
                    "principal": identity.principal,
                })),
                generation: Some(generation),
            }
        }
        Err(error) => {
            admin.promotions.push(receipt);
            reply(500, json!({ "error": error.to_string() }))
        }
    }
}

fn list(names: &[String]) -> String {
    if names.is_empty() {
        "nothing".to_owned()
    } else {
        names.join(", ")
    }
}

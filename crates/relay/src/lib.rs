mod client_ip;
mod config;
mod console;
mod https;
mod metrics;
mod private;
mod ratemap;
mod registry;
mod serve;
mod session;
mod turn;

use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use client_ip::TrustedProxies;
pub use config::{ConfigError, Settings};
pub use serve::serve;
use futures_util::{SinkExt, StreamExt};
use console::Console;
use metrics::Metrics;
use private::{cut_off, Member, Meter, Private};
use ratemap::RateMap;
use registry::{CloseOutbound, Outbound, PairedViewer, Registry};
use session::Bridge;
use std::collections::HashMap;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::sync::{watch, Notify};
use turn::Turn;

// Control frames after pairing (ICE candidates, auth, monitor selection) are
// bursty during session setup, so they get a generous bucket; the byte cap
// still bounds total traffic. Before pairing the relay reads only the first
// message, and that is limited per IP by the attempt and connect buckets.
const DEFAULT_SESSION_CONTROL_BURST: u64 = 64;
const DEFAULT_SESSION_CONTROL_PER_SEC: u64 = 16;
const DEFAULT_BYTES_PER_SEC: u64 = 64 * 1024 * 1024;
const DEFAULT_BYTE_BURST: u64 = 8 * 1024 * 1024;
const DEFAULT_HANDSHAKE_TIMEOUT_SECS: u64 = 15;
const DEFAULT_PAIR_TIMEOUT_SECS: u64 = 60;
// Applies only to paired sockets, where both peers send a keepalive every
// ~15 s. A parked host registration waits under the pair timeout instead and
// is never subject to this.
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 60;
// The relay is a blind forwarder: a single WebSocket message carries either a
// tiny Register/Connect signal OR an opaque payload frame it pipes between
// peers. The cap therefore has to clear the largest legitimate forwarded frame
// (the host caps a video frame at 4 MiB), so it cannot be a signaling-sized
// value without dropping real media/file frames. 8 MiB bounds a single message
// well below tungstenite's 64 MiB default while passing all legitimate
// traffic; the retained-memory DoS is closed by strict Register field
// validation (9-digit id, 64-hex token) plus the per-IP limits, not by this.
const DEFAULT_MAX_SIGNAL_MESSAGE: usize = 8 * 1024 * 1024;
/// A pre-pairing signal (Register/Connect/Presence) is well under 1 KiB; this
/// bound rejects an oversized first message before it is buffered or parsed.
const SIGNAL_MESSAGE_MAX: usize = 64 * 1024;
const DEFAULT_CONNECTION_ATTEMPT_BURST: u32 = 20;
const DEFAULT_CONNECTION_ATTEMPT_REFILL_SECS: u64 = 10;
const DEFAULT_SWEEP_SECS: u64 = 60;
/// Frames queued toward one peer before the other peer's reads pause. Kept small
/// to bound both latency and the memory one pair can pin: at the forwarded-frame
/// cap this is the worst-case queued bytes per direction, so a slow or stalled
/// receiver cannot make the relay hold hundreds of MiB per session. The byte
/// budget (`registry::MAX_QUEUED_BYTES`) bounds it further.
const PEER_QUEUE: usize = 3;
/// Sent to every open socket when the relay stops, so clients reconnect
/// (to another relay, or this one once it is back) instead of waiting out a
/// timeout.
const GOING_AWAY: u16 = 1001;
/// How long a closing socket's writer gets to flush its last frames.
const CLOSE_FLUSH: Duration = Duration::from_secs(2);

#[derive(Clone)]
pub struct RelayState {
    registry: Registry,
    limits: Arc<ConnectionLimits>,
    config: RelayConfig,
    proxies: Arc<TrustedProxies>,
    shutdown: watch::Receiver<bool>,
    metrics: Arc<Metrics>,
    turn: Option<Arc<Turn>>,
    /// Set in private mode.
    private: Option<Arc<Private>>,
    _shutdown_keepalive: Option<watch::Sender<bool>>,
}

#[derive(Clone, Debug)]
struct RelayConfig {
    session_control_burst: u64,
    session_control_per_sec: u64,
    bytes_per_sec: u64,
    byte_burst: u64,
    handshake_timeout: Duration,
    pair_timeout: Duration,
    idle_timeout: Duration,
    max_signal_message: usize,
    connection_attempt_burst: u32,
    connection_attempt_refill: Duration,
    sweep_interval: Duration,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            session_control_burst: DEFAULT_SESSION_CONTROL_BURST,
            session_control_per_sec: DEFAULT_SESSION_CONTROL_PER_SEC,
            bytes_per_sec: DEFAULT_BYTES_PER_SEC,
            byte_burst: DEFAULT_BYTE_BURST,
            handshake_timeout: Duration::from_secs(DEFAULT_HANDSHAKE_TIMEOUT_SECS),
            pair_timeout: Duration::from_secs(DEFAULT_PAIR_TIMEOUT_SECS),
            idle_timeout: Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
            max_signal_message: DEFAULT_MAX_SIGNAL_MESSAGE,
            connection_attempt_burst: DEFAULT_CONNECTION_ATTEMPT_BURST,
            connection_attempt_refill: Duration::from_secs(DEFAULT_CONNECTION_ATTEMPT_REFILL_SECS),
            sweep_interval: Duration::from_secs(DEFAULT_SWEEP_SECS),
        }
    }
}

struct ConnectionLimits {
    max: usize,
    per_ip: usize,
    active: AtomicUsize,
    /// Bounded by `max`: an entry exists only while that IP has a connection open.
    ips: Mutex<HashMap<IpAddr, usize>>,
    attempts: RateMap<IpAddr>,
}

impl ConnectionLimits {
    fn new(max: usize, per_ip: usize, attempt_burst: u32, attempt_refill: Duration, max_rate_entries: usize) -> Self {
        Self { max, per_ip, active: AtomicUsize::new(0), ips: Mutex::new(HashMap::new()), attempts: RateMap::new(attempt_burst, attempt_refill, max_rate_entries) }
    }

    fn from_settings(settings: &Settings) -> Self {
        let config = &settings.relay;
        Self::new(settings.max_connections, settings.max_connections_per_ip, config.connection_attempt_burst, config.connection_attempt_refill, settings.registry.max_rate_entries)
    }

    fn try_acquire(self: &Arc<Self>, ip: IpAddr) -> Option<ConnectionGuard> {
        // Count per IPv4 address or IPv6 /64, so one IPv6 allocation cannot open
        // unlimited connections (or fill the attempt map) by rotating addresses.
        let key = registry::rate_key(ip);
        if !self.attempts.allow(key) { return None; }
        let mut ips = self.ips.lock().expect("connection limits lock poisoned");
        let current = ips.get(&key).copied().unwrap_or(0);
        if self.active.load(Ordering::Relaxed) >= self.max || current >= self.per_ip { return None; }
        self.active.fetch_add(1, Ordering::Relaxed);
        *ips.entry(key).or_default() += 1;
        Some(ConnectionGuard { limits: Arc::clone(self), ip: key })
    }

    fn active(&self) -> usize { self.active.load(Ordering::Relaxed) }
}

struct ConnectionGuard { limits: Arc<ConnectionLimits>, ip: IpAddr }

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.limits.active.fetch_sub(1, Ordering::Relaxed);
        let mut ips = self.limits.ips.lock().expect("connection limits lock poisoned");
        if let Some(count) = ips.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 { ips.remove(&self.ip); }
        }
    }
}

#[derive(Clone, Debug)]
struct TokenBucket { tokens: f64, capacity: f64, refill_per_sec: f64, last: Instant }

impl TokenBucket {
    fn new(capacity: u64, refill_per_sec: u64) -> Self {
        Self { tokens: capacity as f64, capacity: capacity as f64, refill_per_sec: refill_per_sec as f64, last: Instant::now() }
    }

    fn allow(&mut self, amount: usize) -> bool {
        let now = Instant::now();
        self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64() * self.refill_per_sec).min(self.capacity);
        self.last = now;
        if self.tokens >= amount as f64 { self.tokens -= amount as f64; true } else { false }
    }
}

/// Handle to a running relay's shared state, for stats and persistence.
#[derive(Clone)]
pub struct RelayHandle { registry: Registry, limits: Arc<ConnectionLimits>, metrics: Arc<Metrics>, turn: Option<Arc<Turn>>, console: Option<Arc<Console>> }

impl RelayHandle {
    pub fn active_connections(&self) -> usize { self.limits.active() }

    /// Waits up to `timeout` for every WebSocket connection to close and for
    /// the TURN credentials they held to be revoked. True once none are left.
    /// Used on shutdown, after sockets were told to close.
    pub async fn wait_idle(&self, timeout: Duration) -> bool {
        tokio::time::timeout(timeout, async {
            while self.limits.active() > 0 || self.turn.as_ref().is_some_and(|turn| turn.active() > 0) { tokio::time::sleep(Duration::from_millis(20)).await; }
        }).await.is_ok()
    }

    /// Whether a host with this ID is registered and online. Lets tests wait
    /// for a registration to land instead of sleeping.
    pub fn is_online(&self, id: &str) -> bool { self.registry.is_online(id) }

    /// Saves ID bindings to `RELAY_STATE_FILE` if any changed. Call on shutdown.
    pub fn persist(&self) -> std::io::Result<bool> { self.registry.persist_if_dirty() }

    /// Current counters in the Prometheus text format.
    pub fn metrics_text(&self) -> String { self.metrics.render(self.limits.active(), self.registry.binding_count(), self.console.is_some()) }

    /// Reports the last usage to the console of a private relay, taking at
    /// most `timeout`. Call on shutdown, once connections have closed.
    pub async fn final_sync(&self, timeout: Duration) {
        let Some(console) = &self.console else { return };
        let result = tokio::time::timeout(timeout, console.flush()).await.unwrap_or_else(|_| Err("timed out".into()));
        if let Err(error) = result { log::warn!("event=console_sync_failed the last usage was not reported: {error}"); }
    }
}

/// A router serving only `GET /metrics`, meant for its own listener
/// (`RELAY_METRICS_ADDR`) so the numbers are not public on the relay port.
pub fn metrics_router(handle: RelayHandle) -> Router {
    Router::new().route("/metrics", get(|State(handle): State<RelayHandle>| async move {
        ([(axum::http::header::CONTENT_TYPE, "text/plain; version=0.0.4; charset=utf-8")], handle.metrics_text())
    })).with_state(handle)
}

/// A relay with settings from the environment. Panics on invalid settings or
/// an unreadable state file; [`relay`] reports those instead.
pub fn app() -> Router {
    let (tx, rx) = watch::channel(false);
    build(&env_settings(), rx, Some(tx)).expect("relay state").0
}

pub fn app_with_shutdown(shutdown: watch::Receiver<bool>) -> Router { relay_with_shutdown(shutdown).0 }

/// Like [`app_with_shutdown`], also returning a [`RelayHandle`].
pub fn relay_with_shutdown(shutdown: watch::Receiver<bool>) -> (Router, RelayHandle) {
    build(&env_settings(), shutdown, None).expect("relay state")
}

/// Builds the relay from validated `settings`, loading the state file if one
/// is configured. A state file that exists but cannot be read is an error:
/// starting empty would let the next save overwrite every saved ID.
pub fn relay(settings: &Settings, shutdown: watch::Receiver<bool>) -> std::io::Result<(Router, RelayHandle)> {
    build(settings, shutdown, None)
}

fn env_settings() -> Settings { Settings::from_env().unwrap_or_else(|error| panic!("{error}")) }

fn build(settings: &Settings, shutdown: watch::Receiver<bool>, keepalive: Option<watch::Sender<bool>>) -> std::io::Result<(Router, RelayHandle)> {
    let limits = Arc::new(ConnectionLimits::from_settings(settings));
    let registry = Registry::new(settings.registry.clone());
    if let Some(path) = registry.state_file() {
        let count = registry.load(path).map_err(|error| std::io::Error::new(error.kind(), format!(
            "could not load relay state from {}: {error}. Fix or move the file aside to start with no saved IDs.", path.display(),
        )))?;
        log::info!("loaded {count} id bindings from {}", path.display());
    }
    let metrics = Arc::new(Metrics::default());
    let turn = settings.turn.clone().map(|config| Arc::new(Turn::new(config, settings.registry.max_rate_entries, Arc::clone(&metrics))));
    if turn.is_some() { log::info!("offering Cloudflare TURN to paired peers"); }
    let private = settings.private.as_ref().map(|config| (config, Arc::new(Private::new(config))));
    let answer = registry.restore_answer(|answer| settings.private.as_ref().is_some_and(|config| answer.is_for(config)));
    if let (Some((_, private)), Some(answer)) = (&private, answer) {
        private.apply(answer.into_state());
        log::info!("starting from the console's last answer in the state file");
    }
    let console = private.as_ref().map(|(config, private)| Arc::new(Console::new(config, Arc::clone(private), registry.clone(), Arc::clone(&limits), Arc::clone(&metrics))));
    let private = private.map(|(_, private)| private);
    if private.is_some() { log::info!("private mode: serving only devices with a pass from the console"); }
    let state = RelayState { registry: registry.clone(), limits: Arc::clone(&limits), config: settings.relay.clone(), proxies: Arc::new(settings.proxies.clone()), shutdown, metrics: Arc::clone(&metrics), turn: turn.clone(), private, _shutdown_keepalive: keepalive };
    spawn_maintenance(&state);
    if let (Some(console), Ok(runtime)) = (&console, tokio::runtime::Handle::try_current()) {
        let (console, shutdown) = (Arc::clone(console), state.shutdown.clone());
        runtime.spawn(async move { console.run(shutdown).await });
    }
    Ok((app_with_state(state), RelayHandle { registry, limits, metrics, turn, console }))
}

/// Every `sweep_interval`: drop expired bindings and idle rate buckets, save
/// the state file if it changed, and log the connection count.
fn spawn_maintenance(state: &RelayState) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
    let registry = state.registry.clone();
    let limits = Arc::clone(&state.limits);
    let turn = state.turn.clone();
    let mut shutdown = state.shutdown.clone();
    let period = state.config.sweep_interval;
    runtime.spawn(async move {
        let mut interval = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
        let mut last_logged = None;
        loop {
            tokio::select! {
                _ = interval.tick() => {}
                result = shutdown.changed() => { if result.is_err() || *shutdown.borrow() { break; } continue; }
            }
            let now = Instant::now();
            let stats = registry.sweep(now);
            limits.attempts.sweep(now);
            if let Some(turn) = &turn { turn.sweep(now); }
            let snapshot = (limits.active(), registry.binding_count());
            if last_logged != Some(snapshot) || stats.bindings_removed > 0 {
                log::info!("event=stats active_connections={} id_bindings={} expired_bindings={}", snapshot.0, snapshot.1, stats.bindings_removed);
                last_logged = Some(snapshot);
            }
            let saver = registry.clone();
            match tokio::task::spawn_blocking(move || saver.persist_if_dirty()).await {
                Ok(Err(error)) => log::warn!("could not save relay state: {error}"),
                Err(error) => log::warn!("relay state save task failed: {error}"),
                Ok(Ok(_)) => {}
            }
        }
    });
}

fn app_with_state(state: RelayState) -> Router {
    Router::new().route("/ws", get(ws_handler)).route("/health", get(health_handler)).with_state(state)
}

/// Ready means the relay is accepting connections: the state file (if any) is
/// loaded before the router exists, so the only not-ready state is shutting
/// down. Answering 503 then lets a proxy stop routing here at once. Kept
/// cheap: no locks and no registry scan, so a busy health checker costs
/// nothing.
async fn health_handler(State(state): State<RelayState>) -> Response {
    let json = [(axum::http::header::CONTENT_TYPE, "application/json")];
    if *state.shutdown.borrow() {
        return (StatusCode::SERVICE_UNAVAILABLE, json, r#"{"status":"shutting_down"}"#).into_response();
    }
    (json, r#"{"status":"ok"}"#).into_response()
}

async fn ws_handler(ws: WebSocketUpgrade, ConnectInfo(addr): ConnectInfo<SocketAddr>, headers: HeaderMap, State(state): State<RelayState>) -> Response {
    let client = state.proxies.client_ip(addr.ip(), &headers);
    let guard = state.limits.try_acquire(client);
    if guard.is_none() { state.log_event("connection_rejected", client, "capacity"); }
    ws.max_message_size(state.config.max_signal_message).max_frame_size(state.config.max_signal_message)
        .on_upgrade(move |socket| handle(socket, state, client, guard))
}

async fn handle(socket: WebSocket, state: RelayState, addr: IpAddr, guard: Option<ConnectionGuard>) {
    let Some(_guard) = guard else {
        let mut socket = socket;
        let _ = socket.send(Message::Binary(session::error_frame(protocol::control::ERROR_RELAY_BUSY).into())).await;
        let _ = socket.send(Message::Close(Some(CloseFrame { code: 1013, reason: "relay capacity".into() }))).await;
        return;
    };
    state.metrics.accepted();
    log::info!("event=connection_open remote={addr} reason=accepted active_connections={}", state.limits.active());
    let (mut sink, mut stream) = socket.split();
    // Kept short: a deep queue here is seconds of stale video when the
    // receiving peer is slower than the sender. A full queue backpressures
    // the sending peer, whose host bounds video in flight.
    // Byte-budgeted toward this peer: the sender acquires budget per frame and
    // the writer below releases it as it drains, so a slow/stalled receiver
    // backpressures the sender instead of growing memory without bound.
    let budget = Arc::new(tokio::sync::Semaphore::new(registry::MAX_QUEUED_BYTES));
    let (raw_tx, mut my_rx) = mpsc::channel::<Vec<u8>>(PEER_QUEUE);
    let my_tx = registry::Outbound::new(raw_tx, Arc::clone(&budget));
    let (close_tx, close_rx) = watch::channel::<Option<CloseFrame>>(None);
    let mut writer_close_rx = close_rx.clone();
    // A receiver that stops reading (or whose TCP path went dead) stalls the
    // write; give up on it after the idle timeout rather than holding the
    // socket and its queued bytes indefinitely.
    let write_timeout = state.config.idle_timeout;
    let ping = Arc::new(Notify::new());
    let ping_asked = Arc::clone(&ping);
    let budget_guard = registry::CloseBudgetOnDrop(Arc::clone(&budget));
    let writer = tokio::spawn(async move {
        // Moved in so it drops with the task, even if aborted unpolled.
        let _budget_guard = budget_guard;
        loop {
            tokio::select! {
                () = ping_asked.notified() => {
                    if !matches!(tokio::time::timeout(write_timeout, sink.send(Message::Ping(PROBE.into()))).await, Ok(Ok(()))) { break; }
                }
                Some(bytes) = my_rx.recv() => {
                    let cost = registry::Outbound::permits_for(bytes.len());
                    let sent = matches!(tokio::time::timeout(write_timeout, sink.send(Message::Binary(bytes.into()))).await, Ok(Ok(())));
                    // Return the frame's budget once it is off the queue.
                    budget.add_permits(cost);
                    if !sent { break; }
                }
                result = writer_close_rx.changed() => {
                    if result.is_err() { break; }
                    let close = writer_close_rx.borrow().clone();
                    if let Some(close) = close {
                        // Flush frames queued before the close (such as an
                        // error code) so the select race cannot drop them.
                        let _ = tokio::time::timeout(Duration::from_secs(1), async {
                            while let Ok(bytes) = my_rx.try_recv() {
                                if sink.send(Message::Binary(bytes.into())).await.is_err() { return; }
                            }
                            let _ = sink.send(Message::Close(Some(close))).await;
                        }).await;
                    }
                    break;
                }
                else => break,
            }
        }
    });

    let mut shutdown = state.shutdown.clone();
    let first = tokio::select! {
        _ = shutdown.changed() => { close_self(&close_tx, writer, going_away()).await; state.log_event("connection_close", addr, "shutdown"); return; }
        result = tokio::time::timeout(state.config.handshake_timeout, stream.next()) => result.ok().flatten().and_then(Result::ok),
    };
    let Some(Message::Binary(first)) = first else { writer.abort(); state.log_event("connection_close", addr, "handshake"); return; };
    // The first message is always a signal (Register/Connect/Presence), never a
    // forwarded frame, so it is tiny. Reject an oversized one before parsing it,
    // so a pre-auth connection cannot make the relay buffer or deserialize
    // megabytes (e.g. a huge Presence array) per socket.
    if first.len() > SIGNAL_MESSAGE_MAX { writer.abort(); state.log_event("connection_rejected", addr, "signal_too_large"); return; }
    let mut bytes = TokenBucket::new(state.config.byte_burst, state.config.bytes_per_sec);
    if !bytes.allow(first.len()) { writer.abort(); state.log_event("connection_rejected", addr, "byte_rate"); return; }

    // Held for the life of a paired session, on the viewer's side only.
    let mut _session = None;
    // Likewise. Dropping it revokes the session's TURN credentials.
    let mut _turn_lease = None;
    // Likewise, on a private relay.
    let mut _org_session = None;
    let bridge = session::classify(&first, my_tx.clone(), close_tx.clone(), &state.registry, addr, state.private.as_deref());
    // On a private relay, ends this connection when its device is revoked.
    let cut = cut_off(match &bridge {
        Ok(Bridge::ViewerPaired { member: Some((claim, _)), .. }) | Ok(Bridge::HostRegistered { claim: Some(claim), .. }) => state.member(*claim),
        _ => None,
    });
    tokio::pin!(cut);
    let (peer_tx, peer_close_tx, registered_peer, meter) = match bridge {
        Ok(Bridge::ViewerPaired { host_tx, host_close_tx, requester_id, ice_tx, member }) => {
            _org_session = member.map(|(_, session)| session);
            let turn = state.turn.as_ref().filter(|_| match (&state.private, &_org_session) {
                (Some(private), Some(session)) => private.offers_turn(session.org()),
                _ => true,
            });
            // Minted here because this side's address is the one to limit.
            // The host's task waits on `ice_tx`, keeping its data back and
            // closing this socket if the host leaves meanwhile.
            if let Some(turn) = turn {
                let mut closed = close_rx.clone();
                tokio::select! {
                    lease = turn.mint(addr) => _turn_lease = lease,
                    _ = shutdown.changed() => {
                        let _ = host_close_tx.send(Some(going_away()));
                        close_self(&close_tx, writer, going_away()).await;
                        state.log_event("connection_close", addr, "shutdown");
                        return;
                    }
                    () = &mut cut => {
                        close_revoked(&close_tx, writer, Some(&host_close_tx)).await;
                        state.log_event("connection_close", addr, "revoked");
                        return;
                    }
                    _ = closed.changed() => {
                        // Let the writer flush what the host's task sent.
                        let _ = tokio::time::timeout(CLOSE_FLUSH, writer).await;
                        state.log_event("pairing_failure", addr, protocol::control::ERROR_PEER_UNAVAILABLE);
                        return;
                    }
                }
            }
            let ice_servers = _turn_lease.as_ref().map(|lease| vec![lease.server().clone()]).unwrap_or_default();
            // Queued before this task forwards anything to the host, so the
            // host always reads `paired` first. The viewer's own `paired` is
            // sent by the host's task, the only one that forwards to it.
            let _ = host_tx.send(session::paired_frame("host", &requester_id, &ice_servers, state.viewer_verified())).await;
            let _ = ice_tx.send(ice_servers);
            state.log_event("pairing_success", addr, "viewer");
            _session = Some(state.metrics.session_started());
            let meter = _org_session.as_mut().map(|session| { session.start(); session.meter() });
            (host_tx, host_close_tx, None, meter)
        }
        Ok(Bridge::Presence { online, round_trips_ms }) => {
            // Answer the query, then close: a presence socket never pairs.
            let _ = my_tx.send(session::presence_frame(online, round_trips_ms)).await;
            let _ = close_tx.send(Some(CloseFrame { code: 1000, reason: "presence".into() }));
            state.log_event("connection_close", addr, "presence");
            let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
            return;
        }
        Ok(Bridge::HostRegistered { peer_id, notify_rx, claim }) => {
            // A host whose pass runs out reconnects with its next one.
            let wait = claim.and_then(|claim| state.member(claim)).map_or(state.config.pair_timeout, |member| member.remaining().min(state.config.pair_timeout));
            let pairing = tokio::time::timeout(wait, notify_rx);
            tokio::pin!(pairing);
            // Watch the parked socket so a host that goes away is dropped at
            // once: viewers don't pair with a dead socket, and the host's
            // next registration doesn't count as a takeover.
            let mut early = Vec::new();
            let mut watching = true;
            let mut probe = state.private.is_some().then(|| Probe::start(&ping));
            let mut on_pong = || {
                if let Some(round_trip) = probe.as_mut().and_then(|probe| probe.answered(&ping)) { state.registry.set_round_trip(&peer_id, &my_tx, round_trip); }
            };
            let peer = loop {
                tokio::select! {
                    biased;
                    result = &mut pairing => break result.ok().and_then(Result::ok),
                    _ = shutdown.changed() => { state.registry.unregister(&peer_id, &my_tx); close_self(&close_tx, writer, going_away()).await; state.log_event("connection_close", addr, "shutdown"); return; }
                    () = &mut cut => {
                        state.registry.unregister(&peer_id, &my_tx);
                        let _ = my_tx.send(session::error_frame(protocol::control::ERROR_PASS_INVALID)).await;
                        close_revoked(&close_tx, writer, None).await;
                        state.log_event("connection_close", addr, "revoked");
                        return;
                    }
                    left = watch_parked_host(&mut stream, &mut early, &mut on_pong), if watching => {
                        if left { state.registry.unregister(&peer_id, &my_tx); writer.abort(); state.log_event("connection_close", addr, "host_left"); return; }
                        // Too much early data: leave the rest in the socket.
                        watching = false;
                    }
                }
            };
            let Some(PairedViewer { tx: peer, close_tx: peer_close_tx, peer_id: requester_id, mut ice_rx, meter }) = peer else {
                state.registry.unregister(&peer_id, &my_tx);
                close_self(&close_tx, writer, CloseFrame { code: 1000, reason: "pair timeout".into() }).await;
                state.log_event("pairing_failure", addr, "pair_timeout");
                return;
            };
            // The viewer's task may be minting TURN credentials. Keep watching
            // this socket meanwhile. An error means that task gave up, which
            // the forwarding below notices.
            let ice_servers = loop {
                tokio::select! {
                    biased;
                    result = &mut ice_rx => break result.unwrap_or_default(),
                    _ = shutdown.changed() => {
                        state.registry.unregister(&peer_id, &my_tx);
                        let _ = peer_close_tx.send(Some(going_away()));
                        close_self(&close_tx, writer, going_away()).await;
                        state.log_event("connection_close", addr, "shutdown");
                        return;
                    }
                    () = &mut cut => {
                        state.registry.unregister(&peer_id, &my_tx);
                        // As if this host had been offline.
                        let reason = protocol::control::ERROR_PEER_UNAVAILABLE;
                        let _ = peer.send(session::error_frame(reason)).await;
                        let _ = peer_close_tx.send(Some(CloseFrame { code: 1008, reason: reason.into() }));
                        close_revoked(&close_tx, writer, None).await;
                        state.log_event("connection_close", addr, "revoked");
                        return;
                    }
                    left = watch_parked_host(&mut stream, &mut early, &mut on_pong), if watching => {
                        if left {
                            state.registry.unregister(&peer_id, &my_tx);
                            // The viewer hears what it would have if it had
                            // connected a moment later.
                            let reason = protocol::control::ERROR_PEER_UNAVAILABLE;
                            let _ = peer.send(session::error_frame(reason)).await;
                            let _ = peer_close_tx.send(Some(CloseFrame { code: 1008, reason: reason.into() }));
                            writer.abort();
                            state.log_event("connection_close", addr, "host_left");
                            return;
                        }
                        watching = false;
                    }
                }
            };
            let _ = my_tx.send(session::paired_frame("host", &requester_id, &ice_servers, state.viewer_verified())).await;
            state.log_event("pairing_success", addr, "host");
            // The viewer must read `paired` before any host data. Sending it
            // from the viewer's task raced this one forwarding early data.
            let _ = peer.send(session::paired_frame("viewer", &peer_id, &ice_servers, None)).await;
            for frame in early {
                let len = frame.len();
                if !bytes.allow(len) || peer.send(frame).await.is_err() { break; }
                state.relayed(len, meter.as_ref());
            }
            (peer, peer_close_tx, Some(peer_id), meter)
        }
        Err(error) => {
            use protocol::control::*;
            let reason = match error {
                session::ClassifyError::ConnectRateLimited => ERROR_CONNECT_RATE,
                session::ClassifyError::InvalidRegistration => ERROR_INVALID_REGISTER,
                session::ClassifyError::IdTaken => ERROR_ID_TAKEN,
                session::ClassifyError::IdInUse => ERROR_ID_IN_USE,
                session::ClassifyError::RegistryFull => ERROR_REGISTRY_FULL,
                session::ClassifyError::NewIdRateLimited => ERROR_NEW_ID_RATE,
                session::ClassifyError::InvalidConnect => ERROR_INVALID_CONNECT,
                session::ClassifyError::PeerUnavailable => ERROR_PEER_UNAVAILABLE,
                session::ClassifyError::InvalidControl => ERROR_INVALID_CONTROL,
                session::ClassifyError::PassRequired => ERROR_PASS_REQUIRED,
                session::ClassifyError::PassInvalid => ERROR_PASS_INVALID,
                session::ClassifyError::OrgLimit => ERROR_ORG_LIMIT,
            };
            // Always say why: a bare close leaves the app guessing.
            let _ = my_tx.send(session::error_frame(reason)).await;
            let _ = close_tx.send(Some(CloseFrame { code: 1008, reason: reason.into() }));
            state.log_event("pairing_failure", addr, reason);
            // Give the writer a moment to flush the error and close frames.
            let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
            return;
        }
    };
    let mut control = TokenBucket::new(state.config.session_control_burst, state.config.session_control_per_sec);
    let ended = forward_rest(&mut stream, peer_tx, close_rx, &mut bytes, &mut control, &state, &mut shutdown, addr, cut, meter).await;
    // The peer may have seen the shutdown first and closed this side already.
    let stopping = ended == Ended::Shutdown || *shutdown.borrow();
    if let Some(peer_id) = registered_peer { state.registry.unregister(&peer_id, &my_tx); }
    if stopping {
        // Both ends are told the relay is going away, whichever handler
        // sees the shutdown first.
        let _ = peer_close_tx.send(Some(going_away()));
        close_self(&close_tx, writer, going_away()).await;
    } else if ended == Ended::Revoked {
        close_revoked(&close_tx, writer, Some(&peer_close_tx)).await;
        state.log_event("connection_close", addr, "revoked");
    } else {
        close_peer(&peer_close_tx);
        writer.abort();
    }
    log::info!("event=connection_close remote={addr} reason=eof_or_timeout active_connections={}", state.limits.active().saturating_sub(1));
}

/// Why forwarding stopped.
#[derive(PartialEq, Eq)]
enum Ended { Closed, Shutdown, Revoked }

/// Pipes this socket's frames to the peer until either side ends, the relay
/// shuts down, or `cut` resolves.
#[allow(clippy::too_many_arguments)]
async fn forward_rest(stream: &mut futures_util::stream::SplitStream<WebSocket>, peer_tx: Outbound, mut close_rx: watch::Receiver<Option<CloseFrame>>, bytes: &mut TokenBucket, control: &mut TokenBucket, state: &RelayState, shutdown: &mut watch::Receiver<bool>, addr: IpAddr, mut cut: std::pin::Pin<&mut impl Future<Output = ()>>, meter: Option<Meter>) -> Ended {
    loop {
        let next = tokio::select! {
            _ = close_rx.changed() => break,
            _ = shutdown.changed() => return Ended::Shutdown,
            () = &mut cut => return Ended::Revoked,
            result = tokio::time::timeout(state.config.idle_timeout, stream.next()) => match result { Ok(value) => value, Err(_) => { state.log_event("connection_close", addr, "idle_timeout"); break; } },
        };
        let Some(Ok(msg)) = next else { break; };
        if let Message::Binary(frame) = msg {
            if !bytes.allow(frame.len()) { state.log_event("connection_rejected", addr, "byte_rate"); break; }
            if frame.first() == Some(&(protocol::Tag::Control as u8)) && !control.allow(1) { state.log_event("connection_rejected", addr, "signaling_rate"); break; }
            let len = frame.len();
            let queued = tokio::select! {
                // The peer went away while its queue was full.
                _ = close_rx.changed() => break,
                _ = shutdown.changed() => return Ended::Shutdown,
                () = &mut cut => return Ended::Revoked,
                result = tokio::time::timeout(state.config.idle_timeout, peer_tx.send(Vec::from(frame))) => matches!(result, Ok(Ok(()))),
            };
            if !queued { break; }
            state.relayed(len, meter.as_ref());
        }
    }
    Ended::Closed
}

/// Data a parked host may send before it is paired (some start their
/// handshake right away), held for the viewer.
const MAX_EARLY_BYTES: usize = 256 * 1024;

/// Reads a parked host's socket, keeping data frames in `early`. Returns
/// `true` when the host went away, `false` once `early` is full.
async fn watch_parked_host(stream: &mut futures_util::stream::SplitStream<WebSocket>, early: &mut Vec<Vec<u8>>, on_pong: &mut impl FnMut()) -> bool {
    loop {
        match stream.next().await {
            Some(Ok(Message::Binary(frame))) => {
                let held: usize = early.iter().map(Vec::len).sum();
                if held + frame.len() > MAX_EARLY_BYTES { return false; }
                early.push(Vec::from(frame));
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => return true,
            Some(Ok(Message::Pong(payload))) if payload == PROBE => on_pong(),
            Some(Ok(_)) => {}
        }
    }
}

/// What this relay's own pings carry, to tell their answers apart.
const PROBE: &[u8] = b"rtt";
/// How many times to measure each registration. The shortest counts.
const PROBES: u32 = 3;

/// Measures the round trip to a waiting host, one ping at a time.
struct Probe { sent: Instant, left: u32, best: Duration }

impl Probe {
    fn start(ping: &Notify) -> Self {
        ping.notify_one();
        Self { sent: Instant::now(), left: PROBES, best: Duration::MAX }
    }

    /// The best round trip so far, after an answer that was still due.
    fn answered(&mut self, ping: &Notify) -> Option<Duration> {
        self.left = self.left.checked_sub(1)?;
        self.best = self.best.min(self.sent.elapsed());
        if self.left > 0 {
            self.sent = Instant::now();
            ping.notify_one();
        }
        Some(self.best)
    }
}

fn going_away() -> CloseFrame { CloseFrame { code: GOING_AWAY, reason: "relay shutting down".into() } }

/// Asks this socket's writer to send `frame` after anything already queued,
/// and waits briefly for it to do so.
async fn close_self(close_tx: &CloseOutbound, writer: tokio::task::JoinHandle<()>, frame: CloseFrame) {
    let _ = close_tx.send(Some(frame));
    if tokio::time::timeout(CLOSE_FLUSH, writer).await.is_err() { log::debug!("writer did not flush its close frame in time"); }
}

/// Closes the socket of a device that lost its access, then its peer's.
/// Unlike [`close_self`], a client that stops reading cannot hold it open.
async fn close_revoked(close_tx: &CloseOutbound, writer: tokio::task::JoinHandle<()>, peer: Option<&CloseOutbound>) {
    let stop = writer.abort_handle();
    // In this order, so that the peer's task finds the reason already set.
    let _ = close_tx.send(Some(CloseFrame { code: 1008, reason: protocol::control::ERROR_PASS_INVALID.into() }));
    if let Some(peer) = peer { close_peer(peer); }
    if tokio::time::timeout(CLOSE_FLUSH, writer).await.is_err() { log::debug!("writer did not flush its close frame in time"); }
    stop.abort();
}

fn close_peer(peer_close_tx: &CloseOutbound) {
    peer_close_tx.send_if_modified(|close| {
        // A device that was just revoked is told that instead.
        if close.as_ref().is_some_and(|close| close.reason.as_str() == protocol::control::ERROR_PASS_INVALID) { return false; }
        *close = Some(CloseFrame { code: 1000, reason: "peer disconnected".into() });
        true
    });
}

impl RelayState {
    /// `None` on a public relay.
    fn member(&self, claim: registry::Claim) -> Option<Member> { self.private.as_ref().map(|private| private.member(claim)) }

    /// What to tell a host about its viewer's ID. A private relay pairs no
    /// viewer without checking its pass; a public one has nothing to say.
    fn viewer_verified(&self) -> Option<bool> { self.private.is_some().then_some(true) }

    fn relayed(&self, bytes: usize, meter: Option<&Meter>) {
        self.metrics.relayed(bytes);
        if let Some(meter) = meter { meter.add(bytes); }
    }

    /// Logs a connection event. Refusals and drops are also counted for
    /// `/metrics`.
    fn log_event(&self, event: &str, addr: IpAddr, reason: &'static str) {
        log::info!("event={event} remote={addr} reason={reason}");
        match (event, reason) {
            ("connection_rejected", _) | ("connection_close", "handshake" | "idle_timeout" | "revoked") => self.metrics.rejected("connection", reason),
            ("pairing_failure", _) => self.metrics.rejected("pairing", reason),
            _ => {}
        }
    }
}

pub async fn spawn_test_server() -> String { spawn_test_server_with_handle().await.0 }

/// Starts a relay on an ephemeral loopback port, returning its address and a
/// [`RelayHandle`] for stats.
pub async fn spawn_test_server_with_handle() -> (String, RelayHandle) {
    let relay = spawn_test_server_with(Settings::default()).await;
    (relay.addr, relay.handle)
}

/// A relay started by [`spawn_test_server_with`].
pub struct TestRelay {
    pub addr: String,
    pub handle: RelayHandle,
    /// Send `true` to shut the relay down as SIGTERM would.
    pub shutdown: watch::Sender<bool>,
}

/// Starts a relay with `settings` on an ephemeral loopback port, served the
/// same way as the binary serves it.
pub async fn spawn_test_server_with(settings: Settings) -> TestRelay {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let (tx, rx) = watch::channel(false);
    let (router, handle) = build(&settings, rx.clone(), Some(tx.clone())).expect("relay state");
    tokio::spawn(serve(listener, router, settings.handshake_timeout(), rx));
    TestRelay { addr, handle, shutdown: tx }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    #[test]
    fn token_bucket_allows_burst_then_refills() {
        let mut bucket = TokenBucket::new(2, 20);
        assert!(bucket.allow(1)); assert!(bucket.allow(1)); assert!(!bucket.allow(1));
        std::thread::sleep(Duration::from_millis(75));
        assert!(bucket.allow(1));
    }

    #[test]
    fn connection_limits_enforce_global_and_per_ip_caps() {
        let limits = Arc::new(ConnectionLimits::new(2, 1, 20, Duration::from_secs(10), 100));
        let first = limits.try_acquire(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        assert!(limits.try_acquire(IpAddr::V4(Ipv4Addr::LOCALHOST)).is_none());
        let second = limits.try_acquire(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2))).unwrap();
        assert_eq!(limits.active(), 2);
        assert!(limits.try_acquire(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3))).is_none());
        drop(first); drop(second);
        assert_eq!(limits.active(), 0);
    }

    #[test]
    fn connection_attempt_limiter_survives_reconnect() {
        let limits = Arc::new(ConnectionLimits::new(2, 2, 1, Duration::from_secs(60), 100));
        let first = limits.try_acquire(IpAddr::V4(Ipv4Addr::LOCALHOST)).unwrap();
        drop(first);
        assert!(limits.try_acquire(IpAddr::V4(Ipv4Addr::LOCALHOST)).is_none());
    }

    #[test]
    fn connection_attempt_map_is_capped() {
        let limits = Arc::new(ConnectionLimits::new(10, 10, 5, Duration::from_secs(60), 1));
        let _first = limits.try_acquire(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1))).unwrap();
        assert!(limits.try_acquire(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 2))).is_none());
        assert!(limits.try_acquire(IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1))).is_some(), "known keys still work");
    }

    #[test]
    fn idle_timeout_and_session_control_defaults() {
        let config = RelayConfig::default();
        // Several missed ~15 s keepalives before a paired socket is dropped.
        assert_eq!(config.idle_timeout, Duration::from_secs(60));
        let mut control = TokenBucket::new(config.session_control_burst, config.session_control_per_sec);
        assert!((0..48).all(|_| control.allow(1)), "ICE setup bursts must fit");
    }

    #[test]
    fn configured_deadline_is_positive() { assert!(RelayConfig::default().pair_timeout > Duration::ZERO); }

    #[tokio::test]
    async fn health_turns_unavailable_on_shutdown() {
        use tower::ServiceExt;
        let (tx, rx) = watch::channel(false);
        let (router, _) = build(&Settings::default(), rx, None).unwrap();
        let get = || axum::http::Request::get("/health").body(axum::body::Body::empty()).unwrap();
        assert_eq!(router.clone().oneshot(get()).await.unwrap().status(), StatusCode::OK);
        tx.send(true).unwrap();
        assert_eq!(router.oneshot(get()).await.unwrap().status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}

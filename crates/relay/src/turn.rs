//! Optional TURN through Cloudflare Realtime. Each pairing gets its own
//! short-lived credentials, shared by both peers and revoked when the session
//! ends. TURN is a bonus: every failure here means the pairing goes ahead
//! without it.

use crate::metrics::Metrics;
use crate::ratemap::RateMap;
use crate::registry::rate_key;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use hyper::{Method, Request, StatusCode};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use protocol::control::IceServer;
use serde::Deserialize;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const API_BASE: &str = "https://rtc.live.cloudflare.com";
/// The longest a pairing waits for credentials.
const MINT_TIMEOUT: Duration = Duration::from_millis(1500);
/// After this many failures in a row, pairings skip TURN for `BACKOFF`, then
/// one of them tries again.
const BACKOFF_AFTER: u32 = 3;
const BACKOFF: Duration = Duration::from_secs(30);
/// Together these stay inside the default shutdown grace of 8 s.
const REVOKE_TIMEOUT: Duration = Duration::from_secs(2);
const REVOKE_RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];
/// Credentials one IPv4 address or IPv6 /64 may cause to be minted.
const IP_BURST: u32 = 20;
const IP_REFILL: Duration = Duration::from_secs(60);
const MAX_RESPONSE: usize = 16 * 1024;
const MAX_URLS: usize = 4;
const MAX_URL_LEN: usize = 256;
const MAX_CREDENTIAL_LEN: usize = 512;
/// At most one warning of each kind per interval.
const WARN_EVERY: Duration = Duration::from_secs(60);

#[derive(Clone)]
pub(crate) struct TurnConfig {
    key_id: String,
    token: String,
    pub(crate) ttl_secs: u64,
    pub(crate) max_sessions: usize,
    pub(crate) api_base: String,
}

impl TurnConfig {
    /// `key_id` must be [`url_safe`] and `token` visible ASCII.
    pub(crate) fn new(key_id: String, token: String, ttl_secs: u64, max_sessions: usize) -> Self {
        Self { key_id, token, ttl_secs, max_sessions, api_base: API_BASE.into() }
    }
}

// Written by hand to keep the token out of logs.
impl std::fmt::Debug for TurnConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TurnConfig").field("ttl_secs", &self.ttl_secs).field("max_sessions", &self.max_sessions).finish_non_exhaustive()
    }
}

/// Whether `value` can be one URL path segment without escaping.
pub(crate) fn url_safe(value: &str) -> bool {
    !value.is_empty() && value != "." && value != ".." && value.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
}

pub(crate) struct Turn {
    api: Arc<Api>,
    max_sessions: usize,
    slots: Arc<Semaphore>,
    per_ip: RateMap<IpAddr>,
    health: Mutex<Health>,
    metrics: Arc<Metrics>,
    failed_warning: WarnGate,
    limited_warning: WarnGate,
}

impl Turn {
    pub(crate) fn new(config: TurnConfig, max_rate_entries: usize, metrics: Arc<Metrics>) -> Self {
        let max_sessions = config.max_sessions.min(Semaphore::MAX_PERMITS);
        Self {
            api: Arc::new(Api::new(config)),
            max_sessions,
            slots: Arc::new(Semaphore::new(max_sessions)),
            per_ip: RateMap::new(IP_BURST, IP_REFILL, max_rate_entries),
            health: Mutex::new(Health::default()),
            metrics,
            failed_warning: WarnGate::default(),
            limited_warning: WarnGate::default(),
        }
    }

    /// Credentials for one session, or `None` within `MINT_TIMEOUT` if there
    /// are none to be had. Dropping the future is safe: credentials that never
    /// left the relay cannot be spent.
    pub(crate) async fn mint(&self, viewer: IpAddr) -> Option<Lease> {
        let Ok(slot) = Arc::clone(&self.slots).try_acquire_owned() else { return self.limited("RELAY_TURN_MAX_SESSIONS reached") };
        if !self.per_ip.allow(rate_key(viewer)) { return self.limited("too many requests from one address"); }
        if !self.health.lock().expect("turn health lock poisoned").may_try(Instant::now()) {
            self.metrics.turn_failed();
            return None;
        }
        let result = tokio::time::timeout(MINT_TIMEOUT, self.api.mint()).await.unwrap_or_else(|_| Err("timed out".into()));
        self.health.lock().expect("turn health lock poisoned").record(result.is_ok(), Instant::now());
        match result {
            Ok((server, username)) => {
                self.metrics.turn_minted();
                Some(Lease { server, revoke: Some((Arc::clone(&self.api), username, slot)) })
            }
            Err(error) => {
                self.metrics.turn_failed();
                self.failed_warning.warn(|| format!("event=turn_failed could not get TURN credentials: {error}"));
                None
            }
        }
    }

    fn limited(&self, why: &str) -> Option<Lease> {
        self.metrics.turn_limited();
        self.limited_warning.warn(|| format!("event=turn_limited pairing without TURN: {why}"));
        None
    }

    /// Sessions holding credentials, including those still being revoked.
    pub(crate) fn active(&self) -> usize { self.max_sessions - self.slots.available_permits() }

    pub(crate) fn sweep(&self, now: Instant) { self.per_ip.sweep(now); }
}

/// One session's credentials. Dropping it revokes them in the background. The
/// session keeps its slot until then, so the cap covers every credential that
/// may still work.
pub(crate) struct Lease {
    server: IceServer,
    revoke: Option<(Arc<Api>, String, OwnedSemaphorePermit)>,
}

impl Lease {
    pub(crate) fn server(&self) -> &IceServer { &self.server }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let Some((api, username, slot)) = self.revoke.take() else { return };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else { return };
        runtime.spawn(async move {
            api.revoke(&username).await;
            drop(slot);
        });
    }
}

/// Skips the API for a while after repeated failures, so an outage does not
/// cost every pairing the full timeout.
#[derive(Default)]
struct Health { failures: u32, retry_at: Option<Instant> }

impl Health {
    fn may_try(&mut self, now: Instant) -> bool {
        let Some(retry_at) = self.retry_at else { return true };
        if now < retry_at { return false; }
        // This caller is the probe; the rest keep skipping until it succeeds.
        self.retry_at = Some(now + BACKOFF);
        true
    }

    fn record(&mut self, ok: bool, now: Instant) {
        if ok { *self = Self::default(); return; }
        self.failures = self.failures.saturating_add(1);
        if self.failures >= BACKOFF_AFTER { self.retry_at = Some(now + BACKOFF); }
    }
}

#[derive(Default)]
struct WarnGate(Mutex<(Option<Instant>, u64)>);

impl WarnGate {
    fn warn(&self, message: impl FnOnce() -> String) {
        let now = Instant::now();
        let mut state = self.0.lock().expect("warning lock poisoned");
        if state.0.is_some_and(|last| now.duration_since(last) < WARN_EVERY) { state.1 += 1; return; }
        let suppressed = std::mem::take(&mut state.1);
        state.0 = Some(now);
        drop(state);
        log::warn!("{} suppressed={suppressed}", message());
    }
}

struct Api {
    client: Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    keys_url: String,
    authorization: HeaderValue,
    mint_body: Bytes,
    revoke_warning: WarnGate,
}

impl Api {
    // ring lacks post-quantum key exchange, which rustls now flags as
    // deprecated. It is still sound; aws-lc-rs would need a C toolchain.
    #[allow(deprecated)]
    fn new(config: TurnConfig) -> Self {
        let connector = hyper_rustls::HttpsConnectorBuilder::new()
            .with_provider_and_webpki_roots(rustls::crypto::ring::default_provider())
            .expect("ring supports the default TLS versions");
        // Plain HTTP only for a test's mock server.
        let connector = if config.api_base.starts_with("http://") { connector.https_or_http() } else { connector.https_only() };
        let mut authorization = HeaderValue::try_from(format!("Bearer {}", config.token)).expect("token was validated as visible ASCII");
        authorization.set_sensitive(true);
        Self {
            client: Client::builder(TokioExecutor::new()).pool_timer(TokioTimer::new()).pool_idle_timeout(Duration::from_secs(30)).build(connector.enable_http1().build()),
            keys_url: format!("{}/v1/turn/keys/{}/credentials", config.api_base, config.key_id),
            authorization,
            mint_body: serde_json::json!({ "ttl": config.ttl_secs }).to_string().into(),
            revoke_warning: WarnGate::default(),
        }
    }

    async fn post(&self, path: &str, body: Bytes) -> Result<hyper::Response<hyper::body::Incoming>, String> {
        let request = Request::builder().method(Method::POST).uri(format!("{}/{path}", self.keys_url))
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(USER_AGENT, concat!("relay/", env!("CARGO_PKG_VERSION")))
            .body(Full::new(body)).map_err(|_| "could not build the request".to_owned())?;
        // The error names the failing step, never the URL or headers.
        self.client.request(request).await.map_err(|error| match std::error::Error::source(&error) {
            Some(source) => format!("{error}: {source}"),
            None => error.to_string(),
        })
    }

    async fn mint(&self) -> Result<(IceServer, String), String> {
        let response = self.post("generate-ice-servers", self.mint_body.clone()).await?;
        if !response.status().is_success() { return Err(format!("HTTP {}", response.status().as_u16())); }
        let body = Limited::new(response.into_body(), MAX_RESPONSE).collect().await.map_err(|_| "response too large or cut short".to_owned())?;
        parse_servers(&body.to_bytes()).ok_or_else(|| "response had no usable UDP TURN server".to_owned())
    }

    async fn revoke(&self, username: &str) {
        let path = format!("{username}/revoke");
        let mut delays = REVOKE_RETRY_DELAYS.into_iter();
        loop {
            let result = tokio::time::timeout(REVOKE_TIMEOUT, self.post(&path, Bytes::new())).await.unwrap_or_else(|_| Err("timed out".into()));
            let (error, retry) = match result {
                Ok(response) if response.status().is_success() => return,
                Ok(response) => {
                    let status = response.status();
                    (format!("HTTP {}", status.as_u16()), status.is_server_error() || status == StatusCode::TOO_MANY_REQUESTS)
                }
                Err(error) => (error, true),
            };
            match delays.next() {
                Some(delay) if retry => tokio::time::sleep(delay).await,
                _ => {
                    self.revoke_warning.warn(|| format!("event=turn_revoke_failed TURN credentials stay valid until they expire: {error}"));
                    return;
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct ApiResponse { #[serde(rename = "iceServers")] ice_servers: Vec<ApiServer> }

#[derive(Deserialize)]
struct ApiServer { urls: Vec<String>, username: Option<String>, credential: Option<String> }

/// The first server in the response with UDP TURN URLs, and its username.
/// Credentials whose username could not be put in the revoke URL are refused,
/// since nothing could take them back.
fn parse_servers(body: &[u8]) -> Option<(IceServer, String)> {
    let response: ApiResponse = serde_json::from_slice(body).ok()?;
    response.ice_servers.into_iter().find_map(|server| {
        let (username, credential) = (server.username?, server.credential?);
        if username.len() > MAX_CREDENTIAL_LEN || !url_safe(&username) { return None; }
        if credential.is_empty() || credential.len() > MAX_CREDENTIAL_LEN || credential.contains(|c: char| c.is_control()) { return None; }
        let urls: Vec<String> = server.urls.into_iter().filter(|url| is_udp_turn(url)).take(MAX_URLS).collect();
        if urls.is_empty() { return None; }
        Some((IceServer { urls, username: Some(username.clone()), credential: Some(credential) }, username))
    })
}

/// Clients speak only UDP to TURN servers. Port 53 is skipped because many
/// networks intercept it.
fn is_udp_turn(url: &str) -> bool {
    if url.len() > MAX_URL_LEN || !url.bytes().all(|byte| byte.is_ascii_graphic()) { return false; }
    let Some(address) = url.strip_prefix("turn:").and_then(|rest| rest.strip_suffix("?transport=udp")) else { return false };
    address.rsplit_once(':').is_some_and(|(host, port)| !host.is_empty() && port.parse::<u16>().is_ok_and(|port| port != 0 && port != 53))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_udp_turn_urls_are_kept() {
        assert!(is_udp_turn("turn:turn.cloudflare.com:3478?transport=udp"));
        for url in [
            "stun:stun.cloudflare.com:3478", "turn:turn.cloudflare.com:3478?transport=tcp", "turns:turn.cloudflare.com:5349?transport=tcp",
            "turn:turn.cloudflare.com:53?transport=udp", "turn:turn.cloudflare.com:3478", "turn::3478?transport=udp", "turn:bad host:3478?transport=udp",
        ] { assert!(!is_udp_turn(url), "{url}"); }
        assert!(!is_udp_turn(&format!("turn:{}:3478?transport=udp", "a".repeat(MAX_URL_LEN))));
    }

    #[test]
    fn responses_are_bounded_and_must_be_revocable() {
        let urls: Vec<String> = (1..=20).map(|port| format!("turn:t.example:{port}?transport=udp")).collect();
        let body = |username: &str, credential: &str| serde_json::json!({ "iceServers": [{ "urls": ["stun:s.example:3478"] }, { "urls": urls, "username": username, "credential": credential }] }).to_string();
        let (server, username) = parse_servers(body("abc123", "pass").as_bytes()).unwrap();
        assert_eq!((server.urls.len(), username.as_str(), server.credential.as_deref()), (MAX_URLS, "abc123", Some("pass")));
        let long = "a".repeat(MAX_CREDENTIAL_LEN + 1);
        for (username, credential) in [("../x", "pass"), ("a/b", "pass"), ("..", "pass"), ("", "pass"), (&long, "pass"), ("abc", ""), ("abc", &long)] {
            assert!(parse_servers(body(username, credential).as_bytes()).is_none(), "{username} {credential}");
        }
        assert!(parse_servers(b"{}").is_none());
    }

    #[test]
    fn repeated_failures_back_off_then_let_one_caller_probe() {
        let mut health = Health::default();
        let start = Instant::now();
        for _ in 0..BACKOFF_AFTER { assert!(health.may_try(start)); health.record(false, start); }
        assert!(!health.may_try(start));
        let later = start + BACKOFF;
        assert!(health.may_try(later));
        assert!(!health.may_try(later), "only one probe at a time");
        health.record(true, later);
        assert!(health.may_try(later) && health.may_try(later));
    }
}

//! Keeps a private relay in step with its management console: reports usage
//! and learns who is revoked and what each company may do. The relay keeps
//! serving on the last known state while the console is unreachable.

use crate::https::{self, HttpsClient};
use crate::metrics::Metrics;
use crate::private::{LastAnswer, Policy, Private, PrivateConfig};
use crate::registry::Registry;
use crate::ConnectionLimits;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{HeaderValue, AUTHORIZATION, CONTENT_TYPE, USER_AGENT};
use hyper::{Method, Request, StatusCode, Uri};
use protocol::pass::Uuid;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{watch, Mutex};

/// One whole attempt, from connecting to the end of the response.
const SYNC_TIMEOUT: Duration = Duration::from_secs(10);
/// The first retry after a failure. Doubles up to the normal interval.
const FIRST_RETRY: Duration = Duration::from_secs(5);
/// Room for about 50,000 revoked devices and as many companies.
const MAX_RESPONSE: usize = 8 * 1024 * 1024;
/// A long outage is worth a reminder, not a line per attempt.
const WARN_EVERY: Duration = Duration::from_secs(600);

/// The sync URL under a console's address. `None` unless that is a plain
/// https URL, or an http one on this machine.
pub(crate) fn sync_endpoint(console: &str) -> Option<Uri> {
    // `Uri` drops a fragment without complaint.
    if console.contains('#') { return None; }
    let uri: Uri = console.parse().ok()?;
    let host = uri.host().filter(|host| !host.is_empty())?;
    let local = ["localhost", "127.0.0.1", "[::1]"].contains(&host);
    if !(uri.scheme_str() == Some("https") || (local && uri.scheme_str() == Some("http"))) { return None; }
    if uri.query().is_some() || uri.authority()?.as_str().contains('@') { return None; }
    format!("{}/api/relay/sync", console.trim_end_matches('/')).parse().ok()
}

pub(crate) struct Console {
    private: Arc<Private>,
    /// Keeps the last answer in the state file.
    registry: Registry,
    relay_id: Uuid,
    limits: Arc<ConnectionLimits>,
    metrics: Arc<Metrics>,
    client: HttpsClient,
    endpoint: Uri,
    authorization: HeaderValue,
    interval: Duration,
    /// The request body the console has not acknowledged yet. It is resent as
    /// it is until then, so that the console can recognise it. Also makes sure
    /// that only one sync runs at a time.
    unsent: Mutex<Option<Bytes>>,
}

/// What a successful sync delivered.
#[derive(PartialEq, Eq)]
enum Delivered { Fresh, /** An old batch: newer usage is still waiting. */ Retried }

impl Console {
    pub(crate) fn new(config: &PrivateConfig, private: Arc<Private>, registry: Registry, limits: Arc<ConnectionLimits>, metrics: Arc<Metrics>) -> Self {
        let mut authorization = HeaderValue::try_from(format!("Bearer {}", config.token)).expect("token was validated as visible ASCII");
        authorization.set_sensitive(true);
        Self {
            private, registry, limits, metrics, authorization,
            relay_id: config.relay_id,
            // Only addresses on this machine may be plain HTTP; see `sync_endpoint`.
            client: https::client(config.endpoint.scheme_str() == Some("http")),
            endpoint: config.endpoint.clone(),
            interval: config.interval,
            unsent: Mutex::new(None),
        }
    }

    /// Syncs now and then every interval until shutdown.
    pub(crate) async fn run(&self, mut shutdown: watch::Receiver<bool>) {
        let mut outage = Outage::default();
        let mut wait = Duration::ZERO;
        loop {
            // Cutting a request short is fine: its batch stays in `unsent`.
            let result = tokio::select! {
                result = async { tokio::time::sleep(wait).await; self.sync().await } => result,
                () = crate::serve::stopped(&mut shutdown) => return,
            };
            wait = match result {
                Ok(delivered) => {
                    outage.over();
                    if delivered == Delivered::Retried { Duration::ZERO } else { self.interval }
                }
                Err(error) => {
                    outage.failed(&error, Instant::now());
                    outage.retry_after(self.interval)
                }
            };
        }
    }

    /// Delivers everything still unreported, trying each batch once.
    pub(crate) async fn flush(&self) -> Result<(), String> {
        while self.sync().await? == Delivered::Retried {}
        Ok(())
    }

    async fn sync(&self) -> Result<Delivered, String> {
        let mut unsent = self.unsent.lock().await;
        let retried = unsent.is_some();
        let body = match &*unsent {
            Some(body) => body.clone(),
            None => unsent.insert(self.batch()?).clone(),
        };
        let result = tokio::time::timeout(SYNC_TIMEOUT, self.post(body)).await.unwrap_or_else(|_| Err("timed out".into()));
        match result {
            Ok(policy) => {
                *unsent = None;
                self.metrics.console_synced();
                drop(unsent);
                self.private.apply(policy.clone());
                self.keep(policy).await;
                Ok(if retried { Delivered::Retried } else { Delivered::Fresh })
            }
            Err(error) => { self.metrics.console_failed(); Err(error) }
        }
    }

    /// Saves a changed answer at once, so that not even a crash lets a removed
    /// device back in while the console is down.
    async fn keep(&self, policy: Policy) {
        if !self.registry.keep_answer(LastAnswer::new(self.relay_id, &self.endpoint, policy)) { return; }
        let registry = self.registry.clone();
        let saved = tokio::task::spawn_blocking(move || registry.persist_if_dirty()).await;
        // The regular save tries again.
        if let Ok(Err(error)) = saved { log::warn!("could not save relay state: {error}"); }
    }

    /// A new batch with all usage since the last one.
    fn batch(&self) -> Result<Bytes, String> {
        // First, as it can fail and collecting resets the counters.
        let mut random = [0; 16];
        rustls::crypto::ring::default_provider().secure_random.fill(&mut random).map_err(|_| "no randomness for a batch id".to_owned())?;
        Ok(serde_json::json!({
            "batch": Uuid::from_random(random),
            "version": env!("CARGO_PKG_VERSION"),
            "connections": self.limits.active(),
            "sessions": self.private.sessions(),
            "usage": self.private.collect(),
        }).to_string().into())
    }

    async fn post(&self, body: Bytes) -> Result<Policy, String> {
        let request = Request::builder().method(Method::POST).uri(self.endpoint.clone())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .header(USER_AGENT, concat!("relay/", env!("CARGO_PKG_VERSION")))
            .body(Full::new(body)).map_err(|_| "could not build the request".to_owned())?;
        let response = self.client.request(request).await.map_err(https::describe)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::UNAUTHORIZED => return Err("HTTP 401, check RELAY_CONSOLE_TOKEN".into()),
            other => return Err(format!("HTTP {}", other.as_u16())),
        }
        let body = Limited::new(response.into_body(), MAX_RESPONSE).collect().await.map_err(|_| "response too large or cut short".to_owned())?;
        // The parser's message could quote the response.
        serde_json::from_slice(&body.to_bytes()).map_err(|_| "the response was not a relay state".to_owned())
    }
}

/// A run of failed syncs.
#[derive(Default)]
struct Outage { failures: u32, warned: Option<Instant> }

impl Outage {
    /// Returns whether it warned.
    fn failed(&mut self, error: &str, now: Instant) -> bool {
        self.failures = self.failures.saturating_add(1);
        let quiet = self.warned.is_some_and(|last| now.duration_since(last) < WARN_EVERY);
        if !quiet {
            self.warned = Some(now);
            log::warn!("event=console_sync_failed failures={} keeping the last known state: {error}", self.failures);
        }
        !quiet
    }

    fn retry_after(&self, interval: Duration) -> Duration {
        FIRST_RETRY.min(interval).saturating_mul(1 << self.failures.saturating_sub(1).min(16)).min(interval)
    }

    fn over(&mut self) {
        if self.failures > 0 { log::info!("event=console_sync_restored failures={}", self.failures); }
        *self = Self::default();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_console_address_must_be_https_or_local() {
        for (console, endpoint) in [
            ("https://c.example.com", "https://c.example.com/api/relay/sync"), ("https://c.example.com:8443/base/", "https://c.example.com:8443/base/api/relay/sync"),
            ("http://localhost:3000", "http://localhost:3000/api/relay/sync"), ("http://127.0.0.1:3000/", "http://127.0.0.1:3000/api/relay/sync"), ("http://[::1]:3000", "http://[::1]:3000/api/relay/sync"),
        ] { assert_eq!(sync_endpoint(console).unwrap(), endpoint, "{console}"); }
        for bad in [
            "", "c.example.com", "/api", "ftp://c.example.com", "http://c.example.com", "http://localhost.example.com", "http://127.0.0.1.example.com",
            "https://user:pass@c.example.com", "http://localhost@c.example.com", "https://c.example.com?x=1", "https://c.example.com/#x", "https://",
        ] { assert!(sync_endpoint(bad).is_none(), "{bad}"); }
    }

    #[test]
    fn an_outage_backs_off_and_warns_rarely() {
        let mut outage = Outage::default();
        let (start, minute) = (Instant::now(), Duration::from_secs(60));
        assert!(outage.failed("x", start));
        let mut waits = vec![outage.retry_after(minute).as_secs()];
        for _ in 0..5 { assert!(!outage.failed("x", start + minute)); waits.push(outage.retry_after(minute).as_secs()); }
        assert_eq!(waits, [5, 10, 20, 40, 60, 60]);
        assert!(outage.failed("x", start + WARN_EVERY));
        outage.failures = u32::MAX;
        assert_eq!(outage.retry_after(minute), minute);
        outage.over();
        assert!(outage.failed("x", start + WARN_EVERY), "a new outage is news");
    }
}

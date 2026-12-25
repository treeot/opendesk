//! What the relay's outgoing API calls (TURN, console) have in common.

use http_body_util::Full;
use hyper::body::Bytes;
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{connect::HttpConnector, Client};
use hyper_util::rt::{TokioExecutor, TokioTimer};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// At most one warning of each kind per interval.
const WARN_EVERY: Duration = Duration::from_secs(60);

/// The crypto provider for TLS and random numbers.
/// ring lacks post-quantum key exchange, which rustls now flags as
/// deprecated. It is still sound; aws-lc-rs would need a C toolchain.
#[allow(deprecated)]
pub(crate) fn provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

pub(crate) type HttpsClient = Client<HttpsConnector<HttpConnector>, Full<Bytes>>;

/// An HTTP/1.1 client that follows no redirects. It speaks TLS only, unless
/// `allow_plain` is set for a server on this machine.
pub(crate) fn client(allow_plain: bool) -> HttpsClient {
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_webpki_roots(provider())
        .expect("ring supports the default TLS versions");
    let connector = if allow_plain { connector.https_or_http() } else { connector.https_only() };
    Client::builder(TokioExecutor::new()).pool_timer(TokioTimer::new()).pool_idle_timeout(Duration::from_secs(30)).build(connector.enable_http1().build())
}

/// Names the failing step, never the URL or headers.
pub(crate) fn describe(error: hyper_util::client::legacy::Error) -> String {
    match std::error::Error::source(&error) {
        Some(source) => format!("{error}: {source}"),
        None => error.to_string(),
    }
}

#[derive(Default)]
pub(crate) struct WarnGate(Mutex<(Option<Instant>, u64)>);

impl WarnGate {
    pub(crate) fn warn(&self, message: impl FnOnce() -> String) {
        let now = Instant::now();
        let mut state = self.0.lock().expect("warning lock poisoned");
        if state.0.is_some_and(|last| now.duration_since(last) < WARN_EVERY) { state.1 += 1; return; }
        let suppressed = std::mem::take(&mut state.1);
        state.0 = Some(now);
        drop(state);
        log::warn!("{} suppressed={suppressed}", message());
    }
}

//! Small helpers for the relay's existing register/connect control frames.

// These return tungstenite's own error type unchanged so callers can classify
// it (see reconnect.rs); boxing it would only add an allocation per failure.
#![allow(clippy::result_large_err)]

use futures_util::{stream::FuturesUnordered, SinkExt, StreamExt};
use protocol::{control::*, frame, Tag};
use std::collections::BTreeSet;
use std::future::Future;
use tokio::net::TcpStream;
use tokio::time::{timeout, Duration, Instant};
use tokio_tungstenite::{connect_async_with_config, tungstenite::Message, MaybeTlsStream, WebSocketStream};

/// The WebSocket type returned by [`connect`].
pub type RelayWebSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// The longest a relay gets to finish its handshake.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a relay listed earlier may still finish its handshake once one
/// listed later has. Keeps a dead first relay from costing the full timeout.
const PREFERENCE_GRACE: Duration = Duration::from_secs(1);
/// The longest a relay gets to answer a `connect`. It answers at once, so
/// silence means a half-open socket (a VPN re-keying, for example), which
/// would otherwise block a reconnect past its give-up window.
const PAIRING_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// A relay to use, with the pass its company's console issued for exactly
/// this address, if any. Keeping the two together means a pass can't reach
/// another relay.
#[derive(Clone, PartialEq, Eq)]
pub struct Relay {
    pub url: String,
    pub pass: Option<String>,
}

impl Relay {
    /// A relay that needs no pass.
    pub fn public(url: impl Into<String>) -> Self {
        Self { url: url.into(), pass: None }
    }

    pub fn public_list(urls: &[String]) -> Vec<Self> {
        urls.iter().map(Self::public).collect()
    }
}

/// Never shows the pass, which works as a credential.
impl std::fmt::Debug for Relay {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Relay").field("url", &self.url).field("pass", &self.pass.as_ref().map(|_| "...")).finish()
    }
}

fn usable(relays: &[Relay]) -> impl Iterator<Item = &Relay> {
    relays.iter().filter(|relay| !relay.url.trim().is_empty())
}

pub(crate) async fn connect_in_time(url: &str) -> Result<RelayWebSocket, String> {
    match timeout(CONNECT_TIMEOUT, connect(url)).await {
        Ok(result) => result.map_err(|error| error.to_string()),
        Err(_) => Err(format!("relay connection timed out: {url}")),
    }
}

/// Connects to the first relay in list order that works. All are tried at
/// once, so relays that are down cost at most [`PREFERENCE_GRACE`]. A host
/// registers on this one; a stable choice lets browser viewers and invite
/// links, which know a single relay, find it.
async fn connect_preferred(relays: &[Relay]) -> Result<(Relay, RelayWebSocket), String> {
    let attempts = usable(relays).map(|relay| async move { connect_in_time(&relay.url).await.map(|ws| (relay.clone(), ws)) });
    first_in_order(attempts).await.unwrap_or_else(|| Err("no relay URLs configured".into()))
}

/// Runs `attempts` at once and returns the earliest listed success, waiting
/// [`PREFERENCE_GRACE`] for earlier ones after the first success. The last
/// error if all fail, `None` if there were none.
async fn first_in_order<T, Fut>(attempts: impl Iterator<Item = Fut>) -> Option<Result<T, String>>
where
    Fut: Future<Output = Result<T, String>>,
{
    let mut running: FuturesUnordered<_> = attempts.enumerate().map(|(index, attempt)| async move { (index, attempt.await) }).collect();
    let mut pending: BTreeSet<usize> = (0..running.len()).collect();
    let mut best: Option<(usize, T)> = None;
    let mut last_error = None;
    let grace = tokio::time::sleep(Duration::ZERO);
    tokio::pin!(grace);
    loop {
        if best.as_ref().is_some_and(|(index, _)| pending.first().is_none_or(|earliest| earliest > index)) { break; }
        tokio::select! {
            finished = running.next() => {
                let Some((index, result)) = finished else { break };
                pending.remove(&index);
                match result {
                    Ok(value) => {
                        if best.is_none() { grace.as_mut().reset(Instant::now() + PREFERENCE_GRACE); }
                        if best.as_ref().is_none_or(|(known, _)| index < *known) { best = Some((index, value)); }
                    }
                    Err(error) => last_error = Some(error),
                }
            }
            () = &mut grace, if best.is_some() => break,
        }
    }
    best.map(|(_, value)| Ok(value)).or(last_error.map(Err))
}

/// A viewer's socket, paired with the host it asked for.
pub struct HostConnection {
    pub ws: RelayWebSocket,
    pub session: String,
    pub ice_servers: Vec<IceServer>,
}

/// Why one relay did not pair the viewer, most useful to the user first.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ConnectFailure {
    /// The relay is limiting this network (or company), so it never said
    /// whether the host is there.
    Limited,
    Unavailable,
    Refused,
    /// Unreachable, or an answer that made no sense.
    Failed,
}

/// Why, and the message for the user.
pub(crate) type Refusal = (ConnectFailure, String);

/// A relay's refusal to pair a viewer, by its error code.
pub(crate) fn refused(code: &str) -> Refusal {
    let failure = match code {
        ERROR_CONNECT_RATE | ERROR_RELAY_BUSY | ERROR_ORG_LIMIT => ConnectFailure::Limited,
        ERROR_PEER_UNAVAILABLE => ConnectFailure::Unavailable,
        ERROR_INVALID_CONNECT | ERROR_INVALID_CONTROL | ERROR_PASS_REQUIRED | ERROR_PASS_INVALID => ConnectFailure::Refused,
        _ => ConnectFailure::Failed,
    };
    (failure, crate::reconnect::connect_refusal_message(code).unwrap_or("invalid pairing message").to_owned())
}

/// Finds `target` on `relays`. A company's host waits on all of them, so the
/// one with the shortest way between the two is used. Any other host
/// registers on only one, and which one depends on what it can reach, so
/// all are asked at once and the one that pairs is kept.
pub async fn connect_to_host(relays: &[Relay], target: &str, viewer_id: &str) -> Result<HostConnection, String> {
    let listed: Vec<&Relay> = usable(relays).collect();
    if listed.len() > 1 && listed.iter().any(|relay| relay.pass.is_some()) {
        return crate::best_relay::connect(&listed, target, viewer_id).await;
    }
    let mut attempts: FuturesUnordered<_> = usable(relays).map(|relay| connect_through(relay, target, viewer_id)).collect();
    let mut worst: Option<Refusal> = None;
    while let Some(result) = attempts.next().await {
        match result {
            Ok(connection) => return Ok(connection),
            Err(failure) => if worst.as_ref().is_none_or(|known| failure.0 < known.0) { worst = Some(failure); },
        }
    }
    Err(worst.map_or_else(|| "no relay URLs configured".into(), |(_, message)| message))
}

/// [`connect_to_host`] for a device from an invite link, which may name the
/// relay to find it on. `relays` go first; the link's relay is only asked,
/// without a pass, when they don't know the device or can't be reached.
pub async fn connect_from_link(relays: &[Relay], link_relay: Option<&str>, target: &str, viewer_id: &str) -> Result<HostConnection, String> {
    use crate::reconnect::{classify_viewer_error, DisconnectReason, COMPANY_ONLY_MESSAGE, PASS_REQUIRED_MESSAGE, PEER_UNAVAILABLE_MESSAGE};
    let error = match connect_to_host(relays, target, viewer_id).await {
        Ok(connection) => return Ok(connection),
        Err(error) => error,
    };
    let other = link_relay.filter(|url| !relays.iter().any(|relay| relay.url.trim_end_matches('/').eq_ignore_ascii_case(url.trim_end_matches('/'))));
    let Some(url) = other.filter(|_| matches!(classify_viewer_error(&error), DisconnectReason::PeerUnavailable | DisconnectReason::Transient)) else { return Err(error) };
    connect_to_host(&[Relay::public(url)], target, viewer_id).await.map_err(|from_link| match from_link.as_str() {
        PASS_REQUIRED_MESSAGE => COMPANY_ONLY_MESSAGE.to_owned(),
        PEER_UNAVAILABLE_MESSAGE => from_link,
        _ => error,
    })
}

pub(crate) async fn connect_through(relay: &Relay, target: &str, viewer_id: &str) -> Result<HostConnection, Refusal> {
    let failed = |message: &str| (ConnectFailure::Failed, message.to_owned());
    let mut ws = connect_in_time(&relay.url).await.map_err(|error| failed(&error))?;
    connect_to_with_pass(&mut ws, target, viewer_id, relay.pass.as_deref()).await.map_err(|error| failed(&error.to_string()))?;
    let reply = timeout(PAIRING_REPLY_TIMEOUT, ws.next()).await.map_err(|_| failed("relay did not answer the connection request"))?;
    let Some(Ok(Message::Binary(message))) = reply else { return Err(failed("relay closed while connecting")) };
    let control = frame::unwrap(&message).filter(|(tag, _)| *tag == Tag::Control).and_then(|(_, body)| Control::from_bytes(body));
    match control {
        Some(Control::Paired { session, ice_servers, .. }) => Ok(HostConnection { ws, session, ice_servers }),
        Some(Control::Error { code }) => Err(refused(&code)),
        _ => Err(failed("invalid pairing message")),
    }
}

/// Open a WebSocket connection to a relay endpoint (`ws://` or `wss://`).
pub async fn connect(url: &str) -> Result<RelayWebSocket, tokio_tungstenite::tungstenite::Error> {
    install_crypto_provider();
    // Nagle would hold small input frames back waiting for ACKs.
    let ws = connect_async_with_config(url, None, true).await?.0;
    let tcp = match ws.get_ref() {
        MaybeTlsStream::Plain(tcp) => Some(tcp),
        MaybeTlsStream::Rustls(tls) => Some(tls.get_ref().0),
        _ => None,
    };
    if let Some(tcp) = tcp {
        if let Err(error) = limit_unsent(tcp) {
            log::debug!("relay socket: TCP_NOTSENT_LOWAT not set: {error}");
        }
    }
    Ok(ws)
}

/// Unsent bytes the kernel may hold for the relay socket. Past this the
/// socket stops accepting writes, so the reliable writer's priority queues
/// (and the video in-flight cap) decide what goes next, not a deep kernel
/// buffer. Bytes in flight on the wire are not limited.
const NOTSENT_LOWAT: i32 = 32 * 1024;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn limit_unsent(tcp: &TcpStream) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    #[cfg(target_os = "linux")]
    const TCP_NOTSENT_LOWAT: libc::c_int = libc::TCP_NOTSENT_LOWAT;
    // From <netinet/tcp.h>; libc does not export it for Apple targets.
    #[cfg(target_os = "macos")]
    const TCP_NOTSENT_LOWAT: libc::c_int = 0x201;
    let value: libc::c_int = NOTSENT_LOWAT;
    // SAFETY: a valid socket fd and a pointer to a c_int of the given size.
    let result = unsafe {
        libc::setsockopt(
            tcp.as_raw_fd(),
            libc::IPPROTO_TCP,
            TCP_NOTSENT_LOWAT,
            (&value as *const libc::c_int).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if result == 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub(crate) fn limit_unsent(_tcp: &TcpStream) -> std::io::Result<()> {
    let _ = NOTSENT_LOWAT;
    Ok(())
}

/// rustls needs a process-wide crypto provider before the first TLS handshake.
/// Errors only mean one is already installed, which is fine. Public for
/// the app's other TLS clients.
pub fn install_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    // ring lacks post-quantum key exchange, which rustls now flags as
    // deprecated. It is still sound; aws-lc-rs would need a C toolchain.
    #[allow(deprecated)]
    ONCE.call_once(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

/// Register this peer ID on an already connected relay WebSocket.
pub async fn register(
    ws: &mut RelayWebSocket,
    peer_id: &str,
    token: &str,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    register_with_pass(ws, peer_id, token, None).await
}

pub(crate) async fn register_with_pass(
    ws: &mut RelayWebSocket,
    peer_id: &str,
    token: &str,
    pass: Option<&str>,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    ws.send(Message::Binary(frame::wrap(
        Tag::Control,
        &Control::Register {
            peer_id: peer_id.into(),
            token: token.into(),
            ver: 1,
            pass: pass.map(str::to_owned),
        }
        .to_bytes(),
    ).into()))
    .await
}

/// Ask every relay which of `ids` have a host online right now, and return
/// those online on any of them. A relay that is down is skipped; an error
/// means none could be reached.
pub async fn query_presence(relays: &[Relay], ids: &[String]) -> Result<Vec<String>, String> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let results = futures_util::future::join_all(usable(relays).map(|relay| query_presence_on(relay, ids))).await;
    let mut online = BTreeSet::new();
    let mut answered = false;
    let mut last_error = String::from("no relay URLs configured");
    for result in results {
        match result {
            Ok(found) => { answered = true; online.extend(found); }
            Err(error) => last_error = error,
        }
    }
    if answered { Ok(online.into_iter().collect()) } else { Err(last_error) }
}

/// Opens a short-lived socket, sends one `Presence` query, and returns the
/// online subset. A missing or malformed answer resolves to an empty list.
async fn query_presence_on(relay: &Relay, ids: &[String]) -> Result<Vec<String>, String> {
    let mut ws = connect_in_time(&relay.url).await?;
    let query = Control::Presence { ids: ids.to_vec(), pass: relay.pass.clone() };
    ws.send(Message::Binary(frame::wrap(Tag::Control, &query.to_bytes()).into()))
        .await
        .map_err(|error| error.to_string())?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match tokio::time::timeout_at(deadline, ws.next()).await.map_err(|_| "presence query timed out".to_string())? {
            Some(Ok(Message::Binary(bytes))) => {
                return match frame::unwrap(&bytes).and_then(|(tag, body)| (tag == Tag::Control).then(|| Control::from_bytes(body)).flatten()) {
                    Some(Control::PresenceResult { online, .. }) => Ok(online),
                    // Any other answer (e.g. an error frame) means none are known online.
                    _ => Ok(Vec::new()),
                };
            }
            Some(Ok(_)) => continue,
            Some(Err(error)) => return Err(error.to_string()),
            None => return Ok(Vec::new()),
        }
    }
}

/// A host registration that a viewer has paired with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pairing {
    pub session: String,
    pub peer_id: String,
    /// TURN servers for this session, empty unless the relay has TURN.
    pub ice_servers: Vec<protocol::control::IceServer>,
    /// The relay checked a pass that lets the viewer use `peer_id`. False
    /// when it didn't say so: `peer_id` is only the viewer's claim then.
    pub viewer_verified: bool,
}

/// Connect to the first relay in the list that works and register `peer_id` with `token`.
/// Returns that relay with the socket. The relay does not acknowledge
/// registration; a rejection surfaces as the socket closing in
/// [`await_pairing`] (see [`settle_registration`]).
pub async fn register_host(relays: &[Relay], peer_id: &str, token: &str) -> Result<(Relay, RelayWebSocket), String> {
    let (relay, mut ws) = connect_preferred(relays).await?;
    register_with_pass(&mut ws, peer_id, token, relay.pass.as_deref()).await.map_err(|error| error.to_string())?;
    Ok((relay, ws))
}

/// How long a registration must stay open before it counts as accepted.
/// Relays reject a registration as soon as it arrives, so this only has to
/// cover a round trip.
pub const REGISTRATION_SETTLE: Duration = Duration::from_secs(2);

/// Wait up to `settle` for the relay to reject a fresh registration. `Ok(None)`
/// means it is still parked, so the relay accepted it; a viewer that pairs in
/// the meantime is returned as `Ok(Some(_))`.
pub async fn settle_registration(ws: &mut RelayWebSocket, settle: Duration) -> Result<Option<Pairing>, String> {
    match timeout(settle, await_pairing(ws)).await {
        Ok(result) => result.map(Some),
        Err(_) => Ok(None),
    }
}

/// The longest a parked registration is trusted. Relays drop a parked host
/// after their pairing timeout (60 s by default) and the host re-registers,
/// so this only runs out when the socket died without a close, as it does
/// when the computer sleeps or changes network.
pub const PARKED_LIMIT: Duration = Duration::from_secs(75);

/// How often a parked host pings the relay. A relay that answers (newer ones
/// do) must keep answering or the registration is renewed; older relays
/// don't read a parked socket, so for them only [`PARKED_LIMIT`] applies.
const PARKED_PING: Duration = Duration::from_secs(15);

/// Wait on a registered host socket until the relay pairs a viewer with it.
/// Errors when the relay closes the registration (rejected, pairing timeout,
/// relay restart), sends something other than a `paired` frame, or goes
/// quiet (see [`PARKED_LIMIT`]). Callers re-register in every case.
pub async fn await_pairing(ws: &mut RelayWebSocket) -> Result<Pairing, String> {
    await_pairing_within(ws, PARKED_LIMIT, PARKED_PING).await
}

async fn await_pairing_within(ws: &mut RelayWebSocket, limit: Duration, ping_every: Duration) -> Result<Pairing, String> {
    let limit = Instant::now() + limit;
    let mut ping = tokio::time::interval_at(Instant::now() + ping_every, ping_every);
    let mut answers_pings = false;
    let mut unanswered = false;
    loop {
        let message = tokio::select! {
            message = ws.next() => message,
            _ = tokio::time::sleep_until(limit) => return Err("relay went quiet while hosting".into()),
            _ = ping.tick() => {
                if answers_pings && unanswered {
                    return Err("relay stopped answering while hosting".into());
                }
                if !matches!(timeout(ping_every, ws.send(Message::Ping(Vec::new().into()))).await, Ok(Ok(()))) {
                    return Err("relay closed while hosting".into());
                }
                unanswered = true;
                continue;
            }
        };
        let message = match message {
            Some(Ok(Message::Binary(message))) => message,
            Some(Ok(Message::Pong(_))) => {
                answers_pings = true;
                unanswered = false;
                continue;
            }
            Some(Ok(Message::Ping(_))) => continue,
            _ => return Err("relay closed while hosting".into()),
        };
        let Some((Tag::Control, body)) = frame::unwrap(&message) else {
            return Err("invalid pairing message".into());
        };
        return match Control::from_bytes(body) {
            Some(Control::Paired { session, peer_id, ice_servers, viewer_verified, .. }) => Ok(Pairing { session, peer_id, ice_servers, viewer_verified: viewer_verified == Some(true) }),
            Some(Control::Error { code }) => Err(match registration_refusal(&code) {
                Some(reason) => format!("relay rejected registration ({code}): {reason}"),
                None => format!("relay rejected registration ({code})"),
            }),
            _ => Err("invalid pairing message".into()),
        };
    }
}

/// What a relay's refusal code means, in words for the person hosting.
fn registration_refusal(code: &str) -> Option<&'static str> {
    Some(match code {
        ERROR_ID_TAKEN => "this ID is registered to another device",
        ERROR_ID_IN_USE => "another computer is online with this ID",
        ERROR_NEW_ID_RATE => "This relay is limiting new devices from your network. OpenDesk keeps trying, but it can take up to an hour. To skip the wait, use your own relay.",
        ERROR_REGISTRY_FULL => "This relay is full and can't take new devices. Add another relay or use your own.",
        ERROR_RELAY_BUSY => "This relay is busy or limiting connections from your network. OpenDesk keeps trying.",
        ERROR_INVALID_REGISTER => "This relay didn't accept this device's registration. Update OpenDesk and check the relay address.",
        ERROR_PASS_REQUIRED => "This relay is private and only serves devices that joined its company. Join the company in Settings, or use another relay.",
        ERROR_PASS_INVALID => "The company relay didn't accept this device. OpenDesk asks the company console for a new pass and keeps trying. If it keeps happening, ask your administrator.",
        ERROR_ORG_LIMIT => "Your company has as many sessions open as its plan allows. OpenDesk keeps trying.",
        _ => return None,
    })
}

fn refusal_code(error: &str) -> Option<&str> {
    let rest = error.strip_prefix("relay rejected registration (")?;
    Some(&rest[..rest.find(')')?])
}

/// The message to show for an [`await_pairing`] error when the relay refused
/// the registration for a reason that needs no other context. ID conflicts
/// are left out: callers explain those per relay.
pub fn refusal_message(error: &str) -> Option<&'static str> {
    refusal_code(error).filter(|code| ![ERROR_ID_TAKEN, ERROR_ID_IN_USE].contains(code)).and_then(registration_refusal)
}

/// How long to leave a relay alone after it refused a registration, when
/// trying again sooner can't help. A relay allows 20 new IDs per network an
/// hour, so one frees up every 3 minutes.
pub fn refusal_retry_after(error: &str) -> Option<Duration> {
    match refusal_code(error)? {
        ERROR_NEW_ID_RATE => Some(Duration::from_secs(180)),
        ERROR_REGISTRY_FULL | ERROR_INVALID_REGISTER => Some(Duration::from_secs(600)),
        ERROR_PASS_REQUIRED | ERROR_PASS_INVALID | ERROR_ORG_LIMIT => Some(Duration::from_secs(30)),
        _ => None,
    }
}

/// True when an [`await_pairing`] error means the relay refused the
/// registration because the ID belongs to a different token.
pub fn is_id_taken(error: &str) -> bool {
    refusal_code(error) == Some(ERROR_ID_TAKEN)
}

/// True when an [`await_pairing`] error means another live connection with
/// the same ID and token keeps taking the registration: a copy of this device.
pub fn is_id_in_use(error: &str) -> bool {
    refusal_code(error) == Some(ERROR_ID_IN_USE)
}

/// True when an [`await_pairing`] error means the relay wants a pass this
/// device doesn't have, or a newer one.
pub fn is_pass_refused(error: &str) -> bool {
    matches!(refusal_code(error), Some(ERROR_PASS_REQUIRED | ERROR_PASS_INVALID))
}

/// Ask the relay to connect this WebSocket to a registered peer.
pub async fn connect_to(
    ws: &mut RelayWebSocket,
    target: &str,
    peer_id: &str,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    connect_to_with_pass(ws, target, peer_id, None).await
}

async fn connect_to_with_pass(
    ws: &mut RelayWebSocket,
    target: &str,
    peer_id: &str,
    pass: Option<&str>,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    ws.send(Message::Binary(frame::wrap(
        Tag::Control,
        &Control::Connect {
            target: target.into(),
            peer_id: peer_id.into(),
            ver: 1,
            pass: pass.map(str::to_owned),
        }
        .to_bytes(),
    ).into()))
    .await
}

#[cfg(test)]
mod tests {
    use super::Relay;
    use futures_util::{SinkExt, StreamExt};
    use protocol::{control::*, frame, Tag};
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn relay_socket_limits_unsent_bytes() {
        use std::os::fd::AsRawFd;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tcp = tokio::net::TcpStream::connect(listener.local_addr().unwrap()).await.unwrap();
        super::limit_unsent(&tcp).unwrap();
        #[cfg(target_os = "linux")]
        let option = libc::TCP_NOTSENT_LOWAT;
        #[cfg(target_os = "macos")]
        let option = 0x201;
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: a valid fd and an out pointer of the given size.
        let result = unsafe { libc::getsockopt(tcp.as_raw_fd(), libc::IPPROTO_TCP, option, (&mut value as *mut libc::c_int).cast(), &mut len) };
        assert_eq!(result, 0);
        assert_eq!(value, super::NOTSENT_LOWAT);
    }

    /// Regression: release builds once shipped without TLS, so every wss://
    /// relay failed with "TLS support not compiled in". Against a listener
    /// that closes immediately, a TLS-capable client fails in the handshake;
    /// a client built without TLS fails earlier with a URL error.
    #[tokio::test]
    async fn wss_urls_are_supported() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await { drop(socket); }
        });
        let error = super::connect(&format!("wss://127.0.0.1:{port}/ws")).await.unwrap_err();
        let message = error.to_string();
        assert!(!message.contains("TLS support not compiled"), "{message}");
        assert!(!matches!(error, tokio_tungstenite::tungstenite::Error::Url(_)), "{message}");
    }

    /// A relay that accepted the WebSocket. `answer_pings` reads (and so
    /// answers pings) until that many pings arrived, then stops reading but
    /// keeps the socket open, like a path that died without a close.
    async fn quiet_relay(answer_pings: usize) -> super::RelayWebSocket {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            let mut pings = 0;
            while pings < answer_pings {
                match ws.next().await {
                    Some(Ok(super::Message::Ping(_))) => pings += 1,
                    Some(Ok(_)) => {}
                    _ => return,
                }
            }
            std::future::pending::<()>().await;
            drop(ws);
        });
        super::connect(&format!("ws://127.0.0.1:{port}")).await.unwrap()
    }

    /// Regression: a parked host waited on the socket forever, so after
    /// sleep or a network change it showed "online" while the relay had
    /// long dropped it.
    #[tokio::test(start_paused = true)]
    async fn a_parked_registration_that_goes_quiet_is_renewed() {
        let mut ws = quiet_relay(0).await;
        let started = tokio::time::Instant::now();
        let result = tokio::time::timeout(super::PARKED_LIMIT * 2, super::await_pairing(&mut ws)).await;
        assert!(result.expect("await_pairing never gave up").is_err());
        assert!(started.elapsed() <= super::PARKED_LIMIT + Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_relay_that_stops_answering_pings_is_left_early() {
        let mut ws = quiet_relay(2).await;
        let started = std::time::Instant::now();
        let result = super::await_pairing_within(&mut ws, Duration::from_secs(10), Duration::from_millis(200)).await;
        assert_eq!(result, Err("relay stopped answering while hosting".into()));
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[test]
    fn refusals_explain_themselves_and_rate_limits_back_off() {
        let refused = |code: &str| format!("relay rejected registration ({code}): ...");
        assert!(super::refusal_message(&refused(ERROR_NEW_ID_RATE)).unwrap().contains("limiting new devices from your network"));
        assert_eq!(super::refusal_retry_after(&refused(ERROR_NEW_ID_RATE)), Some(Duration::from_secs(180)));
        assert!(super::refusal_message(&refused(ERROR_REGISTRY_FULL)).is_some());
        assert_eq!(super::refusal_retry_after(&refused(ERROR_RELAY_BUSY)), None);
        // ID conflicts are explained per relay by the caller.
        assert_eq!(super::refusal_message(&refused(ERROR_ID_TAKEN)), None);
        assert!(super::is_id_taken(&refused(ERROR_ID_TAKEN)) && !super::is_id_in_use(&refused(ERROR_ID_TAKEN)));
        // Codes from newer relays stay a generic rejection.
        assert_eq!(super::refusal_message("relay rejected registration (something_new)"), None);
        assert_eq!(super::refusal_retry_after("relay closed while hosting"), None);
    }

    type Attempt = std::pin::Pin<Box<dyn std::future::Future<Output = Result<&'static str, String>>>>;

    fn after(ms: u64, result: Result<&'static str, &str>) -> Attempt {
        let result = result.map_err(str::to_owned);
        Box::pin(async move { tokio::time::sleep(Duration::from_millis(ms)).await; result })
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_listed_relay_wins_even_when_slower() {
        let started = tokio::time::Instant::now();
        let winner = super::first_in_order(vec![after(400, Ok("first")), after(10, Ok("near"))].into_iter()).await;
        assert_eq!(winner, Some(Ok("first")));
        assert_eq!(started.elapsed(), Duration::from_millis(400));
    }

    #[tokio::test(start_paused = true)]
    async fn relays_that_are_down_do_not_hold_up_the_next_one() {
        let started = tokio::time::Instant::now();
        // Refused at once: nothing to wait for.
        let winner = super::first_in_order(vec![after(1, Err("down")), after(10, Ok("second")), after(5, Ok("third"))].into_iter()).await;
        assert_eq!((winner, started.elapsed()), (Some(Ok("second")), Duration::from_millis(10)));
        // Silent: only the grace period is lost.
        let started = tokio::time::Instant::now();
        let winner = super::first_in_order(vec![after(3_000, Err("timed out")), after(10, Ok("second"))].into_iter()).await;
        assert_eq!((winner, started.elapsed()), (Some(Ok("second")), Duration::from_millis(1_010)));
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_error_is_reported_when_every_relay_fails() {
        let result = super::first_in_order(vec![after(1, Err("first")), after(5, Err("last"))].into_iter()).await;
        assert_eq!(result, Some(Err("last".into())));
        assert_eq!(super::first_in_order(std::iter::empty::<Attempt>()).await, None);
    }

    fn public(urls: &[&String]) -> Vec<Relay> { urls.iter().map(|url| Relay::public(url.as_str())).collect() }

    async fn start_relay() -> (String, relay::RelayHandle, tokio::sync::watch::Sender<bool>) {
        let (stop, shutdown) = tokio::sync::watch::channel(false);
        let (app, handle) = relay::relay_with_shutdown(shutdown.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        tokio::spawn(relay::serve(listener, app, Duration::from_secs(5), shutdown));
        (url, handle, stop)
    }

    /// A URL nothing listens on.
    async fn dead_relay() -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("ws://{}/ws", listener.local_addr().unwrap())
    }

    const HOST: &str = "111111111";
    const VIEWER: &str = "222222222";

    /// The host can only reach one relay, whichever it is; the viewer, with
    /// both listed in either order, must find it there.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_viewer_finds_the_host_on_any_listed_relay() {
        let (a, relay_a, _stop_a) = start_relay().await;
        let (b, relay_b, _stop_b) = start_relay().await;
        for (host_relay, handle) in [(&a, &relay_a), (&b, &relay_b)] {
            for order in [public(&[&a, &b]), public(&[&b, &a])] {
                let (_, mut host) = super::register_host(&public(&[host_relay]), HOST, &"ab".repeat(32)).await.unwrap();
                tokio::time::timeout(Duration::from_secs(5), async {
                    while !handle.is_online(HOST) { tokio::time::sleep(Duration::from_millis(5)).await; }
                }).await.unwrap();
                assert_eq!(super::query_presence(&order, &[HOST.into(), VIEWER.into()]).await.unwrap(), [HOST]);

                let (viewer, pairing) = tokio::join!(super::connect_to_host(&order, HOST, VIEWER), super::await_pairing(&mut host));
                assert_eq!(viewer.map(|connection| connection.session).unwrap(), pairing.unwrap().session);
                // Both sockets close here; wait so the next round starts clean.
                drop(host);
                tokio::time::timeout(Duration::from_secs(5), async {
                    while handle.is_online(HOST) { tokio::time::sleep(Duration::from_millis(5)).await; }
                }).await.unwrap();
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_host_registers_on_the_first_listed_relay_that_works() {
        let (a, relay_a, _stop_a) = start_relay().await;
        let (b, relay_b, _stop_b) = start_relay().await;
        let dead = dead_relay().await;
        for _ in 0..5 {
            let (relay, _ws) = super::register_host(&public(&[&a, &b]), HOST, &"ab".repeat(32)).await.unwrap();
            assert_eq!(relay.url, a);
        }
        assert!(!relay_b.is_online(HOST));
        let (relay, _ws) = super::register_host(&public(&[&dead, &b, &a]), HOST, &"ab".repeat(32)).await.unwrap();
        assert_eq!(relay.url, b);
        drop(relay_a);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_offline_host_is_reported_as_offline_even_with_a_relay_down() {
        let (a, _relay, _stop) = start_relay().await;
        let dead = dead_relay().await;
        for order in [public(&[&a, &dead]), public(&[&dead, &a])] {
            let error = super::connect_to_host(&order, HOST, VIEWER).await.map(|_| ()).unwrap_err();
            assert_eq!(error, crate::reconnect::PEER_UNAVAILABLE_MESSAGE);
            assert_eq!(super::query_presence(&order, &[HOST.into()]).await, Ok(Vec::new()));
        }
        // With no relay to ask, the viewer keeps retrying.
        let error = super::connect_to_host(&public(&[&dead]), HOST, VIEWER).await.map(|_| ()).unwrap_err();
        assert!(crate::reconnect::should_retry_viewer(crate::reconnect::classify_viewer_error(&error), false), "{error}");
        assert!(super::query_presence(&public(&[&dead]), &[HOST.into()]).await.is_err());
    }

    /// A relay that notes the first message of every connection and answers
    /// it with `reply`.
    async fn scripted_relay(reply: Option<Control>) -> (String, std::sync::Arc<std::sync::Mutex<Vec<Control>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (log, reply) = (log.clone(), reply.clone());
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                    if let Some(Ok(Message::Binary(message))) = ws.next().await {
                        log.lock().unwrap().push(Control::from_bytes(frame::unwrap(&message).unwrap().1).unwrap());
                    }
                    if let Some(reply) = reply {
                        let _ = ws.send(Message::Binary(frame::wrap(Tag::Control, &reply.to_bytes()).into())).await;
                    }
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });
        (url, seen)
    }

    fn pass_of(message: &Control) -> Option<String> {
        match message {
            Control::Register { pass, .. } | Control::Connect { pass, .. } | Control::Presence { pass, .. } => pass.clone(),
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn a_pass_only_reaches_the_relay_it_was_issued_for() {
        let error = Control::Error { code: ERROR_PEER_UNAVAILABLE.into() };
        let (a, seen_a) = scripted_relay(Some(error.clone())).await;
        let (b, seen_b) = scripted_relay(Some(error.clone())).await;
        let (public, seen_public) = scripted_relay(Some(error)).await;
        let relays = [Relay { url: a, pass: Some("pass-a".into()) }, Relay { url: b, pass: Some("pass-b".into()) }, Relay::public(public)];
        assert!(super::connect_to_host(&relays, HOST, VIEWER).await.is_err());
        super::query_presence(&relays, &[HOST.into()]).await.unwrap();
        for (relay, seen) in [(&relays[0], &seen_a), (&relays[1], &seen_b), (&relays[2], &seen_public)] {
            let (used, mut ws) = super::register_host(std::slice::from_ref(relay), HOST, &"ab".repeat(32)).await.unwrap();
            assert_eq!(&used, relay);
            assert!(super::await_pairing(&mut ws).await.is_err());
            let seen = seen.lock().unwrap();
            assert_eq!(seen.len(), 3);
            assert!(seen.iter().all(|message| pass_of(message) == relay.pass), "{seen:?}");
        }
        assert!(!format!("{relays:?}").contains("pass-a"), "a pass must never reach the logs");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_links_relay_is_asked_last_and_without_a_pass() {
        let (own, _relay, _stop) = start_relay().await;
        let (theirs, handle, _stop_theirs) = start_relay().await;
        let (_, mut host) = super::register_host(&public(&[&theirs]), HOST, &"ab".repeat(32)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !handle.is_online(HOST) { tokio::time::sleep(Duration::from_millis(5)).await; }
        }).await.unwrap();
        let own = public(&[&own]);
        let without = super::connect_from_link(&own, None, HOST, VIEWER).await.map(|_| ()).unwrap_err();
        assert_eq!(without, crate::reconnect::PEER_UNAVAILABLE_MESSAGE);
        let (viewer, pairing) = tokio::join!(super::connect_from_link(&own, Some(&theirs), HOST, VIEWER), super::await_pairing(&mut host));
        assert_eq!(viewer.unwrap().session, pairing.unwrap().session);

        // A company's relay asks for a pass this device doesn't have.
        let (private, seen) = scripted_relay(Some(Control::Error { code: ERROR_PASS_REQUIRED.into() })).await;
        let error = super::connect_from_link(&own, Some(&private), VIEWER, HOST).await.map(|_| ()).unwrap_err();
        assert_eq!(error, crate::reconnect::COMPANY_ONLY_MESSAGE);
        assert_eq!(seen.lock().unwrap().iter().map(pass_of).collect::<Vec<_>>(), [None]);
        assert!(!crate::reconnect::should_retry_viewer(crate::reconnect::classify_viewer_error(&error), false));
        // Inside the company it is asked once, with the pass.
        let (company, seen) = scripted_relay(Some(Control::Error { code: ERROR_PEER_UNAVAILABLE.into() })).await;
        let mine = [Relay { url: company.clone(), pass: Some("pass".into()) }];
        let error = super::connect_from_link(&mine, Some(&company), VIEWER, HOST).await.map(|_| ()).unwrap_err();
        assert_eq!(error, crate::reconnect::PEER_UNAVAILABLE_MESSAGE);
        assert_eq!(seen.lock().unwrap().iter().map(pass_of).collect::<Vec<_>>(), [Some("pass".to_owned())]);
    }

    #[tokio::test]
    async fn private_relays_refuse_in_plain_words() {
        for (code, words) in [(ERROR_PASS_REQUIRED, "private"), (ERROR_PASS_INVALID, "didn't accept this device"), (ERROR_ORG_LIMIT, "plan allows")] {
            let (url, _) = scripted_relay(Some(Control::Error { code: code.into() })).await;
            let relays = [Relay::public(url)];
            let error = super::connect_to_host(&relays, HOST, VIEWER).await.map(|_| ()).unwrap_err();
            assert!(error.contains(words), "{error}");
            // Fails a first connect at once, but not a reconnect.
            let reason = crate::reconnect::classify_viewer_error(&error);
            assert!(!crate::reconnect::should_retry_viewer(reason, false) && crate::reconnect::should_retry_viewer(reason, true), "{error}");
            let (_, mut ws) = super::register_host(&relays, HOST, &"ab".repeat(32)).await.unwrap();
            let error = super::await_pairing(&mut ws).await.unwrap_err();
            assert!(super::refusal_message(&error).unwrap().contains(words), "{error}");
            assert_eq!(super::refusal_retry_after(&error), Some(Duration::from_secs(30)));
            assert_eq!(super::is_pass_refused(&error), code != ERROR_ORG_LIMIT);
        }
    }
}

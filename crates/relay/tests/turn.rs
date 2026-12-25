// TURN credentials, minted from a local stand-in for Cloudflare's API.
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use futures_util::{SinkExt, StreamExt};
use protocol::control::{Control, IceServer, ERROR_PEER_UNAVAILABLE};
use protocol::{frame, Tag};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const HOST: &str = "123456789";
const VIEWER: &str = "987654321";
const TOKEN: &str = "s3cret-api-token";
const UDP_URL: &str = "turn:turn.cloudflare.com:3478?transport=udp";

#[derive(Clone, Copy)]
enum Reply { Good, Status(u16), Garbage, Huge, Slow(Duration) }

struct Api {
    base: String,
    mints: AtomicUsize,
    /// Revoke calls to fail before accepting one.
    failing_revokes: AtomicUsize,
    revoked: Mutex<Vec<String>>,
    problems: Mutex<Vec<String>>,
    reply: Reply,
}

impl Api {
    async fn start(reply: Reply) -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = Arc::new(Self {
            base: format!("http://{}", listener.local_addr().unwrap()), mints: AtomicUsize::new(0), failing_revokes: AtomicUsize::new(0),
            revoked: Mutex::default(), problems: Mutex::default(), reply,
        });
        let router = axum::Router::new().fallback(answer).with_state(Arc::clone(&api));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        api
    }

    fn mints(&self) -> usize { self.mints.load(Ordering::SeqCst) }

    fn revoked(&self) -> Vec<String> { self.revoked.lock().unwrap().clone() }

    async fn wait_revoked(&self, count: usize) {
        wait("revocation", || self.revoked().len() >= count).await;
        assert_eq!(*self.problems.lock().unwrap(), Vec::<String>::new());
    }
}

async fn answer(State(api): State<Arc<Api>>, method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> (StatusCode, String) {
    if method != Method::POST || headers.get("authorization").is_none_or(|value| value != &format!("Bearer {TOKEN}")) {
        api.problems.lock().unwrap().push(format!("{method} {uri} {headers:?}"));
        return (StatusCode::UNAUTHORIZED, String::new());
    }
    let path = uri.path().strip_prefix("/v1/turn/keys/key123/credentials/").unwrap_or_default();
    if let Some(username) = path.strip_suffix("/revoke") {
        if api.failing_revokes.load(Ordering::SeqCst) > 0 {
            api.failing_revokes.fetch_sub(1, Ordering::SeqCst);
            return (StatusCode::INTERNAL_SERVER_ERROR, String::new());
        }
        api.revoked.lock().unwrap().push(username.to_owned());
        return (StatusCode::NO_CONTENT, String::new());
    }
    if path != "generate-ice-servers" || body != r#"{"ttl":43200}"# { api.problems.lock().unwrap().push(format!("{uri} {body:?}")); }
    let number = api.mints.fetch_add(1, Ordering::SeqCst) + 1;
    let good = serde_json::json!({ "iceServers": [
        { "urls": ["stun:stun.cloudflare.com:3478", "stun:stun.cloudflare.com:53"] },
        { "urls": [
            UDP_URL, "turn:turn.cloudflare.com:3478?transport=tcp", "turns:turn.cloudflare.com:5349?transport=tcp",
            "turn:turn.cloudflare.com:53?transport=udp", "turn:turn.cloudflare.com:80?transport=tcp", "turns:turn.cloudflare.com:443?transport=tcp",
        ], "username": format!("user{number}"), "credential": format!("pass{number}") },
    ] }).to_string();
    match api.reply {
        Reply::Good => (StatusCode::CREATED, good),
        Reply::Status(code) => (StatusCode::from_u16(code).unwrap(), good),
        Reply::Garbage => (StatusCode::CREATED, "<html>".into()),
        Reply::Huge => (StatusCode::CREATED, format!("{}{good}", " ".repeat(1 << 20))),
        Reply::Slow(delay) => { tokio::time::sleep(delay).await; (StatusCode::CREATED, good) }
    }
}

async fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn relay_with(api: &Api, extra: &[(&str, &str)]) -> relay::TestRelay {
    let mut pairs = vec![("RELAY_TURN_KEY_ID", "key123"), ("RELAY_TURN_KEY_API_TOKEN", TOKEN), ("RELAY_CONNECTION_ATTEMPT_BURST", "1000"), ("RELAY_CONNECT_BURST", "1000"), ("RELAY_NEW_ID_BURST", "1000")];
    pairs.extend_from_slice(extra);
    let mut settings = relay::Settings::from_lookup(|name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())).unwrap();
    settings.set_turn_api_base(&api.base);
    relay::spawn_test_server_with(settings).await
}

fn control(message: Control) -> Message { Message::Binary(frame::wrap(Tag::Control, &message.to_bytes()).into()) }

async fn connect(relay: &relay::TestRelay) -> Client { tokio_tungstenite::connect_async(format!("ws://{}/ws", relay.addr)).await.unwrap().0 }

async fn host(relay: &relay::TestRelay, id: &str) -> Client {
    let mut host = connect(relay).await;
    host.send(control(Control::Register { peer_id: id.into(), token: "00".repeat(32), ver: 1, pass: None })).await.unwrap();
    wait("registration", || relay.handle.is_online(id)).await;
    host
}

async fn viewer(relay: &relay::TestRelay, target: &str) -> Client {
    let mut viewer = connect(relay).await;
    viewer.send(control(Control::Connect { target: target.into(), peer_id: VIEWER.into(), ver: 1, pass: None })).await.unwrap();
    viewer
}

async fn next(ws: &mut Client) -> Vec<u8> {
    let message = tokio::time::timeout(Duration::from_secs(5), ws.next()).await.expect("no message").unwrap().unwrap();
    assert!(matches!(message, Message::Binary(_)), "{message:?}");
    message.into_data().to_vec()
}

async fn next_control(ws: &mut Client) -> Control {
    let bytes = next(ws).await;
    let (tag, body) = frame::unwrap(&bytes).unwrap();
    assert_eq!(tag, Tag::Control, "expected a control frame first");
    Control::from_bytes(body).unwrap()
}

async fn paired(ws: &mut Client) -> Vec<IceServer> {
    match next_control(ws).await { Control::Paired { ice_servers, .. } => ice_servers, other => panic!("{other:?}") }
}

/// Pairs a fresh host and viewer, checking both got the same servers.
async fn pair(relay: &relay::TestRelay, id: &str) -> (Client, Client, Vec<IceServer>) {
    let mut host = host(relay, id).await;
    let mut viewer = viewer(relay, id).await;
    let servers = paired(&mut viewer).await;
    assert_eq!(paired(&mut host).await, servers);
    (host, viewer, servers)
}

fn metric(relay: &relay::TestRelay, name: &str) -> u64 {
    relay.handle.metrics_text().lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(' ')?.parse().ok()).unwrap()
}

#[tokio::test]
async fn both_peers_get_the_same_udp_servers_until_the_session_ends() {
    let api = Api::start(Reply::Good).await;
    let relay = relay_with(&api, &[]).await;
    let (host, _viewer, servers) = pair(&relay, HOST).await;
    assert_eq!(servers, [IceServer { urls: vec![UDP_URL.into()], username: Some("user1".into()), credential: Some("pass1".into()) }]);
    assert_eq!((api.mints(), metric(&relay, "relay_turn_minted_total")), (1, 1));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(api.revoked().is_empty(), "revoked during the session");
    drop(host);
    api.wait_revoked(1).await;
    assert_eq!(api.revoked(), ["user1"]);

    // The viewer leaving ends it too, and a failed revoke is retried.
    api.failing_revokes.store(2, Ordering::SeqCst);
    let (_host, viewer, _) = pair(&relay, "222222222").await;
    drop(viewer);
    api.wait_revoked(2).await;
    assert_eq!(api.revoked(), ["user1", "user2"]);
}

#[tokio::test]
async fn paired_comes_first_when_both_sides_send_early() {
    let api = Api::start(Reply::Slow(Duration::from_millis(200))).await;
    let relay = relay_with(&api, &[]).await;
    let mut host = host(&relay, HOST).await;
    host.send(Message::Binary(frame::wrap(Tag::Video, b"parked").into())).await.unwrap();
    let mut viewer = viewer(&relay, HOST).await;
    viewer.send(Message::Binary(frame::wrap(Tag::Video, b"from viewer").into())).await.unwrap();
    wait("mint", || api.mints() == 1).await;
    host.send(Message::Binary(frame::wrap(Tag::Video, b"minting").into())).await.unwrap();
    assert_eq!(paired(&mut viewer).await.len(), 1);
    assert_eq!(next(&mut viewer).await, frame::wrap(Tag::Video, b"parked"));
    assert_eq!(next(&mut viewer).await, frame::wrap(Tag::Video, b"minting"));
    assert_eq!(paired(&mut host).await.len(), 1);
}

#[tokio::test]
async fn a_bad_api_never_holds_up_pairing() {
    for (reply, limit) in [
        (Reply::Status(500), 1000), (Reply::Status(401), 1000), (Reply::Garbage, 1000), (Reply::Huge, 1000), (Reply::Slow(Duration::from_secs(20)), 2500),
    ] {
        let api = Api::start(reply).await;
        let relay = relay_with(&api, &[]).await;
        let start = Instant::now();
        let (mut host, mut viewer, servers) = pair(&relay, HOST).await;
        assert!(start.elapsed() < Duration::from_millis(limit), "took {:?}", start.elapsed());
        assert_eq!(servers, []);
        assert_eq!(metric(&relay, "relay_turn_failed_total"), 1);
        let payload = frame::wrap(Tag::Video, b"works");
        host.send(Message::Binary(payload.clone().into())).await.unwrap();
        assert_eq!(next(&mut viewer).await, payload);
    }
}

#[tokio::test]
async fn an_outage_stops_the_relay_asking() {
    let api = Api::start(Reply::Status(503)).await;
    let relay = relay_with(&api, &[]).await;
    for index in 0..5 { assert_eq!(pair(&relay, &format!("30000000{index}")).await.2, []); }
    assert_eq!((api.mints(), metric(&relay, "relay_turn_failed_total")), (3, 5));
}

#[tokio::test]
async fn the_session_cap_frees_up_after_revocation() {
    let api = Api::start(Reply::Good).await;
    let relay = relay_with(&api, &[("RELAY_TURN_MAX_SESSIONS", "1")]).await;
    let first = pair(&relay, HOST).await;
    assert_eq!(first.2.len(), 1);
    assert_eq!(pair(&relay, "222222222").await.2, []);
    assert_eq!((api.mints(), metric(&relay, "relay_turn_limited_total")), (1, 1));
    drop(first);
    api.wait_revoked(1).await;
    // The slot is released just after the API answers.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(pair(&relay, "333333333").await.2.len(), 1);
}

#[tokio::test]
async fn one_address_can_only_mint_so_many() {
    let api = Api::start(Reply::Good).await;
    let relay = relay_with(&api, &[]).await;
    let mut with_turn = 0;
    for index in 10..35 { with_turn += pair(&relay, &format!("3000000{index}")).await.2.len(); }
    // A slow run may see a token or two come back.
    assert!((20..24).contains(&with_turn), "{with_turn}");
    assert_eq!(metric(&relay, "relay_turn_limited_total") as usize, 25 - with_turn);
}

#[tokio::test]
async fn a_host_leaving_during_the_mint_ends_the_attempt() {
    let api = Api::start(Reply::Slow(Duration::from_secs(20))).await;
    let relay = relay_with(&api, &[]).await;
    let host = host(&relay, HOST).await;
    let mut viewer = viewer(&relay, HOST).await;
    wait("mint", || api.mints() == 1).await;
    let start = Instant::now();
    drop(host);
    assert_eq!(next_control(&mut viewer).await, Control::Error { code: ERROR_PEER_UNAVAILABLE.into() });
    assert!(start.elapsed() < Duration::from_secs(1));
    assert!(relay.handle.wait_idle(Duration::from_secs(3)).await);
    assert!(!relay.handle.is_online(HOST));
}

#[tokio::test]
async fn a_viewer_leaving_during_the_mint_still_gets_its_credentials_revoked() {
    let api = Api::start(Reply::Slow(Duration::from_millis(200))).await;
    let relay = relay_with(&api, &[]).await;
    let _host = host(&relay, HOST).await;
    let viewer = viewer(&relay, HOST).await;
    wait("mint", || api.mints() == 1).await;
    drop(viewer);
    api.wait_revoked(1).await;
}

#[tokio::test]
async fn shutdown_during_the_mint_closes_both_peers() {
    let api = Api::start(Reply::Slow(Duration::from_secs(20))).await;
    let relay = relay_with(&api, &[]).await;
    let mut host = host(&relay, HOST).await;
    let mut viewer = viewer(&relay, HOST).await;
    wait("mint", || api.mints() == 1).await;
    relay.shutdown.send(true).unwrap();
    for ws in [&mut host, &mut viewer] {
        let message = tokio::time::timeout(Duration::from_secs(1), ws.next()).await.expect("still open").unwrap().unwrap();
        assert!(matches!(&message, Message::Close(Some(frame)) if u16::from(frame.code) == 1001), "{message:?}");
    }
    assert!(relay.handle.wait_idle(Duration::from_secs(3)).await);
}

#[tokio::test]
async fn shutdown_waits_for_credentials_to_be_revoked() {
    let api = Api::start(Reply::Good).await;
    api.failing_revokes.store(1, Ordering::SeqCst);
    let relay = relay_with(&api, &[]).await;
    let _session = pair(&relay, HOST).await;
    relay.shutdown.send(true).unwrap();
    assert!(relay.handle.wait_idle(Duration::from_secs(5)).await);
    assert_eq!(api.revoked(), ["user1"]);
}

#[tokio::test]
async fn without_a_key_paired_frames_are_unchanged() {
    let relay = relay::spawn_test_server_with(relay::Settings::default()).await;
    let mut host = host(&relay, HOST).await;
    let mut viewer = viewer(&relay, HOST).await;
    for (ws, role, id) in [(&mut host, "host", VIEWER), (&mut viewer, "viewer", HOST)] {
        let bytes = next(ws).await;
        assert!(!String::from_utf8_lossy(&bytes).contains("ice_servers"));
        let (_, body) = frame::unwrap(&bytes).unwrap();
        assert_eq!(Control::from_bytes(body), Some(Control::Paired { session: "s1".into(), peer_role: role.into(), peer_id: id.into(), ice_servers: Vec::new(), viewer_verified: None }));
    }
    assert_eq!(metric(&relay, "relay_turn_minted_total") + metric(&relay, "relay_turn_failed_total"), 0);
}

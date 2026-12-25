// Private mode, against a local stand-in for the management console (and for
// Cloudflare's TURN API, which one test server plays as well).
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use protocol::control::*;
use protocol::{frame, Tag};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio_tungstenite::tungstenite::Message;

type Client = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const HOST: &str = "123456789";
const VIEWER: &str = "987654321";
const TOKEN: &str = "s3cret-console-token";
const TICK: Duration = Duration::from_millis(50);

fn uuid(last: u8) -> String { format!("00000000-0000-4000-8000-0000000000{last:02x}") }

fn unix_now() -> i64 { SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64 }

fn key() -> SigningKey { SigningKey::from_bytes(&[7; 32]) }

/// A pass for this relay, expiring `lifetime` seconds from now.
fn pass_until(org: u8, dev: u8, id: &str, lifetime: i64) -> String {
    let now = unix_now();
    sign(json!({ "org": uuid(org), "dev": uuid(dev), "id": id, "aud": uuid(0xff), "iat": now - 1000, "exp": now + lifetime }))
}

/// A pass issued at `iat`, with `scope` as its `use`.
fn pass_from(iat: i64, scope: Option<&str>, org: u8, dev: u8, id: &str) -> Option<String> {
    let mut payload = json!({ "org": uuid(org), "dev": uuid(dev), "id": id, "aud": uuid(0xff), "iat": iat, "exp": unix_now() + 300 });
    if let Some(scope) = scope { payload["use"] = json!(scope); }
    Some(sign(payload))
}

fn sign(payload: Value) -> String {
    let signed = format!("odp1.{}", URL_SAFE_NO_PAD.encode(payload.to_string()));
    format!("{signed}.{}", URL_SAFE_NO_PAD.encode(key().sign(signed.as_bytes()).to_bytes()))
}

fn pass(org: u8, dev: u8, id: &str) -> Option<String> { Some(pass_until(org, dev, id, 86_400)) }

fn state(revoked: &[u8], blocked: &[u8], limits: Value) -> Value {
    let list = |ids: &[u8]| ids.iter().map(|id| uuid(*id)).collect::<Vec<_>>();
    json!({ "revoked_devices": list(revoked), "blocked_orgs": list(blocked), "org_limits": limits, "stale_ids": [] })
}

/// A state in which device `dev` gave up `id` at `since`.
fn stale(dev: u8, id: &str, since: i64) -> Value {
    let mut state = state(&[], &[], json!({}));
    state["stale_ids"] = json!([{ "device": uuid(dev), "id": id, "since": since }]);
    state
}

fn limits(org: u8, max_sessions: Option<u64>, turn: bool) -> Value { json!({ uuid(org): { "max_sessions": max_sessions, "turn": turn } }) }

#[derive(Clone)]
enum Reply { State(Value), Raw(u16, String), Redirect, Slow }

struct Mock {
    base: String,
    reply: Mutex<Reply>,
    /// Bodies of authorized syncs, answered or not.
    syncs: Mutex<Vec<String>>,
    problems: Mutex<Vec<String>>,
    turn_delay: Mutex<Duration>,
    mints: AtomicUsize,
    revoked: AtomicUsize,
}

impl Mock {
    async fn start(reply: Reply) -> Arc<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mock = Arc::new(Self {
            base: format!("http://{}", listener.local_addr().unwrap()), reply: Mutex::new(reply), syncs: Mutex::default(), problems: Mutex::default(),
            turn_delay: Mutex::default(), mints: AtomicUsize::new(0), revoked: AtomicUsize::new(0),
        });
        let router = axum::Router::new().fallback(answer).with_state(Arc::clone(&mock));
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        mock
    }

    fn set(&self, reply: Reply) { *self.reply.lock().unwrap() = reply; }

    fn syncs(&self) -> Vec<Value> { self.syncs.lock().unwrap().iter().map(|body| serde_json::from_str(body).unwrap()).collect() }

    /// Waits until the relay has certainly applied the current reply.
    async fn settle(&self) {
        let before = self.syncs.lock().unwrap().len();
        wait("syncs", || self.syncs.lock().unwrap().len() >= before + 3).await;
        assert_eq!(*self.problems.lock().unwrap(), Vec::<String>::new());
    }

    /// Usage totals of an org over every distinct batch: sessions, seconds, bytes.
    fn usage(&self, org: u8) -> [u64; 3] {
        let mut seen = std::collections::HashSet::new();
        let mut total = [0; 3];
        for sync in self.syncs().iter().filter(|sync| seen.insert(sync["batch"].as_str().unwrap().to_owned())) {
            for row in sync["usage"].as_array().unwrap().iter().filter(|row| row["org"] == uuid(org)) {
                for (sum, field) in total.iter_mut().zip(["sessions", "seconds", "bytes"]) { *sum += row[field].as_u64().unwrap(); }
            }
        }
        total
    }
}

async fn answer(State(mock): State<Arc<Mock>>, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
    if uri.path().ends_with("/generate-ice-servers") {
        let number = mock.mints.fetch_add(1, Ordering::SeqCst);
        let delay = *mock.turn_delay.lock().unwrap();
        tokio::time::sleep(delay).await;
        return json!({ "iceServers": [{ "urls": ["turn:t.example:3478?transport=udp"], "username": format!("u{number}"), "credential": "c" }] }).to_string().into_response();
    }
    if uri.path().ends_with("/revoke") { mock.revoked.fetch_add(1, Ordering::SeqCst); return StatusCode::NO_CONTENT.into_response(); }
    if uri.path() != "/api/relay/sync" || headers.get("authorization").is_none_or(|value| value != &format!("Bearer {TOKEN}")) {
        mock.problems.lock().unwrap().push(format!("{uri} {headers:?}"));
        return StatusCode::UNAUTHORIZED.into_response();
    }
    mock.syncs.lock().unwrap().push(String::from_utf8(body.to_vec()).unwrap());
    let reply = mock.reply.lock().unwrap().clone();
    match reply {
        Reply::State(state) => axum::Json(state).into_response(),
        Reply::Raw(status, body) => (StatusCode::from_u16(status).unwrap(), body).into_response(),
        Reply::Redirect => (StatusCode::TEMPORARY_REDIRECT, [("location", "/elsewhere")]).into_response(),
        Reply::Slow => { tokio::time::sleep(Duration::from_secs(60)).await; StatusCode::OK.into_response() }
    }
}

async fn wait(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn relay_at(base: &str, interval: Duration, turn: bool) -> relay::TestRelay { relay_from(base, interval, turn, None).await }

async fn relay_from(base: &str, interval: Duration, turn: bool, state_file: Option<&std::path::Path>) -> relay::TestRelay {
    let public = URL_SAFE_NO_PAD.encode(key().verifying_key());
    let id = uuid(0xff);
    let mut pairs = vec![
        ("RELAY_CONSOLE_URL", base), ("RELAY_CONSOLE_TOKEN", TOKEN), ("RELAY_ID", &id), ("RELAY_PASS_KEYS", &public),
        ("RELAY_CONNECTION_ATTEMPT_BURST", "1000"), ("RELAY_CONNECT_BURST", "1000"), ("RELAY_NEW_ID_BURST", "1000"),
    ];
    if turn { pairs.extend([("RELAY_TURN_KEY_ID", "key123"), ("RELAY_TURN_KEY_API_TOKEN", "t")]); }
    if let Some(path) = state_file { pairs.push(("RELAY_STATE_FILE", path.to_str().unwrap())); }
    let mut settings = relay::Settings::from_lookup(|name| pairs.iter().find(|(key, _)| *key == name).map(|(_, value)| value.to_string())).unwrap();
    settings.set_turn_api_base(base);
    settings.set_console_interval(interval);
    relay::spawn_test_server_with(settings).await
}

async fn relay_with(mock: &Mock, turn: bool) -> relay::TestRelay { relay_at(&mock.base, TICK, turn).await }

fn control(message: Control) -> Message { Message::Binary(frame::wrap(Tag::Control, &message.to_bytes()).into()) }

async fn send(relay: &relay::TestRelay, message: Control) -> Client {
    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{}/ws", relay.addr)).await.unwrap();
    ws.send(control(message)).await.unwrap();
    ws
}

async fn register(relay: &relay::TestRelay, id: &str, token: &str, pass: Option<String>) -> Client {
    send(relay, Control::Register { peer_id: id.into(), token: token.repeat(32), ver: 1, pass }).await
}

async fn host(relay: &relay::TestRelay, id: &str, org: u8, dev: u8) -> Client {
    let host = register(relay, id, "00", pass(org, dev, id)).await;
    wait("registration", || relay.handle.is_online(id)).await;
    host
}

async fn connect(relay: &relay::TestRelay, target: &str, pass: Option<String>) -> Client {
    send(relay, Control::Connect { target: target.into(), peer_id: VIEWER.into(), ver: 1, pass }).await
}

/// Everything the relay sends until it closes the socket, close frame included.
async fn until_closed(ws: &mut Client) -> Vec<Message> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut seen = Vec::new();
        while let Some(Ok(message)) = ws.next().await { if !message.is_ping() { seen.push(message); } }
        seen
    }).await.expect("socket was not closed")
}

fn refusal(code: &str) -> Vec<Message> {
    use tokio_tungstenite::tungstenite::protocol::{frame::coding::CloseCode, CloseFrame};
    vec![control(Control::Error { code: code.into() }), Message::Close(Some(CloseFrame { code: CloseCode::Policy, reason: code.to_owned().into() }))]
}

#[track_caller]
fn close_reason(messages: &[Message]) -> &str {
    match messages.last() { Some(Message::Close(Some(frame))) => &frame.reason, other => panic!("{other:?}") }
}

async fn next_control(ws: &mut Client) -> Control {
    let data = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let message = ws.next().await.unwrap().unwrap();
            // The relay measures waiting hosts with these.
            if !message.is_ping() { return message.into_data(); }
        }
    }).await.expect("no message");
    Control::from_bytes(frame::unwrap(&data).expect("a frame").1).unwrap()
}

/// Reads `paired` and returns how many TURN servers it came with.
async fn paired(ws: &mut Client) -> usize {
    match next_control(ws).await { Control::Paired { ice_servers, .. } => ice_servers.len(), other => panic!("{other:?}") }
}

/// Reads `paired` as sent, returning whether it vouches for the viewer.
async fn paired_verified(ws: &mut Client) -> Option<bool> {
    match next_control(ws).await { Control::Paired { viewer_verified, .. } => viewer_verified, other => panic!("{other:?}") }
}

/// Pairs host device 2 and viewer device 3 of `org`.
async fn pair(relay: &relay::TestRelay, id: &str, org: u8) -> (Client, Client, usize) {
    let mut host = host(relay, id, org, 2).await;
    let mut viewer = connect(relay, id, pass(org, 3, VIEWER)).await;
    let servers = paired(&mut viewer).await;
    assert_eq!(paired(&mut host).await, servers);
    (host, viewer, servers)
}

async fn online(relay: &relay::TestRelay, pass: Option<String>, ids: &[&str]) -> Control {
    // The round trips vary; `a_waiting_hosts_distance_is_told_to_its_company` checks them.
    match presence(relay, pass, ids).await {
        Control::PresenceResult { online, .. } => Control::PresenceResult { online, round_trips_ms: Default::default() },
        other => other,
    }
}

async fn presence(relay: &relay::TestRelay, pass: Option<String>, ids: &[&str]) -> Control {
    next_control(&mut send(relay, Control::Presence { ids: ids.iter().map(|id| id.to_string()).collect(), pass }).await).await
}

fn found(ids: &[&str]) -> Control { Control::PresenceResult { online: ids.iter().map(|id| id.to_string()).collect(), round_trips_ms: Default::default() } }

/// The round trip to HOST as told to a device of `org`.
async fn distance(relay: &relay::TestRelay, org: u8) -> Option<u32> {
    match presence(relay, pass(org, 3, VIEWER), &[HOST]).await {
        Control::PresenceResult { round_trips_ms, .. } => round_trips_ms.get(HOST).copied(),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn a_waiting_hosts_distance_is_told_to_its_company() {
    let mock = Mock::start(Reply::State(state(&[], &[], json!({})))).await;
    let relay = relay_with(&mock, false).await;
    let mut parked = host(&relay, HOST, 1, 2).await;
    // Answers pings `delay` late, like a host that far away.
    async fn answer_after(ws: &mut Client, delay: u64) {
        for _ in 0..3 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
            assert!(matches!(ws.next().await, Some(Ok(Message::Ping(_)))));
            ws.flush().await.unwrap();
        }
    }
    assert_eq!(distance(&relay, 1).await, None, "not measured yet");
    answer_after(&mut parked, 120).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let first = distance(&relay, 1).await.unwrap();
    assert!((115..400).contains(&first), "{first}");
    assert_eq!(distance(&relay, 5).await, None, "another company learns nothing");
    assert_eq!(online(&relay, pass(5, 3, VIEWER), &[HOST]).await, found(&[]));

    // Renewing keeps it until the new registration is measured.
    parked.close(None).await.unwrap();
    wait("the host to leave", || !relay.handle.is_online(HOST)).await;
    let mut parked = host(&relay, HOST, 1, 2).await;
    assert_eq!(distance(&relay, 1).await, Some(first));
    answer_after(&mut parked, 0).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(distance(&relay, 1).await.unwrap() < 100);

    // In a session it isn't waiting, so there is nothing to choose.
    let _viewer = connect(&relay, HOST, pass(1, 3, VIEWER)).await;
    paired(&mut parked).await;
    assert_eq!(online(&relay, pass(1, 3, VIEWER), &[HOST]).await, found(&[HOST]));
    assert_eq!(distance(&relay, 1).await, None);
}

#[tokio::test]
async fn devices_without_a_good_pass_are_refused() {
    let mock = Mock::start(Reply::State(state(&[7], &[6], json!({})))).await;
    let relay = relay_with(&mock, false).await;
    mock.settle().await;
    let mut parked = host(&relay, HOST, 1, 2).await;
    for (pass, code) in [
        (None, ERROR_PASS_REQUIRED), (Some(String::new()), ERROR_PASS_INVALID), (Some("a".repeat(5000)), ERROR_PASS_INVALID),
        (Some(pass_until(1, 3, VIEWER, -121)), ERROR_PASS_INVALID), (pass(1, 7, VIEWER), ERROR_PASS_INVALID), (pass(6, 3, VIEWER), ERROR_PASS_INVALID),
    ] {
        assert_eq!(until_closed(&mut register(&relay, VIEWER, "00", pass.clone()).await).await, refusal(code), "{pass:?}");
        assert_eq!(until_closed(&mut connect(&relay, HOST, pass.clone()).await).await, refusal(code), "{pass:?}");
        assert_eq!(online(&relay, pass, &[HOST]).await, Control::Error { code: code.into() });
    }
    // Good, but for another ID.
    assert_eq!(until_closed(&mut connect(&relay, HOST, pass(1, 3, "111111111")).await).await, refusal(ERROR_PASS_INVALID));
    assert_eq!(until_closed(&mut register(&relay, VIEWER, "00", pass(1, 3, "111111111")).await).await, refusal(ERROR_PASS_INVALID));
    assert!(relay.handle.metrics_text().contains("relay_rejected_total{stage=\"pairing\",reason=\"pass_required\"}"));

    let mut viewer = connect(&relay, HOST, pass(1, 3, VIEWER)).await;
    paired(&mut viewer).await;
    paired(&mut parked).await;
    let payload = frame::wrap(Tag::Video, b"works");
    parked.send(Message::Binary(payload.clone().into())).await.unwrap();
    assert_eq!(viewer.next().await.unwrap().unwrap().into_data(), payload);
}

#[tokio::test]
async fn another_companys_host_looks_offline() {
    let mock = Mock::start(Reply::State(state(&[], &[], json!({})))).await;
    let relay = relay_with(&mock, false).await;
    let mut parked = host(&relay, HOST, 1, 2).await;
    let foreign = until_closed(&mut connect(&relay, HOST, pass(5, 3, VIEWER)).await).await;
    let offline = until_closed(&mut connect(&relay, "555555555", pass(5, 3, VIEWER)).await).await;
    assert_eq!(foreign, refusal(ERROR_PEER_UNAVAILABLE));
    assert_eq!(foreign, offline);
    assert_eq!(online(&relay, pass(5, 3, VIEWER), &[HOST, "555555555"]).await, found(&[]));
    assert_eq!(online(&relay, pass(1, 3, VIEWER), &[HOST, "555555555"]).await, found(&[HOST]));
    // Still there for its own company.
    paired(&mut connect(&relay, HOST, pass(1, 3, VIEWER)).await).await;
    paired(&mut parked).await;
}

#[tokio::test]
async fn an_id_stays_with_its_device() {
    let mock = Mock::start(Reply::State(state(&[], &[], json!({})))).await;
    let relay = relay_with(&mock, false).await;
    let mut first = host(&relay, HOST, 1, 2).await;
    for (org, dev, token) in [(1, 4, "00"), (5, 2, "00"), (1, 4, "11"), (5, 6, "11"), (1, 2, "11")] {
        assert_eq!(until_closed(&mut register(&relay, HOST, token, pass(org, dev, HOST)).await).await, refusal(ERROR_ID_TAKEN), "{org} {dev} {token}");
    }
    // Offline changes nothing while the pass could still be used.
    first.close(None).await.unwrap();
    wait("host to leave", || !relay.handle.is_online(HOST)).await;
    assert_eq!(until_closed(&mut register(&relay, HOST, "00", pass(1, 4, HOST)).await).await, refusal(ERROR_ID_TAKEN));
    // The machine was enrolled again: same token, new device, old one revoked.
    mock.set(Reply::State(state(&[2], &[], json!({}))));
    mock.settle().await;
    let _second = host(&relay, HOST, 1, 4).await;
}

#[tokio::test]
async fn a_company_gets_no_more_sessions_than_allowed() {
    let mock = Mock::start(Reply::State(state(&[], &[], limits(1, Some(1), false)))).await;
    let relay = relay_with(&mock, false).await;
    mock.settle().await;
    let first = pair(&relay, HOST, 1).await;
    let mut parked = host(&relay, "222222222", 1, 4).await;
    assert_eq!(until_closed(&mut connect(&relay, "222222222", pass(1, 5, VIEWER)).await).await, refusal(ERROR_ORG_LIMIT));
    // The limit says nothing about hosts the viewer cannot have.
    assert_eq!(until_closed(&mut connect(&relay, "555555555", pass(1, 5, VIEWER)).await).await, refusal(ERROR_PEER_UNAVAILABLE));
    let _other_company = pair(&relay, "333333333", 9).await;
    drop(first);
    wait("the first session to end", || !relay.handle.is_online(HOST)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    paired(&mut connect(&relay, "222222222", pass(1, 5, VIEWER)).await).await;
    paired(&mut parked).await;
}

#[tokio::test]
async fn usage_reaches_the_console_once_even_when_it_was_down() {
    let mock = Mock::start(Reply::State(state(&[], &[], json!({})))).await;
    let relay = relay_with(&mock, false).await;
    mock.settle().await;
    let first = mock.syncs().remove(0);
    assert_eq!((&first["version"], &first["connections"], &first["sessions"], &first["usage"]), (&json!("0.1.0"), &json!(0), &json!(0), &json!([])));

    mock.set(Reply::Raw(503, String::new()));
    mock.settle().await;
    let (mut host, mut viewer, _) = pair(&relay, HOST, 1).await;
    let payload = frame::wrap(Tag::Video, &[7; 999]);
    for _ in 0..3 {
        host.send(Message::Binary(payload.clone().into())).await.unwrap();
        viewer.next().await.unwrap().unwrap();
    }
    viewer.send(Message::Binary(payload.clone().into())).await.unwrap();
    host.next().await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(1100)).await;
    // Every attempt during the outage was the same request.
    let all = mock.syncs.lock().unwrap().clone();
    assert!(all.len() > 6 && all[all.len() - 5..].iter().all(|body| *body == all[all.len() - 1]), "{all:?}");
    assert_eq!(mock.usage(1), [0; 3]);

    mock.set(Reply::State(state(&[], &[], json!({}))));
    wait("usage", || mock.usage(1)[1] >= 1).await;
    let live = mock.syncs().pop().unwrap();
    assert_eq!((&live["connections"], &live["sessions"]), (&json!(2), &json!(1)));
    drop((host, viewer));
    wait("the session to end", || relay.handle.active_connections() == 0).await;
    mock.settle().await;
    let [sessions, seconds, bytes] = mock.usage(1);
    assert_eq!((sessions, bytes), (1, 4 * payload.len() as u64));
    assert!((1..=4).contains(&seconds), "{seconds}");
    let text = relay.handle.metrics_text();
    assert!(text.contains("relay_console_syncs_total") && text.contains("relay_console_sync_failures_total") && !text.contains(&uuid(1)), "{text}");
}

#[tokio::test]
async fn revoking_a_device_closes_its_connections_only() {
    let mock = Mock::start(Reply::State(state(&[], &[], limits(1, None, true)))).await;
    let relay = relay_with(&mock, true).await;
    mock.settle().await;
    let mut waiting = host(&relay, "222222222", 1, 4).await;
    let mut colleague = host(&relay, "333333333", 1, 6).await;
    let (mut host, mut viewer, servers) = pair(&relay, HOST, 1).await;
    assert_eq!(servers, 1);
    mock.settle().await;
    assert_eq!(mock.revoked.load(Ordering::SeqCst), 0);

    // The viewer's device, and one waiting for a viewer.
    mock.set(Reply::State(state(&[3, 4], &[], limits(1, None, true))));
    assert_eq!(close_reason(&until_closed(&mut viewer).await), ERROR_PASS_INVALID);
    until_closed(&mut host).await;
    assert_eq!(until_closed(&mut waiting).await, refusal(ERROR_PASS_INVALID));
    wait("TURN revocation", || mock.revoked.load(Ordering::SeqCst) == 1).await;
    assert!(!relay.handle.is_online("222222222"));
    assert!(relay.handle.metrics_text().contains("reason=\"revoked\"} 2"));

    // Its colleague never noticed.
    paired(&mut connect(&relay, "333333333", pass(1, 9, VIEWER)).await).await;
    paired(&mut colleague).await;
}

#[tokio::test]
async fn revoking_a_host_or_a_company_ends_its_sessions() {
    let mock = Mock::start(Reply::State(state(&[], &[], limits(1, None, true)))).await;
    let relay = relay_with(&mock, true).await;
    mock.settle().await;
    let (mut host, mut viewer, _) = pair(&relay, HOST, 1).await;
    mock.set(Reply::State(state(&[2], &[], limits(1, None, true))));
    assert_eq!(close_reason(&until_closed(&mut host).await), ERROR_PASS_INVALID);
    until_closed(&mut viewer).await;
    wait("TURN revocation", || mock.revoked.load(Ordering::SeqCst) == 1).await;

    mock.set(Reply::State(state(&[], &[], json!({}))));
    mock.settle().await;
    let mut blocked = pair(&relay, HOST, 1).await;
    let mut other = pair(&relay, "222222222", 9).await;
    mock.set(Reply::State(state(&[], &[1], json!({}))));
    until_closed(&mut blocked.0).await;
    until_closed(&mut blocked.1).await;
    let payload = frame::wrap(Tag::Video, b"still here");
    other.0.send(Message::Binary(payload.clone().into())).await.unwrap();
    assert_eq!(other.1.next().await.unwrap().unwrap().into_data(), payload);
}

#[tokio::test]
async fn revocation_during_the_turn_mint_ends_the_pairing() {
    for revoked in [2, 3] {
        let mock = Mock::start(Reply::State(state(&[], &[], limits(1, None, true)))).await;
        *mock.turn_delay.lock().unwrap() = Duration::from_secs(20);
        let relay = relay_with(&mock, true).await;
        mock.settle().await;
        let mut host = host(&relay, HOST, 1, 2).await;
        let mut viewer = connect(&relay, HOST, pass(1, 3, VIEWER)).await;
        wait("mint", || mock.mints.load(Ordering::SeqCst) == 1).await;
        mock.set(Reply::State(state(&[revoked], &[], limits(1, None, true))));
        // Well before the mint would have timed out.
        let start = Instant::now();
        let (host_saw, viewer_saw) = (until_closed(&mut host).await, until_closed(&mut viewer).await);
        assert!(start.elapsed() < Duration::from_millis(1200), "{revoked} took {:?}", start.elapsed());
        if revoked == 2 {
            assert_eq!(close_reason(&host_saw), ERROR_PASS_INVALID);
            assert_eq!(viewer_saw, refusal(ERROR_PEER_UNAVAILABLE));
        } else { assert_eq!(close_reason(&viewer_saw), ERROR_PASS_INVALID); }
        assert!(relay.handle.wait_idle(Duration::from_secs(3)).await);
        assert!(!relay.handle.is_online(HOST));
    }
}

#[tokio::test]
async fn turn_is_for_companies_that_have_it() {
    let mock = Mock::start(Reply::Raw(500, String::new())).await;
    let relay = relay_with(&mock, true).await;
    mock.settle().await;
    // Nothing heard from the console yet: serving, without TURN.
    assert_eq!(pair(&relay, "111111111", 1).await.2, 0);
    mock.set(Reply::State(state(&[], &[], limits(1, None, true))));
    mock.settle().await;
    assert_eq!(pair(&relay, "222222222", 1).await.2, 1);
    assert_eq!(pair(&relay, "333333333", 9).await.2, 0);
    mock.set(Reply::State(state(&[], &[], limits(1, None, false))));
    mock.settle().await;
    assert_eq!(pair(&relay, "444444444", 1).await.2, 0);
    assert_eq!(mock.mints.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_waiting_host_is_dropped_when_its_pass_expires() {
    let mock = Mock::start(Reply::State(state(&[], &[], json!({})))).await;
    let relay = relay_with(&mock, false).await;
    // Expired already, but for two more seconds within the clock skew.
    let mut host = register(&relay, HOST, "00", Some(pass_until(1, 2, HOST, -118))).await;
    wait("registration", || relay.handle.is_online(HOST)).await;
    let start = Instant::now();
    assert_eq!(close_reason(&until_closed(&mut host).await), "pair timeout");
    assert!(start.elapsed() < Duration::from_secs(4), "{:?}", start.elapsed());
    assert!(!relay.handle.is_online(HOST));
}

#[tokio::test]
async fn a_misbehaving_console_changes_nothing() {
    let good = Reply::State(state(&[7], &[], limits(1, None, true)));
    let mock = Mock::start(good.clone()).await;
    let relay = relay_with(&mock, true).await;
    mock.settle().await;
    let padded = format!("{}{}", state(&[], &[1], json!({})), " ".repeat(9 << 20));
    for (index, reply) in [Reply::Raw(200, "{}".into()), Reply::Raw(200, "<html>".into()), Reply::Raw(401, String::new()), Reply::Raw(201, state(&[], &[1], json!({})).to_string()), Reply::Raw(200, padded), Reply::Redirect].into_iter().enumerate() {
        mock.set(reply);
        // `settle` also checks that no redirect was followed.
        mock.settle().await;
        assert_eq!(pair(&relay, &format!("20000000{index}"), 1).await.2, 1, "reply {index}");
        assert_eq!(until_closed(&mut connect(&relay, HOST, pass(1, 7, VIEWER)).await).await, refusal(ERROR_PASS_INVALID));
    }
}

#[tokio::test]
async fn shutdown_reports_the_last_usage() {
    let mock = Mock::start(Reply::State(state(&[], &[], json!({})))).await;
    // Only the first sync and the last one.
    let relay = relay_at(&mock.base, Duration::from_secs(3600), false).await;
    wait("the first sync", || relay.handle.metrics_text().contains("relay_console_syncs_total 1")).await;
    let _session = pair(&relay, HOST, 1).await;
    relay.shutdown.send(true).unwrap();
    assert!(relay.handle.wait_idle(Duration::from_secs(5)).await);
    relay.handle.final_sync(Duration::from_secs(5)).await;
    assert_eq!(mock.syncs().len(), 2);
    assert_eq!(mock.syncs()[1]["sessions"], 0);
    assert_eq!(mock.usage(1), [1, 1, 0]);
}

#[tokio::test]
async fn shutdown_retries_the_failed_batch_and_then_sends_the_rest() {
    let mock = Mock::start(Reply::Raw(500, String::new())).await;
    let relay = relay_at(&mock.base, Duration::from_secs(3600), false).await;
    wait("the first attempt", || relay.handle.metrics_text().contains("relay_console_sync_failures_total 1")).await;
    let _session = pair(&relay, HOST, 1).await;
    relay.shutdown.send(true).unwrap();
    assert!(relay.handle.wait_idle(Duration::from_secs(5)).await);
    mock.set(Reply::State(state(&[], &[], json!({}))));
    relay.handle.final_sync(Duration::from_secs(5)).await;
    let syncs = mock.syncs();
    assert_eq!(syncs.len(), 3);
    assert_eq!(syncs[0], syncs[1]);
    assert_ne!(syncs[1]["batch"], syncs[2]["batch"]);
    assert_eq!(mock.usage(1)[0], 1);
}

#[tokio::test]
async fn an_unresponsive_console_does_not_hold_up_serving_or_shutdown() {
    let mock = Mock::start(Reply::Slow).await;
    let relay = relay_with(&mock, false).await;
    let session = pair(&relay, HOST, 1).await;
    drop(session);
    relay.shutdown.send(true).unwrap();
    assert!(relay.handle.wait_idle(Duration::from_secs(5)).await);
    let start = Instant::now();
    relay.handle.final_sync(Duration::from_millis(300)).await;
    assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
}

#[tokio::test]
async fn only_the_host_of_a_private_relay_hears_that_the_viewer_was_verified() {
    let mock = Mock::start(Reply::State(state(&[], &[], json!({})))).await;
    let private = relay_with(&mock, false).await;
    let public = relay::spawn_test_server_with(relay::Settings::default()).await;
    for (relay, verified) in [(&private, Some(true)), (&public, None)] {
        let mut host = host(relay, HOST, 1, 2).await;
        let mut viewer = connect(relay, HOST, pass(1, 3, VIEWER)).await;
        assert_eq!(paired_verified(&mut viewer).await, None);
        // Both tasks announce the viewer to the host.
        for _ in 0..2 { assert_eq!(paired_verified(&mut host).await, verified); }
    }
}

#[tokio::test]
async fn a_pass_for_connecting_does_not_register_a_host() {
    let mock = Mock::start(Reply::State(state(&[], &[], json!({})))).await;
    let relay = relay_with(&mock, false).await;
    let issued = unix_now();
    for scope in ["connect", "anything"] {
        assert_eq!(until_closed(&mut register(&relay, HOST, "00", pass_from(issued, Some(scope), 1, 2, HOST)).await).await, refusal(ERROR_PASS_INVALID), "{scope}");
    }
    let mut parked = host(&relay, HOST, 1, 2).await;
    assert_eq!(until_closed(&mut connect(&relay, HOST, pass_from(issued, Some("anything"), 1, 3, VIEWER)).await).await, refusal(ERROR_PASS_INVALID));
    let browser = pass_from(issued, Some("connect"), 1, 3, VIEWER);
    assert_eq!(online(&relay, browser.clone(), &[HOST]).await, found(&[HOST]));
    paired(&mut connect(&relay, HOST, browser).await).await;
    paired(&mut parked).await;
}

#[tokio::test]
async fn a_given_up_id_is_refused_and_its_connections_closed() {
    let mock = Mock::start(Reply::State(state(&[], &[], json!({})))).await;
    let relay = relay_with(&mock, false).await;
    let since = unix_now() - 500;
    let (old, new) = (|dev, id| pass_from(since, None, 1, dev, id), |dev, id| pass_from(since + 1, None, 1, dev, id));
    // One waiting host and one viewer in a session, both on old passes.
    let mut waiting = register(&relay, HOST, "00", old(2, HOST)).await;
    let _target = host(&relay, "222222222", 1, 4).await;
    let mut viewer = connect(&relay, "222222222", old(3, VIEWER)).await;
    paired(&mut viewer).await;
    wait("registration", || relay.handle.is_online(HOST)).await;
    mock.set(Reply::State(stale(2, HOST, since)));
    assert_eq!(until_closed(&mut waiting).await, refusal(ERROR_PASS_INVALID));
    assert_eq!(until_closed(&mut register(&relay, HOST, "00", old(2, HOST)).await).await, refusal(ERROR_PASS_INVALID));
    assert_eq!(online(&relay, old(2, HOST), &[HOST]).await, Control::Error { code: ERROR_PASS_INVALID.into() });
    mock.set(Reply::State(stale(3, VIEWER, since)));
    assert_eq!(close_reason(&until_closed(&mut viewer).await), ERROR_PASS_INVALID);
    assert_eq!(until_closed(&mut connect(&relay, HOST, old(3, VIEWER)).await).await, refusal(ERROR_PASS_INVALID));

    // A newer pass for the same ID works, and stays connected.
    mock.set(Reply::State(stale(2, HOST, since)));
    mock.settle().await;
    let mut back = register(&relay, HOST, "00", new(2, HOST)).await;
    wait("registration", || relay.handle.is_online(HOST)).await;
    mock.settle().await;
    paired(&mut connect(&relay, HOST, old(3, VIEWER)).await).await;
    paired(&mut back).await;
}

#[tokio::test]
async fn the_last_answer_outlives_a_restart() {
    let dir = std::env::temp_dir().join(format!("relay-private-state-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    let since = unix_now();
    let mut reply = stale(8, VIEWER, since);
    reply["revoked_devices"] = json!([uuid(7)]);
    reply["org_limits"] = limits(1, None, true);
    let mock = Mock::start(Reply::State(reply)).await;
    let relay = relay_from(&mock.base, TICK, true, Some(&path)).await;
    mock.settle().await;
    // Saved without waiting for the regular save or a clean shutdown.
    wait("the answer to be saved", || std::fs::read_to_string(&path).is_ok_and(|text| text.contains(&uuid(7)))).await;
    assert!(!std::fs::read_to_string(&path).unwrap().contains(TOKEN));
    drop(relay);

    // The console is down for the next one.
    mock.set(Reply::Raw(503, String::new()));
    let relay = relay_from(&mock.base, TICK, true, Some(&path)).await;
    assert_eq!(pair(&relay, HOST, 1).await.2, 1, "TURN is still on");
    for dev in [7, 8] { assert_eq!(until_closed(&mut connect(&relay, HOST, pass(1, dev, VIEWER)).await).await, refusal(ERROR_PASS_INVALID), "{dev}"); }

    // Another console's relay does not go by it.
    let other = Mock::start(Reply::Raw(503, String::new())).await;
    let relay = relay_from(&other.base, TICK, true, Some(&path)).await;
    let _parked = host(&relay, HOST, 1, 2).await;
    assert_eq!(paired(&mut connect(&relay, HOST, pass(1, 7, VIEWER)).await).await, 0);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn a_public_relay_ignores_passes() {
    let relay = relay::spawn_test_server_with(relay::Settings::default()).await;
    let mut host = register(&relay, HOST, "00", Some("nonsense".into())).await;
    wait("registration", || relay.handle.is_online(HOST)).await;
    assert_eq!(online(&relay, pass(5, 6, "111111111"), &[HOST]).await, found(&[HOST]));
    // Another company's pass, for another ID, long expired.
    let mut viewer = connect(&relay, HOST, Some(pass_until(5, 6, "111111111", -90_000))).await;
    paired(&mut viewer).await;
    paired(&mut host).await;
    assert!(!relay.handle.metrics_text().contains("console"));
    // Nothing to report, and nowhere to report it.
    relay.handle.final_sync(Duration::from_secs(5)).await;
}

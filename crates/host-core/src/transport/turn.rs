//! TURN servers the relay offers when it pairs two peers.

use super::default_agent_config;
use protocol::control::IceServer;
use std::time::Duration;
use webrtc_ice::agent::agent_config::AgentConfig;
use webrtc_ice::url::{ProtoType, SchemeType, Url};

/// TURN URLs used per session. Each one costs an allocation and more
/// connectivity checks; two leave room for a second port on networks that
/// block the first.
const MAX_TURN_URLS: usize = 2;
/// Servers and URLs per server looked at; a relay has no reason to send more.
const MAX_SERVERS: usize = 8;
const MAX_URLS_PER_SERVER: usize = 8;
const MAX_URL_LEN: usize = 256;
/// The STUN USERNAME limit (RFC 5389); also ample for a credential.
const MAX_CREDENTIAL_LEN: usize = 512;

/// How long relayed pairs wait before they can be nominated, which gives a
/// direct pair time to succeed first. The library default (2 s) leaves too
/// little of a 3 s attempt; a direct pair waits 1 s at most.
const RELAY_ACCEPTANCE_WAIT: Duration = Duration::from_millis(1_200);
/// Checks per candidate pair. The default (7, every 200 ms) gives up on a
/// pair long before an attempt extended for TURN ends.
const TURN_MAX_BINDING_REQUESTS: u16 = 25;

/// [`default_agent_config`] plus the usable TURN servers in `servers`.
/// Without any it is exactly the default.
pub fn agent_config(servers: &[IceServer]) -> AgentConfig {
    let mut config = default_agent_config();
    let turn = turn_urls(servers);
    if !turn.is_empty() {
        config.relay_acceptance_min_wait = Some(RELAY_ACCEPTANCE_WAIT);
        config.max_binding_requests = Some(TURN_MAX_BINDING_REQUESTS);
        config.urls.extend(turn);
    }
    config
}

/// Whether `config` can gather relayed candidates.
pub(super) fn is_configured(config: &AgentConfig) -> bool {
    config.urls.iter().any(|url| url.scheme == SchemeType::Turn)
}

/// The TURN URLs webrtc-ice can use. The relay is not trusted, so anything
/// malformed or oversized is skipped. Entries without credentials are too:
/// one of them would make the library ignore every other TURN server.
fn turn_urls(servers: &[IceServer]) -> Vec<Url> {
    let mut urls: Vec<Url> = Vec::new();
    for server in servers.iter().take(MAX_SERVERS) {
        let (Some(username), Some(credential)) = (&server.username, &server.credential) else { continue };
        if ![username, credential].iter().all(|text| (1..=MAX_CREDENTIAL_LEN).contains(&text.len())) {
            continue;
        }
        for raw in server.urls.iter().take(MAX_URLS_PER_SERVER) {
            let Some(mut url) = parse_turn_url(raw) else { continue };
            if urls.iter().any(|known| known.host == url.host && known.port == url.port) {
                continue;
            }
            url.username.clone_from(username);
            url.password.clone_from(credential);
            urls.push(url);
            if urls.len() == MAX_TURN_URLS {
                return urls;
            }
        }
    }
    urls
}

/// Parses a `turn:` URL over UDP, the only kind webrtc-ice implements. Its
/// TURN client is IPv4 only, so IPv6 literals are refused as well.
fn parse_turn_url(raw: &str) -> Option<Url> {
    if raw.len() > MAX_URL_LEN {
        return None;
    }
    let mut url = Url::parse_url(raw).ok()?;
    let host_ok = !url.host.is_empty() && url.host.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-_".contains(&byte));
    if url.scheme != SchemeType::Turn || url.proto != ProtoType::Udp || url.port == 0 || !host_ok {
        return None;
    }
    url.host.make_ascii_lowercase();
    Some(url)
}

#[cfg(test)]
mod tests {
    use super::super::ice::{IceSignal, IceSignaling};
    use super::super::{establish, AnyTransport, FeedbackKeys, MediaPath, ReliableChannel, RelayTransport, Transport};
    use super::*;
    use protocol::Tag;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::sync::Arc;
    use std::time::Instant;
    use tokio::io::DuplexStream;
    use tokio::sync::mpsc;
    use tokio_tungstenite::{tungstenite::protocol::Role, WebSocketStream};
    use turn::auth::{generate_auth_key, AuthHandler};
    use turn::relay::relay_static::RelayAddressGeneratorStatic;
    use turn::server::{config::{ConnConfig, ServerConfig}, Server};
    use webrtc_ice::candidate::CandidateType;

    const REALM: &str = "test";
    const USER: &str = "user";
    const PASSWORD: &str = "turn-secret";
    const DEADLINE: Duration = Duration::from_secs(3);

    fn server(urls: &[&str], username: Option<&str>, credential: Option<&str>) -> IceServer {
        IceServer {
            urls: urls.iter().map(|url| (*url).to_owned()).collect(),
            username: username.map(str::to_owned),
            credential: credential.map(str::to_owned),
        }
    }

    fn accepted(servers: &[IceServer]) -> Vec<String> {
        turn_urls(servers).iter().map(|url| format!("{}:{}", url.host, url.port)).collect()
    }

    #[test]
    fn keeps_only_turn_over_udp() {
        let long = format!("turn:{}.example.com", "a".repeat(MAX_URL_LEN));
        let urls = [
            "stun:a.example.com:3478", "turns:a.example.com:5349", "turn:a.example.com:3478?transport=tcp", "turn:", "nonsense",
            "turn://a.example.com", "turn:[::1]:3478", "turn:a.example.com:0", &long, "turn:ok.example.com",
        ];
        // More than MAX_URLS_PER_SERVER, so split them.
        let servers: Vec<_> = urls.iter().map(|url| server(&[url], Some(USER), Some(PASSWORD))).collect();
        let (first, second) = servers.split_at(5);
        assert_eq!(accepted(first), Vec::<String>::new());
        assert_eq!(accepted(second), ["ok.example.com:3478"]);
    }

    #[test]
    fn dedupes_and_limits_the_number_of_urls() {
        let servers = [server(
            &["turn:t.example.com:3478?transport=udp", "turn:T.example.com", "turn:t.example.com:443?transport=udp", "turn:t.example.com:53"],
            Some(USER), Some(PASSWORD),
        )];
        assert_eq!(accepted(&servers), ["t.example.com:3478", "t.example.com:443"]);
        let many: Vec<_> = (0..100).map(|_| server(&["bad"], Some(USER), Some(PASSWORD))).chain(servers).collect();
        assert!(accepted(&many).is_empty());
    }

    #[test]
    fn missing_credentials_only_drop_that_server() {
        let long = "x".repeat(MAX_CREDENTIAL_LEN + 1);
        let servers = [
            server(&["turn:a.example.com"], None, Some(PASSWORD)),
            server(&["turn:b.example.com"], Some(USER), None),
            server(&["turn:c.example.com"], Some(""), Some(PASSWORD)),
            server(&["turn:d.example.com"], Some(USER), Some(&long)),
            server(&["turn:e.example.com"], Some(USER), Some(PASSWORD)),
        ];
        assert_eq!(accepted(&servers), ["e.example.com:3478"]);
        let config = agent_config(&servers);
        assert!(is_configured(&config));
        assert_eq!(config.urls.len(), default_agent_config().urls.len() + 1);
        let turn = config.urls.last().unwrap();
        assert_eq!((turn.username.as_str(), turn.password.as_str()), (USER, PASSWORD));
    }

    #[test]
    fn without_turn_the_config_is_the_default() {
        for servers in [vec![], vec![server(&["turn:a.example.com"], None, None)]] {
            let config = agent_config(&servers);
            assert!(!is_configured(&config));
            assert_eq!(config.urls.len(), default_agent_config().urls.len());
            assert_eq!(config.relay_acceptance_min_wait, None);
            assert_eq!(config.max_binding_requests, None);
        }
    }

    struct Auth;

    impl AuthHandler for Auth {
        fn auth_handle(&self, username: &str, realm: &str, _: SocketAddr) -> Result<Vec<u8>, turn::Error> {
            if username == USER { Ok(generate_auth_key(USER, realm, PASSWORD)) } else { Err(turn::Error::ErrFakeErr) }
        }
    }

    /// A TURN server on loopback.
    struct TurnServer {
        server: Server,
        url: String,
    }

    impl TurnServer {
        async fn start() -> Self {
            let conn = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
            let url = format!("turn:{}?transport=udp", conn.local_addr().unwrap());
            let server = Server::new(ServerConfig {
                conn_configs: vec![ConnConfig {
                    conn,
                    relay_addr_generator: Box::new(RelayAddressGeneratorStatic {
                        relay_address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                        address: "127.0.0.1".to_owned(),
                        net: Arc::new(webrtc_util::vnet::net::Net::new(None)),
                    }),
                }],
                realm: REALM.to_owned(),
                auth_handler: Arc::new(Auth),
                channel_bind_timeout: Duration::ZERO,
                alloc_close_notify: None,
            })
            .await
            .unwrap();
            Self { server, url }
        }

        async fn allocations(&self) -> usize { self.server.get_allocations_info(None).await.unwrap().len() }

        async fn wait_for_allocations(&self, count: usize) {
            let reached = async {
                while self.allocations().await != count { tokio::time::sleep(Duration::from_millis(20)).await; }
            };
            tokio::time::timeout(Duration::from_secs(5), reached).await.unwrap_or_else(|_| panic!("never reached {count} allocations"));
        }
    }

    /// The config for `url`, on loopback and without the public STUN server.
    fn local_config(url: &str, password: &str, relay_only: bool) -> AgentConfig {
        let mut config = agent_config(&[server(&[url], Some(USER), Some(password))]);
        config.urls.retain(|url| url.scheme == SchemeType::Turn);
        config.include_loopback = true;
        if relay_only { config.candidate_types = vec![CandidateType::Relay]; }
        config
    }

    struct Channel {
        tx: mpsc::UnboundedSender<IceSignal>,
        rx: mpsc::UnboundedReceiver<IceSignal>,
    }

    fn channels() -> (Channel, Channel) {
        let (left_tx, right_rx) = mpsc::unbounded_channel();
        let (right_tx, left_rx) = mpsc::unbounded_channel();
        (Channel { tx: left_tx, rx: left_rx }, Channel { tx: right_tx, rx: right_rx })
    }

    #[async_trait::async_trait]
    impl IceSignaling for Channel {
        async fn send_local(&mut self, signal: IceSignal) {
            let _ = self.tx.send(signal);
        }

        /// A peer that finished first closes nothing: the relay socket stays up.
        async fn recv_remote(&mut self) -> Option<IceSignal> {
            match self.rx.recv().await {
                Some(signal) => Some(signal),
                None => std::future::pending().await,
            }
        }
    }

    async fn connect(controlling: bool, signaling: Channel, config: AgentConfig) -> AnyTransport<DuplexStream> {
        let (client, _server) = tokio::io::duplex(1024);
        let mut reliable = ReliableChannel::spawn(WebSocketStream::from_raw_socket(client, Role::Client, None).await);
        let fallback = RelayTransport::new(reliable.sender(), reliable.take_media_rx().unwrap());
        let feedback = FeedbackKeys::derive(b"shared", controlling);
        establish(controlling, signaling, fallback, Some(feedback), config, DEADLINE).await
    }

    async fn connect_both(host: AgentConfig, viewer: AgentConfig) -> (AnyTransport<DuplexStream>, AnyTransport<DuplexStream>) {
        let (left, right) = channels();
        tokio::join!(connect(true, left, host), connect(false, right, viewer))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn relay_only_peers_connect_through_turn_and_free_it_afterwards() {
        let turn = TurnServer::start().await;
        let started = Instant::now();
        let (host, viewer) = connect_both(local_config(&turn.url, PASSWORD, true), local_config(&turn.url, PASSWORD, true)).await;
        assert!(started.elapsed() < DEADLINE, "{:?}", started.elapsed());
        assert_eq!((host.path(), viewer.path()), (MediaPath::Turn, MediaPath::Turn));
        assert_eq!(turn.allocations().await, 2);

        let (mut host_tx, mut host_rx) = host.into_split();
        let (mut viewer_tx, mut viewer_rx) = viewer.into_split();
        // The host only measures the path while an encoder follows the rate.
        host_tx.rate_control().set_ceiling(20_000_000);
        // Full-size datagrams one way, a small message the other, long
        // enough to cover both Send indications and ChannelData.
        for round in 0..20u8 {
            let frame = vec![round; 60_000];
            host_tx.send(Tag::Video, &frame).await.unwrap();
            let received = tokio::time::timeout(Duration::from_secs(5), viewer_rx.recv()).await.unwrap();
            assert_eq!(received, Some((Tag::Video, frame)));
            viewer_tx.send(Tag::Input, &[round; 30]).await.unwrap();
            let received = tokio::time::timeout(Duration::from_secs(5), host_rx.recv()).await.unwrap();
            assert_eq!(received, Some((Tag::Input, vec![round; 30])));
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(host_tx.rtt_meter().latest(Instant::now()).is_some(), "UDP feedback measures the RTT");

        drop((host_tx, host_rx, viewer_tx, viewer_rx));
        turn.wait_for_allocations(0).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn direct_wins_over_turn() {
        let turn = TurnServer::start().await;
        let (host, viewer) = connect_both(local_config(&turn.url, PASSWORD, false), local_config(&turn.url, PASSWORD, false)).await;
        assert_eq!((host.path(), viewer.path()), (MediaPath::Direct, MediaPath::Direct));
        // Candidates the session did not need are released with it.
        drop((host, viewer));
        turn.wait_for_allocations(0).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_relayed_side_counts_as_turn_on_both() {
        let turn = TurnServer::start().await;
        let mut viewer = local_config(&turn.url, PASSWORD, false);
        viewer.urls.clear();
        let (host, viewer) = connect_both(local_config(&turn.url, PASSWORD, true), viewer).await;
        assert_eq!((host.path(), viewer.path()), (MediaPath::Turn, MediaPath::Turn));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn broken_turn_falls_back_on_the_usual_deadline() {
        let turn = TurnServer::start().await;
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let silent_url = format!("turn:{}", silent.local_addr().unwrap());
        for (url, password) in [(turn.url.as_str(), "wrong"), (silent_url.as_str(), PASSWORD)] {
            let started = Instant::now();
            let (host, viewer) = connect_both(local_config(url, password, true), local_config(url, password, true)).await;
            assert_eq!((host.path(), viewer.path()), (MediaPath::Relay, MediaPath::Relay));
            let elapsed = started.elapsed();
            assert!(elapsed < DEADLINE + Duration::from_millis(500), "{elapsed:?}");
        }
    }

    /// Forwards UDP to `server` (a `turn:` URL), each direction late by
    /// `delay`; returns the URL to use instead.
    async fn delayed(server: &str, delay: Duration) -> String {
        let server: SocketAddr = server.trim_start_matches("turn:").split('?').next().unwrap().parse().unwrap();
        let front = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let url = format!("turn:{}", front.local_addr().unwrap());
        tokio::spawn(async move {
            let mut clients = std::collections::HashMap::new();
            let mut buf = [0u8; 2_048];
            while let Ok((len, client)) = front.recv_from(&mut buf).await {
                if let std::collections::hash_map::Entry::Vacant(entry) = clients.entry(client) {
                    let back = Arc::new(tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap());
                    back.connect(server).await.unwrap();
                    entry.insert(Arc::clone(&back));
                    let front = Arc::clone(&front);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2_048];
                        while let Ok(len) = back.recv(&mut buf).await {
                            let (front, packet) = (Arc::clone(&front), buf[..len].to_vec());
                            tokio::spawn(async move {
                                tokio::time::sleep(delay).await;
                                let _ = front.send_to(&packet, client).await;
                            });
                        }
                    });
                }
                let (back, packet) = (Arc::clone(&clients[&client]), buf[..len].to_vec());
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = back.send(&packet).await;
                });
            }
        });
        url
    }

    /// With an 800 ms round trip to the server, allocating and checking
    /// takes longer than the usual deadline.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_distant_turn_server_still_connects() {
        let turn = TurnServer::start().await;
        let url = delayed(&turn.url, Duration::from_millis(400)).await;
        let started = Instant::now();
        let (host, viewer) = connect_both(local_config(&url, PASSWORD, true), local_config(&url, PASSWORD, true)).await;
        assert_eq!((host.path(), viewer.path()), (MediaPath::Turn, MediaPath::Turn));
        assert!(started.elapsed() > DEADLINE, "the extension was needed: {:?}", started.elapsed());
    }

    /// A browser viewer never signals ICE.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_without_ice_is_not_waited_for_longer() {
        let turn = TurnServer::start().await;
        let (signaling, _peer) = channels();
        let started = Instant::now();
        let host = connect(true, signaling, local_config(&turn.url, PASSWORD, true)).await;
        assert_eq!(host.path(), MediaPath::Relay);
        let elapsed = started.elapsed();
        assert!(elapsed >= DEADLINE && elapsed < DEADLINE + Duration::from_millis(500), "{elapsed:?}");
        turn.wait_for_allocations(0).await;
    }

    /// The viewer may have stopped trying while the host waited for approval.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_gave_up_is_not_waited_for() {
        let turn = TurnServer::start().await;
        let (left, right) = channels();
        assert_eq!(connect(false, right, local_config(&turn.url, PASSWORD, true)).await.path(), MediaPath::Relay);
        let started = Instant::now();
        assert_eq!(connect(true, left, local_config(&turn.url, PASSWORD, true)).await.path(), MediaPath::Relay);
        assert!(started.elapsed() < Duration::from_secs(1), "{:?}", started.elapsed());
    }

    /// The viewer drops the attempt when the host rejects the session.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_the_attempt_frees_the_allocation() {
        let turn = TurnServer::start().await;
        let (signaling, _peer) = channels();
        let attempt = tokio::spawn(connect(false, signaling, local_config(&turn.url, PASSWORD, true)));
        turn.wait_for_allocations(1).await;
        attempt.abort();
        turn.wait_for_allocations(0).await;
    }
}

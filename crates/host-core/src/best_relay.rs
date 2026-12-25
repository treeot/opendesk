//! Reaching a host through the best of a company's relays.
//!
//! A company's host waits on all of its relays, and each relay knows its
//! round trip to the host. The viewer asks every relay for the host, times
//! the answers, and uses the relay where the two round trips add up to the
//! least. The relay closest to either end alone can be a bad choice when the
//! two are far apart.

use crate::relay_client::{connect_in_time, connect_through, refused, ConnectFailure, HostConnection, Refusal, Relay};
use futures_util::{stream::FuturesUnordered, SinkExt, StreamExt};
use protocol::{control::*, frame, Tag};
use tokio::time::{timeout, timeout_at, Duration, Instant};
use tokio_tungstenite::tungstenite::Message;

/// The longest a relay gets to answer once connected.
const ANSWER_LIMIT: Duration = Duration::from_secs(4);
/// How long the other relays may still answer after one has the host. An
/// answer takes about five round trips (TCP, TLS, WebSocket, question), so a
/// relay not heard from after more than that can't beat the best total yet.
const ROUND_TRIPS_TO_ANSWER: u32 = 6;
const LEAST_WAIT: Duration = Duration::from_millis(300);
const LONGEST_WAIT: Duration = Duration::from_millis(1500);

/// A relay the host is on, and how far apart the two ends are through it.
struct Candidate<'a> {
    relay: &'a Relay,
    ours: Duration,
    /// `None` in the first moments after the host registered there.
    theirs: Option<Duration>,
}

impl Candidate<'_> {
    fn total(&self) -> Option<Duration> { Some(self.ours + self.theirs?) }

    /// Known totals first, the shortest one leading.
    fn rank(&self) -> (bool, Duration) { (self.theirs.is_none(), self.total().unwrap_or(self.ours)) }
}

/// Asks `relay` for `target`. The answer to a question on an open connection
/// takes one round trip.
async fn ask<'a>(relay: &'a Relay, target: &str) -> Result<Candidate<'a>, Refusal> {
    let failed = |message: &str| (ConnectFailure::Failed, message.to_owned());
    let mut ws = connect_in_time(&relay.url).await.map_err(|error| failed(&error))?;
    let question = Control::Presence { ids: vec![target.to_owned()], pass: relay.pass.clone() };
    let asked = Instant::now();
    ws.send(Message::Binary(frame::wrap(Tag::Control, &question.to_bytes()).into())).await.map_err(|error| failed(&error.to_string()))?;
    let answer = timeout(ANSWER_LIMIT, async {
        loop {
            match ws.next().await? {
                Ok(Message::Binary(answer)) => return Some(answer),
                Ok(Message::Close(_)) | Err(_) => return None,
                Ok(_) => {}
            }
        }
    }).await.map_err(|_| failed("relay did not answer the connection request"))?;
    let ours = asked.elapsed();
    match answer.as_deref().and_then(frame::unwrap).and_then(|(_, body)| Control::from_bytes(body)) {
        Some(Control::PresenceResult { online, round_trips_ms }) if online.iter().any(|id| id == target) => {
            Ok(Candidate { relay, ours, theirs: round_trips_ms.get(target).map(|ms| Duration::from_millis((*ms).into())) })
        }
        Some(Control::PresenceResult { .. }) => Err(refused(ERROR_PEER_UNAVAILABLE)),
        Some(Control::Error { code }) => Err(refused(&code)),
        _ => Err(failed("relay closed while connecting")),
    }
}

/// The relays that have `target`, best first, and why the others don't.
async fn candidates<'a>(relays: &[&'a Relay], target: &str) -> (Vec<Candidate<'a>>, Vec<Refusal>) {
    let started = Instant::now();
    let mut asking: FuturesUnordered<_> = relays.iter().map(|relay| ask(relay, target)).collect();
    let (mut found, mut failures) = (Vec::<Candidate>::new(), Vec::new());
    loop {
        let next = if found.is_empty() {
            asking.next().await
        } else {
            let wait = found.iter().filter_map(Candidate::total).min().map_or(LONGEST_WAIT, |best| (best * ROUND_TRIPS_TO_ANSWER).clamp(LEAST_WAIT, LONGEST_WAIT));
            let Ok(next) = timeout_at(started + wait, asking.next()).await else { break };
            next
        };
        match next {
            Some(Ok(candidate)) => found.push(candidate),
            Some(Err(failure)) => failures.push(failure),
            None => break,
        }
    }
    found.sort_by_key(Candidate::rank);
    (found, failures)
}

/// Connects to `target` through the best relay that pairs the two. Only one
/// is asked to at a time: the host takes the first viewer to arrive on any of
/// them, so asking all could leave the two ends on different relays.
pub(crate) async fn connect(relays: &[&Relay], target: &str, viewer_id: &str) -> Result<HostConnection, String> {
    let (found, mut failures) = candidates(relays, target).await;
    for candidate in found {
        match connect_through(candidate.relay, target, viewer_id).await {
            Ok(connection) => {
                log::info!("connected through {}: {} ms to this device, {} ms to the other", candidate.relay.url, candidate.ours.as_millis(), candidate.theirs.map_or("unknown".into(), |time| time.as_millis().to_string()));
                return Ok(connection);
            }
            Err(failure) => failures.push(failure),
        }
    }
    failures.sort();
    Err(failures.into_iter().next().map_or_else(|| "no relay URLs configured".into(), |(_, message)| message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{reconnect::PEER_UNAVAILABLE_MESSAGE, relay_client::connect_to_host};
    use std::sync::{Arc, Mutex};

    const HOST: &str = "111111111";
    const VIEWER: &str = "222222222";

    /// A relay `delay` ms from the viewer that says `presence` when asked for
    /// the host, and pairs a viewer or answers with an error.
    async fn relay(delay: u64, presence: Control, refuses: Option<&'static str>) -> (Relay, Arc<Mutex<Vec<&'static str>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = Relay { url: format!("ws://{}/ws", listener.local_addr().unwrap()), pass: Some("pass".into()) };
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let (log, presence) = (log.clone(), presence.clone());
                tokio::spawn(async move {
                    let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
                    let Some(Ok(Message::Binary(message))) = ws.next().await else { return };
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                    let reply = match Control::from_bytes(frame::unwrap(&message).unwrap().1).unwrap() {
                        Control::Presence { ids, pass } => {
                            assert_eq!((ids, pass.as_deref()), (vec![HOST.to_owned()], Some("pass")));
                            log.lock().unwrap().push("asked");
                            presence
                        }
                        Control::Connect { target, .. } => {
                            assert_eq!(target, HOST);
                            log.lock().unwrap().push("connect");
                            match refuses {
                                Some(code) => Control::Error { code: code.into() },
                                None => Control::Paired { session: "s1".into(), peer_role: "viewer".into(), peer_id: HOST.into(), ice_servers: Vec::new(), viewer_verified: None },
                            }
                        }
                        other => panic!("{other:?}"),
                    };
                    let _ = ws.send(Message::Binary(frame::wrap(Tag::Control, &reply.to_bytes()).into())).await;
                    while let Some(Ok(_)) = ws.next().await {}
                });
            }
        });
        (relay, seen)
    }

    /// The host is there, `theirs` ms away if that is known.
    fn has_host(theirs: Option<u32>) -> Control {
        Control::PresenceResult { online: vec![HOST.into()], round_trips_ms: theirs.map(|ms| (HOST.to_owned(), ms)).into_iter().collect() }
    }

    fn nobody() -> Control { Control::PresenceResult { online: Vec::new(), round_trips_ms: Default::default() } }

    async fn dead() -> Relay {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        Relay { url: format!("ws://{}/ws", listener.local_addr().unwrap()), pass: Some("pass".into()) }
    }

    /// Accepts connections and never says anything.
    async fn silent() -> Relay {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let mut open = Vec::new();
            while let Ok(connection) = listener.accept().await { open.push(connection); }
        });
        Relay { url, pass: Some("pass".into()) }
    }

    #[tokio::test]
    async fn the_shortest_total_wins_not_the_relay_closest_to_either_end() {
        // Close to the viewer, close to the host, and in between.
        let ((ours, a), (theirs, b), (middle, c)) = tokio::join!(relay(1, has_host(Some(400)), None), relay(300, has_host(Some(1)), None), relay(80, has_host(Some(80)), None));
        for relays in [[&ours, &theirs, &middle], [&middle, &theirs, &ours]] {
            connect_to_host(&relays.map(Clone::clone), HOST, VIEWER).await.unwrap();
        }
        assert_eq!(*c.lock().unwrap(), ["asked", "connect", "asked", "connect"]);
        assert!([a, b].iter().all(|seen| !seen.lock().unwrap().contains(&"connect")), "the others are never asked to pair");
    }

    #[tokio::test]
    async fn an_unmeasured_host_ranks_after_measured_ones() {
        let ((unmeasured, a), (measured, b)) = tokio::join!(relay(1, has_host(None), None), relay(20, has_host(Some(50)), None));
        connect_to_host(&[unmeasured.clone(), measured], HOST, VIEWER).await.unwrap();
        assert_eq!((a.lock().unwrap().len(), b.lock().unwrap().len()), (1, 2));
        connect_to_host(&[unmeasured, dead().await], HOST, VIEWER).await.unwrap();
    }

    #[tokio::test]
    async fn the_next_best_takes_over_when_the_best_fails() {
        let ((best, a), (next, b), (without, c)) = tokio::join!(relay(1, has_host(Some(1)), Some(ERROR_PEER_UNAVAILABLE)), relay(1, has_host(Some(90)), None), relay(1, nobody(), None));
        connect_to_host(&[without, next, best], HOST, VIEWER).await.unwrap();
        assert_eq!((a.lock().unwrap().len(), b.lock().unwrap().len()), (2, 2));
        assert_eq!(*c.lock().unwrap(), ["asked"], "a relay without the host is not asked again");
    }

    #[tokio::test]
    async fn a_relay_that_is_down_or_silent_hardly_holds_up_a_connection() {
        let (near, _) = relay(5, has_host(Some(10)), None).await;
        let started = Instant::now();
        connect_to_host(&[silent().await, dead().await, near], HOST, VIEWER).await.unwrap();
        assert!(started.elapsed() < Duration::from_millis(900), "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn the_most_useful_reason_is_reported() {
        let error = |code: &str| Control::Error { code: code.into() };
        let ((offline, _), (refusing, _), (busy, _), (limited, _)) = tokio::join!(
            relay(1, nobody(), None), relay(1, error(ERROR_PASS_INVALID), None), relay(1, error(ERROR_RELAY_BUSY), None), relay(1, has_host(Some(1)), Some(ERROR_ORG_LIMIT)));
        let failure = |relays: Vec<Relay>| async move { connect_to_host(&relays, HOST, VIEWER).await.map(|_| ()).unwrap_err() };
        assert_eq!(failure(vec![refusing, dead().await, offline.clone()]).await, PEER_UNAVAILABLE_MESSAGE);
        assert_ne!(failure(vec![offline.clone(), busy]).await, PEER_UNAVAILABLE_MESSAGE);
        assert!(failure(vec![offline, limited]).await.contains("plan allows"));
    }
}

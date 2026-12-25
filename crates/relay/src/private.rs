//! Private mode: the relay serves only devices holding a pass signed by its
//! management console, pairs only devices of the same company, and counts what
//! each company uses. The console's view of who is revoked and what each
//! company may do arrives through [`crate::console`].

use crate::registry::Claim;
use crate::session::ClassifyError;
use protocol::pass::{expired, Pass, PassKey, PassVerifier, Scope, Uuid, CLOCK_SKEW_SECS};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

#[derive(Clone)]
pub(crate) struct PrivateConfig {
    /// Where to sync, from [`crate::console::sync_endpoint`].
    pub(crate) endpoint: hyper::Uri,
    /// Visible ASCII.
    pub(crate) token: String,
    pub(crate) relay_id: Uuid,
    pub(crate) keys: Vec<PassKey>,
    pub(crate) interval: Duration,
}

// Written by hand to keep the token out of logs.
impl std::fmt::Debug for PrivateConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PrivateConfig").field("relay_id", &self.relay_id).finish_non_exhaustive()
    }
}

/// A 9-digit relay ID, kept as a number so that a claim stays small.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct PeerId(u32);

impl std::str::FromStr for PeerId {
    type Err = &'static str;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if !crate::session::valid_peer_id(text) { return Err("not a 9-digit ID"); }
        text.parse().map(Self).map_err(|_| "not a 9-digit ID")
    }
}

impl std::fmt::Display for PeerId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f, "{:09}", self.0) }
}

/// The console's latest word: the whole state, not a change to it. Before the
/// first sync nobody is revoked and every company has the default limits.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Policy {
    revoked_devices: HashSet<Uuid>,
    blocked_orgs: HashSet<Uuid>,
    org_limits: HashMap<Uuid, OrgLimits>,
    #[serde(with = "stale_ids")]
    stale_ids: HashMap<(Uuid, PeerId), u64>,
}

/// IDs that devices have given up. A device's passes for such an ID are
/// refused if they were issued up to `since` (unix seconds). On the wire this
/// is a list.
mod stale_ids {
    use super::{HashMap, PeerId, Uuid};
    use serde::{de::Error, Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Entry { device: Uuid, id: String, since: u64 }

    pub(super) fn serialize<S: Serializer>(ids: &HashMap<(Uuid, PeerId), u64>, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(ids.iter().map(|((device, id), since)| Entry { device: *device, id: id.to_string(), since: *since }))
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<HashMap<(Uuid, PeerId), u64>, D::Error> {
        let mut ids = HashMap::new();
        for entry in Vec::<Entry>::deserialize(deserializer)? {
            let since = ids.entry((entry.device, entry.id.parse().map_err(D::Error::custom)?)).or_insert(entry.since);
            *since = entry.since.max(*since);
        }
        Ok(ids)
    }
}

/// A company the console has not listed gets the defaults: no session limit
/// of its own, and no TURN.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct OrgLimits {
    max_sessions: Option<u64>,
    #[serde(default)]
    turn: bool,
}

impl Policy {
    fn revokes(&self, claim: &Claim) -> bool {
        self.revoked_devices.contains(&claim.dev) || self.blocked_orgs.contains(&claim.org) || self.stale_ids.get(&(claim.dev, claim.id)).is_some_and(|since| claim.iat <= *since)
    }

    fn limits(&self, org: &Uuid) -> OrgLimits { self.org_limits.get(org).copied().unwrap_or_default() }
}

/// The console's last answer as kept in the state file, with what it was an
/// answer to. After a change of console or `RELAY_ID` it no longer applies.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LastAnswer { relay_id: Uuid, endpoint: String, state: Policy }

impl LastAnswer {
    pub(crate) fn new(relay_id: Uuid, endpoint: &hyper::Uri, state: Policy) -> Self { Self { relay_id, endpoint: endpoint.to_string(), state } }

    pub(crate) fn is_for(&self, config: &PrivateConfig) -> bool { self.relay_id == config.relay_id && config.endpoint == self.endpoint.as_str() }

    pub(crate) fn into_state(self) -> Policy { self.state }
}

pub(crate) struct Private {
    verifier: PassVerifier,
    policy: watch::Sender<Policy>,
    orgs: Arc<Orgs>,
}

impl Private {
    pub(crate) fn new(config: &PrivateConfig) -> Self {
        Self { verifier: PassVerifier::new(config.relay_id, config.keys.clone()), policy: watch::Sender::new(Policy::default()), orgs: Arc::default() }
    }

    /// Who is behind `pass`, which must be for `peer_id` if one is given.
    pub(crate) fn check(&self, pass: Option<&str>, peer_id: Option<&str>) -> Result<Claim, ClassifyError> { self.open(pass, peer_id).map(|(claim, _)| claim) }

    /// Like [`Private::check`], for a device that wants to be a host.
    pub(crate) fn check_host(&self, pass: Option<&str>, peer_id: &str) -> Result<Claim, ClassifyError> {
        match self.open(pass, Some(peer_id))? {
            (claim, Scope::Any) => Ok(claim),
            (_, Scope::Connect) => Err(ClassifyError::PassInvalid),
        }
    }

    fn open(&self, pass: Option<&str>, peer_id: Option<&str>) -> Result<(Claim, Scope), ClassifyError> {
        let pass = pass.ok_or(ClassifyError::PassRequired)?;
        let Pass { org, dev, id, iat, exp, scope, .. } = self.verifier.verify(pass, peer_id, unix_now()).map_err(|error| {
            log::debug!("pass refused: {error:?}");
            ClassifyError::PassInvalid
        })?;
        let claim = Claim { org, dev, id: id.parse().map_err(|_| ClassifyError::PassInvalid)?, iat, exp };
        if self.revoked(&claim) { return Err(ClassifyError::PassInvalid); }
        Ok((claim, scope))
    }

    pub(crate) fn revoked(&self, claim: &Claim) -> bool { self.policy.borrow().revokes(claim) }

    /// Whether a waiting host with this claim may still be connected to.
    pub(crate) fn stands(&self, claim: &Claim) -> bool { !expired(claim.exp, unix_now()) && !self.revoked(claim) }

    /// Whether the device in `claim` has lost its hold on an ID, so that its
    /// token alone decides who has it. A session may outlive its pass.
    pub(crate) fn released(&self, claim: &Claim, online: bool) -> bool { self.revoked(claim) || (!online && expired(claim.exp, unix_now())) }

    pub(crate) fn offers_turn(&self, org: &Uuid) -> bool { self.policy.borrow().limits(org).turn }

    /// Room for one more session of `org`, held until dropped. `None` when
    /// the company is at its limit.
    pub(crate) fn admit(&self, org: Uuid) -> Option<OrgSession> {
        let max = self.policy.borrow().limits(&org).max_sessions;
        let mut orgs = self.orgs.lock();
        let usage = orgs.entry(org).or_insert_with(Usage::new);
        if max.is_some_and(|max| usage.held >= max) { return None; }
        usage.held += 1;
        Some(OrgSession { orgs: Arc::clone(&self.orgs), org, meter: Meter(Arc::clone(&usage.bytes)), running: false })
    }

    pub(crate) fn member(&self, claim: Claim) -> Member { Member { claim, policy: self.policy.subscribe() } }

    /// Replaces the console's state, waking every connection if it changed.
    pub(crate) fn apply(&self, policy: Policy) {
        self.policy.send_if_modified(|current| {
            let changed = *current != policy;
            if changed { *current = policy; }
            changed
        });
    }

    /// Sessions running now, across all companies.
    pub(crate) fn sessions(&self) -> u64 { self.orgs.lock().values().map(|usage| usage.running).sum() }

    /// What each company used since the last call.
    pub(crate) fn collect(&self) -> Vec<OrgUsage> { self.orgs.collect(Instant::now()) }
}

/// One connection's standing with the console.
pub(crate) struct Member { claim: Claim, policy: watch::Receiver<Policy> }

impl Member {
    /// How long until a waiting host has to come back with a new pass.
    pub(crate) fn remaining(&self) -> Duration { Duration::from_secs(self.claim.exp.saturating_add(CLOCK_SKEW_SECS).saturating_sub(unix_now())) }
}

/// Resolves once the device is revoked, its company blocked or its ID given
/// up. Never does for
/// `None`, a connection on a public relay.
pub(crate) async fn cut_off(member: Option<Member>) {
    let Some(Member { claim, mut policy }) = member else { return std::future::pending().await };
    if policy.wait_for(|policy| policy.revokes(&claim)).await.is_err() { std::future::pending::<()>().await; }
}

/// Counts bytes for a company. A plain atomic, so the forwarding path pays
/// one addition per frame.
#[derive(Clone)]
pub struct Meter(Arc<AtomicU64>);

impl Meter {
    pub(crate) fn add(&self, bytes: usize) { self.0.fetch_add(bytes as u64, Ordering::Relaxed); }
}

/// Usage of one company since the last collection, as the console wants it.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub(crate) struct OrgUsage { org: Uuid, sessions: u64, seconds: u64, bytes: u64 }

#[derive(Default)]
struct Orgs(Mutex<HashMap<Uuid, Usage>>);

struct Usage {
    /// Sessions counted against the limit, including ones still pairing.
    held: u64,
    /// Sessions both peers have joined. Only these use up time.
    running: u64,
    /// Session time up to `at`, summed over the sessions.
    time: Duration,
    at: Instant,
    started: u64,
    bytes: Arc<AtomicU64>,
}

impl Usage {
    fn new() -> Self { Self { held: 0, running: 0, time: Duration::ZERO, at: Instant::now(), started: 0, bytes: Arc::default() } }

    /// Brings `time` up to `now`. Call before `running` changes.
    fn advance(&mut self, now: Instant) {
        let sessions = u32::try_from(self.running).unwrap_or(u32::MAX);
        self.time = self.time.saturating_add(now.saturating_duration_since(self.at).saturating_mul(sessions));
        self.at = now;
    }
}

impl Orgs {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<Uuid, Usage>> { self.0.lock().expect("company usage lock poisoned") }

    fn collect(&self, now: Instant) -> Vec<OrgUsage> {
        let mut out = Vec::new();
        self.lock().retain(|org, usage| {
            usage.advance(now);
            // Checked before reading the bytes: with no other handle left,
            // nothing can be added after they are read.
            let idle = usage.held == 0 && Arc::get_mut(&mut usage.bytes).is_some();
            // The fraction of a second is kept for the next round, or rounded
            // up when there may be none.
            let seconds = usage.time.as_secs() + u64::from(idle && usage.time.subsec_nanos() > 0);
            usage.time = usage.time.saturating_sub(Duration::from_secs(seconds));
            let row = OrgUsage { org: *org, sessions: std::mem::take(&mut usage.started), seconds, bytes: usage.bytes.swap(0, Ordering::Relaxed) };
            if row.sessions > 0 || row.seconds > 0 || row.bytes > 0 { out.push(row); }
            !idle
        });
        out
    }
}

/// One session of a company. Dropping it ends the session.
pub(crate) struct OrgSession { orgs: Arc<Orgs>, org: Uuid, meter: Meter, running: bool }

impl OrgSession {
    pub(crate) fn org(&self) -> &Uuid { &self.org }

    pub(crate) fn meter(&self) -> Meter { self.meter.clone() }

    /// Starts counting, once the peers are paired.
    pub(crate) fn start(&mut self) {
        if std::mem::replace(&mut self.running, true) { return; }
        if let Some(usage) = self.orgs.lock().get_mut(&self.org) {
            usage.advance(Instant::now());
            usage.running += 1;
            usage.started += 1;
        }
    }
}

impl Drop for OrgSession {
    fn drop(&mut self) {
        if let Some(usage) = self.orgs.lock().get_mut(&self.org) {
            usage.advance(Instant::now());
            usage.held -= 1;
            if self.running { usage.running -= 1; }
        }
    }
}

fn unix_now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs()) }

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
    use ed25519_dalek::{Signer, SigningKey};

    pub(crate) fn uuid(last: u8) -> Uuid { format!("00000000-0000-4000-8000-0000000000{last:02x}").parse().unwrap() }

    pub(crate) fn private() -> Private {
        let key = PassKey::parse(&URL_SAFE_NO_PAD.encode(SigningKey::from_bytes(&[7; 32]).verifying_key())).unwrap();
        Private::new(&PrivateConfig { endpoint: hyper::Uri::from_static("http://localhost/"), token: "t".into(), relay_id: uuid(0xff), keys: vec![key], interval: Duration::from_secs(60) })
    }

    /// A pass that expires `lifetime` seconds from now.
    pub(crate) fn pass(org: u8, dev: u8, id: &str, lifetime: i64) -> String { pass_with(org, dev, id, lifetime, "") }

    /// Issued 1000 seconds ago. `extra` goes into the payload.
    fn pass_with(org: u8, dev: u8, id: &str, lifetime: i64, extra: &str) -> String {
        let now = unix_now();
        let payload = format!(r#"{{{extra}"org":"{}","dev":"{}","id":"{id}","aud":"{}","iat":{},"exp":{}}}"#, uuid(org), uuid(dev), uuid(0xff), now - 1000, now.saturating_add_signed(lifetime));
        let signed = format!("odp1.{}", URL_SAFE_NO_PAD.encode(payload));
        format!("{signed}.{}", URL_SAFE_NO_PAD.encode(SigningKey::from_bytes(&[7; 32]).sign(signed.as_bytes()).to_bytes()))
    }

    pub(crate) fn policy(json: serde_json::Value) -> Policy { serde_json::from_value(json).unwrap() }

    fn claim(org: u8, dev: u8) -> Claim { Claim { org: uuid(org), dev: uuid(dev), id: "123456789".parse().unwrap(), iat: 100, exp: unix_now() + 1000 } }

    #[test]
    fn a_pass_is_required_and_checked_against_the_revocations() {
        let private = private();
        let id = Some("123456789");
        assert_eq!(private.check(None, id), Err(ClassifyError::PassRequired));
        assert_eq!(private.check(Some("odp1.x.y"), id), Err(ClassifyError::PassInvalid));
        assert_eq!(private.check(Some(&pass(1, 2, "123456789", -200)), id), Err(ClassifyError::PassInvalid));
        let pass = pass(1, 2, "123456789", 1000);
        assert_eq!(private.check(Some(&pass), Some("987654321")), Err(ClassifyError::PassInvalid));
        assert_eq!(private.check(Some(&pass), id).unwrap().dev, uuid(2));
        for (revoked, blocked) in [(vec![uuid(2)], vec![]), (vec![], vec![uuid(1)])] {
            private.apply(policy(serde_json::json!({ "revoked_devices": revoked, "blocked_orgs": blocked, "org_limits": {}, "stale_ids": [] })));
            assert_eq!(private.check(Some(&pass), id), Err(ClassifyError::PassInvalid));
        }
        // The state is replaced, not added to.
        private.apply(Policy::default());
        assert!(private.check(Some(&pass), id).is_ok());
    }

    #[test]
    fn a_connect_pass_cannot_register() {
        let private = private();
        let id = "123456789";
        let connect = pass_with(1, 2, id, 1000, r#""use":"connect","#);
        assert!(private.check(Some(&connect), Some(id)).is_ok() && private.check(Some(&connect), None).is_ok());
        assert_eq!(private.check_host(Some(&connect), id), Err(ClassifyError::PassInvalid));
        assert!(private.check_host(Some(&pass(1, 2, id, 1000)), id).is_ok());
        let unknown = pass_with(1, 2, id, 1000, r#""use":"host","#);
        assert_eq!(private.check(Some(&unknown), Some(id)), Err(ClassifyError::PassInvalid));
    }

    #[test]
    fn passes_for_an_id_a_device_gave_up_are_refused() {
        let private = private();
        let issued = unix_now() - 1000;
        let stale = |since: &[u64]| policy(serde_json::json!({ "revoked_devices": [], "blocked_orgs": [], "org_limits": {},
            "stale_ids": since.iter().map(|since| serde_json::json!({ "device": uuid(2), "id": "012345678", "since": since })).collect::<Vec<_>>() }));
        let check = |dev, id| private.check(Some(&pass(1, dev, id, 1000)), Some(id));
        // Allow for the clock moving on between issuing and checking.
        private.apply(stale(&[issued + 60]));
        assert_eq!(check(2, "012345678"), Err(ClassifyError::PassInvalid));
        assert!(check(2, "123456789").is_ok(), "the device's new ID");
        assert!(check(3, "012345678").is_ok(), "another device that got the old ID");
        private.apply(stale(&[issued - 60]));
        assert!(check(2, "012345678").is_ok(), "issued after the device came back to the ID");
        // Whichever entry reaches further counts.
        private.apply(stale(&[issued + 60, issued - 60]));
        assert_eq!(check(2, "012345678"), Err(ClassifyError::PassInvalid));

        // Up to and including `since`.
        let mut claim = Claim { id: "012345678".parse().unwrap(), ..claim(1, 2) };
        private.apply(stale(&[100]));
        assert!(private.revoked(&claim) && private.released(&claim, true));
        claim.iat = 101;
        assert!(!private.revoked(&claim));
    }

    #[test]
    fn a_stored_answer_is_for_one_relay_and_one_console() {
        let config = PrivateConfig { endpoint: hyper::Uri::from_static("https://c.example.com/api/relay/sync"), token: "s3cret".into(), relay_id: uuid(0xff), keys: Vec::new(), interval: Duration::ZERO };
        let state = policy(serde_json::json!({ "revoked_devices": [uuid(2)], "blocked_orgs": [uuid(3)], "org_limits": { uuid(1).to_string(): { "max_sessions": 4, "turn": true } }, "stale_ids": [{ "device": uuid(5), "id": "012345678", "since": 7 }] }));
        let json = serde_json::to_string(&LastAnswer::new(config.relay_id, &config.endpoint, state.clone())).unwrap();
        assert!(!json.contains("s3cret"));
        let answer: LastAnswer = serde_json::from_str(&json).unwrap();
        assert!(answer.is_for(&config));
        assert!(answer.is_for(&PrivateConfig { token: "new".into(), ..config.clone() }));
        assert!(!answer.is_for(&PrivateConfig { relay_id: uuid(0xfe), ..config.clone() }));
        assert!(!answer.is_for(&PrivateConfig { endpoint: hyper::Uri::from_static("https://d.example.com/api/relay/sync"), ..config }));
        assert_eq!(answer.into_state(), state);
    }

    #[test]
    fn a_claim_ends_with_its_pass_unless_in_a_session() {
        let private = private();
        let mut claim = claim(1, 2);
        assert!(private.stands(&claim) && !private.released(&claim, false));
        claim.exp = unix_now() - 200;
        assert!(!private.stands(&claim));
        assert!(private.released(&claim, false) && !private.released(&claim, true));
    }

    #[test]
    fn session_limits_are_per_company() {
        let private = private();
        // No word from the console yet: no limit, and no TURN.
        drop((0..50).map(|_| private.admit(uuid(1)).unwrap()).collect::<Vec<_>>());
        assert!(!private.offers_turn(&uuid(1)));
        private.apply(policy(serde_json::json!({ "revoked_devices": [], "blocked_orgs": [], "org_limits": {
            uuid(1).to_string(): { "max_sessions": 1, "turn": true }, uuid(2).to_string(): { "max_sessions": null }, uuid(3).to_string(): { "max_sessions": 0, "turn": false },
        }, "stale_ids": [] })));
        let first = private.admit(uuid(1)).unwrap();
        assert!(private.admit(uuid(1)).is_none());
        assert!(private.admit(uuid(2)).is_some() && private.admit(uuid(3)).is_none() && private.admit(uuid(4)).is_some());
        drop(first);
        assert!(private.admit(uuid(1)).is_some());
        assert_eq!([1, 2, 3, 4].map(|org| private.offers_turn(&uuid(org))), [true, false, false, false]);
    }

    #[test]
    fn usage_is_counted_once_and_long_sessions_in_parts() {
        let private = private();
        let start = Instant::now();
        let after = |millis| start + Duration::from_millis(millis);
        let mut session = private.admit(uuid(1)).unwrap();
        assert_eq!(private.collect(), [], "a session that never paired is not usage");
        session.start();
        let mut second = private.admit(uuid(1)).unwrap();
        second.start();
        session.meter().add(100);
        assert_eq!(private.sessions(), 2);
        // Two sessions for a little over 10 s, so a little over 20 s of use.
        let row = |sessions, seconds, bytes| [OrgUsage { org: uuid(1), sessions, seconds, bytes }];
        assert_eq!(private.orgs.collect(after(10_400)), row(2, 20, 100));
        assert_eq!(private.orgs.collect(after(10_400)), []);
        // The host's side may count its last bytes after the session ended.
        let late = second.meter();
        drop((session, second));
        late.add(7);
        assert_eq!(private.orgs.collect(after(10_400)), row(0, 0, 7));
        late.add(5);
        drop(late);
        assert_eq!(private.orgs.collect(after(10_400)), row(0, 1, 5), "the last fraction of a second is rounded up");
        assert!(private.orgs.lock().is_empty(), "idle companies are forgotten");
    }

    #[tokio::test]
    async fn revocation_reaches_a_member_even_if_it_came_first() {
        let private = private();
        let waiting = tokio::spawn(cut_off(Some(private.member(claim(1, 2)))));
        let other = tokio::spawn(cut_off(Some(private.member(claim(1, 3)))));
        private.apply(policy(serde_json::json!({ "revoked_devices": [uuid(2)], "blocked_orgs": [], "org_limits": {}, "stale_ids": [] })));
        tokio::time::timeout(Duration::from_secs(2), waiting).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), cut_off(Some(private.member(claim(1, 2))))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!other.is_finished());
        other.abort();
    }

    #[test]
    fn an_incomplete_state_is_refused() {
        assert!(serde_json::from_str::<Policy>(r#"{"revoked_devices":[],"blocked_orgs":[],"org_limits":{},"stale_ids":[]}"#).is_ok());
        for body in [
            r#"{}"#, r#"{"revoked_devices":[],"blocked_orgs":[],"stale_ids":[]}"#, r#"{"revoked_devices":["x"],"blocked_orgs":[],"org_limits":{},"stale_ids":[]}"#,
            r#"{"revoked_devices":[],"blocked_orgs":[],"org_limits":{}}"#, r#"{"revoked_devices":[],"blocked_orgs":[],"org_limits":{},"stale_ids":[{"device":"00000000-0000-4000-8000-000000000001","id":"12345678","since":1}]}"#,
        ] {
            assert!(serde_json::from_str::<Policy>(body).is_err(), "{body}");
        }
    }
}

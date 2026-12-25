use crate::private::{LastAnswer, Meter, PeerId};
use crate::ratemap::RateMap;
use axum::extract::ws::CloseFrame;
use dashmap::{mapref::entry::Entry, DashMap};
use protocol::control::IceServer;
use protocol::pass::Uuid;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;
use tokio::sync::{mpsc::Sender, watch, Semaphore};

/// Most bytes queued toward one peer before the sender is backpressured. Bounds
/// per-session memory regardless of how large or how many frames are in flight,
/// unlike a frame-count channel where one slow receiver can pin frame_cap x
/// depth. Kept small so a slow receiver pushes back on the host within a frame
/// or two instead of collecting seconds of stale video here. A frame larger
/// than this (a big keyframe) waits for the whole budget and then goes alone.
pub(crate) const MAX_QUEUED_BYTES: usize = 1024 * 1024;

/// Closes a peer's byte budget when dropped. Held by the peer's writer task,
/// so once the writer ends (or is aborted) senders waiting for budget fail at
/// once instead of waiting for permits nobody will return.
pub(crate) struct CloseBudgetOnDrop(pub(crate) Arc<Semaphore>);

impl Drop for CloseBudgetOnDrop {
    fn drop(&mut self) { self.0.close(); }
}

/// A sender toward one peer, backpressured by queued bytes (not frame count).
/// Sending acquires byte permits that the peer's writer releases as it drains,
/// so a stalled or slow receiver blocks the sender instead of growing memory.
#[derive(Clone)]
pub struct Outbound {
    tx: Sender<Vec<u8>>,
    budget: Arc<Semaphore>,
}

impl Outbound {
    pub(crate) fn new(tx: Sender<Vec<u8>>, budget: Arc<Semaphore>) -> Self {
        Self { tx, budget }
    }

    /// Byte permits a frame costs, clamped so an over-cap frame still sends once
    /// the queue drains rather than deadlocking.
    pub(crate) fn permits_for(len: usize) -> usize {
        len.clamp(1, MAX_QUEUED_BYTES)
    }

    /// Queue `frame` toward the peer, waiting if the byte budget is full. `Err`
    /// means the peer is gone (receiver dropped).
    pub async fn send(&self, frame: Vec<u8>) -> Result<(), ()> {
        let cost = Self::permits_for(frame.len());
        let Ok(permit) = self.budget.clone().acquire_many_owned(cost as u32).await else { return Err(()) };
        // The permits are released by the peer's writer after it sends the frame.
        permit.forget();
        match self.tx.send(frame).await {
            Ok(()) => Ok(()),
            Err(_) => {
                // The frame never reached the queue, so give its budget back.
                self.budget.add_permits(cost);
                Err(())
            }
        }
    }

    pub(crate) fn same_channel(&self, other: &Outbound) -> bool {
        self.tx.same_channel(&other.tx)
    }

    #[cfg(test)]
    pub(crate) fn for_test(tx: Sender<Vec<u8>>) -> Self {
        Self::new(tx, Arc::new(Semaphore::new(MAX_QUEUED_BYTES)))
    }
}
pub type CloseOutbound = watch::Sender<Option<CloseFrame>>;

/// Delivered to a parked host once a viewer takes its registration: the
/// viewer's own sender, so the host can start forwarding its traffic there.
pub type PeerNotify = oneshot::Sender<PairedViewer>;

/// What the registry keeps of a waiting host: its sender, its close signal,
/// and where to announce the viewer.
pub type Parked = (Outbound, CloseOutbound, PeerNotify);

/// On a private relay, the device a pass was issued to. While the claim
/// stands, no other device can take over its ID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claim {
    pub org: Uuid,
    pub dev: Uuid,
    /// The ID the pass is for. Not stored: it is the binding's own.
    #[serde(skip)]
    pub id: PeerId,
    /// When the pass was issued, unix seconds. Files written before this was
    /// kept count as issued long ago.
    #[serde(default)]
    pub iat: u64,
    /// When the pass expires, unix seconds.
    pub exp: u64,
}

impl Claim {
    fn same_device(&self, other: &Claim) -> bool { self.org == other.org && self.dev == other.dev }
}

pub struct PairedViewer {
    pub tx: Outbound,
    pub close_tx: CloseOutbound,
    pub peer_id: String,
    /// The session's TURN servers (often none), sent once the viewer's task
    /// has queued the host's `paired`. Dropped if that task gave up.
    pub ice_rx: oneshot::Receiver<Vec<IceServer>>,
    /// On a private relay, where to count the bytes this host sends.
    pub meter: Option<Meter>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Registration {
    Accepted,
    /// The ID is leased to a different token.
    IdTaken,
    /// The right token, but it keeps displacing another live connection
    /// with the same token: two copies of one device are fighting over it.
    InUse,
    /// The binding table is at its cap and nothing in it could be evicted.
    Full,
    /// This source claimed too many new IDs recently.
    RateLimited,
}

#[derive(Clone, Debug)]
pub struct RegistryConfig {
    /// How long an ID stays bound to its token after the host was last seen,
    /// once it has successfully paired at least once.
    pub lease: Duration,
    /// How long an ID that has never paired stays bound. Short, so registering
    /// IDs and walking away cannot squat the registry for the full lease.
    pub unpaired_lease: Duration,
    pub max_bindings: usize,
    pub max_rate_entries: usize,
    pub connect_burst: u32,
    pub connect_refill: Duration,
    pub new_id_burst: u32,
    pub new_id_refill: Duration,
    /// Same-token takeovers of a live registration allowed per
    /// `takeover_window` before further ones are refused with `InUse`.
    pub takeover_limit: u32,
    pub takeover_window: Duration,
    pub state_file: Option<PathBuf>,
}

impl Default for RegistryConfig {
    fn default() -> Self {
        Self {
            lease: Duration::from_secs(30 * 24 * 3600),
            unpaired_lease: Duration::from_secs(24 * 3600),
            max_bindings: 100_000,
            max_rate_entries: 100_000,
            connect_burst: 6,
            connect_refill: Duration::from_secs(10),
            new_id_burst: 20,
            new_id_refill: Duration::from_secs(3600),
            takeover_limit: 3,
            takeover_window: Duration::from_secs(600),
            state_file: None,
        }
    }
}

#[derive(Clone)]
pub struct Registry {
    hosts: Arc<DashMap<String, RegistrationState>>,
    /// Number of entries in `hosts`, kept separately because `DashMap::len`
    /// would deadlock while a shard is held by `entry`.
    bindings: Arc<AtomicUsize>,
    connect_limits: Arc<RateMap<(IpAddr, String)>>,
    /// A global per-target connect bucket, so one actor cannot knock a specific
    /// host offline by spamming connects to it from many source addresses.
    target_connect_limits: Arc<RateMap<String>>,
    new_id_limits: Arc<RateMap<IpAddr>>,
    dirty: Arc<AtomicBool>,
    /// Serializes saves: the periodic save and the one at shutdown share a
    /// temp file, and two writers at once could leave it garbled.
    save_lock: Arc<std::sync::Mutex<()>>,
    /// The console's last answer, kept in the state file with the bindings.
    /// Always `None` on a public relay.
    answer: Arc<std::sync::Mutex<Option<LastAnswer>>>,
    config: Arc<RegistryConfig>,
}

struct RegistrationState {
    /// SHA-256 of the host token; the raw token is never stored.
    token_hash: [u8; 32],
    owner_until: Instant,
    parked: Option<Parked>,
    active: Option<Outbound>,
    takeovers: Takeovers,
    /// Whether a viewer has ever paired with this id. Until then it holds only
    /// the short unpaired lease, so squatting an id costs that, not the full one.
    ever_paired: bool,
    /// The device behind the last registration, on a private relay.
    claim: Option<Claim>,
    /// The last measured round trip to the host, on a private relay. Kept
    /// when the host renews its registration.
    round_trip: Option<Duration>,
}

/// Counts same-token registrations that replaced a live parked one. A host
/// does that once after a network change leaves a stale socket behind; two
/// machines sharing one ID and token do it over and over.
#[derive(Clone, Copy, Default)]
struct Takeovers {
    count: u32,
    since: Option<Instant>,
}

impl Takeovers {
    /// Records one takeover at `now` and says whether it is within `limit`.
    fn record(&mut self, now: Instant, limit: u32, window: Duration) -> bool {
        if self.since.is_none_or(|since| now.duration_since(since) >= window) {
            *self = Self { count: 0, since: Some(now) };
        }
        self.count = self.count.saturating_add(1);
        self.count <= limit
    }
}

impl RegistrationState {
    fn online(&self) -> bool { self.parked.is_some() || self.active.is_some() }
}

#[derive(Serialize)]
struct StateFile<'a> {
    version: u32,
    bindings: Vec<StoredBinding>,
    /// Only written by a private relay.
    #[serde(skip_serializing_if = "Option::is_none")]
    console: Option<&'a LastAnswer>,
}

/// [`StateFile`] as read back. The console's answer is parsed separately, so
/// that a bad one costs nobody their ID.
#[derive(Deserialize)]
struct SavedState { version: u32, bindings: Vec<StoredBinding>, #[serde(default)] console: Option<serde_json::Value> }

#[derive(Serialize, Deserialize)]
struct StoredBinding {
    id: String,
    token_sha256: String,
    expires_unix: u64,
    /// Files written before this field existed held only paired ids.
    #[serde(default = "stored_paired_default")]
    paired: bool,
    /// Only written by a private relay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    claim: Option<Claim>,
}

fn stored_paired_default() -> bool { true }

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SweepStats { pub bindings_removed: usize, pub buckets_removed: usize }

impl Registry {
    pub fn new(config: RegistryConfig) -> Self {
        Self {
            hosts: Arc::new(DashMap::new()),
            bindings: Arc::new(AtomicUsize::new(0)),
            connect_limits: Arc::new(RateMap::new(config.connect_burst, config.connect_refill, config.max_rate_entries)),
            target_connect_limits: Arc::new(RateMap::new(config.connect_burst, config.connect_refill, config.max_rate_entries)),
            new_id_limits: Arc::new(RateMap::new(config.new_id_burst, config.new_id_refill, config.max_rate_entries)),
            dirty: Arc::new(AtomicBool::new(false)),
            save_lock: Arc::new(std::sync::Mutex::new(())),
            answer: Arc::default(),
            config: Arc::new(config),
        }
    }

    #[cfg(test)]
    pub fn register(&self, peer_id: String, token: [u8; 32], source: IpAddr, tx: Outbound, close_tx: CloseOutbound, notify: PeerNotify) -> Registration {
        self.register_claimed(peer_id, token, source, (tx, close_tx, notify), None, |_, _| true)
    }

    /// Binds `peer_id` to `token` and parks the host. The first token to
    /// claim an ID keeps it until its lease runs out. On a private relay
    /// `claim` names the device too, and an ID claimed by a different device
    /// is refused even with the right token, unless `released(claim, online)`
    /// says that device has lost it.
    pub fn register_claimed(&self, peer_id: String, token: [u8; 32], source: IpAddr, parked: Parked, claim: Option<Claim>, released: impl FnOnce(&Claim, bool) -> bool) -> Registration {
        let now = Instant::now();
        let token_hash = hash_token(&token);
        // A new id on a full table makes room first. That has to happen
        // before `entry` below locks a shard, since eviction walks the whole
        // map. The new-id token is spent here so a rate-limited source cannot
        // make the relay scan the table.
        let mut new_id_allowed = None;
        if self.bindings.load(Ordering::Relaxed) >= self.config.max_bindings && !self.hosts.contains_key(&peer_id) {
            if !self.new_id_limits.allow(rate_key(source)) { return Registration::RateLimited; }
            new_id_allowed = Some(true);
            self.evict_unpaired();
        }
        // A fresh registration holds only the short unpaired lease; it extends
        // to the full lease once a viewer pairs (see `take`) or if this re-registers
        // an id that already paired.
        let mut state = RegistrationState { token_hash, owner_until: now + self.config.unpaired_lease, parked: Some(parked), active: None, takeovers: Takeovers::default(), ever_paired: false, claim, round_trip: None };
        let result = match self.hosts.entry(peer_id) {
            Entry::Occupied(mut existing) => {
                let same_owner = constant_time_eq(&existing.get().token_hash, &token_hash);
                let other_device = claim.is_some_and(|claim| existing.get().claim.is_some_and(|held| !held.same_device(&claim) && !released(&held, existing.get().online())));
                if other_device || (!same_owner && existing.get().owner_until > now) {
                    Registration::IdTaken
                } else if !same_owner && !self.new_id_limits.allow(rate_key(source)) {
                    Registration::RateLimited
                } else if same_owner && existing.get().parked.is_some()
                    && !existing.get_mut().takeovers.record(now, self.config.takeover_limit, self.config.takeover_window)
                {
                    // The live registration stays; the newcomer is told why.
                    Registration::InUse
                } else {
                    if same_owner {
                        state.takeovers = existing.get().takeovers;
                        state.round_trip = existing.get().round_trip;
                        // Keep the full lease for an id that already paired.
                        state.ever_paired = existing.get().ever_paired;
                        if state.ever_paired { state.owner_until = now + self.config.lease; }
                    }
                    existing.insert(state);
                    Registration::Accepted
                }
            }
            Entry::Vacant(slot) => {
                if self.bindings.load(Ordering::Relaxed) >= self.config.max_bindings {
                    Registration::Full
                } else if !new_id_allowed.unwrap_or_else(|| self.new_id_limits.allow(rate_key(source))) {
                    Registration::RateLimited
                } else {
                    slot.insert(state);
                    self.bindings.fetch_add(1, Ordering::Relaxed);
                    Registration::Accepted
                }
            }
        };
        if result == Registration::Accepted { self.dirty.store(true, Ordering::Relaxed); }
        result
    }

    pub fn take(&self, peer_id: &str) -> Option<Parked> {
        self.take_if(peer_id, |_| Ok::<_, ()>(())).ok().flatten().map(|(parked, ())| parked)
    }

    /// Takes a waiting host if `admit`, given its claim, allows it. A host
    /// that is refused stays exactly as it was. `Ok(None)` means none is waiting.
    pub fn take_if<T, E>(&self, peer_id: &str, admit: impl FnOnce(Option<&Claim>) -> Result<T, E>) -> Result<Option<(Parked, T)>, E> {
        let Some(mut entry) = self.hosts.get_mut(peer_id) else { return Ok(None) };
        if entry.parked.is_none() { return Ok(None); }
        let admitted = admit(entry.claim.as_ref())?;
        let Some(parked) = entry.parked.take() else { return Ok(None) };
        entry.active = Some(parked.0.clone());
        // A successful pairing earns the full lease from here on.
        entry.ever_paired = true;
        entry.owner_until = Instant::now() + self.config.lease;
        Ok(Some((parked, admitted)))
    }

    pub fn unregister(&self, peer_id: &str, tx: &Outbound) {
        if let Some(mut entry) = self.hosts.get_mut(peer_id) {
            let parked_matches = entry.parked.as_ref().is_some_and(|(current, _, _)| current.same_channel(tx));
            let active_matches = entry.active.as_ref().is_some_and(|current| current.same_channel(tx));
            if parked_matches || active_matches {
                entry.parked = None;
                entry.active = None;
                // Going offline must not turn the short unpaired lease into the
                // full one, or registering and disconnecting would squat an id.
                entry.owner_until = Instant::now() + if entry.ever_paired { self.config.lease } else { self.config.unpaired_lease };
                self.dirty.store(true, Ordering::Relaxed);
            }
        }
    }

    pub fn allow_connect(&self, source: IpAddr, target: &str) -> bool {
        // Per (source /64, target) so one network cannot spend many targets'
        // buckets, and a global per-target bucket so many networks cannot gang
        // up to deny one host. Both must allow the attempt.
        self.allow_connect_from(source, target) && self.allow_connect_to(target.to_owned())
    }

    /// The per-source half of [`Registry::allow_connect`].
    pub fn allow_connect_from(&self, source: IpAddr, target: &str) -> bool { self.connect_limits.allow((rate_key(source), target.to_owned())) }

    /// The per-target half of [`Registry::allow_connect`].
    pub fn allow_connect_to(&self, target: String) -> bool { self.target_connect_limits.allow(target) }

    pub fn binding_count(&self) -> usize { self.bindings.load(Ordering::Relaxed) }

    /// Whether a host for `id` is connected right now (parked or in a session).
    /// A lease kept for an offline host does not count as online.
    pub fn is_online(&self, id: &str) -> bool {
        self.hosts.get(id).is_some_and(|state| state.online())
    }

    /// Whether a host for `id` is connected and its claim passes `visible`.
    pub fn is_online_for(&self, id: &str, visible: impl FnOnce(&Claim) -> bool) -> bool {
        self.hosts.get(id).is_some_and(|state| state.online() && state.claim.as_ref().is_some_and(visible))
    }

    /// Notes how far away the host waiting on `tx` is.
    pub fn set_round_trip(&self, id: &str, tx: &Outbound, round_trip: Duration) {
        if let Some(mut state) = self.hosts.get_mut(id) {
            if state.parked.as_ref().is_some_and(|(current, _, _)| current.same_channel(tx)) { state.round_trip = Some(round_trip); }
        }
    }

    /// How far away the host for `id` is, if it is waiting for a viewer and
    /// has been measured.
    pub fn round_trip(&self, id: &str) -> Option<Duration> {
        self.hosts.get(id).filter(|state| state.parked.is_some())?.round_trip
    }

    /// Drops offline bindings whose lease has expired and rate buckets that
    /// have refilled.
    pub fn sweep(&self, now: Instant) -> SweepStats {
        let mut removed = 0;
        self.hosts.retain(|_, state| {
            let keep = state.online() || state.owner_until > now;
            if !keep { removed += 1; }
            keep
        });
        if removed > 0 {
            self.bindings.fetch_sub(removed, Ordering::Relaxed);
            self.dirty.store(true, Ordering::Relaxed);
        }
        SweepStats { bindings_removed: removed, buckets_removed: self.connect_limits.sweep(now) + self.target_connect_limits.sweep(now) + self.new_id_limits.sweep(now) }
    }

    /// Frees room in a full table by dropping the offline ids that never
    /// paired, oldest lease first. Those are the cheapest to lose: no viewer
    /// ever reached them and their owner is not connected. Paired and online
    /// ids are never evicted. Removes a small batch so a burst of new hosts on
    /// a full relay does not rescan the table for every registration.
    fn evict_unpaired(&self) -> usize {
        const BATCH: usize = 64;
        let mut candidates: Vec<(Instant, String)> = self.hosts.iter()
            .filter(|entry| !entry.online() && !entry.ever_paired)
            .map(|entry| (entry.owner_until, entry.key().clone()))
            .collect();
        if candidates.len() > BATCH {
            candidates.select_nth_unstable(BATCH - 1);
            candidates.truncate(BATCH);
        }
        let mut removed = 0;
        for (_, id) in candidates {
            // Recheck: the host may have come back since the scan.
            if self.hosts.remove_if(&id, |_, state| !state.online() && !state.ever_paired).is_some() { removed += 1; }
        }
        if removed > 0 {
            self.bindings.fetch_sub(removed, Ordering::Relaxed);
            self.dirty.store(true, Ordering::Relaxed);
            log::info!("event=registry_evict evicted_bindings={removed}");
        }
        removed
    }

    pub fn state_file(&self) -> Option<&Path> { self.config.state_file.as_deref() }

    fn answer(&self) -> std::sync::MutexGuard<'_, Option<LastAnswer>> { self.answer.lock().unwrap_or_else(std::sync::PoisonError::into_inner) }

    /// Keeps only a loaded answer that `ours` accepts, and returns it.
    pub(crate) fn restore_answer(&self, ours: impl FnOnce(&LastAnswer) -> bool) -> Option<LastAnswer> {
        let mut answer = self.answer();
        *answer = answer.take().filter(ours);
        answer.clone()
    }

    /// Replaces the answer to store. Returns whether it has to be saved.
    pub(crate) fn keep_answer(&self, latest: LastAnswer) -> bool {
        if self.state_file().is_none() { return false; }
        let mut answer = self.answer();
        if answer.as_ref() == Some(&latest) { return false; }
        *answer = Some(latest);
        self.dirty.store(true, Ordering::Relaxed);
        true
    }

    /// Writes the bindings to the state file if they changed since the last
    /// save. No-op without a state file.
    pub fn persist_if_dirty(&self) -> std::io::Result<bool> {
        let Some(path) = self.state_file() else { return Ok(false) };
        let _saving = self.save_lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.dirty.swap(false, Ordering::Relaxed) { return Ok(false); }
        let result = self.save(path);
        if result.is_err() { self.dirty.store(true, Ordering::Relaxed); }
        result.map(|()| true)
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        let now = Instant::now();
        let now_unix = unix_now();
        let bindings = self.hosts.iter().filter_map(|entry| {
            let lease = if entry.ever_paired { self.config.lease } else { self.config.unpaired_lease };
            let expires_unix = if entry.online() { now_unix + lease.as_secs() } else { now_unix + entry.owner_until.checked_duration_since(now)?.as_secs() };
            Some(StoredBinding { id: entry.key().clone(), token_sha256: hex(&entry.token_hash), expires_unix, paired: entry.ever_paired, claim: entry.claim })
        }).collect();
        let json = serde_json::to_vec(&StateFile { version: 1, bindings, console: self.answer().as_ref() }).map_err(std::io::Error::other)?;
        write_atomic(path, &json)
    }

    /// Loads bindings saved by [`Registry::persist_if_dirty`]. A missing file
    /// is not an error. Expired, malformed and over-cap entries are skipped.
    pub fn load(&self, path: &Path) -> std::io::Result<usize> {
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        let file: SavedState = serde_json::from_slice(&bytes).map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))?;
        if file.version != 1 { return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "unsupported state file version")); }
        *self.answer() = file.console.and_then(|answer| serde_json::from_value(answer).map_err(|_| log::warn!("ignoring the console's last answer in the state file: it can't be read")).ok());
        let now = Instant::now();
        let now_unix = unix_now();
        let mut loaded = 0;
        for binding in file.bindings {
            if self.bindings.load(Ordering::Relaxed) >= self.config.max_bindings { break; }
            let Some(token_hash) = crate::session::decode_token(&binding.token_sha256) else { continue };
            let Ok(id) = binding.id.parse::<PeerId>() else { continue };
            if binding.expires_unix <= now_unix { continue; }
            let lease = if binding.paired { self.config.lease } else { self.config.unpaired_lease };
            let remaining = Duration::from_secs(binding.expires_unix - now_unix).min(lease);
            if let Entry::Vacant(slot) = self.hosts.entry(binding.id) {
                slot.insert(RegistrationState { token_hash, owner_until: now + remaining, parked: None, active: None, takeovers: Takeovers::default(), ever_paired: binding.paired, claim: binding.claim.map(|claim| Claim { id, ..claim }), round_trip: None });
                self.bindings.fetch_add(1, Ordering::Relaxed);
                loaded += 1;
            }
        }
        Ok(loaded)
    }
}

impl Default for Registry {
    fn default() -> Self { Self::new(RegistryConfig::default()) }
}

/// IPv6 clients usually control a whole /64, so new-ID limits apply per /64.
/// The key per-IP rate limits bucket on: a full IPv4 address, or an IPv6 /64,
/// since a single IPv6 allocation hands out an effectively unlimited number of
/// addresses. Shared so connection, connect, and new-ID limits all resist
/// address rotation the same way.
pub(crate) fn rate_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) if v6.to_ipv4_mapped().is_none() => IpAddr::V6((u128::from(v6) & !((1u128 << 64) - 1)).into()),
        other => other,
    }
}

fn hash_token(token: &[u8; 32]) -> [u8; 32] { Sha256::digest(token).into() }

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unix_now() -> u64 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_secs()) }

/// Writes `bytes` to a sibling temp file, syncs it and renames it over `path`.
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    { use std::os::unix::fs::OpenOptionsExt; options.mode(0o600); }
    let mut file = options.open(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)
}

pub(crate) fn constant_time_eq(left: &[u8; 32], right: &[u8; 32]) -> bool {
    let mut difference = 0u8;
    for (a, b) in left.iter().zip(right.iter()) { difference |= a ^ b; }
    difference == 0
}

#[cfg(test)]
mod tests {
    use super::{Claim, Outbound, Registration, Registry, RegistryConfig};
    use crate::private::tests::uuid;
    use std::net::{IpAddr, Ipv4Addr};
    use std::time::{Duration, Instant};
    use tokio::sync::{mpsc, oneshot, watch};

    const SOURCE: IpAddr = IpAddr::V4(Ipv4Addr::new(198, 51, 100, 1));

    #[tokio::test]
    async fn a_gone_writer_fails_senders_waiting_for_budget() {
        use std::sync::Arc;
        use tokio::sync::Semaphore;
        let (tx, _rx) = mpsc::channel(8);
        let budget = Arc::new(Semaphore::new(super::MAX_QUEUED_BYTES));
        let out = Outbound::new(tx, Arc::clone(&budget));
        let guard = super::CloseBudgetOnDrop(Arc::clone(&budget));
        // Fill the budget; nobody drains it.
        out.send(vec![0; super::MAX_QUEUED_BYTES]).await.unwrap();
        let blocked = tokio::spawn(async move { out.send(vec![1; 1024]).await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!blocked.is_finished(), "waits while the writer lives");
        drop(guard);
        let result = tokio::time::timeout(Duration::from_secs(1), blocked).await.expect("fails at once").unwrap();
        assert!(result.is_err());
    }

    fn register_from(registry: &Registry, id: &str, token: [u8; 32], source: IpAddr) -> (Registration, Outbound) {
        let (tx, _rx) = mpsc::channel(1);
        let out = Outbound::for_test(tx);
        let (close_tx, _close_rx) = watch::channel(None);
        let (notify, _wait) = oneshot::channel();
        (registry.register(id.into(), token, source, out.clone(), close_tx, notify), out)
    }

    fn registration(registry: &Registry, id: &str, token: &str) -> (Registration, Outbound) {
        register_from(registry, id, token_from_byte(token), SOURCE)
    }

    fn token_from_byte(value: &str) -> [u8; 32] { [value.as_bytes().first().copied().unwrap_or(0); 32] }

    // Both leases set, so expiry tests cover a never-paired binding (which holds
    // only the unpaired lease) as well as a paired one.
    fn with_lease(lease: Duration) -> Registry { Registry::new(RegistryConfig { lease, unpaired_lease: lease, ..RegistryConfig::default() }) }

    #[test]
    fn default_lease_is_long() {
        assert!(RegistryConfig::default().lease >= Duration::from_secs(30 * 24 * 3600));
    }

    #[test]
    fn first_registration_binds_id_to_token() {
        let registry = Registry::default();
        let (result, _) = registration(&registry, "123456789", "first");
        assert_eq!(result, Registration::Accepted);
    }

    #[test]
    fn same_token_can_reregister() {
        let registry = Registry::default();
        assert_eq!(registration(&registry, "123456789", "same").0, Registration::Accepted);
        assert_eq!(registration(&registry, "123456789", "same").0, Registration::Accepted);
        assert_eq!(registry.binding_count(), 1);
    }

    #[test]
    fn different_token_cannot_replace_live_registration() {
        let registry = Registry::default();
        let (_, original_tx) = registration(&registry, "123456789", "owner");
        assert_eq!(registration(&registry, "123456789", "attacker").0, Registration::IdTaken);
        let (stored_tx, _, _) = registry.take("123456789").unwrap();
        assert!(original_tx.same_channel(&stored_tx));
    }

    #[test]
    fn ownership_lease_blocks_reclaim_until_expiry() {
        let registry = Registry::default();
        let (_, tx) = registration(&registry, "123456789", "old");
        registry.unregister("123456789", &tx);
        assert_eq!(registration(&registry, "123456789", "new").0, Registration::IdTaken);
    }

    #[test]
    fn ownership_can_be_reclaimed_after_lease_expiry() {
        let registry = with_lease(Duration::from_millis(1));
        assert_eq!(register_from(&registry, "123456789", [1; 32], SOURCE).0, Registration::Accepted);
        std::thread::sleep(Duration::from_millis(3));
        assert_eq!(register_from(&registry, "123456789", [2; 32], SOURCE).0, Registration::Accepted);
    }

    #[test]
    fn one_takeover_of_a_live_registration_is_fine() {
        // A host whose old socket is still parked after a network change.
        let registry = Registry::default();
        let (_, _stale) = registration(&registry, "123456789", "same");
        let (result, fresh) = registration(&registry, "123456789", "same");
        assert_eq!(result, Registration::Accepted);
        let (stored_tx, _, _) = registry.take("123456789").unwrap();
        assert!(fresh.same_channel(&stored_tx));
    }

    #[test]
    fn repeated_takeovers_with_one_token_are_refused_as_in_use() {
        let registry = Registry::new(RegistryConfig { takeover_limit: 2, ..RegistryConfig::default() });
        let (_, _first) = registration(&registry, "123456789", "same");
        assert_eq!(registration(&registry, "123456789", "same").0, Registration::Accepted);
        let (result, winner) = registration(&registry, "123456789", "same");
        assert_eq!(result, Registration::Accepted);
        assert_eq!(registration(&registry, "123456789", "same").0, Registration::InUse);
        assert_eq!(registration(&registry, "123456789", "same").0, Registration::InUse);
        // The live registration is left alone.
        let (stored_tx, _, _) = registry.take("123456789").unwrap();
        assert!(winner.same_channel(&stored_tx));
        // A different token is still just taken.
        assert_eq!(registration(&registry, "123456789", "other").0, Registration::IdTaken);
    }

    #[test]
    fn re_registering_after_the_old_one_closed_is_not_a_takeover() {
        let registry = Registry::new(RegistryConfig { takeover_limit: 1, ..RegistryConfig::default() });
        for _ in 0..5 {
            let (result, tx) = registration(&registry, "123456789", "same");
            assert_eq!(result, Registration::Accepted);
            registry.unregister("123456789", &tx);
        }
        // A taken (paired) registration is not live either.
        let (_, _parked) = registration(&registry, "123456789", "same");
        let _ = registry.take("123456789");
        assert_eq!(registration(&registry, "123456789", "same").0, Registration::Accepted);
    }

    #[test]
    fn takeover_count_resets_after_the_window() {
        let registry = Registry::new(RegistryConfig { takeover_limit: 1, takeover_window: Duration::from_millis(20), ..RegistryConfig::default() });
        let (_, _first) = registration(&registry, "123456789", "same");
        assert_eq!(registration(&registry, "123456789", "same").0, Registration::Accepted);
        assert_eq!(registration(&registry, "123456789", "same").0, Registration::InUse);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(registration(&registry, "123456789", "same").0, Registration::Accepted);
    }

    #[test]
    fn constant_time_compare_returns_correct_equality() {
        assert!(super::constant_time_eq(&[7; 32], &[7; 32]));
        assert!(!super::constant_time_eq(&[7; 32], &[8; 32]));
    }

    #[test]
    fn unregister_does_not_clobber_same_token_reregistration() {
        let registry = Registry::default();
        let (_, old_tx) = registration(&registry, "123456789", "same");
        let (_, new_tx) = registration(&registry, "123456789", "same");
        registry.unregister("123456789", &old_tx);
        let (stored_tx, _, _) = registry.take("123456789").unwrap();
        assert!(new_tx.same_channel(&stored_tx));
    }

    #[test]
    fn sweep_removes_only_expired_offline_bindings() {
        let registry = with_lease(Duration::from_millis(1));
        let (_, offline) = registration(&registry, "111111111", "a");
        registry.unregister("111111111", &offline);
        let (_, _parked) = registration(&registry, "222222222", "b");
        std::thread::sleep(Duration::from_millis(3));
        let stats = registry.sweep(Instant::now());
        assert_eq!(stats.bindings_removed, 1);
        assert_eq!(registry.binding_count(), 1);
        assert!(registry.take("222222222").is_some(), "online host survives the sweep");
    }

    #[test]
    fn binding_cap_rejects_new_ids_but_not_owners() {
        let registry = Registry::new(RegistryConfig { max_bindings: 1, ..RegistryConfig::default() });
        // Online, so not evictable.
        let (result, _online) = registration(&registry, "111111111", "a");
        assert_eq!(result, Registration::Accepted);
        assert_eq!(registration(&registry, "222222222", "b").0, Registration::Full);
        assert_eq!(registration(&registry, "111111111", "a").0, Registration::Accepted);
    }

    #[test]
    fn full_registry_evicts_the_oldest_offline_unpaired_id() {
        let registry = Registry::new(RegistryConfig { max_bindings: 3, ..RegistryConfig::default() });
        // Offline and never paired, oldest first.
        let (_, old) = registration(&registry, "111111111", "a");
        registry.unregister("111111111", &old);
        std::thread::sleep(Duration::from_millis(2));
        // Offline but paired once: keeps its id.
        let (_, paired) = registration(&registry, "222222222", "b");
        assert!(registry.take("222222222").is_some());
        registry.unregister("222222222", &paired);
        // Online and never paired: keeps its id.
        let (_, _online) = registration(&registry, "333333333", "c");
        assert_eq!(registry.binding_count(), 3);

        let (result, _new) = registration(&registry, "444444444", "d");
        assert_eq!(result, Registration::Accepted);
        assert_eq!(registry.binding_count(), 3);
        // The evicted id is free for anyone, the others are still owned.
        assert_eq!(registration(&registry, "222222222", "x").0, Registration::IdTaken);
        assert_eq!(registration(&registry, "333333333", "x").0, Registration::IdTaken);
        assert!(registry.is_online("333333333"));
        assert!(!registry.hosts.contains_key("111111111"));

        // Nothing evictable left: the next new id is refused.
        assert_eq!(registration(&registry, "555555555", "e").0, Registration::Full);
    }

    #[test]
    fn eviction_takes_a_batch_of_the_oldest_leases() {
        let registry = Registry::new(RegistryConfig { new_id_burst: 100, ..RegistryConfig::default() });
        for n in 0..70u32 {
            let id = format!("{:09}", 100_000_000 + n);
            let (_, tx) = registration(&registry, &id, "a");
            registry.unregister(&id, &tx);
        }
        assert_eq!(registry.evict_unpaired(), 64);
        // The six newest are left.
        let mut left: Vec<String> = registry.hosts.iter().map(|entry| entry.key().clone()).collect();
        left.sort();
        assert_eq!(left, (64..70u32).map(|n| format!("{:09}", 100_000_000 + n)).collect::<Vec<_>>());
    }

    #[test]
    fn rate_limited_source_cannot_trigger_eviction() {
        let registry = Registry::new(RegistryConfig { max_bindings: 1, new_id_burst: 1, ..RegistryConfig::default() });
        let (_, old) = registration(&registry, "111111111", "a");
        registry.unregister("111111111", &old);
        // SOURCE spent its one new-id token above.
        assert_eq!(registration(&registry, "222222222", "b").0, Registration::RateLimited);
        assert!(registry.hosts.contains_key("111111111"));
    }

    #[test]
    fn disconnecting_keeps_an_unpaired_id_on_the_short_lease() {
        let registry = Registry::new(RegistryConfig { lease: Duration::from_secs(3600), unpaired_lease: Duration::from_millis(20), ..RegistryConfig::default() });
        let (_, tx) = registration(&registry, "123456789", "a");
        registry.unregister("123456789", &tx);
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(registration(&registry, "123456789", "b").0, Registration::Accepted);
    }

    #[test]
    fn new_id_rate_limit_is_per_source() {
        let registry = Registry::new(RegistryConfig { new_id_burst: 2, ..RegistryConfig::default() });
        assert_eq!(registration(&registry, "111111111", "a").0, Registration::Accepted);
        assert_eq!(registration(&registry, "222222222", "a").0, Registration::Accepted);
        assert_eq!(registration(&registry, "333333333", "a").0, Registration::RateLimited);
        // Re-registering an owned ID costs nothing.
        assert_eq!(registration(&registry, "111111111", "a").0, Registration::Accepted);
        let other = IpAddr::V4(Ipv4Addr::new(203, 0, 113, 5));
        assert_eq!(register_from(&registry, "333333333", [b'a'; 32], other).0, Registration::Accepted);
        // Addresses in one IPv6 /64 share a bucket.
        let v6 = |last: u16| IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 1, 0, 0, 0, last));
        assert_eq!(register_from(&registry, "444444444", [1; 32], v6(1)).0, Registration::Accepted);
        assert_eq!(register_from(&registry, "555555555", [1; 32], v6(2)).0, Registration::Accepted);
        assert_eq!(register_from(&registry, "666666666", [1; 32], v6(3)).0, Registration::RateLimited);
    }

    #[test]
    fn connect_limit_map_is_capped() {
        let registry = Registry::new(RegistryConfig { max_rate_entries: 1, ..RegistryConfig::default() });
        assert!(registry.allow_connect(SOURCE, "111111111"));
        assert!(!registry.allow_connect(SOURCE, "222222222"));
    }

    #[test]
    fn unpaired_id_holds_only_the_short_lease() {
        let registry = Registry::new(RegistryConfig { lease: Duration::from_secs(3600), unpaired_lease: Duration::from_millis(20), ..RegistryConfig::default() });
        assert_eq!(registration(&registry, "123456789", "a").0, Registration::Accepted);
        // A different token is refused while the short unpaired lease still holds.
        assert_eq!(registration(&registry, "123456789", "b").0, Registration::IdTaken);
        std::thread::sleep(Duration::from_millis(30));
        // Once it lapses, a never-paired id is free for a new owner.
        assert_eq!(registration(&registry, "123456789", "b").0, Registration::Accepted);
    }

    #[test]
    fn pairing_extends_to_the_full_lease() {
        let registry = Registry::new(RegistryConfig { lease: Duration::from_secs(3600), unpaired_lease: Duration::from_millis(20), ..RegistryConfig::default() });
        registration(&registry, "123456789", "a");
        assert!(registry.take("123456789").is_some());
        std::thread::sleep(Duration::from_millis(30));
        // Having paired, it keeps the full lease past the unpaired window.
        assert_eq!(registration(&registry, "123456789", "b").0, Registration::IdTaken);
    }

    #[test]
    fn connect_limit_has_a_per_target_bucket_across_sources() {
        // A global per-target bucket (burst 2) blocks a host knockout even when
        // the attacker connects from a different source address each time.
        let registry = Registry::new(RegistryConfig { connect_burst: 2, max_rate_entries: 10_000, ..RegistryConfig::default() });
        let source = |n: u8| IpAddr::V4(Ipv4Addr::new(203, 0, 113, n));
        assert!(registry.allow_connect(source(1), "123456789"));
        assert!(registry.allow_connect(source(2), "123456789"));
        // Third attempt to the same target from a fresh source is denied by the
        // target bucket, not the per-source one.
        assert!(!registry.allow_connect(source(3), "123456789"));
        // A different target is unaffected.
        assert!(registry.allow_connect(source(3), "999999999"));
    }

    #[test]
    fn connect_limit_is_shared_within_an_ipv6_64() {
        // Two addresses in one /64 share the per-(source, target) bucket.
        let registry = Registry::new(RegistryConfig { connect_burst: 2, max_rate_entries: 10_000, ..RegistryConfig::default() });
        let v6 = |last: u16| IpAddr::V6(std::net::Ipv6Addr::new(0x2001, 0xdb8, 0, 1, 0, 0, 0, last));
        assert!(registry.allow_connect(v6(1), "123456789"));
        assert!(registry.allow_connect(v6(2), "123456789"));
        assert!(!registry.allow_connect(v6(3), "123456789"));
    }

    #[test]
    fn bindings_survive_a_restart_via_state_file() {
        let dir = std::env::temp_dir().join(format!("relay-state-{}-{:?}", std::process::id(), std::thread::current().id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let config = RegistryConfig { state_file: Some(path.clone()), ..RegistryConfig::default() };
        let registry = Registry::new(config.clone());
        let (_, tx) = registration(&registry, "123456789", "owner");
        registry.unregister("123456789", &tx);
        assert!(registry.persist_if_dirty().unwrap());
        assert!(!registry.persist_if_dirty().unwrap(), "clean registry is not rewritten");
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&super::hex(&token_from_byte("owner"))), "raw token must not be stored");

        let restarted = Registry::new(config);
        assert_eq!(restarted.load(&path).unwrap(), 1);
        assert_eq!(registration(&restarted, "123456789", "squatter").0, Registration::IdTaken);
        assert_eq!(registration(&restarted, "123456789", "owner").0, Registration::Accepted);
        // A never-paired id comes back as never-paired, so it stays evictable.
        assert!(!restarted.hosts.get("123456789").unwrap().ever_paired);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn claim(org: u8, dev: u8) -> Claim { Claim { org: uuid(org), dev: uuid(dev), id: "123456789".parse().unwrap(), iat: 5, exp: 1 } }

    fn register_as(registry: &Registry, token: &str, claim: Option<Claim>, released: bool) -> (Registration, Outbound) {
        let (tx, _rx) = mpsc::channel(1);
        let out = Outbound::for_test(tx);
        let parked = (out.clone(), watch::channel(None).0, oneshot::channel().0);
        (registry.register_claimed("123456789".into(), token_from_byte(token), SOURCE, parked, claim, |_, _| released), out)
    }

    #[test]
    fn a_claimed_id_needs_the_same_device_and_token() {
        // Lapses at once, so that only the claim protects the live host.
        let registry = with_lease(Duration::ZERO);
        assert_eq!(register_as(&registry, "a", Some(claim(1, 2)), false).0, Registration::Accepted);
        for other in [claim(1, 3), claim(4, 2)] {
            for token in ["a", "b"] { assert_eq!(register_as(&registry, token, Some(other), false).0, Registration::IdTaken); }
        }
        let renewed = Claim { exp: 2, ..claim(1, 2) };
        let (result, host) = register_as(&registry, "a", Some(renewed), false);
        assert_eq!(result, Registration::Accepted);
        assert_eq!(registry.hosts.get("123456789").unwrap().claim, Some(renewed));
        assert!(host.same_channel(&registry.take("123456789").unwrap().0));
    }

    #[test]
    fn a_released_claim_leaves_the_token_rule() {
        let registry = Registry::default();
        assert_eq!(register_as(&registry, "a", Some(claim(1, 2)), false).0, Registration::Accepted);
        assert_eq!(register_as(&registry, "b", Some(claim(1, 2)), true).0, Registration::IdTaken);
        assert_eq!(register_as(&registry, "b", Some(claim(1, 3)), true).0, Registration::IdTaken);
        assert_eq!(register_as(&registry, "a", Some(claim(4, 3)), true).0, Registration::Accepted);
        // Without a claim (public mode) only the token counts.
        assert_eq!(register_as(&registry, "a", None, false).0, Registration::Accepted);
    }

    #[test]
    fn a_refused_take_changes_nothing() {
        let registry = Registry::default();
        assert_eq!(register_as(&registry, "a", Some(claim(1, 2)), false).0, Registration::Accepted);
        let before = registry.hosts.get("123456789").unwrap().owner_until;
        assert_eq!(registry.take_if("123456789", |held| { assert_eq!(held, Some(&claim(1, 2))); Err::<(), _>("no") }).err(), Some("no"));
        {
            let entry = registry.hosts.get("123456789").unwrap();
            assert!(entry.parked.is_some() && entry.active.is_none() && !entry.ever_paired && entry.owner_until == before);
        }
        assert!(matches!(registry.take_if("123456789", |_| Ok::<_, ()>(5)), Ok(Some((_, 5)))));
        // Now in a session, so nobody is waiting and nobody is asked.
        assert!(matches!(registry.take_if("123456789", |_| -> Result<(), ()> { panic!("asked") }), Ok(None)));
    }

    #[test]
    fn claims_survive_a_restart_and_public_files_have_none() {
        let dir = std::env::temp_dir().join(format!("relay-claims-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let config = RegistryConfig { state_file: Some(path.clone()), ..RegistryConfig::default() };
        for held in [None, Some(claim(1, 2))] {
            let registry = Registry::new(config.clone());
            register_as(&registry, "a", held, false);
            assert!(registry.persist_if_dirty().unwrap());
            assert_eq!(std::fs::read_to_string(&path).unwrap().contains("claim"), held.is_some());
            let restarted = Registry::new(config.clone());
            assert_eq!(restarted.load(&path).unwrap(), 1);
            assert_eq!(restarted.hosts.get("123456789").unwrap().claim, held);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn load_skips_expired_and_malformed_bindings() {
        let dir = std::env::temp_dir().join(format!("relay-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let good = "ab".repeat(32);
        std::fs::write(&path, format!(r#"{{"version":1,"bindings":[
            {{"id":"111111111","token_sha256":"{good}","expires_unix":1}},
            {{"id":"bad","token_sha256":"{good}","expires_unix":99999999999}},
            {{"id":"222222222","token_sha256":"zz","expires_unix":99999999999}},
            {{"id":"333333333","token_sha256":"{good}","expires_unix":99999999999}}]}}"#)).unwrap();
        let registry = Registry::default();
        assert_eq!(registry.load(&path).unwrap(), 1);
        assert_eq!(registry.binding_count(), 1);
        assert_eq!(registry.load(&dir.join("missing.json")).unwrap(), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_stored_claim_without_an_issue_time_still_loads() {
        let dir = std::env::temp_dir().join(format!("relay-old-claim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        std::fs::write(&path, format!(r#"{{"version":1,"bindings":[{{"id":"333333333","token_sha256":"{}","expires_unix":99999999999,"paired":true,"claim":{{"org":"{}","dev":"{}","exp":9}}}}]}}"#, "ab".repeat(32), uuid(1), uuid(2))).unwrap();
        let registry = Registry::default();
        assert_eq!(registry.load(&path).unwrap(), 1);
        assert_eq!(registry.hosts.get("333333333").unwrap().claim, Some(Claim { org: uuid(1), dev: uuid(2), id: "333333333".parse().unwrap(), iat: 0, exp: 9 }));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_consoles_answer_shares_the_file_without_risking_the_ids() {
        use crate::private::{tests::policy, LastAnswer};
        let dir = std::env::temp_dir().join(format!("relay-answer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("state.json");
        let config = RegistryConfig { state_file: Some(path.clone()), ..RegistryConfig::default() };
        let answer = |revoked: u8| LastAnswer::new(uuid(9), &hyper::Uri::from_static("https://c.example.com/x"), policy(serde_json::json!({ "revoked_devices": [uuid(revoked)], "blocked_orgs": [], "org_limits": {}, "stale_ids": [] })));
        let registry = Registry::new(config.clone());
        registration(&registry, "123456789", "a");
        assert!(registry.persist_if_dirty().unwrap());
        // Exactly the fields a public relay has always written.
        let public: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(public.as_object().unwrap().keys().collect::<Vec<_>>(), ["bindings", "version"]);
        assert_eq!(public["bindings"][0].as_object().unwrap().keys().collect::<Vec<_>>(), ["expires_unix", "id", "paired", "token_sha256"]);

        assert!(registry.keep_answer(answer(1)) && !registry.keep_answer(answer(1)) && registry.keep_answer(answer(2)));
        assert!(registry.persist_if_dirty().unwrap());
        let restarted = Registry::new(config.clone());
        assert_eq!(restarted.load(&path).unwrap(), 1);
        assert_eq!(restarted.restore_answer(|_| true), Some(answer(2)));
        // A save before the next sync keeps it.
        registration(&restarted, "222222222", "b");
        assert!(restarted.persist_if_dirty().unwrap());
        let restarted = Registry::new(config.clone());
        assert_eq!(restarted.load(&path).unwrap(), 2);
        // Somebody else's is dropped, now and from the next save.
        assert_eq!(restarted.restore_answer(|_| false), None);
        assert_eq!(restarted.restore_answer(|_| true), None);

        for corrupt in ["7", "{}", r#""x""#, "[]", r#"{"relay_id":"x"}"#] {
            let mut file: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            file["console"] = serde_json::from_str(corrupt).unwrap();
            std::fs::write(&path, file.to_string()).unwrap();
            let registry = Registry::new(config.clone());
            assert_eq!(registry.load(&path).unwrap(), 2, "{corrupt}");
            assert_eq!(registry.restore_answer(|_| true), None);
            assert_eq!(registration(&registry, "123456789", "squatter").0, Registration::IdTaken);
        }
        // Without a state file there is nothing to keep it for.
        assert!(!Registry::default().keep_answer(answer(1)));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

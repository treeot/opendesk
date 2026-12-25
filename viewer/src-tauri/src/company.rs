//! Company (managed) mode: this device joined a company through its console
//! and follows the company's settings.
//!
//! The company's settings are an overlay. The user's own `config.json`
//! settings are never overwritten, so leaving brings them all back. Code that
//! needs a setting the company may decide asks [`CompanyStore`] for the
//! effective one.
//!
//! Failing closed: whether this device is managed is recorded twice, by the
//! `company` marker in `config.json` and by `company.json`, and either one is
//! enough. When the synced settings themselves are missing or damaged, or
//! were never received, the device is *locked*: it refuses every incoming
//! connection until a sync succeeds, instead of using looser settings. A
//! console that can't be reached changes nothing: the last synced settings
//! stay in force for as long as it takes.
//!
//! These files belong to the user who joined, so none of this holds against
//! that user: editing or deleting them undoes any setting here, including the
//! one against leaving. The company's own controls are the console, which can
//! remove a device, and its relays, which stop serving it. The Windows
//! sign-in service keeps its copy where only administrators can change it.

pub(crate) mod audit_queue;
pub(crate) mod client;
#[cfg(test)]
pub(crate) mod mock;
pub(crate) mod sync;

use crate::config::{backup_corrupt_file, validate_relay_url, write_atomic};
use client::{clean_text, ConsoleError};
use host_core::{
    policy::{valid_id, AccessRules, Admission, AllowMode, HoursSchedule, LocalTime, Refusal, MAX_IDLE_MINUTES},
    relay_client::Relay,
};
use serde::{Deserialize, Deserializer, Serialize};
use std::{
    collections::HashMap,
    fs, io,
    path::{Path, PathBuf},
};

pub(crate) const FILE: &str = "company.json";
const MAX_NAME_CHARS: usize = 100;
const MAX_RELAYS: usize = 32;
const MAX_PEOPLE: usize = 10_000;
const MAX_PASS_LEN: usize = 1024;
/// Passes live a day; one that claims longer is not trusted for longer.
const MAX_PASS_SECONDS: u64 = 2 * 24 * 3600;
/// Saved passes are replaced once newer ones last this much longer. The
/// keyring needn't be written on every sync.
const SAVE_PASSES_EVERY: u64 = 6 * 3600;
const MIN_SYNC_SECONDS: u64 = 30;
const MAX_SYNC_SECONDS: u64 = 3600;

/// Kept in `config.json` so losing `company.json` doesn't unmanage a device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompanyMarker {
    pub console_url: String,
    pub org_name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Viewers {
    Anyone,
    Company,
}

/// `null` is fine, a missing field is not: the console always sends the
/// whole policy, and guessing at a missing part could loosen it.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(deserializer: D) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

/// The company's settings for this device. `None` leaves it to the user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Policy {
    pub(crate) viewers: Viewers,
    pub(crate) skip_prompt: bool,
    #[serde(deserialize_with = "nullable")]
    pub(crate) allow_control: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub(crate) allow_files: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub(crate) allow_clipboard: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub(crate) allow_audio: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub(crate) allow_forwarding: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub(crate) record_sessions: Option<bool>,
    #[serde(deserialize_with = "nullable")]
    pub(crate) idle_timeout_minutes: Option<u32>,
    #[serde(deserialize_with = "nullable")]
    pub(crate) allowed_hours: Option<HoursSchedule>,
    pub(crate) prevent_leave: bool,
}

/// Every viewer permission the policy can turn off, by the name
/// `ViewerPermissions::flag` uses.
pub(crate) const CAPABILITIES: [&str; 5] = ["control", "files", "clipboard", "audio", "forwarding"];

impl Policy {
    fn allows(&self, capability: &str) -> bool {
        let rule = match capability {
            "control" => self.allow_control,
            "files" => self.allow_files,
            "clipboard" => self.allow_clipboard,
            "audio" => self.allow_audio,
            "forwarding" => self.allow_forwarding,
            _ => Some(false),
        };
        rule != Some(false)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CompanyRelay {
    pub(crate) url: String,
    pub(crate) region: String,
}

/// A viewer the company lets connect to this device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CompanyViewer {
    pub(crate) peer_id: String,
    #[serde(default)]
    pub(crate) label: String,
}

/// A device this one may connect to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DirectoryEntry {
    pub(crate) peer_id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) group: String,
    #[serde(default)]
    pub(crate) os: String,
    #[serde(default)]
    pub(crate) online: bool,
}

/// The last good sync. Holds nothing secret: passes are kept apart from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Synced {
    device_name: String,
    group: String,
    plan_active: bool,
    policy: Policy,
    relays: Vec<CompanyRelay>,
    allowed_viewers: Vec<CompanyViewer>,
    directory: Vec<DirectoryEntry>,
    sync_seconds: u64,
    /// Unix seconds.
    at: u64,
}

/// The console's sync answer before it is checked.
#[derive(Deserialize)]
struct SyncReply {
    org_name: String,
    device_name: String,
    group: String,
    plan_active: bool,
    policy: Policy,
    relays: Vec<RelayReply>,
    allowed_viewers: Vec<CompanyViewer>,
    directory: Vec<serde_json::Value>,
    sync_seconds: u64,
}

#[derive(Deserialize)]
struct RelayReply {
    url: String,
    #[serde(default)]
    region: String,
    pass: String,
}

/// A relay pass and when it stops working by this computer's clock, which
/// may be wrong but is wrong the same way until then. `None` when the pass
/// doesn't say: it is only good until this app closes.
#[derive(Clone, Serialize, Deserialize)]
struct Pass {
    text: String,
    until: Option<u64>,
}

impl Pass {
    fn received(text: String, now: u64) -> Self {
        #[derive(Deserialize)]
        struct Times { iat: u64, exp: u64 }
        let times = text.split('.').nth(1)
            .and_then(|payload| base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, payload).ok())
            .and_then(|payload| serde_json::from_slice::<Times>(&payload).ok());
        let until = times.and_then(|times| times.exp.checked_sub(times.iat)).map(|life| now + life.min(MAX_PASS_SECONDS));
        Self { text, until }
    }
}

/// Relay URL to the pass issued for it, all for `peer_id`.
#[derive(Clone, Default, Serialize, Deserialize)]
struct Passes {
    peer_id: String,
    /// Unix seconds.
    received_at: u64,
    by_url: HashMap<String, Pass>,
}

impl Passes {
    /// The earliest time one of them stops working; `None` if one doesn't say.
    fn good_until(&self) -> Option<u64> {
        self.by_url.values().map(|pass| pass.until).min()?
    }
}

/// A checked sync answer, ready to apply.
pub(crate) struct SyncUpdate {
    org_name: String,
    synced: Synced,
    passes: Passes,
}

fn check_policy(policy: &Policy) -> Result<(), String> {
    if policy.idle_timeout_minutes.is_some_and(|minutes| minutes > MAX_IDLE_MINUTES) {
        return Err("idle timeout out of range".into());
    }
    policy.allowed_hours.as_ref().map_or(Ok(()), HoursSchedule::validate)
}

fn valid_pass(pass: &str) -> bool {
    pass.len() <= MAX_PASS_LEN && pass.starts_with("odp1.") && pass.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

pub(crate) fn check_relay_url(url: &str) -> Result<(), String> {
    if url.len() > 512 || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("bad relay address".into());
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| "bad relay address")?;
    if parsed.host_str().is_none() || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("bad relay address".into());
    }
    validate_relay_url(url)
}

/// Check a sync answer to `peer_id`. A bad policy or relay refuses the whole
/// answer, so half a policy never applies and a broken relay entry can't send
/// this device back to public relays. Viewers and devices with a bad ID are
/// left out: that only allows less, and one odd device can't hold up
/// everyone's settings.
pub(crate) fn parse_sync(bytes: &[u8], peer_id: &str, now: u64) -> Result<SyncUpdate, ConsoleError> {
    let refuse = |reason: String| {
        log::warn!("refused the company console's sync answer: {reason}");
        ConsoleError::Invalid("The company console sent settings OpenDesk doesn't understand. Update OpenDesk.".into())
    };
    // Only the position of a parse error: the text could hold a pass.
    let reply: SyncReply = serde_json::from_slice(bytes).map_err(|error| refuse(format!("{:?} error at line {} column {}", error.classify(), error.line(), error.column())))?;
    check_policy(&reply.policy).map_err(refuse)?;
    if reply.relays.len() > MAX_RELAYS {
        return Err(refuse("too many relays".into()));
    }
    let mut relays: Vec<CompanyRelay> = Vec::new();
    let mut by_url = HashMap::new();
    for relay in reply.relays {
        check_relay_url(&relay.url).map_err(refuse)?;
        if !valid_pass(&relay.pass) {
            return Err(refuse("bad relay pass".into()));
        }
        if by_url.insert(relay.url.clone(), Pass::received(relay.pass, now)).is_none() {
            relays.push(CompanyRelay { url: relay.url, region: clean_text(&relay.region, MAX_NAME_CHARS) });
        }
    }
    let allowed_viewers = reply.allowed_viewers.into_iter().filter(|viewer| valid_id(&viewer.peer_id)).take(MAX_PEOPLE)
        .map(|viewer| CompanyViewer { label: clean_text(&viewer.label, MAX_NAME_CHARS), ..viewer }).collect();
    let directory = reply.directory.into_iter()
        .filter_map(|entry| serde_json::from_value::<DirectoryEntry>(entry).ok())
        .filter(|entry| valid_id(&entry.peer_id) && entry.peer_id != peer_id)
        .take(MAX_PEOPLE)
        .map(|entry| DirectoryEntry { name: clean_text(&entry.name, MAX_NAME_CHARS), group: clean_text(&entry.group, MAX_NAME_CHARS), os: clean_text(&entry.os, 16), ..entry })
        .collect();
    Ok(SyncUpdate {
        org_name: company_name(&reply.org_name),
        synced: Synced {
            device_name: clean_text(&reply.device_name, MAX_NAME_CHARS),
            group: clean_text(&reply.group, MAX_NAME_CHARS),
            plan_active: reply.plan_active,
            policy: reply.policy,
            relays,
            allowed_viewers,
            directory,
            sync_seconds: reply.sync_seconds.clamp(MIN_SYNC_SECONDS, MAX_SYNC_SECONDS),
            at: now,
        },
        passes: Passes { peer_id: peer_id.to_owned(), received_at: now, by_url },
    })
}

fn company_name(name: &str) -> String {
    let name = clean_text(name, MAX_NAME_CHARS);
    if name.is_empty() { "your company".into() } else { name }
}

/// What `company.json` holds.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct Enrollment {
    console_url: String,
    org_name: String,
    /// `None` until the first sync, or after the cache was damaged.
    synced: Option<Synced>,
}

/// Read and check what `company.json` holds.
fn read_saved(bytes: &[u8]) -> Result<Enrollment, String> {
    let enrollment = serde_json::from_slice::<Enrollment>(bytes).map_err(|error| error.to_string())?;
    if let Some(synced) = &enrollment.synced {
        check_policy(&synced.policy)?;
        synced.relays.iter().try_for_each(|relay| check_relay_url(&relay.url))?;
    }
    Ok(enrollment)
}

/// Where a viewer came from: the relay it paired through, and whether that
/// relay took this device's pass and said it checked the viewer's.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Origin {
    pub(crate) relay: String,
    pub(crate) verified: bool,
}

pub(crate) struct CompanyStore {
    path: PathBuf,
    enrollment: Option<Enrollment>,
    passes: Passes,
    /// Whose passes are saved, for which relays, and how long they last.
    saved_passes: Option<(String, Vec<String>, u64)>,
    /// Why the last sync failed, for the user.
    error: Option<String>,
    /// The device token is gone, so only joining again helps.
    needs_rejoin: bool,
    /// Changes with every join and leave, so an answer that arrives after
    /// one is dropped.
    generation: u64,
}

impl CompanyStore {
    /// Read the company state from `dir`. `marker` is what `config.json`
    /// says; see the module docs for what damage leads to.
    pub(crate) fn load(dir: &Path, marker: Option<&CompanyMarker>) -> Self {
        let path = dir.join(FILE);
        let mut store = Self { path, enrollment: None, passes: Passes::default(), saved_passes: None, error: None, needs_rejoin: false, generation: 0 };
        let locked = |console_url: String, org_name: &str| Enrollment { console_url, org_name: company_name(org_name), synced: None };
        let from_marker = || marker.map(|marker| locked(marker.console_url.clone(), &marker.org_name));
        match fs::read(&store.path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                store.enrollment = from_marker();
                if store.enrollment.is_some() {
                    log::warn!("the saved company settings are missing; refusing incoming connections until the next sync");
                    store.save();
                }
            }
            Err(error) => {
                log::error!("could not read the saved company settings: {error}; refusing incoming connections until the next sync");
                store.enrollment = Some(from_marker().unwrap_or_else(|| locked(String::new(), "")));
            }
            Ok(bytes) => {
                match read_saved(&bytes) {
                    Ok(enrollment) => store.enrollment = Some(enrollment),
                    Err(error) => {
                        log::error!("the saved company settings are damaged ({error}); refusing incoming connections until the next sync");
                        let _ = backup_corrupt_file(&store.path);
                        // Whatever still reads as the console's address helps
                        // the next sync repair this.
                        let console_url = || serde_json::from_slice::<serde_json::Value>(&bytes).ok().and_then(|value| value["console_url"].as_str().map(str::to_owned)).unwrap_or_default();
                        store.enrollment = Some(from_marker().unwrap_or_else(|| locked(console_url(), "")));
                        store.save();
                    }
                }
            }
        }
        if store.enrollment.as_ref().is_some_and(|enrollment| enrollment.console_url.is_empty()) {
            store.needs_rejoin = true;
            store.error = Some(sync::REJOIN.into());
        }
        store
    }

    fn save(&self) {
        let Some(enrollment) = &self.enrollment else { return };
        let saved = serde_json::to_vec(enrollment).map_err(io::Error::other).and_then(|bytes| write_atomic(&self.path, &bytes));
        if let Err(error) = saved {
            log::warn!("could not save the company settings: {error}");
        }
    }

    /// What `company.json` holds, for the sign-in service's copy.
    pub(crate) fn saved(&self) -> Option<serde_json::Value> {
        serde_json::to_value(self.enrollment.as_ref()?).ok()
    }

    /// Whether `bytes` would load as `company.json`.
    pub(crate) fn check_saved(bytes: &[u8]) -> Result<(), String> {
        read_saved(bytes).map(|_| ())
    }

    pub(crate) fn joined(&self) -> bool {
        self.enrollment.is_some()
    }

    pub(crate) fn marker(&self) -> Option<CompanyMarker> {
        self.enrollment.as_ref().map(|enrollment| CompanyMarker { console_url: enrollment.console_url.clone(), org_name: enrollment.org_name.clone() })
    }

    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// The app data folder, where the company's files are.
    pub(crate) fn dir(&self) -> &Path {
        self.path.parent().unwrap_or(&self.path)
    }

    /// The relays to use as `peer_id`: the company's, or `own`. Errs while
    /// the company's can't be used yet.
    pub(crate) fn relays_or(&self, own: &[String], peer_id: &str) -> Result<Vec<Relay>, String> {
        match self.relays(peer_id) {
            Some(_) if self.waiting_for_passes(peer_id) => Err(sync::WAITING.into()),
            Some(relays) => Ok(relays),
            None => Ok(Relay::public_list(own)),
        }
    }

    /// Record a fresh enrollment. The device is locked until its first sync.
    pub(crate) fn join(&mut self, console_url: String, org_name: &str) {
        self.generation += 1;
        self.enrollment = Some(Enrollment { console_url, org_name: company_name(org_name), synced: None });
        self.passes = Passes::default();
        self.error = None;
        self.needs_rejoin = false;
        self.save();
    }

    /// Drop all company state; the user's own settings apply again. Whether
    /// the saved copy is gone too is up to [`CompanyStore::remove_saved`].
    pub(crate) fn clear(&mut self) {
        self.generation += 1;
        self.enrollment = None;
        self.passes = Passes::default();
        self.error = None;
        self.needs_rejoin = false;
    }

    /// Delete the saved settings after [`CompanyStore::clear`].
    pub(crate) fn remove_saved(&self) -> io::Result<()> {
        match fs::remove_file(&self.path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                log::warn!("could not remove the saved company settings: {error}");
                Err(error)
            }
            _ => Ok(()),
        }
    }

    // ---- passes between launches ----

    /// The passes to save for the next start, when what is saved is for
    /// another ID or other relays, or runs out much sooner.
    pub(crate) fn passes_to_save(&mut self) -> Option<String> {
        let until = self.passes.good_until()?;
        let mut urls: Vec<String> = self.passes.by_url.keys().cloned().collect();
        urls.sort();
        let next = (self.passes.peer_id.clone(), urls, until);
        if self.saved_passes.as_ref().is_some_and(|saved| (&saved.0, &saved.1) == (&next.0, &next.1) && next.2 < saved.2 + SAVE_PASSES_EVERY) {
            return None;
        }
        let text = serde_json::to_string(&self.passes).ok()?;
        self.saved_passes = Some(next);
        Some(text)
    }

    /// Saving them failed, so try again after the next sync.
    pub(crate) fn passes_not_saved(&mut self) {
        self.saved_passes = None;
    }

    /// Take back passes saved by an earlier launch, for the relays still in
    /// the company's list. Expired ones, and any from a time this computer's
    /// clock says is still to come, are left out. Returns whether any works.
    pub(crate) fn restore_passes(&mut self, saved: &str, peer_id: &str, now: u64) -> bool {
        let Some(synced) = self.enrollment.as_ref().and_then(|enrollment| enrollment.synced.as_ref()) else { return false };
        if !self.passes.by_url.is_empty() { return false; }
        let Ok(mut passes) = serde_json::from_str::<Passes>(saved) else { return false };
        if passes.peer_id != peer_id || passes.received_at > now { return false; }
        passes.by_url.retain(|url, pass| {
            synced.relays.iter().any(|relay| relay.url == *url) && valid_pass(&pass.text) && pass.until.is_some_and(|until| now < until && until <= passes.received_at + MAX_PASS_SECONDS)
        });
        if passes.by_url.is_empty() { return false; }
        self.passes = passes;
        true
    }

    /// Whether `peer_id` is one of the company's other devices.
    pub(crate) fn knows_device(&self, peer_id: &str) -> bool {
        self.synced().is_some_and(|synced| synced.directory.iter().any(|device| device.peer_id == peer_id))
    }

    pub(crate) fn apply(&mut self, update: SyncUpdate) {
        let Some(enrollment) = &mut self.enrollment else { return };
        enrollment.org_name = update.org_name;
        enrollment.synced = Some(update.synced);
        self.passes = update.passes;
        self.error = None;
        self.needs_rejoin = false;
        self.save();
    }

    pub(crate) fn sync_failed(&mut self, message: String, needs_rejoin: bool) {
        self.error = Some(message);
        self.needs_rejoin = needs_rejoin;
    }

    fn synced(&self) -> Option<&Synced> {
        self.enrollment.as_ref()?.synced.as_ref()
    }

    pub(crate) fn policy(&self) -> Option<&Policy> {
        self.synced().map(|synced| &synced.policy)
    }

    /// Managed, but with no settings to go by.
    pub(crate) fn locked(&self) -> bool {
        self.joined() && self.synced().is_none()
    }

    pub(crate) fn org_name(&self) -> &str {
        self.enrollment.as_ref().map_or("", |enrollment| &enrollment.org_name)
    }

    /// The error for a command that changes a setting the company decides.
    pub(crate) fn refuse_change(&self) -> String {
        format!("This setting is managed by {}.", self.org_name())
    }

    pub(crate) fn may_leave(&self) -> bool {
        self.joined() && self.policy().is_none_or(|policy| !policy.prevent_leave)
    }

    // ---- effective settings ----

    /// The company's relays with their passes for `peer_id`, or `None` when
    /// this device uses its own list.
    pub(crate) fn relays(&self, peer_id: &str) -> Option<Vec<Relay>> {
        let relays = &self.synced()?.relays;
        let now = sync::now_unix();
        let pass = |url: &str| self.passes.by_url.get(url).filter(|pass| self.passes.peer_id == peer_id && pass.until.is_none_or(|until| now < until)).map(|pass| pass.text.clone());
        (!relays.is_empty()).then(|| relays.iter().map(|relay| Relay { url: relay.url.clone(), pass: pass(&relay.url) }).collect())
    }

    /// Set when company relays replace the user's list.
    pub(crate) fn relay_urls(&self) -> Option<Vec<String>> {
        self.relays("").map(|relays| relays.into_iter().map(|relay| relay.url).collect())
    }

    /// The company's relays apply but none has a pass for `peer_id` yet,
    /// which lasts until the first sync of this launch or after an ID change.
    pub(crate) fn waiting_for_passes(&self, peer_id: &str) -> bool {
        self.relays(peer_id).is_some_and(|relays| relays.iter().all(|relay| relay.pass.is_none()))
    }

    pub(crate) fn allows(&self, capability: &str) -> bool {
        !self.joined() || self.policy().is_some_and(|policy| policy.allows(capability))
    }

    /// The permissions the host user can't turn on.
    pub(crate) fn blocked_capabilities(&self) -> Vec<&'static str> {
        CAPABILITIES.into_iter().filter(|capability| !self.allows(capability)).collect()
    }

    /// Who may connect is the company's list, so the user's own is unused.
    pub(crate) fn manages_viewers(&self) -> bool {
        self.joined() && self.policy().is_none_or(|policy| policy.viewers == Viewers::Company)
    }

    pub(crate) fn hours(&self) -> Option<&HoursSchedule> {
        self.policy()?.allowed_hours.as_ref()
    }

    pub(crate) fn idle_timeout_minutes(&self) -> Option<u32> {
        self.policy()?.idle_timeout_minutes
    }

    pub(crate) fn record_sessions(&self) -> Option<bool> {
        self.policy()?.record_sessions
    }

    /// Whether a viewer from `origin` really has the ID it gave: one of the
    /// company's current relays checked its pass. Anywhere else a viewer can
    /// claim any ID.
    pub(crate) fn vouches_for(&self, origin: &Origin) -> bool {
        origin.verified && self.synced().is_some_and(|synced| synced.relays.iter().any(|relay| relay.url == origin.relay))
    }

    /// The company viewer behind `peer_id`, only when its ID was checked.
    pub(crate) fn verified_viewer(&self, peer_id: &str, origin: &Origin) -> Option<&CompanyViewer> {
        let synced = self.synced()?;
        if !self.vouches_for(origin) {
            return None;
        }
        synced.allowed_viewers.iter().find(|viewer| viewer.peer_id == peer_id)
    }

    /// Whether the company lets `peer_id` try to connect at all.
    pub(crate) fn admits(&self, peer_id: &str, origin: &Origin) -> bool {
        match self.policy() {
            Some(policy) => policy.viewers == Viewers::Anyone || self.verified_viewer(peer_id, origin).is_some(),
            None => !self.joined(),
        }
    }

    /// What happens to a viewer that knows the password. `own` are the
    /// user's rules and `listed` whether the viewer is on their list.
    pub(crate) fn admission(&self, own: &AccessRules, listed: bool, peer_id: &str, origin: &Origin, now: LocalTime) -> Admission {
        if !self.admits(peer_id, origin) {
            return Admission::Refuse(Refusal::NotAllowed);
        }
        let hours = self.hours().unwrap_or(&own.hours);
        let company_viewer = self.verified_viewer(peer_id, origin).is_some();
        if company_viewer && self.policy().is_some_and(|policy| policy.skip_prompt) {
            return host_core::policy::admit(AllowMode::AutoAccept, true, hours, now);
        }
        // With the company's list in force the user's list no longer
        // refuses anyone, but it can still skip the prompt as they chose.
        let mode = if self.manages_viewers() && own.mode == AllowMode::OnlyListed { AllowMode::MarkKnown } else { own.mode };
        host_core::policy::admit(mode, listed, hours, now)
    }

    /// Everything the UI shows. No token and no pass.
    pub(crate) fn status(&self, unsent_events: usize) -> CompanyStatus {
        let synced = self.synced();
        CompanyStatus {
            joined: self.joined(),
            org_name: self.org_name().to_owned(),
            console_url: self.enrollment.as_ref().map(|enrollment| enrollment.console_url.clone()).unwrap_or_default(),
            device_name: synced.map(|synced| synced.device_name.clone()).unwrap_or_default(),
            group: synced.map(|synced| synced.group.clone()).unwrap_or_default(),
            plan_active: synced.is_none_or(|synced| synced.plan_active),
            last_sync_at: synced.map(|synced| synced.at),
            error: self.error.clone(),
            needs_rejoin: self.needs_rejoin,
            can_leave: self.may_leave(),
            unreachable: self.unreachable_reason(),
            policy: self.policy().cloned(),
            relays: synced.map(|synced| synced.relays.clone()).unwrap_or_default(),
            allowed_viewers: synced.map(|synced| synced.allowed_viewers.clone()).unwrap_or_default(),
            directory: synced.map(|synced| synced.directory.clone()).unwrap_or_default(),
            unsent_events,
            relays_online: Vec::new(),
            saved_passwords: Vec::new(),
        }
    }

    /// Why nobody at all can connect to this device, if that is so.
    fn unreachable_reason(&self) -> Option<String> {
        if self.locked() {
            return Some(format!("OpenDesk doesn't have {}'s settings yet, so it refuses incoming connections until the next sync works.", self.org_name()));
        }
        let synced = self.synced()?;
        if synced.policy.viewers == Viewers::Company && synced.relays.is_empty() {
            return Some(format!("{} only lets its own devices connect, but it has no active relay to check them with, so nobody can connect to this device.", self.org_name()));
        }
        if synced.policy.viewers == Viewers::Company && synced.allowed_viewers.is_empty() {
            return Some(format!("{} only lets its own devices connect, and none may connect to this one yet.", self.org_name()));
        }
        None
    }
}

#[derive(Serialize, Clone)]
pub(crate) struct CompanyStatus {
    joined: bool,
    org_name: String,
    console_url: String,
    device_name: String,
    group: String,
    plan_active: bool,
    last_sync_at: Option<u64>,
    error: Option<String>,
    needs_rejoin: bool,
    can_leave: bool,
    unreachable: Option<String>,
    policy: Option<Policy>,
    relays: Vec<CompanyRelay>,
    allowed_viewers: Vec<CompanyViewer>,
    directory: Vec<DirectoryEntry>,
    unsent_events: usize,
    /// The company relays this device can be reached on now, by address.
    relays_online: Vec<String>,
    /// The devices in `directory` with a password saved on this computer.
    saved_passwords: Vec<String>,
}

#[cfg(test)]
mod tests;

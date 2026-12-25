//! What the sign-in service needs, and how it gets it.
//!
//! The service runs as SYSTEM, so it never touches a folder a user can write
//! to. Its settings, identity and secrets are a copy in a folder only SYSTEM
//! and Administrators can open. Only the elevated helper puts them there,
//! after Windows has asked for an administrator.
//!
//! The app hands the copy to the helper in a file sealed with Windows' data
//! protection. Other programs of the same user can write to that file until
//! the helper reads it, so the helper only takes the exact bytes the user
//! approved: their SHA-256 is part of the approved command line. Joining a
//! company is the exception. There the prompt has to come first, so that
//! declining changes nothing, and the command line holds a one-time key that
//! the later file is signed with instead.

// Only Windows uses most of this; tests cover it everywhere.
#![cfg_attr(not(windows), allow(dead_code))]

use crate::{
    company::{audit_queue, CompanyStore},
    config::{write_atomic, Config, CONFIG_FILE},
    unattended::{MachineStore, COMPANY_USER, PASSES_FILE, TOTP_USER, USER},
};
use host_core::secure_attention::{SasPolicy, SecureAttentionError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, ffi::OsString, fs, io::{self, Write}, path::{Path, PathBuf}};

/// Starts the helper: `<exe> HELPER_ARG <task> ...`; see [`HelperTask`].
pub(crate) const HELPER_ARG: &str = "--opendesk-sign-in-service";
/// A company's settings can name thousands of devices.
pub(crate) const MAX_FILE: usize = 16 << 20;
/// The folder's file with the service's secrets.
pub(crate) const SECRETS_FILE: &str = "secrets.json";
/// What the service's command line says about how it was set up.
pub(crate) const VERSION_ARG: &str = "--opendesk-service-version";
pub(crate) const SETUP_ARG: &str = "--opendesk-service-setup";

/// Everything the service runs on.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Setup {
    /// Random, new each time the service is set up. It ends up on the
    /// service's command line and in the [`ServiceRecord`] of whoever did it.
    pub(crate) setup_id: String,
    pub(crate) app_version: String,
    pub(crate) config: Config,
    pub(crate) password: String,
    pub(crate) totp_secret: Option<String>,
    pub(crate) company: Option<CompanySetup>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct CompanySetup {
    /// What `company.json` holds.
    pub(crate) settings: serde_json::Value,
    pub(crate) token: String,
}

/// What the helper is to do once it has read the file.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Order {
    Setup(Box<Setup>),
    Remove,
    /// The join didn't happen, so leave everything as it was.
    Nothing,
}

pub(crate) fn valid_version(version: &str) -> bool {
    !version.is_empty() && version.len() <= 64 && version.bytes().all(|byte| byte.is_ascii_alphanumeric() || b".-+".contains(&byte))
}

pub(crate) fn new_setup_id() -> String { hex(&rand::random::<[u8; 16]>()) }

fn valid_setup_id(id: &str) -> bool { id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) }

impl Setup {
    /// Whether a service could run on this. The helper asks again: what it
    /// writes must not depend on the app having been careful.
    pub(crate) fn check(&self) -> Result<(), String> {
        let config = &self.config;
        if !valid_version(&self.app_version) { return Err("bad version".into()); }
        if !valid_setup_id(&self.setup_id) { return Err("bad setup ID".into()); }
        config.check_identity()?;
        if config.relay_urls.is_empty() || config.relay_urls.iter().any(|url| crate::config::validate_relay_url(url).is_err()) {
            return Err("bad relay list".into());
        }
        if !config.unattended_enabled || !config.unattended_password_set || self.password.is_empty() {
            return Err("unattended access is off".into());
        }
        if config.unattended_twofa_enabled != self.totp_secret.is_some() { return Err("the 2FA secret is missing".into()); }
        if config.idle_timeout_minutes > host_core::policy::MAX_IDLE_MINUTES { return Err("bad idle timeout".into()); }
        config.allowed_hours.validate()?;
        match (&config.company, &self.company) {
            (None, None) => Ok(()),
            (Some(_), Some(company)) => {
                if company.token.is_empty() || !company.token.bytes().all(|byte| byte.is_ascii_graphic()) { return Err("bad company sign-in".into()); }
                CompanyStore::check_saved(&serde_json::to_vec(&company.settings).map_err(|error| error.to_string())?)
            }
            _ => Err("the company settings are incomplete".into()),
        }
    }
}

// ---- the file between the app and the helper ----

/// Turns bytes into ones only this computer can read, or back.
pub(crate) type Seal = fn(&[u8]) -> Option<Vec<u8>>;

/// How the helper knows the file is the one that was approved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Proof {
    /// The file's SHA-256.
    Digest([u8; 32]),
    /// The key of the HMAC the file starts with.
    Key([u8; 32]),
}

fn hmac(key: &[u8; 32], message: &[u8]) -> [u8; 32] {
    let pad = |byte: u8| {
        let mut block = [byte; 64];
        for (block, key) in block.iter_mut().zip(key) { *block ^= key; }
        block
    };
    let inner = Sha256::new().chain_update(pad(0x36)).chain_update(message).finalize();
    Sha256::new().chain_update(pad(0x5c)).chain_update(inner).finalize().into()
}

/// The file for `order`. Without a `key`, the proof is its digest.
pub(crate) fn pack(order: &Order, key: Option<&[u8; 32]>, seal: Seal) -> Result<(Vec<u8>, Proof), String> {
    let plain = serde_json::to_vec(order).map_err(|error| error.to_string())?;
    let sealed = seal(&plain).ok_or("Windows could not encrypt the settings for the sign-in service.")?;
    let Some(key) = key else {
        let digest = Sha256::digest(&sealed).into();
        return Ok((sealed, Proof::Digest(digest)));
    };
    let mut file = hmac(key, &sealed).to_vec();
    file.extend_from_slice(&sealed);
    Ok((file, Proof::Key(*key)))
}

/// Reads a file made by [`pack`]. `None` unless it is exactly the approved
/// one and what it holds is usable.
pub(crate) fn unpack(file: &[u8], proof: &Proof, unseal: Seal) -> Option<Order> {
    let same = |a: &[u8], b: &[u8]| a.len() == b.len() && a.iter().zip(b).fold(0, |diff, (a, b)| diff | (a ^ b)) == 0;
    let sealed = match proof {
        Proof::Digest(digest) => same(&Sha256::digest(file), digest).then_some(file)?,
        Proof::Key(key) => {
            let (tag, sealed) = file.split_at_checked(32)?;
            same(&hmac(key, sealed), tag).then_some(sealed)?
        }
    };
    let order = serde_json::from_slice(&unseal(sealed)?).ok()?;
    if let Order::Setup(setup) = &order {
        setup.check().inspect_err(|error| log::error!("refused the sign-in service's settings: {error}")).ok()?;
    }
    Some(order)
}

pub(crate) fn hex(bytes: &[u8]) -> String { bytes.iter().map(|byte| format!("{byte:02x}")).collect() }

fn unhex(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 || !text.is_ascii() { return None; }
    let mut out = [0; 32];
    for (index, byte) in out.iter_mut().enumerate() { *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).ok()?; }
    Some(out)
}

// ---- the helper's command line and answer ----

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HelperTask {
    Apply { file: PathBuf, proof: Proof },
    /// Set the event `ready` of the process `app`, then wait for `file`
    /// while that runs.
    Join { file: PathBuf, proof: Proof, app: u32, ready: u64 },
    Remove,
    /// Started by the uninstaller without administrator rights: remove the
    /// service this user set up, which asks for them.
    Uninstall,
    /// Whether there is one to remove, for the uninstaller.
    Owned,
}

impl HelperTask {
    /// What follows the program's name on the command line. File names on
    /// Windows can't hold a quote.
    pub(crate) fn arguments(&self) -> String {
        let proof = |proof: &Proof| match proof { Proof::Digest(bytes) | Proof::Key(bytes) => hex(bytes) };
        match self {
            Self::Apply { file, proof: digest } => format!("{HELPER_ARG} apply \"{}\" {}", file.display(), proof(digest)),
            Self::Join { file, proof: key, app, ready } => format!("{HELPER_ARG} join \"{}\" {} {app} {ready}", file.display(), proof(key)),
            Self::Remove => format!("{HELPER_ARG} remove"),
            Self::Uninstall => format!("{HELPER_ARG} uninstall"),
            Self::Owned => format!("{HELPER_ARG} owned"),
        }
    }
}

/// A file on one of this computer's own drives. Anything else could make the
/// helper sign in to a server with the administrator's account.
fn local_file(path: &OsString) -> Option<PathBuf> {
    let bytes = path.to_str()?.as_bytes();
    (bytes.len() > 3 && bytes[0].is_ascii_alphabetic() && &bytes[1..3] == br":\").then(|| PathBuf::from(path))
}

/// The task in this process's arguments (without the program name), if it
/// was started as the helper. `Err` is a usage error.
pub(crate) fn helper_task(args: &[OsString]) -> Option<Result<HelperTask, ()>> {
    let (flag, rest) = args.split_first()?;
    if flag != HELPER_ARG { return None; }
    let text = |arg: &OsString| arg.to_str().map(str::to_owned);
    let task = match rest {
        [task, file, digest] if task == "apply" => (|| Some(HelperTask::Apply { file: local_file(file)?, proof: Proof::Digest(unhex(&text(digest)?)?) }))(),
        [task, file, key, app, ready] if task == "join" => (|| Some(HelperTask::Join { file: local_file(file)?, proof: Proof::Key(unhex(&text(key)?)?), app: text(app)?.parse().ok()?, ready: text(ready)?.parse().ok()? }))(),
        [task] if task == "remove" => Some(HelperTask::Remove),
        [task] if task == "uninstall" => Some(HelperTask::Uninstall),
        [task] if task == "owned" => Some(HelperTask::Owned),
        _ => None,
    };
    Some(task.ok_or(()))
}

/// Helper exit codes.
pub(crate) mod exit {
    pub const OK: i32 = 0;
    pub const USAGE: i32 = 20;
    pub const BAD_FILE: i32 = 21;
    pub const NO_FOLDER: i32 = 22;
    pub const NOT_SAVED: i32 = 23;
    pub const NOT_COPIED: i32 = 24;
    pub const NOT_STOPPED: i32 = 25;
    pub const NOT_INSTALLED: i32 = 26;
    pub const NOT_STARTED: i32 = 27;
    pub const NOT_REMOVED: i32 = 28;
    pub const ABANDONED: i32 = 29;
    pub const NO_APP: i32 = 30;
    /// The answer to [`HelperTask::Owned`](super::HelperTask::Owned) if so.
    pub const OWNED: i32 = 31;
}

pub(crate) fn helper_outcome(code: u32) -> Result<(), String> {
    let reason = match i32::try_from(code).unwrap_or(-1) {
        exit::OK => return Ok(()),
        exit::USAGE | exit::BAD_FILE => "The settings didn't arrive intact, so nothing was changed. Try again.",
        exit::NO_FOLDER => "Windows didn't let OpenDesk prepare its folder in ProgramData, so the sign-in service is off.",
        exit::NOT_SAVED => "The settings couldn't be saved, so the sign-in service is off.",
        exit::NOT_COPIED => "OpenDesk couldn't be copied into its folder in ProgramData, so the sign-in service is off.",
        exit::NOT_STOPPED => "The sign-in service didn't stop, so nothing was changed. Restart Windows and try again.",
        exit::NOT_INSTALLED => "Windows didn't add the sign-in service.",
        exit::NOT_STARTED => "The sign-in service was added but didn't start. Restart Windows, or turn it off and on again.",
        exit::NOT_REMOVED => "The sign-in service couldn't be removed completely. Restart Windows and try again.",
        exit::ABANDONED => "OpenDesk took too long, so the sign-in service was turned off.",
        exit::NO_APP => "The administrator's part of OpenDesk couldn't reach this app, so nothing was changed. Try again, or sign in to Windows as an administrator first.",
        other => return Err(format!("Setting up the sign-in service stopped unexpectedly (code {other}).")),
    };
    Err(reason.into())
}

// ---- the service's own folder ----

/// Whether what `sddl` describes can only be changed by SYSTEM and
/// Administrators: they own it, and nobody else is allowed anything.
/// `sddl` has the owner and the DACL.
pub(crate) fn only_administrators(sddl: &str) -> bool {
    let trusted = |sid: &str| matches!(sid, "SY" | "BA" | "S-1-5-18" | "S-1-5-32-544");
    let Some(rest) = sddl.strip_prefix("O:") else { return false };
    let Some((owner, dacl)) = rest.split_once("D:") else { return false };
    if !trusted(owner.split("G:").next().unwrap_or_default()) { return false; }
    // No entries at all would mean nobody; no DACL, everybody.
    let Some(first) = dacl.find('(') else { return false };
    if dacl[..first].contains("NO_ACCESS_CONTROL") { return false; }
    dacl[first..].split_terminator(')').all(|entry| {
        let fields: Vec<&str> = entry.trim_start_matches('(').split(';').collect();
        // Conditional and object entries aren't ones OpenDesk makes.
        fields.len() == 6 && (fields[0] == "D" || (fields[0] == "A" && trusted(fields[5])))
    })
}

/// Whether the folder itself also ignores its parent's permissions.
pub(crate) fn protected(sddl: &str) -> bool {
    sddl.split_once("D:").is_some_and(|(_, dacl)| dacl[..dacl.find('(').unwrap_or(0)].replace("AI", "").replace("AR", "").contains('P'))
}

fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Put `setup` into the service's folder. The service refuses to host
/// without `config.json`, so that goes first and comes back last: stopping
/// anywhere in between leaves a service that does nothing.
pub(crate) fn write_state(dir: &Path, setup: &Setup, seal: Seal, unseal: Seal) -> io::Result<()> {
    let store = MachineStore::new(dir.join(SECRETS_FILE), seal, unseal);
    remove_file(&dir.join(CONFIG_FILE))?;
    // Events of the same membership still belong to the company.
    let same_company = setup.company.as_ref().is_some_and(|company| store.read_all().is_ok_and(|saved| saved.get(COMPANY_USER) == Some(&company.token)));
    if !same_company { audit_queue::remove(dir)?; }
    remove_file(&dir.join(PASSES_FILE))?;
    let mut secrets = HashMap::from([(USER.to_owned(), setup.password.clone())]);
    secrets.extend(setup.totp_secret.clone().map(|secret| (TOTP_USER.to_owned(), secret)));
    secrets.extend(setup.company.as_ref().map(|company| (COMPANY_USER.to_owned(), company.token.clone())));
    store.write_all(&secrets).map_err(io::Error::other)?;
    match &setup.company {
        Some(company) => write_atomic(&dir.join(crate::company::FILE), &serde_json::to_vec(&company.settings)?)?,
        None => remove_file(&dir.join(crate::company::FILE))?,
    }
    write_atomic(&dir.join(CONFIG_FILE), &serde_json::to_vec_pretty(&setup.config)?)
}

/// Take the settings and secrets out of the service's folder. Its logs and
/// session recordings stay.
pub(crate) fn clear_state(dir: &Path) -> io::Result<()> {
    remove_file(&dir.join(CONFIG_FILE))?;
    for file in [SECRETS_FILE, crate::company::FILE, PASSES_FILE, "contacts.json"] { remove_file(&dir.join(file))?; }
    audit_queue::remove(dir)
}

// ---- is the service up to date? ----

/// Kept in the user's `config.json`: they set up the service from here, and
/// this is what with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRecord {
    /// [`Setup::setup_id`].
    #[serde(default)]
    setup: String,
    settings: String,
}

impl ServiceRecord {
    pub(crate) fn new(setup: &str, config: &Config) -> Self { Self { setup: setup.into(), settings: Self::settings(config) } }

    /// For a service that was changed but didn't come up: this user's, and
    /// up to date with nothing.
    fn unfinished(setup: &str) -> Self { Self { setup: setup.into(), settings: String::new() } }

    pub(crate) fn matches(&self, config: &Config) -> bool { self.settings == Self::settings(config) }

    /// The service changed its own settings to `config`.
    pub(crate) fn follow(&self, config: &Config) -> Self { Self::new(&self.setup, config) }

    /// Whether this user set `installed` up. Another account may have taken
    /// the service over since.
    pub(crate) fn owns(&self, installed: &Installed) -> bool { !self.setup.is_empty() && installed.setup.as_ref() == Some(&self.setup) }

    /// A digest of what the service takes from `config`, without what the
    /// app or the service change by themselves.
    fn settings(config: &Config) -> String {
        let config = config.for_service();
        let company = config.company.as_ref().map(|company| company.console_url.clone());
        let mut value = serde_json::to_value(&config).unwrap_or_default();
        if let Some(fields) = value.as_object_mut() {
            for own in ["registered_relays", "machine", "relay_url", "company"] { fields.remove(own); }
        }
        let text = format!("{value}\n{}", company.unwrap_or_default());
        hex(&Sha256::digest(text))
    }
}

/// What to keep in the user's config after setting the service up as
/// `setup`. `now` is the service as it is then.
pub(crate) fn record_after(old: Option<ServiceRecord>, setup: &str, config: &Config, worked: bool, now: Option<&Installed>) -> Option<ServiceRecord> {
    if worked { return Some(ServiceRecord::new(setup, config)); }
    let unfinished = ServiceRecord::unfinished(setup);
    if now.is_some_and(|now| unfinished.owns(now)) { Some(unfinished) } else { old }
}

/// The service as Windows has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Installed {
    pub(crate) running: bool,
    /// The version of the copy it runs. `None` for a service from before it
    /// had its own copy and folder, which no longer hosts.
    pub(crate) version: Option<String>,
    /// [`Setup::setup_id`].
    pub(crate) setup: Option<String>,
}

impl Installed {
    pub(crate) fn from_command(running: bool, command: &str, exe: &str) -> Self {
        let version = argument(command, exe, VERSION_ARG).filter(|version| valid_version(version));
        let setup = argument(command, exe, SETUP_ARG).filter(|id| valid_setup_id(id));
        Self { running: running && version.is_some(), version, setup }
    }
}

/// What follows `name` in a service's command line, if it starts the copy at
/// `exe`.
fn argument(command: &str, exe: &str, name: &str) -> Option<String> {
    let (program, arguments) = match command.strip_prefix('"') {
        Some(rest) => rest.split_once('"')?,
        None => command.split_once(' ')?,
    };
    if !program.eq_ignore_ascii_case(exe) { return None; }
    let mut words = arguments.split_whitespace().map(|word| word.trim_matches('"'));
    words.find(|word| *word == name)?;
    words.next().map(str::to_owned)
}

/// Why the installed service should be set up again, if it should.
pub(crate) fn needs_update(installed: &Installed, config: &Config, app_version: &str) -> Option<&'static str> {
    let Some(version) = &installed.version else {
        return Some("The sign-in service was set up by an earlier version of OpenDesk and has stopped working. Update it to use it again.");
    };
    let Some(record) = config.sign_in_service.as_ref().filter(|record| record.owns(installed)) else {
        return Some("The sign-in service was set up from another account on this computer and uses that account's settings.");
    };
    if !installed.running { return Some("The sign-in service isn't running. Update it to set it up again."); }
    if !record.matches(config) { return Some("Your settings have changed since the sign-in service was set up. It uses the old ones until you update it."); }
    (version != app_version).then_some("The sign-in service still runs an earlier version of OpenDesk.")
}

// ---- Ctrl+Alt+Del ----

/// The registry value of Windows' policy for a simulated Ctrl+Alt+Del.
pub(crate) trait PolicyValue {
    /// `Some(None)` for a value that isn't a number.
    fn read(&self) -> Option<Option<u32>>;
    /// Let services do it.
    fn allow(&self) -> io::Result<()>;
    fn remove(&self) -> io::Result<()>;
}

/// In the service's folder while it has set the policy itself.
const SAS_MARKER: &str = "sas-policy-set";

/// Run `send`, allowing it first if nobody decided otherwise, and undo that
/// right after. A crash in between is undone by [`undo_sas_policy`] when the
/// service starts next.
pub(crate) fn with_sas_policy(value: &impl PolicyValue, dir: &Path, send: impl FnOnce()) -> Result<(), SecureAttentionError> {
    match SasPolicy::from_value(value.read()) {
        SasPolicy::Blocked => return Err(SecureAttentionError::Blocked),
        SasPolicy::Allowed => {
            send();
            return Ok(());
        }
        SasPolicy::Unset => {}
    }
    let failed = |error: io::Error| SecureAttentionError::Failed(format!("Windows' policy for Ctrl+Alt+Del couldn't be set: {error}"));
    fs::write(dir.join(SAS_MARKER), b"").map_err(failed)?;
    let allowed = value.allow();
    if allowed.is_ok() { send(); }
    undo_sas_policy(value, dir).map_err(failed)?;
    allowed.map_err(failed)
}

/// Take back what [`with_sas_policy`] set, unless someone else has changed it
/// since.
pub(crate) fn undo_sas_policy(value: &impl PolicyValue, dir: &Path) -> io::Result<()> {
    let marker = dir.join(SAS_MARKER);
    if !marker.exists() { return Ok(()); }
    if value.read() == Some(Some(1)) { value.remove()?; }
    remove_file(&marker)
}

// ---- keeping the host running ----

/// One line in the service's own log, for when its host can't write one.
pub(crate) fn note_start(dir: &Path, line: &str) {
    let write = || {
        let logs = dir.join("logs");
        fs::create_dir_all(&logs)?;
        let path = logs.join("service-starts.log");
        let full = fs::metadata(&path).is_ok_and(|file| file.len() > 128 * 1024);
        let mut file = fs::OpenOptions::new().create(true).write(true).append(!full).truncate(full).open(path)?;
        writeln!(file, "{} {line}", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"))
    };
    let _: io::Result<()> = write();
}

/// Quick exits in a row after which the service gives up.
const MAX_QUICK_EXITS: u32 = 6;

/// How long the service waits before starting its host again.
#[derive(Default)]
pub(crate) struct Relaunch { quick_exits: u32 }

impl Relaunch {
    /// `None` when it is pointless: the service stops then, so the app hosts.
    pub(crate) fn after(&mut self, lived_seconds: u64) -> Option<u64> {
        self.quick_exits = if lived_seconds >= 60 { 0 } else { self.quick_exits + 1 };
        (self.quick_exits < MAX_QUICK_EXITS).then(|| 1 << self.quick_exits)
    }
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;

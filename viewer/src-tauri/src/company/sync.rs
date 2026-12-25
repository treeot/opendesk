//! Talking to the company's console: joining, the sync loop, sending audit
//! events, and leaving. Nothing here runs, and nothing is sent, on a device
//! that isn't in a company.

use super::{
    audit_queue::{AuditQueue, BATCH},
    client::{clean_text, console_origin, Console, ConsoleError, EnrollRequest, SyncRequest},
    parse_sync, CompanyStatus, SyncUpdate, MAX_NAME_CHARS,
};
use crate::{
    emit, emit_activity, notify_relays_changed, prune_identity_conflicts, tunnel,
    unattended::{self, Active, Lookup},
    windows_service,
    write_audit, AppState, RuntimeState,
};
use host_core::audit::{kind as audit_kind, AuditEvent};
use std::{
    sync::{atomic::Ordering, Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, Manager};
use tokio::sync::Notify;

pub(super) const REJOIN: &str = "This device's company sign-in is missing, so it can't get the company's settings. Join again with a new enrollment code from your administrator.";
const FIRST_RETRY_SECONDS: u64 = 15;
const MAX_RETRY_SECONDS: u64 = 600;
/// A relay that keeps refusing passes may ask for a new one this often.
const PASS_REQUEST_INTERVAL: Duration = Duration::from_secs(60);
/// Audit events one sync may drop because the console calls them invalid.
const MAX_DROPPED_EVENTS: u32 = 5;
const MAX_CODE_LEN: usize = 128;
const MAX_TOKEN_LEN: usize = 512;

/// The sign-in service numbers its audit events separately from the app's.
fn audit_source() -> Option<&'static str> { windows_service::is_service_host().then_some("service") }

/// One console exchange at a time, so joins, syncs and leaves never overlap.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static WAKE: Notify = Notify::const_new();

/// Sync now instead of at the next interval, for example after an ID change.
pub(crate) fn wake() {
    WAKE.notify_waiters();
}

/// A relay refused this device's pass, so get a new one, but not in a loop.
pub(crate) fn request_new_passes() {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let mut last = crate::lock_unpoisoned(&LAST);
    if last.is_none_or(|at| at.elapsed() >= PASS_REQUEST_INTERVAL) {
        *last = Some(Instant::now());
        wake();
    }
}

/// What the sync loop does next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    After(u64),
    Retry,
    Stop,
}

/// Up to 10% either way, so a company's devices don't all sync at once.
fn jittered(seconds: u64) -> Duration {
    Duration::from_millis(seconds * rand::random_range(900..=1100))
}

fn retry_seconds(failures: u32) -> u64 {
    FIRST_RETRY_SECONDS.saturating_mul(1 << failures.saturating_sub(1).min(10)).min(MAX_RETRY_SECONDS)
}

/// Run the sync loop if this device is in a company. `done` is a sync that
/// just happened, so the loop doesn't start with another.
fn start_after(app: &AppHandle, done: Option<Next>) {
    let state = app.state::<AppState>();
    let mut state = state.lock();
    if let Some(old) = state.company_task.take() {
        old.abort();
    }
    if state.company.joined() {
        state.company_task = Some(tauri::async_runtime::spawn(run(app.clone(), done)));
    }
}

pub(crate) fn start(app: &AppHandle) {
    start_after(app, None);
}

async fn run(app: AppHandle, mut done: Option<Next>) {
    if done.is_none() { restore_passes(&app).await; }
    let mut failures = 0u32;
    loop {
        let woken = WAKE.notified();
        tokio::pin!(woken);
        let next = match done.take() {
            Some(next) => next,
            None => {
                let _turn = TURN.lock().await;
                sync_once(&app).await
            }
        };
        let delay = match next {
            Next::After(seconds) => {
                failures = 0;
                jittered(seconds)
            }
            Next::Retry => {
                failures = failures.saturating_add(1);
                jittered(retry_seconds(failures))
            }
            Next::Stop => return,
        };
        tokio::select! {
            () = tokio::time::sleep(delay) => {}
            () = &mut woken => {}
        }
    }
}

pub(super) fn now_unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_secs())
}

fn hostname() -> String {
    clean_text(&gethostname::gethostname().to_string_lossy(), MAX_NAME_CHARS)
}

/// Use the passes from the last launch, so this device is reachable even if
/// the console isn't right now.
async fn restore_passes(app: &AppHandle) {
    let (dir, id) = {
        let state = app.state::<AppState>();
        let state = state.lock();
        (state.company.dir().to_owned(), state.config.config.id.clone())
    };
    let Ok(Some(saved)) = blocking(move || unattended::read_company_passes(&Active, &dir)).await else { return };
    if app.state::<AppState>().lock().company.restore_passes(&saved, &id, now_unix()) {
        notify_relays_changed();
    }
}

/// Keep the current passes for the next launch, if they are news.
async fn save_passes(app: &AppHandle) {
    let (dir, passes) = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        (state.company.dir().to_owned(), state.company.passes_to_save())
    };
    let Some(passes) = passes else { return };
    if let Ok(Err(error)) | Err(error) = blocking(move || unattended::save_company_passes(&Active, &dir, &passes)).await {
        log::warn!("could not save the company's relay passes: {error}");
        app.state::<AppState>().lock().company.passes_not_saved();
    }
}

/// The keyring can block on an unlock prompt, so keep it off the async threads.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work).await.map_err(|error| error.to_string())
}

async fn read_token() -> Lookup {
    blocking(|| unattended::read_company_token(&Active)).await.unwrap_or_else(Lookup::Unavailable)
}

async fn fetch(console: &Console, token: &str, peer_id: &str, app_version: &str) -> Result<SyncUpdate, ConsoleError> {
    let request = SyncRequest { peer_id, os: std::env::consts::OS, app_version, hostname: &hostname() };
    parse_sync(&console.sync(token, &request).await?, peer_id, now_unix())
}

/// Send what is queued, a batch at a time, until the console has it all. A
/// batch the console calls invalid is split until the bad event is alone, and
/// only that one is dropped, so it can't hold up the others.
async fn upload_audit(console: &Console, token: &str, source: Option<&str>, queue: &AuditQueue) -> Result<(), ConsoleError> {
    let mut size = BATCH;
    let mut dropped = 0;
    loop {
        let batch = queue.batch(size);
        let (Some(first), Some(last)) = (batch.first(), batch.last()) else { return Ok(()) };
        let accepted = match console.audit(token, source, &batch).await {
            Err(error) if error.is_bad_request() => {
                if batch.len() > 1 {
                    size = batch.len() / 2;
                    continue;
                }
                // More than a few means the fault isn't in the events.
                if dropped == MAX_DROPPED_EVENTS {
                    return Err(error);
                }
                dropped += 1;
                log::error!("the company console can't store audit event {} ({}); leaving it out", first.seq, first.event);
                queue.confirm(first.seq);
                continue;
            }
            answer => answer?,
        };
        size = (size * 2).min(BATCH);
        if accepted < first.seq {
            return Err(ConsoleError::Invalid("The company console didn't take the audit events.".into()));
        }
        // Never forget events that weren't in this batch.
        queue.confirm(accepted.min(last.seq));
    }
}

/// What a sync changed, for the caller to act on outside the state lock.
#[derive(Debug, PartialEq, Eq)]
enum Applied {
    /// The device left or joined again meanwhile; the answer is void.
    Stale,
    Synced { interval: u64, reregister: bool },
    Failed,
    Removed,
}

/// Put a sync's result into `state`. `generation` is the membership the sync
/// was made for.
fn apply(state: &mut RuntimeState, generation: u64, result: Result<SyncUpdate, ConsoleError>, reachable: bool) -> Applied {
    if state.company.generation() != generation {
        return Applied::Stale;
    }
    let update = match result {
        Ok(update) => update,
        Err(error) if error.is_removed() => return Applied::Removed,
        Err(error) => {
            state.company.sync_failed(error.text(), false);
            return Applied::Failed;
        }
    };
    let id = state.config.config.id.clone();
    let interval = update.synced.sync_seconds;
    let (urls, relays) = (state.company.relay_urls(), state.company.relays(&id));
    let waiting = state.company.waiting_for_passes(&id);
    state.company.apply(update);
    // Fresh passes come with every sync. A parked registration doesn't need
    // them until its next renewal, so only move it when that changes what
    // the host can do.
    let reregister = urls != state.company.relay_urls()
        || (waiting && !state.company.waiting_for_passes(&id))
        || (!reachable && relays != state.company.relays(&id));
    let marker = state.company.marker();
    if state.config.config.company != marker {
        let _ = state.config.set_company(marker);
    }
    Applied::Synced { interval, reregister }
}

/// One sync: fetch, apply, enforce on a live session, send audit events.
/// Hold [`TURN`].
async fn sync_once(app: &AppHandle) -> Next {
    let (generation, marker, peer_id) = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        let Some(marker) = state.company.marker() else { return Next::Stop };
        (state.company.generation(), marker, state.config.ensure_identity())
    };
    let fail = |message: String, needs_rejoin: bool| {
        app.state::<AppState>().lock().company.sync_failed(message, needs_rejoin);
        emit_status(app);
        if needs_rejoin { Next::Stop } else { Next::Retry }
    };
    if marker.console_url.is_empty() {
        return fail(REJOIN.into(), true);
    }
    let token = match read_token().await {
        Lookup::Found(token) => token,
        Lookup::Missing => return fail(REJOIN.into(), true),
        Lookup::Unavailable(message) => return fail(message, false),
    };
    let console = match Console::new(&marker.console_url) {
        Ok(console) => console,
        Err(message) => return fail(message, false),
    };
    let result = fetch(&console, &token, &peer_id, &app.package_info().version.to_string()).await;
    let reachable = matches!(crate::host_status(), "online" | "in_session");
    let applied = apply(&mut app.state::<AppState>().lock(), generation, result, reachable);
    let next = match applied {
        Applied::Stale => return Next::Stop,
        Applied::Removed => {
            removed(app).await;
            return Next::Stop;
        }
        Applied::Failed => {
            emit_status(app);
            return Next::Retry;
        }
        Applied::Synced { interval, reregister } => {
            enforce_live(app);
            save_passes(app).await;
            if reregister {
                let urls = effective_relays(&app.state::<AppState>().lock());
                prune_identity_conflicts(app, Some(&urls));
                notify_relays_changed();
            }
            if app.state::<AppState>().lock().config.config.id != peer_id {
                // The ID changed while this was under way.
                Next::After(0)
            } else {
                Next::After(interval)
            }
        }
    };
    match upload_audit(&console, &token, audit_source(), app.state::<AuditQueue>().inner()).await {
        Err(error) if error.is_removed() => {
            removed(app).await;
            return Next::Stop;
        }
        // The next sync tries again.
        Err(error) => log::warn!("could not send audit events to the company console: {}", error.text()),
        Ok(()) => {}
    }
    emit_status(app);
    next
}

/// The relays in use: the company's, or the user's own.
pub(crate) fn effective_relays(state: &RuntimeState) -> Vec<String> {
    state.company.relay_urls().unwrap_or_else(|| state.config.config.relay_urls.clone())
}

/// The administrator removed this device.
async fn removed(app: &AppHandle) {
    let (org, service_matched) = {
        let state = app.state::<AppState>();
        let state = state.lock();
        (state.company.org_name().to_owned(), service_matches(&state))
    };
    forget(app).await;
    if service_matched { service_forgets_too(app); }
    emit(app, "error", crate::ErrorEvent { message: format!("{org} removed this device. Your own settings apply again.") });
}

/// Whether the sign-in service runs with the settings this app has now.
fn service_matches(state: &RuntimeState) -> bool {
    let config = &state.config.config;
    config.sign_in_service.as_ref().is_some_and(|record| record.matches(config))
}

/// The console no longer knows this device. The sign-in service uses the same
/// token, so it hears that too and drops the company by itself: its settings
/// will be this app's again without being updated.
fn service_forgets_too(app: &AppHandle) {
    let state = app.state::<AppState>();
    let mut state = state.lock();
    let config = &state.config.config;
    let record = config.sign_in_service.as_ref().map(|record| record.follow(config));
    state.config.set_sign_in_service(record);
}

/// Drop everything the company gave this device. The user's own settings
/// were never touched, so they simply apply again.
async fn forget(app: &AppHandle) {
    let (dir, generation, passwords) = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        state.company.clear();
        let contacts = state.contacts.list();
        // A device that is also in the address book keeps its password.
        let mut passwords = std::mem::take(&mut state.config.config.company_passwords);
        passwords.retain(|id| !contacts.iter().any(|contact| contact.id == *id));
        (state.company.dir().to_owned(), state.company.generation(), passwords)
    };
    app.state::<AuditQueue>().discard(&dir);
    let _ = blocking(move || {
        unattended::delete_company_passes(&Active, &dir);
        for id in passwords { let _ = unattended::delete_contact_password(&Active, &id); }
    }).await;
    // Already in force; this is about the next start.
    if forget_saved(&mut app.state::<AppState>().lock(), generation) == Forgotten::Failed {
        tauri::async_runtime::spawn(keep_forgetting(app.clone(), generation));
    } else {
        delete_token().await;
    }
    let snapshot = app.state::<AppState>().lock().permissions_event();
    emit(app, "viewer_permissions", snapshot);
    prune_identity_conflicts(app, Some(&effective_relays(&app.state::<AppState>().lock())));
    notify_relays_changed();
    emit_status(app);
}

async fn delete_token() {
    match blocking(|| unattended::delete_company_token(&Active)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) | Err(error) => log::warn!("could not remove the company sign-in: {error}"),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Forgotten {
    Done,
    /// The device joined again meanwhile.
    Stale,
    Failed,
}

/// Take the company out of the saved settings. Both files have to go: either
/// one makes the next start treat this device as managed, and locked.
fn forget_saved(state: &mut RuntimeState, generation: u64) -> Forgotten {
    if state.company.generation() != generation || state.company.joined() {
        return Forgotten::Stale;
    }
    let marker = state.config.set_company(None).is_ok();
    let settings = state.company.remove_saved().is_ok();
    if marker && settings { Forgotten::Done } else { Forgotten::Failed }
}

/// Retry [`forget_saved`] (a full disk, a file held open by a scanner). The
/// device token stays until it works: if this app closes first, the next
/// start asks the console with it and learns again that it was removed.
async fn keep_forgetting(app: AppHandle, generation: u64) {
    for attempt in 0u32.. {
        tokio::time::sleep(Duration::from_secs(2 << attempt.min(8))).await;
        let _turn = TURN.lock().await;
        match forget_saved(&mut app.state::<AppState>().lock(), generation) {
            Forgotten::Failed => {}
            Forgotten::Stale => return,
            Forgotten::Done => break,
        }
    }
    let _turn = TURN.lock().await;
    if app.state::<AppState>().lock().company.generation() == generation { delete_token().await; }
}

/// Turn off what the company no longer allows a connected viewer, in
/// `state`. Returns the permissions turned off and whether the viewer itself
/// is no longer allowed; its session is told to end.
fn restrict_session(state: &mut RuntimeState) -> (Vec<&'static str>, bool) {
    let Some(hosted) = &state.hosted else { return (Vec::new(), false) };
    let end = !state.company.admits(&hosted.peer_id, &hosted.origin);
    let turned_off: Vec<&'static str> = state.company.blocked_capabilities().into_iter()
        .filter(|capability| state.viewer_permissions.flag(capability).is_some_and(|flag| flag.swap(false, Ordering::Relaxed)))
        .collect();
    if end {
        if let Some(tx) = state.disconnect_viewer.take() {
            let _ = tx.send(());
        }
    }
    (turned_off, end)
}

/// Apply changed company settings to the session running now. Permissions
/// and who may be connected apply at once; allowed hours, the idle timeout
/// and recording apply from the next session, as they do when the user
/// changes their own.
fn enforce_live(app: &AppHandle) {
    let (turned_off, ended, event, peer, verified) = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        let (turned_off, ended) = restrict_session(&mut state);
        (turned_off, ended, state.permissions_event(), state.hosted.as_ref().map(|hosted| hosted.peer_id.clone()), state.hosted_verified)
    };
    emit(app, "viewer_permissions", event);
    if turned_off.contains(&"forwarding") {
        tunnel::close_streams(app.state::<Arc<tunnel::TunnelManager>>().inner());
    }
    for capability in turned_off {
        let change = format!("{capability} blocked");
        let mut event = AuditEvent::new(audit_kind::PERMISSION_CHANGED, peer.clone()).with_detail(format!("{change} by company policy"));
        event.verified = verified;
        write_audit(app, &event);
        emit_activity(app, "permission", change);
    }
    if ended {
        emit_activity(app, "session", "the company no longer lets this viewer connect");
    }
}

pub(crate) fn status(app: &AppHandle) -> CompanyStatus {
    let unsent = app.state::<AuditQueue>().len();
    let state = app.state::<AppState>();
    let state = state.lock();
    let mut status = state.company.status(unsent);
    if crate::host_status() != "offline" { status.relays_online = state.company.relay_urls().unwrap_or_default().into_iter().filter(|url| state.relays_online.contains(url)).collect(); }
    status.saved_passwords = state.config.config.company_passwords.clone();
    status
}

pub(crate) fn emit_status(app: &AppHandle) {
    emit(app, "company_status", status(app));
}

#[tauri::command]
pub(crate) fn get_company_status(app: AppHandle) -> CompanyStatus {
    status(&app)
}

/// The name the join form suggests for this device.
#[tauri::command]
pub(crate) fn suggested_device_name() -> String {
    hostname()
}

#[tauri::command]
pub(crate) async fn sync_company_now(app: AppHandle) -> Result<CompanyStatus, String> {
    let next = {
        let _turn = TURN.lock().await;
        sync_once(&app).await
    };
    if next != Next::Stop {
        start_after(&app, Some(next));
    }
    Ok(status(&app))
}

#[tauri::command]
pub(crate) async fn join_company(app: AppHandle, console_url: String, code: String, device_name: String) -> Result<CompanyStatus, String> {
    let turn = TURN.lock().await;
    let origin = console_origin(&console_url)?;
    let code = code.trim().to_owned();
    if code.is_empty() || code.len() > MAX_CODE_LEN || code.chars().any(char::is_control) {
        return Err("Enter the enrollment code your administrator gave you.".into());
    }
    let peer_id = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        may_join(&state, &origin)?;
        state.config.ensure_identity()
    };
    let name = Some(clean_text(&device_name, MAX_NAME_CHARS)).filter(|name| !name.is_empty()).unwrap_or_else(hostname);
    let console = Console::new(&origin)?;
    let version = app.package_info().version.to_string();
    // Before the code is used up: if the user declines, nothing has changed.
    let service = windows_service::begin_join().await?;
    let request = EnrollRequest { code: &code, peer_id: &peer_id, name: &name, os: std::env::consts::OS, app_version: &version };
    let enrolled = console.enroll(&request).await.map_err(|error| error.text())?;
    let token = enrolled.device_token;
    if token.is_empty() || token.len() > MAX_TOKEN_LEN || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        return Err("The company console sent an answer OpenDesk doesn't understand.".into());
    }
    let saved = token.clone();
    if let Err(error) = blocking(move || unattended::save_company_token(&Active, &saved)).await.and_then(|saved| saved) {
        // Without a saved sign-in this would be gone at the next start, so
        // give the seat back.
        let _ = console.leave(&token).await;
        return Err(error);
    }
    log::info!("joined a company as device {}", clean_text(&enrolled.device_id, 64));
    let dir = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        state.company.join(origin, &enrolled.org_name);
        let marker = state.company.marker();
        let _ = state.config.set_company(marker);
        state.company.dir().to_owned()
    };
    app.state::<AuditQueue>().open(&dir);
    let next = sync_once(&app).await;
    // Also when that failed: the device is locked then.
    enforce_live(&app);
    if let Err(error) = service.finish(&app).await {
        emit(&app, "error", crate::ErrorEvent { message: error });
    }
    drop(turn);
    start_after(&app, Some(next));
    Ok(status(&app))
}

/// Joining again is only for repairing a lost sign-in, and with the same
/// console, so it can't be used to leave.
fn may_join(state: &RuntimeState, origin: &str) -> Result<(), String> {
    let Some(marker) = state.company.marker() else { return Ok(()) };
    if !state.company.needs_rejoin {
        return Err(format!("This device is already in {}. Leave it first.", marker.org_name));
    }
    if !marker.console_url.is_empty() && marker.console_url != origin {
        return Err(format!("This device belongs to {}. Join again at {}.", marker.org_name, marker.console_url));
    }
    Ok(())
}

/// What to do about the console's answer to a leave request.
#[derive(Debug, PartialEq, Eq)]
enum Leave {
    /// Gone. The text, if any, is something the user should still do.
    Done(Option<String>),
    Refused(String),
}

fn decide_leave(answer: Result<(), ConsoleError>, allowed_by_policy: bool) -> Leave {
    let error = match answer {
        Ok(()) => return Leave::Done(None),
        Err(error) if error.is_removed() => return Leave::Done(None),
        Err(error) => error,
    };
    if matches!(&error, ConsoleError::Refused { code, .. } if code == "leave_forbidden") {
        return Leave::Refused(error.text());
    }
    if !allowed_by_policy {
        return Leave::Refused(format!("{} This device can only leave with the console's consent.", error.text()));
    }
    // The company lets devices leave, so an outage doesn't hold this one.
    Leave::Done(Some("This device left, but the company console couldn't be told. Ask your administrator to remove it there.".into()))
}

/// Leave the company. Returns what the user should still do, if anything.
#[tauri::command]
pub(crate) async fn leave_company(app: AppHandle) -> Result<Option<String>, String> {
    let _turn = TURN.lock().await;
    let (marker, service_matched, allowed) = {
        let state = app.state::<AppState>();
        let state = state.lock();
        let marker = state.company.marker().ok_or("This device isn't in a company.")?;
        (marker, service_matches(&state), state.company.policy().is_some_and(|policy| !policy.prevent_leave))
    };
    let answer = match (read_token().await, Console::new(&marker.console_url)) {
        (Lookup::Found(token), Ok(console)) => {
            // What happened while managed still belongs in the company's log.
            let _ = tokio::time::timeout(Duration::from_secs(10), upload_audit(&console, &token, audit_source(), app.state::<AuditQueue>().inner())).await;
            console.leave(&token).await
        }
        (Lookup::Unavailable(message), _) | (_, Err(message)) => Err(ConsoleError::Unreachable(message)),
        (Lookup::Missing, _) => Err(ConsoleError::Unreachable(REJOIN.into())),
    };
    match decide_leave(answer, allowed) {
        Leave::Done(note) => {
            forget(&app).await;
            let told = note.is_none();
            let service = windows_service::push_settings(&app).await.err().map(|error| {
                if told && service_matched {
                    service_forgets_too(&app);
                    format!("{error} The Windows sign-in service keeps {}'s settings until it next asks the console, within the hour.", marker.org_name)
                } else {
                    format!("{error} The Windows sign-in service still follows {}. Update it under Access.", marker.org_name)
                }
            });
            let notes: Vec<String> = note.into_iter().chain(service).collect();
            Ok((!notes.is_empty()).then(|| notes.join(" ")))
        }
        Leave::Refused(message) => Err(message),
    }
}

/// The user asked to connect while the company's relays have no pass yet.
pub(crate) const WAITING: &str = "Still getting this device's access from the company console. Try again in a moment.";

#[cfg(test)]
mod tests;

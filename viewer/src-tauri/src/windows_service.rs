//! The opt-in Windows sign-in service: what the app does with it. What it
//! runs on is in `setup`, the Windows side in `platform`, and how it fits
//! together in docs/WINDOWS_SERVICE.md.
//!
//! The service hosts under the same ID as the app of the user who set it up,
//! so only one of them may register: the app stands down while the service
//! runs and takes over again when it stops.

pub(crate) mod setup;
#[cfg(windows)]
mod platform;
#[cfg(not(windows))]
#[path = "windows_service/other.rs"]
mod platform;

#[cfg(windows)]
pub use platform::run_windows_service;
pub(crate) use platform::{is_service_host, run_helper};
#[cfg(windows)]
pub(crate) use platform::{load_service_config, open_service_folder, use_service_for_secure_attention, watch_service};

use crate::{
    config::Config,
    emit,
    unattended::{self, Keyring, Lookup, SecretStore},
    AppState,
};
use setup::{needs_update, new_setup_id, record_after, CompanySetup, Installed, Order, Setup};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
use tauri::{AppHandle, Manager};

/// One change to the service at a time.
static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// The app would be hosting if the service weren't.
static STOOD_DOWN: AtomicBool = AtomicBool::new(false);
const WATCH_EVERY: Duration = Duration::from_secs(5);

/// Why the elevated helper didn't do its work.
#[cfg_attr(not(windows), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HelperError {
    /// The user said no to Windows' administrator prompt.
    Declined,
    Failed(String),
}

impl HelperError {
    fn text(self) -> String {
        match self {
            Self::Declined => "Nothing was changed: Windows' administrator prompt was declined.".into(),
            Self::Failed(reason) => reason,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct ServiceStatus {
    supported: bool,
    installed: bool,
    running: bool,
    /// Why the service should be set up again, for the user.
    needs_update: Option<String>,
    /// A policy on this computer keeps the service from sending Ctrl+Alt+Del.
    ctrl_alt_del_blocked: bool,
}

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work).await.map_err(|error| error.to_string())
}

fn installed() -> Option<Installed> {
    platform::installed().unwrap_or_else(|error| {
        log::warn!("could not ask Windows about the sign-in service: {error}");
        None
    })
}

/// [`installed`] where a wrong "no" would leave the service behind.
async fn surely_installed() -> Result<Option<Installed>, String> {
    blocking(platform::installed).await?.map_err(|error| format!("Nothing was changed: Windows didn't say whether the sign-in service is on ({error}). Try again."))
}

fn describe(installed: Option<&Installed>, config: &Config, app_version: &str) -> ServiceStatus {
    ServiceStatus {
        supported: cfg!(windows),
        installed: installed.is_some(),
        running: installed.is_some_and(|service| service.running),
        needs_update: installed.and_then(|service| needs_update(service, config, app_version)).map(str::to_owned),
        ctrl_alt_del_blocked: installed.is_some() && platform::ctrl_alt_del_blocked(),
    }
}

async fn status(app: &AppHandle) -> Result<ServiceStatus, String> {
    let installed = blocking(installed).await?;
    let state = app.state::<AppState>();
    let state = state.lock();
    Ok(describe(installed.as_ref(), &state.config.config, &app.package_info().version.to_string()))
}

async fn emit_status(app: &AppHandle) {
    if let Ok(status) = status(app).await { emit(app, "windows_service_status", status); }
}

/// The settings as they are, and the company's.
fn snapshot(app: &AppHandle) -> (Config, Option<serde_json::Value>) {
    let state = app.state::<AppState>();
    let state = state.lock();
    let mut config = state.config.config.clone();
    config.company = state.company.marker();
    (config, state.company.saved())
}

/// Secrets about to be saved, where they differ from the saved ones.
#[derive(Default)]
pub(crate) struct NewSecrets {
    pub(crate) password: Option<String>,
    pub(crate) totp: Option<String>,
}

/// Everything the service needs, taking what isn't in `new` from `store`.
fn build_setup(store: &impl SecretStore, app_version: &str, config: &Config, company: Option<serde_json::Value>, new: NewSecrets) -> Result<Setup, String> {
    let need = |lookup: Lookup, missing: &str| match lookup {
        Lookup::Found(secret) => Ok(secret),
        Lookup::Missing => Err(missing.to_owned()),
        Lookup::Unavailable(message) => Err(message),
    };
    if !config.unattended_enabled {
        return Err("Turn on unattended access first. Nobody can approve a connection at the Windows sign-in screen.".into());
    }
    let password = match new.password {
        Some(password) => password,
        None => need(unattended::read_password(store), "The unattended access password is missing. Enter it again and save, then try again.")?,
    };
    let totp_secret = match (config.unattended_twofa_enabled, new.totp) {
        (false, _) => None,
        (true, Some(secret)) => Some(secret),
        (true, None) => Some(need(unattended::read_totp_secret(store), "The 2FA secret is missing. Turn 2FA off and set it up again, then try again.")?),
    };
    let company = match company {
        Some(settings) => Some(CompanySetup { settings, token: need(unattended::read_company_token(store), "This device's company sign-in is missing. Join the company again first.")? }),
        None => None,
    };
    let mut config = config.for_service();
    config.unattended_password_set = true;
    let setup = Setup { setup_id: new_setup_id(), app_version: app_version.to_owned(), config, password, totp_secret, company };
    setup.check().map_err(|error| format!("The sign-in service can't use these settings: {error}."))?;
    Ok(setup)
}

/// Keep what is known about the service after trying to set it up.
fn settle(app: &AppHandle, setup_id: &str, config: &Config, worked: bool) {
    let now = if worked { None } else { installed() };
    let state = app.state::<AppState>();
    let mut state = state.lock();
    let old = state.config.config.sign_in_service.clone();
    state.config.set_sign_in_service(record_after(old, setup_id, config, worked, now.as_ref()));
}

/// Set the service up with `config` and note what with. Hold [`TURN`].
async fn install_with(app: &AppHandle, config: Config, new: NewSecrets) -> Result<(), String> {
    let company = snapshot(app).1;
    let version = app.package_info().version.to_string();
    let host_app = app.clone();
    blocking(move || {
        let setup = build_setup(&Keyring, &version, &config, company, new)?;
        let setup_id = setup.setup_id.clone();
        // Approved, and before the service starts: two hosts with one ID
        // would throw each other off the relay.
        let result = platform::apply(&Order::Setup(Box::new(setup)), || stand_down(&host_app));
        if result != Err(HelperError::Declined) { settle(&host_app, &setup_id, &config, result.is_ok()); }
        // Stays down if the service runs after all.
        if result.is_err() { resume(&host_app); }
        result.map_err(HelperError::text)
    }).await?
}

/// Remove the service. Hold [`TURN`].
async fn remove(app: &AppHandle) -> Result<(), String> {
    blocking(platform::remove).await?.map_err(HelperError::text)?;
    app.state::<AppState>().lock().config.set_sign_in_service(None);
    let host_app = app.clone();
    blocking(move || resume(&host_app)).await
}

/// Give the service `config` before the caller saves it, so a declined
/// prompt changes neither. Does nothing unless this user set the service up.
/// The service can't go on without unattended access, so turning that off
/// removes it.
pub(crate) async fn push(app: &AppHandle, config: Config, new: NewSecrets) -> Result<(), String> {
    if !cfg!(windows) { return Ok(()); }
    let _turn = TURN.lock().await;
    let old = snapshot(app).0;
    let Some(record) = old.sign_in_service.clone() else { return Ok(()) };
    if surely_installed().await?.is_none_or(|service| !record.owns(&service)) { return Ok(()); }
    if new.password.is_none() && new.totp.is_none() && record.matches(&config) { return Ok(()); }
    let result = if config.unattended_enabled { install_with(app, config, new).await } else { remove(app).await };
    emit_status(app).await;
    result
}

/// [`push`] the settings as they are now.
pub(crate) async fn push_settings(app: &AppHandle) -> Result<(), String> { push(app, snapshot(app).0, NewSecrets::default()).await }

/// A join with the service installed. Windows asks for an administrator
/// before anything else happens, so declining leaves everything as it was.
pub(crate) struct Join {
    _turn: tokio::sync::MutexGuard<'static, ()>,
    helper: Option<platform::Joining>,
}

pub(crate) async fn begin_join() -> Result<Join, String> {
    let turn = TURN.lock().await;
    let helper = if surely_installed().await?.is_some() { Some(blocking(platform::begin_join).await?.map_err(HelperError::text)?) } else { None };
    Ok(Join { _turn: turn, helper })
}

impl Join {
    /// The device is in the company now, so the service follows it too. A
    /// service that can't host for this user is removed: whoever set it up,
    /// it must not stay a way around the company's settings. Dropping a
    /// `Join` instead leaves the service alone.
    pub(crate) async fn finish(self, app: &AppHandle) -> Result<(), String> {
        let Some(helper) = self.helper else { return Ok(()) };
        let (config, company) = snapshot(app);
        let version = app.package_info().version.to_string();
        let host_app = app.clone();
        let (result, done) = blocking(move || match build_setup(&Keyring, &version, &config, company, NewSecrets::default()) {
            Ok(setup) => {
                let setup_id = setup.setup_id.clone();
                stand_down(&host_app);
                let done = helper.finish(&Order::Setup(Box::new(setup)));
                settle(&host_app, &setup_id, &config, done.is_ok());
                if done.is_err() { resume(&host_app); }
                (Ok(()), done)
            }
            Err(error) => {
                let done = helper.finish(&Order::Remove);
                if done.is_ok() { host_app.state::<AppState>().lock().config.set_sign_in_service(None); }
                resume(&host_app);
                (Err(error), done)
            }
        }).await?;
        emit_status(app).await;
        done.map_err(HelperError::text)?;
        result.map_err(|error| format!("The Windows sign-in service was turned off. {error}"))
    }
}

// ---- only one of the app and the service hosts ----

/// Whether this process may host now. Remembers a "no", so hosting starts by
/// itself once the service is gone.
pub(crate) fn may_host() -> bool {
    let allowed = is_service_host() || !installed().is_some_and(|service| service.running);
    STOOD_DOWN.store(!allowed, Ordering::Relaxed);
    allowed
}

/// The user turned hosting off, so it stays off.
pub(crate) fn hosting_not_wanted() { STOOD_DOWN.store(false, Ordering::Relaxed); }

fn is_hosting(app: &AppHandle) -> bool {
    let state = app.state::<AppState>();
    let state = state.lock();
    state.host_thread.is_some() || state.host_starting.is_some()
}

fn stand_down(app: &AppHandle) {
    if !is_hosting(app) { return; }
    log::info!("the sign-in service hosts now; standing down");
    crate::stop_hosting(app.state(), app.clone());
    STOOD_DOWN.store(true, Ordering::Relaxed);
}

fn resume(app: &AppHandle) {
    if !STOOD_DOWN.swap(false, Ordering::Relaxed) { return; }
    if let Err(error) = crate::start_hosting(app.state(), app.clone()) { log::warn!("could not start hosting again: {error}"); }
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    Nothing,
    StandDown,
    Resume,
}

/// What to do about hosting after looking at the service. It has to be gone
/// twice in a row: it stops for a moment when it is updated.
fn step(running: bool, hosting: bool, stood_down: bool, gone: &mut u32) -> Step {
    *gone = if running { 0 } else { gone.saturating_add(1) };
    match (running, hosting) {
        (true, true) => Step::StandDown,
        (false, false) if stood_down && *gone >= 2 => Step::Resume,
        _ => Step::Nothing,
    }
}

/// Keep an eye on the service, which can start, stop or be removed outside
/// this app.
pub(crate) fn watch(app: AppHandle) {
    if !cfg!(windows) { return; }
    tauri::async_runtime::spawn(async move {
        let (mut gone, mut last) = (0, None);
        loop {
            tokio::time::sleep(WATCH_EVERY).await;
            let Ok(_turn) = TURN.try_lock() else { continue };
            let host_app = app.clone();
            let _ = blocking(move || {
                let running = installed().is_some_and(|service| service.running);
                match step(running, is_hosting(&host_app), STOOD_DOWN.load(Ordering::Relaxed), &mut gone) {
                    Step::Nothing => {}
                    Step::StandDown => stand_down(&host_app),
                    Step::Resume => resume(&host_app),
                }
                gone
            }).await.map(|next| gone = next);
            if let Ok(now) = status(&app).await {
                if last.as_ref() != Some(&now) {
                    emit(&app, "windows_service_status", now.clone());
                    last = Some(now);
                }
            }
        }
    });
}

#[tauri::command]
pub(crate) async fn windows_service_status(app: AppHandle) -> Result<ServiceStatus, String> { status(&app).await }

/// Set the service up, or bring it up to date.
#[tauri::command]
pub(crate) async fn install_windows_service(app: AppHandle) -> Result<ServiceStatus, String> {
    let _turn = TURN.lock().await;
    let config = snapshot(&app).0;
    install_with(&app, config, NewSecrets::default()).await?;
    status(&app).await
}

#[tauri::command]
pub(crate) async fn uninstall_windows_service(app: AppHandle) -> Result<ServiceStatus, String> {
    let _turn = TURN.lock().await;
    remove(&app).await?;
    status(&app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_one_of_the_app_and_the_service_hosts() {
        let mut gone = 0;
        assert_eq!(step(true, true, false, &mut gone), Step::StandDown);
        assert_eq!(step(true, false, true, &mut gone), Step::Nothing);
        // Stopping for a moment to be updated is not the end of it.
        assert_eq!(step(false, false, true, &mut gone), Step::Nothing);
        assert_eq!(step(true, false, true, &mut gone), Step::Nothing);
        assert_eq!(step(false, false, true, &mut gone), Step::Nothing);
        assert_eq!(step(false, false, true, &mut gone), Step::Resume);
        // Hosting the user turned off stays off.
        assert_eq!(step(false, false, false, &mut gone), Step::Nothing);
        assert_eq!(step(false, true, false, &mut gone), Step::Nothing);
    }
}

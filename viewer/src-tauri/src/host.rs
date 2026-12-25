//! Hosting: relay registration, pairing requests, and the host session loop.

use super::*;
use crate::company::{self, Origin};
use futures_util::{stream::FuturesUnordered, StreamExt};
use host_core::relay_client::Relay;

/// The hosting slot is free only when no host thread is running and no
/// `start_hosting` registration is in flight.
pub(crate) fn can_reserve_host_slot(host_thread_running: bool, host_starting: bool) -> bool {
    !host_thread_running && !host_starting
}

/// Whether `token` still owns the in-flight hosting reservation.
pub(crate) fn owns_host_reservation(reservation: Option<&HostReservation>, token: &Arc<()>) -> bool {
    reservation.is_some_and(|reservation| Arc::ptr_eq(&reservation.token, token))
}

/// Admit `decision_tx` as the pending pairing request. Only one request may
/// wait for a user decision: if a live one is already pending, the newcomer is
/// handed back so the caller can reject it (the first keeps its UI prompt). A
/// stale sender whose requester already went away does not block new requests.
pub(crate) fn admit_pending_request(
    slot: &mut Option<oneshot::Sender<bool>>,
    decision_tx: oneshot::Sender<bool>,
) -> Result<(), oneshot::Sender<bool>> {
    if slot.as_ref().is_some_and(|existing| !existing.is_closed()) {
        return Err(decision_tx);
    }
    *slot = Some(decision_tx);
    Ok(())
}

#[tauri::command]
pub(crate) fn respond_to_request(
    state: tauri::State<'_, AppState>,
    peer_id: String,
    allow: bool,
    always: bool,
) -> Result<(), String> {
    let mut state = state.lock();
    // While the company decides who may connect, the user's list is unused.
    if always && allow && peer_id != "unknown" && !state.company.manages_viewers() {
        state
            .config
            .add_allow(&peer_id)
            .map_err(|e| e.to_string())?;
    }
    state
        .pending_request
        .take()
        .ok_or_else(|| "no incoming request".to_string())?
        .send(allow)
        .map_err(|_| "incoming request expired".into())
}

/// Per-session host credentials and policy. Read fresh for every pairing so a
/// rotated password or a changed unattended/2FA setting applies to the next
/// session of a long-lived hosting loop instead of the value from when
/// hosting started.
pub(crate) struct HostSessionParams {
    pub(crate) password: String,
    /// A second accepted password. When unattended access is on, the rotating
    /// session password is accepted alongside the unattended one, so either
    /// connects.
    pub(crate) session_password: Option<String>,
    pub(crate) unattended_enabled: bool,
    pub(crate) twofa_enabled: bool,
    pub(crate) totp_secret: Option<String>,
    /// Why unattended access is on but can't be used for this session.
    pub(crate) unattended_problem: Option<String>,
    pub(crate) allow_virtual_displays: bool,
}

pub(crate) fn host_session_params(s: &mut RuntimeState) -> HostSessionParams {
    // A keyring failure deliberately disables unattended approval for this
    // session and uses the normal manual-accept PAKE path; the problem is
    // shown to the user when the session starts.
    let check = unattended::check_config(&s.config.config);
    let unattended_enabled = check.ready();
    let twofa_enabled = unattended_enabled && s.config.config.unattended_twofa_enabled;
    // With unattended access on, accept its password and the rotating session
    // password; otherwise the session password is the only one. Nobody sees
    // the sign-in service's session password, so there it isn't accepted.
    let (password, session_password) = match check.password {
        Some(unattended) => (unattended, (!windows_service::is_service_host()).then(|| current_password(s))),
        None => (current_password(s), None),
    };
    let allow_virtual_displays = s.config.config.allow_virtual_displays;
    HostSessionParams { password, session_password, unattended_enabled, twofa_enabled, totp_secret: check.totp_secret, unattended_problem: check.problem, allow_virtual_displays }
}

/// Wakes hosting loops when the saved relay list or the device ID changes,
/// so a parked registration moves over right away instead of at its next
/// renewal.
fn relays_changed() -> &'static tokio::sync::Notify {
    static RELAYS_CHANGED: std::sync::OnceLock<tokio::sync::Notify> = std::sync::OnceLock::new();
    RELAYS_CHANGED.get_or_init(tokio::sync::Notify::new)
}

/// Call after saving a new relay list or ID: every hosting loop re-registers.
pub(crate) fn notify_relays_changed() {
    relays_changed().notify_waiters();
}

/// The relay identity a hosting loop registers under. It is re-read from the
/// config before every attempt, so a new ID applies to the next registration.
/// Re-registering with the same token is accepted by the relay's ownership
/// lease, so a host can come back after every session.
#[derive(Clone)]
pub(crate) struct HostRegistration {
    pub(crate) id: String,
    pub(crate) token: String,
}

/// The relays to try next: the saved list minus those that refused this
/// device's ID, or the whole list again once every relay has refused it.
pub(crate) fn relays_to_try(relays: &[Relay], refused: &[String]) -> Vec<Relay> {
    let usable: Vec<Relay> = relays.iter().filter(|relay| !refused.contains(&relay.url)).cloned().collect();
    if usable.is_empty() { relays.to_vec() } else { usable }
}

/// What the user is told when `relay` refuses ID `id`. `in_use` means the
/// relay saw another live connection with this device's own ID and token;
/// otherwise the ID belongs to someone else's token there.
pub(crate) fn identity_conflict(relay: &str, id: &str, in_use: bool, registered_here: bool) -> IdentityConflict {
    let message = if in_use {
        format!("Another computer is online with ID {id} on {relay}. It is probably a copy of this one, such as a cloned disk or virtual machine. Get a new ID on one of them.")
    } else if registered_here {
        format!("ID {id} now belongs to another device on {relay}, probably because this one was offline long enough for the relay to release it. Get a new ID to be reachable there again.")
    } else {
        format!("ID {id} belongs to another device on {relay}, so this device can't be reached through that relay. Remove it from your relays or get a new ID.")
    };
    IdentityConflict { relay: relay.to_owned(), kind: if in_use { "in_use" } else { "taken" }, message }
}

/// Replace `relay`'s entry in the conflict list (`None` clears it) and tell
/// the UI if anything changed.
pub(crate) fn set_identity_conflict(app: &AppHandle, relay: &str, conflict: Option<IdentityConflict>) {
    let conflicts = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        let before = state.identity_conflicts.clone();
        state.identity_conflicts.retain(|known| known.relay != relay);
        state.identity_conflicts.extend(conflict);
        if state.identity_conflicts == before { return; }
        state.identity_conflicts.clone()
    };
    emit(app, "identity_conflicts", IdentityConflictsEvent { conflicts });
}

/// Keep only conflicts for relays still in `relays` (`None`: drop all).
pub(crate) fn prune_identity_conflicts(app: &AppHandle, relays: Option<&[String]>) {
    let conflicts = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        let before = state.identity_conflicts.len();
        state.identity_conflicts.retain(|conflict| relays.is_some_and(|relays| relays.contains(&conflict.relay)));
        if state.identity_conflicts.len() == before { return; }
        state.identity_conflicts.clone()
    };
    emit(app, "identity_conflicts", IdentityConflictsEvent { conflicts });
}

/// This host now waits on the company relay `url`.
fn relay_up(app: &AppHandle, url: &str) {
    let (first, changed) = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        state.relays_failing.remove(url);
        let first = state.relays_online.is_empty();
        (first, state.relays_online.insert(url.to_owned()))
    };
    if first { emit_host_status(app, "online"); }
    if changed { company::sync::emit_status(app); }
}

/// This host lost, or never reached, the company relay `url`, one of `all`.
/// The user hears about it once none of them works.
fn relay_down(app: &AppHandle, url: &str, all: usize, failure: &str) {
    let (changed, unreachable) = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        let changed = state.relays_online.remove(url);
        let news = state.relays_failing.insert(url.to_owned());
        (changed, news && state.relays_failing.len() >= all)
    };
    log::info!("not waiting on the company relay {url}: {failure}");
    if changed { company::sync::emit_status(app); }
    if unreachable {
        emit(app, "error", ErrorEvent { message: registration_failure(failure) });
        emit_host_status(app, "connecting");
    }
}

/// Start over with which company relays work.
fn reset_relays(app: &AppHandle) {
    let state = app.state::<AppState>();
    let mut state = state.lock();
    state.relays_online.clear();
    state.relays_failing.clear();
}

fn registration_failure(failure: &str) -> String {
    host_core::relay_client::refusal_message(failure).map_or_else(|| format!("{failure}; retrying host registration"), str::to_owned)
}

/// What to do after `relay` refused this device's ID with `error`. Returns
/// true if a new ID was picked, since nobody knows this one yet; otherwise the
/// ID is kept and the conflict shown.
fn id_refused(app: &AppHandle, relay: &str, id: &str, error: &str) -> bool {
    let (replaced, registered_here) = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        let registered_here = state.config.is_registered_on(relay);
        (state.config.replace_colliding_id(), registered_here)
    };
    if let Some(id) = replaced {
        log::info!("device ID was refused by the relay before it was ever used; switched to a new one");
        emit(app, "identity_changed", IdentityChangedEvent { id });
        company::sync::wake();
        return true;
    }
    set_identity_conflict(app, relay, Some(identity_conflict(relay, id, host_core::relay_client::is_id_in_use(error), registered_here)));
    false
}

/// How waiting on a company's relays ended.
enum Waited {
    Paired(Box<PairedHost>),
    /// The ID or the relays changed.
    StartOver,
    /// This loop no longer owns the hosting slot.
    Stopped,
}

/// Wait on the company relay `url`, one of `all`, renewing the registration
/// and retrying until a viewer pairs there.
async fn wait_on_relay(app: &AppHandle, registration: &HostRegistration, url: &str, all: usize, still_hosting: &impl Fn() -> bool) -> Waited {
    use host_core::relay_client::{await_pairing, is_id_in_use, is_id_taken, is_pass_refused, refusal_retry_after, register_host, settle_registration, REGISTRATION_SETTLE};
    let mut backoff = host_core::reconnect::HostRegistrationBackoff::new();
    loop {
        tokio::time::sleep(backoff.delay()).await;
        if !still_hosting() { return Waited::Stopped; }
        // Re-read each time: passes are replaced before they expire.
        let relay = app.state::<AppState>().lock().company.relays(&registration.id).into_iter().flatten().find(|relay| relay.url == url);
        let Some(relay) = relay else { return Waited::StartOver };
        let failure = match register_host(std::slice::from_ref(&relay), &registration.id, &registration.token).await {
            Err(error) => {
                backoff.record_failure();
                error
            }
            Ok((relay, mut ws)) => {
                let parked_at = Instant::now();
                match settle_registration(&mut ws, REGISTRATION_SETTLE).await {
                    Err(error) => {
                        if (is_id_taken(&error) || is_id_in_use(&error)) && id_refused(app, url, &registration.id, &error) { return Waited::StartOver; }
                        if is_pass_refused(&error) { company::sync::request_new_passes(); }
                        match refusal_retry_after(&error) {
                            Some(wait) => backoff.record_refusal(wait),
                            None => backoff.record_failure(),
                        }
                        error
                    }
                    Ok(early) => {
                        app.state::<AppState>().lock().config.mark_registered_on(url);
                        set_identity_conflict(app, url, None);
                        relay_up(app, url);
                        let paired = match early {
                            Some(pairing) => Ok(pairing),
                            None => await_pairing(&mut ws).await,
                        };
                        match paired {
                            Ok(pairing) => {
                                let origin = Origin { verified: relay.pass.is_some() && pairing.viewer_verified, relay: relay.url };
                                return Waited::Paired(Box::new(PairedHost { ws, pairing, origin }));
                            }
                            Err(error) => {
                                backoff.record_parked_then_closed(parked_at.elapsed());
                                // It expired normally; renew it quietly.
                                if backoff.consecutive_failures() == 0 { continue; }
                                error
                            }
                        }
                    }
                }
            }
        };
        relay_down(app, url, all, &failure);
    }
}

/// Wait on all of a company's `relays` until a viewer pairs on one, and leave
/// the others. Viewers pick the relay with the shortest way to this host.
async fn wait_on_relays(app: &AppHandle, registration: &HostRegistration, relays: &[Relay], still_hosting: &impl Fn() -> bool) -> Waited {
    reset_relays(app);
    let waited = {
        let mut waiting: FuturesUnordered<_> = relays.iter().map(|relay| wait_on_relay(app, registration, &relay.url, relays.len(), still_hosting)).collect();
        waiting.next().await.unwrap_or(Waited::StartOver)
    };
    reset_relays(app);
    if let Waited::Paired(paired) = &waited {
        app.state::<AppState>().lock().relays_online.insert(paired.origin.relay.clone());
        company::sync::emit_status(app);
    }
    waited
}

/// A viewer that paired with this host, and the relay it came through.
pub(crate) struct PairedHost {
    ws: host_core::relay_client::RelayWebSocket,
    pairing: host_core::relay_client::Pairing,
    origin: Origin,
}

/// How long to wait for the company's passes before looking again. A sync
/// that brings them ends the wait early.
const PASS_WAIT: Duration = Duration::from_secs(5);
/// Tell the user after this many of those waits.
const PASS_WAITS_BEFORE_ERROR: u32 = 4;

/// Connect to the relay, register, and wait for a viewer to pair, retrying
/// with capped exponential backoff until a pairing arrives. Returns `None`
/// once `still_hosting` reports that this loop no longer owns the hosting
/// slot. Callers may also cancel by dropping the future (task abort or a
/// `select!` on the host thread's stop signal).
///
/// Registration uses the user's relay list in order (first that works wins),
/// or all of the company's relays if it has any (see [`wait_on_relays`]),
/// and starts over at once when [`notify_relays_changed`] reports a new list.
/// A relay that refuses the ID is skipped while others are left: a new ID
/// is picked if no relay has accepted this one yet, otherwise the ID is kept
/// and the refusal is shown as an identity conflict.
///
/// Status: "online" when a registration is parked on the relay; "connecting"
/// (plus one error event per failure streak) while registration is failing.
/// A healthy registration that the relay expires (its pairing timeout), or
/// that goes quiet after sleep or a network change, is renewed silently so
/// the UI stays "online". A relay refusal with a known code is shown in
/// plain words; rate limits wait until the relay can say yes.
pub(crate) async fn register_host_until_paired(
    app: &AppHandle,
    registration: &mut HostRegistration,
    still_hosting: impl Fn() -> bool,
) -> Option<PairedHost> {
    use host_core::relay_client::{
        await_pairing, is_id_in_use, is_id_taken, is_pass_refused, refusal_retry_after, register_host, settle_registration,
        REGISTRATION_SETTLE,
    };
    let mut backoff = host_core::reconnect::HostRegistrationBackoff::new();
    let mut online = false;
    // Relays that refused the ID during this loop.
    let mut refused: Vec<String> = Vec::new();
    let mut pass_waits = 0u32;
    loop {
        // Created before the attempt so a change saved while connecting is
        // not missed (a Notified future counts from creation).
        let relay_change = relays_changed().notified();
        tokio::pin!(relay_change);
        let delay = backoff.delay();
        if !delay.is_zero() {
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = &mut relay_change => {
                    backoff = host_core::reconnect::HostRegistrationBackoff::new();
                    refused.clear();
                    continue;
                }
            }
        }
        if !still_hosting() {
            return None;
        }
        // Re-read per attempt so a relay or identity change applies to the
        // next registration.
        let (relays, company_relays) = {
            let state = app.state::<AppState>();
            let state = state.lock();
            registration.id.clone_from(&state.config.config.id);
            registration.token.clone_from(&state.config.config.registration_token);
            let relays = state.company.relays_or(&state.config.config.relay_urls, &registration.id).map(|relays| relays_to_try(&relays, &refused));
            (relays, state.company.relay_urls().is_some())
        };
        let relays = match relays {
            Ok(relays) => relays,
            // The company's relays need passes, and the first sync since
            // the start or an ID change is still to come.
            Err(waiting) => {
                if online {
                    emit_host_status(app, "connecting");
                    online = false;
                }
                pass_waits += 1;
                if pass_waits == PASS_WAITS_BEFORE_ERROR {
                    emit(app, "error", ErrorEvent { message: format!("This device can't be reached yet. {waiting}") });
                }
                tokio::select! {
                    _ = tokio::time::sleep(PASS_WAIT) => {}
                    _ = &mut relay_change => {}
                }
                continue;
            }
        };
        pass_waits = 0;
        if company_relays {
            let waited = tokio::select! {
                waited = wait_on_relays(app, registration, &relays, &still_hosting) => waited,
                _ = &mut relay_change => Waited::StartOver,
            };
            match waited {
                Waited::Paired(paired) => return Some(*paired),
                Waited::Stopped => return None,
                Waited::StartOver => {
                    reset_relays(app);
                    emit_host_status(app, "connecting");
                    online = false;
                    backoff = host_core::reconnect::HostRegistrationBackoff::new();
                    refused.clear();
                    continue;
                }
            }
        }
        let failure = match register_host(&relays, &registration.id, &registration.token).await {
            Err(error) => {
                backoff.record_failure();
                error
            }
            Ok((relay, mut ws)) => {
                let parked_at = Instant::now();
                // The relay never acknowledges a registration; it only
                // refuses one, right away. Wait for that before trusting it.
                let settled = tokio::select! {
                    settled = settle_registration(&mut ws, REGISTRATION_SETTLE) => settled,
                    _ = &mut relay_change => {
                        backoff = host_core::reconnect::HostRegistrationBackoff::new();
                        refused.clear();
                        continue;
                    }
                };
                match settled {
                    Err(error) if is_id_taken(&error) || is_id_in_use(&error) => {
                        if id_refused(app, &relay.url, &registration.id, &error) { continue; }
                        if !refused.contains(&relay.url) {
                            refused.push(relay.url);
                        }
                        backoff.record_failure();
                        error
                    }
                    Err(error) => {
                        if is_pass_refused(&error) {
                            company::sync::request_new_passes();
                        }
                        match refusal_retry_after(&error) {
                            // Try the other relays now; come back to this
                            // one only once its limit can have cleared.
                            Some(wait) => {
                                if !refused.contains(&relay.url) {
                                    refused.push(relay.url);
                                }
                                if relays.iter().any(|relay| !refused.contains(&relay.url)) {
                                    backoff.record_failure();
                                } else {
                                    backoff.record_refusal(wait);
                                }
                            }
                            None => backoff.record_failure(),
                        }
                        error
                    }
                    Ok(early) => {
                        app.state::<AppState>().lock().config.mark_registered_on(&relay.url);
                        set_identity_conflict(app, &relay.url, None);
                        if !online {
                            emit_host_status(app, "online");
                            online = true;
                        }
                        let paired = match early {
                            Some(pairing) => Ok(pairing),
                            None => tokio::select! {
                                biased;
                                paired = await_pairing(&mut ws) => paired,
                                _ = &mut relay_change => {
                                    log::info!("relay list or device ID changed; re-registering");
                                    backoff = host_core::reconnect::HostRegistrationBackoff::new();
                                    refused.clear();
                                    continue;
                                }
                            },
                        };
                        match paired {
                            Ok(pairing) => {
                                let origin = Origin { verified: relay.pass.is_some() && pairing.viewer_verified, relay: relay.url };
                                return Some(PairedHost { ws, pairing, origin });
                            }
                            Err(error) => {
                                backoff.record_parked_then_closed(parked_at.elapsed());
                                error
                            }
                        }
                    }
                }
            }
        };
        if backoff.consecutive_failures() == 0 {
            // A long-parked registration expired normally; renew it quietly.
            continue;
        }
        if online || backoff.consecutive_failures() == 1 {
            emit(app, "error", ErrorEvent { message: registration_failure(&failure) });
            emit_host_status(app, "connecting");
        }
        online = false;
    }
}

/// A new ID and token for this device, on the user's request: the way out
/// when a relay has given the old ID to another device or a copy of this
/// one is using it. Hosting re-registers under the new ID right away.
#[tauri::command]
pub(crate) async fn reset_identity(app: AppHandle) -> Result<String, String> {
    let next = app.state::<AppState>().lock().config.config.with_new_identity();
    windows_service::push(&app, next.clone(), windows_service::NewSecrets::default()).await?;
    let id = app.state::<AppState>().lock().config.reset_identity(&next);
    log::info!("device ID replaced at the user's request");
    prune_identity_conflicts(&app, None);
    emit(&app, "identity_changed", IdentityChangedEvent { id: id.clone() });
    // Passes are issued for one ID, so a new one needs new passes.
    company::sync::wake();
    notify_relays_changed();
    Ok(id)
}

#[tauri::command]
pub(crate) fn get_identity_conflicts(state: tauri::State<'_, AppState>) -> Vec<IdentityConflict> {
    state.lock().identity_conflicts.clone()
}

/// Run one paired host session. Returns `true` when the stop signal ended it
/// (stop_hosting/disconnect), `false` when the session ended on its own.
pub(crate) async fn run_paired_host_session(
    app: &AppHandle,
    paired: PairedHost,
    params: HostSessionParams,
    stop_rx: &mut oneshot::Receiver<()>,
) -> HostSessionEnd {
    let PairedHost { ws, pairing, origin } = paired;
    let host_core::relay_client::Pairing { session: ice_session, peer_id, ice_servers, .. } = pairing;
    let started_at = std::time::Instant::now();
    // Set once the viewer has passed the password (and 2FA) checks, which is
    // when host-core asks for approval.
    let authenticated = Arc::new(AtomicBool::new(false));
    let authenticated_flag = authenticated.clone();
    let HostSessionParams { password, session_password, unattended_enabled, twofa_enabled, totp_secret, unattended_problem, allow_virtual_displays } = params;
    let verified = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        state.hosted_verified = state.company.joined().then(|| state.company.vouches_for(&origin));
        state.hosted_verified
    };
    // Read before taking the state lock below; None unless recording is on.
    let recording = host_recording::session_tap(app, &peer_id, verified);
    // Every session starts with all four viewer permissions enabled (minus
    // what the company keeps off), and a
    // fresh per-session disconnect signal distinct from the stop-hosting one.
    let (gates, mut disconnect_rx, admission, known, label) = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        state.start_viewer_permissions();
        state.hosted = Some(HostedSession { peer_id: peer_id.clone(), origin: origin.clone() });
        // Drop any one-shot upload destination from a previous session, so a
        // stale viewer-chosen path can never redirect the next session's file.
        *lock_unpoisoned(&state.upload_dir) = None;
        // Session events (failed logins, Ctrl+Alt+Del, restart, privacy mode)
        // are audited under this viewer's ID and pairing session.
        let audit_app = app.clone();
        let audit_peer = peer_id.clone();
        let audit_session = ice_session.clone();
        let audit: host_core::audit::AuditSink = Arc::new(move |mut event: AuditEvent| {
            event.peer_id.get_or_insert_with(|| audit_peer.clone());
            event.address.get_or_insert_with(|| audit_session.clone());
            event.verified = verified;
            write_audit(&audit_app, &event);
        });
        let (admission, idle_timeout) = access::session_policy(&state, &peer_id, &origin);
        let label = state.company.verified_viewer(&peer_id, &origin).map(|viewer| viewer.label.clone());
        let known = state.config.is_allowed(&peer_id) || label.is_some();
        let gates = host_core::roles::SessionGates {
            control: state.viewer_permissions.control.clone(),
            audio: state.viewer_permissions.audio.clone(),
            audit: Some(audit),
            refusal: admission.refusal(),
            idle_timeout,
            recording,
            ice_servers,
        };
        let (disconnect_tx, disconnect_rx) = oneshot::channel::<()>();
        state.disconnect_viewer = Some(disconnect_tx);
        (gates, disconnect_rx, admission, known, label.filter(|label| !label.is_empty()))
    };
    emit(app, "viewer_permissions", app.state::<AppState>().lock().permissions_event());
    if let Some(problem) = unattended_problem {
        // This connection will need approval; say why before the prompt.
        emit(app, "error", ErrorEvent { message: problem });
    }
    // The viewer's peer ID comes from the relay's pairing message and is not
    // authenticated, so by default an allow-listed ID never skips approval;
    // the prompt only marks it as a known device. The host user can opt in to
    // auto-accepting listed IDs, which still need the password. A company can
    // do the same for its own viewers, but only where its relay checked the ID.
    let auto_accept = admission == host_core::policy::Admission::AutoAccept;
    let remote_id = peer_id.clone();
    let audit_app = app.clone();
    let audit_peer = peer_id.clone();
    let audit_address = ice_session.clone();
    let approve_app = app.clone();
    let (data_ready_tx, data_ready_rx) = oneshot::channel();
    let approve = move || async move {
        authenticated_flag.store(true, Ordering::Relaxed);
        let mut event = AuditEvent::new(audit_kind::SESSION_START, Some(audit_peer));
        event.address = Some(audit_address);
        event.verified = verified;
        write_audit(&audit_app, &event);
        if unattended_enabled || auto_accept {
            emit_host_status(&approve_app, "in_session");
            emit(&approve_app, "session_started", SessionStarted { role: "host", remote_id: peer_id.clone() });
            emit_activity(&approve_app, "session", format!("{} connected", peer_id));
            return true;
        }
        // The sign-in service has nobody to ask.
        if windows_service::is_service_host() { return false; }
        let (decision_tx, decision_rx) = oneshot::channel();
        // Install before emitting so the UI can never answer a
        // prompt whose sender is not yet in place.
        let admitted = admit_pending_request(
            &mut approve_app.state::<AppState>().lock().pending_request,
            decision_tx,
        );
        if let Err(rejected_tx) = admitted {
            // Another request is already awaiting a decision:
            // reject this one and leave the existing prompt.
            let _ = rejected_tx.send(false);
            return false;
        }
        let managed = approve_app.state::<AppState>().lock().company.manages_viewers();
        // A host started at sign-in may be hidden in the tray.
        startup::reveal_if_hidden(&approve_app);
        emit(&approve_app, "incoming_request", IncomingRequest {
            peer_id: peer_id.clone(), fingerprint: "pending".into(), known, label, managed,
        });
        // host-core drops this wait when the viewer leaves or nobody answers
        // in time; the session_ended that follows closes the prompt.
        let allowed = decision_rx.await.unwrap_or(false);
        if allowed {
            emit_host_status(&approve_app, "in_session");
            emit(&approve_app, "session_started", SessionStarted { role: "host", remote_id: peer_id.clone() });
            emit_activity(&approve_app, "session", format!("{} connected", peer_id));
        }
        allowed
    };
    let mut displays = host_core::roles::HostDisplays::platform(allow_virtual_displays);
    let notice_app = app.clone();
    displays.notify = Some(Arc::new(move |notice| emit(&notice_app, "host_notice", HostNoticeEvent { message: display_notice(notice) })));
    let mut session = Box::pin(host_core::roles::run_default_host_session_with_displays(
        ws, &password, session_password.as_deref(), &ice_session, unattended_enabled, twofa_enabled, totp_secret.as_deref(), approve, data_ready_tx, displays, gates,
    ));
    let mut streamed = false;
    // The host user disconnected this viewer but wants to keep hosting; it ends
    // the session like a stop but loops back instead of leaving the loop.
    let mut disconnected = false;
    let result = tokio::select! {
        handle = data_ready_rx => {
            match handle {
                Ok(handle) => {
                    streamed = true;
                    activate_data_channel(app, handle, remote_id.clone(), true);
                    tokio::select! {
                        result = &mut session => Some(result),
                        _ = &mut *stop_rx => None,
                        _ = &mut disconnect_rx => { disconnected = true; None }
                    }
                }
                Err(_) => Some(Err("session ended before the data channel was ready".into())),
            }
        }
        result = &mut session => Some(result),
        _ = &mut *stop_rx => None,
        _ = &mut disconnect_rx => { disconnected = true; None }
    };
    // This session is over, so its disconnect sender must not linger.
    let permissions = {
        let state = app.state::<AppState>();
        let mut state = state.lock();
        state.disconnect_viewer = None;
        state.viewer_permissions.clone()
    };
    if result.is_none() {
        // The host user stopped or disconnected the viewer: tell it explicitly
        // so it ends cleanly instead of treating the close as a drop and
        // reconnecting. The session (and its writer) is still alive here.
        end_for_viewer(&permissions, session, send_host_bye(app)).await;
    } else {
        drop(session);
    }
    if let Some(Err(error)) = &result {
        emit(app, "error", ErrorEvent { message: error.to_string() });
    }
    emit(
        app,
        "session_ended",
        SessionEnded {
            reason: if result.is_some() { "host session ended".into() } else { "disconnected".into() },
        },
    );
    emit_activity(app, "session", if disconnected { format!("{remote_id} disconnected by host") } else { "viewer disconnected".to_owned() });
    clear_data_channel(app);
    {
        // Only now: until the session was gone, these still applied to it.
        let state = app.state::<AppState>();
        let mut state = state.lock();
        state.hosted = None;
        state.viewer_permissions = ViewerPermissions::new();
    }
    let dropped = streamed && matches!(result, Some(Err(_)));
    let mut event = AuditEvent::new(audit_kind::SESSION_END, Some(remote_id));
    event.duration_seconds = Some(started_at.elapsed().as_secs());
    event.verified = verified;
    event.detail = Some(if authenticated.load(Ordering::Relaxed) { "authenticated" } else { "authentication failed" }.into());
    write_audit(app, &event);
    // A host-initiated disconnect keeps hosting: the loop re-registers.
    HostSessionEnd { stopped: should_stop_hosting(result.is_none(), disconnected), authenticated: authenticated.load(Ordering::Relaxed), dropped }
}

/// Whether the hosting loop should leave after this session. Only a stop (the
/// `stop_rx` signal) ends hosting; a host-initiated viewer disconnect does not,
/// so the loop re-registers and awaits the next viewer.
pub(crate) fn should_stop_hosting(ended_by_signal: bool, disconnected: bool) -> bool {
    ended_by_signal && !disconnected
}

/// What the host user is told when a session changes its displays.
fn display_notice(notice: host_core::roles::DisplayNotice) -> &'static str {
    use host_core::roles::DisplayNotice;
    match notice {
        DisplayNotice::HeadlessAdded => "No screen is connected, so OpenDesk added a virtual display for this session.",
        DisplayNotice::ViewerAdded => "The viewer added a virtual display. It goes away when the session ends.",
        DisplayNotice::ViewerRemoved => "The viewer removed a virtual display.",
    }
}

/// End a session the host user no longer wants. The viewer may ignore the
/// goodbye and keep sending while it is on its way, so nothing it sends counts
/// from here on.
async fn end_for_viewer<S>(permissions: &ViewerPermissions, session: S, goodbye: impl std::future::Future<Output = ()>) {
    permissions.revoke();
    goodbye.await;
    drop(session);
}

/// Best-effort sealed `Control::Bye` on the active session's control channel.
async fn send_host_bye(app: &AppHandle) {
    let (sender, sealer) = {
        let state = app.state::<AppState>();
        let state = state.lock();
        (state.control_sender.clone(), state.control_sealer.clone())
    };
    if let (Some(sender), Some(sealer)) = (sender, sealer) {
        host_core::roles::send_bye(&sender, &sealer).await;
    }
}

/// Cleans up after a host thread that panicked (e.g. inside encoder
/// initialization): without it `host_thread` stays `Some` and every later
/// `start_hosting` silently does nothing. Normal exits clean up themselves.
/// Only effective where panics unwind (release builds abort on panic).
struct HostThreadPanicGuard {
    app: AppHandle,
    token: Arc<()>,
}

impl Drop for HostThreadPanicGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        clear_data_channel(&self.app);
        {
            let state = self.app.state::<AppState>();
            let mut state = state.lock();
            state.viewer_permissions.revoke();
            state.viewer_permissions = ViewerPermissions::new();
            state.disconnect_viewer = None;
            state.hosted = None;
        }
        clear_own_host_thread(&self.app, &self.token);
        emit(&self.app, "error", ErrorEvent { message: "hosting stopped unexpectedly; start hosting again".into() });
        emit(&self.app, "session_ended", SessionEnded { reason: "host session failed".into() });
        emit_host_status(&self.app, "offline");
    }
}

pub(crate) struct HostSessionEnd {
    /// The user stopped hosting; leave the hosting loop.
    pub(crate) stopped: bool,
    /// The viewer got past the password/2FA checks.
    pub(crate) authenticated: bool,
    /// A running session ended without a goodbye; the viewer will reconnect.
    pub(crate) dropped: bool,
}

/// Limits password guessing against a host. The main defence is rotation:
/// the one-time session password changes after every authenticated session
/// and after every third consecutive failed one, so a guesser gets at most
/// three tries per password (3 in 900,000). On top of that a short delay
/// (2 s, 4 s, then 5 s) slows repeated failures. The delay is capped low
/// because the host is unregistered while it waits: a long delay would let
/// anyone who knows the host ID keep it offline with a few bad logins.
#[derive(Default)]
pub(crate) struct AuthBackoff {
    consecutive_failures: u32,
}

/// What the hosting loop does after a session ends.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct AfterSession {
    /// Wait this long before registering again.
    pub(crate) delay: Duration,
    /// Replace the one-time session password.
    pub(crate) rotate_password: bool,
    /// Replace it once the viewer's reconnect window has passed instead, so a
    /// dropped viewer can still get back in with the password it has.
    pub(crate) rotate_after_reconnect_window: bool,
}

impl AuthBackoff {
    const FREE_ATTEMPTS: u32 = 3;
    const ROTATE_EVERY_FAILURES: u32 = 3;
    const MAX_DELAY: Duration = Duration::from_secs(5);

    pub(crate) fn after_session(&mut self, authenticated: bool, dropped: bool) -> AfterSession {
        if authenticated {
            self.consecutive_failures = 0;
            return AfterSession { delay: Duration::ZERO, rotate_password: !dropped, rotate_after_reconnect_window: dropped };
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let rotate_password = self.consecutive_failures.is_multiple_of(Self::ROTATE_EVERY_FAILURES);
        let over = self.consecutive_failures.saturating_sub(Self::FREE_ATTEMPTS);
        let delay = if over == 0 {
            Duration::ZERO
        } else {
            Duration::from_secs(1u64 << over.min(6)).min(Self::MAX_DELAY)
        };
        AfterSession { delay, rotate_password, rotate_after_reconnect_window: false }
    }
}

/// Each host session runs on this dedicated thread's current-thread runtime.
/// The thread is the hosting loop:
/// after a session ends on its own it re-registers with the relay under the
/// same ID/token and waits for the next pairing, so a dropped viewer can
/// reconnect. Only the stop signal (stop_hosting/disconnect) or losing
/// ownership of `host_thread` ends the loop.
pub(crate) fn spawn_host_thread(
    app: AppHandle,
    mut registration: HostRegistration,
    first: PairedHost,
    mut stop_rx: oneshot::Receiver<()>,
    token: Arc<()>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let _panic_guard = HostThreadPanicGuard { app: app.clone(), token: token.clone() };
        let runtime = match tokio::runtime::Builder::new_current_thread().enable_all().build() {
            Ok(runtime) => runtime,
            Err(error) => {
                emit(&app, "error", ErrorEvent { message: error.to_string() });
                emit(&app, "session_ended", SessionEnded { reason: "runtime initialization failed".into() });
                emit_host_status(&app, "offline");
                clear_own_host_thread(&app, &token);
                return;
            }
        };
        runtime.block_on(async {
            let mut next = first;
            let mut backoff = AuthBackoff::default();
            // Deferred rotation after a dropped session; see AfterSession.
            let mut rotate_at: Option<tokio::time::Instant> = None;
            'hosting: loop {
                let params = host_session_params(&mut app.state::<AppState>().lock());
                let ended = run_paired_host_session(&app, next, params, &mut stop_rx).await;
                let after = backoff.after_session(ended.authenticated, ended.dropped);
                let delay = after.delay;
                if after.rotate_password || rotate_at.is_some_and(|at| at <= tokio::time::Instant::now()) {
                    // A finished session's password must not let anyone back
                    // in, and a guesser gets a fresh target every 3 misses.
                    rotate_session_password(&app);
                    rotate_at = None;
                }
                if after.rotate_after_reconnect_window {
                    // Hold the password past the viewer's whole reconnect window
                    // (plus a grace margin) so a late reconnect still authenticates.
                    rotate_at = Some(tokio::time::Instant::now() + host_core::reconnect::VIEWER_RECONNECT_WINDOW + host_core::reconnect::HOST_PASSWORD_GRACE);
                }
                if ended.stopped {
                    break;
                }
                if !delay.is_zero() {
                    log::warn!("repeated failed authentication; waiting {}s before accepting the next request", delay.as_secs());
                    tokio::select! {
                        _ = tokio::time::sleep(delay) => {}
                        _ = &mut stop_rx => break,
                    }
                }
                // Ended on its own (viewer left, network drop, rejection):
                // go straight back to waiting rather than going offline.
                emit_host_status(&app, "connecting");
                let still_hosting = || owns_host_thread(&app, &token);
                let register = register_host_until_paired(&app, &mut registration, still_hosting);
                tokio::pin!(register);
                loop {
                    tokio::select! {
                        paired = &mut register => match paired {
                            Some(paired) => { next = paired; break; }
                            None => break 'hosting,
                        },
                        _ = &mut stop_rx => break 'hosting,
                        _ = tokio::time::sleep_until(rotate_at.unwrap_or_else(tokio::time::Instant::now)), if rotate_at.is_some() => {
                            rotate_session_password(&app);
                            rotate_at = None;
                        }
                    }
                }
            }
        });
        emit_host_status(&app, "offline");
        // Leave no stale handle preventing a later start_hosting call.
        clear_own_host_thread(&app, &token);
    })
}

#[tauri::command]
pub(crate) fn start_hosting(state: tauri::State<'_, AppState>, app: AppHandle) -> Result<(), String> {
    if !windows_service::may_host() {
        log::info!("hosted by the OpenDesk service; user host is standing down");
        emit_host_status(&app, "offline");
        return Ok(());
    }
    let reservation_token = Arc::new(());
    let mut registration = {
        let mut s = state.lock();
        // Check and reserve the hosting slot under this single lock so two
        // rapid calls (e.g. a StrictMode double mount) cannot both spawn.
        if !can_reserve_host_slot(s.host_thread.is_some(), s.host_starting.is_some()) {
            return Ok(());
        }
        s.host_starting = Some(HostReservation { token: reservation_token.clone(), task: None });
        HostRegistration { id: s.config.ensure_identity(), token: s.config.ensure_registration_token() }
    };
    emit_host_status(&app, "connecting");
    let task_token = reservation_token.clone();
    let task = tauri::async_runtime::spawn(async move {
        let still_reserved = || owns_current_host_reservation(&app, &task_token);
        let Some(first) = register_host_until_paired(&app, &mut registration, still_reserved).await else {
            return;
        };
        // Hold the state lock across spawning and installing the thread:
        // the thread's own cleanup needs this lock, so it cannot clear the
        // slot before its handle is installed.
        let app_state = app.state::<AppState>();
        let mut runtime_state = app_state.lock();
        if !owns_host_reservation(runtime_state.host_starting.as_ref(), &task_token) {
            // stop_hosting() released the reservation while we were
            // pairing; drop the socket instead of starting a session.
            return;
        }
        let (stop_tx, stop_rx) = oneshot::channel::<()>();
        let join = spawn_host_thread(app.clone(), registration, first, stop_rx, task_token.clone());
        runtime_state.host_starting = None;
        runtime_state.host_thread = Some(HostThread { stop_tx, join, token: task_token.clone() });
    });
    // Keep the registration handle with the reservation so stop_hosting() can
    // abort a registration still retrying or waiting for a pairing. If the
    // reservation is already gone it was either handed off to the HostThread
    // (the task is finishing) or released by stop_hosting/disconnect before
    // the handle existed; abort so a retrying registration cannot outlive it.
    let mut runtime_state = state.lock();
    match runtime_state
        .host_starting
        .as_mut()
        .filter(|reservation| Arc::ptr_eq(&reservation.token, &reservation_token))
    {
        Some(reservation) => reservation.task = Some(task),
        None => task.abort(),
    }
    Ok(())
}

pub(crate) fn owns_current_host_reservation(app: &AppHandle, token: &Arc<()>) -> bool {
    let app_state = app.state::<AppState>();
    let runtime_state = app_state.lock();
    owns_host_reservation(runtime_state.host_starting.as_ref(), token)
}

pub(crate) fn owns_host_thread(app: &AppHandle, token: &Arc<()>) -> bool {
    let app_state = app.state::<AppState>();
    let runtime_state = app_state.lock();
    runtime_state
        .host_thread
        .as_ref()
        .is_some_and(|host_thread| Arc::ptr_eq(&host_thread.token, token))
}

/// Clear `host_thread` only if it still belongs to the thread identified by
/// `token`, so a finishing old session never clears a newer one.
pub(crate) fn clear_own_host_thread(app: &AppHandle, token: &Arc<()>) {
    let mut runtime_state = app.state::<AppState>().inner().lock();
    if runtime_state
        .host_thread
        .as_ref()
        .is_some_and(|host_thread| Arc::ptr_eq(&host_thread.token, token))
    {
        runtime_state.host_thread = None;
    }
}
#[tauri::command]
pub(crate) fn stop_hosting(state: tauri::State<'_, AppState>, app: AppHandle) {
    windows_service::hosting_not_wanted();
    let (host_thread, pending_request, host_starting) = {
        let mut s = state.lock();
        (s.host_thread.take(), s.pending_request.take(), s.host_starting.take())
    };
    drop(pending_request);
    // Releasing the reservation also makes an in-flight registration task
    // bail out at hand-off if the abort lands after its last await point.
    if let Some(task) = host_starting.and_then(|reservation| reservation.task) {
        task.abort();
    }
    if let Some(host_thread) = host_thread {
        let _ = host_thread.stop_tx.send(());
        let _ = host_thread.join.join();
    } else {
        emit_host_status(&app, "offline");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(list: &[&str]) -> Vec<String> { list.iter().map(|url| (*url).to_owned()).collect() }

    #[test]
    fn a_relay_that_refused_the_id_is_skipped_while_others_remain() {
        let all = urls(&["wss://a", "wss://b", "wss://c"]);
        let relays = Relay::public_list(&all);
        assert_eq!(relays_to_try(&relays, &[]), relays);
        assert_eq!(relays_to_try(&relays, &urls(&["wss://a"])), relays[1..]);
        // Every relay refused it: keep trying them all so the error stays visible.
        assert_eq!(relays_to_try(&relays, &all), relays);
    }

    /// Regression: a viewer that ignored the goodbye could type into a host
    /// that had blocked it, because the permissions were reset first.
    #[tokio::test]
    async fn an_ending_session_never_gets_its_permissions_back() {
        for blocked_before in [true, false] {
            let mut current = ViewerPermissions::new();
            let session_flags = current.clone();
            if blocked_before { session_flags.control.store(false, Ordering::Relaxed); }
            let ending = Arc::new(AtomicBool::new(false));
            let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let input = {
                let (flags, ending, accepted) = (session_flags.clone(), ending.clone(), accepted.clone());
                tokio::spawn(async move {
                    loop {
                        let on = [&flags.control, &flags.files, &flags.clipboard, &flags.forwarding].iter().any(|flag| flag.load(Ordering::Relaxed));
                        if on && ending.load(Ordering::Relaxed) { accepted.fetch_add(1, Ordering::Relaxed); }
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
            };
            let goodbye = async {
                ending.store(true, Ordering::Relaxed);
                tokio::time::sleep(Duration::from_millis(50)).await;
            };
            end_for_viewer(&session_flags, (), goodbye).await;
            current = ViewerPermissions::new();
            // What the ended session still had queued runs late, with its own flags.
            tokio::time::sleep(Duration::from_millis(20)).await;
            assert_eq!(accepted.load(Ordering::Relaxed), 0);
            assert!(current.snapshot().control && !session_flags.snapshot().control);
            input.abort();
        }
    }

    #[test]
    fn disconnect_keeps_hosting_but_stop_leaves() {
        // Viewer disconnected by the host: keep hosting.
        assert!(!should_stop_hosting(true, true));
        // Stop signal, no disconnect: leave the loop.
        assert!(should_stop_hosting(true, false));
        // Session ended on its own: not a signal, so keep hosting.
        assert!(!should_stop_hosting(false, false));
    }

    #[test]
    fn conflicts_explain_each_case() {
        let copy = identity_conflict("wss://a", "123456789", true, true);
        assert_eq!(copy.kind, "in_use");
        assert!(copy.message.contains("copy of this one"), "{}", copy.message);
        let lost = identity_conflict("wss://a", "123456789", false, true);
        assert_eq!(lost.kind, "taken");
        assert!(lost.message.contains("now belongs to another device") && lost.message.contains("Get a new ID"), "{}", lost.message);
        let other_relay = identity_conflict("wss://b", "123456789", false, false);
        assert!(other_relay.message.contains("can't be reached through that relay"), "{}", other_relay.message);
        assert!(other_relay.message.contains("wss://b") && other_relay.message.contains("123456789"));
    }
}

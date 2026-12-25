use super::*;
use crate::{
    access,
    company::{mock::*, CompanyStore, Origin},
    config::ConfigStore,
    contacts::ContactStore,
    HostedSession,
};
use host_core::policy::{AccessRules, AllowMode, AllowedId};
use serde_json::{json, Value};
use std::{fs, path::Path};

fn state(dir: &Path) -> RuntimeState {
    let mut config = ConfigStore::load(dir).unwrap();
    config.config.id = SELF.into();
    config.set_relays(vec!["wss://own.example.com/ws".into()]).unwrap();
    let company = CompanyStore::load(dir, config.config.company.as_ref());
    RuntimeState::new(config, ContactStore::load(dir).unwrap(), company)
}

/// Join and take in one sync with `edit` applied to the answer.
fn joined(dir: &Path, edit: impl FnOnce(&mut Value)) -> RuntimeState {
    let mut state = state(dir);
    state.company.join("https://console.example.com".into(), "Acme");
    sync(&mut state, edit);
    state
}

fn sync(state: &mut RuntimeState, edit: impl FnOnce(&mut Value)) -> Applied {
    let generation = state.company.generation();
    apply(state, generation, parse_sync(sync_reply(edit).as_bytes(), SELF, 1), true)
}

fn origin() -> Origin {
    Origin { relay: RELAY.into(), verified: true }
}

fn host_session(state: &mut RuntimeState) -> tokio::sync::oneshot::Receiver<()> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    state.start_viewer_permissions();
    state.disconnect_viewer = Some(tx);
    state.hosted = Some(HostedSession { peer_id: VIEWER.into(), origin: origin() });
    rx
}

#[tokio::test]
async fn a_sync_sends_the_token_and_takes_in_the_answer() {
    let dir = temp_dir("sync");
    let console = MockConsole::start(vec![Reply::json(200, &sync_reply(|_| {}))]).await;
    let mut state = state(&dir);
    state.company.join(console.url.clone(), "Acme");
    let client = Console::new(&console.url).unwrap();
    let result = fetch(&client, "device-token", SELF, "1.2.3").await;
    let generation = state.company.generation();
    assert_eq!(apply(&mut state, generation, result, true), Applied::Synced { interval: 60, reregister: true });
    let request = &console.requests()[0];
    assert_eq!((request.path.as_str(), request.token.as_deref()), ("/api/device/sync", Some("device-token")));
    assert_eq!(request.body["peer_id"], SELF);
    assert_eq!(request.body["os"], std::env::consts::OS);
    assert_eq!(request.body["app_version"], "1.2.3");
    assert!(request.body["hostname"].is_string());
    assert_eq!(effective_relays(&state), [RELAY]);
    // Both places say so, and neither holds the token.
    let config = fs::read_to_string(dir.join("config.json")).unwrap();
    let cache = fs::read_to_string(dir.join("company.json")).unwrap();
    assert!(config.contains("\"company\"") && !config.contains("device-token") && !cache.contains("device-token"));
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn only_device_removed_drops_the_company() {
    let dir = temp_dir("errors");
    let console = MockConsole::start(vec![
        Reply::error(500, "internal"),
        Reply::error(401, "unauthorized"),
        Reply::json(200, "{}"),
        Reply::error(401, "device_removed"),
    ]).await;
    let mut state = joined(&dir, |reply| reply["policy"]["allow_files"] = json!(false));
    let client = Console::new(&console.url).unwrap();
    let generation = state.company.generation();
    for _ in 0..3 {
        assert_eq!(apply(&mut state, generation, fetch(&client, "t", SELF, "1").await, true), Applied::Failed);
        assert!(state.company.joined() && !state.company.allows("files"), "the last settings stay");
    }
    assert!(serde_json::to_value(state.company.status(0)).unwrap()["error"].is_string());
    assert_eq!(apply(&mut state, generation, fetch(&client, "t", SELF, "1").await, true), Applied::Removed);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn an_answer_from_before_leaving_cannot_bring_the_company_back() {
    let dir = temp_dir("stale");
    let mut state = joined(&dir, |_| {});
    let generation = state.company.generation();
    state.company.clear();
    assert_eq!(forget_saved(&mut state, generation + 1), Forgotten::Done);
    assert_eq!(apply(&mut state, generation, parse_sync(sync_reply(|_| {}).as_bytes(), SELF, 1), true), Applied::Stale);
    assert!(!state.company.joined());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_registration_moves_only_when_it_has_to() {
    let dir = temp_dir("reregister");
    let mut state = joined(&dir, |_| {});
    let new_pass = |reply: &mut Value| reply["relays"][0]["pass"] = json!("odp1.newer.signature");
    assert_eq!(sync(&mut state, new_pass), Applied::Synced { interval: 60, reregister: false });
    // A host that isn't online may be waiting for exactly that new pass.
    let generation = state.company.generation();
    let applied = apply(&mut state, generation, parse_sync(sync_reply(|_| {}).as_bytes(), SELF, 1), false);
    assert_eq!(applied, Applied::Synced { interval: 60, reregister: true });
    assert_eq!(sync(&mut state, |reply| reply["relays"] = json!([])), Applied::Synced { interval: 60, reregister: true });
    assert_eq!(effective_relays(&state), ["wss://own.example.com/ws"]);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn leaving_restores_every_setting_the_user_had() {
    let dir = temp_dir("restore");
    let mut state = state(&dir);
    let own = AccessRules { mode: AllowMode::OnlyListed, allowed: vec![AllowedId { id: "999999999".into(), label: "Mine".into() }], ..AccessRules::default() };
    state.config.set_access_rules(own.clone()).unwrap();
    state.config.set_idle_timeout_minutes(7).unwrap();
    let before = fs::read_to_string(dir.join("config.json")).unwrap();
    state.company.join("https://console.example.com".into(), "Acme");
    sync(&mut state, |reply| {
        reply["policy"]["viewers"] = json!("company");
        reply["policy"]["skip_prompt"] = json!(true);
        reply["policy"]["idle_timeout_minutes"] = json!(30);
    });
    let (admission, idle) = access::session_policy(&state, VIEWER, &origin());
    assert_eq!((admission, idle), (host_core::policy::Admission::AutoAccept, Some(Duration::from_secs(30 * 60))));
    state.company.clear();
    let generation = state.company.generation();
    assert_eq!(forget_saved(&mut state, generation), Forgotten::Done);
    assert_eq!(fs::read_to_string(dir.join("config.json")).unwrap(), before);
    assert!(!dir.join("company.json").exists());
    assert_eq!(state.config.access_rules(), own);
    let (admission, idle) = access::session_policy(&state, VIEWER, &origin());
    assert_eq!((admission.refusal(), idle), (Some(host_core::policy::Refusal::NotAllowed), Some(Duration::from_secs(7 * 60))));
    let _ = fs::remove_dir_all(dir);
}

/// Regression: when config.json couldn't be written while leaving, the next
/// start found the device still managed, with nothing left to repair it.
#[test]
fn leaving_is_finished_once_the_files_can_be_written() {
    let dir = temp_dir("stuck");
    let mut state = joined(&dir, |_| {});
    let marker = state.company.marker();
    state.config.set_company(marker).unwrap();
    state.company.clear();
    let generation = state.company.generation();
    // A folder in the place of the file can't be replaced by one.
    let config = dir.join("config.json");
    let text = fs::read_to_string(&config).unwrap();
    fs::remove_file(&config).unwrap();
    fs::create_dir(&config).unwrap();
    fs::write(config.join("x"), "").unwrap();
    assert_eq!(forget_saved(&mut state, generation), Forgotten::Failed);
    assert!(!state.company.joined(), "it applies at once all the same");
    fs::remove_dir_all(&config).unwrap();
    fs::write(&config, text).unwrap();
    assert_eq!(forget_saved(&mut state, generation), Forgotten::Done);
    assert!(!state_from_disk(&dir).company.joined());
    // Joined again in between: the retry must not undo that.
    state.company.join("https://console.example.com".into(), "Acme");
    assert_eq!(forget_saved(&mut state, generation), Forgotten::Stale);
    assert!(dir.join("company.json").exists());
    let _ = fs::remove_dir_all(dir);
}

fn state_from_disk(dir: &Path) -> RuntimeState {
    let config = ConfigStore::load(dir).unwrap();
    let company = CompanyStore::load(dir, config.config.company.as_ref());
    RuntimeState::new(config, ContactStore::load(dir).unwrap(), company)
}

#[test]
fn the_host_user_cannot_turn_on_what_the_company_forbids() {
    let dir = temp_dir("permissions");
    let mut state = joined(&dir, |reply| {
        reply["policy"]["allow_files"] = json!(false);
        reply["policy"]["allow_forwarding"] = json!(false);
        reply["policy"]["allow_control"] = json!(true);
    });
    let _ended = host_session(&mut state);
    let event = state.permissions_event();
    assert!(event.control && !event.files && event.clipboard && !event.forwarding);
    assert_eq!((event.locked, event.managed_by.as_deref()), (vec!["files", "forwarding"], Some("Acme")));
    assert_eq!(state.set_permission("files", true).unwrap_err(), "This setting is managed by Acme.");
    assert!(!state.viewer_permissions.files.load(Ordering::Relaxed));
    assert!(state.set_permission("files", false).is_ok());
    assert!(!state.set_permission("control", false).unwrap().control);
    assert!(state.set_permission("control", true).unwrap().control);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_policy_change_reaches_the_running_session() {
    let dir = temp_dir("live");
    let mut state = joined(&dir, |_| {});
    let mut ended = host_session(&mut state);
    assert_eq!(restrict_session(&mut state), (Vec::new(), false));
    state.set_permission("audio", false).unwrap();
    sync(&mut state, |reply| {
        reply["policy"]["allow_control"] = json!(false);
        reply["policy"]["allow_audio"] = json!(false);
    });
    // Audio was already off, so only control is news.
    assert_eq!(restrict_session(&mut state), (vec!["control"], false));
    assert!(ended.try_recv().is_err());
    // Allowed again: stays off until the host user turns it on.
    sync(&mut state, |_| {});
    assert_eq!(restrict_session(&mut state), (Vec::new(), false));
    assert!(!state.permissions_event().control);
    // The viewer lost its access.
    sync(&mut state, |reply| {
        reply["policy"]["viewers"] = json!("company");
        reply["allowed_viewers"] = json!([]);
    });
    assert!(restrict_session(&mut state).1);
    assert_eq!(ended.try_recv(), Ok(()));
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn audit_events_go_out_in_batches_until_confirmed() {
    let dir = temp_dir("upload");
    let queue = AuditQueue::default();
    queue.open(&dir);
    for _ in 0..250 {
        queue.push(&AuditEvent::new(audit_kind::SESSION_START, Some(VIEWER.into())).with_path("/home/me/private"));
    }
    let console = MockConsole::start(vec![
        Reply::json(200, r#"{"accepted_through":200}"#),
        Reply::error(503, "busy"),
        // More than was sent must not lose events that weren't.
        Reply::json(200, r#"{"accepted_through":9999}"#),
        Reply::json(200, r#"{"accepted_through":0}"#),
    ]).await;
    let client = Console::new(&console.url).unwrap();
    assert!(upload_audit(&client, "t", None, &queue).await.is_err());
    assert_eq!(queue.len(), 50, "the rest waits for the next sync");
    upload_audit(&client, "t", None, &queue).await.unwrap();
    assert_eq!(queue.len(), 0);
    let requests = console.requests();
    let sizes: Vec<usize> = requests.iter().map(|request| request.body["events"].as_array().unwrap().len()).collect();
    assert_eq!(sizes, [200, 50, 50]);
    assert_eq!(requests[2].body["events"][0]["seq"], 201);
    assert!(!requests.iter().any(|request| request.body.to_string().contains("private")));
    // A console that takes nothing isn't asked forever.
    queue.push(&AuditEvent::new(audit_kind::SESSION_END, None));
    assert!(upload_audit(&client, "t", None, &queue).await.is_err());
    assert_eq!(queue.len(), 1);
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn one_event_the_console_refuses_does_not_hold_up_the_rest() {
    let dir = temp_dir("bad-event");
    let queue = AuditQueue::default();
    queue.open(&dir);
    for name in ["a", "b", "bad", "d"] { queue.push(&AuditEvent::new(name, None)); }
    let bad = || Reply::error(400, "invalid_request");
    let ok = |through: u64| Reply::json(200, &format!(r#"{{"accepted_through":{through}}}"#));
    // [a b bad d] no, [a b] yes, [bad d] no, [bad] no and dropped, [d] yes.
    let console = MockConsole::start(vec![bad(), ok(2), bad(), bad(), ok(4)]).await;
    let client = Console::new(&console.url).unwrap();
    upload_audit(&client, "t", Some("service"), &queue).await.unwrap();
    assert_eq!(queue.len(), 0);
    let sent: Vec<Vec<u64>> = console.requests().iter().map(|request| request.body["events"].as_array().unwrap().iter().map(|event| event["seq"].as_u64().unwrap()).collect()).collect();
    assert_eq!(sent, [vec![1, 2, 3, 4], vec![1, 2], vec![3, 4], vec![3], vec![4]]);
    assert!(console.requests().iter().all(|request| request.body["source"] == "service"));
    // A console that refuses everything doesn't empty the queue.
    for _ in 0..20 { queue.push(&AuditEvent::new("x", None)); }
    let console = MockConsole::start((0..60).map(|_| bad()).collect()).await;
    assert!(upload_audit(&Console::new(&console.url).unwrap(), "t", None, &queue).await.is_err());
    assert_eq!(queue.len(), 20 - MAX_DROPPED_EVENTS as usize);
    // A proxy's own 400 says nothing about the events.
    let proxy = MockConsole::start(vec![Reply::json(400, "<html>")]).await;
    assert!(upload_audit(&Console::new(&proxy.url).unwrap(), "t", None, &queue).await.is_err());
    assert_eq!((queue.len(), proxy.requests().len()), (15, 1));
    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn enrolling_reads_the_answer_and_explains_refusals() {
    let console = MockConsole::start(vec![
        Reply::json(200, r#"{"device_id":"d1","device_token":"tok","org_name":"Acme"}"#),
        Reply::error(400, "code_invalid"),
    ]).await;
    let client = Console::new(&console.url).unwrap();
    let request = EnrollRequest { code: "ABC", peer_id: SELF, name: "Desk", os: "linux", app_version: "1" };
    let Ok(enrolled) = client.enroll(&request).await else { panic!() };
    assert_eq!((enrolled.device_token.as_str(), enrolled.org_name.as_str()), ("tok", "Acme"));
    assert_eq!(console.requests()[0].body, json!({"code": "ABC", "peer_id": SELF, "name": "Desk", "os": "linux", "app_version": "1"}));
    assert_eq!(console.requests()[0].token, None);
    let Err(error) = client.enroll(&request).await else { panic!() };
    assert!(error.text().contains("enrollment code isn't valid"));
}

#[test]
fn leaving_needs_consent_unless_the_company_lets_devices_go() {
    let refused = |code: &str| Err(ConsoleError::Refused { status: 403, code: code.into(), message: String::new() });
    let offline = || Err(ConsoleError::Unreachable("offline".into()));
    assert_eq!(decide_leave(Ok(()), false), Leave::Done(None));
    assert_eq!(decide_leave(Err(ConsoleError::Refused { status: 401, code: "device_removed".into(), message: String::new() }), false), Leave::Done(None));
    assert!(matches!(decide_leave(refused("leave_forbidden"), true), Leave::Refused(_)));
    assert!(matches!(decide_leave(offline(), false), Leave::Refused(_)));
    assert!(matches!(decide_leave(offline(), true), Leave::Done(Some(_))));
}

#[test]
fn joining_again_only_repairs_a_lost_sign_in() {
    let dir = temp_dir("rejoin");
    let mut state = joined(&dir, |_| {});
    assert!(may_join(&state, "https://console.example.com").is_err());
    state.company.sync_failed(REJOIN.into(), true);
    assert!(may_join(&state, "https://console.example.com").is_ok());
    assert!(may_join(&state, "https://other.example.com").is_err());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn retries_back_off_and_jitter_stays_small() {
    assert_eq!((1..=8).map(retry_seconds).collect::<Vec<_>>(), [15, 30, 60, 120, 240, 480, 600, 600]);
    assert_eq!(retry_seconds(u32::MAX), 600);
    for _ in 0..100 {
        let delay = jittered(60);
        assert!((Duration::from_secs(54)..=Duration::from_secs(66)).contains(&delay), "{delay:?}");
    }
}

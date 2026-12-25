use super::{mock::*, *};
use host_core::policy::{AllowedId, HoursRule};
use serde_json::{json, Value};

const NOON: LocalTime = LocalTime { weekday: 0, minute: 12 * 60 };

fn parse(edit: impl FnOnce(&mut Value)) -> Result<SyncUpdate, ConsoleError> {
    parse_sync(sync_reply(edit).as_bytes(), SELF, 1_000)
}

/// A store that joined and synced with `edit` applied to the answer.
fn synced(dir: &Path, edit: impl FnOnce(&mut Value)) -> CompanyStore {
    let mut store = CompanyStore::load(dir, None);
    store.join("https://console.example.com".into(), "Acme");
    let Ok(update) = parse(edit) else { panic!("the answer should be fine") };
    store.apply(update);
    store
}

fn company_relay() -> Origin {
    Origin { relay: RELAY.into(), verified: true }
}

fn public_relay() -> Origin {
    Origin { relay: "wss://public.example.com/ws".into(), verified: false }
}

fn admission(store: &CompanyStore, own: &AccessRules, peer_id: &str, origin: &Origin) -> Admission {
    let listed = own.allowed.iter().any(|entry| entry.id == peer_id);
    store.admission(own, listed, peer_id, origin, NOON)
}

#[test]
fn a_device_that_never_joined_has_no_company_state() {
    let dir = temp_dir("unjoined");
    let mut config = crate::config::ConfigStore::load(&dir).unwrap();
    let store = CompanyStore::load(&dir, config.config.company.as_ref());
    assert!(!store.joined() && !store.locked() && !store.may_leave() && !store.manages_viewers());
    assert!(store.blocked_capabilities().is_empty());
    assert!(store.relays(SELF).is_none() && store.hours().is_none() && store.idle_timeout_minutes().is_none() && store.record_sessions().is_none());
    config.save().unwrap();
    assert!(!fs::read_to_string(dir.join("config.json")).unwrap().contains("company"));
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no company files");
    // The user's rules decide exactly what they did before, whatever the relay.
    let anyone = AccessRules::default();
    let listed = AccessRules { mode: AllowMode::AutoAccept, allowed: vec![AllowedId { id: VIEWER.into(), label: String::new() }], ..AccessRules::default() };
    let only = AccessRules { mode: AllowMode::OnlyListed, ..listed.clone() };
    assert_eq!(admission(&store, &anyone, VIEWER, &public_relay()), Admission::Ask);
    assert_eq!(admission(&store, &listed, VIEWER, &public_relay()), Admission::AutoAccept);
    assert_eq!(admission(&store, &only, "999999999", &public_relay()), Admission::Refuse(Refusal::NotAllowed));
    let _ = config.set_company(Some(CompanyMarker { console_url: "https://c".into(), org_name: "Acme".into() }));
    assert!(config.config.company.is_some());
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn synced_settings_survive_a_restart_without_passes_in_them() {
    let dir = temp_dir("restart");
    let store = synced(&dir, |reply| reply["policy"]["allow_files"] = json!(false));
    assert_eq!(store.relays(SELF).unwrap()[0].pass.as_deref(), Some(PASS));
    let saved = fs::read_to_string(dir.join(FILE)).unwrap();
    assert!(!saved.contains("odp1"), "{saved}");
    let status = serde_json::to_string(&store.status(0)).unwrap();
    assert!(!status.contains("odp1") && status.contains("Acme"), "{status}");

    let store = CompanyStore::load(&dir, store.marker().as_ref());
    assert!(!store.locked());
    assert!(!store.allows("files") && store.allows("control"));
    assert!(store.waiting_for_passes(SELF), "passes are kept elsewhere, or come with the next sync");
    assert!(store.relays_or(&["wss://own".into()], SELF).is_err(), "and the user's relays don't stand in");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_missing_or_damaged_cache_locks_the_device_instead_of_freeing_it() {
    let dir = temp_dir("damaged");
    let marker = synced(&dir, |_| {}).marker().unwrap();
    let locked = |store: &CompanyStore| {
        assert!(store.locked() && store.joined());
        assert_eq!(admission(store, &AccessRules::default(), VIEWER, &company_relay()), Admission::Refuse(Refusal::NotAllowed));
        assert_eq!(store.blocked_capabilities().len(), CAPABILITIES.len());
        assert!(store.status(0).unreachable.is_some());
    };
    // Gone, but config.json remembers.
    fs::remove_file(dir.join(FILE)).unwrap();
    locked(&CompanyStore::load(&dir, Some(&marker)));
    // Still locked the next time, even if config.json was reset.
    locked(&CompanyStore::load(&dir, None));
    let good = synced(&dir, |_| {});
    let text = fs::read_to_string(dir.join(FILE)).unwrap();
    drop(good);
    let loose = text.replace(r#""prevent_leave":false"#, r#""other":1"#);
    let late = text.replace(r#""idle_timeout_minutes":null"#, r#""idle_timeout_minutes":99999"#);
    for damaged in ["", "{", "null", &text[..text.len() / 2], &loose, &late] {
        fs::write(dir.join(FILE), damaged).unwrap();
        let store = CompanyStore::load(&dir, Some(&marker));
        locked(&store);
        assert_eq!(store.marker().unwrap(), marker);
        fs::write(dir.join(FILE), damaged).unwrap();
        locked(&CompanyStore::load(&dir, None));
    }
    // A sync repairs it.
    let mut store = CompanyStore::load(&dir, Some(&marker));
    let Ok(update) = parse(|_| {}) else { panic!() };
    store.apply(update);
    assert!(!store.locked());
    assert_eq!(admission(&store, &AccessRules::default(), VIEWER, &company_relay()), Admission::Ask);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn only_a_company_relay_that_checked_the_viewer_counts() {
    let dir = temp_dir("viewers");
    let store = synced(&dir, |reply| {
        reply["policy"]["viewers"] = json!("company");
        reply["policy"]["skip_prompt"] = json!(true);
    });
    let own = AccessRules { mode: AllowMode::AutoAccept, allowed: vec![AllowedId { id: "999999999".into(), label: String::new() }], ..AccessRules::default() };
    let refused = Admission::Refuse(Refusal::NotAllowed);
    assert_eq!(admission(&store, &own, VIEWER, &company_relay()), Admission::AutoAccept);
    // The same ID through a public relay is only a claim.
    assert_eq!(admission(&store, &own, VIEWER, &public_relay()), refused);
    assert_eq!(admission(&store, &own, VIEWER, &Origin { verified: false, ..company_relay() }), refused);
    assert_eq!(admission(&store, &own, VIEWER, &Origin { verified: true, ..public_relay() }), refused);
    // On the user's own list, but not on the company's.
    assert_eq!(admission(&store, &own, "999999999", &company_relay()), refused);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn skip_prompt_needs_a_verified_viewer_even_when_anyone_may_connect() {
    let dir = temp_dir("skip");
    let store = synced(&dir, |reply| reply["policy"]["skip_prompt"] = json!(true));
    let own = AccessRules::default();
    assert_eq!(admission(&store, &own, VIEWER, &company_relay()), Admission::AutoAccept);
    assert_eq!(admission(&store, &own, VIEWER, &public_relay()), Admission::Ask);
    assert_eq!(admission(&store, &own, "999999999", &company_relay()), Admission::Ask);
    // Without skip_prompt the company's viewers still get the prompt.
    let store = synced(&dir, |_| {});
    assert_eq!(admission(&store, &own, VIEWER, &company_relay()), Admission::Ask);
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn company_hours_replace_the_users() {
    let dir = temp_dir("hours");
    let night = HoursSchedule { enabled: true, rules: vec![HoursRule { days: vec![0], start: 22 * 60, end: 6 * 60 }] };
    let store = synced(&dir, |reply| {
        reply["policy"]["skip_prompt"] = json!(true);
        reply["policy"]["allowed_hours"] = json!(night);
    });
    let outside = Admission::Refuse(Refusal::OutsideHours);
    assert_eq!(admission(&store, &AccessRules::default(), VIEWER, &company_relay()), outside);
    // An explicit "any time" also beats the user's own hours.
    let store = synced(&dir, |reply| reply["policy"]["allowed_hours"] = json!({"enabled": false, "rules": []}));
    let own = AccessRules { hours: night, ..AccessRules::default() };
    assert_eq!(admission(&store, &own, VIEWER, &company_relay()), Admission::Ask);
    let store = synced(&dir, |_| {});
    assert_eq!(admission(&store, &own, VIEWER, &company_relay()), outside, "null leaves the user's");
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn an_answer_that_breaks_the_rules_is_refused_whole() {
    type Edit = Box<dyn Fn(&mut Value)>;
    let edits: Vec<Edit> = vec![
        Box::new(|reply| reply["policy"]["viewers"] = json!("nobody")),
        Box::new(|reply| { reply["policy"].as_object_mut().unwrap().remove("allow_files"); }),
        Box::new(|reply| { reply["policy"].as_object_mut().unwrap().remove("prevent_leave"); }),
        Box::new(|reply| reply["policy"]["allow_control"] = json!("no")),
        Box::new(|reply| reply["policy"]["idle_timeout_minutes"] = json!(1441)),
        Box::new(|reply| reply["policy"]["allowed_hours"] = json!({"enabled": true, "rules": []})),
        Box::new(|reply| reply["relays"][0]["url"] = json!("ws://relay.example.com/ws")),
        Box::new(|reply| reply["relays"][0]["url"] = json!("wss://user:pw@relay.example.com/ws")),
        Box::new(|reply| reply["relays"][0]["url"] = json!("wss://")),
        Box::new(|reply| reply["relays"][0]["pass"] = json!("")),
        Box::new(|reply| reply["relays"][0]["pass"] = json!(format!("odp1.{}", "x".repeat(MAX_PASS_LEN)))),
        Box::new(|reply| reply["relays"][0]["pass"] = json!("odp1.a b")),
        Box::new(|reply| reply["relays"] = json!(vec![reply["relays"][0].clone(); MAX_RELAYS + 1])),
        Box::new(|reply| { reply.as_object_mut().unwrap().remove("relays"); }),
    ];
    for (index, edit) in edits.iter().enumerate() {
        assert!(matches!(parse(edit), Err(ConsoleError::Invalid(_))), "edit {index}");
    }
    assert!(parse_sync(b"<html>", SELF, 0).is_err());
}

#[test]
fn lists_and_text_from_the_console_are_tidied() {
    let update = parse(|reply| {
        reply["org_name"] = json!(format!("Ac\u{202e}me\n{}", "x".repeat(500)));
        reply["sync_seconds"] = json!(0);
        reply["unknown_field"] = json!(1);
        reply["allowed_viewers"].as_array_mut().unwrap().push(json!({"peer_id": "1234567", "label": "short ID"}));
        let known = reply["directory"][0].clone();
        reply["directory"] = json!([known, {"peer_id": "bad", "name": "x"}, {"peer_id": SELF, "name": "me"}, 7]);
    });
    let Ok(update) = update else { panic!() };
    assert!(update.org_name.starts_with("Acme x") && update.org_name.chars().count() <= MAX_NAME_CHARS);
    assert_eq!(update.synced.sync_seconds, MIN_SYNC_SECONDS);
    assert_eq!((update.synced.directory.len(), update.synced.allowed_viewers.len()), (1, 1));
    let Ok(update) = parse(|reply| reply["sync_seconds"] = json!(u64::MAX)) else { panic!() };
    assert_eq!(update.synced.sync_seconds, MAX_SYNC_SECONDS);
}

#[test]
fn passes_belong_to_one_relay_and_one_id() {
    let dir = temp_dir("passes");
    let store = synced(&dir, |reply| {
        let mut second = reply["relays"][0].clone();
        second["url"] = json!("wss://us.example.com/ws");
        second["pass"] = json!("odp1.other.signature");
        reply["relays"].as_array_mut().unwrap().push(second);
    });
    let relays = store.relays_or(&["wss://own".into()], SELF).unwrap();
    assert_eq!(relays.iter().map(|relay| (relay.url.as_str(), relay.pass.as_deref().unwrap())).collect::<Vec<_>>(), [(RELAY, PASS), ("wss://us.example.com/ws", "odp1.other.signature")]);
    // After an ID change the passes are for the old one, so none is sent.
    assert!(store.relays("333333333").unwrap().iter().all(|relay| relay.pass.is_none()));
    assert!(store.waiting_for_passes("333333333"));
    // No company relays (or no active plan): the user's own list, no pass.
    let store = synced(&dir, |reply| reply["relays"] = json!([]));
    assert_eq!(store.relays_or(&["wss://own".into()], SELF).unwrap(), [Relay::public("wss://own")]);
    let _ = fs::remove_dir_all(dir);
}

/// A pass as the console makes them, without a real signature.
fn dated_pass(iat: u64, exp: u64) -> String {
    let payload = base64::Engine::encode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, format!(r#"{{"iat":{iat},"exp":{exp}}}"#));
    format!("odp1.{payload}.signature")
}

#[test]
fn passes_come_back_after_a_restart_until_they_expire() {
    const DAY: u64 = 24 * 3600;
    let dir = temp_dir("saved-passes");
    let now = sync::now_unix();
    let sync_at = |store: &mut CompanyStore, now: u64, pass: String| {
        let reply = sync_reply(|reply| reply["relays"][0]["pass"] = json!(pass));
        let Ok(update) = parse_sync(reply.as_bytes(), SELF, now) else { panic!() };
        store.apply(update);
    };
    let mut store = synced(&dir, |_| {});
    assert_eq!(store.passes_to_save(), None, "one without an expiry isn't kept");
    // The console's clock differs by a week, which changes nothing.
    let pass = dated_pass(now - 7 * DAY, now - 6 * DAY);
    sync_at(&mut store, now, pass.clone());
    let saved = store.passes_to_save().unwrap();
    let marker = store.marker();
    // Not written again for every sync, only once it gains something.
    sync_at(&mut store, now + 60, dated_pass(now, now + DAY));
    assert_eq!(store.passes_to_save(), None);
    store.passes_not_saved();
    assert!(store.passes_to_save().is_some());
    sync_at(&mut store, now + SAVE_PASSES_EVERY + 60, dated_pass(now, now + DAY));
    assert!(store.passes_to_save().is_some());

    let restart = || CompanyStore::load(&dir, marker.as_ref());
    let mut store = restart();
    assert!(store.restore_passes(&saved, SELF, now + DAY - 60));
    assert_eq!(store.relays_or(&[], SELF).unwrap(), [Relay { url: RELAY.into(), pass: Some(pass) }]);
    assert!(!store.restore_passes(&saved, SELF, now), "never over newer ones");
    for (what, saved, id, at) in [("expired", saved.as_str(), SELF, now + DAY), ("clock set back", &saved, SELF, now - 1), ("another ID", &saved, VIEWER, now), ("damaged", "{", SELF, now)] {
        let mut store = restart();
        assert!(!store.restore_passes(saved, id, at) && store.waiting_for_passes(SELF), "{what}");
    }
    // The relay is no longer the company's.
    let mut store = synced(&dir, |reply| reply["relays"][0]["url"] = json!("wss://other.example.com/ws"));
    store.passes = Passes::default();
    assert!(!store.restore_passes(&saved, SELF, now));
    let _ = fs::remove_dir_all(dir);
}

#[test]
fn a_pass_stops_being_used_when_it_expires() {
    let dir = temp_dir("expiry");
    let mut store = synced(&dir, |_| {});
    let now = sync::now_unix();
    let reply = sync_reply(|reply| reply["relays"][0]["pass"] = json!(dated_pass(0, 60)));
    let Ok(update) = parse_sync(reply.as_bytes(), SELF, now - 61) else { panic!() };
    store.apply(update);
    assert!(store.waiting_for_passes(SELF));
    let _ = fs::remove_dir_all(dir);
}

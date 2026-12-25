//! Host access rules (allowed IDs, allowed hours) and the idle timeout: the
//! settings commands and what a new session gets from them.

use super::*;
use crate::company::Origin;
use chrono::{Datelike, Timelike};
use host_core::policy::{self, AccessRules, Admission, LocalTime};

/// The viewer is warned that the host will end the unused session soon.
#[derive(Serialize, Clone)]
pub(crate) struct IdleWarningEvent {
    pub(crate) seconds: u32,
}

/// This computer's local weekday and time of day.
pub(crate) fn local_now() -> LocalTime {
    let now = chrono::Local::now();
    LocalTime { weekday: now.weekday().num_days_from_monday() as u8, minute: (now.hour() * 60 + now.minute()) as u16 }
}

/// What the access rules say about `peer_id` connecting now, and the idle
/// timeout for its session. The company's settings come first.
pub(crate) fn session_policy(state: &RuntimeState, peer_id: &str, origin: &Origin) -> (Admission, Option<Duration>) {
    let admission = state.company.admission(&state.config.access_rules(), state.config.is_allowed(peer_id), peer_id, origin, local_now());
    let idle_minutes = state.company.idle_timeout_minutes().unwrap_or(state.config.config.idle_timeout_minutes);
    (admission, policy::idle_timeout(idle_minutes))
}

/// The rules in effect: the company's hours replace the user's.
fn effective_rules(state: &RuntimeState) -> AccessRules {
    let mut rules = state.config.access_rules();
    if let Some(hours) = state.company.hours() {
        rules.hours = hours.clone();
    }
    rules
}

/// Save the parts of `rules` the company doesn't decide, keeping what the
/// user had for the rest.
fn save_rules(state: &mut RuntimeState, mut rules: AccessRules) -> Result<AccessRules, String> {
    let (viewers_managed, hours_managed) = (state.company.manages_viewers(), state.company.hours().is_some());
    if viewers_managed && hours_managed {
        return Err(state.company.refuse_change());
    }
    let own = state.config.access_rules();
    if viewers_managed {
        (rules.mode, rules.allowed) = (own.mode, own.allowed);
    } else if hours_managed {
        rules.hours = own.hours;
    }
    state.config.set_access_rules(rules)?;
    Ok(effective_rules(state))
}

#[tauri::command]
pub(crate) fn get_access_rules(state: tauri::State<'_, AppState>) -> AccessRules {
    effective_rules(&state.lock())
}

/// Save the access rules; they apply from the next connection. Returns them
/// as saved (trimmed labels, duplicates dropped).
#[tauri::command]
pub(crate) fn set_access_rules(state: tauri::State<'_, AppState>, rules: AccessRules) -> Result<AccessRules, String> {
    save_rules(&mut state.lock(), rules)
}

#[tauri::command]
pub(crate) fn get_idle_timeout(state: tauri::State<'_, AppState>) -> u32 {
    let state = state.lock();
    state.company.idle_timeout_minutes().unwrap_or(state.config.config.idle_timeout_minutes)
}

/// Minutes without viewer activity before a hosted session ends; 0 is never.
/// Applies from the next session.
#[tauri::command]
pub(crate) fn set_idle_timeout(state: tauri::State<'_, AppState>, minutes: u32) -> Result<(), String> {
    let mut state = state.lock();
    if state.company.idle_timeout_minutes().is_some() {
        return Err(state.company.refuse_change());
    }
    state.config.set_idle_timeout_minutes(minutes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::company::{mock::*, parse_sync, CompanyStore};
    use host_core::policy::{AllowMode, AllowedId, HoursRule, HoursSchedule};
    use serde_json::json;

    #[test]
    fn saving_rules_keeps_the_users_own_where_the_company_decides() {
        let dir = temp_dir("rules");
        let config = ConfigStore::load(&dir).unwrap();
        let mut state = RuntimeState::new(config, ContactStore::load(&dir).unwrap(), CompanyStore::load(&dir, None));
        let day = HoursSchedule { enabled: true, rules: vec![HoursRule { days: vec![1], start: 60, end: 120 }] };
        let new = AccessRules { mode: AllowMode::AutoAccept, allowed: vec![AllowedId { id: VIEWER.into(), label: String::new() }], hours: day.clone() };
        let manage = |state: &mut RuntimeState, viewers: &str, hours: serde_json::Value| {
            if !state.company.joined() { state.company.join("https://c.example.com".into(), "Acme"); }
            let reply = sync_reply(|reply| {
                reply["policy"]["viewers"] = json!(viewers);
                reply["policy"]["allowed_hours"] = hours;
            });
            let Ok(update) = parse_sync(reply.as_bytes(), SELF, 1) else { panic!() };
            state.company.apply(update);
        };
        manage(&mut state, "company", json!(null));
        save_rules(&mut state, new.clone()).unwrap();
        assert_eq!(state.config.access_rules(), AccessRules { hours: day.clone(), ..AccessRules::default() });
        let any_time = json!({"enabled": false, "rules": []});
        manage(&mut state, "anyone", any_time.clone());
        let shown = save_rules(&mut state, AccessRules { hours: HoursSchedule::default(), ..new.clone() }).unwrap();
        assert!(!shown.hours.enabled, "the company's hours are the ones in effect");
        assert_eq!(state.config.access_rules(), new);
        manage(&mut state, "company", any_time);
        assert!(save_rules(&mut state, AccessRules::default()).is_err());
        assert_eq!(state.config.access_rules(), new);
        let _ = fs::remove_dir_all(dir);
    }
}

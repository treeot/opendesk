//! Deep links: `opendesk://connect?id=<9 digits>[&relay=...]`.
//!
//! An invite link (see `viewer/src/lib/invite.ts`) uses this custom scheme, so
//! opening one, from a browser or anywhere else, brings OpenDesk forward and
//! prefills the device ID to connect to. The link never carries a password, so
//! it only fills the ID in; the user still enters the password and the host
//! still approves. The relay it may name is only asked for that connection and
//! never saved.
//!
//! Delivery differs by how the app was reached:
//! - already running: the `on_open_url` handler (macOS) or the single-instance
//!   argv (Windows/Linux) fires, and we emit a `deep-link` event to the window;
//! - cold start: the invite is stashed in [`PendingDeepLink`] and the frontend
//!   claims it once on load with the `take_deep_link` command.

use std::sync::Mutex;

use tauri::{AppHandle, Emitter};

/// What an invite link says: the device, and the relay to find it on if the
/// link names a usable one.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Invite {
    pub(crate) id: String,
    pub(crate) relay: Option<String>,
}

/// Holds an invite from a deep link that arrived before the frontend was
/// ready to receive it, delivered once via [`take_deep_link`].
#[derive(Default)]
pub(crate) struct PendingDeepLink(pub(crate) Mutex<Option<Invite>>);

/// Pull the 9-digit device ID out of an `opendesk://connect?id=...` link (or any
/// string carrying an `id=` query parameter). Returns `None` when there is no
/// usable ID, mirroring `parseInvite` on the frontend.
pub(crate) fn extract_invite_id(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let marker = text.find("id=")?;
    // Require `id=` to start the query or follow a `?`/`&`, not be part of a
    // longer key like "uuid=".
    if marker > 0 {
        let prev = bytes[marker - 1];
        if prev != b'?' && prev != b'&' {
            return find_after(text, marker + 1);
        }
    }
    let digits: String = text[marker + 3..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    if digits.len() == 9 {
        Some(digits)
    } else {
        // Keep scanning in case a later `id=` matches.
        find_after(text, marker + 1)
    }
}

/// Continue searching for an `id=` match from `from` onward.
fn find_after(text: &str, from: usize) -> Option<String> {
    text.get(from..).and_then(extract_invite_id)
}

/// The device and relay in an invite link, or `None` without a usable ID. A
/// relay address OpenDesk wouldn't accept in its settings is left out.
pub(crate) fn parse_invite(text: &str) -> Option<Invite> {
    let id = extract_invite_id(text)?;
    let relay = reqwest::Url::parse(text).ok()
        .and_then(|url| url.query_pairs().find(|(key, _)| key == "relay").map(|(_, relay)| relay.into_owned()))
        .filter(|relay| crate::company::check_relay_url(relay).is_ok());
    Some(Invite { id, relay })
}

/// Find the first `opendesk://` deep link among process arguments (how
/// Windows and Linux deliver one to an already-running instance).
pub(crate) fn invite_from_args<I, S>(args: I) -> Option<Invite>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    args.into_iter().find_map(|arg| {
        let arg = arg.as_ref();
        arg.starts_with("opendesk://").then(|| parse_invite(arg)).flatten()
    })
}

/// Deliver an invite: bring the window forward, emit the event for a
/// running frontend, and stash it for a frontend that has not loaded yet.
pub(crate) fn deliver(app: &AppHandle, invite: Invite) {
    use tauri::Manager;
    crate::startup::show_main_window(app);
    if let Some(state) = app.try_state::<PendingDeepLink>() {
        if let Ok(mut pending) = state.0.lock() {
            *pending = Some(invite.clone());
        }
    }
    let _ = app.emit("deep-link", invite);
}

/// The frontend claims a pending invite once on load. Clears it.
#[tauri::command]
pub(crate) fn take_deep_link(state: tauri::State<'_, PendingDeepLink>) -> Option<Invite> {
    state.0.lock().ok().and_then(|mut pending| pending.take())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_id_from_connect_link() {
        assert_eq!(extract_invite_id("opendesk://connect?id=123456789").as_deref(), Some("123456789"));
    }

    #[test]
    fn extracts_id_with_relay_after() {
        assert_eq!(
            extract_invite_id("opendesk://connect?id=905218437&relay=wss%3A%2F%2Fr").as_deref(),
            Some("905218437"),
        );
    }

    #[test]
    fn ignores_non_nine_digit_and_unrelated_keys() {
        assert_eq!(extract_invite_id("opendesk://connect?id=12345"), None);
        assert_eq!(extract_invite_id("opendesk://connect?uuid=123456789"), None);
        assert_eq!(extract_invite_id("opendesk://connect"), None);
    }

    #[test]
    fn finds_id_when_another_param_comes_first() {
        assert_eq!(
            extract_invite_id("opendesk://connect?relay=wss%3A%2F%2Fr&id=118273645").as_deref(),
            Some("118273645"),
        );
    }

    #[test]
    fn invite_from_args_picks_the_scheme_argument() {
        let args = ["--background", "opendesk://connect?id=730514826"];
        assert_eq!(invite_from_args(args), Some(Invite { id: "730514826".into(), relay: None }));
        assert_eq!(invite_from_args(["--background", "other"]), None);
    }

    #[test]
    fn a_links_relay_is_kept_only_if_it_is_a_usable_address() {
        let relay = |link: &str| parse_invite(&format!("opendesk://connect?id=905218437&relay={link}")).unwrap().relay;
        assert_eq!(relay("wss%3A%2F%2Frelay.example.com%2Fws").as_deref(), Some("wss://relay.example.com/ws"));
        for bad in ["", "https%3A%2F%2Fexample.com", "ws%3A%2F%2Frelay.example.com%2Fws", "wss%3A%2F%2Fuser%3Apw%40example.com", "javascript%3Aalert(1)"] {
            assert_eq!(relay(bad), None, "{bad}");
        }
    }
}

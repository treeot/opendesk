//! Event payloads sent to the UI, and `emit` (which also logs lifecycle events).

use super::*;

#[derive(Serialize)]
pub(crate) struct Identity {
    pub(crate) id: String,
    pub(crate) password: String,
}
#[derive(Serialize, Clone)]
pub(crate) struct PasswordResponse {
    pub(crate) password: String,
}
#[derive(Serialize)]
pub(crate) struct AppConfig {
    pub(crate) relay_url: String,
    pub(crate) relay_urls: Vec<String>,
    pub(crate) recent_ids: Vec<String>,
    pub(crate) clipboard_sync: bool,
    pub(crate) allow_virtual_displays: bool,
    pub(crate) recordings_max_bytes: u64,
    pub(crate) record_incoming_sessions: bool,
}
#[derive(Serialize)]
pub(crate) struct UnattendedStatus {
    pub(crate) enabled: bool,
    pub(crate) has_password: bool,
    pub(crate) twofa_enabled: bool,
    /// Turned on and every secret it needs could be read from the keyring.
    pub(crate) ready: bool,
    /// Why unattended access is on but not working, for the user.
    pub(crate) problem: Option<String>,
}
#[derive(Serialize)]
pub(crate) struct PermissionStatus {
    pub(crate) screen_recording: bool,
    pub(crate) accessibility: bool,
}
#[derive(Serialize, Clone)]
pub(crate) struct StatusEvent {
    pub(crate) state: &'static str,
}
/// The host reported its MAC during a session and it was saved to this contact.
#[derive(Serialize, Clone)]
pub(crate) struct ContactMacEvent {
    pub(crate) id: String,
    pub(crate) mac: String,
}
#[derive(Serialize, Clone)]
pub(crate) struct IncomingRequest {
    pub(crate) peer_id: String,
    pub(crate) fingerprint: String,
    /// The claimed peer ID is on the allow list. Informational only: the ID
    /// is not authenticated, so known devices still need approval.
    pub(crate) known: bool,
    /// The company's name for this viewer. Set only when the company's relay
    /// vouches for the ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) label: Option<String>,
    /// The company decides who may connect, so "always allow" does nothing.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) managed: bool,
}
#[derive(Serialize, Clone)]
pub(crate) struct SessionStarted {
    pub(crate) role: &'static str,
    pub(crate) remote_id: String,
}
#[derive(Serialize, Clone)]
pub(crate) struct SessionEnded {
    pub(crate) reason: String,
}
/// A pending 2FA enrollment: shown to the user until they confirm a code.
#[derive(Serialize)]
pub(crate) struct TotpEnrollment {
    pub(crate) uri: String,
    pub(crate) secret: String,
    /// QR modules for `uri`, row-major, `qr_width` x `qr_width`; true = dark.
    pub(crate) qr_width: usize,
    pub(crate) qr_modules: Vec<bool>,
}
/// The device ID changed because a relay said it belonged to another device.
#[derive(Serialize, Clone)]
pub(crate) struct IdentityChangedEvent {
    pub(crate) id: String,
}
/// A relay that refuses this device's ID. Sent as the whole current list in
/// `identity_conflicts` whenever it changes.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdentityConflict {
    pub(crate) relay: String,
    /// "taken" (another device's ID there) or "in_use" (a copy of this one).
    pub(crate) kind: &'static str,
    pub(crate) message: String,
}
#[derive(Serialize, Clone)]
pub(crate) struct IdentityConflictsEvent {
    pub(crate) conflicts: Vec<IdentityConflict>,
}
#[derive(Serialize, Clone)]
pub(crate) struct ErrorEvent {
    pub(crate) message: String,
}
/// The host wants a 2FA code before it will let the viewer in. `reason` is
/// "required" (none was sent) or "invalid" (the code was wrong, expired, or
/// already used). The UI shows a popup for the code instead of an error.
#[derive(Serialize, Clone)]
pub(crate) struct TwofaPromptEvent {
    pub(crate) reason: &'static str,
}
/// Base64-encode bytes for an IPC event payload (avoids JSON `number[]`).
/// Video skips events entirely and streams raw bytes (see `VideoSink`).
pub(crate) fn b64(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}
#[derive(Serialize, Clone)]
pub(crate) struct MonitorListEvent { pub(crate) monitors: Vec<MonitorInfo> }
/// The host lets the viewer add up to `max` virtual displays.
#[derive(Serialize, Clone)]
pub(crate) struct VirtualDisplaySupportEvent { pub(crate) max: u32 }
#[derive(Serialize, Clone)]
pub(crate) struct VirtualDisplayAddedEvent { pub(crate) id: u32 }
#[derive(Serialize, Clone)]
pub(crate) struct VirtualDisplayRefusedEvent { pub(crate) code: String }
/// The host can stream up to `max` extra monitors in their own windows.
#[derive(Serialize, Clone)]
pub(crate) struct MultiMonitorSupportEvent { pub(crate) max: u32 }
/// A per-monitor aux stream started or stopped.
#[derive(Serialize, Clone)]
pub(crate) struct MonitorStreamEvent { pub(crate) id: u32 }
/// The host refused an aux stream for monitor `id`.
#[derive(Serialize, Clone)]
pub(crate) struct MonitorStreamRefusedEvent { pub(crate) id: u32, pub(crate) code: String }
/// Privacy mode turned on or off on the host.
#[derive(Serialize, Clone)]
pub(crate) struct PrivacyModeEvent { pub(crate) on: bool }
/// The host records this session on its own disk (or stopped doing so).
#[derive(Serialize, Clone)]
pub(crate) struct SessionRecordingEvent { pub(crate) on: bool }
/// The host's cursor image; `rgba` is base64 of straight-alpha RGBA.
#[derive(Serialize, Clone)]
pub(crate) struct CursorShapeEvent {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) hot_x: u16,
    pub(crate) hot_y: u16,
    pub(crate) rgba: String,
}
/// The host's cursor as a ready `data:` URL the UI can use as is.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct CursorUrlEvent {
    pub(crate) url: String,
    pub(crate) hot_x: u16,
    pub(crate) hot_y: u16,
}

/// Cursor shapes the host sent this session, by id, so a `CursorRef` costs
/// the host a few bytes and the UI no decoding. Keeps the same first
/// `MAX_CACHED` shapes the host remembers. One per connection attempt.
#[derive(Default)]
pub(crate) struct CursorCache(HashMap<u32, CursorUrlEvent>);

impl CursorCache {
    /// The event for a new shape. `None` if `png` is not plain base64, which
    /// also keeps it from breaking out of the CSS `url()`.
    pub(crate) fn image(&mut self, id: u32, size: (u16, u16), hot_x: u16, hot_y: u16, png: &str) -> Option<CursorUrlEvent> {
        if png.is_empty() || !png.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')) {
            return None;
        }
        // Browsers ignore a cursor whose hotspot lies outside the image.
        let (hot_x, hot_y) = (hot_x.min(size.0.saturating_sub(1)), hot_y.min(size.1.saturating_sub(1)));
        let event = CursorUrlEvent { url: format!("data:image/png;base64,{png}"), hot_x, hot_y };
        if self.0.len() < host_core::cursor::MAX_CACHED {
            self.0.insert(id, event.clone());
        }
        Some(event)
    }

    /// The event for a shape sent before, if it is known.
    pub(crate) fn get(&self, id: u32) -> Option<CursorUrlEvent> {
        self.0.get(&id).cloned()
    }
}

/// A remote directory listing for the file manager, or an error.
#[derive(Serialize, Clone)]
pub(crate) struct RemoteListingEvent {
    pub(crate) path: String,
    pub(crate) entries: Vec<protocol::browse::DirEntry>,
    pub(crate) error: Option<String>,
}
/// Which password the host accepted for this session: its rotating session
/// password (`true`) does not survive a host restart.
#[derive(Serialize, Clone)]
pub(crate) struct ViewerAuthEvent { pub(crate) session_password: bool }
/// Something the host user should know about, shown as an info toast.
#[derive(Serialize, Clone)]
pub(crate) struct HostNoticeEvent { pub(crate) message: &'static str }
/// The viewer's media path ("direct", "turn" or "relay"), its latest measured
/// round trip and packet loss. `rtt_ms` stays `None` until a real sample
/// exists, and for hosts too old to report one; `loss_pct` is only measured
/// on the UDP paths (the relay runs over TCP).
#[derive(Serialize, Clone, Debug, PartialEq)]
pub(crate) struct LinkStatsEvent { pub(crate) path: &'static str, pub(crate) rtt_ms: Option<u32>, pub(crate) loss_pct: Option<f32> }

impl LinkStatsEvent {
    pub(crate) fn new(link: &host_core::transport::LinkStatus, now: Instant) -> Self {
        // Nearest ms, but a sub-millisecond LAN reads as 1 ms rather than 0.
        let rtt_ms = link.rtt(now).map(|rtt| u32::try_from((rtt.as_micros() + 500) / 1_000).unwrap_or(u32::MAX).max(1));
        // A tenth of a percent is as fine as anyone reads it.
        let loss_pct = link.loss(now).map(|fraction| ((fraction * 1_000.0).round() / 10.0) as f32);
        Self { path: link.path.as_str(), rtt_ms, loss_pct }
    }
}
#[derive(Serialize, Clone)]
pub(crate) struct AudioFrameEvent { pub(crate) sample_rate: u32, pub(crate) channels: u8, pub(crate) samples: String }
#[derive(Serialize, Clone)]
#[allow(dead_code)]
pub(crate) struct FileOffer {
    pub(crate) id: u64,
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) from: String,
    /// Where the file will be saved, so the host sees a viewer-chosen upload
    /// directory before accepting (not just the default Downloads folder).
    pub(crate) dir: String,
    /// For a folder: how many files it holds (`size` is their total).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) files: Option<u32>,
}
#[derive(Serialize, Clone)]
pub(crate) struct FileProgress {
    pub(crate) id: u64,
    pub(crate) transferred: u64,
    pub(crate) total: u64,
    pub(crate) direction: &'static str,
    /// For a folder: files finished so far and in all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) files_done: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) files_total: Option<u32>,
}

#[derive(Serialize, Clone)]
pub(crate) struct FileDone {
    pub(crate) id: u64,
    /// Where a received file was saved; `None` for outgoing transfers.
    pub(crate) path: Option<String>,
}
#[derive(Serialize, Clone)]
pub(crate) struct FileError {
    pub(crate) id: u64,
    pub(crate) message: String,
}
/// An inbound chat message from the peer. The UI echoes locally sent messages
/// itself, so only the peer's messages ever reach it as this event.
#[derive(Serialize, Clone)]
pub(crate) struct ChatMessage {
    pub(crate) text: String,
}

/// The host-enforced permissions for the connected viewer. Sent whenever they
/// change so the control panel stays in sync. All default to enabled.
#[derive(Serialize, Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViewerPermissionsEvent {
    pub(crate) control: bool,
    pub(crate) files: bool,
    pub(crate) clipboard: bool,
    pub(crate) audio: bool,
    pub(crate) forwarding: bool,
    /// What the company keeps off, and the company's name.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) locked: Vec<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) managed_by: Option<String>,
}

/// One line in the host's session activity log.
#[derive(Serialize, Clone)]
pub(crate) struct ActivityEvent {
    /// Unix milliseconds.
    pub(crate) at: u64,
    pub(crate) kind: String,
    pub(crate) detail: String,
}

/// Emit an `activity` line stamped with the current time.
pub(crate) fn emit_activity(app: &AppHandle, kind: &str, detail: impl Into<String>) {
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as u64)
        .unwrap_or(0);
    emit(app, "activity", ActivityEvent { at, kind: kind.to_owned(), detail: detail.into() });
}

/// Lifecycle events that also go to the log file, so a bug report can include
/// what happened. Media and progress events are too frequent to log.
pub(crate) const LOGGED_EVENTS: &[&str] = &["status_changed", VIEWER_STATUS, "session_started", "session_ended", "incoming_request", "error", "twofa_prompt", "file_error", "identity_changed", "identity_conflicts", "chat_message", "activity"];

/// The outgoing (viewer) session's own status. `status_changed` is only ever
/// the host's presence, so a host hiccup never shows up in a viewer session.
pub(crate) const VIEWER_STATUS: &str = "viewer_status";

/// Last hosting presence sent to the UI, read by the tray.
static HOST_STATUS: std::sync::Mutex<&str> = std::sync::Mutex::new("offline");

pub(crate) fn emit_host_status(app: &AppHandle, state: &'static str) {
    remember_host_status(state);
    crate::startup::sync_tray(app, state);
    emit(app, "status_changed", StatusEvent { state });
}

fn remember_host_status(state: &'static str) {
    *HOST_STATUS.lock().unwrap_or_else(|error| error.into_inner()) = state;
}

pub(crate) fn host_status() -> &'static str {
    *HOST_STATUS.lock().unwrap_or_else(|error| error.into_inner())
}

pub(crate) fn emit<T: Serialize + Clone>(app: &AppHandle, event: &str, payload: T) {
    if LOGGED_EVENTS.contains(&event) {
        let details = serde_json::to_string(&payload).unwrap_or_default();
        if event.ends_with("error") { log::warn!("{event} {details}"); } else { log::info!("{event} {details}"); }
    }
    let _ = app.emit(event, payload);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_cache_serves_refs_and_rejects_odd_data() {
        let mut cache = CursorCache::default();
        let event = cache.image(7, (4, 4), 1, 2, "iVBORw0KGgo=").unwrap();
        assert_eq!(event.url, "data:image/png;base64,iVBORw0KGgo=");
        assert_eq!(cache.get(7), Some(event));
        assert_eq!(cache.get(9), None);
        assert_eq!(cache.image(8, (4, 4), 9, 9, "AA==").map(|event| (event.hot_x, event.hot_y)), Some((3, 3)));
        assert_eq!(cache.image(9, (4, 4), 0, 0, "abc) , url(x"), None);
        assert_eq!(cache.image(9, (4, 4), 0, 0, ""), None);
        for id in 100..400 {
            cache.image(id, (4, 4), 0, 0, "AA==");
        }
        assert!(cache.get(100).is_some());
        assert!(cache.get(399).is_none(), "only the first shapes are kept, like the host");
    }

    #[test]
    fn remembers_the_last_host_status() {
        remember_host_status("online");
        assert_eq!(host_status(), "online");
        remember_host_status("offline");
        assert_eq!(host_status(), "offline");
    }

    #[test]
    fn link_stats_report_the_path_and_only_real_rtt_samples() {
        use host_core::transport::{LinkStatus, MediaPath, RttMeter};
        let meter = Arc::new(RttMeter::default());
        let link = LinkStatus::new(MediaPath::Relay, Arc::clone(&meter));
        let now = Instant::now();
        assert_eq!(LinkStatsEvent::new(&link, now), LinkStatsEvent { path: "relay", rtt_ms: None, loss_pct: None });
        meter.record(Duration::from_micros(14_200), now);
        assert_eq!(LinkStatsEvent::new(&link, now).rtt_ms, Some(14));
        meter.record(Duration::from_micros(300), now);
        assert_eq!(LinkStatsEvent::new(&link, now).rtt_ms, Some(1));
        let direct = LinkStatus::new(MediaPath::Direct, Arc::new(RttMeter::default()));
        assert_eq!(serde_json::to_string(&LinkStatsEvent::new(&direct, now)).unwrap(), r#"{"path":"direct","rtt_ms":null,"loss_pct":null}"#);
        let turn = LinkStatus::new(MediaPath::Turn, Arc::new(RttMeter::default()));
        assert_eq!(LinkStatsEvent::new(&turn, now).path, "turn");
        let loss = Arc::new(host_core::transport::LossMeter::default());
        let direct = direct.with_loss(Arc::clone(&loss));
        loss.record(0.01234, now);
        assert_eq!(LinkStatsEvent::new(&direct, now).loss_pct, Some(1.2));
    }
}

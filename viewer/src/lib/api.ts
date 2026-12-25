import { Channel, invoke as tauriInvoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { disable as disableAutostart, enable as enableAutostart, isEnabled as isAutostartEnabled } from "@tauri-apps/plugin-autostart";
import { open as openDialog, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { devInvoke } from "./devMock";

// True inside the real Tauri window; false in a plain browser (`npm run dev`),
// where there is no bridge and we fall back to fake data so the UI still runs.
const isTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
// Use the real bridge inside Tauri, and under vitest (where tests supply their
// own tauri mocks). Only a plain browser dev server falls back to fake data.
const useBridge = isTauri || import.meta.env?.MODE === "test";
/** True in the plain-browser dev view (no Tauri bridge); drives fake-data mode. */
export const isDevBrowser = !useBridge;
const invoke: typeof tauriInvoke = useBridge ? tauriInvoke : ((command: string, args?: Record<string, unknown>) => devInvoke(command, args)) as typeof tauriInvoke;

export type Status = "offline" | "online" | "connecting" | "reconnecting" | "in_session";
export interface Identity { id: string; password: string }
/** A relay refusing this device's ID: another device's ID there ("taken"), or a copy of this device online with it ("in_use"). */
export interface IdentityConflict { relay: string; kind: "taken" | "in_use"; message: string }
export interface AppConfig { relay_url: string; relay_urls: string[]; recent_ids: string[]; clipboard_sync: boolean; allow_virtual_displays: boolean; recordings_max_bytes?: number; record_incoming_sessions?: boolean }
/** `ready` means the keyring answered and connections skip approval; `problem` says why not when it is on. */
export interface UnattendedStatus { enabled: boolean; has_password: boolean; twofa_enabled: boolean; ready: boolean; problem: string | null }
/** `needs_update` says why the service should be set up again; null when it is up to date. `ctrl_alt_del_blocked`: a policy on this computer keeps it from sending Ctrl+Alt+Del. */
export interface WindowsServiceStatus { supported: boolean; installed: boolean; running: boolean; needs_update: string | null; ctrl_alt_del_blocked?: boolean }
export interface PermissionStatus { screen_recording: boolean; accessibility: boolean }
/** `label` is the company's name for the viewer, sent only when the company's relay checked the ID; `managed` means the company decides who may connect. */
export interface IncomingRequest { peer_id: string; fingerprint: string; known: boolean; label?: string; managed?: boolean }
export interface SessionStarted { role: "host" | "viewer"; remote_id: string }
export interface SessionEnded { reason: string }
export interface ErrorEvent { message: string }
/** The host wants a 2FA code: "required" (none sent) or "invalid" (rejected). */
export interface TwofaPrompt { reason: "required" | "invalid" }
export interface StatusChanged { state: Status }
export interface AudioFrame { sample_rate: number; channels: number; samples: string } // base64 of little-endian i16 PCM
/** An incoming file, or a folder when `files` (its file count) is set; `size` is then the total. */
export interface FileOffer { id: number; name: string; size: number; from: string; dir: string; files?: number }
/** `files_done`/`files_total` are set for folder transfers. */
export interface FileProgress { id: number; transferred: number; total: number; direction: "send" | "receive" | string; files_done?: number; files_total?: number }
export interface FileDone { id: number; path?: string | null }
export interface FileError { id: number; message: string }
export interface Contact { id: string; alias: string; last_connected: number | null; mac?: string | null; has_saved_password?: boolean; notes?: string; tags?: string[]; favorite?: boolean }
/** Editable details of a saved device. */
export interface ContactEdit { alias: string; notes: string; tags: string[]; favorite: boolean }
/** What an address book import changed; passwords go to the OS keyring. */
export interface ImportSummary { added: number; updated: number; unchanged: number; passwords: { saved: number; kept_existing: number; failed: number } }
export interface TotpEnrollment { uri: string; secret: string; qr_width: number; qr_modules: boolean[] }
/** `is_virtual`: a virtual display this session added, which the viewer may remove. */
export interface MonitorInfo { id: number; name: string; width: number; height: number; is_primary: boolean; is_virtual?: boolean }
/** Media path of a viewer session and its measured round trip; `rtt_ms` is null until there is a real sample. */
/** `direct` is peer-to-peer UDP, `turn` is UDP through a TURN server, `relay` is TCP through the OpenDesk relay. */
export type LinkPath = "direct" | "turn" | "relay";
/** `loss_pct` is packet loss on the UDP paths; older builds and the relay don't report it. */
export interface LinkStats { path: LinkPath; rtt_ms: number | null; loss_pct?: number | null }
/** Host-enforced capabilities for the connected viewer; all default to enabled and reset each session. */
export type Capability = "control" | "files" | "clipboard" | "audio" | "forwarding";
/** `locked` are the ones the company (`managed_by`) keeps off. */
export type ViewerPermissions = Record<Capability, boolean> & { locked?: Capability[]; managed_by?: string };
/** One line in the host's session activity log; `at` is Unix milliseconds. */
export interface Activity { at: number; kind: string; detail: string }
/** How the host uses its allowed IDs: only mark them in the prompt, accept them without the prompt, or refuse every other ID. */
export type AllowMode = "mark_known" | "auto_accept" | "only_listed";
export interface AllowedId { id: string; label: string }
/** A weekly window in the host's local time. Days are 0 (Monday) to 6 (Sunday); times are minutes after midnight. An end before the start runs past midnight; equal start and end is the whole day. */
export interface HoursRule { days: number[]; start: number; end: number }
export interface HoursSchedule { enabled: boolean; rules: HoursRule[] }
export interface AccessRules { mode: AllowMode; allowed: AllowedId[]; hours: HoursSchedule }
export const getAccessRules = () => invoke<AccessRules>("get_access_rules");
export const setAccessRules = (rules: AccessRules) => invoke<AccessRules>("set_access_rules", { rules });
export const getIdleTimeout = () => invoke<number>("get_idle_timeout");
export const setIdleTimeout = (minutes: number) => invoke<void>("set_idle_timeout", { minutes });
/** Answer the host's idle warning so it keeps the session. */
export const stayConnected = () => invoke<void>("stay_connected");
/** What the company decides for this device; null leaves it to the user. */
export interface CompanyPolicy { viewers: "anyone" | "company"; skip_prompt: boolean; allow_control: boolean | null; allow_files: boolean | null; allow_clipboard: boolean | null; allow_audio: boolean | null; allow_forwarding: boolean | null; record_sessions: boolean | null; idle_timeout_minutes: number | null; allowed_hours: HoursSchedule | null; prevent_leave: boolean }
/** A company device this one may connect to. */
export interface CompanyDevice { peer_id: string; name: string; group: string; os: string; online: boolean }
/** `last_sync_at` is Unix seconds. `unreachable` says why nobody can connect to this device, `error` why the last sync failed. `policy` is null until the first sync. `relays_online` are the addresses of the company relays this device can be reached on now; `saved_passwords` are the IDs of company devices with a remembered password. */
export interface CompanyStatus { joined: boolean; org_name: string; console_url: string; device_name: string; group: string; plan_active: boolean; last_sync_at: number | null; error: string | null; needs_rejoin: boolean; can_leave: boolean; unreachable: string | null; policy: CompanyPolicy | null; relays: { url: string; region: string }[]; allowed_viewers: { peer_id: string; label: string }[]; directory: CompanyDevice[]; unsent_events: number; relays_online: string[]; saved_passwords: string[] }
export const getCompanyStatus = () => invoke<CompanyStatus>("get_company_status");
export const suggestedDeviceName = () => invoke<string>("suggested_device_name");
export const joinCompany = (consoleUrl: string, code: string, deviceName: string) => invoke<CompanyStatus>("join_company", { consoleUrl, code, deviceName });
export const syncCompanyNow = () => invoke<CompanyStatus>("sync_company_now");
/** Resolves to something the user should still do, or null. */
export const leaveCompany = () => invoke<string | null>("leave_company");
export interface AuditEvent { at: number; event: string; peer_id: string | null; address: string | null; detail: string | null; duration_seconds: number | null; filename: string | null; size_bytes: number | null; path?: string | null }
export const getAuditEvents = () => invoke<AuditEvent[]>("get_audit_events");

export const getIdentity = () => invoke<Identity>("get_identity");
export const rotatePassword = () => invoke<{ password: string }>("rotate_password");
/** Replaces this device's ID and registration token; resolves to the new ID. */
export const resetIdentity = () => invoke<string>("reset_identity");
export const getIdentityConflicts = () => invoke<IdentityConflict[]>("get_identity_conflicts");
export const getConfig = () => invoke<AppConfig>("get_config");
export const listContacts = () => invoke<Contact[]>("list_contacts");
export const listAllowed = () => invoke<string[]>("list_allowed");
export const addAllowed = (peer_id: string) => invoke<void>("add_allowed", { peerId: peer_id });
export const removeAllowed = (peer_id: string) => invoke<void>("remove_allowed", { peerId: peer_id });
export const addContact = (alias: string, peer_id: string) => invoke<Contact>("add_contact", { alias, peerId: peer_id });
export const removeContact = (peer_id: string) => invoke<void>("remove_contact", { peerId: peer_id });
export const touchContact = (peer_id: string) => invoke<void>("touch_contact", { peerId: peer_id });
/** Save (or, with null, forget) the password for a device in the OS keyring. */
export const setContactPassword = (peer_id: string, password: string | null) => invoke<void>("set_contact_password", { peerId: peer_id, password });
export const setContactMac = (peer_id: string, mac: string) => invoke<Contact>("set_contact_mac", { peerId: peer_id, mac });
export const wakeContact = (peer_id: string) => invoke<void>("wake_contact", { peerId: peer_id });
export const updateContact = (peer_id: string, edit: ContactEdit) => invoke<Contact>("update_contact", { peerId: peer_id, edit });
/** Write the address book to `path`; resolves to the number of devices written. */
export const exportContacts = (path: string, includePasswords: boolean) => invoke<number>("export_contacts", { path, includePasswords });
/** Validate and merge an address book file into the saved devices. */
export const importContacts = (path: string) => invoke<ImportSummary>("import_contacts", { path });
const addressBookFilter = [{ name: "OpenDesk address book", extensions: ["json"] }];
/** Native save dialog for an address book export; null when cancelled. */
export const pickAddressBookExportPath = async (): Promise<string | null> => {
  if (!useBridge) return "/Users/you/Documents/opendesk-address-book.json";
  return (await saveDialog({ title: "Export address book", defaultPath: "opendesk-address-book.json", filters: addressBookFilter })) ?? null;
};
/** Native open dialog for an address book import; null when cancelled. */
export const pickAddressBookImportPath = async (): Promise<string | null> => {
  if (!useBridge) return "/Users/you/Documents/opendesk-address-book.json";
  const selected = await openDialog({ multiple: false, directory: false, title: "Import address book", filters: addressBookFilter });
  return typeof selected === "string" ? selected : null;
};
export const setRelay = (url: string) => invoke<void>("set_relay", { url });
export const setRelays = (urls: string[]) => invoke<void>("set_relays", { urls });
export const listRelays = () => invoke<string[]>("list_relays");
export const getUnattendedStatus = () => invoke<UnattendedStatus>("get_unattended_status");
export const getWindowsServiceStatus = () => invoke<WindowsServiceStatus>("windows_service_status");
export const installWindowsService = () => invoke<WindowsServiceStatus>("install_windows_service");
export const uninstallWindowsService = () => invoke<WindowsServiceStatus>("uninstall_windows_service");
export const setUnattendedAccess = (enabled: boolean, password: string | null) => invoke<UnattendedStatus>("set_unattended_access", { enabled, password });
/** Enabling returns a pending enrollment; 2FA is active only after confirmUnattended2fa. */
export const setUnattended2fa = (enabled: boolean) => invoke<TotpEnrollment | null>("set_unattended_2fa", { enabled });
export const confirmUnattended2fa = (code: string) => invoke<UnattendedStatus>("confirm_unattended_2fa", { code });
export const permissionStatus = () => invoke<PermissionStatus>("permission_status");
/** The app version for the About screen (release tag in built apps). */
export const appVersion = () => invoke<string>("app_version");
export const openPermissionSettings = (which: "screen" | "accessibility") => invoke<void>("open_permission_settings", { which });
// Tauri v2 exposes Rust snake_case params to JS as camelCase (peerId/targetId).
export const respondToRequest = (peer_id: string, allow: boolean, always: boolean) => invoke<void>("respond_to_request", { peerId: peer_id, allow, always });
/** Read from the OS sign-in entry each time; there is no saved copy in our config. */
export const getStartAtSignIn = () => useBridge ? isAutostartEnabled() : Promise.resolve(false);
export const setStartAtSignIn = (enabled: boolean) => useBridge ? (enabled ? enableAutostart() : disableAutostart()) : Promise.resolve();
/** True when closing the window hides it to the tray instead of quitting. */
export const closeKeepsRunning = () => invoke<boolean>("close_keeps_running");
export const quitApp = () => invoke<void>("quit_app");
export const startHosting = () => invoke<void>("start_hosting");
export const stopHosting = () => invoke<void>("stop_hosting");
/** `link_relay` is the relay an invite link names; it is used for this connection only. */
export const connect = (target_id: string, password: string, auth_code?: string, link_relay?: string) => invoke<void>("connect", { targetId: target_id, password, ...(auth_code ? { authCode: auth_code } : {}), ...(link_relay ? { linkRelay: link_relay } : {}) });
export const sendAuthCode = (code: string) => invoke<void>("send_auth_code", { code });
export const disconnect = () => invoke<void>("disconnect");
/** The encoded event goes as the raw IPC body: no JSON number array. */
export const sendInput = (bytes: Uint8Array) => invoke<void>("send_input", bytes);
export const selectMonitor = (id: number) => invoke<void>("select_monitor", { id });
/** Cap the stream bitrate at `bps`, or 0 for the host's automatic behavior. */
export const setMaxBitrate = (bps: number) => invoke<void>("set_max_bitrate", { bps });
/** Tell the host which codecs this viewer can decode (lets it offer HEVC). */
export const setDecoderCodecs = (hevc: boolean) => invoke<void>("set_decoder_codecs", { hevc });
export const setTextReadability = (enabled: boolean) => invoke<void>("set_text_readability", { enabled });
/** Forward local `127.0.0.1:localPort` to the host's `127.0.0.1:remotePort`. */
export const startForward = (localPort: number, remotePort: number) => invoke<void>("start_forward", { localPort, remotePort });
export const stopForward = (localPort: number) => invoke<void>("stop_forward", { localPort });
/** Active forwards as `[localPort, remotePort]` pairs. */
export const listForwards = () => invoke<[number, number][]>("list_forwards");
export const requestKeyframe = () => invoke<void>("request_keyframe");
export const addVirtualDisplay = (width: number, height: number, hidpi: boolean) => invoke<void>("add_virtual_display", { width, height, hidpi });
export const removeVirtualDisplay = (id: number) => invoke<void>("remove_virtual_display", { id });
export const sendSecureAttention = () => invoke<void>("send_secure_attention");
export const setAllowVirtualDisplays = (enabled: boolean) => invoke<void>("set_allow_virtual_displays", { enabled });
/** Windows' virtual display driver (Amyuni's): `applies` only on 64-bit Windows; `license` is Amyuni's, shown before installing. */
export interface DisplayDriver { applies: boolean; installed: boolean; license: string }
/** `restart`: Windows wants a restart to finish. */
export interface DisplayDriverChange { status: DisplayDriver; restart: boolean }
export const getDisplayDriver = () => invoke<DisplayDriver>("virtual_display_driver_status");
/** Downloads the driver from amyuni.com, checks it, and installs it (Windows asks for administrator approval). */
export const installDisplayDriver = () => invoke<DisplayDriverChange>("install_virtual_display_driver");
export const uninstallDisplayDriver = () => invoke<DisplayDriverChange>("uninstall_virtual_display_driver");
/**
 * Stream video frame messages (raw bytes: header plus access unit, see
 * video.ts) to `handler` over a binary channel. Call the returned function to
 * stop; a later startVideo from a remounted screen is not affected by it.
 */
export function startVideo(handler: (message: ArrayBuffer) => void): () => void {
  const channel = new Channel<ArrayBuffer>(handler);
  const started = invoke<void>("start_video", { channel });
  let stopped = false;
  return () => {
    if (stopped) return;
    stopped = true;
    channel.onmessage = () => {};
    // After start resolves, so the backend never sees stop before start.
    void started.then(() => invoke<void>("stop_video", { id: channel.id })).catch(() => {});
  };
}
/**
 * Like {@link startVideo}, for an extra monitor window. Frames for `monitor`
 * (the host's monitor id) stream to `handler`. Call the returned function to
 * stop.
 */
export function startMonitorVideo(monitor: number, handler: (message: ArrayBuffer) => void): () => void {
  const channel = new Channel<ArrayBuffer>(handler);
  const started = invoke<void>("start_monitor_video", { monitor, channel });
  let stopped = false;
  return () => {
    if (stopped) return;
    stopped = true;
    channel.onmessage = () => {};
    void started.then(() => invoke<void>("stop_monitor_video", { monitor, id: channel.id })).catch(() => {});
  };
}
/** Ask the host to start streaming monitor `id` as its own window. */
export const openMonitorStream = (id: number) => invoke<void>("open_monitor_stream", { id });
/** Ask the host to stop the aux stream for monitor `id`. */
export const closeMonitorStream = (id: number) => invoke<void>("close_monitor_stream", { id });
/** Point the host's input at monitor `id` without switching the main view. */
export const setInputMonitor = (id: number) => invoke<void>("set_input_monitor", { id });
/**
 * Which of `ids` (saved device IDs) have a host online on the configured
 * relays right now. Returns the online subset; resolves to `[]` on any relay
 * error so the address book degrades to "unknown" rather than failing.
 */
export const getPresence = async (ids: string[]): Promise<string[]> => {
  try {
    return await invoke<string[]>("get_presence", { ids });
  } catch {
    return [];
  }
};
export const sendChat = (text: string) => invoke<void>("send_chat", { text });
export const setClipboardSync = (enabled: boolean) => invoke<void>("set_clipboard_sync", { enabled });
export const setAudioMuted = (muted: boolean) => invoke<void>("set_audio_muted", { muted });
/** Host-enforced viewer permissions for the current session. */
export const getViewerPermissions = () => invoke<ViewerPermissions>("get_viewer_permissions");
export const setViewerPermission = (capability: Capability, allowed: boolean) => invoke<void>("set_viewer_permission", { capability, allowed });
/** Ends the current viewer session but keeps hosting (re-registers for the next viewer). */
export const disconnectViewer = () => invoke<void>("disconnect_viewer");
export const sendFile = (path: string) => invoke<number>("send_file", { path });
/** Native file picker; resolves to the chosen path or null when cancelled. */
export const pickFile = async (): Promise<string | null> => {
  if (!useBridge) return "/Users/you/Documents/demo-file.pdf";
  const selected = await openDialog({ multiple: false, directory: false, title: "Send file" });
  return typeof selected === "string" ? selected : null;
};
/** Native folder picker; resolves to the chosen path or null when cancelled. */
export const pickFolder = async (): Promise<string | null> => {
  if (!useBridge) return "/Users/you/Documents/demo-folder";
  const selected = await openDialog({ multiple: false, directory: true, title: "Send folder" });
  return typeof selected === "string" ? selected : null;
};
/** Stop a folder transfer in either direction. */
export const cancelTransfer = (id: number) => invoke<void>("cancel_transfer", { id });
/** Files dropped anywhere on the window; `over` reports drag hover state. */
export const onFileDrop = (handler: (event: { type: "over" | "drop" | "leave"; paths: string[] }) => void): Promise<UnlistenFn> =>
  !useBridge ? Promise.resolve(() => {}) :
  getCurrentWebview().onDragDropEvent(({ payload }) => {
    if (payload.type === "drop") handler({ type: "drop", paths: payload.paths });
    else if (payload.type === "leave") handler({ type: "leave", paths: [] });
    else handler({ type: "over", paths: [] });
  });
export const respondFile = (id: number, accept: boolean) => invoke<void>("respond_file", { id, accept });
// Recordings stream to disk in chunks (base64, like audio events) so long
// sessions are never held in memory.
export const startRecording = (suggestedName: string) => invoke<number>("start_recording", { suggestedName });
export const appendRecording = (id: number, chunk: ArrayBuffer) => invoke<void>("append_recording", { id, chunk: toBase64(new Uint8Array(chunk)) });
export const finishRecording = (id: number) => invoke<string>("finish_recording", { id });

/** A finished session recording on disk, newest first. */
export interface RecordingEntry { name: string; path: string; size: number; modified: number }
/** `"host"` lists this computer's recordings of incoming sessions. */
export type RecordingSource = "viewer" | "host";
export const listRecordings = (source: RecordingSource = "viewer") => invoke<RecordingEntry[]>("list_recordings", { source });
/** Record every incoming session on this computer (applies from the next session). */
export const setRecordIncomingSessions = (enabled: boolean) => invoke<void>("set_record_incoming_sessions", { enabled });
export const deleteRecording = (path: string) => invoke<void>("delete_recording", { path });
/** Cap total recordings on disk at `bytes` (0 = no cap); prunes oldest first. */
export const setRecordingsMaxBytes = (bytes: number) => invoke<void>("set_recordings_max_bytes", { bytes });

function toBase64(bytes: Uint8Array): string {
  let binary = "";
  for (let i = 0; i < bytes.length; i += 0x8000) binary += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return btoa(binary);
}

const on = <T>(event: string, handler: (payload: T) => void): Promise<UnlistenFn> =>
  useBridge ? listen<T>(event, ({ payload }) => handler(payload)) : Promise.resolve(() => {});

/** A native menu item was chosen; the payload is the item's id (see menu.rs). */
export const onMenuAction = (handler: (action: string) => void) => on<string>("menu", handler);
/** The device an opendesk:// invite link names, and the relay to reach it on. */
export interface DeepLink { id: string; relay: string | null }
/** An invite link opened while the app runs. */
export const onDeepLink = (handler: (link: DeepLink) => void) => on<DeepLink>("deep-link", handler);
/** Claim the invite link that opened the app (cold start). */
export const takeDeepLink = () => invoke<DeepLink | null>("take_deep_link");
/** The host's cursor image; `rgba` is base64 of straight-alpha RGBA pixels. */
export interface CursorShape { width: number; height: number; hot_x: number; hot_y: number; rgba: string }
export const onCursorShape = (handler: (payload: CursorShape) => void) => on<CursorShape>("cursor_shape", handler);
export const onCursorHidden = (handler: () => void) => on<void>("cursor_hidden", handler);
/** The host's cursor as a ready PNG `data:` URL (newer hosts, cached per session). */
export interface CursorUrl { url: string; hot_x: number; hot_y: number }
export const onCursorUrl = (handler: (payload: CursorUrl) => void) => on<CursorUrl>("cursor_url", handler);
/** Ask the host to send its cursor shape; it sends none otherwise. */
export const setCursorSupport = () => invoke<void>("set_cursor_support");
/** Enable/disable the macOS Session menu and reflect clipboard/recording state. */
export const setSessionMenu = (active: boolean, clipboardSync: boolean, recording: boolean) => invoke<void>("set_session_menu", { active, clipboardSync, recording });
/** Hosting presence only; an outgoing session reports through onViewerStatus. */
export const onStatusChanged = (handler: (payload: StatusChanged) => void) => on("status_changed", handler);
export const onViewerStatus = (handler: (payload: StatusChanged) => void) => on("viewer_status", handler);
export const onIncomingRequest = (handler: (payload: IncomingRequest) => void) => on("incoming_request", handler);
export const onSessionStarted = (handler: (payload: SessionStarted) => void) => on("session_started", handler);
export const onSessionEnded = (handler: (payload: SessionEnded) => void) => on("session_ended", handler);
export const onError = (handler: (payload: ErrorEvent) => void) => on("error", handler);
/** The host requires a 2FA code; the UI opens a popup to collect it. */
export const onTwofaPrompt = (handler: (payload: TwofaPrompt) => void) => on("twofa_prompt", handler);
export const onMonitorList = (handler: (payload: { monitors: MonitorInfo[] }) => void) => on("monitor_list", handler);
/** The host lets this viewer add up to `max` virtual displays; hosts that don't never send it. */
export const onVirtualDisplaySupport = (handler: (payload: { max: number }) => void) => on("virtual_display_support", handler);
export const onVirtualDisplayAdded = (handler: (payload: { id: number }) => void) => on("virtual_display_added", handler);
export const onVirtualDisplayRefused = (handler: (payload: { code: string }) => void) => on("virtual_display_refused", handler);
/** The host can deliver Ctrl+Alt+Del; hosts that can't never send it, so the control stays hidden. */
export const onSecureAttentionSupport = (handler: () => void) => on("secure_attention_support", handler);
export const onMultiMonitorSupport = (handler: (payload: { max: number }) => void) => on("multi_monitor_support", handler);
export const onMonitorStreamOpened = (handler: (payload: { id: number }) => void) => on("monitor_stream_opened", handler);
export const onMonitorStreamClosed = (handler: (payload: { id: number }) => void) => on("monitor_stream_closed", handler);
export const onMonitorStreamRefused = (handler: (payload: { id: number; code: string }) => void) => on("monitor_stream_refused", handler);
/** The host can restart its computer and come back hosting. */
export const onRestartSupport = (handler: () => void) => on("restart_support", handler);
/** The host understands the map and translate keyboard modes' key events. */
export const onKeyboardModeSupport = (handler: () => void) => on("keyboard_mode_support", handler);
/** The host is restarting; the viewer will auto-reconnect when it returns. */
export const onHostRestarting = (handler: () => void) => on("host_restarting", handler);
/** Which password the host took: its one-time session password does not survive a restart. */
export const onViewerAuth = (handler: (payload: { session_password: boolean }) => void) => on("viewer_auth", handler);
/** Ask the host to restart its computer. */
export const requestRemoteRestart = () => invoke<void>("request_remote_restart");
/** The host can blank its screen and ignore its local input (privacy mode). */
export const onPrivacyModeSupport = (handler: () => void) => on("privacy_mode_support", handler);
/** Privacy mode turned on or off on the host. */
export const onPrivacyModeChanged = (handler: (payload: { on: boolean }) => void) => on("privacy_mode_changed", handler);
/** The host will end this unused session in `seconds` unless someone acts. */
export const onIdleWarning = (handler: (payload: { seconds: number }) => void) => on("idle_warning", handler);
/** The host records this session on its own disk. */
export const onSessionRecording = (handler: (payload: { on: boolean }) => void) => on("session_recording", handler);
/** Turn the host's privacy mode on or off. */
export const setPrivacyMode = (on: boolean) => invoke<void>("set_privacy_mode", { on });
/** Extended input the host injects (protocol::control::Control::InputSupport); missing flags are off. */
export interface InputSupport { relative_mouse?: boolean; pen_touch?: boolean; native_pen?: boolean; native_touch?: boolean; gamepad?: boolean; gamepad_unavailable?: string }
/** The host's extended input support; older hosts never send it. */
export const onInputSupport = (handler: (payload: InputSupport) => void) => on<InputSupport>("input_support", handler);

/** One entry in a remote directory listing. */
export interface DirEntry { name: string; is_dir: boolean; size: number; modified: number }
/** List a directory on this computer (empty path = home folder). */
export const browseLocal = (path: string) => invoke<{ path: string; entries: DirEntry[] }>("browse_local", { path });
/** Ask the host to list a directory (empty path = its starting folder). The
 * answer arrives via {@link onRemoteListing}. */
export const browseRemote = (path: string) => invoke<void>("browse_remote", { path });
/** A remote directory listing, or an error, for the file manager. */
export const onRemoteListing = (handler: (payload: { path: string; entries: DirEntry[]; error: string | null }) => void) => on("remote_listing", handler);
/** Download a remote file or folder; it arrives as an incoming transfer (saved to Downloads). */
export const pullRemote = (path: string) => invoke<void>("pull_remote", { path });
/** Upload a local file or folder into the remote folder `dir`. Returns the transfer id. */

export const uploadToRemote = (dir: string, path: string) => invoke<number>("upload_to_remote", { dir, path });
/** A file or folder copied on the remote computer, announced by name only. */
export interface ClipboardFile { name: string; size: number; is_dir: boolean }
/** What the remote computer has on its clipboard right now (empty when no files). */
export const remoteClipboardFiles = () => invoke<{ files: ClipboardFile[] }>("remote_clipboard_files");
/** The remote computer copied files (or stopped having files on its clipboard). */
export const onRemoteClipboardFiles = (handler: (payload: { files: ClipboardFile[] }) => void) => on("remote_clipboard_files", handler);
/** Copy the remote clipboard's files into `dir` here (Downloads when empty)
 * and put them on this computer's clipboard. Resolves to the saved paths. */
export const pasteFromRemote = (dir: string) => invoke<string[]>("paste_from_remote", { dir });
/** Send the files on this computer's clipboard into the remote folder `dir`
 * (its Downloads when empty); the remote puts them on its clipboard. Resolves to the count. */
export const pasteToRemote = (dir: string) => invoke<number>("paste_to_remote", { dir });
export const makeRemoteDir =(path: string, name: string) => invoke<void>("make_remote_dir", { path, name });
export const deleteRemote = (path: string) => invoke<void>("delete_remote", { path });
export const renameRemote = (path: string, name: string) => invoke<void>("rename_remote", { path, name });
/** Something the host user should know, e.g. that the viewer added a display. */
export const onHostNotice = (handler: (payload: { message: string }) => void) => on("host_notice", handler);
export const onLinkStats = (handler: (payload: LinkStats) => void) => on("link_stats", handler);
/** An inbound chat message from the peer; your own sent messages are not echoed. */
export const onChatMessage = (handler: (payload: { text: string }) => void) => on("chat_message", handler);
export const onAudioFrame = (handler: (frame: AudioFrame) => void) => on("audio_frame", handler);
export const onFileOffer = (handler: (payload: FileOffer) => void) => on("file_offer", handler);
export const onFileProgress = (handler: (payload: FileProgress) => void) => on("file_progress", handler);
export const onFileDone = (handler: (payload: FileDone) => void) => on("file_done", handler);
export const onFileError = (handler: (payload: FileError) => void) => on("file_error", handler);
export const onPasswordRotated = (handler: (payload: { password: string }) => void) => on("password_rotated", handler);
export const onIdentityChanged = (handler: (payload: { id: string }) => void) => on("identity_changed", handler);
/** A connected host reported its MAC and it was saved to this contact (for Wake-on-LAN). */
export const onContactMac = (handler: (payload: { id: string; mac: string }) => void) => on("contact_mac", handler);
export const onIdentityConflicts = (handler: (payload: { conflicts: IdentityConflict[] }) => void) => on("identity_conflicts", handler);
/** Host-enforced viewer permissions changed; keeps the control panel in sync. */
export const onViewerPermissions = (handler: (payload: ViewerPermissions) => void) => on("viewer_permissions", handler);
/** The Windows sign-in service was started, stopped or changed, here or elsewhere. */
export const onWindowsServiceStatus = (handler: (payload: WindowsServiceStatus) => void) => on("windows_service_status", handler);
/** This device's company or its settings changed. */
export const onCompanyStatus = (handler: (payload: CompanyStatus) => void) => on("company_status", handler);
/** A new line for the host's session activity log. */
export const onActivity = (handler: (payload: Activity) => void) => on("activity", handler);

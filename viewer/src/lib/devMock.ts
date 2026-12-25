// Browser dev fallback. When the app runs in a plain browser (`npm run dev`)
// there is no Tauri bridge, so every invoke() would throw
// "window.__TAURI_INTERNALS__ is undefined". This module stands in for the
// backend with believable, interactive fake data so the UI can be worked on
// without launching the desktop app. It is never used inside the real Tauri
// window (see `isTauri` in api.ts).

import type { AccessRules, CompanyStatus, Contact, ContactEdit, WindowsServiceStatus } from "./api";

const randomDigits = (n: number) => Array.from({ length: n }, () => Math.floor(Math.random() * 10)).join("");
const randomPassword = () => Array.from({ length: 8 }, () => "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"[Math.floor(Math.random() * 32)]).join("");

const notInCompany = (): CompanyStatus => ({ joined: false, org_name: "", console_url: "", device_name: "", group: "", plan_active: true, last_sync_at: null, error: null, needs_rejoin: false, can_leave: false, unreachable: null, policy: null, relays: [], allowed_viewers: [], directory: [], unsent_events: 0, relays_online: [], saved_passwords: [] });
const inCompany = (console_url: string, device_name: string): CompanyStatus => ({
  ...notInCompany(), joined: true, org_name: "Acme", console_url, device_name, group: "Office", can_leave: true, last_sync_at: Math.floor(Date.now() / 1000),
  policy: { viewers: "company", skip_prompt: false, allow_control: null, allow_files: false, allow_clipboard: null, allow_audio: null, allow_forwarding: false, record_sessions: true, idle_timeout_minutes: 30, allowed_hours: null, prevent_leave: false },
  relays: [{ url: "wss://eu.example.com/ws", region: "Frankfurt" }],
  relays_online: ["wss://eu.example.com/ws"],
  allowed_viewers: [{ peer_id: "905218437", label: "Sam (Laptop)" }],
  directory: [
    { peer_id: "905218437", name: "Front desk", group: "Shops", os: "windows", online: true },
    { peer_id: "640118273", name: "Warehouse", group: "Shops", os: "linux", online: false },
    { peer_id: "377201984", name: "Design Mac", group: "Office", os: "macos", online: true },
  ],
});

// Mutable session state so interactions (rotate, add contact, toggle 2FA…) stick.
const state = {
  identity: { id: "481902375", password: "K7mP4xQ2" },
  config: {
    relay_url: "wss://relay.treeot.dev/ws",
    relay_urls: ["wss://relay.treeot.dev/ws"],
    recent_ids: ["730514826", "905218437"],
    clipboard_sync: true,
    allow_virtual_displays: true,
    recordings_max_bytes: 5 * 1024 * 1024 * 1024,
    record_incoming_sessions: false,
  },
  unattended: { enabled: true, has_password: true, twofa_enabled: false, ready: true, problem: null as string | null },
  contacts: [
    { id: "730514826", alias: "Home PC", last_connected: Math.floor(Date.now() / 1000) - 3600, mac: "A4:83:E7:2C:19:0F", tags: ["Home"], favorite: true },
    { id: "905218437", alias: "Office Workstation", last_connected: Math.floor(Date.now() / 1000) - 86400 * 2, tags: ["Clients/Acme"], notes: "Front desk, ask for Sam" },
    { id: "118273645", alias: "Mom's Laptop", last_connected: null, tags: ["Home"] },
  ] as Contact[],
  allowed: ["730514826", "905218437"],
  access: {
    mode: "mark_known",
    allowed: [{ id: "730514826", label: "Home PC" }, { id: "905218437", label: "" }],
    hours: { enabled: false, rules: [{ days: [0, 1, 2, 3, 4], start: 9 * 60, end: 17 * 60 }] },
  } as AccessRules,
  idleMinutes: 0,
  company: notInCompany(),
  // Set `supported` to work on the Windows sign-in service's settings.
  service: { supported: false, installed: false, running: false, needs_update: null } as WindowsServiceStatus,
  savedPasswords: new Set<string>(["730514826"]),
  recordings: [
    { name: "OpenDesk 2026-10-22 14-05.webm", path: "/Users/you/Movies/OpenDesk 2026-10-22 14-05.webm", size: 48_200_000, modified: Date.now() - 7200_000 },
    { name: "OpenDesk 2026-10-19 09-31.webm", path: "/Users/you/Movies/OpenDesk 2026-10-19 09-31.webm", size: 12_750_000, modified: Date.now() - 86400_000 * 5 },
  ],
};

// A small fake QR pattern so the 2FA enrollment view renders something.
const fakeQr = (width: number) => Array.from({ length: width * width }, (_, i) => (i * 7 + ((i / width) | 0)) % 3 === 0);

const companyNow = (): CompanyStatus => ({ ...state.company, saved_passwords: state.company.directory.map((device) => device.peer_id).filter((id) => state.savedPasswords.has(id)) });

const handlers: Record<string, (args: Record<string, unknown>) => unknown> = {
  get_identity: () => state.identity,
  rotate_password: () => { state.identity.password = randomPassword(); return { password: state.identity.password }; },
  reset_identity: () => { state.identity.id = randomDigits(9); return state.identity.id; },
  get_identity_conflicts: () => [],
  get_config: () => state.company.joined ? { ...state.config, relay_urls: state.company.relays.map((relay) => relay.url), record_incoming_sessions: true } : state.config,
  get_company_status: () => companyNow(),
  suggested_device_name: () => "Demo Mac",
  join_company: ({ consoleUrl, code, deviceName }) => {
    // Any code works but this one, to see the error.
    if (code === "BAD") throw "That enrollment code isn't valid. It may have expired or been used up. Ask your administrator for a new one.";
    state.company = inCompany(consoleUrl as string, deviceName as string);
    return state.company;
  },
  sync_company_now: () => { state.company = { ...state.company, last_sync_at: Math.floor(Date.now() / 1000) }; return companyNow(); },
  leave_company: () => { state.company = notInCompany(); return null; },
  list_contacts: () => state.contacts.map((c) => ({ ...c, has_saved_password: state.savedPasswords.has(c.id) })),
  set_contact_password: ({ peerId, password }) => { if (password) state.savedPasswords.add(peerId as string); else state.savedPasswords.delete(peerId as string); },
  set_contact_mac: ({ peerId, mac }) => {
    const value = (mac as string).trim();
    const contact = state.contacts.find((c) => c.id === peerId);
    if (contact) contact.mac = value === "" ? null : value;
    return contact;
  },
  wake_contact: () => undefined,
  take_deep_link: () => null,
  list_allowed: () => state.allowed,
  add_allowed: ({ peerId }) => { if (!state.allowed.includes(peerId as string)) state.allowed.push(peerId as string); },
  remove_allowed: ({ peerId }) => { state.allowed = state.allowed.filter((id) => id !== peerId); },
  get_access_rules: () => state.access,
  set_access_rules: ({ rules }) => { state.access = rules as AccessRules; state.allowed = state.access.allowed.map((entry) => entry.id); return state.access; },
  get_idle_timeout: () => state.company.policy?.idle_timeout_minutes ?? state.idleMinutes,
  set_idle_timeout: ({ minutes }) => { state.idleMinutes = minutes as number; },
  add_contact: ({ alias, peerId }) => {
    const contact = { id: peerId as string, alias: alias as string, last_connected: null as number | null };
    state.contacts = [...state.contacts.filter((c) => c.id !== contact.id), contact];
    return contact;
  },
  remove_contact: ({ peerId }) => { state.contacts = state.contacts.filter((c) => c.id !== peerId); state.savedPasswords.delete(peerId as string); },
  touch_contact: () => undefined,
  update_contact: ({ peerId, edit }) => {
    const contact = state.contacts.find((c) => c.id === peerId);
    if (contact) Object.assign(contact, edit as ContactEdit);
    return contact;
  },
  export_contacts: () => state.contacts.length,
  import_contacts: () => ({ added: 0, updated: 0, unchanged: state.contacts.length, passwords: { saved: 0, kept_existing: 0, failed: 0 } }),
  set_relay: () => undefined,
  set_relays: ({ urls }) => { state.config.relay_urls = urls as string[]; },
  list_relays: () => state.config.relay_urls,
  get_unattended_status: () => state.unattended,
  windows_service_status: () => state.service,
  install_windows_service: () => (state.service = { supported: true, installed: true, running: true, needs_update: null }),
  uninstall_windows_service: () => (state.service = { supported: true, installed: false, running: false, needs_update: null }),
  set_unattended_access: ({ enabled, password }) => {
    state.unattended.enabled = enabled as boolean;
    if (password) state.unattended.has_password = true;
    state.unattended.ready = state.unattended.enabled && state.unattended.has_password;
    state.unattended.problem = null;
    return state.unattended;
  },
  set_unattended_2fa: ({ enabled }) => {
    if (!enabled) { state.unattended.twofa_enabled = false; return null; }
    return { uri: "otpauth://totp/OpenDesk:demo?secret=JBSWY3DPEHPK3PXP&issuer=OpenDesk", secret: "JBSWY3DPEHPK3PXP", qr_width: 21, qr_modules: fakeQr(21) };
  },
  confirm_unattended_2fa: () => { state.unattended.twofa_enabled = true; return state.unattended; },
  permission_status: () => ({ screen_recording: true, accessibility: true }),
  app_version: () => "0.1.0-dev",
  close_keeps_running: () => false,
  get_presence: ({ ids }) => (ids as string[]).filter((_, i) => i % 2 === 0),
  virtual_display_driver_status: () => ({ applies: false, installed: false, license: "" }),
  set_allow_virtual_displays: ({ enabled }) => { state.config.allow_virtual_displays = enabled as boolean; },
  list_recordings: ({ source }) => (source === "host" ? [] : state.recordings),
  delete_recording: ({ path }) => { state.recordings = state.recordings.filter((r) => r.path !== path); },
  set_recordings_max_bytes: ({ bytes }) => { state.config.recordings_max_bytes = bytes as number; },
  remote_clipboard_files: () => ({ files: [] }),
  // The body is the raw encoded event, not an args object; nothing to fake.
  send_input: () => undefined,
  set_record_incoming_sessions: ({ enabled }) => { state.config.record_incoming_sessions = enabled as boolean; },
};

export const devInvoke = <T>(command: string, args?: Record<string, unknown>): Promise<T> => {
  const handler = handlers[command];
  // A handler may throw, like a command that fails.
  return new Promise((resolve) => resolve((handler ? handler(args ?? {}) : undefined) as T));
};

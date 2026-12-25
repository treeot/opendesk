import { type FormEvent, useEffect, useState } from "react";
import * as api from "../lib/api";
import { friendlyError, useNotify } from "../lib/notify";
import { describeRule } from "./AccessRules";

/** Shown next to a setting the company decides. */
export function ManagedNote({ org }: { org: string }) {
  return <p className="managed-note"><svg viewBox="0 0 24 24" width="13" height="13" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><rect x="4" y="11" width="16" height="10" rx="2" /><path d="M8 11V7a4 4 0 0 1 8 0v4" /></svg>Managed by {org}</p>;
}

const COMPANY_SEES = [
  "This device's name, ID, computer name, operating system and OpenDesk version",
  "When it is online",
  "Who connects to it, when and for how long, and failed password attempts",
  "Names and sizes of files sent, received, changed or recorded during sessions",
];
const COMPANY_SETS = [
  "Who may connect, at what hours, and whether you are asked first",
  "What viewers may do: control, files, clipboard, sound and port forwarding",
  "Whether sessions are recorded on this computer",
  "Which relays this device uses",
  "Whether OpenDesk offers a way to leave without an administrator",
];

const ago = (timestamp: number) => {
  const seconds = Math.max(0, Math.floor(Date.now() / 1000) - timestamp);
  if (seconds < 60) return "just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)} min ago`;
  if (seconds < 86400) return `${Math.floor(seconds / 3600)} h ago`;
  return `${Math.floor(seconds / 86400)} d ago`;
};

const PERMISSIONS: [keyof api.CompanyPolicy, string][] = [
  ["allow_control", "Keyboard & mouse"], ["allow_files", "File transfer"], ["allow_clipboard", "Clipboard"], ["allow_audio", "Audio"], ["allow_forwarding", "Port forwarding"],
];

/** The settings the company decides, one line each. */
export const describePolicy = ({ policy, relays }: api.CompanyStatus): string[] => {
  if (!policy) return [];
  const lines: string[] = [];
  if (policy.viewers === "company") lines.push("Only the company's own devices may connect.");
  if (policy.skip_prompt) lines.push("Its devices connect without asking you. They still need the password.");
  const off = PERMISSIONS.filter(([key]) => policy[key] === false).map(([, label]) => label);
  if (off.length > 0) lines.push(`Always off for viewers: ${off.join(", ")}.`);
  if (policy.record_sessions !== null) lines.push(policy.record_sessions ? "Incoming sessions are recorded on this computer." : "Incoming sessions are not recorded.");
  if (policy.idle_timeout_minutes !== null) lines.push(policy.idle_timeout_minutes === 0 ? "Unused sessions are never disconnected." : `Unused sessions end after ${policy.idle_timeout_minutes} minutes.`);
  if (policy.allowed_hours) lines.push(policy.allowed_hours.enabled ? `Connections only at set hours: ${policy.allowed_hours.rules.map(describeRule).join("; ")}.` : "Connections are accepted at any hour.");
  if (relays.length > 0) lines.push(`Relays: ${relays.map((relay) => relay.region || relay.url).join(", ")}.`);
  if (policy.prevent_leave) lines.push("Leaving from this app is turned off.");
  return lines;
};

const Bullets = ({ title, items }: { title: string; items: string[] }) => <div><h3 className="company-subhead">{title}</h3><ul className="company-list">{items.map((item) => <li key={item}>{item}</li>)}</ul></div>;

interface CompanyProps {
  status: api.CompanyStatus | null;
  onStatus: (status: api.CompanyStatus) => void;
}

/** The Company settings tab: join, or see what the company manages and leave. */
export default function Company({ status, onStatus }: CompanyProps) {
  const notify = useNotify();
  const [busy, setBusy] = useState<"sync" | "leave" | null>(null);
  const [confirmingLeave, setConfirmingLeave] = useState(false);

  if (!status) return <section className="card company-card"><span className="eyebrow">COMPANY</span><p className="caption">Loading...</p></section>;
  if (!status.joined) return <JoinForm status={status} onStatus={onStatus} />;

  const syncNow = async () => {
    setBusy("sync");
    try { onStatus(await api.syncCompanyNow()); } catch (error) { notify(friendlyError(error)); } finally { setBusy(null); }
  };
  const leave = async () => {
    setBusy("leave");
    try {
      const note = await api.leaveCompany();
      setConfirmingLeave(false);
      onStatus(await api.getCompanyStatus());
      notify(note ?? `This device left ${status.org_name}. Your own settings apply again.`, "info");
    } catch (error) { notify(friendlyError(error)); } finally { setBusy(null); }
  };
  const managed = describePolicy(status);
  const online = status.relays.filter((relay) => status.relays_online.includes(relay.url));

  return <>
    <section className="card company-card">
      <span className="eyebrow">COMPANY</span>
      <h2>{status.org_name}</h2>
      {status.unreachable && <p className="unattended-problem" role="alert">{status.unreachable}</p>}
      {status.error && <p className="unattended-problem" role="status">{status.error}{status.last_sync_at !== null && " The last settings stay in force."}</p>}
      {!status.plan_active && <p className="unattended-problem" role="status">The company's plan isn't active, so its relays aren't available. This device uses its own.</p>}
      <dl className="company-facts">
        {status.device_name && <><dt>This device</dt><dd>{status.device_name}</dd></>}
        {status.group && <><dt>Group</dt><dd>{status.group}</dd></>}
        <dt>Console</dt><dd className="mono">{status.console_url || "Unknown"}</dd>
        {online.length > 0 && <><dt>{online.length > 1 ? "Relays" : "Relay"}</dt><dd>{online.map((relay) => relay.region || relay.url).join(", ")}</dd></>}
        <dt>Last sync</dt><dd>{status.last_sync_at === null ? "Not yet" : ago(status.last_sync_at)}</dd>
        {status.unsent_events > 0 && <><dt>Waiting to send</dt><dd>{status.unsent_events} log {status.unsent_events === 1 ? "entry" : "entries"}</dd></>}
      </dl>
      <div className="company-actions">
        <button className="quiet-button" type="button" disabled={busy !== null} onClick={() => void syncNow()}>{busy === "sync" ? "Syncing..." : "Sync now"}</button>
        {status.can_leave && !confirmingLeave && <button className="quiet-button" type="button" disabled={busy !== null} onClick={() => setConfirmingLeave(true)}>Leave company</button>}
      </div>
      {!status.can_leave && <p className="caption">{status.org_name} has turned off leaving from this app. Ask your administrator to remove this device.</p>}
      {confirmingLeave && <div className="new-id-confirm company-confirm" role="group" aria-label="Leave company">
        <p>Leave {status.org_name}? Its settings, relays and device list go away and your own settings apply again. You need a new enrollment code to come back.</p>
        <div><button className="ghost-button" type="button" disabled={busy !== null} onClick={() => setConfirmingLeave(false)}>Cancel</button><button className="primary-button" type="button" disabled={busy !== null} onClick={() => void leave()}>{busy === "leave" ? "Leaving..." : "Leave"}</button></div>
      </div>}
    </section>
    {status.needs_rejoin && <JoinForm status={status} onStatus={onStatus} />}
    <section className="card company-card">
      <span className="eyebrow">WHAT {status.org_name.toUpperCase()} MANAGES</span>
      {managed.length > 0 ? <ul className="company-list">{managed.map((line) => <li key={line}>{line}</li>)}</ul> : <p className="caption">{status.policy ? "Nothing right now. You decide every setting." : "Not known until the first sync."}</p>}
      {status.policy && status.allowed_viewers.length > 0 && <details className="company-viewers"><summary>Company devices that may connect here ({status.allowed_viewers.length})</summary><ul className="company-list">{status.allowed_viewers.slice(0, MAX_ROWS).map((viewer) => <li key={viewer.peer_id}>{viewer.label || "Unnamed"} <span className="mono">{viewer.peer_id}</span></li>)}{status.allowed_viewers.length > MAX_ROWS && <li>and {status.allowed_viewers.length - MAX_ROWS} more</li>}</ul></details>}
      <Bullets title="What the company can see" items={COMPANY_SEES} />
    </section>
  </>;
}

function JoinForm({ status, onStatus }: { status: api.CompanyStatus; onStatus: (status: api.CompanyStatus) => void }) {
  const notify = useNotify();
  const [consoleUrl, setConsoleUrl] = useState(status.console_url);
  const [code, setCode] = useState("");
  const [name, setName] = useState("");
  const [busy, setBusy] = useState(false);
  const [problem, setProblem] = useState<string | null>(null);

  useEffect(() => {
    let mounted = true;
    void Promise.resolve().then(() => api.suggestedDeviceName()).then((suggested) => { if (mounted && suggested) setName((current) => current || suggested); }).catch(() => undefined);
    return () => { mounted = false; };
  }, []);

  const join = async (event: FormEvent) => {
    event.preventDefault();
    if (!consoleUrl.trim()) { setProblem("Enter the console address your administrator gave you."); return; }
    if (!code.trim()) { setProblem("Enter the enrollment code your administrator gave you."); return; }
    setBusy(true);
    setProblem(null);
    try {
      const joined = await api.joinCompany(consoleUrl.trim(), code.trim(), name.trim());
      onStatus(joined);
      notify(`This device joined ${joined.org_name}.`, "info");
    } catch (error) { setProblem(friendlyError(error)); } finally { setBusy(false); }
  };

  return <section className="card company-card">
    <span className="eyebrow">COMPANY</span>
    <h2>{status.needs_rejoin ? "Join again" : "Join a company"}</h2>
    <p className="caption">For computers a company looks after. Your administrator gives you a console address and an enrollment code. You don't need this for personal use.</p>
    <div className="company-disclosure">
      <Bullets title="What the company will see" items={COMPANY_SEES} />
      <Bullets title="What the company can set" items={COMPANY_SETS} />
      <p className="caption">It never gets your screen, passwords, file contents, folder locations, chat or clipboard. But anyone the company lets connect can use this computer during a session.</p>
    </div>
    <form className="company-form" onSubmit={(event) => void join(event)}>
      <label className="field-label">Console address<input value={consoleUrl} maxLength={300} autoComplete="off" spellCheck={false} placeholder="https://console.example.com" onChange={(event) => setConsoleUrl(event.target.value)} /></label>
      <label className="field-label">Enrollment code<input className="mono" value={code} maxLength={128} autoComplete="off" spellCheck={false} onChange={(event) => setCode(event.target.value)} /></label>
      <label className="field-label">Device name<input value={name} maxLength={100} placeholder="Front desk" onChange={(event) => setName(event.target.value)} /></label>
      {problem && <p className="message" role="alert">{problem}</p>}
      <button className="primary-button" type="submit" disabled={busy}>{busy ? "Joining..." : "Join company"}</button>
    </form>
  </section>;
}

const osLabel = (os: string) => ({ macos: "macOS", windows: "Windows", linux: "Linux" })[os] ?? "";

/** Rows drawn at once; search finds the rest. */
const MAX_ROWS = 100;

interface CompanyDevicesProps {
  org: string;
  devices: api.CompanyDevice[];
  busy: boolean;
  onConnect: (device: api.CompanyDevice) => void;
  /** IDs whose password is remembered on this computer. */
  savedPasswords?: string[];
  onForget?: (device: api.CompanyDevice) => void;
}

/** The company's devices this one may connect to, on the home screen. */
export function CompanyDevices({ org, devices, busy, onConnect, savedPasswords = [], onForget }: CompanyDevicesProps) {
  const [query, setQuery] = useState("");
  const wanted = query.trim().toLowerCase();
  const digits = wanted.replace(/\s/g, "");
  const found = devices
    .filter((device) => !wanted || device.name.toLowerCase().includes(wanted) || device.group.toLowerCase().includes(wanted) || device.peer_id.includes(digits))
    .sort((a, b) => Number(b.online) - Number(a.online) || a.name.localeCompare(b.name));
  return <section className="card address-book" aria-label="Company devices">
    <div className="address-book-heading"><span className="eyebrow">{org.toUpperCase()} DEVICES</span></div>
    {devices.length === 0
      ? <p className="caption">There are no company devices you may connect to.</p>
      : <>
        <div className="address-tools"><input className="address-search" type="search" value={query} onChange={(event) => setQuery(event.target.value)} placeholder="Search name, group or ID" aria-label="Search company devices" /></div>
        {found.length === 0
          ? <p className="caption" role="status">No devices match "{query.trim()}".</p>
          : <div className="contact-list">{found.slice(0, MAX_ROWS).map((device) => <div className="contact-row" key={device.peer_id}>
            <div><strong><span className={`presence-dot${device.online ? " presence-dot--online" : ""}`} aria-hidden="true" />{device.name || device.peer_id}</strong><span className="mono">{device.peer_id}</span><small>{[device.online ? "Online" : "Offline", device.group, osLabel(device.os)].filter(Boolean).join(" · ")}</small></div>
            <div className="contact-actions">{onForget && savedPasswords.includes(device.peer_id) && <button className="quiet-button" type="button" disabled={busy} onClick={() => onForget(device)} aria-label={`Forget the saved password for ${device.name || device.peer_id}`}>Forget password</button>}<button className="quiet-button" type="button" disabled={busy} onClick={() => onConnect(device)} aria-label={`Connect to ${device.name || device.peer_id}`}>Connect</button></div>
          </div>)}</div>}
        {found.length > MAX_ROWS && <p className="caption">Showing {MAX_ROWS} of {found.length}. Search to narrow the list.</p>}
      </>}
  </section>;
}

import { useEffect, useState, type ReactNode } from "react";
import type { LinkPath, LinkStats, MonitorInfo, Status } from "../lib/api";
import { SEND_KEYS, type SendKey } from "../lib/input";
import { pathLabel } from "../lib/stats";
import { SCALE_MODES, type ScaleMode } from "../lib/scale";
import { KEYBOARD_MODES, type KeyboardMode } from "../lib/keyboard";

interface ToolbarProps {
  remoteId: string;
  /** "host" shows only the timer, clipboard toggle and Disconnect. */
  role?: "host" | "viewer";
  status?: Status;
  /** Path and round trip of the media; no badge until the first report. */
  link?: LinkStats;
  clipboardSync?: boolean;
  onClipboardSyncChange?: (enabled: boolean) => void;
  onDisconnect: () => void;
  monitors?: MonitorInfo[];
  selectedMonitor?: number;
  onMonitorChange?: (id: number) => void;
  /** The host offers virtual displays and this session may add another. */
  canAddDisplay?: boolean;
  onAddDisplay?: () => void;
  onRemoveDisplay?: (id: number) => void;
  canOpenMonitorWindow?: boolean;
  onOpenMonitorWindow?: (id: number) => void;
  canRestart?: boolean;
  onRestart?: () => void;
  canPrivacy?: boolean;
  privacyOn?: boolean;
  onPrivacyChange?: (on: boolean) => void;
  audioMuted?: boolean;
  onAudioMutedChange?: (muted: boolean) => void;
  recordingActive?: boolean;
  recordingElapsed?: number;
  onRecordingToggle?: () => void;
  filesOpen?: boolean;
  onFilesToggle?: () => void;
  chatOpen?: boolean;
  onChatToggle?: () => void;
  chatUnread?: number;
  forwardOpen?: boolean;
  onForwardToggle?: () => void;
  viewOnly?: boolean;
  onViewOnlyChange?: (viewOnly: boolean) => void;
  canSecureAttention?: boolean;
  onSecureAttention?: () => void;
  /** Send a shortcut from the "Send keys" menu. */
  onSendKey?: (key: SendKey) => void;
  /** The webview can route system shortcuts to the session while fullscreen. */
  canCaptureShortcuts?: boolean;
  captureShortcuts?: boolean;
  onCaptureShortcutsChange?: (enabled: boolean) => void;
  /** Selected bitrate cap in bps; 0 is automatic. */
  quality?: number;
  onQualityChange?: (bps: number) => void;
  textReadability?: boolean;
  onTextReadabilityChange?: (enabled: boolean) => void;
  /** How the remote screen is drawn: fit, actual size, or stretched. */
  scaleMode?: ScaleMode;
  onScaleModeChange?: (mode: ScaleMode) => void;
  /** The host understands the keyboard modes, so the choice is offered. */
  canKeyboardModes?: boolean;
  /** Physical keys (map) or characters (translate). */
  keyboardMode?: KeyboardMode;
  onKeyboardModeChange?: (mode: KeyboardMode) => void;
  /** The session stats overlay is showing. */
  statsOpen?: boolean;
  onStatsToggle?: () => void;
  /** The host injects relative mouse motion (pointer lock for games). */
  canRelativeMouse?: boolean;
  relativeMouse?: boolean;
  onRelativeMouseChange?: (on: boolean) => void;
  /** The host reported gamepad support, or why it has none (`gamepadNote`). */
  gamepadOffered?: boolean;
  gamepadNote?: string;
  gamepadOn?: boolean;
  onGamepadChange?: (on: boolean) => void;
  /** Slide the bar out of view until the pointer reaches the top edge. */
  hidden?: boolean;
  onBarEnter?: () => void;
  onBarLeave?: () => void;
}

interface IconButtonProps { label: string; text: string; icon: ReactNode; onClick?: () => void; title?: string; pressed?: boolean; expanded?: boolean; tone?: "danger"; badge?: number }

function IconButton({ label, text, icon, onClick, title, pressed, expanded, tone, badge }: IconButtonProps) {
  return (
    <button className="session-toolbar__icon" type="button" aria-label={label} aria-pressed={pressed} aria-expanded={expanded} data-tone={tone} onClick={onClick} title={title ?? label}>
      {icon}
      {badge !== undefined && badge > 0 && <span className="session-toolbar__badge" aria-label={`${badge} unread`}>{badge > 99 ? "99+" : badge}</span>}
      <span className="session-toolbar__icon-text" aria-hidden="true">{text}</span>
    </button>
  );
}

// Icon paths from Lucide (https://lucide.dev, ISC License).
function Icon({ children }: { children: ReactNode }) {
  return <svg className="session-toolbar__svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">{children}</svg>;
}

const speaker = <path d="M11 4.702a.705.705 0 0 0-1.203-.498L6.413 7.587A1.4 1.4 0 0 1 5.416 8H3a1 1 0 0 0-1 1v6a1 1 0 0 0 1 1h2.416a1.4 1.4 0 0 1 .997.413l3.383 3.384A.705.705 0 0 0 11 19.298z" />;
const icons = {
  fullscreen: <Icon><path d="M8 3H5a2 2 0 0 0-2 2v3" /><path d="M21 8V5a2 2 0 0 0-2-2h-3" /><path d="M3 16v3a2 2 0 0 0 2 2h3" /><path d="M16 21h3a2 2 0 0 0 2-2v-3" /></Icon>,
  monitor: <Icon><rect width="20" height="14" x="2" y="3" rx="2" /><line x1="8" x2="16" y1="21" y2="21" /><line x1="12" x2="12" y1="17" y2="21" /></Icon>,
  gauge: <Icon><path d="m12 14 4-4" /><path d="M3.34 19a10 10 0 1 1 17.32 0" /></Icon>,
  newWindow: <Icon><rect width="18" height="14" x="3" y="5" rx="2" /><path d="M3 9h18" /><path d="M14 13h4v4" /><path d="M18 13l-5 5" /></Icon>,
  restart: <Icon><path d="M21 12a9 9 0 1 1-2.64-6.36" /><path d="M21 3v6h-6" /></Icon>,
  privacy: <Icon><path d="M2 12s3.5-7 10-7 10 7 10 7-3.5 7-10 7S2 12 2 12Z" /><circle cx="12" cy="12" r="3" /><path d="M3 3l18 18" /></Icon>,
  clipboard: <Icon><rect width="8" height="4" x="8" y="2" rx="1" /><path d="M16 4h2a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H6a2 2 0 0 1-2-2V6a2 2 0 0 1 2-2h2" /></Icon>,
  sound: <Icon>{speaker}<path d="M16 9a5 5 0 0 1 0 6" /><path d="M19.364 18.364a9 9 0 0 0 0-12.728" /></Icon>,
  muted: <Icon>{speaker}<line x1="22" x2="16" y1="9" y2="15" /><line x1="16" x2="22" y1="9" y2="15" /></Icon>,
  files: <Icon><path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z" /></Icon>,
  remove: <Icon><rect width="20" height="14" x="2" y="3" rx="2" /><line x1="9" x2="15" y1="10" y2="10" /><line x1="12" x2="12" y1="17" y2="21" /></Icon>,
  addMonitor: <Icon><rect width="20" height="14" x="2" y="3" rx="2" /><line x1="12" x2="12" y1="7" y2="13" /><line x1="9" x2="15" y1="10" y2="10" /><line x1="8" x2="16" y1="21" y2="21" /></Icon>,
  record: <Icon><circle cx="12" cy="12" r="7" fill="currentColor" stroke="none" /></Icon>,
  stop: <Icon><rect x="6" y="6" width="12" height="12" rx="2" fill="currentColor" stroke="none" /></Icon>,
  chat: <Icon><path d="M7.9 20A9 9 0 1 0 4 16.1L2 22Z" /></Icon>,
  eye: <Icon><path d="M2.062 12.348a1 1 0 0 1 0-.696 10.75 10.75 0 0 1 19.876 0 1 1 0 0 1 0 .696 10.75 10.75 0 0 1-19.876 0" /><circle cx="12" cy="12" r="3" /></Icon>,
  keyboard: <Icon><rect width="20" height="16" x="2" y="4" rx="2" /><path d="M6 8h.01M10 8h.01M14 8h.01M18 8h.01M6 12h.01M18 12h.01M8 16h8" /></Icon>,
  forward: <Icon><path d="M4 17V9a2 2 0 0 1 2-2h12" /><path d="m15 4 3 3-3 3" /><path d="M20 7v8a2 2 0 0 1-2 2H6" /><path d="m9 20-3-3 3-3" /></Icon>,
  gamepad: <Icon><line x1="6" x2="10" y1="11" y2="11" /><line x1="8" x2="8" y1="9" y2="13" /><line x1="15" x2="15.01" y1="12" y2="12" /><line x1="18" x2="18.01" y1="10" y2="10" /><path d="M17.32 5H6.68a4 4 0 0 0-3.978 3.59c-.006.052-.01.101-.017.152C2.604 9.416 2 14.456 2 16a3 3 0 0 0 3 3c1 0 1.5-.5 2-1l1.414-1.414A2 2 0 0 1 9.828 16h4.344a2 2 0 0 1 1.414.586L17 18c.5.5 1 1 2 1a3 3 0 0 0 3-3c0-1.545-.604-6.584-.685-7.258-.007-.05-.011-.1-.017-.151A4 4 0 0 0 17.32 5z" /></Icon>,
  pointer: <Icon><path d="M12.586 12.586 19 19" /><path d="M3.688 3.037a.497.497 0 0 0-.651.651l6.5 15.999a.501.501 0 0 0 .947-.062l1.569-6.083a2 2 0 0 1 1.448-1.479l6.124-1.579a.5.5 0 0 0 .063-.947z" /></Icon>,
  activity: <Icon><path d="M22 12h-4l-3 9L9 3l-3 9H2" /></Icon>,
  more: <Icon><circle cx="12" cy="12" r="1" /><circle cx="19" cy="12" r="1" /><circle cx="5" cy="12" r="1" /></Icon>,
};

/** One row inside the overflow menu: icon, label, optional on/off state. */
function MoreItem({ label, icon, onClick, on, danger, expanded, sub, title }: { label: string; icon?: ReactNode; onClick: () => void; on?: boolean; danger?: boolean; expanded?: boolean; sub?: boolean; title?: string }) {
  return (
    <button className={`session-toolbar__more-item${sub ? " session-toolbar__more-item--sub" : ""}`} type="button" role="menuitem" data-tone={danger ? "danger" : undefined} aria-pressed={on} aria-expanded={expanded} title={title} onClick={onClick}>
      {icon}
      <span className="session-toolbar__more-label">{label}</span>
      {on !== undefined && <span className="session-toolbar__more-state">{on ? "On" : "Off"}</span>}
    </button>
  );
}

/** Readable monitor name: Windows reports device paths like `\\.\DISPLAY2`. */
export function monitorName(name: string, index: number): string {
  const device = /^\\\\\.\\DISPLAY(\d+)$/i.exec(name.trim());
  if (device) return `Display ${device[1]}`;
  return name.trim() || `Display ${index + 1}`;
}

/** Largest virtual display a viewer asks for. */
export const MAX_DISPLAY = { width: 3840, height: 2160 } as const;

/**
 * Size of a virtual display that fills a `width` x `height` (CSS pixel)
 * window at `ratio` device pixels per CSS pixel: shrunk to fit 3840x2160
 * with its shape kept, and even on both sides. On a high-density screen
 * the host makes it HiDPI, so text keeps its usual size.
 */
export function virtualDisplaySize(width: number, height: number, ratio: number): { width: number; height: number; hidpi: boolean } {
  const scale = Number.isFinite(ratio) && ratio > 0 ? ratio : 1;
  let pixelsW = Math.max(1, Math.round(width * scale));
  let pixelsH = Math.max(1, Math.round(height * scale));
  const shrink = Math.min(1, MAX_DISPLAY.width / pixelsW, MAX_DISPLAY.height / pixelsH);
  pixelsW = Math.floor(pixelsW * shrink);
  pixelsH = Math.floor(pixelsH * shrink);
  return { width: pixelsW - (pixelsW % 2), height: pixelsH - (pixelsH % 2), hidpi: scale >= 1.5 };
}


const ADD_DISPLAY = "add-display";

/** Stream quality tiers: the bitrate cap in bps, 0 meaning automatic. */
export const QUALITY_TIERS: { label: string; bps: number }[] = [
  { label: "Auto", bps: 0 },
  { label: "High", bps: 20_000_000 },
  { label: "Balanced", bps: 8_000_000 },
  { label: "Data-saver", bps: 3_000_000 },
];

function formatDuration(seconds: number): string {
  const minutes = Math.floor(seconds / 60).toString().padStart(2, "0");
  return `${minutes}:${(seconds % 60).toString().padStart(2, "0")}`;
}

/** Round trips above this get the warning colour. */
export const SLOW_RTT_MS = 100;

function linkHelp(path: LinkPath): string {
  switch (path) {
    case "direct": return "Direct: video and input go straight between the two computers.";
    case "turn": return "Relayed (UDP): a direct connection couldn't be made, so video and input go over UDP through a TURN server. They are still end-to-end encrypted.";
    case "relay": return "Relayed (TCP): no UDP connection could be made, so traffic passes through the OpenDesk relay server over TCP. It is still end-to-end encrypted, but usually slower.";
    default: return "This version of OpenDesk doesn't recognize the connection path.";
  }
}

export function LinkBadge({ link }: { link: LinkStats }) {
  const rtt = link.rtt_ms === null ? "—" : `${link.rtt_ms} ms`;
  const measured = link.rtt_ms === null ? "Round trip not measured yet (older versions don't report it)." : `Round trip ${link.rtt_ms} ms.`;
  return (
    <span className="session-toolbar__link mono" data-path={link.path} data-slow={link.rtt_ms !== null && link.rtt_ms > SLOW_RTT_MS} title={`${linkHelp(link.path)} ${measured}`}>
      <span className="session-toolbar__link-dot" aria-hidden="true" />
      <span className="session-toolbar__link-label">{pathLabel(link.path)}</span>
      <span className="session-toolbar__link-sep" aria-hidden="true">·</span>
      <span className="session-toolbar__link-rtt">{rtt}</span>
    </span>
  );
}

const connectionLabels: Record<Status, string> = { in_session: "Connected", connecting: "Connecting", reconnecting: "Reconnecting", online: "Connected", offline: "Disconnected" };

export default function Toolbar({ remoteId, role = "viewer", status = "in_session", link, clipboardSync = true, onClipboardSyncChange = () => {}, onDisconnect, monitors = [], selectedMonitor, onMonitorChange = () => {}, canAddDisplay = false, onAddDisplay = () => {}, onRemoveDisplay = () => {}, canOpenMonitorWindow = false, onOpenMonitorWindow = () => {}, audioMuted = false, onAudioMutedChange = () => {}, recordingActive = false, recordingElapsed = 0, onRecordingToggle = () => {}, filesOpen = false, onFilesToggle = () => {}, chatOpen = false, onChatToggle = () => {}, chatUnread = 0, forwardOpen = false, onForwardToggle = () => {}, viewOnly = false, onViewOnlyChange = () => {}, canSecureAttention = false, onSecureAttention = () => {}, onSendKey = () => {}, canCaptureShortcuts = false, captureShortcuts = false, onCaptureShortcutsChange = () => {}, canRestart = false, onRestart = () => {}, canPrivacy = false, privacyOn = false, onPrivacyChange = () => {}, quality = 0, onQualityChange = () => {}, textReadability = false, onTextReadabilityChange = () => {}, scaleMode = "fit", onScaleModeChange = () => {}, statsOpen = false, onStatsToggle = () => {}, canRelativeMouse = false, relativeMouse = false, onRelativeMouseChange = () => {}, gamepadOffered = false, gamepadNote, gamepadOn = false, onGamepadChange = () => {}, canKeyboardModes = false, keyboardMode = "translate", onKeyboardModeChange = () => {}, hidden = false, onBarEnter = () => {}, onBarLeave = () => {} }: ToolbarProps) {
  const [elapsed, setElapsed] = useState(0);
  const [moreOpen, setMoreOpen] = useState(false);
  const [keysOpen, setKeysOpen] = useState(false);
  const [scaleOpen, setScaleOpen] = useState(false);
  const [keyboardOpen, setKeyboardOpen] = useState(false);

  useEffect(() => {
    const startedAt = Date.now();
    const timer = window.setInterval(() => setElapsed(Math.floor((Date.now() - startedAt) / 1000)), 1000);
    return () => window.clearInterval(timer);
  }, []);

  const toggleFullscreen = () => {
    if (document.fullscreenElement) void document.exitFullscreen();
    else void document.documentElement.requestFullscreen?.();
  };

  const viewer = role === "viewer";
  const selectedVirtual = monitors.find((monitor) => monitor.id === (selectedMonitor ?? monitors[0]?.id) && monitor.is_virtual);

  return (
    <>
      <div className={`session-toolbar${hidden ? " session-toolbar--hidden" : ""}`} role="toolbar" aria-label="Session controls" onMouseEnter={onBarEnter} onMouseLeave={onBarLeave}>
        {viewer && <div className="session-toolbar__connection">
          <span className="session-toolbar__connected-dot" data-status={status} title={connectionLabels[status]} aria-hidden="true" />
          <span className="sr-only">{connectionLabels[status]}</span>
          <span className="session-toolbar__remote mono">{remoteId}</span>
          {link && <LinkBadge link={link} />}
        </div>}
        <div className="session-toolbar__controls">
          {viewer && <IconButton label="Fullscreen" text="Fullscreen" icon={icons.fullscreen} onClick={toggleFullscreen} />}
          {viewer && monitors.length > 0 && <label className="session-toolbar__select-chip">
            <span className="sr-only">Monitor</span>
            {icons.monitor}
            <select aria-label="Monitor" value={selectedMonitor ?? monitors[0].id} onChange={(event) => { if (event.target.value === ADD_DISPLAY) onAddDisplay(); else onMonitorChange(Number(event.target.value)); }}>
              {monitors.map((monitor, index) => <option key={monitor.id} value={monitor.id}>{monitorName(monitor.name, index)}{monitor.width && monitor.height ? ` · ${monitor.width}×${monitor.height}` : ""}{monitor.is_primary ? " · Primary" : ""}{monitor.is_virtual ? " · Virtual" : ""}</option>)}
              {canAddDisplay && <option value={ADD_DISPLAY}>Add screen…</option>}
            </select>
          </label>}
          {viewer && <label className="session-toolbar__select-chip" title="Cap the stream quality. Auto follows your connection.">
            <span className="sr-only">Quality</span>
            {icons.gauge}
            <select aria-label="Quality" value={quality} onChange={(event) => onQualityChange(Number(event.target.value))}>
              {QUALITY_TIERS.map((tier) => <option key={tier.bps} value={tier.bps}>{tier.label}</option>)}
            </select>
          </label>}
          {viewer && <>
            <IconButton label="Mute audio" pressed={audioMuted} title={audioMuted ? "Audio is muted. Click to unmute." : "Audio is on. Click to mute."} onClick={() => onAudioMutedChange(!audioMuted)} text={audioMuted ? "Muted" : "Sound"} icon={audioMuted ? icons.muted : icons.sound} />
            <IconButton label="Files" pressed={filesOpen} expanded={filesOpen} title={filesOpen ? "Hide file transfer" : "Send or receive files"} onClick={onFilesToggle} text="Files" icon={icons.files} />
            <IconButton label="Chat" pressed={chatOpen} expanded={chatOpen} badge={chatUnread} title={chatOpen ? "Hide chat" : "Open chat"} onClick={onChatToggle} text="Chat" icon={icons.chat} />
            {recordingActive && <span className="session-toolbar__recording-status" aria-label="Recording elapsed"><span className="session-toolbar__recording-dot" aria-hidden="true" />{formatDuration(recordingElapsed)}</span>}
            <div className="session-toolbar__more-wrap">
              <IconButton label="More" text="More" icon={icons.more} pressed={moreOpen} expanded={moreOpen} title="More controls" onClick={() => setMoreOpen((open) => !open)} />
              {moreOpen && <div className="session-toolbar__more" role="menu">
                <MoreItem icon={icons.clipboard} label="Clipboard sync" on={clipboardSync} onClick={() => { onClipboardSyncChange(!clipboardSync); setMoreOpen(false); }} />
                <MoreItem icon={icons.eye} label="Text readability" on={textReadability} onClick={() => { onTextReadabilityChange(!textReadability); setMoreOpen(false); }} />
                <MoreItem icon={icons.fullscreen} label="Scaling" expanded={scaleOpen} onClick={() => setScaleOpen((open) => !open)} />
                {scaleOpen && SCALE_MODES.map(({ mode, label }) => <MoreItem key={mode} sub label={label} on={scaleMode === mode} onClick={() => { onScaleModeChange(mode); setMoreOpen(false); }} />)}
                {canKeyboardModes && <MoreItem icon={icons.keyboard} label="Keyboard" expanded={keyboardOpen} onClick={() => setKeyboardOpen((open) => !open)} />}
                {canKeyboardModes && keyboardOpen && KEYBOARD_MODES.map(({ mode, label, title }) => <MoreItem key={mode} sub label={label} title={title} on={keyboardMode === mode} onClick={() => { onKeyboardModeChange(mode); setMoreOpen(false); }} />)}
                <MoreItem icon={icons.activity} label="Session stats" on={statsOpen} onClick={() => { onStatsToggle(); setMoreOpen(false); }} />
                {canRelativeMouse && <MoreItem icon={icons.pointer} label="Relative mouse (games)" on={relativeMouse} title="Capture the mouse and send raw movement, for games and 3D apps. Ctrl+Alt+Shift or Esc releases it." onClick={() => { onRelativeMouseChange(!relativeMouse); setMoreOpen(false); }} />}
                {gamepadOffered && <MoreItem icon={icons.gamepad} label="Gamepad" on={gamepadOn} title={gamepadNote ?? "Send your game controller to the remote computer as an Xbox 360 controller."} onClick={() => { onGamepadChange(!gamepadOn); setMoreOpen(false); }} />}
                <MoreItem icon={icons.eye} label="View only" on={viewOnly} onClick={() => { onViewOnlyChange(!viewOnly); setMoreOpen(false); }} />
                <MoreItem icon={icons.forward} label="Port forwarding" on={forwardOpen} onClick={() => { onForwardToggle(); setMoreOpen(false); }} />
                {canOpenMonitorWindow && <MoreItem icon={icons.newWindow} label="Open monitor in a window" onClick={() => { onOpenMonitorWindow(selectedMonitor ?? monitors[0]?.id ?? 0); setMoreOpen(false); }} />}
                {selectedVirtual && <MoreItem icon={icons.remove} label="Remove this screen" onClick={() => { onRemoveDisplay(selectedVirtual.id); setMoreOpen(false); }} />}
                <MoreItem icon={icons.keyboard} label="Send keys" expanded={keysOpen} onClick={() => setKeysOpen((open) => !open)} />
                {keysOpen && <>
                  {canSecureAttention && <MoreItem sub label="Ctrl+Alt+Del" onClick={() => { onSecureAttention(); setMoreOpen(false); }} />}
                  {SEND_KEYS.map((key) => <MoreItem key={key.id} sub label={key.label} onClick={() => { onSendKey(key); setMoreOpen(false); }} />)}
                  {canCaptureShortcuts && <MoreItem sub label="Capture system shortcuts" on={captureShortcuts} title="In fullscreen, send shortcuts like Alt+Tab and the Windows key to the remote computer instead of this one." onClick={() => onCaptureShortcutsChange(!captureShortcuts)} />}
                </>}
                {canRestart && <MoreItem icon={icons.restart} label="Restart remote" onClick={() => { onRestart(); setMoreOpen(false); }} />}
                {canPrivacy && <MoreItem icon={icons.privacy} label="Privacy mode" on={privacyOn} onClick={() => { onPrivacyChange(!privacyOn); setMoreOpen(false); }} />}
                <MoreItem icon={recordingActive ? icons.stop : icons.record} danger label={recordingActive ? "Stop recording" : "Record"} onClick={() => { onRecordingToggle(); setMoreOpen(false); }} />
              </div>}
            </div>
          </>}
        </div>
        <div className="session-toolbar__actions">
          <span className="session-toolbar__timer mono" aria-label="Session timer">{formatDuration(elapsed)}</span>
          <button className="session-toolbar__disconnect" type="button" onClick={onDisconnect}>Disconnect</button>
        </div>
      </div>
      <div className="session-security-chip mono">Encrypted</div>
    </>
  );
}

export type { ToolbarProps };

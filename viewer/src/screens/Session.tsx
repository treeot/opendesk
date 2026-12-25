import { useEffect, useRef, useState } from "react";
import * as api from "../lib/api";
import { makeDecoder, supportsHevcDecode } from "../lib/decode";
import { attachInput, encodeInputEvent, keyboardLock, shortcutEvents, type SendKey } from "../lib/input";
import Toolbar, { monitorName, virtualDisplaySize } from "../components/Toolbar";
import { WebviewWindow } from "@tauri-apps/api/webviewWindow";
import { listen } from "@tauri-apps/api/event";
import PortForward from "../components/PortForward";
import ClipboardFiles from "../components/ClipboardFiles";
import ChatPanel, { type ChatEntry } from "../components/ChatPanel";
import HostControlPanel from "../components/HostControlPanel";
import { friendlyError, useNotify } from "../lib/notify";
import { formatWait, restartConfirmText, RESTART_NO_SHOW_MS } from "../lib/restart";
import { StreamMeter, type StreamStats } from "../lib/stats";
import { parseFrame } from "../lib/video";
import { actualSize, loadScaleMode, saveScaleMode, type ScaleMode } from "../lib/scale";
import { loadKeyboardMode, saveKeyboardMode, type KeyboardMode } from "../lib/keyboard";
import StatsPanel from "../components/StatsPanel";
import IdleWarning from "../components/IdleWarning";
import { createPointerLock, RELEASE_HINT, type PointerLockControl } from "../lib/pointerLock";
import { attachGamepads, gamepadUnavailableText } from "../lib/gamepad";
import { nextStart } from "../lib/audioSchedule";

/** Why the host didn't add or remove a virtual display. */
export function virtualDisplayRefusal(code: string): string {
  switch (code) {
    case "limit": return "This session already has as many virtual displays as it can add. Remove one first.";
    case "not_allowed": return "The other computer doesn't allow adding virtual displays.";
    case "failed": return "The other computer couldn't add a virtual display.";
    case "unknown_display": return "That virtual display is already gone.";
    case "not_newest": return "Remove the newest virtual display first: Windows takes them away in reverse order.";
    default: return `The other computer couldn't change its displays (${code}).`;
  }
}

const CAPTURE_SHORTCUTS_KEY = "opendesk.captureShortcuts";

/** A remembered on/off viewer preference; storage may be unavailable. */
function readFlag(key: string): boolean {
  try { return window.localStorage.getItem(key) === "1"; } catch { return false; }
}

function writeFlag(key: string, on: boolean) {
  try { window.localStorage.setItem(key, on ? "1" : "0"); } catch { /* not remembered */ }
}

/** Decode a base64 IPC payload into bytes (audio arrives as base64, not number[]). */
function b64ToBytes(b64: string): Uint8Array {
  const binary = atob(b64);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
  return bytes;
}

export interface SessionProps {
  remoteId: string;
  role: "host" | "viewer";
  status?: api.Status;
  onDisconnect: () => void;
}

/**
 * Open (or focus) a separate window showing the host's monitor `id`. The
 * window runs the viewer app in monitor mode (see main.tsx) and owns its own
 * aux stream.
 */
async function openInNewWindow(id: number, name: string): Promise<void> {
  const label = `monitor-${id}`;
  const existing = await WebviewWindow.getByLabel(label);
  if (existing) { await existing.setFocus(); return; }
  const url = `index.html?monitor=${id}&label=${encodeURIComponent(name)}`;
  const window = new WebviewWindow(label, { url, title: `${name} · OpenDesk`, width: 1280, height: 800 });
  await new Promise<void>((resolve, reject) => {
    void window.once("tauri://created", () => resolve());
    void window.once("tauri://error", (event) => reject(new Error(String(event.payload))));
  });
}

const FILES_LABEL = "file-transfer";

/** Create the file-transfer window hidden so it never misses an offer. */
async function ensureFilesWindow(): Promise<WebviewWindow> {
  const existing = await WebviewWindow.getByLabel(FILES_LABEL);
  if (existing) return existing;
  const window = new WebviewWindow(FILES_LABEL, {
    url: "index.html?files=1", title: "File transfer · OpenDesk", width: 960, height: 640, visible: false,
  });
  await new Promise<void>((resolve, reject) => {
    void window.once("tauri://created", () => resolve());
    void window.once("tauri://error", (event) => reject(new Error(String(event.payload))));
  });
  return window;
}

export default function Session({ remoteId, role, status = "in_session", onDisconnect }: SessionProps) {
  const canvasRef = useRef<HTMLCanvasElement>(null);
  const notify = useNotify();
  const [filesOpen, setFilesOpen] = useState(false);
  // The data channel opens before the host approves, so the viewer lands on a
  // blank canvas. Track the first real frame to show a waiting state until then.
  const [hasVideo, setHasVideo] = useState(false);
  const hasVideoRef = useRef(false);
  const [chatOpen, setChatOpen] = useState(false);
  const [forwardOpen, setForwardOpen] = useState(false);
  const [messages, setMessages] = useState<ChatEntry[]>([]);
  const [chatUnread, setChatUnread] = useState(0);
  const chatOpenRef = useRef(false);
  chatOpenRef.current = chatOpen;
  const [viewOnly, setViewOnly] = useState(false);
  const viewOnlyRef = useRef(false);
  useEffect(() => { viewOnlyRef.current = viewOnly; }, [viewOnly]);
  const [canSecureAttention, setCanSecureAttention] = useState(false);
  const [canRestart, setCanRestart] = useState(false);
  // When the remote restart began (asked for or announced by the host); the
  // wait lasts through the reconnect attempts until the session is live again.
  const [restartSince, setRestartSince] = useState<number>();
  const restarting = restartSince !== undefined;
  const restartDroppedRef = useRef(false);
  const [now, setNow] = useState(() => Date.now());
  // This session used the host's one-time password, which a restart replaces.
  const [sessionPassword, setSessionPassword] = useState(false);
  const [canPrivacy, setCanPrivacy] = useState(false);
  const [privacyOn, setPrivacyOn] = useState(false);
  // The host records this session on its own disk; the viewer must say so.
  const [recordedByHost, setRecordedByHost] = useState(false);
  // Off until the saved preference loads (clipboard sync defaults off).
  const [clipboardSync, setClipboardSync] = useState(false);
  const [audioMuted, setAudioMuted] = useState(false);
  // Bitrate cap in bps; 0 is automatic. Re-sent on each live session below.
  const [quality, setQuality] = useState(0);
  const [textReadability, setTextReadability] = useState(false);
  // Extended input the host injects; reset with each session.
  const [inputSupport, setInputSupport] = useState<api.InputSupport>({});
  const penTouchRef = useRef(false);
  penTouchRef.current = inputSupport.pen_touch === true;
  // Relative mouse mode: on while the canvas holds the pointer lock.
  const [relativeMouse, setRelativeMouse] = useState(false);
  const relativeMouseRef = useRef(false);
  const pointerLockRef = useRef<PointerLockControl | undefined>(undefined);
  // Gamepad forwarding, offered once the host says it can plug in a pad.
  const [gamepadOn, setGamepadOn] = useState(false);
  const audioRef = useRef<{ context: AudioContext; nextTime: number } | undefined>(undefined);
  const recorderRef = useRef<MediaRecorder | undefined>(undefined);
  const recordingStreamRef = useRef<MediaStream | undefined>(undefined);
  const [recordingActive, setRecordingActive] = useState(false);
  const recordingStartingRef = useRef(false);
  const [recordingElapsed, setRecordingElapsed] = useState(0);
  const recordingStartedAtRef = useRef<number | undefined>(undefined);
  const [monitors, setMonitors] = useState<api.MonitorInfo[]>([]);
  const [selectedMonitor, setSelectedMonitor] = useState<number>();
  const [multiMonitorMax, setMultiMonitorMax] = useState<number>();
  const [link, setLink] = useState<api.LinkStats>();
  // Fit, actual size (scrolls) or stretch; remembered per device.
  const [scaleMode, setScaleMode] = useState<ScaleMode>(() => loadScaleMode(remoteId));
  const scaleModeRef = useRef(scaleMode);
  scaleModeRef.current = scaleMode;
  useEffect(() => { setScaleMode(loadScaleMode(remoteId)); }, [remoteId]);
  const chooseScaleMode = (mode: ScaleMode) => { setScaleMode(mode); saveScaleMode(remoteId, mode); };
  // Map (physical keys) or translate (characters); remembered per device and
  // only used once the host says it understands those key events.
  const [keyboardMode, setKeyboardMode] = useState<KeyboardMode>(() => loadKeyboardMode(remoteId));
  const [canKeyboardModes, setCanKeyboardModes] = useState(false);
  const keyboardModeRef = useRef<KeyboardMode | null>(null);
  keyboardModeRef.current = canKeyboardModes ? keyboardMode : null;
  useEffect(() => { setKeyboardMode(loadKeyboardMode(remoteId)); }, [remoteId]);
  const chooseKeyboardMode = (mode: KeyboardMode) => { setKeyboardMode(mode); saveKeyboardMode(remoteId, mode); };
  // The stream's frame size, for actual-size mode.
  const [videoSize, setVideoSize] = useState<{ width: number; height: number }>();
  const videoSizeRef = useRef<{ width: number; height: number } | undefined>(undefined);
  // Session stats overlay: frames are only measured while it is open.
  const [statsOpen, setStatsOpen] = useState(false);
  const statsOpenRef = useRef(false);
  const streamMeterRef = useRef(new StreamMeter());
  const [streamStats, setStreamStats] = useState<StreamStats>({ fps: 0, bitrateBps: 0 });
  // Set once the host says it offers virtual displays (older hosts never do).
  const [virtualMax, setVirtualMax] = useState<number>();
  // Auto-hiding toolbar: shown until the pointer leaves the top edge.
  const [barVisible, setBarVisible] = useState(true);
  const hideTimerRef = useRef<number | undefined>(undefined);
  const barHoverRef = useRef(false);
  // Fullscreen "fit to my screen": the virtual display we add on entering
  // fullscreen and remove on leaving, plus the monitor to restore afterwards.
  const selectedMonitorRef = useRef<number | undefined>(undefined);
  useEffect(() => { selectedMonitorRef.current = selectedMonitor; }, [selectedMonitor]);
  const monitorsRef = useRef<api.MonitorInfo[]>([]);
  useEffect(() => { monitorsRef.current = monitors; }, [monitors]);
  const canAddDisplayRef = useRef(false);
  const fitDisplayIdRef = useRef<number | undefined>(undefined);
  const pendingFitRef = useRef(false);
  const preFitMonitorRef = useRef<number | undefined>(undefined);
  const toggleClipboardSync = (enabled: boolean) => {
    setClipboardSync(enabled);
    void api.setClipboardSync(enabled).catch((error: unknown) => { setClipboardSync(!enabled); notify(friendlyError(error)); });
  };

  useEffect(() => {
    let mounted = true;
    void api.getConfig().then((config) => { if (mounted) setClipboardSync(config.clipboard_sync); }).catch(() => {});
    return () => { mounted = false; };
  }, []);

  // Append inbound peer messages; count them as unread while the panel is closed.
  useEffect(() => {
    let stop: (() => void) | undefined;
    const listener = api.onChatMessage(({ text }) => {
      setMessages((current) => [...current, { from: "peer", text, at: Date.now() }]);
      if (!chatOpenRef.current) setChatUnread((count) => count + 1);
    });
    void listener.then((unlisten) => { stop = unlisten; });
    return () => { if (stop) stop(); else void listener.then((unlisten) => unlisten()); };
  }, []);

  const sendChat = (text: string) => {
    setMessages((current) => [...current, { from: "me", text, at: Date.now() }]);
    void api.sendChat(text).catch((error: unknown) => notify(friendlyError(error)));
  };

  const toggleChat = () => setChatOpen((open) => { if (!open) setChatUnread(0); return !open; });

  // The host signals it can deliver Ctrl+Alt+Del; hosts that can't never do.
  useEffect(() => {
    let stop: (() => void) | undefined;
    const listener = api.onSecureAttentionSupport(() => setCanSecureAttention(true));
    void listener.then((unlisten) => { stop = unlisten; });
    return () => { if (stop) stop(); else void listener.then((unlisten) => unlisten()); };
  }, []);

  const sendSecureAttention = () => void api.sendSecureAttention().catch((error: unknown) => notify(friendlyError(error)));

  // Shortcuts from the "Send keys" menu: press, then release once the press is queued.
  const sendShortcut = (key: SendKey) => {
    if (viewOnlyRef.current) { notify("View only is on. Turn it off to send keys."); return; }
    const [down, up] = shortcutEvents(key).map((event) => encodeInputEvent(event, Date.now() * 1000));
    void api.sendInput(down).then(() => api.sendInput(up)).catch((error: unknown) => notify(friendlyError(error)));
  };

  // Route system shortcuts (Alt+Tab, the Windows key) to the session while
  // fullscreen, where the webview supports it. Remembered across sessions.
  const [canCaptureShortcuts] = useState(() => keyboardLock() !== undefined);
  const [captureShortcuts, setCaptureShortcuts] = useState(() => readFlag(CAPTURE_SHORTCUTS_KEY));
  const toggleCaptureShortcuts = (enabled: boolean) => { setCaptureShortcuts(enabled); writeFlag(CAPTURE_SHORTCUTS_KEY, enabled); };
  useEffect(() => {
    if (role !== "viewer" || !captureShortcuts) return;
    const lock = keyboardLock();
    if (!lock) return;
    void lock.lock().catch(() => {});
    return () => lock.unlock();
  }, [role, captureShortcuts]);

  const beginRestartWait = () => {
    restartDroppedRef.current = false;
    setNow(Date.now());
    setRestartSince((since) => since ?? Date.now());
  };

  // The host advertises it can restart; it signals when a restart begins.
  useEffect(() => {
    if (role !== "viewer") return;
    const listeners = Promise.all([
      api.onRestartSupport(() => setCanRestart(true)),
      api.onHostRestarting(beginRestartWait),
      api.onViewerAuth(({ session_password }) => setSessionPassword(session_password)),
      api.onKeyboardModeSupport(() => setCanKeyboardModes(true)),
    ]);
    return () => { void listeners.then((stops) => stops.forEach((stop) => stop())); };
  }, [role]);

  // Keep waiting through the reconnect attempts, and stop once the session
  // is live again. The capability comes back with the next session.
  useEffect(() => {
    if (status === "in_session") { setRestartSince(undefined); return; }
    setCanRestart(false);
    setCanKeyboardModes(false);
    if (status === "reconnecting") restartDroppedRef.current = true;
    else if (status !== "connecting") setRestartSince(undefined);
  }, [status]);

  // Tick the elapsed time while waiting. A host that never drops the session
  // did not restart: stop waiting and say so.
  useEffect(() => {
    if (restartSince === undefined) return;
    const tick = window.setInterval(() => setNow(Date.now()), 1000);
    const noShow = window.setTimeout(() => {
      if (restartDroppedRef.current) return;
      setRestartSince(undefined);
      notify("The remote computer didn't restart. It may have refused, or a program there blocked it.");
    }, Math.max(0, restartSince + RESTART_NO_SHOW_MS - Date.now()));
    return () => { window.clearInterval(tick); window.clearTimeout(noShow); };
  }, [restartSince, notify]);

  // The host advertises privacy mode and reports its real state (the host
  // always restores it when the session ends).
  useEffect(() => {
    if (role !== "viewer") return;
    const listeners = Promise.all([
      api.onPrivacyModeSupport(() => setCanPrivacy(true)),
      api.onPrivacyModeChanged(({ on }) => setPrivacyOn(on)),
      api.onSessionRecording(({ on }) => setRecordedByHost(on)),
    ]);
    return () => { void listeners.then((stops) => stops.forEach((stop) => stop())); };
  }, [role]);

  useEffect(() => { if (status !== "in_session" && status !== "connecting") { setCanPrivacy(false); setPrivacyOn(false); setRecordedByHost(false); } }, [status]);

  const togglePrivacy = (on: boolean) => {
    setPrivacyOn(on); // optimistic; the host's privacy_mode_changed confirms
    void api.setPrivacyMode(on).catch((error: unknown) => { setPrivacyOn(!on); notify(friendlyError(error)); });
  };

  useEffect(() => {
    if (role !== "viewer") return;
    const listener = api.onInputSupport(setInputSupport);
    return () => { void listener.then((stop) => stop()); };
  }, [role]);

  // A dropped session or view only gives the pointer back.
  useEffect(() => { if (status !== "in_session" && status !== "connecting") { setInputSupport({}); setGamepadOn(false); pointerLockRef.current?.release(); } }, [status]);
  useEffect(() => { if (viewOnly) pointerLockRef.current?.release(); }, [viewOnly]);

  useEffect(() => {
    if (role !== "viewer" || !canvasRef.current) return;
    const lock = createPointerLock(canvasRef.current, (locked) => { relativeMouseRef.current = locked; setRelativeMouse(locked); });
    pointerLockRef.current = lock;
    return () => { lock.dispose(); pointerLockRef.current = undefined; relativeMouseRef.current = false; };
  }, [role]);

  // Pen and touch go to the host, so the webview must not pan or zoom on them.
  useEffect(() => {
    const canvas = canvasRef.current;
    if (canvas) canvas.style.touchAction = inputSupport.pen_touch ? "none" : "";
  }, [inputSupport.pen_touch]);

  // Forward gamepads while the window has focus. Stopping (toggled off, view
  // only, session over) unplugs the host's virtual pads.
  const forwardGamepads = gamepadOn && inputSupport.gamepad === true && !viewOnly;
  useEffect(() => {
    if (role !== "viewer" || !forwardGamepads) return;
    const send = (state: Parameters<typeof encodeInputEvent>[0]) => void api.sendInput(encodeInputEvent(state, Date.now() * 1000)).catch(() => {});
    return attachGamepads(send, { active: () => document.hasFocus() && !viewOnlyRef.current });
  }, [role, forwardGamepads]);

  const toggleGamepad = (on: boolean) => {
    if (on && !inputSupport.gamepad) { notify(gamepadUnavailableText(inputSupport.gamepad_unavailable)); return; }
    if (on && viewOnlyRef.current) { notify("View only is on. Turn it off to use a gamepad."); return; }
    setGamepadOn(on);
    if (on) notify("Gamepad on. Press a button on your controller so this computer can see it.");
  };

  // Runs inside the menu click, which pointer lock needs as its user gesture.
  const toggleRelativeMouse = (on: boolean) => {
    const lock = pointerLockRef.current;
    if (!lock) return;
    if (!on) { lock.release(); return; }
    if (viewOnlyRef.current) { notify("View only is on. Turn it off to capture the mouse."); return; }
    void lock.request().catch(() => notify("This viewer couldn't capture the mouse."));
  };

  const restartRemote = () => {
    if (!window.confirm(restartConfirmText(sessionPassword))) return;
    beginRestartWait();
    void api.requestRemoteRestart().catch((error: unknown) => { setRestartSince(undefined); notify(friendlyError(error)); });
  };

  useEffect(() => {
    if (role !== "viewer") return;
    let stop: (() => void) | undefined;
    // The host resends the list when its displays change and keeps
    // capturing the chosen one while it is still there.
    const listener = api.onMonitorList(({ monitors: next }) => {
      setMonitors(next);
      setSelectedMonitor((current) => next.some((monitor) => monitor.id === current) ? current : next.find((monitor) => monitor.is_primary)?.id ?? next[0]?.id);
    });
    void listener.then((unlisten) => { stop = unlisten; });
    return () => { if (stop) stop(); else void listener.then((unlisten) => unlisten()); };
  }, [role]);

  useEffect(() => {
    if (role !== "viewer") return;
    const listeners = Promise.all([
      api.onVirtualDisplaySupport(({ max }) => setVirtualMax(max)),
      // The host already switched to it; the list naming it came first.
      api.onVirtualDisplayAdded(({ id }) => {
        setSelectedMonitor(id);
        if (pendingFitRef.current) { pendingFitRef.current = false; fitDisplayIdRef.current = id; }
      }),
      api.onVirtualDisplayRefused(({ code }) => notify(virtualDisplayRefusal(code))),
      api.onMultiMonitorSupport(({ max }) => setMultiMonitorMax(max)),
    ]);
    return () => { void listeners.then((stops) => stops.forEach((stop) => stop())); };
  }, [role, notify]);

  useEffect(() => {
    if (role !== "viewer") return;
    let stop: (() => void) | undefined;
    // Sent every second; only a change should re-render the session.
    const listener = api.onLinkStats((next) => setLink((current) => current && current.path === next.path && current.rtt_ms === next.rtt_ms && current.loss_pct === next.loss_pct ? current : next));
    void listener.then((unlisten) => { stop = unlisten; });
    return () => { if (stop) stop(); else void listener.then((unlisten) => unlisten()); };
  }, [role]);

  useEffect(() => {
    statsOpenRef.current = statsOpen;
    if (!statsOpen) return;
    const meter = new StreamMeter();
    streamMeterRef.current = meter;
    setStreamStats(meter.snapshot(performance.now()));
    const timer = window.setInterval(() => setStreamStats(meter.snapshot(performance.now())), 1000);
    return () => window.clearInterval(timer);
  }, [statsOpen]);

  // A reconnect may land on the other path; show nothing until it reports.
  useEffect(() => { if (status !== "in_session") { setLink(undefined); setVirtualMax(undefined); setMultiMonitorMax(undefined); } }, [status]);

  // Send the chosen cap on change and whenever a session goes live (each new
  // session, including a reconnect, starts automatic until we tell it again).
  useEffect(() => {
    if (role !== "viewer" || status !== "in_session") return;
    void api.setMaxBitrate(quality).catch((error: unknown) => notify(friendlyError(error)));
  }, [role, status, quality, notify]);

  useEffect(() => {
    if (role !== "viewer" || status !== "in_session") return;
    void api.setTextReadability(textReadability).catch((error: unknown) => notify(friendlyError(error)));
  }, [role, status, textReadability, notify]);

  // A muted viewer tells the host to stop sending audio. The host starts
  // sending again on each new session (reconnects too), so repeat the mute.
  const audioMutedRef = useRef(audioMuted);
  audioMutedRef.current = audioMuted;
  useEffect(() => {
    if (role !== "viewer" || status !== "in_session" || !audioMutedRef.current) return;
    void api.setAudioMuted(true).catch(() => {});
  }, [role, status]);

  // Tell the host whether we can decode HEVC so it may offer the sharper codec;
  // it stays on H.264 otherwise. Re-sent on each live session (reconnects too).
  useEffect(() => {
    if (role !== "viewer" || status !== "in_session") return;
    let active = true;
    void supportsHevcDecode().then((hevc) => {
      if (active) void api.setDecoderCodecs(hevc).catch(() => {});
    });
    return () => { active = false; };
  }, [role, status]);

  const chooseMonitor = (id: number) => {
    setSelectedMonitor(id);
    void api.selectMonitor(id).catch((error: unknown) => notify(friendlyError(error)));
  };

  const addDisplay = () => {
    const { width, height, hidpi } = virtualDisplaySize(window.innerWidth, window.innerHeight, window.devicePixelRatio);
    void api.addVirtualDisplay(width, height, hidpi).catch((error: unknown) => notify(friendlyError(error)));
  };

  const removeDisplay = (id: number) => {
    void api.removeVirtualDisplay(id).catch((error: unknown) => notify(friendlyError(error)));
  };

  const canAddDisplay = virtualMax !== undefined && monitors.filter((monitor) => monitor.is_virtual).length < virtualMax;
  useEffect(() => { canAddDisplayRef.current = canAddDisplay; }, [canAddDisplay]);

  // On entering fullscreen, add a virtual display shaped to this screen so the
  // remote fills it with no letterbox bars; on leaving, remove it and restore
  // the monitor that was selected before. Only when the host allows it.
  useEffect(() => {
    if (role !== "viewer") return;
    const onChange = () => {
      if (document.fullscreenElement !== null) {
        // Don't add a fit-to-screen display when the current monitor is already
        // a virtual one: it was shaped on purpose, and adding another just
        // spawns a redundant screen. Fullscreen stays on the existing display.
        const current = monitorsRef.current.find((monitor) => monitor.id === selectedMonitorRef.current);
        const alreadyVirtual = current?.is_virtual ?? false;
        if (canAddDisplayRef.current && !alreadyVirtual && fitDisplayIdRef.current === undefined && !pendingFitRef.current) {
          preFitMonitorRef.current = selectedMonitorRef.current;
          pendingFitRef.current = true;
          const { width, height, hidpi } = virtualDisplaySize(window.innerWidth, window.innerHeight, window.devicePixelRatio);
          void api.addVirtualDisplay(width, height, hidpi).catch((error: unknown) => { pendingFitRef.current = false; notify(friendlyError(error)); });
        }
      } else {
        const id = fitDisplayIdRef.current;
        fitDisplayIdRef.current = undefined;
        pendingFitRef.current = false;
        if (id !== undefined) {
          void api.removeVirtualDisplay(id).catch((error: unknown) => notify(friendlyError(error)));
          const back = preFitMonitorRef.current;
          if (back !== undefined) { setSelectedMonitor(back); void api.selectMonitor(back).catch(() => {}); }
        }
      }
    };
    document.addEventListener("fullscreenchange", onChange);
    return () => document.removeEventListener("fullscreenchange", onChange);
  }, [role, notify]);

  // Auto-hide the toolbar: reveal while the pointer is near the top edge, then
  // slide it away a few seconds after the pointer leaves (unless hovered).
  useEffect(() => {
    if (role !== "viewer") return;
    const REVEAL_PX = 90;
    const IDLE_MS = 2500;
    const scheduleHide = () => {
      window.clearTimeout(hideTimerRef.current);
      hideTimerRef.current = window.setTimeout(() => { if (!barHoverRef.current) setBarVisible(false); }, IDLE_MS);
    };
    const onMove = (event: MouseEvent) => {
      if (event.clientY <= REVEAL_PX) { setBarVisible(true); window.clearTimeout(hideTimerRef.current); }
      else if (!barHoverRef.current) scheduleHide();
    };
    window.addEventListener("mousemove", onMove);
    scheduleHide();
    return () => { window.removeEventListener("mousemove", onMove); window.clearTimeout(hideTimerRef.current); };
  }, [role]);

  const onBarEnter = () => { barHoverRef.current = true; setBarVisible(true); window.clearTimeout(hideTimerRef.current); };
  const onBarLeave = () => { barHoverRef.current = false; window.clearTimeout(hideTimerRef.current); hideTimerRef.current = window.setTimeout(() => setBarVisible(false), 2500); };
  // The peek tab: reveal the bar, then let the normal pointer logic re-hide it.
  const revealBar = () => { setBarVisible(true); window.clearTimeout(hideTimerRef.current); };

  const toggleFullscreen = () => {
    if (document.fullscreenElement) void document.exitFullscreen();
    else void document.documentElement.requestFullscreen?.();
  };

  // Native macOS menu actions (see src-tauri/src/menu.rs). Kept on a ref so the
  // handler always sees current state without re-subscribing.
  const menuActionRef = useRef<(action: string) => void>(() => {});
  menuActionRef.current = (action: string) => {
    switch (action) {
      case "fullscreen": toggleFullscreen(); break;
      case "disconnect": onDisconnect(); break;
      case "add_screen": if (canAddDisplay) addDisplay(); break;
      case "clipboard_sync": toggleClipboardSync(!clipboardSync); break;
      case "record": void toggleRecording(); break;
    }
  };
  useEffect(() => {
    if (role !== "viewer") return;
    const listener = api.onMenuAction((action) => menuActionRef.current(action));
    return () => { void listener.then((unlisten) => unlisten()); };
  }, [role]);

  // Enable the Session menu while a session is live; disable it on the way out.
  useEffect(() => {
    if (role !== "viewer") return;
    return () => { void api.setSessionMenu(false, false, false).catch(() => {}); };
  }, [role]);
  useEffect(() => {
    if (role !== "viewer") return;
    void api.setSessionMenu(true, clipboardSync, recordingActive).catch(() => {});
  }, [role, clipboardSync, recordingActive]);
  // The host can stream extra monitors in their own windows, and there is more
  // than one to spread out.
  const canOpenMonitorWindow = multiMonitorMax !== undefined && multiMonitorMax > 0 && monitors.length > 1;

  // A monitor window may have pointed input at its own monitor; take it back
  // for the main view when the pointer returns here.
  const reclaimInput = () => { if (selectedMonitor !== undefined) void api.setInputMonitor(selectedMonitor).catch(() => {}); };

  const openMonitorWindow = (id: number) => {
    const index = monitors.findIndex((monitor) => monitor.id === id);
    const name = monitorName(monitors[index]?.name ?? "", index < 0 ? 0 : index);
    void openInNewWindow(id, name).catch((error: unknown) => notify(friendlyError(error)));
  };

  // The file-transfer pop-out lives for the whole viewer session: created
  // hidden so incoming offers reveal it, shown on demand, closed on teardown.
  useEffect(() => {
    if (role !== "viewer") return;
    let alive = true;
    void ensureFilesWindow().catch((error: unknown) => notify(friendlyError(error)));
    const visibility = listen<boolean>("file-window-visibility", (event) => { if (alive) setFilesOpen(event.payload); });
    // A file dropped on the session view still sends, and reveals the window.
    const drop = api.onFileDrop(({ type, paths }) => {
      if (type !== "drop" || paths.length === 0) return;
      void ensureFilesWindow().then((window) => { void window.show(); void window.setFocus(); }).catch(() => {});
      for (const path of paths) void api.sendFile(path).catch((error: unknown) => notify(friendlyError(error)));
    });
    return () => {
      alive = false;
      void visibility.then((off) => off());
      void drop.then((off) => off());
      void WebviewWindow.getByLabel(FILES_LABEL).then((window) => window?.close());
    };
  }, [role, notify]);

  const toggleFilesWindow = () => {
    void ensureFilesWindow().then(async (window) => {
      if (await window.isVisible()) { await window.hide(); setFilesOpen(false); }
      else { await window.show(); await window.setFocus(); setFilesOpen(true); }
    }).catch((error: unknown) => notify(friendlyError(error)));
  };

  const toggleAudioMuted = (muted: boolean) => {
    setAudioMuted(muted);
    void api.setAudioMuted(muted).catch((error: unknown) => { setAudioMuted(!muted); notify(friendlyError(error)); });
  };

  const stopRecording = () => {
    const recorder = recorderRef.current;
    if (!recorder || recorder.state === "inactive") return;
    recorder.stop();
    setRecordingActive(false);
    recordingStartedAtRef.current = undefined;
    recordingStreamRef.current?.getTracks().forEach((track) => track.stop());
    recordingStreamRef.current = undefined;
  };

  const toggleRecording = async () => {
    if (role !== "viewer") return;
    if (recordingActive) {
      stopRecording();
      return;
    }

    const canvas = canvasRef.current;
    if (!canvas?.captureStream || typeof MediaRecorder === "undefined") { notify("Recording isn't supported on this system."); return; }
    if (recordingStartingRef.current) return;
    recordingStartingRef.current = true;
    let id: number;
    try { id = await api.startRecording(`opendesk-session-${new Date().toISOString()}.webm`); }
    catch (error) { notify(`Could not start recording: ${friendlyError(error)}`); return; }
    finally { recordingStartingRef.current = false; }
    try {
      const stream = canvas.captureStream(60);
      // Prefer VP9 (30-50% smaller than VP8 for the same quality) and cap the
      // bitrate to the frame size; desktop content is mostly static so VBR
      // lands well below this ceiling. Fall back to the browser default if the
      // chosen options are refused, so recording never fails to start.
      const codec = ["video/webm;codecs=vp9", "video/webm;codecs=vp8", "video/webm"]
        .find((type) => MediaRecorder.isTypeSupported?.(type)) ?? "video/webm";
      const bitrate = Math.round(Math.min(Math.max((canvas.width || 1920) * (canvas.height || 1080) * 1.2, 1_000_000), 6_000_000));
      let recorder: MediaRecorder;
      try { recorder = new MediaRecorder(stream, { mimeType: codec, videoBitsPerSecond: bitrate }); }
      catch { recorder = new MediaRecorder(stream, { mimeType: "video/webm" }); }
      recordingStreamRef.current = stream;
      recorderRef.current = recorder;
      // Chain writes so chunks land on disk in order; each is dropped from
      // memory once written.
      let writes = Promise.resolve();
      recorder.ondataavailable = (event) => {
        if (event.data.size === 0) return;
        writes = writes.then(() => event.data.arrayBuffer()).then((chunk) => api.appendRecording(id, chunk));
      };
      recorder.onstop = () => {
        recorderRef.current = undefined;
        void writes
          .then(
            () => api.finishRecording(id).then((path) => notify(`Recording saved to ${path}`, "info")),
            (error: unknown) => api.finishRecording(id).finally(() => notify(`Recording may be incomplete: ${friendlyError(error)}`)),
          )
          .catch((error: unknown) => notify(`Could not save recording: ${friendlyError(error)}`));
      };
      recordingStartedAtRef.current = Date.now();
      setRecordingElapsed(0);
      setRecordingActive(true);
      recorder.start(1000);
    } catch (error) {
      recordingStreamRef.current?.getTracks().forEach((track) => track.stop());
      recordingStreamRef.current = undefined;
      recorderRef.current = undefined;
      notify(`Could not start recording: ${friendlyError(error)}`);
      void api.finishRecording(id).catch(() => {});
    }
  };

  useEffect(() => {
    if (!recordingActive) return;
    const timer = window.setInterval(() => {
      if (recordingStartedAtRef.current) setRecordingElapsed(Math.floor((Date.now() - recordingStartedAtRef.current) / 1000));
    }, 1000);
    return () => window.clearInterval(timer);
  }, [recordingActive]);

  useEffect(() => () => stopRecording(), []);

  useEffect(() => {
    if (role !== "viewer") return;
    const listener = api.onAudioFrame((frame) => {
      const audio = audioRef.current ?? { context: new AudioContext({ latencyHint: "interactive" }), nextTime: 0 };
      audioRef.current = audio;
      const context = audio.context;
      if (context.state === "suspended") void context.resume();
      const pcmBytes = b64ToBytes(frame.samples);
      const samples = new Int16Array(pcmBytes.buffer, pcmBytes.byteOffset, Math.floor(pcmBytes.byteLength / 2));
      const channels = Math.max(1, frame.channels);
      const buffer = context.createBuffer(channels, Math.floor(samples.length / channels), frame.sample_rate);
      for (let channel = 0; channel < channels; channel++) {
        const output = buffer.getChannelData(channel);
        for (let i = 0; i < output.length; i++) output[i] = samples[i * channels + channel] / 32768;
      }
      const source = context.createBufferSource();
      source.buffer = buffer;
      source.connect(context.destination);
      const start = nextStart(audio.nextTime, context.currentTime);
      source.start(start);
      audio.nextTime = start + buffer.duration;
    });
    return () => { void listener.then((stop) => stop()); audioRef.current?.context.close(); audioRef.current = undefined; };
  }, [role]);

  useEffect(() => {
    if (role !== "viewer" || !canvasRef.current) return;

    const canvas = canvasRef.current;
    // Request failures (e.g. the control channel is still opening) are
    // harmless: the decoder asks again on the next dropped frame.
    const decoder = makeDecoder(canvas, { requestKeyframe: () => void api.requestKeyframe().catch(() => {}) });
    const push = (frame: ArrayBuffer) => {
      if (!hasVideoRef.current) { hasVideoRef.current = true; setHasVideo(true); }
      const parsed = parseFrame(frame);
      if (parsed) {
        if (statsOpenRef.current) streamMeterRef.current.onFrame(performance.now(), parsed.data.byteLength, parsed);
        const size = videoSizeRef.current;
        if (parsed.width > 0 && parsed.height > 0 && (size?.width !== parsed.width || size.height !== parsed.height)) {
          videoSizeRef.current = { width: parsed.width, height: parsed.height };
          setVideoSize(videoSizeRef.current);
        }
      }
      decoder.push(frame);
    };
    const stopVideo = api.startVideo(push);
    const detachInput = attachInput(canvas, (bytes) => viewOnlyRef.current ? Promise.resolve() : api.sendInput(bytes), { contained: () => scaleModeRef.current === "fit", relative: () => relativeMouseRef.current, penTouch: () => penTouchRef.current, keyboardMode: () => keyboardModeRef.current });

    return () => {
      stopVideo();
      detachInput();
      decoder.close();
    };
  }, [role]);

  // Draw the host's cursor as the canvas pointer, so its shape (arrow, text
  // beam, resize, hand) matches the host without waiting on the video frame.
  useEffect(() => {
    if (role !== "viewer") return;
    const canvas = canvasRef.current;
    if (!canvas) return;
    const offscreen = document.createElement("canvas");
    const applyShape = (shape: api.CursorShape) => {
      const bytes = b64ToBytes(shape.rgba);
      if (shape.width <= 0 || shape.height <= 0 || bytes.length !== shape.width * shape.height * 4) return;
      offscreen.width = shape.width;
      offscreen.height = shape.height;
      const context = offscreen.getContext("2d");
      if (!context) return;
      context.putImageData(new ImageData(new Uint8ClampedArray(bytes), shape.width, shape.height), 0, 0);
      const hotX = Math.min(shape.hot_x, Math.max(0, shape.width - 1));
      const hotY = Math.min(shape.hot_y, Math.max(0, shape.height - 1));
      // Browsers ignore cursors past ~128px and fall back to the keyword.
      canvas.style.cursor = `url(${offscreen.toDataURL("image/png")}) ${hotX} ${hotY}, auto`;
    };
    const listeners = Promise.all([
      api.onCursorShape(applyShape),
      // Already a PNG data URL, cached in Rust per session: nothing to decode.
      api.onCursorUrl((shape) => { canvas.style.cursor = `url(${shape.url}) ${shape.hot_x} ${shape.hot_y}, auto`; }),
      api.onCursorHidden(() => { canvas.style.cursor = "none"; }),
    ]);
    return () => { void listeners.then((stops) => stops.forEach((stop) => stop())); canvas.style.cursor = ""; };
  }, [role]);

  // Ask for the host's cursor on each live session (reconnects too); hosts
  // send no cursor shapes to viewers that don't ask.
  useEffect(() => {
    if (role !== "viewer" || status !== "in_session") return;
    void api.setCursorSupport().catch(() => {});
  }, [role, status]);

  return (
    <main className={`session-screen session-screen--${role}`}>
      {role === "viewer" && restartSince !== undefined && (
        <div className="session-restarting" role="status">
          <span className="session-restarting__spinner" aria-hidden="true" />
          <span>Waiting for the remote computer to restart</span>
          <span className="session-restarting__elapsed mono" aria-label="Time waited">{formatWait(now - restartSince)}</span>
          <button type="button" className="session-restarting__cancel" onClick={onDisconnect}>Cancel</button>
        </div>
      )}
      {role === "viewer" && <IdleWarning />}
      {role === "viewer" && recordedByHost && <div className="session-recorded" role="status"><span className="session-recorded__dot" aria-hidden="true" />This session is being recorded by the remote computer</div>}
      {role === "viewer" && !restarting && status === "reconnecting" && <div className="session-restarting" role="status"><span className="session-restarting__spinner" aria-hidden="true" />Connection lost. Reconnecting…</div>}
      {role === "viewer" && !hasVideo && !restarting && status !== "reconnecting" && <div className="session-restarting" role="status"><span className="session-restarting__spinner" aria-hidden="true" />Waiting for the host to accept the connection…</div>}
      {role === "viewer" && (
        <div className="session-viewport" data-scale={scaleMode}>
          <canvas ref={canvasRef} className="session-canvas" tabIndex={0} aria-label="Remote screen" style={scaleMode === "actual" && videoSize ? actualSize(videoSize.width, videoSize.height, window.devicePixelRatio) : undefined} onPointerEnter={reclaimInput} onPointerDown={reclaimInput} />
        </div>
      )}
      {role === "viewer" && relativeMouse && <div className="session-pointer-hint" role="status">{RELEASE_HINT}</div>}
      {role === "viewer" && !barVisible && (
        <button type="button" className="session-peek" aria-label="Show session controls" title="Show session controls" onMouseEnter={revealBar} onFocus={revealBar} onClick={revealBar}>
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d="m6 9 6 6 6-6" /></svg>
        </button>
      )}
      {role === "host" && <div className="session-host-overlay"><span className="eyebrow">OPENDESK · SECURE SESSION</span><h1>You are being controlled by {remoteId}</h1><p>Your screen is shared for this session.</p></div>}
      {role === "host" && <HostControlPanel remoteId={remoteId} onDisconnect={() => void api.disconnectViewer().catch((error: unknown) => notify(friendlyError(error)))} chatOpen={chatOpen} onChatToggle={toggleChat} chatUnread={chatUnread} />}
      {role === "viewer" && <Toolbar remoteId={remoteId} role={role} status={status} link={link} monitors={monitors} selectedMonitor={selectedMonitor} onMonitorChange={chooseMonitor} canAddDisplay={canAddDisplay} onAddDisplay={addDisplay} onRemoveDisplay={removeDisplay} canOpenMonitorWindow={canOpenMonitorWindow} onOpenMonitorWindow={openMonitorWindow} clipboardSync={clipboardSync} onClipboardSyncChange={toggleClipboardSync} audioMuted={audioMuted} onAudioMutedChange={toggleAudioMuted} recordingActive={recordingActive} recordingElapsed={recordingElapsed} onRecordingToggle={() => void toggleRecording()} filesOpen={filesOpen} onFilesToggle={toggleFilesWindow} chatOpen={chatOpen} onChatToggle={toggleChat} chatUnread={chatUnread} forwardOpen={forwardOpen} onForwardToggle={() => setForwardOpen((open) => !open)} viewOnly={viewOnly} onViewOnlyChange={setViewOnly} canSecureAttention={canSecureAttention} onSecureAttention={sendSecureAttention} onSendKey={sendShortcut} canCaptureShortcuts={canCaptureShortcuts} captureShortcuts={captureShortcuts} onCaptureShortcutsChange={toggleCaptureShortcuts} canRestart={canRestart} onRestart={restartRemote} canPrivacy={canPrivacy} privacyOn={privacyOn} onPrivacyChange={togglePrivacy} quality={quality} onQualityChange={setQuality} textReadability={textReadability} onTextReadabilityChange={setTextReadability} scaleMode={scaleMode} onScaleModeChange={chooseScaleMode} statsOpen={statsOpen} onStatsToggle={() => setStatsOpen((open) => !open)} canRelativeMouse={inputSupport.relative_mouse === true} relativeMouse={relativeMouse} onRelativeMouseChange={toggleRelativeMouse} gamepadOffered={inputSupport.gamepad === true || inputSupport.gamepad_unavailable !== undefined} gamepadNote={inputSupport.gamepad ? undefined : gamepadUnavailableText(inputSupport.gamepad_unavailable)} gamepadOn={gamepadOn && inputSupport.gamepad === true} onGamepadChange={toggleGamepad} canKeyboardModes={canKeyboardModes} keyboardMode={keyboardMode} onKeyboardModeChange={chooseKeyboardMode} onDisconnect={onDisconnect} hidden={role === "viewer" && !barVisible} onBarEnter={onBarEnter} onBarLeave={onBarLeave} />}
      <ChatPanel open={chatOpen} messages={messages} onSend={sendChat} onClose={() => setChatOpen(false)} />
      {role === "viewer" && statsOpen && <StatsPanel stream={streamStats} link={link} onClose={() => setStatsOpen(false)} />}
      {role === "viewer" && <PortForward open={forwardOpen} onClose={() => setForwardOpen(false)} remoteId={remoteId} />}
      {role === "viewer" && <ClipboardFiles />}
    </main>
  );
}

// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

const { onVirtualDisplaySupport, onVirtualDisplayAdded, onVirtualDisplayRefused, addVirtualDisplay, removeVirtualDisplay, startVideo, requestKeyframe, closeDecoder, onAudioFrame, onMonitorList, onLinkStats, onFileOffer, onFileProgress, onFileDone, onFileError, onFileDrop, pickFile, startRecording, appendRecording, finishRecording, sendFile, respondFile, sendInput, selectMonitor, setInputMonitor, setAudioMuted, setClipboardSync, getConfig, onChatMessage, sendChat, onSecureAttentionSupport, onMultiMonitorSupport, onRestartSupport, onKeyboardModeSupport, onHostRestarting, onViewerAuth, requestRemoteRestart, onPrivacyModeSupport, onPrivacyModeChanged, onSessionRecording, setPrivacyMode, browseLocal, browseRemote, onRemoteListing, pullRemote, sendSecureAttention, getViewerPermissions, setViewerPermission, disconnectViewer, onViewerPermissions, onActivity, onMenuAction, setSessionMenu, setMaxBitrate, onCursorShape, onCursorHidden, onCursorUrl, setCursorSupport, setDecoderCodecs, setTextReadability, onInputSupport, decode, filesWindow, listenFn } = vi.hoisted(() => ({
  onVirtualDisplaySupport: vi.fn<(handler: (payload: { max: number }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onVirtualDisplayAdded: vi.fn<(handler: (payload: { id: number }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onVirtualDisplayRefused: vi.fn<(handler: (payload: { code: string }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  addVirtualDisplay: vi.fn(() => Promise.resolve()),
  removeVirtualDisplay: vi.fn(() => Promise.resolve()),
  onFileDrop: vi.fn(() => Promise.resolve(vi.fn())),
  pickFile: vi.fn(),
  startRecording: vi.fn(() => Promise.resolve(3)),
  appendRecording: vi.fn(() => Promise.resolve()),
  finishRecording: vi.fn(() => Promise.resolve("/Users/me/Downloads/session.webm")),
  startVideo: vi.fn<(handler: (message: ArrayBuffer) => void) => () => void>(() => vi.fn()),
  requestKeyframe: vi.fn(() => Promise.resolve()),
  closeDecoder: vi.fn(),
  onAudioFrame: vi.fn(() => Promise.resolve(vi.fn())),
  onMonitorList: vi.fn<(handler: (payload: { monitors: { id: number; name: string; width: number; height: number; is_primary: boolean; is_virtual?: boolean }[] }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onLinkStats: vi.fn<(handler: (payload: { path: "direct" | "turn" | "relay"; rtt_ms: number | null; loss_pct?: number | null }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onFileOffer: vi.fn(() => Promise.resolve(vi.fn())),
  onFileProgress: vi.fn(() => Promise.resolve(vi.fn())),
  onFileDone: vi.fn(() => Promise.resolve(vi.fn())),
  onFileError: vi.fn(() => Promise.resolve(vi.fn())),
  sendFile: vi.fn(),
  respondFile: vi.fn(),
  sendInput: vi.fn<(bytes: Uint8Array) => Promise<void>>(() => Promise.resolve()),
  selectMonitor: vi.fn(() => Promise.resolve()),
  setInputMonitor: vi.fn<(id: number) => Promise<void>>(() => Promise.resolve()),
  setAudioMuted: vi.fn(() => Promise.resolve()),
  setClipboardSync: vi.fn(() => Promise.resolve()),
  getConfig: vi.fn(() => Promise.resolve({ relay_url: "", relay_urls: [], recent_ids: [], clipboard_sync: false, allow_virtual_displays: true })),
  onChatMessage: vi.fn<(handler: (payload: { text: string }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  sendChat: vi.fn(() => Promise.resolve()),
  onSecureAttentionSupport: vi.fn<(handler: () => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onMultiMonitorSupport: vi.fn<(handler: (payload: { max: number }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onRestartSupport: vi.fn<(handler: () => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onKeyboardModeSupport: vi.fn<(handler: () => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onHostRestarting: vi.fn<(handler: () => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onViewerAuth: vi.fn<(handler: (payload: { session_password: boolean }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  requestRemoteRestart: vi.fn<() => Promise<void>>(() => Promise.resolve()),
  onPrivacyModeSupport: vi.fn<(handler: () => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onPrivacyModeChanged: vi.fn<(handler: (payload: { on: boolean }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onSessionRecording: vi.fn<(handler: (payload: { on: boolean }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  setPrivacyMode: vi.fn<(on: boolean) => Promise<void>>(() => Promise.resolve()),
  browseLocal: vi.fn<(path: string) => Promise<{ path: string; entries: [] }>>(() => Promise.resolve({ path: "/home", entries: [] })),
  browseRemote: vi.fn<(path: string) => Promise<void>>(() => Promise.resolve()),
  onRemoteListing: vi.fn<(handler: (payload: unknown) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  pullRemote: vi.fn<(path: string) => Promise<void>>(() => Promise.resolve()),
  sendSecureAttention: vi.fn(() => Promise.resolve()),
  getViewerPermissions: vi.fn(() => Promise.resolve({ control: true, files: true, clipboard: true, audio: true })),
  setViewerPermission: vi.fn(() => Promise.resolve()),
  disconnectViewer: vi.fn(() => Promise.resolve()),
  onViewerPermissions: vi.fn<(handler: (payload: { control: boolean; files: boolean; clipboard: boolean; audio: boolean }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onActivity: vi.fn<(handler: (payload: { at: number; kind: string; detail: string }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  onMenuAction: vi.fn<(handler: (action: string) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  setSessionMenu: vi.fn(() => Promise.resolve()),
  setMaxBitrate: vi.fn(() => Promise.resolve()),
  setDecoderCodecs: vi.fn(() => Promise.resolve()),
    setTextReadability: vi.fn(() => Promise.resolve()),
  onCursorShape: vi.fn(() => Promise.resolve(vi.fn())),
  onCursorHidden: vi.fn(() => Promise.resolve(vi.fn())),
  onCursorUrl: vi.fn<(handler: (payload: { url: string; hot_x: number; hot_y: number }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  setCursorSupport: vi.fn(() => Promise.resolve()),
  onInputSupport: vi.fn<(handler: (payload: { relative_mouse?: boolean }) => void) => Promise<() => void>>(() => Promise.resolve(vi.fn())),
  decode: vi.fn(),
  filesWindow: { show: vi.fn(() => Promise.resolve()), hide: vi.fn(() => Promise.resolve()), setFocus: vi.fn(() => Promise.resolve()), isVisible: vi.fn(() => Promise.resolve(false)), close: vi.fn(() => Promise.resolve()), once: vi.fn((_name: string, cb: () => void) => { cb(); return Promise.resolve(vi.fn()); }) },
  listenFn: vi.fn(() => Promise.resolve(vi.fn())),
}));

vi.mock("@tauri-apps/api/webviewWindow", () => ({
  WebviewWindow: Object.assign(function () { return filesWindow; }, { getByLabel: vi.fn(() => Promise.resolve(filesWindow)) }),
}));
vi.mock("@tauri-apps/api/event", () => ({ listen: listenFn, emit: vi.fn(() => Promise.resolve()) }));

vi.mock("../lib/api", () => ({ onVirtualDisplaySupport, onVirtualDisplayAdded, onVirtualDisplayRefused, addVirtualDisplay, removeVirtualDisplay, startVideo, requestKeyframe, onAudioFrame, onMonitorList, onLinkStats, onFileOffer, onFileProgress, onFileDone, onFileError, onFileDrop, pickFile, startRecording, appendRecording, finishRecording, sendFile, respondFile, sendInput, selectMonitor, setInputMonitor, setAudioMuted, setClipboardSync, getConfig, onChatMessage, sendChat, onSecureAttentionSupport, onMultiMonitorSupport, onRestartSupport, onKeyboardModeSupport, onHostRestarting, onViewerAuth, requestRemoteRestart, onPrivacyModeSupport, onPrivacyModeChanged, onSessionRecording, setPrivacyMode, browseLocal, browseRemote, onRemoteListing, pullRemote, sendSecureAttention, getViewerPermissions, setViewerPermission, disconnectViewer, onViewerPermissions, onActivity, onMenuAction, setSessionMenu, setMaxBitrate, onCursorShape, onCursorHidden, onCursorUrl, setCursorSupport, setDecoderCodecs, setTextReadability, onInputSupport, onRemoteClipboardFiles: vi.fn(() => Promise.resolve(() => {})), remoteClipboardFiles: vi.fn(() => Promise.resolve({ files: [] })) }));
vi.mock("../lib/decode", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../lib/decode")>()),
  makeDecoder: vi.fn(() => ({ push: decode, close: closeDecoder })),
}));
// Tested on its own in IdleWarning.test.tsx.
vi.mock("../components/IdleWarning", () => ({ default: () => null }));

import Session, { virtualDisplayRefusal } from "./Session";
import { makeDecoder } from "../lib/decode";
import { NotifyContext } from "../lib/notify";

/** The handler a component registered with the latest call of `mock`. */
const latest = <T,>(mock: { mock: { calls: T[][] } }) => mock.mock.calls[mock.mock.calls.length - 1][0];

describe("Session viewer transport", () => {
  afterEach(() => {
    cleanup();
    startVideo.mockReset().mockImplementation(() => vi.fn());
    closeDecoder.mockClear();
    onFileOffer.mockReset().mockReturnValue(Promise.resolve(vi.fn()));
    onFileProgress.mockReset().mockReturnValue(Promise.resolve(vi.fn()));
    onFileDone.mockReset().mockReturnValue(Promise.resolve(vi.fn()));
    onFileError.mockReset().mockReturnValue(Promise.resolve(vi.fn()));
    sendInput.mockClear();
    decode.mockClear();
  });

  it("streams binary video messages straight to the decoder", () => {
    render(<Session remoteId="123" role="viewer" onDisconnect={vi.fn()} />);

    expect(startVideo).toHaveBeenCalledOnce();
    const message = new ArrayBuffer(20);
    startVideo.mock.calls[0][0](message);
    expect(decode).toHaveBeenCalledWith(message);
  });

  it("asks the backend for keyframes on the decoder's behalf", () => {
    render(<Session remoteId="123" role="viewer" onDisconnect={vi.fn()} />);
    const calls = vi.mocked(makeDecoder).mock.calls;
    const options = calls[calls.length - 1][1];
    options.requestKeyframe();
    expect(requestKeyframe).toHaveBeenCalledOnce();
  });

  it("stops the stream and closes the decoder on unmount", () => {
    const stop = vi.fn();
    startVideo.mockImplementation(() => stop);
    const view = render(<Session remoteId="123" role="viewer" onDisconnect={vi.fn()} />);
    view.unmount();
    expect(stop).toHaveBeenCalledOnce();
    expect(closeDecoder).toHaveBeenCalledOnce();
  });

  it("sends canvas keyboard input through the backend", async () => {
    startVideo.mockImplementation(() => vi.fn());
    const { container } = render(<Session remoteId="123" role="viewer" onDisconnect={vi.fn()} />);
    const canvas = container.querySelector("canvas") as HTMLCanvasElement;

    fireEvent.keyDown(canvas, { keyCode: 65 });

    await waitFor(() => expect(sendInput).toHaveBeenCalledOnce());
    expect(sendInput.mock.calls[0][0]).toBeInstanceOf(Uint8Array);
    expect((sendInput.mock.calls[0][0] as Uint8Array).length).toBe(15);
  });

  it("opens the file-transfer window when Files is pressed", async () => {
    startVideo.mockImplementation(() => vi.fn());
    filesWindow.show.mockClear();
    filesWindow.isVisible.mockResolvedValue(false);
    const view = render(<Session remoteId="123" role="viewer" onDisconnect={vi.fn()} />);
    fireEvent.click(view.getByRole("button", { name: "Files" }));
    await waitFor(() => expect(filesWindow.show).toHaveBeenCalled());
  });

  it("reports where a finished recording was saved", async () => {
    startVideo.mockImplementation(() => vi.fn());
    class FakeRecorder {
      state = "inactive";
      ondataavailable?: (event: { data: Blob }) => void;
      onstop?: () => void;
      start() { this.state = "recording"; }
      stop() { this.state = "inactive"; this.onstop?.(); }
    }
    vi.stubGlobal("MediaRecorder", FakeRecorder);
    HTMLCanvasElement.prototype.captureStream = () => ({ getTracks: () => [] }) as unknown as MediaStream;
    const notify = vi.fn();
    const view = render(<NotifyContext.Provider value={notify}><Session remoteId="123" role="viewer" onDisconnect={vi.fn()} /></NotifyContext.Provider>);
    fireEvent.click(view.getByRole("button", { name: "More" }));
    fireEvent.click(view.getByRole("menuitem", { name: "Record" }));
    fireEvent.click(view.getByRole("button", { name: "More" }));
    fireEvent.click(await view.findByRole("menuitem", { name: "Stop recording" }));
    await waitFor(() => expect(notify).toHaveBeenCalledWith("Recording saved to /Users/me/Downloads/session.webm", "info"));
    vi.unstubAllGlobals();
  });

  it("surfaces a recording that cannot start", async () => {
    startVideo.mockImplementation(() => vi.fn());
    vi.stubGlobal("MediaRecorder", class {});
    HTMLCanvasElement.prototype.captureStream = () => ({ getTracks: () => [] }) as unknown as MediaStream;
    startRecording.mockRejectedValueOnce("recording Downloads path must be a regular directory");
    const notify = vi.fn();
    const view = render(<NotifyContext.Provider value={notify}><Session remoteId="123" role="viewer" onDisconnect={vi.fn()} /></NotifyContext.Provider>);
    fireEvent.click(view.getByRole("button", { name: "More" }));
    fireEvent.click(view.getByRole("menuitem", { name: "Record" }));
    await waitFor(() => expect(notify).toHaveBeenCalledWith("Could not start recording: Recording Downloads path must be a regular directory."));
    vi.unstubAllGlobals();
  });

  it("keeps the chosen monitor when the host's displays change", () => {
    const view = render(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    const list = onMonitorList.mock.calls[onMonitorList.mock.calls.length - 1][0];
    const monitor = (id: number) => ({ id, name: `D${id}`, width: 0, height: 0, is_primary: id === 1 });
    act(() => list({ monitors: [monitor(1), monitor(2)] }));
    const select = () => view.getByRole("combobox", { name: "Monitor" }) as HTMLSelectElement;
    fireEvent.change(select(), { target: { value: "2" } });
    expect(selectMonitor).toHaveBeenLastCalledWith(2);
    act(() => list({ monitors: [monitor(1), monitor(2), monitor(3)] }));
    expect(select().value).toBe("2");
    // Unplugged: the host went back to the main display.
    act(() => list({ monitors: [monitor(1), monitor(3)] }));
    expect(select().value).toBe("1");
  });

  it("adds a virtual display sized to the window, follows it, and removes it", async () => {
    const notify = vi.fn();
    const view = render(<NotifyContext.Provider value={notify}><Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} /></NotifyContext.Provider>);
    const last = <T,>(mock: { mock: { calls: T[][] } }) => mock.mock.calls[mock.mock.calls.length - 1][0];
    const list = last(onMonitorList);
    const monitor = (id: number, is_virtual = false) => ({ id, name: `D${id}`, width: 0, height: 0, is_primary: id === 1, is_virtual });
    act(() => list({ monitors: [monitor(1)] }));
    const select = () => view.getByRole("combobox", { name: "Monitor" }) as HTMLSelectElement;
    // Nothing to add until the host offers it.
    expect(view.queryByRole("option", { name: "Add display…" })).toBeNull();
    act(() => last(onVirtualDisplaySupport)({ max: 1 }));
    vi.stubGlobal("devicePixelRatio", 2);
    vi.stubGlobal("innerWidth", 1440);
    vi.stubGlobal("innerHeight", 900);
    fireEvent.change(select(), { target: { value: "add-display" } });
    expect(addVirtualDisplay).toHaveBeenLastCalledWith(2880, 1800, true);
    vi.unstubAllGlobals();
    act(() => list({ monitors: [monitor(1), monitor(7, true)] }));
    act(() => last(onVirtualDisplayAdded)({ id: 7 }));
    expect(select().value).toBe("7");
    // At the host's limit.
    expect(view.queryByRole("option", { name: "Add display…" })).toBeNull();
    fireEvent.click(view.getByRole("button", { name: "More" }));
    fireEvent.click(view.getByRole("menuitem", { name: "Remove this screen" }));
    expect(removeVirtualDisplay).toHaveBeenLastCalledWith(7);
    act(() => last(onVirtualDisplayRefused)({ code: "failed" }));
    await waitFor(() => expect(notify).toHaveBeenCalledWith("The other computer couldn't add a virtual display."));
    // Windows hosts remove the newest first.
    expect(virtualDisplayRefusal("not_newest")).toContain("newest virtual display first");
  });

  it("shows link reports in the toolbar and clears them while reconnecting", () => {
    const view = render(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    const report = onLinkStats.mock.calls[onLinkStats.mock.calls.length - 1][0];
    expect(view.container.querySelector(".session-toolbar__link")).toBeNull();
    act(() => report({ path: "relay", rtt_ms: null }));
    expect(view.container.querySelector(".session-toolbar__link")!.textContent).toBe("Relayed (TCP)·—");
    act(() => report({ path: "relay", rtt_ms: 48 }));
    expect(view.container.querySelector(".session-toolbar__link")!.textContent).toBe("Relayed (TCP)·48 ms");
    act(() => report({ path: "turn", rtt_ms: 30, loss_pct: 0 }));
    expect(view.container.querySelector(".session-toolbar__link")!.textContent).toBe("Relayed (UDP)·30 ms");
    view.rerender(<Session remoteId="123" role="viewer" status="connecting" onDisconnect={vi.fn()} />);
    expect(view.container.querySelector(".session-toolbar__link")).toBeNull();
    view.rerender(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    act(() => report({ path: "direct", rtt_ms: 12 }));
    expect(view.container.querySelector(".session-toolbar__link")!.textContent).toBe("Direct·12 ms");
  });

  it("asks for the host's cursor once live and draws the cached URL it gets", async () => {
    setCursorSupport.mockClear();
    const view = render(<Session remoteId="123" role="viewer" status="connecting" onDisconnect={vi.fn()} />);
    expect(setCursorSupport).not.toHaveBeenCalled();
    view.rerender(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    expect(setCursorSupport).toHaveBeenCalledOnce();
    const canvas = view.container.querySelector("canvas") as HTMLCanvasElement;
    act(() => latest(onCursorUrl)({ url: "data:image/png;base64,AA==", hot_x: 3, hot_y: 4 }));
    expect(canvas.style.cursor).toContain("data:image/png;base64,AA==");
    expect(canvas.style.cursor).toContain("3 4");
  });

  it("repeats a mute to the host when a session comes back", () => {
    const view = render(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    expect(setAudioMuted).not.toHaveBeenCalledWith(true);
    fireEvent.click(view.getByRole("button", { name: "Mute audio" }));
    expect(setAudioMuted).toHaveBeenLastCalledWith(true);
    setAudioMuted.mockClear();
    view.rerender(<Session remoteId="123" role="viewer" status="reconnecting" onDisconnect={vi.fn()} />);
    view.rerender(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    expect(setAudioMuted).toHaveBeenCalledWith(true);
  });

  it("shows when the host records the session, until the session ends", () => {
    const text = "This session is being recorded by the remote computer";
    const view = render(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    expect(view.queryByText(text)).toBeNull();
    act(() => latest(onSessionRecording)({ on: true }));
    expect(view.getByText(text)).toBeTruthy();
    view.rerender(<Session remoteId="123" role="viewer" status="offline" onDisconnect={vi.fn()} />);
    expect(view.queryByText(text)).toBeNull();
  });

  it("waits through a remote restart with a cancel button until the session is back", async () => {
    const onDisconnect = vi.fn();
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    const view = render(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={onDisconnect} />);
    act(() => latest(onRestartSupport)());
    fireEvent.click(view.getByRole("button", { name: "More" }));
    fireEvent.click(view.getByRole("menuitem", { name: /Restart remote/ }));
    expect(confirm.mock.calls[0][0]).toContain("reconnects on its own");
    expect(requestRemoteRestart).toHaveBeenCalledOnce();
    expect(view.getByText("Waiting for the remote computer to restart")).toBeTruthy();
    // The wait survives the drop and the reconnect attempts.
    view.rerender(<Session remoteId="123" role="viewer" status="reconnecting" onDisconnect={onDisconnect} />);
    expect(view.getByText("Waiting for the remote computer to restart")).toBeTruthy();
    expect(view.queryByText(/Connection lost/)).toBeNull();
    fireEvent.click(view.getByRole("button", { name: "Cancel" }));
    expect(onDisconnect).toHaveBeenCalledOnce();
    view.rerender(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={onDisconnect} />);
    expect(view.queryByText("Waiting for the remote computer to restart")).toBeNull();
    confirm.mockRestore();
  });

  it("shows session stats from the frames and link reports while the panel is open", async () => {
    const view = render(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    const deliver = latest(startVideo);
    const report = latest(onLinkStats);
    expect(view.queryByRole("region", { name: "Session stats" })).toBeNull();
    fireEvent.click(view.getByRole("button", { name: "More" }));
    fireEvent.click(view.getByRole("menuitem", { name: /Session stats/ }));
    const panel = view.getByRole("region", { name: "Session stats" });
    expect(panel.textContent).toContain("Not measured");
    act(() => report({ path: "direct", rtt_ms: 21, loss_pct: 2.5 }));
    expect(panel.textContent).toContain("21 ms");
    expect(panel.textContent).toContain("2.5%");
    expect(panel.textContent).toContain("Direct");
    act(() => report({ path: "turn", rtt_ms: 33, loss_pct: 1.5 }));
    expect(panel.textContent).toContain("33 ms");
    expect(panel.textContent).toContain("1.5%");
    expect(panel.textContent).toContain("Relayed (UDP)");
    act(() => report({ path: "relay", rtt_ms: 40 }));
    expect(panel.textContent).toContain("Relayed (TCP)");
    // seq 1, codec 2 (HEVC), keyframe, 1280x720, then 100 bytes of frame.
    const frame = new Uint8Array(18 + 100);
    const header = new DataView(frame.buffer);
    header.setUint32(4, 1);
    header.setUint8(12, 2);
    header.setUint8(13, 1);
    header.setUint16(14, 1280);
    header.setUint16(16, 720);
    deliver(frame.buffer);
    await waitFor(() => expect(panel.textContent).toContain("HEVC"), { timeout: 2500 });
    expect(panel.textContent).toContain("1280×720");
    fireEvent.click(view.getByRole("button", { name: "Hide session stats" }));
    expect(view.queryByRole("region", { name: "Session stats" })).toBeNull();
  });

  it("sends a shortcut from the Send keys menu as a press and a release", async () => {
    sendInput.mockClear();
    const view = render(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    fireEvent.click(view.getByRole("button", { name: "More" }));
    expect(view.queryByRole("menuitem", { name: "Alt+F4" })).toBeNull();
    fireEvent.click(view.getByRole("menuitem", { name: /Send keys/ }));
    // jsdom has no Keyboard Lock, so capture isn't offered.
    expect(view.queryByRole("menuitem", { name: /Capture system shortcuts/ })).toBeNull();
    fireEvent.click(view.getByRole("menuitem", { name: "Alt+F4" }));
    await waitFor(() => expect(sendInput).toHaveBeenCalledTimes(2));
    const [down, up] = sendInput.mock.calls.map(([bytes]) => Array.from(bytes));
    // Key event, code 115 (F4), down then up, Alt held.
    expect([down[0], down[12], down[13], down[14]]).toEqual([4, 115, 1, 4]);
    expect([up[0], up[12], up[13], up[14]]).toEqual([4, 115, 0, 4]);
  });

  it("switches scaling modes and remembers the choice per device", () => {
    window.localStorage.clear();
    const view = render(<Session remoteId="111111111" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    const viewport = () => view.container.querySelector(".session-viewport")!;
    expect(viewport().getAttribute("data-scale")).toBe("fit");
    // A 1280x720 frame sets the size actual mode draws at.
    const frame = new Uint8Array(18 + 10);
    const header = new DataView(frame.buffer);
    header.setUint8(12, 1);
    header.setUint16(14, 1280);
    header.setUint16(16, 720);
    act(() => latest(startVideo)(frame.buffer));
    fireEvent.click(view.getByRole("button", { name: "More" }));
    fireEvent.click(view.getByRole("menuitem", { name: /Scaling/ }));
    fireEvent.click(view.getByRole("menuitem", { name: /Actual size/ }));
    expect(viewport().getAttribute("data-scale")).toBe("actual");
    const canvas = view.container.querySelector("canvas")!;
    expect(canvas.style.width).toBe(`${1280 / window.devicePixelRatio}px`);
    view.unmount();
    // Same device: actual size again. Another device: fit.
    const again = render(<Session remoteId="111111111" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    expect(again.container.querySelector(".session-viewport")!.getAttribute("data-scale")).toBe("actual");
    again.unmount();
    const other = render(<Session remoteId="222222222" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    expect(other.container.querySelector(".session-viewport")!.getAttribute("data-scale")).toBe("fit");
  });

  it("warns before a restart that a one-time password won't get back in", () => {
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    requestRemoteRestart.mockClear();
    const view = render(<Session remoteId="123" role="viewer" status="in_session" onDisconnect={vi.fn()} />);
    act(() => latest(onRestartSupport)());
    act(() => latest(onViewerAuth)({ session_password: true }));
    fireEvent.click(view.getByRole("button", { name: "More" }));
    fireEvent.click(view.getByRole("menuitem", { name: /Restart remote/ }));
    expect(confirm.mock.calls[0][0]).toContain("unattended access password");
    expect(requestRemoteRestart).not.toHaveBeenCalled();
    expect(view.queryByText("Waiting for the remote computer to restart")).toBeNull();
    confirm.mockRestore();
  });
});

describe("Session host role", () => {
  afterEach(() => { cleanup(); setViewerPermission.mockClear(); disconnectViewer.mockClear(); });

  it("shows the host control panel with chat, no viewer toolbar", () => {
    const view = render(<Session remoteId="123" role="host" onDisconnect={vi.fn()} />);
    expect(view.container.querySelector("canvas")).toBeNull();
    // No viewer-side file transfer drawer or viewer toolbar for the host.
    expect(view.container.querySelector(".file-transfer")).toBeNull();
    expect(view.container.querySelector(".session-toolbar")).toBeNull();
    expect(view.getAllByRole("button").map((button) => button.getAttribute("aria-label") ?? button.textContent)).toEqual(["Chat", "Disconnect viewer"]);
    expect(view.getByLabelText("Session timer")).toBeTruthy();
    expect(view.getByLabelText("Viewer controls")).toBeTruthy();
  });

  it("enforces a permission change and disconnects the viewer", async () => {
    const view = render(<Session remoteId="123" role="host" onDisconnect={vi.fn()} />);
    await waitFor(() => expect(getViewerPermissions).toHaveBeenCalled());
    fireEvent.click(view.getByLabelText("Keyboard & mouse"));
    expect(setViewerPermission).toHaveBeenCalledWith("control", false);
    fireEvent.click(view.getByText("Disconnect viewer"));
    expect(disconnectViewer).toHaveBeenCalledOnce();
  });
});

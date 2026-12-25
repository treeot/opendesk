import { useEffect, useMemo, useRef, useState } from "react";
import { Connection, type ConnectionStatus, type Socket } from "./lib/connection";
import { INVALID_LINK, takeCompanyLink, type TakenLink } from "./lib/company";
import { friendlyError, unsupportedReason } from "./lib/errors";
import { DEFAULT_RELAY, saveRelay, savedRelay, viewerId } from "./lib/settings";
import type { BrowseSignal, Core, FileSignal, HostFeature, MonitorInfo } from "./lib/types";
import CompanyForm from "./screens/CompanyForm";
import ConnectForm, { type ConnectRequest } from "./screens/ConnectForm";
import Session, { type SessionControls } from "./screens/Session";
import TwofaPrompt from "./screens/TwofaPrompt";
import IdleBanner from "./components/IdleBanner";

// Taken out of the address bar as soon as this script runs. Kept in memory
// only: it holds passes.
const openedWith = takeCompanyLink();

export interface AppProps {
  loadCore(): Promise<Core>;
  openSocket?: (url: string) => Socket;
  unsupported?: string | null;
  /** The link from a company's console that opened the page, if one did. */
  link?: TakenLink | null;
}

interface Active {
  remoteId: string;
  status: ConnectionStatus;
}

export default function App({ loadCore, openSocket, unsupported = unsupportedReason(), link: initialLink = openedWith }: AppProps) {
  const [ownId] = useState(viewerId);
  const [active, setActive] = useState<Active | null>(null);
  const [monitors, setMonitors] = useState<MonitorInfo[]>([]);
  const [roundTrip, setRoundTrip] = useState<number | null>(null);
  const [features, setFeatures] = useState<HostFeature[]>([]);
  const [link, setLink] = useState(initialLink);
  const [message, setMessage] = useState<string>();
  const [lastTarget, setLastTarget] = useState("");
  const [busy, setBusy] = useState(false);
  const [twofa, setTwofa] = useState<"required" | "invalid" | null>(null);
  // When the host will end the unused session, after its idle warning.
  const [idleEndsAt, setIdleEndsAt] = useState<number | null>(null);
  // True while a warning may be showing, so input skips the state update otherwise.
  const idleWarned = useRef(false);
  const lastRequest = useRef<ConnectRequest | null>(null);
  const connection = useRef<Connection | null>(null);
  const videoSink = useRef<((frame: Uint8Array) => void) | null>(null);
  const audioSink = useRef<((payload: Uint8Array, channels: number) => void) | null>(null);
  const clipboardSink = useRef<((content: { type: "text"; text: string } | { type: "image"; width: number; height: number; png: Uint8Array }) => void) | null>(null);
  const fileSink = useRef<((signal: FileSignal) => void) | null>(null);
  const browseSink = useRef<((signal: BrowseSignal) => void) | null>(null);
  const chatSink = useRef<((text: string) => void) | null>(null);

  const controls = useMemo<SessionControls>(() => ({
    // Input resets the host's idle timer, so it also clears the warning.
    sendInput: (event) => {
      connection.current?.sendInput(event);
      if (idleWarned.current) { idleWarned.current = false; setIdleEndsAt(null); }
    },
    requestKeyframe: () => connection.current?.requestKeyframe(),
    selectMonitor: (id) => connection.current?.selectMonitor(id),
    setVideoSink: (sink) => { videoSink.current = sink; },
    setAudioSink: (sink) => { audioSink.current = sink; },
    sendClipboard: (text) => connection.current?.sendClipboard(text),
    sendClipboardImage: (width, height, png) => connection.current?.sendClipboardImage(width, height, png),
    setClipboardSink: (sink) => { clipboardSink.current = sink; },
    sendFile: (id, name, data, dir) => {
      if (dir === undefined) connection.current?.sendFile(id, name, data);
      else connection.current?.sendFileTo(dir, id, name, data);
    },
    acceptFile: (id) => connection.current?.acceptFile(id),
    rejectFile: (id) => connection.current?.rejectFile(id),
    setFileSink: (sink) => { fileSink.current = sink; },
    listDir: (path) => connection.current?.listDir(path),
    pullFile: (path) => connection.current?.pullFile(path),
    makeDir: (path, name) => connection.current?.makeDir(path, name),
    deletePath: (path) => connection.current?.deletePath(path),
    renamePath: (path, name) => connection.current?.renamePath(path, name),
    setBrowseSink: (sink) => { browseSink.current = sink; },
    sendChat: (text) => connection.current?.sendChat(text) ?? false,
    setChatSink: (sink) => { chatSink.current = sink; },
    secureAttention: () => connection.current?.secureAttention(),
    setMaxBitrate: (bps) => connection.current?.setMaxBitrate(bps),
    setTextReadability: (enabled) => connection.current?.setTextReadability(enabled),
    setAudio: (on) => connection.current?.setAudio(on),
  }), []);

  // Leaving the page ends the session on the host right away.
  useEffect(() => {
    const leave = () => connection.current?.disconnect();
    window.addEventListener("pagehide", leave);
    return () => window.removeEventListener("pagehide", leave);
  }, []);

  // A second link opened in a tab that already shows this page changes only
  // the fragment.
  useEffect(() => {
    const take = () => {
      const next = takeCompanyLink();
      if (!next) return;
      setLink(next);
      setMessage(undefined);
      setTwofa(null);
    };
    take();
    window.addEventListener("hashchange", take);
    return () => window.removeEventListener("hashchange", take);
  }, []);

  const connect = async (request: ConnectRequest) => {
    setBusy(true);
    setMessage(undefined);
    setTwofa(null);
    lastRequest.current = request;
    let core: Core;
    try {
      core = await loadCore();
    } catch (error) {
      setBusy(false);
      setMessage(`Couldn't load the viewer: ${friendlyError(error)}`);
      return;
    }
    const { company } = request;
    // The company's relays and ID are for this link only.
    if (!company) {
      saveRelay(request.relay);
      setLastTarget(request.target);
    }
    setMonitors([]);
    setRoundTrip(null);
    setFeatures([]);
    const conn = new Connection(
      { relays: company?.relays ?? [{ url: request.relay }], target: request.target, viewerId: company?.viewerId ?? ownId, password: request.password, authCode: request.authCode },
      {
        status: (status) => setActive({ remoteId: request.target, status }),
        video: (frame) => videoSink.current?.(frame),
        audio: (payload, channels) => audioSink.current?.(payload, channels),
        monitors: setMonitors,
        clipboard: (content) => clipboardSink.current?.(content),
        file: (signal) => fileSink.current?.(signal),
        browse: (signal) => browseSink.current?.(signal),
        chat: (text) => chatSink.current?.(text),
        roundTrip: setRoundTrip,
        supports: (feature) => setFeatures((current) => (current.includes(feature) ? current : [...current, feature])),
        idleWarning: (seconds) => { idleWarned.current = true; setIdleEndsAt(Date.now() + seconds * 1000); },
        ended: (error) => {
          if (connection.current === conn) connection.current = null;
          setActive(null);
          setIdleEndsAt(null);
          setBusy(false);
          setMessage(error === null ? undefined : friendlyError(error));
        },
        twofa: (reason) => setTwofa(reason),
      },
      { core, openSocket },
    );
    connection.current = conn;
    conn.start();
  };

  const prompt = twofa && (
    <TwofaPrompt
      reason={twofa}
      onSubmit={(code) => {
        const base = lastRequest.current;
        setTwofa(null);
        if (base) void connect({ ...base, authCode: code });
      }}
      onCancel={() => setTwofa(null)}
    />
  );

  if (active) {
    return <>
      <Session remoteId={active.remoteId} status={active.status} monitors={monitors} controls={controls} roundTrip={roundTrip} features={features} onDisconnect={() => connection.current?.disconnect()} />
      {idleEndsAt !== null && <IdleBanner endsAt={idleEndsAt} onStay={() => { connection.current?.stillHere(); setIdleEndsAt(null); }} />}
      {prompt}
    </>;
  }
  if (link && link !== "invalid") {
    return <>
      <CompanyForm key={link.target + link.viewerId} link={link} message={message} unsupported={unsupported} busy={busy} onConnect={(request) => void connect(request)} onLeave={() => { setLink(null); setMessage(undefined); setTwofa(null); }} />
      {prompt}
    </>;
  }
  return (
    <>
      <ConnectForm
        viewerId={ownId}
        relay={savedRelay()}
        defaultRelay={DEFAULT_RELAY}
        message={message ?? (link === "invalid" ? INVALID_LINK : undefined)}
        unsupported={unsupported}
        busy={busy}
        initialTarget={lastTarget}
        onConnect={(request) => void connect(request)}
      />
      {prompt}
    </>
  );
}

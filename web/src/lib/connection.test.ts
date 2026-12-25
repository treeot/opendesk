// @vitest-environment jsdom
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { Connection, DATA_BUFFER_LIMIT, RELAY_ANSWER_MS, type ConnectionStatus, type RelayOption } from "./connection";
import { FakeCore, FakeSocket } from "./fakes";
import type { MonitorInfo } from "./types";

const target = { relays: [{ url: "wss://relay.example/ws" }] as RelayOption[], target: "123456789", viewerId: "987654321", password: "pw", authCode: "" };

function setup(core = new FakeCore(), overrides: Partial<typeof target> = {}) {
  const statuses: ConnectionStatus[] = [];
  const frames: number[][] = [];
  const monitors: MonitorInfo[][] = [];
  const clipboard: ({ type: "text"; text: string } | { type: "image"; width: number; height: number; png: Uint8Array })[] = [];
  const ended: (string | null)[] = [];
  let clock = 0;
  const connection = new Connection(
    { ...target, ...overrides },
    { status: (s) => statuses.push(s), video: (f) => frames.push([...f]), audio: () => {}, monitors: (m) => monitors.push(m), clipboard: (t) => clipboard.push(t), file: () => {}, ended: (e) => ended.push(e) },
    { core, openSocket: (url) => new FakeSocket(url), now: () => clock },
  );
  return { core, connection, statuses, frames, monitors, clipboard, ended, advance: (ms: number) => { clock += ms; } };
}

beforeEach(() => {
  FakeSocket.all = [];
  vi.useFakeTimers();
});
afterEach(() => vi.useRealTimers());

describe("Connection", () => {
  it("sends the connect frame, relays events and reports video", () => {
    const { core, connection, statuses, frames, monitors } = setup();
    core.setup = (viewer) => {
      viewer.onReceive = ([first]) => first === 1
        ? [{ kind: "send", bytes: [2, 1] }, { kind: "authenticated" }]
        : [{ kind: "monitors", text: '[{"id":1,"name":"A","width":10,"height":10,"is_primary":true}]' }, { kind: "video", bytes: [9, 9] }];
    };
    connection.start();
    const socket = FakeSocket.all[0];
    expect(socket.url).toBe("wss://relay.example/ws");
    socket.open();
    expect(socket.binaryType).toBe("arraybuffer");
    expect(new TextDecoder().decode(new Uint8Array(socket.sent[0]))).toBe("connect 123456789 987654321");
    socket.message([1]);
    expect(socket.sent[1]).toEqual([2, 1]);
    socket.message([2]);
    expect(statuses).toEqual(["connecting", "waiting", "streaming"]);
    expect(monitors[0][0].name).toBe("A");
    expect(frames).toEqual([[9, 9]]);
    connection.sendInput(new Uint8Array([7]));
    expect(socket.sent.at(-1)).toEqual([0x12, 7]);
  });

  it("stops with the core's message when it says not to retry", () => {
    const { core, connection, ended } = setup();
    core.setup = (viewer) => { viewer.onReceive = () => [{ kind: "ended", text: "key confirmation failed" }]; };
    core.decide = () => ({ retry: false, delayMs: 0, message: "wrong password message" });
    connection.start();
    const socket = FakeSocket.all[0];
    socket.open();
    socket.message([1]);
    expect(ended).toEqual(["wrong password message"]);
    expect(socket.closeCode).toBe(1000);
    expect(core.viewers[0].freed).toBe(true);
    vi.advanceTimersByTime(60_000);
    expect(FakeSocket.all).toHaveLength(1);
  });

  it("retries a dropped session after the core's delay and counts the outage", () => {
    const { core, connection, statuses, ended, advance } = setup();
    core.setup = (viewer) => { viewer.onReceive = () => [{ kind: "video", bytes: [1] }]; };
    core.decide = (message) => ({ retry: true, delayMs: 500, message: `dropped (${message})` });
    connection.start();
    FakeSocket.all[0].open();
    FakeSocket.all[0].message([0]);
    FakeSocket.all[0].drop();
    expect(core.failures[0]).toEqual({ message: "connection closed during session", sessionStarted: true, attempt: 0, outageMs: 0 });
    expect(statuses.at(-1)).toBe("reconnecting");
    vi.advanceTimersByTime(499);
    expect(FakeSocket.all).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(FakeSocket.all).toHaveLength(2);
    // The relay is unreachable this time.
    advance(1000);
    FakeSocket.all[1].drop();
    expect(core.failures[1]).toMatchObject({ message: "could not reach the relay at wss://relay.example/ws", attempt: 1, outageMs: 1000 });
    expect(ended).toEqual([]);
  });

  it("keeps sending keepalives when background timers are throttled", () => {
    const { core, connection, advance } = setup();
    let due = 15_000;
    core.setup = (viewer) => {
      viewer.onTick = (now) => {
        if (now < due) return [];
        due = now + 15_000;
        return [{ kind: "send", bytes: [0x01, 0x4b] }];
      };
    };
    connection.start();
    const socket = FakeSocket.all[0];
    socket.open();
    // No timer runs (a hidden tab), but the host's own keepalives still arrive.
    for (let i = 0; i < 4; i++) {
      advance(15_000);
      socket.message([0]);
    }
    expect(socket.sent.filter((bytes) => bytes[1] === 0x4b)).toHaveLength(4);
  });

  it("says goodbye to the host on disconnect", () => {
    const { connection, ended } = setup();
    connection.start();
    const socket = FakeSocket.all[0];
    socket.open();
    connection.disconnect();
    expect(socket.sent.at(-1)).toEqual([0x01, 0xbb]);
    expect(socket.closeCode).toBe(1000);
    expect(ended).toEqual([null]);
    connection.disconnect();
    expect(ended).toEqual([null]);
  });

  it("routes chat, browse, round-trip and feature events", () => {
    const core = new FakeCore();
    const seen: unknown[] = [];
    core.setup = (viewer) => {
      viewer.onReceive = () => [
        { kind: "chat", text: "hello" },
        { kind: "browse", text: '{"t":"dir_listing","req":1,"path":"/home","entries":[]}' },
        { kind: "rtt", text: "37" },
        { kind: "supports", text: "secure-attention" },
        { kind: "idle-warning", text: "60" },
        { kind: "supports", text: "recorded" },
      ];
    };
    const connection = new Connection(
      target,
      {
        status: () => {}, video: () => {}, audio: () => {}, monitors: () => {}, clipboard: () => {}, file: () => {}, ended: () => {},
        chat: (text) => seen.push(["chat", text]),
        browse: (signal) => seen.push(["browse", signal]),
        roundTrip: (ms) => seen.push(["rtt", ms]),
        supports: (feature) => seen.push(["supports", feature]),
        idleWarning: (seconds) => seen.push(["idle", seconds]),
      },
      { core, openSocket: (url) => new FakeSocket(url), now: () => 0 },
    );
    connection.start();
    FakeSocket.all[0].open();
    FakeSocket.all[0].message([1]);
    expect(seen).toEqual([
      ["chat", "hello"],
      ["browse", { t: "dir_listing", req: 1, path: "/home", entries: [] }],
      ["rtt", 37],
      ["supports", "secure-attention"],
      ["idle", 60],
      ["supports", "recorded"],
    ]);
    connection.stillHere();
    expect(FakeSocket.all[0].sent.at(-1)).toEqual([0x01, 0x5d]);
  });

  it("pings on the timer once the session is live", () => {
    const { core, connection, advance } = setup();
    connection.start();
    const socket = FakeSocket.all[0];
    socket.open();
    const pings = () => socket.sent.filter((bytes) => bytes[0] === 0x01 && bytes[1] === 0x50).length;
    const second = () => { advance(1000); vi.advanceTimersByTime(1000); };
    second();
    expect(pings()).toBe(0);
    core.viewers[0].live = true;
    second();
    expect(pings()).toBe(1);
    second();
    expect(pings()).toBe(1);
    second();
    expect(pings()).toBe(2);
  });

  it("names the upload folder right before the file and sends chat", () => {
    const { connection } = setup();
    connection.start();
    const socket = FakeSocket.all[0];
    socket.open();
    connection.sendFileTo("/home/me/docs", 7, "a.txt", new Uint8Array([1]));
    expect(socket.sent.slice(-2)).toEqual([[0x16, 3, ...new TextEncoder().encode("/home/me/docs")], [0x13, 0x01, 7]]);
    expect(connection.sendChat("hi")).toBe(true);
    expect(socket.sent.at(-1)).toEqual([0x15, ...new TextEncoder().encode("hi")]);
    expect(connection.sendChat("")).toBe(false);
  });

  it("holds file data while the socket is backed up, letting input go first", () => {
    const { connection } = setup();
    connection.start();
    const socket = FakeSocket.all[0];
    socket.open();
    socket.bufferedAmount = DATA_BUFFER_LIMIT + 1;
    connection.sendFile(7, "a.txt", new Uint8Array([1]));
    connection.sendFile(8, "b.txt", new Uint8Array([1]));
    connection.sendInput(new Uint8Array([5]));
    expect(socket.sent.at(-1)).toEqual([0x12, 5]);
    expect(socket.sent.filter((bytes) => bytes[0] === 0x13)).toHaveLength(0);
    vi.advanceTimersByTime(50);
    expect(socket.sent.filter((bytes) => bytes[0] === 0x13)).toHaveLength(0);
    socket.bufferedAmount = 0;
    vi.advanceTimersByTime(50);
    expect(socket.sent.slice(-2)).toEqual([[0x13, 0x01, 7], [0x13, 0x01, 8]]);
  });

  describe("with a company's relays", () => {
    const relays = ["a", "b", "c"].map((name) => ({ url: `wss://${name}.example/ws`, pass: `odp1.${name}.sig` }));
    const offline = "That device is offline or already in a session.";
    const urls = () => FakeSocket.all.map((socket) => socket.url.slice(6, 7)).join("");
    const last = () => FakeSocket.all.at(-1)!;
    /** Message 1 is "offline", 2 is video, 3 is a refused pass. */
    const company = () => {
      const all = setup(new FakeCore(), { relays });
      all.core.setup = (viewer) => {
        viewer.onReceive = ([first]) => first === 2 ? [{ kind: "video", bytes: [1] }] : [{ kind: "ended", text: first === 1 ? offline : "pass refused" }];
      };
      return all;
    };
    const answer = (byte: number) => { last().open(); last().message([byte]); };
    const nowhere = [[0xf0], [0xf0], [0xf0]];
    /** Answers the question to each relay, then forgets those sockets. */
    const found = (answers = nowhere) => {
      const asked = FakeSocket.all.splice(FakeSocket.all.length - relays.length);
      answers.forEach((bytes, index) => { asked[index].open(); asked[index].message(bytes); });
      return asked;
    };

    it("sends each its own pass and stops at the one with the device", () => {
      const { connection, statuses, ended } = company();
      connection.start();
      found();
      answer(1);
      last().drop();
      answer(2);
      expect(urls()).toBe("abc");
      expect(FakeSocket.all.filter((socket) => socket.sent.length > 0).map((socket) => new TextDecoder().decode(new Uint8Array(socket.sent[0]))))
        .toEqual(["connect 123456789 987654321 odp1.a.sig", "connect 123456789 987654321 odp1.c.sig"]);
      expect(statuses.at(-1)).toBe("streaming");
      expect(ended).toEqual([]);
      expect(FakeSocket.all.map((socket) => socket.readyState)).toEqual([3, 3, 1]);
    });

    it("reports the device as offline once, even if the last relay is down", () => {
      const { core, connection, ended } = company();
      connection.start();
      found();
      answer(1);
      last().drop();
      last().drop();
      expect(urls()).toBe("abc");
      expect(core.failures.map((failure) => failure.message)).toEqual([offline]);
      expect(ended).toEqual([offline]);
    });

    it("moves on from a relay that never answers, or hangs up instead", () => {
      const { core, connection, ended } = company();
      connection.start();
      found();
      vi.advanceTimersByTime(RELAY_ANSWER_MS);
      expect(urls()).toBe("ab");
      last().open();
      vi.advanceTimersByTime(RELAY_ANSWER_MS);
      expect(urls()).toBe("abc");
      last().open();
      last().drop();
      expect(core.failures.map((failure) => failure.message)).toEqual(["could not reach the relay at wss://c.example/ws"]);
      expect(ended).toHaveLength(1);
      vi.advanceTimersByTime(RELAY_ANSWER_MS * 5);
      expect(FakeSocket.all).toHaveLength(3);
    });

    it("does not try other relays after any other refusal", () => {
      const { connection, ended } = company();
      connection.start();
      found();
      answer(3);
      expect(urls()).toBe("a");
      expect(ended).toEqual(["pass refused"]);
    });

    it("looks for the best relay again when it reconnects", () => {
      const { core, connection } = company();
      core.decide = () => ({ retry: true, delayMs: 500, message: "" });
      connection.start();
      found([[0xf0], [0xf2, 10], [0xf0]]);
      answer(2);
      // Long sessions are not cut off by the answer limit.
      vi.advanceTimersByTime(RELAY_ANSWER_MS * 2);
      last().drop();
      vi.advanceTimersByTime(500);
      found([[0xf0], [0xf0], [0xf2, 10]]);
      expect(urls()).toBe("bc");
      answer(1);
      answer(1);
      answer(1);
      // A whole round failed: wait before the next.
      expect(urls()).toBe("bcab");
      expect(core.failures).toHaveLength(2);
      vi.advanceTimersByTime(500);
      found();
      expect(urls()).toBe("bcaba");
    });

    it("uses the relay with the shortest way to the device, then the next", () => {
      const { connection, advance } = company();
      connection.start();
      const asked = FakeSocket.all.splice(0);
      expect(asked.map((socket) => socket.url)).toEqual(relays.map((relay) => relay.url));
      // "a" is closest to this browser and "c" to the device, but "b" is best overall.
      for (const socket of asked) socket.open();
      expect(new TextDecoder().decode(new Uint8Array(asked[1].sent[0]))).toBe("find 123456789 odp1.b.sig");
      advance(5);
      asked[0].message([0xf2, 250]);
      advance(75);
      asked[1].message([0xf2, 80]);
      expect(FakeSocket.all).toHaveLength(0);
      advance(170);
      asked[2].message([0xf2, 5]);
      expect(asked.map((socket) => socket.readyState)).toEqual([3, 3, 3]);
      answer(1);
      answer(1);
      answer(2);
      expect(urls()).toBe("bac");
    });

    it("waits only briefly for the other relays, and prefers measured ones", () => {
      const { connection } = company();
      connection.start();
      const asked = FakeSocket.all.splice(0);
      asked[0].open();
      asked[0].message([0xf1]);
      asked[2].open();
      asked[2].message([0xf2, 20]);
      vi.advanceTimersByTime(299);
      expect(FakeSocket.all).toHaveLength(0);
      vi.advanceTimersByTime(1);
      expect(urls()).toBe("c");
      answer(1);
      expect(urls()).toBe("ca");
    });

    it("stops asking when the user leaves", () => {
      const { connection } = company();
      connection.start();
      const asked = FakeSocket.all.splice(0);
      connection.disconnect();
      expect(asked.every((socket) => socket.readyState === 3)).toBe(true);
      vi.advanceTimersByTime(RELAY_ANSWER_MS);
      expect(FakeSocket.all).toHaveLength(0);
    });
  });

  it("rejects a bad ID before opening a socket", () => {
    const { connection, ended } = setup(new FakeCore(), { target: "12" });
    connection.start();
    expect(FakeSocket.all).toHaveLength(0);
    expect(ended).toEqual(["target ID must be 9 digits"]);
  });
});

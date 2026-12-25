// @vitest-environment jsdom
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "./App";
import type { CompanyLink } from "./lib/company";
import { FakeCore, FakeSocket } from "./lib/fakes";
import { DEFAULT_RELAY } from "./lib/settings";

// jsdom has no canvas or WebCodecs; the session screen's decoder is not under test.
vi.mock("../../viewer/src/lib/decode", () => ({ makeDecoder: () => ({ push: vi.fn(), close: vi.fn() }), supportsHevcDecode: () => Promise.resolve(false) }));

function fill(id: string, password: string) {
  fireEvent.change(screen.getByLabelText("Device ID"), { target: { value: id } });
  fireEvent.change(screen.getByLabelText("Password"), { target: { value: password } });
  fireEvent.click(screen.getByRole("button", { name: "Connect" }));
}

beforeEach(() => {
  FakeSocket.all = [];
  localStorage.clear();
});
afterEach(cleanup);

describe("App", () => {
  it("checks the form before connecting", () => {
    const loadCore = vi.fn();
    render(<App loadCore={loadCore} unsupported={null} />);
    fill("123", "pw");
    expect(screen.getByRole("alert").textContent).toBe("Enter the 9-digit ID.");
    expect(screen.queryByLabelText("Two-factor code")).toBeNull();
    expect(loadCore).not.toHaveBeenCalled();
  });

  it("runs a session and shows why it ended", async () => {
    const core = new FakeCore();
    core.setup = (viewer) => {
      viewer.onReceive = ([first]) => first === 1 ? [{ kind: "authenticated" }] : [{ kind: "ended", text: "session rejected by host: denied" }];
    };
    core.decide = () => ({ retry: false, delayMs: 0, message: "The host declined the connection request." });
    render(<App loadCore={async () => core} openSocket={(url) => new FakeSocket(url)} unsupported={null} />);
    await act(async () => fill("123-456-789", "secret"));
    expect(core.viewers[0].password).toBe("secret");
    expect(core.viewers[0].authCode).toBe("");
    const socket = FakeSocket.all[0];
    act(() => socket.open());
    act(() => socket.message([1]));
    expect(screen.getByText(/to accept/).textContent).toContain("123 456 789");
    act(() => socket.message([2]));
    expect(screen.getByRole("alert").textContent).toBe("The host declined the connection request.");
  });

  it("prompts for a 2FA code and reconnects with it", async () => {
    const core = new FakeCore();
    core.setup = (viewer) => {
      viewer.onReceive = () => [{ kind: "ended", text: "session rejected by host: 2fa_required" }];
    };
    render(<App loadCore={async () => core} openSocket={(url) => new FakeSocket(url)} unsupported={null} />);
    await act(async () => fill("123456789", "secret"));
    act(() => FakeSocket.all[0].open());
    act(() => FakeSocket.all[0].message([1]));
    const dialog = await screen.findByRole("dialog", { name: "Enter your 2FA code" });
    expect(dialog.textContent).toContain("Enter the current 6-digit code");
    fireEvent.change(screen.getByLabelText("Two-factor code"), { target: { value: "123456" } });
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Submit" })));
    expect(core.viewers[1].authCode).toBe("123456");
    expect(screen.queryByRole("dialog", { name: "Enter your 2FA code" })).toBeNull();
  });

  it("disconnects from the toolbar", async () => {
    const core = new FakeCore();
    render(<App loadCore={async () => core} openSocket={(url) => new FakeSocket(url)} unsupported={null} />);
    await act(async () => fill("123456789", "pw"));
    act(() => FakeSocket.all[0].open());
    fireEvent.click(screen.getByRole("button", { name: "Disconnect" }));
    expect(FakeSocket.all[0].sent.at(-1)).toEqual([0x01, 0xbb]);
    expect(screen.getByRole("button", { name: "Connect" })).toBeTruthy();
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("blocks browsers without WebCodecs", () => {
    render(<App loadCore={vi.fn()} unsupported="no WebCodecs here" />);
    expect(screen.getByRole("alert").textContent).toBe("no WebCodecs here");
    expect((screen.getByRole("button", { name: "Connect" }) as HTMLButtonElement).disabled).toBe(true);
  });
});

describe("App opened from a company link", () => {
  const link: CompanyLink = {
    target: "987654321", name: "Front desk", viewerId: "123456789",
    relays: [{ url: "wss://eu.example.com/ws", pass: "odp1.a.b" }, { url: "wss://us.example.com:8443/ws", pass: "odp1.c.d" }],
  };
  const offline = "That device is offline or already in a session.";

  function open(core: FakeCore, shown: CompanyLink | "invalid" | null = link) {
    return render(<App loadCore={async () => core} openSocket={(url) => new FakeSocket(url)} unsupported={null} link={shown} />);
  }
  const submit = (password: string) => act(async () => {
    fireEvent.change(screen.getByLabelText("Password"), { target: { value: password } });
    fireEvent.click(screen.getByRole("button", { name: "Connect" }));
  });
  /** Both relays say they don't have the device, so they are tried in the link's order. */
  const askedFirst = () => act(() => {
    for (const socket of FakeSocket.all.splice(0)) { socket.open(); socket.message([0xf0]); }
  });
  const fragment = (value: string) => {
    history.replaceState(null, "", value);
    act(() => void window.dispatchEvent(new HashChangeEvent("hashchange")));
  };

  it("shows what the link chose and waits for the password", async () => {
    const loadCore = vi.fn();
    render(<App loadCore={loadCore} openSocket={(url) => new FakeSocket(url)} unsupported={null} link={link} />);
    const page = document.body.textContent!;
    for (const text of ["987 654 321", "Front desk", "Not verified", "eu.example.com", "us.example.com:8443", "5 minutes", "123 456 789"]) expect(page).toContain(text);
    expect(page).not.toContain("odp1");
    expect(screen.queryByLabelText("Relay URL")).toBeNull();
    await submit("");
    expect(screen.getByRole("alert").textContent).toBe("Enter the device's password.");
    expect(loadCore).not.toHaveBeenCalled();
    expect(FakeSocket.all).toEqual([]);
  });

  it("uses the link's relays, ID and passes without saving any of them", async () => {
    localStorage.setItem("opendesk.viewerId", "555555555");
    localStorage.setItem("opendesk.relay", "wss://mine.example/ws");
    const core = new FakeCore();
    core.setup = (viewer) => { viewer.onReceive = () => [{ kind: "ended", text: offline }]; };
    open(core);
    await submit("secret");
    askedFirst();
    expect(core.viewers[0].password).toBe("secret");
    for (const index of [0, 1]) act(() => { FakeSocket.all[index].open(); FakeSocket.all[index].message([1]); });
    expect(FakeSocket.all.map((socket) => [socket.url, new TextDecoder().decode(new Uint8Array(socket.sent[0]))])).toEqual([
      ["wss://eu.example.com/ws", "connect 987654321 123456789 odp1.a.b"],
      ["wss://us.example.com:8443/ws", "connect 987654321 123456789 odp1.c.d"],
    ]);
    // Back on the same page, with the reason.
    expect(screen.getByRole("alert").textContent).toBe(offline);
    expect({ ...localStorage }).toEqual({ "opendesk.viewerId": "555555555", "opendesk.relay": "wss://mine.example/ws" });

    // Leaving it brings back the person's own settings.
    fireEvent.click(screen.getByRole("button", { name: "Connect to another device" }));
    expect((screen.getByLabelText("Relay URL") as HTMLInputElement).value).toBe("wss://mine.example/ws");
    expect((screen.getByLabelText("Device ID") as HTMLInputElement).value).toBe("");
    expect(document.body.textContent).toContain("555 555 555");
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("keeps the link for a two-factor retry", async () => {
    const core = new FakeCore();
    core.setup = (viewer) => { viewer.onReceive = () => [{ kind: "ended", text: "session rejected by host: 2fa_required" }]; };
    open(core);
    await submit("secret");
    askedFirst();
    act(() => { FakeSocket.all[0].open(); FakeSocket.all[0].message([1]); });
    FakeSocket.all = [];
    fireEvent.change(await screen.findByLabelText("Two-factor code"), { target: { value: "123456" } });
    await act(async () => fireEvent.click(screen.getByRole("button", { name: "Submit" })));
    askedFirst();
    act(() => FakeSocket.all[0].open());
    expect(new TextDecoder().decode(new Uint8Array(FakeSocket.all[0].sent[0]))).toBe("connect 987654321 123456789 odp1.a.b");
    expect(core.viewers[1].authCode).toBe("123456");
  });

  it("says so when the link can't be used, and works as usual otherwise", async () => {
    const core = new FakeCore();
    open(core, "invalid");
    expect(screen.getByRole("alert").textContent).toBe("This link can't be used. Open the device from your company's console again.");
    await act(async () => fill("123456789", "pw"));
    expect(FakeSocket.all[0].url).toBe(DEFAULT_RELAY);
    act(() => FakeSocket.all[0].open());
    expect(new TextDecoder().decode(new Uint8Array(FakeSocket.all[0].sent[0]))).toMatch(/^connect 123456789 \d{9}$/);
  });

  it("notices a link opened while the page is already there", () => {
    open(new FakeCore(), null);
    const encoded = btoa(JSON.stringify({ v: 1, target: "111222333", name: "Till", viewer_id: "123456789", relays: link.relays })).replace(/=+$/, "");
    fragment(`/#company=${encoded}`);
    expect(location.hash).toBe("");
    expect(document.body.textContent).toContain("111 222 333");
    expect(FakeSocket.all).toEqual([]);
    fragment("/#other");
    expect(document.body.textContent).toContain("111 222 333");
  });
});

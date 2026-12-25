// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import * as api from "../lib/api";
import { NotifyContext } from "../lib/notify";
import Company, { CompanyDevices, describePolicy } from "./Company";

vi.mock("../lib/api", async () => {
  const actual = await vi.importActual<typeof import("../lib/api")>("../lib/api");
  return { ...actual, getCompanyStatus: vi.fn(), suggestedDeviceName: vi.fn(() => Promise.resolve("Bens-Mac")), joinCompany: vi.fn(), syncCompanyNow: vi.fn(), leaveCompany: vi.fn() };
});

const out: api.CompanyStatus = { joined: false, org_name: "", console_url: "", device_name: "", group: "", plan_active: true, last_sync_at: null, error: null, needs_rejoin: false, can_leave: false, unreachable: null, policy: null, relays: [], allowed_viewers: [], directory: [], unsent_events: 0, relays_online: [], saved_passwords: [] };
const policy: api.CompanyPolicy = { viewers: "anyone", skip_prompt: false, allow_control: null, allow_files: null, allow_clipboard: null, allow_audio: null, allow_forwarding: null, record_sessions: null, idle_timeout_minutes: null, allowed_hours: null, prevent_leave: false };
const joined: api.CompanyStatus = { ...out, joined: true, org_name: "Acme", console_url: "https://console.example.com", device_name: "Desk", can_leave: true, last_sync_at: 1, policy };

describe("Company", () => {
  afterEach(() => { cleanup(); vi.clearAllMocks(); });

  it("says what the company gets before joining, then joins", async () => {
    vi.mocked(api.joinCompany).mockRejectedValueOnce("That enrollment code isn't valid.").mockResolvedValueOnce(joined);
    const onStatus = vi.fn();
    render(<Company status={out} onStatus={onStatus} />);
    expect(screen.getByText("What the company will see")).toBeTruthy();
    expect(screen.getByText("What the company can set")).toBeTruthy();
    expect(screen.getByText(/never gets your screen, passwords, file contents/)).toBeTruthy();
    await waitFor(() => expect((screen.getByLabelText("Device name") as HTMLInputElement).value).toBe("Bens-Mac"));
    fireEvent.click(screen.getByRole("button", { name: "Join company" }));
    expect(screen.getByRole("alert").textContent).toMatch(/console address/);
    expect(api.joinCompany).not.toHaveBeenCalled();
    fireEvent.change(screen.getByLabelText("Console address"), { target: { value: " https://console.example.com " } });
    fireEvent.change(screen.getByLabelText("Enrollment code"), { target: { value: "ABCD" } });
    fireEvent.click(screen.getByRole("button", { name: "Join company" }));
    await waitFor(() => expect(screen.getByRole("alert").textContent).toMatch(/isn't valid/));
    fireEvent.click(screen.getByRole("button", { name: "Join company" }));
    await waitFor(() => expect(onStatus).toHaveBeenCalledWith(joined));
    expect(api.joinCompany).toHaveBeenLastCalledWith("https://console.example.com", "ABCD", "Bens-Mac");
  });

  it("asks before leaving and passes on what is left to do", async () => {
    vi.mocked(api.leaveCompany).mockResolvedValue("Ask your administrator to remove it there.");
    vi.mocked(api.getCompanyStatus).mockResolvedValue(out);
    const onStatus = vi.fn();
    const notify = vi.fn();
    render(<NotifyContext.Provider value={notify}><Company status={joined} onStatus={onStatus} /></NotifyContext.Provider>);
    fireEvent.click(screen.getByRole("button", { name: "Leave company" }));
    expect(api.leaveCompany).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Leave" }));
    await waitFor(() => expect(onStatus).toHaveBeenCalledWith(out));
    expect(notify).toHaveBeenCalledWith("Ask your administrator to remove it there.", "info");
  });

  it("has no way out when the company forbids leaving", () => {
    render(<Company status={{ ...joined, can_leave: false, policy: { ...policy, prevent_leave: true } }} onStatus={vi.fn()} />);
    expect(screen.queryByRole("button", { name: "Leave company" })).toBeNull();
    expect(screen.getByText(/has turned off leaving from this app/)).toBeTruthy();
  });

  it("shows sync problems, and a new code field only when the sign-in is lost", () => {
    const { rerender } = render(<Company status={{ ...joined, error: "Couldn't reach the console." }} onStatus={vi.fn()} />);
    expect(screen.getByRole("status").textContent).toBe("Couldn't reach the console. The last settings stay in force.");
    expect(screen.queryByLabelText("Enrollment code")).toBeNull();
    rerender(<Company status={{ ...joined, policy: null, last_sync_at: null, needs_rejoin: true, unreachable: "It refuses incoming connections." }} onStatus={vi.fn()} />);
    expect(screen.getByRole("alert").textContent).toMatch(/refuses incoming/);
    expect((screen.getByLabelText("Console address") as HTMLInputElement).value).toBe("https://console.example.com");
  });

  it("shows the relays this device can be reached on", () => {
    const relays = [{ url: "wss://eu", region: "Frankfurt" }, { url: "wss://hk", region: "Hong Kong" }, { url: "wss://us", region: "" }];
    const { rerender } = render(<Company status={{ ...joined, relays, relays_online: ["wss://eu", "wss://us"] }} onStatus={vi.fn()} />);
    expect(screen.getByText("Relays").nextElementSibling?.textContent).toBe("Frankfurt, wss://us");
    rerender(<Company status={{ ...joined, relays, relays_online: ["wss://hk"] }} onStatus={vi.fn()} />);
    expect(screen.getByText("Relay").nextElementSibling?.textContent).toBe("Hong Kong");
    rerender(<Company status={{ ...joined, relays, relays_online: [] }} onStatus={vi.fn()} />);
    expect(screen.queryByText("Relay")).toBeNull();
  });

  it("describes each managed setting and nothing else", () => {
    expect(describePolicy(joined)).toEqual([]);
    const lines = describePolicy({ ...joined, relays: [{ url: "wss://eu", region: "Frankfurt" }], policy: { ...policy, viewers: "company", skip_prompt: true, allow_control: true, allow_files: false, allow_forwarding: false, record_sessions: false, idle_timeout_minutes: 0, allowed_hours: { enabled: true, rules: [{ days: [0], start: 540, end: 1020 }] }, prevent_leave: true } });
    expect(lines).toEqual([
      "Only the company's own devices may connect.",
      "Its devices connect without asking you. They still need the password.",
      "Always off for viewers: File transfer, Port forwarding.",
      "Incoming sessions are not recorded.",
      "Unused sessions are never disconnected.",
      "Connections only at set hours: Mon, 09:00 to 17:00.",
      "Relays: Frankfurt.",
      "Leaving from this app is turned off.",
    ]);
  });
});

describe("CompanyDevices", () => {
  afterEach(cleanup);
  const devices: api.CompanyDevice[] = [
    { peer_id: "111222333", name: "Warehouse", group: "Shops", os: "linux", online: false },
    { peer_id: "444555666", name: "Office", group: "HQ", os: "macos", online: true },
  ];

  it("puts online devices first and searches name, group and ID", () => {
    const onConnect = vi.fn();
    render(<CompanyDevices org="Acme" devices={devices} busy={false} onConnect={onConnect} />);
    const names = () => screen.queryAllByRole("button").map((button) => button.getAttribute("aria-label"));
    expect(names()).toEqual(["Connect to Office", "Connect to Warehouse"]);
    expect(screen.getByText("Online · HQ · macOS")).toBeTruthy();
    const search = screen.getByLabelText("Search company devices");
    fireEvent.change(search, { target: { value: "shops" } });
    expect(names()).toEqual(["Connect to Warehouse"]);
    fireEvent.change(search, { target: { value: "444 555" } });
    expect(names()).toEqual(["Connect to Office"]);
    fireEvent.change(search, { target: { value: "nothing" } });
    expect(screen.getByRole("status").textContent).toMatch(/No devices match/);
    fireEvent.change(search, { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "Connect to Warehouse" }));
    expect(onConnect).toHaveBeenCalledWith(devices[0]);
  });

  it("can forget a saved password", () => {
    const onForget = vi.fn();
    render(<CompanyDevices org="Acme" devices={devices} busy={false} onConnect={vi.fn()} savedPasswords={["444555666"]} onForget={onForget} />);
    expect(screen.queryByRole("button", { name: "Forget the saved password for Warehouse" })).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Forget the saved password for Office" }));
    expect(onForget).toHaveBeenCalledWith(devices[1]);
  });

  it("draws a capped number of rows", () => {
    const many = Array.from({ length: 150 }, (_, index) => ({ ...devices[0], peer_id: String(100000000 + index), name: `Device ${index}` }));
    render(<CompanyDevices org="Acme" devices={many} busy={false} onConnect={vi.fn()} />);
    expect(screen.getAllByRole("button")).toHaveLength(100);
    expect(screen.getByText(/Showing 100 of 150/)).toBeTruthy();
  });
});

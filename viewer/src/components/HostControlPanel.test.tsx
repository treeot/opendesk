// @vitest-environment jsdom
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import * as api from "../lib/api";
import HostControlPanel from "./HostControlPanel";

vi.mock("../lib/api", async () => {
  const actual = await vi.importActual<typeof import("../lib/api")>("../lib/api");
  return { ...actual, getViewerPermissions: vi.fn(), onViewerPermissions: vi.fn(() => Promise.resolve(() => {})), onActivity: vi.fn(() => Promise.resolve(() => {})) };
});

afterEach(cleanup);

it("locks the permissions the company keeps off, live", async () => {
  const all = { control: true, files: true, clipboard: true, audio: true, forwarding: false };
  vi.mocked(api.getViewerPermissions).mockResolvedValue({ ...all, files: false, locked: ["files"], managed_by: "Acme" });
  render(<HostControlPanel remoteId="123456789" onDisconnect={vi.fn()} chatOpen={false} onChatToggle={vi.fn()} chatUnread={0} />);
  const box = (name: string) => screen.getByLabelText(name) as HTMLInputElement;
  await waitFor(() => expect(box("File transfer").disabled).toBe(true));
  expect(box("File transfer").checked).toBe(false);
  expect(box("Keyboard & mouse").disabled).toBe(false);
  expect(screen.getByText("Managed by Acme")).toBeTruthy();
  act(() => vi.mocked(api.onViewerPermissions).mock.calls[0][0](all));
  expect(box("File transfer").disabled).toBe(false);
  expect(screen.queryByText("Managed by Acme")).toBeNull();
});

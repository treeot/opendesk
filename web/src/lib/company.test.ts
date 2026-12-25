// @vitest-environment jsdom
import { beforeEach, describe, expect, it } from "vitest";
import { parseCompanyLink, takeCompanyLink } from "./company";

const relay = { url: "wss://eu.example.com/ws", pass: "odp1.eyJ4Ijox-_fQ.c2ln" };
const good = { v: 1, target: "987654321", name: "Front desk", viewer_id: "123456789", relays: [relay] };

function encode(value: unknown): string {
  const bytes = new TextEncoder().encode(typeof value === "string" ? value : JSON.stringify(value));
  return btoa(Array.from(bytes, (byte) => String.fromCharCode(byte)).join("")).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}
const parse = (changes: object) => parseCompanyLink(encode({ ...good, ...changes }));

beforeEach(() => {
  localStorage.clear();
  history.replaceState(null, "", "/");
});

describe("company links", () => {
  it("reads a link and ignores fields it doesn't know", () => {
    const expected = { target: "987654321", name: "Front desk", viewerId: "123456789", relays: [relay] };
    expect(parse({})).toEqual(expected);
    expect(parse({ newer: true, relays: [{ ...relay, region: "x" }] })).toEqual(expected);
    // Every length, so every number of missing padding characters.
    for (const name of ["Büro", "a", "ab", "abc", "abcd"]) expect(parse({ name })?.name).toBe(name);
  });

  it("fits the most relays with the longest passes", () => {
    const relays = Array.from({ length: 32 }, () => ({ url: `wss://${"a".repeat(480)}.example/ws`, pass: `odp1.${"a".repeat(900)}.${"b".repeat(118)}` }));
    expect(parse({ relays })?.relays).toHaveLength(32);
    expect(parse({ relays: [...relays, relay] })).toBeNull();
  });

  it.each([
    ["another version", { v: 2 }],
    ["a text version", { v: "1" }],
    ["a short target", { target: "98765432" }],
    ["a numeric target", { target: 987654321 }],
    ["a target with markup", { target: "<b>123456" }],
    ["no viewer ID", { viewer_id: undefined }],
    ["a bad viewer ID", { viewer_id: "123 456 789" }],
    ["no name", { name: undefined }],
    ["a name that isn't text", { name: { toString: "x" } }],
    ["no relays", { relays: [] }],
    ["relays that aren't a list", { relays: { 0: relay, length: 1 } }],
    ["a relay that isn't an object", { relays: [relay, null] }],
    ["an unencrypted relay", { relays: [{ ...relay, url: "ws://eu.example.com/ws" }] }],
    ["a script URL", { relays: [{ ...relay, url: "javascript:alert(1)" }] }],
    ["a relay with a user name", { relays: [{ ...relay, url: "wss://eu.example.com@evil.example/ws" }] }],
    ["a relay with a fragment", { relays: [{ ...relay, url: "wss://eu.example.com/ws#x" }] }],
    ["an endless relay URL", { relays: [{ ...relay, url: `wss://eu.example.com/${"a".repeat(2000)}` }] }],
    ["one bad relay among good ones", { relays: [relay, { ...relay, url: "https://eu.example.com" }] }],
    ["no pass", { relays: [{ url: relay.url }] }],
    ["something else as a pass", { relays: [{ ...relay, pass: "hello" }] }],
    ["an endless pass", { relays: [{ ...relay, pass: `odp1.${"a".repeat(1020)}.b` }] }],
  ])("refuses %s", (_, changes) => expect(parse(changes)).toBeNull());

  it("refuses anything that isn't base64url JSON", () => {
    for (const bad of ["", "%", "a", `${encode(good)}=`, `${encode(good)}&x=1`, encode("{"), encode("null"), encode("[]"), encode("7"), btoa("\xff\xfe").replace(/=+$/, ""), "a".repeat(200_000)]) {
      expect(parseCompanyLink(bad), bad.slice(0, 40)).toBeNull();
    }
  });

  it("keeps a name to one plain, short line", () => {
    expect(parse({ name: " Front\n\u202edesk\u0000\u2066 " })?.name).toBe("Front desk");
    expect(parse({ name: "\u200b" })?.name).toBe("");
    expect([...parse({ name: "😀".repeat(500) })!.name]).toHaveLength(101);
  });

  it("takes the link out of the address bar and history without storing it", () => {
    history.replaceState({ kept: 1 }, "", `/connect/?a=b#company=${encode(good)}`);
    const entries = history.length;
    expect(takeCompanyLink()).toMatchObject({ target: "987654321" });
    expect(location.href).toMatch(/\/connect\/\?a=b$/);
    expect(history.length).toBe(entries);
    expect(history.state).toEqual({ kept: 1 });
    expect(localStorage.length + sessionStorage.length).toBe(0);
    expect(takeCompanyLink()).toBeNull();
  });

  it("removes a broken link too, and leaves other fragments alone", () => {
    history.replaceState(null, "", "/#company=broken!");
    expect(takeCompanyLink()).toBe("invalid");
    expect(location.hash).toBe("");
    history.replaceState(null, "", "/#section");
    expect(takeCompanyLink()).toBeNull();
    expect(location.hash).toBe("#section");
  });
});

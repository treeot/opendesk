/**
 * Links from a company's console: `#company=<base64url JSON>` names a device
 * and the company's relays, with a short-lived pass for each. Anyone can
 * write such a link, so nothing in it is trusted beyond its shape, and it is
 * never stored.
 */
import type { RelayOption } from "./connection";
import { relayUrlError } from "./settings";

export interface CompanyLink {
  target: string;
  /** What the link calls the device. A claim, not a fact. */
  name: string;
  /** The ID the passes were issued for. */
  viewerId: string;
  relays: (RelayOption & { pass: string })[];
}

/** "invalid" for a link that names this feature but can't be used. */
export type TakenLink = CompanyLink | "invalid";

export const INVALID_LINK = "This link can't be used. Open the device from your company's console again.";

const PREFIX = "#company=";
const MAX_RELAYS = 32;
/** As in crates/protocol/src/pass.rs. */
const MAX_PASS = 1024;
const MAX_URL = 2000;
const MAX_NAME = 100;
/** Room for the most relays with the longest passes and URLs. */
const MAX_LINK = 140_000;

/** Removes a company link from the address bar and this history entry, and returns it. */
export function takeCompanyLink(page: Pick<Window, "location" | "history"> = window): TakenLink | null {
  const { hash, pathname, search } = page.location;
  if (!hash.startsWith(PREFIX)) return null;
  page.history.replaceState(page.history.state, "", pathname + search);
  return parseCompanyLink(hash.slice(PREFIX.length)) ?? "invalid";
}

export function parseCompanyLink(encoded: string): CompanyLink | null {
  if (encoded.length > MAX_LINK || !/^[\w-]+$/.test(encoded)) return null;
  let value: unknown;
  try {
    const bytes = Uint8Array.from(atob(encoded.replace(/-/g, "+").replace(/_/g, "/")), (char) => char.charCodeAt(0));
    value = JSON.parse(new TextDecoder("utf-8", { fatal: true }).decode(bytes));
  } catch {
    return null;
  }
  if (typeof value !== "object" || value === null) return null;
  const { v, target, name, viewer_id: viewerId, relays } = value as Record<string, unknown>;
  if (v !== 1 || !isId(target) || !isId(viewerId) || typeof name !== "string") return null;
  if (!Array.isArray(relays) || relays.length < 1 || relays.length > MAX_RELAYS) return null;
  const checked = relays.map(parseRelay);
  if (!checked.every((relay) => relay !== null)) return null;
  return { target, name: cleanName(name), viewerId, relays: checked };
}

function isId(value: unknown): value is string {
  return typeof value === "string" && /^\d{9}$/.test(value);
}

function parseRelay(value: unknown): CompanyLink["relays"][number] | null {
  if (typeof value !== "object" || value === null) return null;
  const { url, pass } = value as Record<string, unknown>;
  if (typeof url !== "string" || url.length > MAX_URL || relayUrlError(url) !== null) return null;
  const { username, password, hash } = new URL(url);
  if (username || password || hash) return null;
  if (typeof pass !== "string" || pass.length > MAX_PASS || !/^odp1\.[\w-]+\.[\w-]+$/.test(pass)) return null;
  return { url, pass };
}

/** One short line, without characters that could rearrange or hide the text around it. */
function cleanName(name: string): string {
  const characters = [...name.replace(/[\p{Cc}\p{Cf}\p{Zl}\p{Zp}]+/gu, " ").trim()];
  return characters.length > MAX_NAME ? `${characters.slice(0, MAX_NAME).join("")}…` : characters.join("");
}

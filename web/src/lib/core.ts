import init, { afterFailure, connectFrame, findFrame, found, peerUnavailable, rejectionCode, Viewer } from "../wasm/web_core.js";
import type { Core } from "./types";

let ready: Promise<Core> | undefined;

/** Loads the wasm module once. */
export function loadCore(): Promise<Core> {
  ready ??= init().then(() => ({
    createViewer: (password: string, authCode: string) => new Viewer(password, authCode),
    connectFrame,
    findFrame,
    found: (answer: Uint8Array, target: string) => found(answer, target) ?? undefined,
    afterFailure,
    peerUnavailable,
    rejectionCode: (error: string) => rejectionCode(error) ?? undefined,
  }));
  return ready;
}

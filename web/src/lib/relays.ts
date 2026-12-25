/**
 * Which of a company's relays to use. The device waits on all of them, and
 * each knows its round trip to the device; adding this browser's own gives the
 * whole way. The relay closest to one end can be far from the other. Mirrors
 * crates/host-core/src/best_relay.rs.
 */
import type { Environment, RelayOption, Socket } from "./connection";

/** The longest to wait for a first relay that has the device. */
export const FIND_MS = 4000;
/** How long others may still answer after that: an answer takes about five round trips. */
const ROUND_TRIPS_TO_ANSWER = 6;
const LEAST_WAIT_MS = 300;
const LONGEST_WAIT_MS = 1500;

/** Every index into `relays`, best first; those without the device come last, in list order. Returns a function to stop. */
export function rankRelays(relays: RelayOption[], target: string, env: Required<Environment>, done: (order: number[]) => void): () => void {
  const started = env.now();
  const found: { index: number; ours: number; theirs: number }[] = [];
  const sockets: Socket[] = [];
  let left = relays.length;
  let timer = setTimeout(finish, FIND_MS);

  function stop() {
    clearTimeout(timer);
    for (const socket of sockets) {
      socket.onopen = socket.onmessage = socket.onclose = null;
      if (socket.readyState <= 1) socket.close(1000);
    }
  }
  function finish() {
    stop();
    // Unmeasured ones have an infinite total, so they compare by our side alone.
    found.sort((a, b) => {
      const [first, second] = [a.ours + a.theirs, b.ours + b.theirs];
      return first === second ? a.ours - b.ours : first - second;
    });
    const best = found.map(({ index }) => index);
    done([...best, ...relays.map((_, index) => index).filter((index) => !best.includes(index))]);
  }

  relays.forEach(({ url, pass = "" }, index) => {
    let answered = false;
    const answer = (theirs: number | undefined, ours = 0) => {
      if (answered) return;
      answered = true;
      left -= 1;
      if (theirs !== undefined) found.push({ index, ours, theirs });
      if (left === 0) finish();
      else if (found.length > 0) {
        const best = Math.min(...found.map((relay) => relay.ours + relay.theirs));
        const wait = Math.min(Math.max(best * ROUND_TRIPS_TO_ANSWER, LEAST_WAIT_MS), LONGEST_WAIT_MS);
        clearTimeout(timer);
        timer = setTimeout(finish, Math.max(0, started + wait - env.now()));
      }
    };
    let socket: Socket;
    try {
      socket = env.openSocket(url);
    } catch {
      // Not from inside this loop: `left` must count every relay first.
      queueMicrotask(() => answer(undefined));
      return;
    }
    sockets.push(socket);
    socket.binaryType = "arraybuffer";
    let asked = 0;
    socket.onopen = () => {
      asked = env.now();
      socket.send(env.core.findFrame(target, pass) as Uint8Array<ArrayBuffer>);
    };
    socket.onmessage = ({ data }) => {
      if (data instanceof ArrayBuffer) answer(env.core.found(new Uint8Array(data), target), env.now() - asked);
    };
    socket.onerror = () => {};
    socket.onclose = () => answer(undefined);
  });
  return stop;
}

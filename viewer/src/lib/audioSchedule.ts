/** Lead (seconds) kept ahead of the clock to absorb jitter. */
export const TARGET_LEAD = 0.03;
/** More lead than this is latency that has crept in; drop back to the target. */
export const MAX_LEAD = 0.08;

/**
 * When the next audio buffer should start. Resyncs to now + TARGET_LEAD when
 * playback fell behind (a gap, or silence the host didn't send) or ran too
 * far ahead, so delay never builds up.
 */
export function nextStart(playHead: number, now: number): number {
  return playHead < now || playHead - now > MAX_LEAD ? now + TARGET_LEAD : playHead;
}

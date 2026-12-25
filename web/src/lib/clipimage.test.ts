import { describe, expect, it } from "vitest";
import { contentKey, MAX_CLIPBOARD_PNG, nextScale } from "./clipimage";

describe("clipboard images", () => {
  it("keys equal bytes the same and different bytes apart", () => {
    expect(contentKey(new Uint8Array([1, 2, 3]))).toBe(contentKey(new Uint8Array([1, 2, 3])));
    expect(contentKey(new Uint8Array([1, 2, 3]))).not.toBe(contentKey(new Uint8Array([1, 2, 4])));
    expect(contentKey(new Uint8Array([0]))).not.toBe(contentKey(new Uint8Array([0, 0])));
  });

  it("fits under the host's 256 KiB data frame and always shrinks", () => {
    expect(MAX_CLIPBOARD_PNG + 24 + 1024).toBeLessThanOrEqual(256 * 1024);
    expect(nextScale(MAX_CLIPBOARD_PNG * 4)).toBeCloseTo(0.45);
    expect(nextScale(MAX_CLIPBOARD_PNG + 1)).toBeCloseTo(0.9);
    expect(nextScale(MAX_CLIPBOARD_PNG / 2)).toBe(0.9);
  });
});

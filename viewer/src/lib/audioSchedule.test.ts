import { describe, expect, it } from "vitest";
import { MAX_LEAD, nextStart, TARGET_LEAD } from "./audioSchedule";

describe("audio scheduling", () => {
  it("keeps a steady lead and resyncs when behind or too far ahead", () => {
    expect(nextStart(10.05, 10)).toBe(10.05);
    expect(nextStart(9.9, 10)).toBe(10 + TARGET_LEAD);
    expect(nextStart(10 + MAX_LEAD + 0.01, 10)).toBe(10 + TARGET_LEAD);
  });
});

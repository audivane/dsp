import { describe, expect, it } from "vitest";
import { clipMarks } from "./volumeSettings";

describe("clipMarks", () => {
  it("marks the amp's clip point on the volume, informational only", () => {
    const marks = clipMarks({ amp_clip_db: -7.25 });
    expect(marks).toHaveLength(1);
    expect(marks?.[0].db).toBe(-7.25);
    expect(marks?.[0].title).toMatch(/^The amp clips above here/);
  });

  it("shows nothing without a measured clip point", () => {
    expect(clipMarks({})).toBeUndefined();
    expect(clipMarks(null)).toBeUndefined();
  });
});

import { expect, it } from "vitest";
import type { UpsamplerConfig } from "../../api/types";
import { recommendedUpsampler } from "./upsamplerRecommended";

it("builds the Recommended payload: the preset at a max-rate target, no custom design", () => {
  const cur: UpsamplerConfig = { target: { ratio: 4 }, preset: "gaussian_long", design: null };
  const rec = recommendedUpsampler(cur);
  expect(rec.preset).toBe("recommended");
  expect(rec.design).toBeNull();
  const target = rec.target as { max_rate?: number };
  expect(target.max_rate).toBeGreaterThan(0);
  expect(recommendedUpsampler({ ...cur, target: "off" }).target).toBe("off");
  // The input is not changed.
  expect(cur.preset).toBe("gaussian_long");
});


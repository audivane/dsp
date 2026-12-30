// The "Default rate" select under the rate chips (compact and medium
// layouts), the touch way to what a chip's right-click menu does.

import type { RateChip } from "../../lib/device/rates";

export interface DefaultRateChoice {
  rate: number;
  /** The device does not play it, or a device that also plays cannot run it. */
  blocked: boolean;
}

/** The rates the select offers (the allowed ones, in chip order) and the one it shows (null: the default is not allowed). */
export function defaultRateChoices(chips: readonly RateChip[]): { value: number | null; options: DefaultRateChoice[] } {
  const options = chips.filter((c) => c.enabled).map((c) => ({ rate: c.rate, blocked: c.unsupported || c.followersBlocked.length > 0 }));
  const value = chips.find((c) => c.isDefault)?.rate ?? null;
  return { value, options };
}

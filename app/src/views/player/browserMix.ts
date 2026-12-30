import type { PlayerStems, StemTier } from "../../api/engine/player-stems";
import { layoutStems } from "../../lib/stems";

export const sources = layoutStems("six");
export const neutralMix = sources.map(() => ({ gain: 0, muted: false, soloed: false }));
export type Channel = typeof neutralMix[number];

export function playerMix(tier: StemTier, channels: Channel[]): PlayerStems {
  const solo = channels.some(c => c.soloed);
  const gains = channels.map(c => c.muted || (solo && !c.soloed) ? 0 : 10 ** (c.gain / 20));
  return { tier, gains };
}

export function supportsStemRate(rate: number) {
  return [44100, 48000, 88200, 96000, 176400, 192000, 352800, 384000].includes(rate);
}

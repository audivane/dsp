/** Harmonic order labels and the sign explanations behind them. */

export const ORDINAL = ["2nd", "3rd", "4th", "5th", "6th", "7th", "8th", "9th"];
export const ORDER_TITLE = [
  "An octave up: warmth, the classic triode sound.",
  "An octave and a fifth up: density and edge, the pentode sound.",
  "Two octaves up: more warmth on top of the 2nd.",
  "Two octaves and a major third up: more bite on top of the 3rd.",
  "Two octaves and a fifth up.",
  "Two octaves and a (flat) minor seventh up.",
  "Three octaves up.",
  "Three octaves and a whole tone up.",
];
/** What a negative sign does, per order (docs/control-plane.md). */
export const SIGN_TITLE = (order: number): string => {
  const k = order + 2;
  if (k % 2 === 0) return "Which half-wave this order flattens; flipping it mirrors the curve's asymmetry.";
  return k === 3 || k === 7 ? "Negative (the usual) compresses at low and moderate levels; positive expands." : "Negative expands at low and moderate levels (the opposite of H3 and H7); positive compresses.";
};

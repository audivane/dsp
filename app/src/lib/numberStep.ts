// Step rules for number fields nudged with the mouse wheel or arrow keys.
//
// A field with a fixed `step` moves by it (Shift: `fineStep`, default a tenth
// of it; set it to the field's displayed or stored resolution). A field
// without one steps relative to its value: two significant digits (3000 moves
// by 100, 0.47 by 0.01, 46 by 1), Shift one more digit. The step going down
// is the one that lands on the same grid going up again (1000 down is 990,
// 990 up is 1000), so a nudge and its reverse always cancel. Results snap to
// the step's grid and stay within the field's range.

export interface NudgeRule {
  /** A fixed step (dB fields: 0.5, 0.1). Omitted: relative to the value. */
  step?: number;
  /** The Shift step for a fixed `step` (default a tenth of it). */
  fineStep?: number;
  min?: number;
  max?: number;
  /**
   * Values a whole step walks through in order (common pot values): a step
   * goes to the next one up or down; Shift keeps the relative fine step.
   */
  ladder?: readonly number[];
}

const decimalsOf = (step: number) => Math.max(0, Math.min(12, -Math.floor(Math.log10(step) + 1e-9)));

/** Round `v` to a multiple of `step`, without float noise (0.1 + 0.2 is 0.3). */
export function snap(v: number, step: number): number {
  const n = Math.round(v / step) * step;
  return Number(n.toFixed(decimalsOf(step)));
}

/** The relative step for a value: a power of ten, two significant digits (three when fine). */
export function relativeStep(value: number, dir: 1 | -1, fine = false, rule: NudgeRule = {}): number {
  const a = Math.abs(value);
  if (!(a > 0) || !Number.isFinite(a)) {
    // At zero: a hundredth of the range when there is one, else 1 (0.1 fine).
    const span = rule.min !== undefined && rule.max !== undefined ? rule.max - rule.min : 0;
    const base = span > 0 && Number.isFinite(span) ? 10 ** Math.floor(Math.log10(span / 100)) : 1;
    return fine ? base / 10 : base;
  }
  // Moving towards zero, a value on a decade (1000) takes the finer step of
  // the decade below, so the way back up lands on it again.
  const towardZero = (value > 0 && dir < 0) || (value < 0 && dir > 0);
  const mag = Math.floor(Math.log10(towardZero ? a * (1 - 1e-6) : a) + 1e-9);
  return 10 ** (mag - (fine ? 2 : 1));
}

/** The value after one nudge up (`dir` 1) or down (-1), clamped to the rule's range. */
export function nudge(value: number, dir: 1 | -1, fine: boolean, rule: NudgeRule = {}): number {
  if (rule.ladder?.length && !fine) {
    const tol = Math.abs(value) * 1e-9;
    const next = dir > 0 ? rule.ladder.find((v) => v > value + tol) : [...rule.ladder].reverse().find((v) => v < value - tol);
    return Math.min(rule.max ?? Infinity, Math.max(rule.min ?? -Infinity, next ?? value));
  }
  const fixed = rule.step !== undefined && rule.step > 0 ? rule.step : 0;
  const fineFixed = rule.fineStep !== undefined && rule.fineStep > 0 ? rule.fineStep : fixed / 10;
  const step = fixed > 0 ? (fine ? fineFixed : fixed) : relativeStep(value, dir, fine, rule);
  // Off the grid (a typed 3.14 with step 0.5), the first nudge lands on the grid in its direction.
  const onGrid = Math.abs(snap(value, step) - value) < step * 1e-6;
  let next = onGrid ? snap(value + dir * step, step) : snap(dir > 0 ? Math.ceil(value / step) * step : Math.floor(value / step) * step, step);
  if (rule.min !== undefined && next < rule.min) next = rule.min;
  if (rule.max !== undefined && next > rule.max) next = rule.max;
  return next;
}

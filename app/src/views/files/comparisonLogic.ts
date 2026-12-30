import { analysePassage } from "../../api/music/analysis";
import { computeLevelGains, dbToLinear, linearToDb, measureLevelOffset } from "../../api/music/level";
import { EXPORT_FORMAT, MODE_TEXT, scoreRun, scoreTrial, type BlindExport, type TrialRecord } from "../../lib/ab/abBlind";
import { commitSecret, createSecret, secretToHex, xSequence, type DisplayAnswer } from "../../lib/ab/abx/commitment";

export interface PreparedPair {
  a: Float32Array;
  b: Float32Array;
  labels: [string, string];
  identical: boolean;
  codecOnly: boolean;
  /** Pathless preparation settings from the file renderer. */
  recipe: unknown;
}

export const RATE = 48000;
const ceiling = dbToLinear(-1);

function stereo(data: Float32Array) {
  const left = new Float64Array(data.length / 2);
  const right = new Float64Array(left.length);
  for (let i = 0; i < left.length; i++) {
    left[i] = data[2 * i];
    right[i] = data[2 * i + 1];
    if (!Number.isFinite(left[i]) || !Number.isFinite(right[i])) throw Error("Invalid audio samples.");
  }
  return [left, right];
}

export function prepareComparison(pair: PreparedPair) {
  const { a, b } = pair;
  if (a.length !== b.length || a.length % 2 || !a.length || a.length > RATE * 60) {
    throw Error("Choose equal stereo passages up to 30 seconds long.");
  }
  const left = stereo(a);
  const right = stereo(b);
  const { level, peaks, lag } = analysePassage(left, right, RATE);
  // The absolute gate in the measurement applies only to the first argument.
  if (!level || !measureLevelOffset(right, left, RATE)) {
    throw Error("Choose at least 400 ms of audible material on both sides.");
  }
  const gains = computeLevelGains(level.offset_db, peaks.a, peaks.b);
  if (!(Math.max(gains.peak_a, gains.peak_b) <= ceiling + 1e-9)) {
    throw Error("Insufficient headroom. Reduce the input level.");
  }
  const channels = Array.from({ length: 3 }, () => [new Float32Array(a.length / 2), new Float32Array(a.length / 2)]);
  let peak = 0,
    errorEnergy = 0,
    referenceEnergy = 0;
  for (let i = 0; i < a.length; i++) {
    const c = i % 2;
    const frame = i >> 1;
    if (pair.identical) {
      errorEnergy += (a[i] - b[i]) ** 2;
      referenceEnergy += a[i] ** 2;
    }
    channels[0][c][frame] = a[i] * gains.linear_a;
    channels[1][c][frame] = b[i] * gains.linear_b;
    const delta = channels[0][c][frame] - channels[1][c][frame];
    channels[2][c][frame] = delta;
    peak = Math.max(peak, Math.abs(delta));
  }
  const blocked =
    pair.identical && errorEnergy > 1e-6 * referenceEnergy
      ? "Identical settings produced different audio. Check the processing chain."
      : pair.identical || peak === 0
        ? "The passages match. There is no difference to test."
        : pair.codecOnly && (!lag.ok || lag.polarityInverted)
          ? "Codec alignment check failed. Blind scoring is unavailable."
          : null;
  const maxGain = peak ? Math.min(36, Math.floor(linearToDb(ceiling / peak))) : 0;
  return { channels, maxGain, blocked, evidence: { gains, level, lag, differencePeak: peak } };
}

export type ComparisonAudio = ReturnType<typeof prepareComparison>;

export async function startRun(count: number) {
  const secret = createSecret();
  const commitment = await commitSecret(secret);
  const sequence = await xSequence(secret, count);
  return {
    commitment,
    secret: secretToHex(secret),
    sequence,
    trials: [] as TrialRecord[],
    started: new Date().toISOString(),
    trialStart: performance.now(),
    switches: 0,
  };
}

export type Run = Awaited<ReturnType<typeof startRun>>;

export function answerTrial(run: Run, choice: DisplayAnswer): Run {
  const truth = run.sequence[run.trials.length];
  if (!truth) throw Error("Run already complete.");
  const now = performance.now();
  const trial = {
    index: run.trials.length + 1,
    truth,
    choice,
    ...scoreTrial("abx", truth, choice),
    ms: Math.round(now - run.trialStart),
    switches: run.switches,
  };
  return { ...run, trials: [...run.trials, trial], trialStart: now, switches: 0 };
}

export function finishRun(run: Run, pair: Pick<PreparedPair, "recipe">, audio: ComparisonAudio, reason: string | null) {
  if (!reason && (run.trials.length !== run.sequence.length || audio.blocked)) {
    throw Error("Cannot score this run.");
  }
  return {
    format: EXPORT_FORMAT,
    mode: "abx",
    feedback: "end",
    question: MODE_TEXT.abx.question,
    planned_trials: run.sequence.length,
    outcome: reason ? "abandoned" : "completed",
    abandoned_reason: reason,
    started_at: run.started,
    ended_at: new Date().toISOString(),
    commitment: run.commitment,
    secret: run.secret,
    trials: run.trials,
    result: reason ? null : scoreRun("abx", run.trials),
    side_a: "A",
    side_b: "B",
    level: audio.evidence,
    recipe: pair.recipe,
    sample_rate: RATE,
  } satisfies BlindExport & { recipe: unknown; sample_rate: number };
}

export function comparisonKey(
  event: Pick<KeyboardEvent, "key" | "ctrlKey" | "altKey" | "metaKey" | "repeat" | "isComposing">,
) {
  const key = event.key.toLowerCase();
  if (!["a", "b", "x", "f", "j", " ", "`"].includes(key)) return null;
  if (event.ctrlKey || event.altKey || event.metaKey || event.repeat || event.isComposing) return "ignore";
  return key;
}

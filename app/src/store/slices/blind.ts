// Blind tests (ABX and blind A/B): the run, its trials, scoring, the mask and the export.

import { trialIssue } from "../../lib/ab/liveStages";
import type { AppStore } from "../store";
import type { Status } from "../../api/types";
import { type BlindButton, type BlindChoice, type BlindExport, type BlindPlan, clampTrials, EXPORT_FORMAT, MODE_TEXT, scoreRun, scoreTrial, sideFor, type TrialRecord } from "../../lib/ab/abBlind";
import { abStoppedByOverload } from "../../lib/ab/abCompare";
import { commitSecret, createSecret, secretToHex, xSequence } from "../../lib/ab/abx/commitment";
import { liveHistory } from "../../lib/harmonics/harmonicsLive";
import { blindFingerprint, errorText } from "../shared";
import type { BlindRun } from "../types";

export const blindMethods = {
  setBlind(patch: Partial<BlindRun>) {
    const run = this.state.blindRun;
    if (run) this.set({ blindRun: { ...run, ...patch } });
  },

  /**
   * Start a blind run: draw and commit the hidden sides, set the engine's
   * blind mask (which also stops a level measurement), and wait for the
   * first button. Resolves to an error message, or null.
   */
  async blindStart(plan: BlindPlan, sideA: string, sideB: string): Promise<string | null> {
    const cfg = this.state.config;
    if (!cfg?.ab || this.state.conn !== "up") return "Turn A/B on first.";
    if (this.state.blindRun?.phase === "running") return null;
    const issue = trialIssue(cfg, this.state.status);
    if (issue) return issue;
    // Your music: only on a finished, level-matched pair.
    const musicBlocked = this.musicBlindBlocker();
    if (musicBlocked) return musicBlocked;
    plan = { ...plan, trials: clampTrials(plan.trials) };
    const secret = createSecret();
    const [commitment, truths] = await Promise.all([commitSecret(secret), xSequence(secret, plan.trials)]);
    try {
      await this.queue.run(() => this.call("ab_blind", { enabled: true }));
    } catch (e) {
      return errorText(e);
    }
    // The live harmonics view keeps nothing across the run (the engine
    // forgets its side too).
    liveHistory.clear();
    const now = this.state.config ?? cfg;
    this.set({
      blindRun: {
        phase: "running",
        plan,
        sideA,
        sideB,
        level: now.ab?.level ?? { mode: "analytic", weighting: "k" },
        secretHex: secretToHex(secret),
        commitment,
        truths,
        trial: 0,
        playing: null,
        trialStart: Date.now(),
        switches: 0,
        records: [],
        startedAt: new Date().toISOString(),
        endedAt: null,
        reason: null,
        fingerprint: blindFingerprint(now),
        maskSeen: false,
        origin: this.state.music ? (this.musicEngine?.origin(now.ab ?? null) ?? null) : null,
      },
    });
    await this.queue.run(() => this.refreshStatusNow());
    return null;
  },

  /** Play a button of the current trial (A, B or X; 1 or 2). */
  async blindPlay(button: BlindButton) {
    const run = this.state.blindRun;
    if (run?.phase !== "running") return;
    if (!(run.plan.mode === "abx" ? ["a", "b", "x"] : ["1", "2"]).includes(button)) return;
    const side = sideFor(run.plan.mode, run.truths[run.trial], button);
    this.setBlind({ playing: button, switches: run.switches + (run.playing === button ? 0 : 1) });
    await this.controlsQueue.run(async () => {
      if (this.state.blindRun?.phase !== "running") return;
      try {
        // The crossfade every A/B switch uses.
        await this.call("ab_select", { side, crossfade_ms: 10 });
      } catch (e) {
        if (this.state.blindRun?.phase === "running") this.blindAbandon(`The engine refused a switch: ${errorText(e)}`);
      }
    });
  },

  /** Answer the current trial; after the last one the run ends and is scored. */
  blindAnswer(choice: BlindChoice) {
    const run = this.state.blindRun;
    // Listen at least once in each trial before answering.
    if (run?.phase !== "running" || !run.playing) return;
    if (!(run.plan.mode === "abx" ? ["A", "B"] : ["1", "2"]).includes(choice)) return;
    const truth = run.truths[run.trial];
    const record: TrialRecord = { index: run.trial + 1, truth, choice, ...scoreTrial(run.plan.mode, truth, choice), ms: Date.now() - run.trialStart, switches: run.switches };
    const records = [...run.records, record];
    if (records.length >= run.plan.trials) {
      this.setBlind({ records, phase: "done", endedAt: new Date().toISOString(), playing: null });
      void this.blindClearMask();
      return;
    }
    this.setBlind({ records, trial: run.trial + 1, playing: null, switches: 0, trialStart: Date.now() });
  },

  /** End a running test early: it is reported as abandoned and never scored. */
  blindAbandon(reason: string, clearMask = true) {
    if (this.state.blindRun?.phase !== "running") return;
    this.setBlind({ phase: "abandoned", reason, endedAt: new Date().toISOString(), playing: null });
    if (clearMask) void this.blindClearMask();
  },

  /** Back to the A/B view (the result is dropped). */
  blindClose() {
    if (this.state.blindRun?.phase === "running") this.blindAbandon("Stopped.");
    this.set({ blindRun: null });
  },

  async blindClearMask() {
    if (this.state.conn !== "up") return;
    await this.controlsQueue.run(async () => {
      await this.call("ab_blind", { enabled: false }).catch(() => undefined);
      liveHistory.clear();
      await this.refreshStatusNow();
    });
  },

  blindWatchStatus(status: Status) {
    const run = this.state.blindRun;
    const blind = !!status.ab?.blind;
    if (run?.phase === "running") {
      const issue = this.state.config && trialIssue(this.state.config, status);
      if (issue) return this.blindAbandon(issue);
      if (blind) {
        if (!run.maskSeen) this.setBlind({ maskSeen: true });
      } else if (run.maskSeen) {
        this.blindAbandon(status.ab ? "The blind mask was cleared: side B was set again elsewhere." : "A/B was turned off.");
      }
      if (abStoppedByOverload(this.state.config?.ab, status.overload)) this.blindAbandon("A DSP overload stopped A/B.");
    } else if (blind && this.blindMaskStale) {
      this.blindMaskStale = false;
      void this.blindClearMask();
    }
  },

  /** The run as JSON, with the secret revealed, for checking it later (`verifyExport`). */
  blindExport(): BlindExport | null {
    const run = this.state.blindRun;
    if (!run || run.phase === "running") return null;
    return {
      format: EXPORT_FORMAT,
      mode: run.plan.mode,
      question: MODE_TEXT[run.plan.mode].question,
      feedback: run.plan.feedback,
      planned_trials: run.plan.trials,
      outcome: run.phase === "done" ? "completed" : "abandoned",
      abandoned_reason: run.reason,
      started_at: run.startedAt,
      ended_at: run.endedAt ?? new Date().toISOString(),
      side_a: run.sideA,
      side_b: run.sideB,
      level: run.level,
      commitment: run.commitment,
      secret: run.secretHex,
      trials: run.records,
      result: run.phase === "done" ? scoreRun(run.plan.mode, run.records) : null,
      ...(run.origin ? { origin: run.origin } : {}),
    };
  },

  async blindCopyExport() {
    const e = this.blindExport();
    if (!e) return;
    try {
      await this.transport.copyText(JSON.stringify(e, null, 2) + "\n");
      this.toast("Copied the run as JSON. Its secret and commitment let anyone check the hidden sides.");
    } catch {
      this.toast("Copying is blocked here.", "error");
    }
  }
} satisfies ThisType<AppStore>;

export type BlindSlice = typeof blindMethods;

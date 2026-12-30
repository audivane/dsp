/** The readout request and the music follow that move the sliders. */

import { useEffect, useRef, useState } from "react";
import type { HarmonicsConfig, HarmonicsLive, HarmonicsReadout } from "../../api/types";
import type { HarmGraphPrefs } from "../../lib/plot/graphPrefs";
import { readoutVolumeKey } from "../../lib/harmonics/harmonicsDrive";
import { MusicSmoother, followStatus, levelGate, toneGate, type FollowStatus } from "../../lib/harmonics/harmonicsFollow";
import { errorText } from "../../store/shared";
import { store, useApp } from "../../store/store";

/**
 * The engine's readouts of `config` (as if on) with the level sweep at
 * `sweepFreq` Hz and the sweep against frequency at `sweepLevel` dBFS,
 * refreshed shortly after each edit or slider move (latest wins).
 */
export function useReadout(config: HarmonicsConfig, skip: boolean, sweepFreq: number, sweepLevel: number) {
  const st = store();
  const [result, setResult] = useState<{ probeKey: string; key: string; readout: HarmonicsReadout } | null>(null);
  const [failure, setFailure] = useState<{ key: string; message: string } | null>(null);
  const seq = useRef(0);
  // The master volume drives the path: the readouts are at the volume now.
  const volume = useApp((a) => readoutVolumeKey(config, a.status?.volume?.volume_db));
  const rate = useApp((a) => a.status?.output_rate || null);
  const epoch = useApp((a) => a.connEpoch);
  const settling = useApp((a) => a.status?.custom_circuit_edit?.state === "pending"
    || !!a.status?.custom_circuit_faults?.some((lane) => lane.swap));
  // A landing output calibration for the load moves the level heard.
  const loadCal = useApp((a) => JSON.stringify(a.status?.load_calibration?.map((s) => s?.load_calibration_db) ?? null));
  const preview = { ...config, enabled: true };
  // The clip probe sweeps the knob itself. Only the other plots depend
  // on its current position and the selected sweep coordinates.
  const probeKey = JSON.stringify([preview, rate, loadCal, epoch, settling]);
  const configKey = JSON.stringify([probeKey, volume]);
  const key = JSON.stringify([configKey, sweepFreq, sweepLevel]);
  useEffect(() => {
    if (skip || settling) return;
    const my = ++seq.current;
    const t = setTimeout(() => {
      st.harmonicsReadout(preview, sweepFreq, sweepLevel)
        .then((r) => {
          if (my !== seq.current) return;
          setResult({ probeKey, key, readout: r });
          setFailure(null);
        })
        .catch((e) => {
          if (my === seq.current) setFailure({ key, message: errorText(e) });
        });
    }, 150);
    return () => {
      clearTimeout(t);
      ++seq.current;
    };
  }, [key, skip]);
  // The last answer stays up until the next one lands, so nothing blanks out
  // between edits or followed moves.
  const readout = !skip && result && (rate === null || result.readout.rate_hz === rate) ? result.readout : null;
  const error = !skip && failure?.key === key ? failure.message : null;
  const updating = !skip && !error && (settling || !readout || result?.key !== key);
  // A baseline survives new values but never a different drive, rate, load
  // calibration, daemon instance or sweep setting.
  const conditions = JSON.stringify([volume, rate, loadCal, epoch, sweepFreq, sweepLevel]);
  return { readout, error, updating, conditions, sameProbe: !settling && result?.probeKey === probeKey };
}

/** The sliders' ranges the followed values are kept within. */
const SPEC_LEVEL = { min: -60, max: 0 };
export const SWEEP_LEVEL = { min: -40, max: 0 };

/**
 * Following the music: the live frames smoothed, and each followed slider
 * moved (in the store's graph settings, so the usual requests go out) when
 * the music has moved a grid step, at most once a second per slider. A
 * blind test freezes everything; nothing playing holds the last values.
 */
export function useMusicFollow(frame: HarmonicsLive | null, blind: boolean, sweepsUpdating: boolean): FollowStatus {
  const st = store();
  const followSpec = useApp((a) => a.harmGraph.followSpec);
  const followLevel = useApp((a) => a.harmGraph.followLevel);
  const followFreq = useApp((a) => a.harmGraph.followFreq);
  const sm = useRef(new MusicSmoother());
  const gates = useRef({ specLevel: levelGate(SPEC_LEVEL.min, SPEC_LEVEL.max), specTone: toneGate(), levelTone: toneGate(), freqLevel: levelGate(SWEEP_LEVEL.min, SWEEP_LEVEL.max) });
  const [, bump] = useState(0);
  const apply = (t: number) => {
    const p = st.getState().harmGraph;
    const g = gates.current;
    const m = sm.current;
    const patch: Partial<HarmGraphPrefs> = {};
    const put = <K extends "level" | "freq" | "sweepFreq" | "sweepLevel">(k: K, v: number | null) => {
      if (v !== null && v !== p[k]) patch[k] = v;
    };
    if (p.followSpec !== "off") put("level", g.specLevel.next(m.level, t));
    if (p.followSpec === "both") put("freq", g.specTone.next(m.tone, t));
    // A settled sweep needs time to finish before music can move it again.
    if (!sweepsUpdating) {
      if (p.followLevel) put("sweepFreq", g.levelTone.next(m.tone, t));
      if (p.followFreq) put("sweepLevel", g.freqLevel.next(m.level, t));
    }
    if (Object.keys(patch).length) st.setHarmGraph(patch);
  };
  // A follow turned off forgets what it sent; turned on, it takes the held values at once.
  useEffect(() => {
    const g = gates.current;
    if (followSpec === "off") g.specLevel.reset();
    if (followSpec !== "both") g.specTone.reset();
    if (!followLevel) g.levelTone.reset();
    if (!followFreq) g.freqLevel.reset();
    if (!blind) apply(Date.now());
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [followSpec, followLevel, followFreq]);
  useEffect(() => {
    if (blind) return;
    const t = Date.now();
    if (sm.current.push(frame, t)) bump((v) => v + 1);
    if (sm.current.playing) apply(t);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [frame, blind]);
  return followStatus(sm.current, blind, frame?.state === "off");
}

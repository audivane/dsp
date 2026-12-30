import type { ReactNode } from "react";
import { Hint } from "../../components/Hint";
import type { HarmonicsLive, HarmonicsReadout } from "../../api/types";
import { fmtDb } from "../../lib/format";
import { gmAt } from "../../lib/harmonics/harmonicsLive";
import type { HarmUnit } from "../../lib/harmonics/harmonicsPlot";
import { shownFrame, type LiveFeed } from "../../lib/harmonics/useHarmonicsLive";
import { fmtHz } from "./HarmonicsFormat";

const fmtPct = (p: number) => (p >= 10 ? p.toFixed(0) : p >= 1 ? p.toFixed(1) : p >= 0.1 ? p.toFixed(2) : p.toFixed(3));

const STATE_TEXT: Record<Exclude<HarmonicsLive["state"], "playing">, string> = {
  waiting: "Starting the analysis…",
  idle: "Nothing is playing through the DSP chain.",
  off: "The harmonics stage is off.",
  silent: "Silence at the stage input.",
  hidden: "Hidden during the blind test: a live readout would give the side away.",
};

/** A stat card: its name, value and a line under it. */
export function StatCard({ k, v, sub, title, accent = false }: { k: string; v: ReactNode; sub?: ReactNode; title?: string; accent?: boolean }) {
  return (
    <div className={"fact harm-stat" + (accent ? " accent" : "")} title={title}>
      {title ? <Hint as="div" className="k" text={title} name={`About ${k}`}>{k}</Hint> : <div className="k">{k}</div>}
      <div className="v">{v}</div>
      {sub ? <div className="sub">{sub}</div> : null}
    </div>
  );
}

/**
 * The cards of the music playing now (the output difference, the level
 * change and sag, the music's level), or what stops them (nothing playing,
 * the stage off, a blind test).
 */
export function LiveStats({ live, blind = false, unit, readout }: { live: LiveFeed; blind?: boolean; unit: HarmUnit; readout?: HarmonicsReadout | null }) {
  const frame = shownFrame(live, blind);
  if (blind && !frame) return <p className="stage-note harm-live-state">{STATE_TEXT.hidden}</p>;
  if (!frame) return live.error ? null : <p className="stage-note harm-live-state">{STATE_TEXT.waiting}</p>;
  if (frame.state !== "playing") return <p className="stage-note harm-live-state">{STATE_TEXT[frame.state as keyof typeof STATE_TEXT]}</p>;
  const f = frame;
  const sag = f.layers.reduce((m, l) => Math.max(m, l.sag_db), 0);
  const biased = f.layers.filter((l) => l.bias !== 0);
  const db = `${fmtDb(f.added_db, 0)} dB`;
  // Gm at the music's peak, from the "Against level" sweep (under load when
  // the stage has sag or bias, the state the music keeps it in).
  const sweep = readout?.under_load?.length ? readout.under_load : (readout?.sweep ?? []);
  // The sweeps play at the master knob: with a Source cut or an A/B side's
  // offset in the path the music drives it elsewhere, so no live Gm.
  const gm = Math.abs(f.drive_vs_sweep_db) < 0.05 ? gmAt(sweep, f.music_peak_dbfs) : null;
  const gmTone = sweep[0]?.freq_hz;
  const pct = `${fmtPct(f.added_pct)} %`;
  const residual = f.nonlinear_db;
  const nonlinear = residual == null
    ? "Unavailable"
    : unit === "pct" ? `${fmtPct(100 * 10 ** (residual / 20))} %` : `${fmtDb(residual, 1)} dB`;
  return (
    <div className="harm-stat-cards" aria-live="off">
      <StatCard
        k="Output difference"
        accent
        v={unit === "pct" ? pct : db}
        sub={`${unit === "pct" ? db : pct} / with the path's response`}
        title={`The loaded output minus a gain-matched copy of the device path input, relative to that copy. It includes the path's linear response (frequency and phase, an output transformer's corners for example) as well as hum and distortion, so it stays put when the volume drops. Peak over the last second ${fmtDb(f.added_peak_db, 1)} dB.`}
      />
      <StatCard
        k="Nonlinear residual"
        v={nonlinear}
        title="The loaded output minus the quiet linear prediction for the same music, relative to that prediction. The measured reference includes the path’s magnitude and phase. The residual includes distortion, compression and hum. It needs a matching reference and continuous audio at settled settings."
      />
      <StatCard
        k="Level change"
        v={f.level_change_db == null ? "Unavailable" : `${fmtDb(f.level_change_db, 2)} dB`}
        title="The fitted gain for the music playing now, compared with the stage's nominal small-signal gain. The device path's frequency response and phase can affect the fit along with compression and sag."
      />
      {f.layers.length > 0 && (
        <StatCard
          k="Sag"
          v={sag > 0.005 ? `${fmtDb(-sag, 2)} dB` : "none"}
          sub={biased.length ? biased.map((l) => `bias L${l.layer + 1} ${(100 * l.bias).toFixed(1)} %`).join(" / ") : "the largest sag across models"}
          title="How far the supply rail has sagged now (the largest sag across models): the lower rail drives the curve harder. Bias: each model’s operating point now, as a fraction of full scale."
        />
      )}
      {gm !== null && gmTone !== undefined && (
        <StatCard
          k="Gm"
          v={gm.toFixed(3)}
          sub={`a ${fmtHz(gmTone)} sine at the music's peak`}
          title={`GedLee Gm of the stage's curve over the swing the music uses now: read off the "Against level" sweep (a ${fmtHz(gmTone)} sine) at the music's peak, ${fmtDb(f.music_peak_dbfs, 1)} dBFS${readout?.under_load?.length ? ", under load" : ""}. Gm weighs the curve by where a signal spends its time, so it reads the curve, not the music: the test sine's tone sets which models’ frequency shaping counts. Lower is cleaner.`}
        />
      )}
      <StatCard
        k="Path input"
        v={`${fmtDb(f.music_level_dbfs, 1)} dBFS`}
        sub={`mono average / peak ${fmtDb(f.music_peak_dbfs, 1)} / centre ${fmtHz(f.centroid_hz)}`}
        title="The level going into the path now, a mono average of both channels: RMS + 3 dB (the sine level the sweeps use), its sample peak, and where its energy is centred (power-weighted, 20 Hz–20 kHz)."
      />
    </div>
  );
}

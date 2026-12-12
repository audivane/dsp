// The volume placement shared by Listen and Edit: one guarded move (checked
// against the latest path when clicked, and again inside the queued edit),
// and a nonblocking note when the move raises the final amplifier's control
// sum by 0.5 dB or more. Nothing confirms, nothing adjusts the volume.

import { useState } from "react";
import type { HarmonicsConfig, HarmonicsVolumePosition } from "../../api/generated";
import { deepEqual } from "../../lib/chain";
import { fmtDb } from "../../lib/format";
import { pathFromConfig, type PathDevice } from "../../lib/harmonics/harmonicsDevices";
import { movedConfig, placementChange, placementNoteworthy, placementProblem, type HeadroomCoverage, type PlacementChange } from "../../lib/harmonics/listen";
import { volumePosition } from "../../lib/harmonics/signalPath";
import type { Edit } from "./HarmonicsEdit";

/** A move as made: the config it moved from, where to, the coverage then and the device names. */
export type PlacementMove = { before: HarmonicsConfig; to: HarmonicsVolumePosition; coverage: HeadroomCoverage; names: Record<number, string> };

export type PlacementNote = {
  change: PlacementChange;
  names: Record<number, string>;
  /** The change depends on Main, and Main's shown level is a write still on its way. */
  pendingMain?: boolean;
};

export type Placement = {
  /** Move the volume; returns why it cannot move, or undefined once the move is sent. */
  move: (to: HarmonicsVolumePosition) => string | undefined;
  /** The note of the last move while the path still has the volume there. */
  note: PlacementNote | null;
  dismiss: () => void;
};

/** Main as shown: its level (null while unknown) and whether that level is a write not yet confirmed. */
export type MainLevel = { db: number | null; pending: boolean };

/**
 * The note for `moved` against `stage` with Main at `main`, recomputed on
 * every render: a refused or settled Main write changes the numbers, and
 * the note goes once the volume is elsewhere or nothing is left to say.
 */
export function placementNote(moved: PlacementMove | null, stage: HarmonicsConfig, main: MainLevel): PlacementNote | null {
  if (!moved || !deepEqual(volumePosition(stage), moved.to)) return null;
  const path = pathFromConfig(moved.before);
  if (!path) return null;
  const change = placementChange(path, moved.before, moved.to, main.db, moved.coverage);
  if (!placementNoteworthy(change)) return null;
  return { change, names: moved.names, pendingMain: change.masterDependent && change.warn && main.pending };
}

export function usePlacement({ stage, latest, edit, main, coverage, learnedDb, nameOf }: {
  /** The config shown now. */
  stage: HarmonicsConfig;
  /** The newest config, drafts included (read when the move is made). */
  latest: () => HarmonicsConfig;
  edit: Edit;
  main: MainLevel;
  /** Whether the volume covers the DAC headroom on every playing side with side A's Harmonics at this config; null when unsure. */
  coverage: (harmonics: HarmonicsConfig) => boolean | null;
  /** The learned virtual DAC headroom, 0 when none or hidden. */
  learnedDb: number;
  nameOf: (device: PathDevice) => string;
}): Placement {
  const [moved, setMoved] = useState<PlacementMove | null>(null);
  const move = (to: HarmonicsVolumePosition) => {
    const current = latest();
    const path = pathFromConfig(current);
    if (!path) return "The editor supports a single chain with one source, one volume and one output load.";
    if (deepEqual(volumePosition(current), to)) return;
    const problem = placementProblem(path.devices, to);
    if (problem) return problem;
    edit((c) => movedConfig(c, to, pathFromConfig(c)));
    const names: Record<number, string> = {};
    path.devices.forEach((device, index) => { names[index] = nameOf(device); });
    setMoved({ before: current, to, names, coverage: { learnedDb, before: coverage(current), after: coverage(movedConfig(current, to, path)) } });
  };
  return { move, note: placementNote(moved, stage, main), dismiss: () => setMoved(null) };
}

/** The change in control offset a move makes at the final amplifier, in words (a control sum, not a measured level). */
export function raiseText(change: PlacementChange, names: Record<number, string>): string | null {
  if (!change.warn || change.amp === undefined) return null;
  const amp = names[change.amp] ?? "the final amplifier";
  if (change.raiseDb === null) return `Main volume is unknown, so the change in control offset at ${amp} cannot be calculated. Main volume was not changed.`;
  return `Control offset at ${amp} rises by ${fmtDb(change.raiseDb, 1)} dB. This is a control sum, not a measured level. Main volume was not changed.`;
}

export function PlacementNotice({ placement }: { placement: Placement }) {
  const { note } = placement;
  if (!note) return null;
  const { change, names } = note;
  const raise = raiseText(change, names);
  return (
    <div className={"notice harm-place-note" + (raise ? " warn" : "")} role="status">
      <div className="hp-lines">
        {raise && <p className="hp-raise">{raise}</p>}
        {raise && note.pendingMain && <p>Calculated with a Main volume change that is not confirmed yet.</p>}
        {change.trims.map((trim) => (
          <p key={trim.index}>{trim.now === "applies"
            ? `${names[trim.index]} trim ${fmtDb(trim.db, 1)} dB applies again.`
            : `${names[trim.index]} trim ${fmtDb(trim.db, 1)} dB is inactive while the volume sits there.`}</p>
        ))}
        {change.headroom && <p>{change.headroom.now === "cut"
          ? `DAC headroom ${change.headroom.learnedDb.toFixed(1)} dB is now a cut at any volume.`
          : `DAC headroom ${change.headroom.learnedDb.toFixed(1)} dB is given back as the volume turns down.`}</p>}
      </div>
      <button type="button" className="btn small" onClick={placement.dismiss}>Dismiss</button>
    </div>
  );
}

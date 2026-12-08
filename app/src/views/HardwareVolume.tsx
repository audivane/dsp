// The DACs' own hardware levels: one plain slider per card Audivane plays
// on (the main output and each follower), read live from the card's mixer
// and written straight to it. Independent of the volume knob; the engine
// stores nothing and the card keeps the level. Linux only.

import { useEffect, useRef, useState } from "react";
import { isUnknownMethod } from "../api/transport";
import type { HardwareVolume } from "../api/types";
import { FineSlider } from "../components/FineSlider";
import { fmtDb } from "../lib/format";
import { hwLabel, hwTaper, hwWriter } from "../lib/hardwareVolume";
import { store, useApp } from "../store/store";

/** How often the levels are read while the page is open, ms. */
const POLL_MS = 1500;

export function HardwareVolumeRows() {
  const st = store();
  const devices = useApp((s) => s.devices);
  // Re-read when the outputs change.
  const outputs = useApp((s) => [s.config?.device ?? "", ...(s.config?.outputs?.followers ?? []).map((f) => f.device)].join("\n"));
  // null: not read yet; "unsupported": this engine has no hardware volume.
  const [cards, setCards] = useState<HardwareVolume[] | null | "unsupported">(null);
  // The value a held drag shows, per card, until the card's reply settles.
  const [drafts, setDrafts] = useState<Record<string, number>>({});
  const [errors, setErrors] = useState<Record<string, string>>({});
  const held = useRef(new Set<string>());

  const merge = (v: HardwareVolume) => setCards((cur) => (Array.isArray(cur) ? cur.map((c) => (c.device === v.device ? v : c)) : cur));
  const writer = useRef(
    hwWriter(
      (device, level_db) => st.call<HardwareVolume>("set_hardware_volume", { device, level_db }),
      (v, settled) => {
        if (!settled) return;
        merge(v);
        setErrors((e) => ({ ...e, [v.device]: "" }));
        if (!held.current.has(v.device)) setDrafts(({ [v.device]: _, ...rest }) => rest);
      },
      (device, message) => {
        setErrors((e) => ({ ...e, [device]: message }));
        if (!held.current.has(device)) setDrafts(({ [device]: _, ...rest }) => rest);
      },
    ),
  ).current;

  useEffect(() => {
    let live = true;
    const read = () => {
      st.call<HardwareVolume[]>("get_hardware_volume").then(
        (all) => {
          if (!live) return;
          // A card being written keeps what its writes report.
          setCards((cur) => all.map((v) => (writer.busy(v.device) || held.current.has(v.device) ? ((Array.isArray(cur) && cur.find((c) => c.device === v.device)) || v) : v)));
        },
        (e: unknown) => {
          if (!live) return;
          // An older engine does not know the call: show nothing.
          if (isUnknownMethod(e)) setCards("unsupported");
        },
      );
    };
    read();
    const t = setInterval(read, POLL_MS);
    return () => {
      live = false;
      clearInterval(t);
    };
  }, [st, writer, outputs]);

  if (cards === "unsupported") return null;
  return (
    <>
      {(cards ?? []).map((v, i) => {
        const id = `hw-vol-${i}`;
        const name = hwLabel(v, devices) || "Main output";
        const ok = v.available && v.level_db != null && v.min_db != null && v.max_db != null;
        const shown = drafts[v.device] ?? v.level_db ?? null;
        const taper = hwTaper(v.min_db ?? -100, v.max_db ?? 0);
        return (
          <div className="row" key={v.device}>
            <label className="k" htmlFor={id} title={`The DAC's own volume (${v.control ?? "mixer"}), set on the card. Separate from Audivane's volume. Audivane does not save it; the DAC keeps it.`}>
              {i === 0 ? "Hardware volume" : ""}
            </label>
            <div className="vol-col">
              <FineSlider
                id={id}
                label={`Hardware volume of ${name}`}
                value={ok ? shown : null}
                taper={taper}
                disabled={!ok}
                text={ok && shown !== null ? `${fmtDb(shown, 1)} dB` : "n/a"}
                title={ok ? `${name}: ${fmtDb(v.min_db!, 1)} to ${fmtDb(v.max_db!, 1)} dB` : (v.reason ?? undefined)}
                onBegin={() => (ok ? v.device : null)}
                onChange={(db, mode) => {
                  if (mode === "drag") held.current.add(v.device);
                  else held.current.delete(v.device);
                  setDrafts((d) => ({ ...d, [v.device]: db }));
                  writer.push(v.device, db);
                }}
              />
            </div>
            <span className="hint">{ok ? name : `${name}: ${v.reason ?? "unavailable"}`}</span>
            {errors[v.device] && (
              <p className="error" role="alert">
                {errors[v.device]}
              </p>
            )}
          </div>
        );
      })}
    </>
  );
}

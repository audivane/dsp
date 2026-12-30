// The DACs' own hardware levels: one plain slider per card Audivane plays
// on (the main output and each follower), read live from the card's mixer
// and written straight to it. Independent of the volume knob; the engine
// stores nothing and the card keeps the level. Linux only.

import { useEffect, useState } from "react";
import { isUnknownMethod } from "../../api/transport";
import type { HardwareVolume } from "../../api/types";
import { FineSlider } from "../../components/FineSlider";
import { liveFollowers } from "../../lib/device/followers";
import { fmtDb } from "../../lib/format";
import { hwGestures, hwLabel, hwTaper } from "../../lib/volume/hardwareVolume";
import { store, useApp } from "../../store/store";
import { Hint } from "../../components/Hint";
import { engineSupports, isEngineUi } from "../../lib/engineUi";

/** How often the levels are read while the page is open, ms. */
const POLL_MS = 1500;

export function HardwareVolumeRows() {
  const st = store();
  const transport = useApp((s) => s.transport);
  const browser = isEngineUi(transport) || !engineSupports(transport, "get_hardware_volume");
  const devices = useApp((s) => s.devices);
  // Re-read when the outputs change.
  const outputs = useApp((s) => [s.config?.device ?? "", ...liveFollowers(s.config?.outputs).map((f) => f.device)].join("\n"));
  // null: not read yet; "unsupported": this engine has no hardware volume.
  const [cards, setCards] = useState<HardwareVolume[] | null | "unsupported">(null);
  // The value a held drag shows, per card, until the card's reply settles.
  const [drafts, setDrafts] = useState<Record<string, number>>({});
  const [errors, setErrors] = useState<Record<string, string>>({});
  const dropDraft = (device: string) => setDrafts(({ [device]: _, ...rest }) => rest);
  const [gestures] = useState(() => hwGestures(
    (device, card_token, change) => "up" in change
      ? st.call<HardwareVolume>("step_hardware_volume", { device, card_token, ...change })
      : st.call<HardwareVolume>("set_hardware_volume", { device, card_token, ...change }),
    (device, v) => {
      if (v.device !== device) return;
      setCards((cur) => Array.isArray(cur) ? cur.map((c) => c.device === device && c.card_token === v.card_token ? v : c) : cur);
      setErrors((e) => ({ ...e, [device]: "" }));
    },
    (device, message) => setErrors((e) => ({ ...e, [device]: message })),
    dropDraft,
  ));
  useEffect(() => () => gestures.reset(), [gestures]);

  useEffect(() => {
    if (browser) {
      setCards(null);
      return;
    }
    let live = true;
    let asked = 0;
    let answered = 0;
    const read = () => {
      const revision = gestures.pollRevision();
      const request = ++asked;
      st.call<HardwareVolume[]>("get_hardware_volume").then(
        (all) => {
          if (!live || request < answered) return;
          answered = request;
          const replaced = gestures.syncCards(all);
          const fresh = new Set(all.filter((v) => replaced.has(v.device) || gestures.acceptsPoll(v.device, revision)).map((v) => v.device));
          setDrafts((cur) => Object.fromEntries(Object.entries(cur).filter(([device]) => !fresh.has(device) && !replaced.has(device))));
          if (replaced.size) {
            setErrors((cur) => Object.fromEntries(Object.entries(cur).filter(([device]) => !replaced.has(device))));
          }
          setCards((cur) => {
            const previous = Array.isArray(cur) ? cur : [];
            return all.map((v) => fresh.has(v.device) ? v : previous.find((c) => c.device === v.device) ?? v);
          });
        },
        (e: unknown) => {
          if (!live || request < answered) return;
          if (isUnknownMethod(e)) {
            gestures.reset();
            setCards("unsupported");
            setDrafts({});
            setErrors({});
          }
        },
      );
    };
    read();
    const t = setInterval(read, POLL_MS);
    return () => {
      live = false;
      clearInterval(t);
    };
  }, [st, gestures, outputs, browser]);

  if (browser || cards === "unsupported") return null;
  return (
    <>
      {(cards ?? []).map((v, i) => {
        const id = `hw-vol-${i}`;
        const name = hwLabel(v, devices) || "Main output";
        const cardToken = v.card_token;
        const ok = !!cardToken && v.available && v.level_db != null && v.min_db != null && v.max_db != null;
        const shown = drafts[v.device] ?? v.level_db ?? null;
        const taper = hwTaper(v.min_db ?? -100, v.max_db ?? 0);
        return (
          <div className="row" key={JSON.stringify([v.device, cardToken])}>
            {i === 0 ? (
              <Hint as="label" className="k" htmlFor={id} text={`The DAC's own volume (${v.control ?? "mixer"}), set on the card. Separate from Audivane's volume. Audivane reads the mixer directly. Check the level after a restart or reconnect because the system may reset it.`} name="About Hardware volume">
                Hardware volume
              </Hint>
            ) : (
              <label className="k" htmlFor={id} title={`The DAC's own volume (${v.control ?? "mixer"}), set on the card. Separate from Audivane's volume. Audivane reads the mixer directly. Check the level after a restart or reconnect because the system may reset it.`}></label>
            )}
            <div className="vol-col">
              <FineSlider
                id={id}
                label={`Hardware volume of ${name}`}
                value={ok ? shown : null}
                taper={taper}
                disabled={!ok}
                text={ok && shown !== null ? `${fmtDb(shown, 1)} dB` : "n/a"}
                title={ok ? `${name}: ${fmtDb(v.min_db!, 1)} to ${fmtDb(v.max_db!, 1)} dB` : (v.reason ?? undefined)}
                onBegin={() => ok ? gestures.begin(v.device, cardToken) : null}
                onChange={(db, mode, gesture) => {
                  if (!gestures.change(v.device, gesture, { level_db: db }, mode)) return false;
                  setDrafts((d) => ({ ...d, [v.device]: db }));
                }}
                onArrowStep={(up) => {
                  if (!ok) return;
                  const gesture = gestures.begin(v.device, cardToken);
                  gestures.change(v.device, gesture, { up }, "commit");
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

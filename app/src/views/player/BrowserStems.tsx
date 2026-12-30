import { createContext, useContext, useEffect, useMemo, useState, type ReactNode } from "react";
import type { StemTier } from "../../api/engine/player-stems";
import { StageHead } from "../../components/StageParts";
import { STEM_COLOR, STEM_LABEL } from "../../lib/stems";
import { store } from "../../store/store";
import { StemStrip } from "../effects/StemStrip";
import { playerFromTransport } from "./enginePlayer";
import { neutralMix, playerMix, sources, supportsStemRate, type Channel } from "./browserMix";

const models = { small: "Small", medium: "Medium", quality: "Quality" };

function useMixer() {
  const player = playerFromTransport(store().transport);
  const [tier, setTier] = useState<StemTier>("small");
  const [enabled, setEnabled] = useState(false);
  const [offline, setOffline] = useState(false);
  const [prepared, setPrepared] = useState<StemTier>();
  const [error, setError] = useState("");
  const [channels, setChannels] = useState(neutralMix);
  const ready = enabled && prepared === tier;
  // Preserve solos and mutes on the previous model during a tier download.
  // Exports wait for the requested tier instead of silently using the old one.
  const current = useMemo(() => enabled && prepared ? playerMix(prepared, channels) : null, [enabled, prepared, channels]);
  const mix = ready ? current : null;
  const live = offline ? null : current;

  function fail(reason: unknown) {
    setEnabled(false);
    setPrepared(undefined);
    setError(reason instanceof Error ? reason.message : "Could not load Stems. Try again.");
  }
  useEffect(() => {
    if (!enabled || ready) return;
    const controller = new AbortController();
    const { signal } = controller;
    async function load() {
      if (!player?.prepareStems) throw new Error("Stems is unavailable in this player.");
      await player.prepareStems(tier, signal);
      if (!signal.aborted) setPrepared(tier);
    }
    void load().catch(reason => {
      if (signal.aborted) return;
      if (!prepared) return fail(reason);
      setTier(prepared);
      setError(`Could not load ${models[tier]}. Still using ${models[prepared]}.`);
    });
    return () => controller.abort();
  }, [player, enabled, tier, prepared, ready]);

  // Clear the live stage only on bypass, export-only mode or unmount. A fader
  // move updates the running mix without tearing it down in between.
  const active = !!live;
  useEffect(() => {
    if (active) return () => player?.setStems?.(null);
  }, [player, active]);
  useEffect(() => {
    if (!live) return;
    try {
      if (!player?.setStems) throw new Error("Live Stems is unavailable. Choose Export only.");
      player.setStems(live);
    } catch (reason) {
      fail(reason);
    }
  }, [player, live]);

  function toggle() {
    setError("");
    setPrepared(undefined);
    setEnabled(!enabled);
  }
  function select(model: StemTier) {
    if (model === tier) return;
    setError("");
    setTier(model);
  }
  function edit(index: number, patch: Partial<Channel>) {
    setChannels(current => current.map((c, i) => i === index ? { ...c, ...patch } : c));
  }
  const summary = error && !ready ? "Check model" : !enabled ? "Off" : !ready ? "Loading…" :
    models[tier] + (offline ? " · Export only" : " · Live");
  return {
    enabled, toggle, tier, select, offline, setOffline, channels, edit,
    reset: () => setChannels(neutralMix), error, summary, mix, player,
  };
}

const BrowserStems = createContext<ReturnType<typeof useMixer> | null>(null);

export function BrowserStemsProvider({ children }: { children: ReactNode }) {
  const stage = useMixer();
  return <BrowserStems.Provider value={stage}>{children}</BrowserStems.Provider>;
}

export function useBrowserStems() {
  return useContext(BrowserStems);
}

export function BrowserStemsView() {
  const stage = useBrowserStems();
  const player = stage?.player;
  const [rate, setRate] = useState<number>();
  useEffect(() => {
    if (!player) return;
    return player.subscribe(state => setRate(state.queue[state.index]?.sampleRate));
  }, [player]);
  if (!stage) return null;
  const { enabled, toggle, tier, select, offline, setOffline, channels, edit, reset, error, summary } = stage;
  return (
    <section className="view stack-rows stems-view browser-stems" aria-labelledby="stems-title">
      <StageHead id="stems-title" title="Stems" on={enabled} onPower={toggle}>
        <button className="btn" onClick={() => store().setView("player")}>Open Player</button>
      </StageHead>
      <div className="panel stems-bar">
        <label className="stems-bar-group">
          <span className="stems-bar-k">Model</span>
          <select className="plain" aria-label="Stems model" value={tier} onChange={e => select(e.target.value as StemTier)}>
            <option value="small">Small · 5.7 MB</option>
            <option value="medium">Medium · 27.4 MB</option>
            <option value="quality">Quality · 27.4 MB</option>
          </select>
        </label>
        <label className="stems-bar-group">
          <input type="checkbox" checked={offline} onChange={e => setOffline(e.target.checked)} /> Export only
        </label>
        <span className="hint" role="status">{enabled ? summary : "Turn on to load the model."}</span>
        <button className="btn" onClick={reset}>Reset mix</button>
        <p className="hint stems-about">{offline ?
          "Playback stays unchanged. Use Preprocess in Player to save the mix or a dry stem." :
          "Mix before the DSP chain. If playback skips, choose Export only and render in Player."}</p>
      </div>
      {error && <div role="alert" className="notice warn">{error}</div>}
      {!offline && rate && !supportsStemRate(rate) ?
        <div className="notice warn">Stems needs a 44.1 or 48 kHz track, or 2×, 4× or 8× those rates.</div> : null}
      <div className="panel stems-strips" role="group" aria-label="Stem mix">
        {sources.map((id, index) => {
          const c = channels[index];
          return <StemStrip key={id} id={id} name={STEM_LABEL[id]} color={STEM_COLOR[id]} {...c}
            mixerOnly selected={false} disabled={false} chips={null} tag={null}
            onGain={gain => edit(index, { gain })} onEnd={() => {}}
            onMute={() => edit(index, { muted: !c.muted })}
            onSolo={() => edit(index, { soloed: !c.soloed })} />;
        })}
      </div>
    </section>
  );
}

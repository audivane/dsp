import { useState } from "react";
import type { CrossfeedConfig, CrossfeedMode, StereoWidthShape } from "../../api/types";
import {
  BINAURAL_TRIM,
  CROSSFEED_CUTOFF,
  CROSSFEED_FEED,
  CROSSFEED_MODES,
  crossfeedActive,
  crossfeedBinaural,
  crossfeedLevelDb,
  crossfeedLoudnessDb,
  crossfeedOn,
  crossfeedParams,
  crossfeedPeakDb,
  crossfeedTypicalPeakDb,
  defaultCrossfeed,
  MONO_BASS_HZ,
  monoBassHz,
  STEREO_WIDTH,
  STEREO_WIDTH_DETENTS,
  STEREO_WIDTH_SHAPES,
  stereoWidth,
  stereoWidthLabel,
  stereoWidthSideDb,
} from "../../lib/effects";
import { fmtDb, fmtRate } from "../../lib/format";
import { store, useApp } from "../../store/store";
import { Seg } from "../../components/Seg";
import { IMAGE_PRESETS, imagePreset, WIDTH_CORNER_HZ } from "../../lib/crossfeedEffects";
import { CrossfeedPlot } from "./CrossfeedPlot";
import { CompareButton, InlineError, MissingNotice, StageHead, useStageMissing } from "../../components/StageParts";
import { ValueSlider } from "../../components/ValueSlider";
import { BinauralEditor } from "./BinauralEditor";
import { Hint } from "../../components/Hint";

export function CrossfeedView() {
  const st = store();
  const saved = useApp((s) => s.config?.chain.crossfeed);
  const draft = useApp((s) => s.stageDrafts.crossfeed);
  const rate = useApp((s) => s.status?.graph_rate ?? s.config?.rate.default_rate ?? 48000);
  const streams = useApp((s) => s.streams);
  const missing = useStageMissing("crossfeed");
  const cfg = st.stage("crossfeed");
  const on = crossfeedOn(cfg);
  const shown: CrossfeedConfig = cfg ?? defaultCrossfeed();
  const { cutoffHz, feedDb } = crossfeedParams(shown);
  const custom = shown.mode === "bs2b_custom";
  const binaural = crossfeedBinaural(shown);
  const [settingUpBinaural, setSettingUpBinaural] = useState(() => st.getState().viewSection === "binaural");
  const editingBinaural = binaural || settingUpBinaural;
  const binauralConfig = saved ?? defaultCrossfeed();
  const hasXf = shown.mode !== "none";
  const width = stereoWidth(shown);
  const widthOn = width !== 1;
  const shape: StereoWidthShape = shown.width_shape ?? "flat";
  const cornerHz = shown.width_corner_hz ?? 700;
  const monoBass = !!shown.mono_bass;
  const bassHz = monoBassHz(shown);
  const preview: CrossfeedConfig = editingBinaural && !binaural ? { ...shown, mode: "binaural" } : shown;
  const levelDb = crossfeedLevelDb(preview, rate);
  const peakDb = crossfeedPeakDb(preview, rate);
  const typicalPeakDb = crossfeedTypicalPeakDb(preview, rate);
  const loudDb = crossfeedLoudnessDb(preview, rate);
  const active = crossfeedActive(cfg);
  // Edits never switch the stage on or off: only the power button does.
  const edit = (fn: (c: CrossfeedConfig) => CrossfeedConfig, mode: "drag" | "commit" = "commit") =>
    st.editStage("crossfeed", (c) => fn(c ?? { ...defaultCrossfeed(), enabled: false }), mode);
  const notStereo = streams.some((s) => s.sink === "dsp" && s.channels !== null && s.channels !== 2);
  return (
    <section className="view stack-rows" aria-labelledby="xf-title">
      <StageHead id="xf-title" title="Stereo image" part={missing ? undefined : "stereo"} on={on} onPower={missing ? undefined : () => st.setStageEnabled("crossfeed", !on)}>
        {!missing && <CompareButton stage="crossfeed" />}
      </StageHead>
      {missing && <MissingNotice id="crossfeed" />}
      {notStereo && active && <div className="notice warn">A stream playing now is not stereo. The stereo image stage needs two channels.</div>}
      <div className="panel">
        <div className="row">
          <Hint className="k" text="Feeds some of each channel into the other ear, as speakers do: one of the published presets, your own cutoff and feed level, or none." name="About Crossfeed">
            Crossfeed
          </Hint>
          <Seg<CrossfeedMode>
            label="Crossfeed mode"
            value={editingBinaural ? "binaural" : shown.mode}
            disabled={missing}
            onChange={(m) => {
              setSettingUpBinaural(m === "binaural");
              if (m !== "binaural" && m !== shown.mode) edit((c) => ({ ...c, mode: m }));
            }}
            options={[
              ...CROSSFEED_MODES.map((m) => [m.mode, m.label, m.title] as [CrossfeedMode, string, string]),
              ["binaural", "Binaural (measured)", "Load measured speaker-to-ear responses for headphones."],
            ]}
          />
        </div>
        {editingBinaural && (
          <BinauralEditor
            key={JSON.stringify([binauralConfig.binaural_path, binauralConfig.speaker_azimuth_deg, binauralConfig.speaker_elevation_deg])}
            config={binauralConfig}
            disabled={missing || draft !== undefined}
            onApply={(binauralPath, azimuth, elevation) => edit((c) => ({
              ...c, mode: "binaural", binaural_path: binauralPath,
              speaker_azimuth_deg: azimuth, speaker_elevation_deg: elevation,
            }))}
          />
        )}
        {hasXf && !editingBinaural && (
          <>
            <div className="row">
              <Hint as="label" className="k" htmlFor="xf-cutoff" text="Below this frequency the other channel is fed in; above it, less and less. 300 to 2000 Hz (custom only)." name="About Cutoff">
                Cutoff
              </Hint>
              <ValueSlider
                id="xf-cutoff"
                label="Crossfeed cutoff"
                value={cutoffHz}
                min={CROSSFEED_CUTOFF.min}
                max={CROSSFEED_CUTOFF.max}
                step={5}
                log
                disabled={missing}
                format={(v) => `${Math.round(v)} Hz`}
                title={custom ? "300 to 2000 Hz" : "300 to 2000 Hz. Moving it switches to Custom."}
                onChange={(v, mode) => edit((c) => ({ ...c, mode: "bs2b_custom", cutoff_hz: v, feed_db: custom ? c.feed_db : feedDb }), mode)}
                onEnd={() => st.endStageDrag("crossfeed")}
              />
            </div>
            <div className="row">
              <Hint as="label" className="k" htmlFor="xf-feed" text="How much quieter the fed-in signal is than the direct one at low frequencies: 1 dB is a strong blend, 15 dB a faint one (custom only)." name="About Feed level">
                Feed level
              </Hint>
              <ValueSlider
                id="xf-feed"
                label="Crossfeed feed level"
                value={feedDb}
                min={CROSSFEED_FEED.min}
                max={CROSSFEED_FEED.max}
                step={0.5}
                disabled={missing}
                format={(v) => `${v.toFixed(1)} dB`}
                title={custom ? "1 to 15 dB below the direct signal" : "1 to 15 dB. Moving it switches to Custom."}
                onChange={(v, mode) => edit((c) => ({ ...c, mode: "bs2b_custom", feed_db: v, cutoff_hz: custom ? c.cutoff_hz : cutoffHz }), mode)}
                onEnd={() => st.endStageDrag("crossfeed")}
              />
              {!custom && <span className="hint">Move a slider to switch to Custom.</span>}
            </div>
          </>
        )}
        <div className="row">
          <span className="k">Width presets</span>
          <div className="btn-row" role="group" aria-label="Width and mono bass presets">
            {(Object.keys(IMAGE_PRESETS) as (keyof typeof IMAGE_PRESETS)[]).map((preset) => (
              <button key={preset} type="button" className="btn small" disabled={missing}
                title={preset === "Reset" ? "Reset width and mono bass" : undefined}
                onClick={() => edit((c) => imagePreset(c, preset))}>
                {preset}
              </button>
            ))}
          </div>
        </div>
        <div className="row">
          <Hint
            as="label"
            className="k"
            htmlFor="xf-width"
            text="Side level. Flat at minimum gives mono. Above bass keeps low frequencies stereo. 0 leaves width unchanged."
            name="About Width"
          >
            Width
          </Hint>
          <ValueSlider
            id="xf-width"
            label="Stereo width"
            value={width}
            min={STEREO_WIDTH.min}
            max={STEREO_WIDTH.max}
            step={0.01}
            wide
            detents={STEREO_WIDTH_DETENTS.map(({ value }) => ({ value, label: stereoWidthLabel(value, shape) }))}
            snap={0.04}
            disabled={missing}
            format={(v) => `${stereoWidthLabel(v, shape)} / ${shape === "flat" ? "side" : "highs"} ${stereoWidthSideDb(v)}`}
            title="Side gain 0 to 2 (1 is unchanged)"
            onChange={(v, mode) => edit((c) => ({ ...c, width: v }), mode)}
            onEnd={() => st.endStageDrag("crossfeed")}
          />
        </div>
        <div className="row">
          <Hint className="k" text="Where the width acts." name="About Width shape">
            Width shape
          </Hint>
          <Seg<StereoWidthShape>
            label="Width shape"
            value={shape}
            disabled={missing}
            onChange={(v) => edit((c) => ({ ...c, width_shape: v }))}
            options={STEREO_WIDTH_SHAPES.map((o) => [o.shape, o.label, o.title] as [StereoWidthShape, string, string])}
          />
        </div>
        {shape === "above_bass" && (
          <div className="row">
            <label className="k" htmlFor="xf-width-corner">Width corner</label>
            <ValueSlider
              id="xf-width-corner"
              label="Width corner"
              value={cornerHz}
              {...WIDTH_CORNER_HZ}
              step={5}
              log
              disabled={missing}
              format={(v) => `${Math.round(v)} Hz`}
              title="200 to 2000 Hz"
              onChange={(v, mode) => edit((c) => ({ ...c, width_corner_hz: v }), mode)}
              onEnd={() => st.endStageDrag("crossfeed")}
            />
          </div>
        )}
        <div className="row">
          <Hint className="k" text="Removes the side (left minus right) below the corner, 12 dB per octave, so the deep bass plays the same in both ears. The centre never changes. Works with any crossfeed and width." name="About Mono bass">
            Mono bass
          </Hint>
          <label className={"ups-check" + (missing ? " disabled" : "")} title="Make the deep bass mono">
            <input type="checkbox" checked={monoBass} disabled={missing} onChange={(e) => edit((c) => ({ ...c, mono_bass: e.target.checked }))} />
            <span>On</span>
          </label>
          <ValueSlider
            id="xf-mono-bass"
            label="Mono bass corner"
            value={bassHz}
            min={MONO_BASS_HZ.min}
            max={MONO_BASS_HZ.max}
            step={1}
            log
            disabled={missing || !monoBass}
            format={(v) => `below ${Math.round(v)} Hz`}
            title="40 to 300 Hz"
            onChange={(v, mode) => edit((c) => ({ ...c, mono_bass_hz: v }), mode)}
            onEnd={() => st.endStageDrag("crossfeed")}
          />
        </div>
        {binaural && ([
          ["binaural_left_trim_db", "Left ear trim", "xf-left-trim"],
          ["binaural_right_trim_db", "Right ear trim", "xf-right-trim"],
        ] as const).map(([field, label, id]) => (
          <div className="row" key={field}>
            <Hint as="label" className="k" htmlFor={id} text="Adjust this ear after stereo width.">
              {label}
            </Hint>
            <ValueSlider
              id={id}
              label={label}
              value={shown[field] ?? 0}
              min={BINAURAL_TRIM.min}
              max={BINAURAL_TRIM.max}
              step={0.1}
              disabled={missing}
              format={(v) => `${fmtDb(v, 1)} dB`}
              title="Ear level after stereo width, −12 to +12 dB"
              onChange={(v, mode) => edit((c) => ({ ...c, [field]: v }), mode)}
              onEnd={() => st.endStageDrag("crossfeed")}
            />
          </div>
        ))}
        <InlineError slot="crossfeed" />
        <div className="facts">
          {!editingBinaural && (
            <div
              className="fact"
              title="The gain the stage applies so music is as loud with crossfeed on as off (A-weighted, for typical stereo). The width is not compensated. The stage is never turned down for safety, and the EQ preamp does not change for it."
            >
              <div className="k">Level</div>
              <div className="v">{fmtDb(levelDb, 1)} dB</div>
            </div>
          )}
          {!editingBinaural && (
            <div
              className="fact"
              title="The most the stage can ever raise a peak, for a rare signal built to hit it (full-scale channels in opposite polarity). No signal goes higher, and music almost never gets close. The limiter and the output headroom catch it if it does. Typical peak shows what music usually does."
            >
              <div className="k">Worst-case peak</div>
              <div className="v">{fmtDb(peakDb, 1)} dB</div>
            </div>
          )}
          <div
            className="fact"
            title={typicalPeakDb === null
              ? "Not computed for binaural."
              : "How much the peaks of typical stereo music rise or fall through the stage, level included: pink noise with the left-right similarity of typical stereo, peak out over peak in. Worst-case peak is the limit no signal can pass."}
          >
            <div className="k">Typical peak</div>
            <div className="v">{typicalPeakDb === null ? "Unavailable" : `${fmtDb(typicalPeakDb, 1)} dB`}</div>
          </div>
          {(widthOn || monoBass) && !editingBinaural && (
            <div className="fact" title="How much louder or quieter typical stereo music plays through the stage (A-weighted, level included). Mono music does not change with the width or mono bass.">
              <div className="k">Loudness</div>
              <div className="v">{fmtDb(loudDb, 1)} dB</div>
            </div>
          )}
          {hasXf && !editingBinaural && (
            <div className="fact" title="Low-frequency separation before width and mono bass">
              <div className="k">Base separation</div>
              <div className="v">{feedDb.toFixed(1)} dB</div>
            </div>
          )}
          <div className="fact" title="The sample rate this response is computed at">
            <div className="k">At</div>
            <div className="v">{fmtRate(rate)}</div>
          </div>
        </div>
        <CrossfeedPlot config={preview} rate={rate} on={on && preview === shown} />
      </div>
    </section>
  );
}

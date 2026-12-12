import { useId, useState } from "react";
import { NumberInput } from "../../components/NumberInput";
import { Info } from "../../components/Icons";
import { MAX_STAGE_OVERLAP_FRAMES, MIN_STAGE_OVERLAP_FRAMES, STAGE_OVERLAP_PRESETS, stageOverlapNote, validStageOverlapFrames } from "../../lib/harmonics/stageOverlap";
import { store, useApp } from "../../store/store";

export function HarmonicsStageOverlap() {
  const frames = useApp((s) => s.config?.stage_overlap_frames ?? 0);
  const status = useApp((s) => s.status);
  const [custom, setCustom] = useState(false);
  const [saving, setSaving] = useState(false);
  const [info, setInfo] = useState(false);
  const id = useId();
  const useCustom = custom || (frames !== 0 && !STAGE_OVERLAP_PRESETS.some((preset) => preset === frames));
  const disabled = saving || !status?.stage_overlap;
  const note = stageOverlapNote(frames, status, saving);

  const save = async (next: number) => {
    setSaving(true);
    const ok = await store().setStageOverlapFrames(next);
    setSaving(false);
    return ok;
  };

  return (
    <>
      <div className="row">
        <label htmlFor={id} className="k">Stage overlap</label>
        <div className="row-ctl">
          <select
            id={id}
            className="plain"
            value={useCustom ? "custom" : frames}
            disabled={disabled}
            onChange={async (e) => {
              const choice = e.target.value;
              if (choice === "custom") setCustom(true);
              else if (Number(choice) === frames || await save(Number(choice))) setCustom(false);
            }}
          >
            <option value={0}>Off</option>
            {STAGE_OVERLAP_PRESETS.map((preset) => <option key={preset} value={preset}>{preset} frames</option>)}
            <option value="custom">Custom</option>
          </select>
          <button type="button" className="icon-btn" aria-label="About stage overlap" aria-expanded={info} aria-controls={`${id}-info`} onClick={() => setInfo(!info)}>
            <Info />
          </button>
          <span className="hint" role="status">{note}</span>
        </div>
      </div>
      {useCustom && (
        <OverlapFramesField
          key={frames}
          frames={frames || STAGE_OVERLAP_PRESETS[1]}
          requested={frames}
          disabled={disabled}
          onApply={(next) => void save(next)}
        />
      )}
      <p className="stage-note" id={`${id}-info`} hidden={!info}>
        Stage overlap lets upsampling and Harmonics run at the same time on the main stereo DSP path.
        It needs active upsampling, Harmonics, channel workers, and at least four CPU threads. Direct and A/B playback use the usual path.
        The buffer accepts {MIN_STAGE_OVERLAP_FRAMES} to {MAX_STAGE_OVERLAP_FRAMES} input frames and may be limited by the engine’s processing block.
        Larger buffers add more playback delay. The engine includes this delay in its total latency.
      </p>
    </>
  );
}

function OverlapFramesField({ frames, requested, disabled, onApply }: { frames: number; requested: number; disabled: boolean; onApply: (frames: number) => void }) {
  const [input, setInput] = useState(String(frames));
  const value = Number(input);
  const valid = validStageOverlapFrames(value);
  return (
    <form className="row" onSubmit={(e) => {
      e.preventDefault();
      if (!disabled && valid && value !== requested) onApply(value);
    }}>
      <label className="field">
        <span className="lbl">Input frames</span>
        <NumberInput
          value={value}
          min={MIN_STAGE_OVERLAP_FRAMES}
          max={MAX_STAGE_OVERLAP_FRAMES}
          step={1}
          format={(v) => String(Math.round(v))}
          disabled={disabled}
          onCommit={(v) => setInput(String(Math.round(v)))}
        />
      </label>
      <button type="submit" className="btn small" disabled={disabled || value === requested}>Apply</button>
    </form>
  );
}

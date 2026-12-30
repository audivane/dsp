import { store, useApp } from "../../store/store";

export function ExpertSetting({ disabled }: { disabled: boolean }) {
  const enabled = useApp((s) => s.config?.custom_circuit_expert ?? false);
  const native = ["web", "tauri"].includes(store().transport.kind);
  return <>
    <label className="check harm-dc">
      <input type="checkbox" checked={enabled} disabled={disabled || !native}
        onChange={(event) => void store().setCustomCircuitExpert(event.target.checked)} />
      Allow Expert circuits on this machine
    </label>
    <p className="stage-note">{native
      ? "Expert playback supports one circuit on the main stereo path and requires a channel worker. Larger circuits may cause dropouts."
      : "Expert circuits require the native engine."}</p>
  </>;
}

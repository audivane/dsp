import { useEffect, useRef, useState } from "react";
import { fileName } from "../../lib/chain";
import { errorText } from "../../store/shared";
import { inspectPhysicalDesign } from "../files/api";
import type { useFileEditor } from "../files/FileSession";
import { PhysicalEditor } from "./PhysicalEditor";

export function PhysicalExport({ file }: { file: NonNullable<ReturnType<typeof useFileEditor>> }) {
  const { library, options: { physical, imported, physical_design } } = file;
  const [pending, setPending] = useState("");
  const [error, setError] = useState("");
  const request = useRef(0);
  useEffect(() => () => { ++request.current; }, []);

  async function select(path: string) {
    const id = ++request.current;
    setError("");
    setPending(path);
    try {
      const source = path ? await inspectPhysicalDesign(path) : undefined;
      if (id !== request.current) return;
      file.setResult(undefined);
      file.setOptions(current => ({
        ...current, imported: source,
        physical: source ? { enabled: true, path, drive_db: -12, trim_db: -24, compensated: source.compensated } : undefined,
        physical_design: source ? { digest: source.digest, design: source.design } : undefined,
        match_level: source ? true : undefined,
      }));
    } catch (e) {
      if (id === request.current) setError(typeof e === "string" ? e : errorText(e));
    } finally {
      if (id === request.current) setPending("");
    }
  }

  return (
    <fieldset className="panel file-options" disabled={!!file.busy || !!pending}>
      <div className="row">
        <h2>File preprocessing</h2>
        <span className="hint">{file.track?.name ?? "Open a track in Files to choose a physical design."}</span>
      </div>
      {file.track && <>
        <div className="file-line">
          <label>Physical design
            <select className="plain library-select" value={pending || physical?.path || ""}
              disabled={!physical && !library?.physical?.length}
              onChange={e => void select(e.target.value)}>
              <option value="">Current chain</option>
              {physical && !library?.physical?.includes(physical.path) &&
                <option disabled value={physical.path}>{fileName(physical.path)} (unavailable)</option>}
              {library?.physical?.map(path => <option key={path} value={path}>{fileName(path)}</option>)}
            </select>
          </label>
          {!library?.physical?.length && <span className="hint">No physical designs available.</span>}
        </div>
        {pending && <span role="status" className="hint">Reading design…</span>}
        {error && <span role="alert" className="notice warn">{error}</span>}
        {physical && <>
          {imported && physical_design && <PhysicalEditor key={imported.digest} source={imported}
            value={physical_design.design} change={design => file.update({ physical_design: { ...physical_design, design } })} />}
          <div className="file-line">
            <label>Drive {physical.drive_db} dB <input type="range" min="-36" max="0" step="0.5" value={physical.drive_db}
              onChange={e => file.update({ physical: { ...physical, drive_db: e.target.valueAsNumber } })} /></label>
            <label><input type="checkbox" checked={file.options.match_level ?? true}
              onChange={e => file.update({ match_level: e.target.checked })} />Match source level</label>
            {file.options.match_level === false && <label>Speaker trim {physical.trim_db} dB
              <input type="range" min="-60" max="0" step="0.5" value={physical.trim_db}
                onChange={e => file.update({ physical: { ...physical, trim_db: e.target.valueAsNumber } })} />
            </label>}
          </div>
          <span className="hint">Full simulation replaces the virtual speaker for this export. It can take longer than playback.</span>
        </>}
        {file.options.mode === "original" && <span className="hint">Original bypasses file effects.</span>}
      </>}
    </fieldset>
  );
}

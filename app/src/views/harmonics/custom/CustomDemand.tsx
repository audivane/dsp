import { useState } from "react";
import type { HarmonicsConfig } from "../../../api/generated";
import { CUSTOM_TEXT, muteReason } from "../../../lib/harmonics/customCircuit";
import type { HarmonicsPath } from "../../../lib/harmonics/harmonicsDevices";
import { customDemand } from "../../../lib/harmonics/customDemand";
import { errorText } from "../../../store/shared";
import { store, useApp } from "../../../store/store";

export function CustomDemand({ path, stage, pending }: {
  path: HarmonicsPath; stage: HarmonicsConfig; pending: boolean;
}) {
  const status = useApp((s) => s.conn === "up" && s.statusEpoch === s.connEpoch && s.configEpoch === s.connEpoch ? s.status : null);
  const [resetting, setResetting] = useState(false);
  const [failure, setFailure] = useState<string>();
  const busy = pending || status?.custom_circuit_edit?.state === "pending" || !!status?.custom_circuit_faults?.some((lane) => lane.swap);
  const demand = customDemand(path, stage, status);
  if (!demand) return null;
  const { mute } = demand;
  if (mute) {
    const overload = mute.reason === "overload";
    const resume = async () => {
      setResetting(true);
      setFailure(undefined);
      try { await store().harmonicsCustomReset(); }
      catch (err) { setFailure(errorText(err)); }
      finally { setResetting(false); }
    };
    return <div className="notice warn cc-mute" role="alert">
      <span>{overload ? "Output muted." : CUSTOM_TEXT.muted} {muteReason(mute)}</span>
      <button type="button" className="btn small" disabled={busy || resetting} onClick={resume}>{overload ? "Reset all custom circuits and resume" : "Reset all custom circuits"}</button>
      {failure && <span>{failure}</span>}
    </div>;
  }
  return null;
}

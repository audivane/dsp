import { Seg } from "../../components/Seg";
import { desktopFiles } from "../../store/mainView";
import { store, useApp } from "../../store/store";

/** Both comparisons share an entry point. Each owns its playback clock. */
export function ComparisonMode() {
  const available = useApp(s => desktopFiles(s.transport) && !s.music && s.blindRun?.phase !== "running");
  const view = useApp(s => s.view);
  if (!available) return null;
  return (
    <Seg<"ab" | "codec"> label="Compare source" value={view === "codec" ? "codec" : "ab"}
      options={[["ab", "Live DSP"], ["codec", "File passage"]]}
      onChange={id => store().setView(id)} />
  );
}

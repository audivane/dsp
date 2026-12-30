import { useApp } from "../store/store";
import { fmtDb } from "../lib/format";

/** "−1.5 dB held" next to the volume, only while the virtual DAC holds headroom.
 *  From `Status.limiter_held_db`, so it shows without the meters too (the
 *  tray popup with the main window closed). */
export function HeldHeadroomTag() {
  // Tenths of a dB: the status changes in the limiter's 0.5 dB steps.
  const held = useApp((s) => Math.round((s.status?.limiter_held_db ?? 0) * 10) / 10);
  if (!(held > 0)) return null;
  return (
    <span className="held mono" title="Virtual DAC headroom: the level plays this much lower because the music's peaks (after EQ and room correction) need it, learned by the output. Turning the volume down gives it back unless the Circuit Lab volume sits at a pot or after the path.">
      {fmtDb(-held, 1)} dB held
    </span>
  );
}

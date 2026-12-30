import { fmtDb, fmtSignedFixed } from "../../lib/format";
import { onCanvasScaleChange } from "../../lib/plot/canvasScale";
import { liveFrameDue } from "../../lib/plot/frameCap";
import { meterStore, type MeterFrame } from "../../store/meters";
import { spectrumStore, type SpectrumFrame } from "../../store/spectrum";
import { discontinuity, EXPIRE_MS, SpectrumHistory } from "./history";
import { createPlots } from "./plots";
import type { VisualizerPrefs } from "./preferences";

export interface Controls extends VisualizerPrefs {
  frozen: boolean;
}

function levelDisplay(row: HTMLElement) {
  const peakLabel = row.querySelector<HTMLElement>(".viz-peak")!;
  const rmsLabel = row.querySelector<HTMLElement>(".viz-rms")!;
  const format = (v?: number) => v == null || !Number.isFinite(v) ? "–" : v <= -120 ? "−∞" : fmtDb(v);
  const percent = (v?: number) => (v != null && Number.isFinite(v) ? Math.max(0, Math.min(1, 1 + v / 60)) : 0) * 100 + "%";
  return (peak?: number, rms?: number) => {
    peakLabel.textContent = format(peak);
    rmsLabel.textContent = format(rms);
    row.style.setProperty("--peak", percent(peak));
    row.style.setProperty("--rms", percent(rms));
    row.classList.toggle("over", peak != null && peak >= 0);
  };
}

function gauge(root: HTMLElement, phase: boolean) {
  const label = root.querySelector<HTMLElement>(".viz-value")!;
  const marker = root.querySelector<HTMLElement>(".viz-marker")!;
  return (value?: number | null) => {
    if (value == null || !Number.isFinite(value)) {
      label.textContent = "–";
      marker.hidden = true;
      return;
    }
    label.textContent = phase ? fmtSignedFixed(value, 2) : Math.round(value * 100) + "%";
    marker.hidden = false;
    marker.style.left = (phase ? (1 + value) * 50 : value * 100) + "%";
  };
}

/** Canvas animation stays outside React. Only fresh reports change the readouts. */
export function connectVisualizer(root: HTMLElement, initial: Controls, onThaw: () => void) {
  const graph = root.querySelector<HTMLCanvasElement>(".viz-graph")!;
  const scope = root.querySelector<HTMLCanvasElement>(".viz-scope")!;
  const plots = createPlots(graph, scope);
  const levels = Array.from(root.querySelectorAll<HTMLElement>(".viz-channel"), levelDisplay);
  const correlation = gauge(root.querySelector<HTMLElement>(".viz-correlation")!, true);
  const side = gauge(root.querySelector<HTMLElement>(".viz-side")!, false);
  const unavailable = root.querySelector<HTMLElement>(".viz-unavailable")!;
  let graphShown = true;
  const stream = watchVisualizer(initial,
    (history, controls, refreshStereo) => {
      if (graphShown) plots.spectrum(history, controls);
      if (!refreshStereo) return;
      plots.stereo(history);
      const stereo = history.frame?.spectrum.stereo;
      correlation(stereo?.correlation);
      side(stereo?.side_fraction);
      unavailable.hidden = !history.frame || !!stereo;
    },
    (frame) => {
      const m = frame?.meters;
      levels.forEach((show, i) => show(m?.peak_db[i], m?.rms_db[i]));
    },
    onThaw,
  );
  const observer = typeof IntersectionObserver === "undefined" ? null : new IntersectionObserver(entries => {
    for (const entry of entries) {
      if (entry.target === graph) graphShown = entry.isIntersecting;
      if (entry.target === root) stream.setVisible(entry.isIntersecting);
    }
    if (graphShown) stream.redraw();
  });
  observer?.observe(graph);
  observer?.observe(root);
  function resizePlots() {
    plots.resize();
    stream.redraw();
  }
  const resize = new ResizeObserver(resizePlots);
  resize.observe(graph);
  resize.observe(scope);
  const scale = onCanvasScaleChange(resizePlots);
  const skin = new MutationObserver(() => {
    plots.recolor();
    stream.redraw();
  });
  skin.observe(document.documentElement, { attributes: true, attributeFilter: ["data-skin"] });
  return {
    update: stream.update,
    reset: stream.reset,
    dispose() {
      stream.dispose();
      observer?.disconnect();
      resize.disconnect();
      scale();
      skin.disconnect();
    },
  };
}

export function watchVisualizer(
  initial: Controls,
  draw: (history: SpectrumHistory, controls: Controls, refreshStereo: boolean) => void,
  drawLevels: (frame: MeterFrame | null) => void,
  onThaw?: () => void,
) {
  const history = new SpectrumHistory();
  let controls = initial;
  let last: SpectrumFrame | null = null;
  let meters: MeterFrame | null = null;
  // Timestamps continue to advance while frozen. Keep the snapshot only
  // while its source still has the same rate, epoch and live reports.
  let meterAt = -Infinity;
  let paintedMeters: MeterFrame | null | undefined;
  let dirty = true;
  let visible = true;
  let raf = 0;
  let expiry = 0;
  let spectrumAt = -Infinity;
  let levelsAt = -Infinity;
  let refreshStereo = true;
  let expiresAt = Infinity;

  function wake() {
    if (visible && !raf && !document.hidden) raf = requestAnimationFrame(paint);
  }
  function redraw() {
    refreshStereo = true;
    requestDraw();
  }
  function requestDraw() {
    dirty = true;
    wake();
  }
  function thaw() {
    if (!controls.frozen) return;
    controls = { ...controls, frozen: false };
    onThaw?.();
  }
  function reset() {
    thaw();
    history.clear();
    last = meters = null;
    paintedMeters = undefined;
    levelsAt = -Infinity;
    window.clearTimeout(expiry);
    expiresAt = Infinity;
    cancelAnimationFrame(raf);
    raf = 0;
    redraw();
  }
  function paint(now: number) {
    raf = 0;
    if (!visible || document.hidden) return;
    const time = performance.now();
    if (last && time - last.at >= EXPIRE_MS) {
      thaw();
      last = null;
      history.clear();
      refreshStereo = dirty = true;
    }
    if (meters && time - meterAt >= EXPIRE_MS) meters = null;
    // First signal and control changes paint immediately. Keep subsequent
    // reports on the animation cadence regardless of meter arrival times.
    const animate = !controls.frozen && !!last;
    if (dirty || (animate && liveFrameDue(now, spectrumAt))) {
      const fresh = !controls.frozen && last !== history.frame;
      if (fresh && last) history.push(last, controls);
      history.advance(time, controls, controls.frozen);
      draw(history, controls, refreshStereo || fresh);
      refreshStereo = dirty = false;
      spectrumAt = now;
    }
    if (paintedMeters !== meters && (!meters || liveFrameDue(now, levelsAt))) {
      drawLevels(meters);
      paintedMeters = meters;
      levelsAt = now;
    }
    if (animate || paintedMeters !== meters) wake();

    // A frozen image still expires if its source stops. The animation
    // already checks expiry while running, so it needs no timer.
    const deadline = animate ? Infinity : Math.min(last?.at ?? Infinity, meters ? meterAt : Infinity) + EXPIRE_MS;
    if (expiresAt !== deadline) {
      window.clearTimeout(expiry);
      expiresAt = deadline;
      if (Number.isFinite(deadline)) expiry = window.setTimeout(wake, Math.ceil(deadline - time));
    }
  }

  const offFrame = spectrumStore.onFrame(() => {
    if (document.hidden) return;
    const next = spectrumStore.latest!;
    if (last && discontinuity(last, next)) reset();
    last = next;
    if (!controls.frozen) {
      if (!history.frame) requestDraw();
      else wake();
    }
  });
  const offClear = spectrumStore.onClear(reset);
  const offMeters = meterStore.onChange(() => {
    const next = meterStore.latest;
    if (!next) return reset();
    meterAt = next.at;
    if (controls.frozen || document.hidden) return;
    // Repeated idle or constant meter values need no more layout work.
    const old = meters?.meters;
    if (old && [0, 1].every(i => old.peak_db[i] === next.meters.peak_db[i] && old.rms_db[i] === next.meters.rms_db[i])) return;
    meters = next;
    wake();
  });
  document.addEventListener("visibilitychange", reset);
  wake();

  return {
    setVisible(show: boolean) {
      if (show === visible) return;
      visible = show;
      if (show) redraw();
      else {
        cancelAnimationFrame(raf);
        raf = 0;
        window.clearTimeout(expiry);
        expiresAt = Infinity;
      }
    },
    update(next: Controls) {
      // A report can arrive between paints. Freeze exactly the values
      // already on screen, even if a newer report is waiting to be drawn.
      if (!controls.frozen && next.frozen) meters = paintedMeters ?? null;
      const resuming = controls.frozen && !next.frozen;
      controls = next;
      if (resuming) reset();
      if (controls.frozen && !history.frame) thaw();
      requestDraw();
    },
    reset,
    redraw,
    dispose() {
      offFrame();
      offClear();
      offMeters();
      document.removeEventListener("visibilitychange", reset);
      cancelAnimationFrame(raf);
      window.clearTimeout(expiry);
    },
  };
}

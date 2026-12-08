// Screenshots of the mock-transport app for the website and README.
// Usage: npm run build && npm run screenshots:showcase -- <outDir> [--skins light,dark]
// Add --set readme for the README captures, or --shots app,harmonics to select a subset.
//
// Every shot runs the real UI against the in-memory mock daemon (no engine,
// no audio): a split L/R EQ with no overlays, the live (simulated) spectrum,
// meters, upsampling plots and scripted view selections. Output: PNG files
// named `<shot>-<skin>.png` at 2x device scale by default.
import { preview } from "vite";
import { availableParallelism } from "node:os";
import { chromium } from "@playwright/test";
import { mkdirSync } from "node:fs";
import { resolve } from "node:path";

const args = process.argv.slice(2);
const opt = (name, def) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : def;
};
const outDir = resolve(args.find((a, i) => !a.startsWith("--") && !(i > 0 && args[i - 1].startsWith("--"))) ?? "test-results/showcase");
const skins = opt("--skins", "light,dark").split(",");
const scale = Number(opt("--scale", "2"));
mkdirSync(outDir, { recursive: true });

const QUERY = "split&overlays=none";
const WEBSITE_SHOTS = [
  // The EQ plot alone (axes, curves, spectrum; no hint or legend row): front-page visual.
  { name: "eq-graph", view: "eq", viewport: [1240, 780], clip: ".eq-view .graph-stage", closeEditor: true },
  // The status bar: rate path, DSP load, L/R peak meters and clip indicators.
  { name: "status", view: "eq", viewport: [1180, 760], clip: "footer.status", closeEditor: true },
  // Measured upsampler response: transition, full range and impulse.
  { name: "upsampling", view: "ups", viewport: [1440, 1100], clip: ".ups-plots", prepare: customRecommended },
  // Custom Kaiser editor with Stop at Nyquist, cost table, transition and
  // impulse response. Advanced stays shut.
  { name: "upsampling-custom", view: "ups", viewport: [1440, 2000], clip: "section.view", clipTo: ".ups-plots", prepare: customRecommended },
  // The full window: sidebar signal path, spectrum behind the EQ, status bar meters.
  // Harmonics plays a stock system, so the sidebar shows it on.
  { name: "app", view: "eq", viewport: [1440, 900], clip: null, closeEditor: true, prepare: harmonicsOn },
  // The full window on the custom Kaiser upsampler: the home page's Upsampling visual.
  { name: "app-upsampling", view: "ups", viewport: [1440, 900], clip: null, prepare: customRecommended },
];

const README_SHOTS = [
  WEBSITE_SHOTS.find((shot) => shot.name === "app"),
  { name: "upsampling", view: "ups", viewport: [1440, 2000], clip: "section.view", clipTo: ".ups-plots", prepare: customRecommended },
  { name: "upsampling-plots", view: "ups", viewport: [1440, 1100], clip: ".ups-plots", prepare: customRecommended },
  { name: "harmonics", view: "harmonics", viewport: [1440, 960], prepare: stockTriode },
  { name: "harm-analysis", view: "harmonics", viewport: [1440, 1100], clip: ".harm-analysis > .harm-panel-head", clipTo: ".harm-stat-groups", prepare: stockPushPull },
  { name: "harm-output", view: "harmonics", viewport: [1440, 900], clip: ".harm-output-response", prepare: stockPushPull },
  { name: "harm-live", view: "harmonics", viewport: [1440, 900], clip: ".harm-live-spectrum", prepare: stockPushPull },
  { name: "harm-history", view: "harmonics", viewport: [1440, 900], clip: ".harm-live-history", prepare: stockPushPull, settleMs: 24_000 },
  { name: "harm-spectrum", view: "harmonics", viewport: [1440, 1000], clip: ".harm-spectrum", prepare: stockPushPull },
  { name: "harm-level", view: "harmonics", viewport: [1440, 900], clip: ".harm-plot-section:has(#harm-sweep-freq)", prepare: stockPushPull },
  { name: "harm-freq", view: "harmonics", viewport: [1440, 900], clip: ".harm-plot-section:has(#harm-sweep-level)", prepare: stockPushPull },
  { name: "harm-transfer", view: "harmonics", clip: '.miniplot:has(svg[aria-label^="Transfer curve"])', prepare: triodeCurve },
  { name: "harm-flux", view: "harmonics", clip: 'details:has(> summary:has-text("Gapped output transformer"))', prepare: transformerCore },
  { name: "harm-sag", view: "harmonics", clip: '.miniplot:has(svg[aria-label^="Input level and the level the curve sees"])', prepare: pushPullSag },
  { name: "harm-tape", view: "harmonics", clip: '.miniplot:has(svg[aria-label^="Output against input for one cycle"])', prepare: tapeLoop },
  { name: "stereo-image", view: "crossfeed", viewport: [1200, 880], clip: "section.view", clipTo: ".view .panel", prepare: measuredCrossfeed },
  { name: "pitch", view: "pitch", viewport: [1200, 900], clip: "section.view", clipTo: ".view .panel:last-child", prepare: oneSemitone },
  { name: "blind-test", view: "eq", viewport: [1280, 1250], clip: "section.view", clipTo: ".blind-setup", prepare: compareEq },
];

const shotSet = opt("--set", "website");
if (shotSet !== "website" && shotSet !== "readme") throw new Error(`Unknown screenshot set: ${shotSet}`);
const selected = opt("--shots", "").split(",").filter(Boolean);
const shots = (shotSet === "readme" ? README_SHOTS : WEBSITE_SHOTS).filter((shot) => !selected.length || selected.includes(shot.name));
if (shots.length === 0) throw new Error("No matching screenshots");

async function stockTriode(page) {
  await loadSystem(page, "Single-ended triode amp");
}

async function stockPushPull(page) {
  // The mock generates harmonic products for fitted layers. Use them as an
  // illustrative residual in these captures of the Analysis panel.
  await page.evaluate(() => {
    const daemon = window.avdspShell.daemon;
    const handle = daemon.handle.bind(daemon);
    daemon.handle = (method, params) => {
      const result = handle(method, params);
      if (method !== "harmonics_live" || result.state !== "playing") return result;
      return { ...result, nonlinear_db: result.added_db, nonlinear_spectrum: result.added };
    };
  });
  await loadSystem(page, "Push-pull tube power amp");
  await page.locator(".harm-live-spectrum canvas").waitFor();
  await page.waitForFunction(() => !!document.querySelector(".harm-live-history .harm-live-residual")?.getAttribute("d"));
}

async function loadSystem(page, name) {
  await page.locator(".sys-btn").click();
  await page.getByRole("button", { name, exact: true }).click();
  const replace = page.getByRole("button", { name: "Replace", exact: true });
  if (await replace.count()) await replace.click();
  await page.locator(".sp-grid").getByText(name, { exact: true }).first().waitFor();
  await page.locator(".harm-stat-group.sine").waitFor();
}

// Load a stock system in Harmonics, make sure the stage is on, turn the room
// correction off, then return to the EQ view with its editor closed.
async function harmonicsOn(page) {
  const side = page.getByRole("navigation", { name: "Signal path" });
  await side.locator(".nav-main").filter({ hasText: "Harmonics" }).click();
  await loadSystem(page, "Class AB solid-state power amp");
  const power = side.getByRole("button", { name: "Harmonics on", exact: true });
  if (await power.getAttribute("aria-pressed") !== "true") await power.click();
  await page.waitForFunction(() => window.avdsp.getState().config.chain.harmonics?.enabled);
  // Leave only the crossfeed impulse response on in Convolution.
  const room = side.locator(".slot").filter({ hasText: "Living room" }).locator("button.pwr");
  if (await room.getAttribute("aria-pressed") === "true") await room.click();
  await side.locator(".nav-sub").filter({ hasText: "1 of 2 filters" }).waitFor();
  // Save into the mock's preset so the header shows no unsaved changes.
  await page.locator(".top").getByRole("button", { name: "Save", exact: true }).click();
  await page.waitForFunction(() => !document.querySelector(".top .dirty, .top [class*=unsaved]"));
  await side.locator(".nav-main").filter({ hasText: "Parametric EQ" }).click();
  const close = page.getByRole("button", { name: "Close editor" });
  if (await close.count()) await close.click();
}

async function openSineExplainer(page) {
  await page.locator(".approx .harm-explain summary").filter({ hasText: "does to a sine" }).click();
}

async function triodeCurve(page) {
  await loadSystem(page, "Single-ended triode amp");
  await page.getByRole("button", { name: "Approximation", exact: true }).click();
  await openSineExplainer(page);
  await page.getByRole("checkbox", { name: "Bend ×10" }).check();
}

async function transformerCore(page) {
  await loadSystem(page, "Single-ended triode amp, direct coupled");
  const part = page.locator('details:has(> summary:has-text("Gapped output transformer"))');
  if (await part.getAttribute("open") === null) await part.locator("summary").click();
}

async function pushPullSag(page) {
  await loadSystem(page, "Push-pull tube power amp");
  await openSineExplainer(page);
}

async function tapeLoop(page) {
  await loadSystem(page, "Mastering tape");
  await openSineExplainer(page);
}

async function measuredCrossfeed(page) {
  await page.getByRole("button", { name: "Binaural (measured)", exact: true }).click();
  await page.getByRole("button", { name: "Choose file…" }).click();
  await page.getByRole("button", { name: "Apply binaural" }).click();
  const power = page.locator(".view-head .stage-pwr");
  if (await power.getAttribute("aria-pressed") !== "true") await power.click();
  await page.waitForFunction(() => {
    const crossfeed = window.avdsp.getState().config.chain.crossfeed;
    return crossfeed?.enabled && crossfeed.mode === "binaural";
  });
}

async function oneSemitone(page) {
  await page.getByTitle("Up one semitone (100 cents)").click();
}

async function compareEq(page) {
  await page.locator(".view-head .compare-btn").click();
  await page.locator(".top .ab-label").click();
  await page.locator("#ab-title").waitFor();
}

async function customRecommended(page) {
  await page.getByRole("group", { name: "Filter design" }).getByRole("button", { name: "Custom" }).click();
  await page.getByRole("button", { name: "Recommended", exact: true }).click();
  await page.waitForSelector(".ups-plots canvas");
  const cutoff = page.getByRole("button", { name: "Stop at Nyquist", exact: true });
  if (await cutoff.getAttribute("aria-pressed") !== "true") await cutoff.click();
  await page.waitForFunction(() => window.avdsp.getState().config.chain.upsampler.design?.cutoff?.mode === "nyquist_stop");
}

const server = await preview({ preview: { port: 1432, strictPort: false }, logLevel: "warn" });
const url = server.resolvedUrls.local[0];
const browser = await chromium.launch();
const errors = [];
// Each shot gets its own browser context, so shots run in parallel: the
// settle waits dominate, not CPU. AUDIVANE_CPUS (or the CPU count) sizes the pool.
const jobs = skins.flatMap((skin) => shots.map((shot) => ({ skin, shot })));
const poolSize = Math.max(1, Math.min(6, Number(process.env.AUDIVANE_CPUS) || Math.floor(availableParallelism() / 2), jobs.length));
async function capture({ skin, shot }) {
  const [w, h] = shot.viewport ?? [1440, 900];
  const ctx = await browser.newContext({ viewport: { width: w, height: h }, deviceScaleFactor: scale });
  await ctx.addInitScript(([s, v]) => {
    localStorage.setItem("avdsp-skin", s);
    localStorage.setItem("avdsp-ui", JSON.stringify({ view: v, autoPreamp: true }));
    localStorage.setItem("avdsp-upsampling-advanced", "0");
  }, [skin, shot.view]);
  const page = await ctx.newPage();
  page.on("pageerror", (e) => errors.push(`${skin} ${shot.name}: ${e.message}`));
  page.on("console", (m) => m.type() === "error" && errors.push(`${skin} ${shot.name}: ${m.text()}`));
  await page.goto(`${url}?${QUERY}`);
  await page.waitForSelector(".app");
  if (shot.closeEditor) {
    const close = page.getByRole("button", { name: "Close editor" });
    if (await close.count()) await close.click();
  }
  if (shot.prepare) await shot.prepare(page);
  if (shot.clip) await page.waitForSelector(shot.clip);
  const toast = page.locator(".toast").getByRole("button", { name: "Dismiss" }).first();
  // The toast can leave on its own while we click: never wait on it.
  if (await toast.isVisible()) await toast.click({ timeout: 2000 }).catch(() => {});
  // Let the simulated meters and spectrum settle.
  await page.waitForTimeout(shot.settleMs ?? 1500);
  const file = resolve(outDir, `${shot.name}-${skin}.png`);
  if (shot.clipTo) {
    // From the top of `clip` to the bottom of `clipTo` (the view head to the plots).
    const start = page.locator(shot.clip).first();
    await start.evaluate((el) => el.scrollIntoView({ block: "start" }));
    const a = await start.boundingBox();
    const b = await page.locator(shot.clipTo).first().boundingBox();
    await page.screenshot({ path: file, animations: "disabled", clip: { x: a.x, y: a.y, width: a.width, height: b.y + b.height - a.y } });
  } else if (shot.clip) await page.locator(shot.clip).first().screenshot({ path: file, animations: "disabled" });
  else await page.screenshot({ path: file, animations: "disabled" });
  console.log(file);
  await ctx.close();
}
try {
  let next = 0;
  await Promise.all(Array.from({ length: poolSize }, async () => {
    while (next < jobs.length) await capture(jobs[next++]);
  }));
} finally {
  await browser.close();
  await server.close();
}
if (errors.length) {
  console.error(errors.join("\n"));
  process.exit(1);
}

// Layout check: captures every main page at wide and narrow sizes and
// pixel-compares two captures, so a narrow-layout change can prove it leaves
// the wide layout untouched.
//
// Usage (after npm run build):
//   npm run layout:check -- capture <dir> [--set wide|narrow|all] [--views eq,harmonics,...] [--sizes 1440x900,...] [--skins dark,light]
//   npm run layout:check -- compare <baseDir> <newDir> [--set wide|narrow|all] [--views ...] [--sizes ...] [--skins ...]
//
// Captures run the mock-transport build at device scale 1 with a frozen
// clock (Playwright's fake timers) and a seeded Math.random, so the mock's
// meters, spectrum and Harmonics history land on the same frame every run.
// Whatever still moves is painted over with a flat colour in the PNG
// (Playwright's screenshot mask), which keeps the layout as it is.
//
// compare exits 1 when any wide capture differs; narrow differences are
// listed, followed by the narrow sideways-overflow report.
import { preview } from "vite";
import { chromium } from "@playwright/test";
import { existsSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { availableParallelism } from "node:os";
import { resolve } from "node:path";

const WIDE = ["1440x900", "1920x1080", "2560x1440", "3840x2160", "901x1200", "1000x700"];
const NARROW = ["360x780", "390x844", "600x960", "768x1024", "900x1200", "844x390"];
// The phone Remote is the home page below 600 px: captured at the compact portrait sizes.
const REMOTE_SIZES = ["360x780", "390x844"];
// Every page the sidebar offers (ViewId in src/store/types.ts), Harmonics in both modes.
const PAGES = ["stems", "opus", "pitch", "crossfeed", "eq", "conv", "ups", "harmonics", "limiter", "out", "routing", "ab", "device", "remote"];
// A series system preset for Harmonics; the source plays at 48 kHz.
const HARMONICS_SYSTEM = "Single-ended triode amp";
const QUERY = "playing=48000";
// What still moves under the frozen clock: the level meters, the stem and
// gain-reduction meters, the live spectrum behind the EQ and the Harmonics
// live plots (their frames depend on rAF timing that differs run to run).
const MASK = [".meters canvas", ".strip-meter-track", ".stem-gr-fill", ".gr-track", ".eq-view .graph-stage canvas", ".harm-live-spectrum canvas", ".harm-live-history"];
// Dotted underlines rasterise with a different dot phase run to run. Drawn
// solid for the capture: decoration only, the layout does not move.
const CAPTURE_CSS = "* { text-decoration-style: solid !important; }";
// Single-threaded software raster: rounded corners and dotted underlines
// otherwise land a pixel differently from run to run.
const RASTER_ARGS = ["--num-raster-threads=1", "--disable-partial-raster", "--disable-gpu", "--disable-lcd-text", "--force-color-profile=srgb"];
const MASK_COLOR = "#ff00ff";
const T0 = Date.UTC(2026, 0, 1, 12, 0, 0);

const args = process.argv.slice(2);
const opt = (name, def) => {
  const i = args.indexOf(name);
  return i >= 0 ? args[i + 1] : def;
};
const positional = args.filter((a, i) => !a.startsWith("--") && !(i > 0 && args[i - 1].startsWith("--")));
const [mode, ...dirs] = positional;
const set = opt("--set", "all");
if (!["wide", "narrow", "all"].includes(set)) usage(`Unknown set: ${set}`);
const skins = opt("--skins", "dark,light").split(",");
const viewFilter = opt("--views", "") ? opt("--views", "").split(",") : null;
const sizeFilter = opt("--sizes", "") ? opt("--sizes", "").split(",") : null;

function usage(msg) {
  if (msg) console.error(msg);
  console.error("Usage: layout-check.mjs capture <dir> | compare <baseDir> <newDir>  [--set wide|narrow|all] [--views a,b] [--sizes WxH,...] [--skins dark,light]");
  process.exit(2);
}

const setOf = (size) => (WIDE.includes(size) ? "wide" : "narrow");
const pageMatches = (page) => !viewFilter || viewFilter.includes(page) || (page.startsWith("harmonics-") && viewFilter.includes("harmonics"));
const fileName = (c) => `${c.page}-${c.skin}-${c.size}.png`;

function plan() {
  const sizes = [...(set !== "narrow" ? WIDE : []), ...(set !== "wide" ? NARROW : [])].filter((s) => !sizeFilter || sizeFilter.includes(s));
  const out = [];
  for (const skin of skins)
    for (const size of sizes)
      for (const page of PAGES) {
        if (!pageMatches(page)) continue;
        if (page === "remote" && !REMOTE_SIZES.includes(size)) continue;
        out.push({ page, skin, size, set: setOf(size) });
      }
  return out;
}

// ---------- capture ----------

async function capture(outDir) {
  mkdirSync(outDir, { recursive: true });
  const jobs = plan();
  if (!jobs.length) usage("Nothing to capture");
  const started = performance.now();
  const server = await preview({ preview: { host: "127.0.0.1", port: 1433, strictPort: false }, logLevel: "warn" });
  const url = server.resolvedUrls.local[0];
  const browser = await chromium.launch({ args: RASTER_ARGS });
  const errors = [];
  const report = [];
  const poolSize = Math.max(1, Math.min(8, Number(process.env.AUDIVANE_CPUS) || Math.floor(availableParallelism() / 2), jobs.length));
  let next = 0;
  try {
    await Promise.all(Array.from({ length: poolSize }, async () => {
      while (next < jobs.length) {
        const job = jobs[next++];
        try {
          report.push(await captureOne(browser, url, outDir, job, errors));
        } catch (e) {
          errors.push(`${fileName(job)}: ${e.message.split("\n")[0]}`);
        }
      }
    }));
  } finally {
    await browser.close();
    await server.close();
  }
  report.sort((a, b) => a.file.localeCompare(b.file));
  writeFileSync(resolve(outDir, "report.json"), JSON.stringify(report, null, 2) + "\n");
  const secs = ((performance.now() - started) / 1000).toFixed(1);
  console.log(`${report.length} of ${jobs.length} captures in ${secs} s (pool ${poolSize}) into ${outDir}`);
  if (errors.length) {
    console.error(errors.join("\n"));
    process.exit(1);
  }
}

async function captureOne(browser, url, outDir, job, errors) {
  const [w, h] = job.size.split("x").map(Number);
  // Compact as in src/lib/layoutClass.ts: narrow, or a short landscape phone.
  const phone = w < 600 || (h < 480 && w < 1000);
  const view = job.page === "remote" ? "eq" : job.page;
  const ctx = await browser.newContext({ viewport: { width: w, height: h }, deviceScaleFactor: 1, reducedMotion: "reduce" });
  try {
    await ctx.addInitScript(([skin, start]) => {
      localStorage.setItem("avdsp-skin", skin);
      localStorage.setItem("avdsp-ui", JSON.stringify({ view: start, autoPreamp: true }));
      localStorage.setItem("avdsp-upsampling-advanced", "0");
      // Seeded Math.random (mulberry32): the mock's noise is the same every run.
      let a = 0x9e3779b9;
      Math.random = () => {
        a = (a + 0x6d2b79f5) | 0;
        let t = Math.imul(a ^ (a >>> 15), 1 | a);
        t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
        return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
      };
    }, [job.skin, phone && job.page !== "remote" ? (view === "eq" ? "device" : "eq") : view]);
    const page = await ctx.newPage();
    const tag = fileName(job);
    page.on("pageerror", (e) => errors.push(`${tag}: ${e.message}`));
    page.on("console", (m) => m.type() === "error" && errors.push(`${tag}: ${m.text()}`));
    await page.clock.install({ time: T0 });
    await page.clock.pauseAt(T0 + 1000);
    await page.goto(`${url}?${QUERY}`);
    await until(page, () => !!document.querySelector(".app .main"), null, "the app");
    // In compact the Remote is home: open the page the way the drawer does.
    if (phone && job.page !== "remote") {
      await page.evaluate((v) => window.avdsp.setView(v), view);
      await until(page, () => !document.querySelector(".main section.remote"), null, "the page");
    }
    if (view === "harmonics") await loadSystem(page);
    // Let the mock's polls, plots and fits settle, then wait for fonts.
    await page.clock.runFor(3000);
    await page.evaluate(() => document.fonts.ready.then(() => undefined));
    await page.evaluate(() => {
      document.querySelectorAll(".toast button").forEach((b) => b.textContent?.trim() === "Dismiss" && b.click());
      (document.activeElement instanceof HTMLElement) && document.activeElement.blur();
    });
    await page.clock.runFor(1000);
    await page.addStyleTag({ content: CAPTURE_CSS });
    await page.clock.runFor(100);
    const measured = await page.evaluate(measure);
    const file = fileName(job);
    await page.screenshot({ path: resolve(outDir, file), animations: "disabled", caret: "hide", mask: MASK.map((s) => page.locator(s)), maskColor: MASK_COLOR });
    console.log(file);
    return { file, page: job.page, skin: job.skin, size: job.size, set: job.set, ...measured };
  } finally {
    await ctx.close();
  }
}

/** Advances the frozen clock in small steps until `fn` holds in the page. */
async function until(page, fn, arg, what, maxMs = 15000) {
  for (let t = 0; t <= maxMs; t += 50) {
    if (await page.evaluate(fn, arg)) return;
    await page.clock.runFor(50);
  }
  throw new Error(`timed out waiting for ${what}`);
}

/** Clicks the first button whose text or accessible name is `name`, in the page. */
const clickButton = (page, name) =>
  page.evaluate((n) => {
    const b = [...document.querySelectorAll("button")].find((el) => el.getAttribute("aria-label") === n || el.textContent?.trim() === n);
    b?.click();
    return !!b;
  }, name);

/** Loads the series system preset into Harmonics through its System picker. */
async function loadSystem(page) {
  await until(page, () => !!document.querySelector(".sys-btn:not([disabled])"), null, "the System button");
  const current = await page.evaluate(() => document.querySelector(".sys-btn .name")?.textContent);
  if (current === HARMONICS_SYSTEM) return;
  await page.evaluate(() => document.querySelector(".sys-btn").click());
  await until(page, (n) => [...document.querySelectorAll("button")].some((b) => b.textContent?.trim() === n), HARMONICS_SYSTEM, "the system list");
  await clickButton(page, HARMONICS_SYSTEM);
  await page.clock.runFor(200);
  await clickButton(page, "Replace");
  await until(page, (n) => document.querySelector(".sys-btn .name")?.textContent === n, HARMONICS_SYSTEM, "the system to load");
}

/** In the page: how wide `.main` scrolls, and what sticks out furthest to the right. */
function measure() {
  const main = document.querySelector(".main");
  const doc = document.documentElement;
  const out = {
    main: main ? { scrollWidth: main.scrollWidth, clientWidth: main.clientWidth } : null,
    document: { scrollWidth: doc.scrollWidth, clientWidth: doc.clientWidth },
    overflowPx: 0,
    furthest: null,
  };
  if (!main) return out;
  const edge = main.getBoundingClientRect().left + main.clientLeft + main.clientWidth;
  // Elements inside their own sideways scroller or a clipping box are not
  // counted: only what makes the page itself wider.
  const clipped = (el) => {
    for (let p = el.parentElement; p && p !== main; p = p.parentElement) {
      const ox = getComputedStyle(p).overflowX;
      if (ox !== "visible") return true;
    }
    return false;
  };
  const describe = (el) => {
    const cls = typeof el.className === "string" && el.className.trim() ? "." + el.className.trim().split(/\s+/).join(".") : "";
    const parent = el.parentElement && el.parentElement !== main ? describe1(el.parentElement) + " > " : "";
    return parent + el.tagName.toLowerCase() + cls;
  };
  const describe1 = (el) => el.tagName.toLowerCase() + (typeof el.className === "string" && el.className.trim() ? "." + el.className.trim().split(/\s+/)[0] : "");
  let best = null;
  for (const el of main.querySelectorAll("*")) {
    const r = el.getBoundingClientRect();
    if (r.width === 0 || r.height === 0) continue;
    const over = r.right - edge;
    if (over > 0.5 && (!best || over > best.over) && !clipped(el)) best = { el, over };
  }
  if (best) {
    out.overflowPx = Math.round(best.over * 10) / 10;
    const text = best.el.textContent?.trim().replace(/\s+/g, " ").slice(0, 40) || "";
    out.furthest = { element: describe(best.el), text };
  }
  return out;
}

// ---------- compare ----------

async function compare(baseDir, newDir) {
  const jobs = plan();
  const files = jobs.map(fileName).filter((f) => existsSync(resolve(baseDir, f)) || existsSync(resolve(newDir, f)));
  const browser = await chromium.launch();
  const page = await browser.newPage();
  let wideDiffs = 0;
  let same = 0;
  const missing = [];
  try {
    for (const f of files) {
      const job = jobs.find((j) => fileName(j) === f);
      const a = resolve(baseDir, f);
      const b = resolve(newDir, f);
      if (!existsSync(a) || !existsSync(b)) {
        missing.push(`${f}: missing in ${existsSync(a) ? "new" : "base"}`);
        if (job.set === "wide") wideDiffs++;
        continue;
      }
      const bufA = readFileSync(a);
      const bufB = readFileSync(b);
      if (bufA.equals(bufB)) {
        same++;
        continue;
      }
      const d = await page.evaluate(diffInPage, [bufA.toString("base64"), bufB.toString("base64")]);
      if (d.changed === 0 && d.sizeA === d.sizeB) {
        same++;
        continue;
      }
      if (job.set === "wide") wideDiffs++;
      const diffFile = b.replace(/\.png$/, ".diff.png");
      writeFileSync(diffFile, Buffer.from(d.png, "base64"));
      const box = d.box ? `x ${d.box[0]}-${d.box[2]}, y ${d.box[1]}-${d.box[3]}` : "";
      const size = d.sizeA === d.sizeB ? "" : ` (size ${d.sizeA} vs ${d.sizeB})`;
      console.log(`${job.set === "wide" ? "WIDE  " : "narrow"} ${f}: ${d.changed} px changed, ${box}${size}`);
    }
  } finally {
    await browser.close();
  }
  for (const m of missing) console.log(`missing ${m}`);
  console.log(`${files.length} captures compared, ${same} identical, ${wideDiffs} wide differences`);
  overflowReport(newDir, jobs);
  process.exit(wideDiffs ? 1 : 0);
}

/** In the page: decodes two PNGs and counts the pixels that differ. */
async function diffInPage([a, b]) {
  const load = async (b64) => {
    const img = await createImageBitmap(await (await fetch(`data:image/png;base64,${b64}`)).blob());
    const c = new OffscreenCanvas(img.width, img.height);
    const g = c.getContext("2d", { willReadFrequently: true });
    g.drawImage(img, 0, 0);
    return { w: img.width, h: img.height, data: g.getImageData(0, 0, img.width, img.height).data };
  };
  const A = await load(a);
  const B = await load(b);
  const w = Math.max(A.w, B.w);
  const h = Math.max(A.h, B.h);
  const out = new OffscreenCanvas(w, h);
  const g = out.getContext("2d");
  const img = g.createImageData(w, h);
  let changed = 0;
  let x0 = w, y0 = h, x1 = -1, y1 = -1;
  for (let y = 0; y < h; y++)
    for (let x = 0; x < w; x++) {
      const o = (y * w + x) * 4;
      const inA = x < A.w && y < A.h;
      const inB = x < B.w && y < B.h;
      const ia = (y * A.w + x) * 4;
      const ib = (y * B.w + x) * 4;
      let diff = inA !== inB;
      if (!diff) for (let k = 0; k < 4; k++) if (A.data[ia + k] !== B.data[ib + k]) diff = true;
      if (diff) {
        changed++;
        if (x < x0) x0 = x;
        if (y < y0) y0 = y;
        if (x > x1) x1 = x;
        if (y > y1) y1 = y;
        img.data[o] = 255;
        img.data[o + 3] = 255;
      } else if (inB) {
        // The new capture, faded, behind the changed pixels.
        const v = (B.data[ib] + B.data[ib + 1] + B.data[ib + 2]) / 3;
        img.data[o] = img.data[o + 1] = img.data[o + 2] = 128 + v / 4;
        img.data[o + 3] = 255;
      }
    }
  g.putImageData(img, 0, 0);
  const blob = await out.convertToBlob({ type: "image/png" });
  const bytes = new Uint8Array(await blob.arrayBuffer());
  let s = "";
  for (let i = 0; i < bytes.length; i += 0x8000) s += String.fromCharCode(...bytes.subarray(i, i + 0x8000));
  return { changed, box: changed ? [x0, y0, x1, y1] : null, sizeA: `${A.w}x${A.h}`, sizeB: `${B.w}x${B.h}`, png: btoa(s) };
}

/** Prints the narrow captures' sideways overflow, worst first. */
function overflowReport(dir, jobs) {
  const file = resolve(dir, "report.json");
  if (!existsSync(file)) return;
  const wanted = new Set(jobs.filter((j) => j.set === "narrow").map(fileName));
  const rows = JSON.parse(readFileSync(file, "utf8")).filter((r) => wanted.has(r.file));
  if (!rows.length) return;
  const over = (r) => Math.max(r.overflowPx, r.main ? r.main.scrollWidth - r.main.clientWidth : 0, r.document.scrollWidth - r.document.clientWidth);
  rows.sort((a, b) => over(b) - over(a) || a.file.localeCompare(b.file));
  const bad = rows.filter((r) => over(r) > 0);
  console.log(`\nNarrow overflow: ${bad.length} of ${rows.length} captures scroll sideways or stick out`);
  for (const r of bad) {
    const main = r.main ? `main ${r.main.scrollWidth}/${r.main.clientWidth}` : "no main";
    const doc = r.document.scrollWidth > r.document.clientWidth ? `, page ${r.document.scrollWidth}/${r.document.clientWidth}` : "";
    const el = r.furthest ? `, ${r.overflowPx} px: ${r.furthest.element}${r.furthest.text ? ` "${r.furthest.text}"` : ""}` : "";
    console.log(`  ${r.page} ${r.skin} ${r.size}: ${main}${doc}${el}`);
  }
}

if (mode === "capture" && dirs.length === 1) await capture(resolve(dirs[0]));
else if (mode === "compare" && dirs.length === 2) {
  if (!readdirSync(resolve(dirs[0])).length) usage(`Empty base: ${dirs[0]}`);
  await compare(resolve(dirs[0]), resolve(dirs[1]));
} else usage();

// Drive the real desktop React views and Web Audio transport with an in-memory
// command adapter. Rust file tests cover the native dialog's downstream jobs.
import { createServer } from "vite";
import { chromium, expect } from "@playwright/test";
import { resolve } from "node:path";

const server = await createServer({ server: { host: "127.0.0.1", port: 1443, strictPort: false }, logLevel: "error" });
await server.listen();
const browser = await chromium.launch({ args: ["--mute-audio", "--disable-audio-output"] });
try {
  const page = await browser.newPage({ viewport: { width: 1240, height: 840 } });
  const errors = [];
  page.setDefaultTimeout(6000);
  const shot = async (name) => {
    if (process.env.DSP_TEST_SHOTS)
      await page.screenshot({ path: resolve(process.env.DSP_TEST_SHOTS, "desk-" + name + ".png") });
  };
  page.on("pageerror", (err) => errors.push(err.message));
  await page.goto(server.resolvedUrls.local[0] + "?files&stems=off");
  await page.waitForSelector(".app");
  await page.evaluate(() => {
    window.avdsp.setView("ab");
    window.fileCalls = [];
    window.avdsp.transport.desktopLibrary = async () => ({
      roomcal:true,speakerLab:true,speaker:[],physical:window.noDesigns ? [] : ["/examples/physical/Tower.json"],headphone:[],brir:[],hrtf:[],
    });
    const samples = (frames, start = 0) =>
      Float32Array.from({ length: frames * 2 }, (_, i) => 0.2 * Math.sin((start + (i >> 1)) * 0.077));
    window.__TAURI_INTERNALS__ = {
      invoke: async (name, args) => {
        if (name === "inspect_physical_design") return {
          digest: "tower", compensated: false, vented: true, design: {
            amp: "set_tube", primary_h: 13.75, shared: true, factor: 8, crossover_hz: 1750,
            tweeter: "physical", scales: [0.75, 1.25, 1, 0.5, 1],
          },
        };
        window.fileCalls.push({ name, owner: args.owner });
        switch (name) {
          case "files_open":
            return {
              name: "Calibration sweep.wav",
              rate: 48000,
              frames: 384000,
              digest: "fixture",
              peaks: Array.from({ length: 512 }, (_, i) => Math.abs(Math.sin(i / 70) * Math.cos(i / 25)) * 0.8 + 0.06),
              codecs: ["opus", "mp3", "aac", "ogg_vorbis", "mp2", "lc3", "sbc", "aptx", "aptx_hd", "ldac", "noop_passthrough"],
            };
          case "files_read":
            return samples(args.frames, args.start).buffer;
          case "files_prepare": {
            const count = args.pair.frames;
            const buffer = new Float32Array(count * 4);
            buffer.set(samples(count));
            buffer.set(samples(count), count * 2);
            if (args.pair.b.stages.length) buffer[count * 2 + 100] += 0.008;
            return buffer.buffer;
          }
          case "files_save_json":
            window.fileResult = args.value;
            return;
          case "files_export":
            window.fileOptions = args.options;
            await new Promise((resolve) => {
              window.finishExport = resolve;
            });
            return { verified: true, frames: 384000, rate: 48000, peak: 0.6, true_peak: 0.65 };
          case "files_close":
          case "files_cancel":
            return;
          default:
            throw Error("Unexpected command " + name);
        }
      },
    };
  });
  const button = (name) => page.getByRole("button", { name, exact: true });
  const nav = (name) => page.locator(".side .nav-main").filter({ has: page.getByText(name, { exact: true }) });
  const passage = page.getByRole("slider", { name: "Passage start" });
  await expect(page.getByRole("group", { name: "Compare source" })).toHaveCount(1);
  await expect(nav("Files")).toBeVisible();
  await expect(nav("Codec ABX")).toHaveCount(0);
  const compareFile = async () => {
    await nav("A/B compare").click();
    await button("File passage").click();
    await expect(nav("A/B compare")).toHaveAttribute("aria-current", "page");
  };
  await nav("Codec").click();
  await expect(page.getByRole("heading",{name:"Codec",exact:true})).toBeVisible();
  await shot("codec-stage");
  await shot("live");
  await nav("Files").click();
  await compareFile();
  await expect(page.getByRole("heading", { name: "A/B compare" })).toBeVisible();
  await nav("Files").click();
  await expect(button("Stream")).toHaveAttribute("aria-pressed", "true");
  await button("Open audio").click();
  await expect(page.getByText("Calibration sweep.wav")).toBeVisible();
  await expect(button("Prepare comparison")).toHaveCount(0);
  await passage.press("Shift+ArrowRight");
  await shot("file");
  await button("Play source").click();
  await button("Pause").click();
  await nav("A/B compare").click();
  await nav("Files").click();
  await expect(page.getByText("Calibration sweep.wav")).toBeVisible();
  await compareFile();
  await expect(passage).toHaveAttribute("aria-valuenow", "1");
  const bitrate = page.getByRole("combobox", { name: "Side B stage 1 bitrate" });
  await expect(page.getByRole("combobox", { name: "Side B stage 1 codec" }).locator("option")).toHaveCount(11);
  await bitrate.selectOption("96");
  await button("Open Files").click();
  await expect(passage).toHaveAttribute("aria-valuenow", "1");
  await compareFile();
  await expect(bitrate).toHaveValue("96");
  await expect(button("Prepare comparison")).toBeDisabled();
  await page.getByLabel(/verified that file playback/).check();
  await shot("codec");
  await button("Save recipe").click();
  await expect.poll(() => page.evaluate(() => window.fileResult?.source)).toBe("fixture");
  expect(await page.evaluate(() => window.fileResult)).toMatchObject({ start: 48000, b: { stages: [{ kbps: 96 }] } });
  await button("Side B: remove stage 1").click();
  await button("Prepare comparison").click();
  await expect(button("Start blind ABX")).toBeDisabled();
  await button("Back to file comparison").click();
  await page
    .getByRole("region", { name: "Side B codec chain" })
    .getByRole("button", { name: /Add codec/ })
    .click();
  await button("Prepare comparison").click();
  await expect(button("Start blind ABX")).toBeEnabled();
  await page.getByRole("combobox", { name: "Trials" }).selectOption("8");
  await button("Start blind ABX").click();
  await expect(page.getByText("Trial 1 of 8")).toBeVisible();
  await expect(page.locator(".status")).not.toBeVisible();
  await expect(page.locator(".side")).not.toBeVisible();
  await expect(page.getByText("Calibration sweep.wav")).not.toBeVisible();
  await shot("blind");
  for (let trial = 1; trial <= 8; trial++) {
    await expect(page.getByText("Trial " + trial + " of 8")).toBeVisible();
    await page.keyboard.press("x");
    await expect(page.getByText("Is X A or B?")).toBeVisible();
    await page.keyboard.press("f");
  }
  await expect(button("Save JSON")).toBeVisible();
  await nav("A/B compare").click();
  await nav("Files").click();
  await expect(passage).toHaveAttribute("aria-valuenow", "1");
  await compareFile();
  await expect(button("Save JSON")).toBeVisible();
  await page.getByRole("slider", { name: /Monitor/ }).fill("-35");
  await button("Save JSON").click();
  await expect.poll(() => page.evaluate(() => window.fileResult?.trials?.length)).toBe(8);
  expect(await page.evaluate(() => JSON.stringify(window.fileResult))).not.toContain("Calibration sweep");
  await button("Back to file comparison").click();
  await expect(page.getByRole("slider", { name: /Monitor/ })).toHaveValue("-35");
  await nav("Files").click();
  await button("Preprocess").click();
  await expect(button("Prepare comparison")).toHaveCount(0);
  await page.getByRole("combobox", { name: "Format" }).selectOption("flac24");
  await page.getByLabel("TPDF dither").check();
  await expect(page.getByLabel("Physical design")).toHaveCount(0);
  await expect(button("Add codec")).toHaveCount(0);
  await nav("Virtual speaker").click();
  await page.getByLabel("Physical design").selectOption({ label: "Tower.json" });
  const editor = page.getByRole("region", { name: "Physical speaker controls" });
  await expect(editor.getByLabel("Amplifier")).toHaveValue("set_tube");
  await expect(editor.getByLabel("Primary inductance")).toHaveValue("13.75");
  await expect(editor.getByLabel("Supply")).toHaveValue("shared");
  await expect(editor.getByLabel("Electrical rate")).toHaveValue("8");
  await expect(editor.getByRole("slider", { name: "Motor" })).toHaveValue("0.75");
  await editor.getByLabel("Crossover").fill("0");
  await editor.getByLabel("Crossover").press("Enter");
  await expect(editor.getByLabel("Tweeter")).toBeDisabled();
  await editor.getByLabel("Amplifier").selectOption("ideal");
  await expect(editor.getByLabel("Supply")).toHaveCount(0);
  await button("Reset design").click();
  await expect(editor.getByLabel("Crossover")).toHaveValue("1750");
  await expect(editor.getByLabel("Tweeter")).toHaveValue("physical");
  await expect(editor.getByLabel("Supply")).toHaveValue("shared");
  await editor.getByRole("slider", { name: "Motor" }).press("ArrowRight");
  const match = page.getByLabel("Match source level");
  await expect(match).toBeChecked();
  await expect(page.getByLabel(/Speaker trim/)).toHaveCount(0);
  await match.uncheck();
  await page.getByLabel(/Speaker trim/).press("ArrowRight");
  await match.check();
  await shot("physical");
  await page.setViewportSize({ width: 480, height: 800 });
  await editor.scrollIntoViewIfNeeded();
  expect(await editor.evaluate(el => el.scrollWidth <= el.clientWidth)).toBe(true);
  await shot("physical-narrow");
  await page.setViewportSize({ width: 1240, height: 840 });
  await expect(page.getByText(/Full simulation replaces/)).toBeVisible();
  await nav("Codec").click();
  await button("Add codec").click();
  await page.getByLabel("Export stage 1 codec").selectOption("aptx");
  await expect(page.getByLabel("Export stage 1 bitrate")).toHaveValue("384");
  await button("+ Second stage").click();
  await page.getByLabel("Export stage 2 codec").selectOption("noop_passthrough");
  await expect(page.getByLabel("Export stage 2 bitrate")).toHaveCount(0);
  await button("Export: swap stage order").click();
  await shot("file-codecs");
  await nav("Files").click();
  await expect(page.getByText(/stereo 48 kHz FLAC/)).toBeVisible();
  await expect(page.getByText(/Tower.json · -12 dB drive · Match source level/)).toBeVisible();
  await expect(button("Add codec")).toHaveCount(0);
  const refreshLibrary = (missing) => page.evaluate((value) => {
    window.noDesigns = value;
    window.dispatchEvent(new Event("focus"));
  }, missing);
  await refreshLibrary(true);
  await expect(button("Save entire track")).toBeDisabled();
  await refreshLibrary(false);
  await button("Save entire track").click();
  await expect(page.getByText("Rendering and verifying", { exact: false })).toBeVisible();
  await nav("A/B compare").click();
  await page.evaluate(() => window.finishExport());
  await nav("Files").click();
  await expect(page.getByText(/Verified ·/)).toBeVisible();
  expect(await page.evaluate(() => window.fileOptions)).toMatchObject({ format: "flac24", dither: true, mode: "studio", match_level: true, physical: {path:"/examples/physical/Tower.json",drive_db:-12,trim_db:-24} });
  expect(await page.evaluate(() => window.fileOptions.physical_design)).toMatchObject({
    digest: "tower", design: { amp: "set_tube", scales: [0.76, 1.25, 1, 0.5, 1] },
  });
  expect(await page.evaluate(() => window.fileOptions.stages)).toEqual([
    { codec: "noop_passthrough", kbps: 0 },
    { codec: "aptx", kbps: 384 },
  ]);
  await shot("export");
  await button("Stream").click();
  await expect(passage).toHaveAttribute("aria-valuenow", "1");
  await compareFile();
  const calls = await page.evaluate(() => window.fileCalls);
  expect(calls.filter((c) => c.name === "files_open")).toHaveLength(1);
  const fromOpen = calls.slice(calls.findIndex((c) => c.name === "files_open"));
  expect(fromOpen.some((c) => c.name === "files_close")).toBe(false);
  expect(new Set(fromOpen.map((c) => c.owner)).size).toBe(1);
  await page.setViewportSize({ width: 480, height: 800 });
  await expect(page.locator(".app.compact, .app.medium")).toBeVisible();
  await expect.poll(() => page.locator(".main").evaluate((el) => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1);
  await shot("narrow");
  await button("Open Files").click();
  await button("Preprocess").click();
  await page.getByRole("combobox", { name: "Process", exact: true }).selectOption("original");
  await button("Save entire track").click();
  await expect.poll(() => page.evaluate(() => window.fileOptions.mode)).toBe("original");
  const original = await page.evaluate(() => window.fileOptions);
  for (const key of ["stages", "physical", "match_level", "imported", "physical_design"]) expect(original).not.toHaveProperty(key);
  await page.evaluate(() => window.finishExport());
  await button("Open another").click();
  await expect(page.getByRole("combobox", { name: "Process", exact: true })).toHaveValue("studio");
  await expect(page.getByText(/Tower.json|aptX/)).toHaveCount(0);
  await page.setViewportSize({width: 2000, height: 1200});
  await page.evaluate(() => window.avdsp.setView("device"));
  const columns = page.locator(".dev-cols > .dev-col");
  await expect(columns).toHaveCount(2);
  await expect(columns.first().getByRole("heading", { name: "Volume", exact: true })).toBeVisible();
  const bounds = await columns.evaluateAll(nodes => nodes.map(node => node.getBoundingClientRect().toJSON()));
  expect(bounds[0].right).toBeLessThan(bounds[1].left);
  await shot("device-wide");
  await page.setViewportSize({width: 480, height: 820});
  await expect.poll(() => columns.evaluateAll(nodes => nodes[1].offsetTop > nodes[0].offsetTop)).toBe(true);
  await expect.poll(() => page.locator(".main").evaluate(el => el.scrollWidth - el.clientWidth)).toBeLessThanOrEqual(1);
  await shot("device-mobile");
  expect(errors).toEqual([]);
  console.log("Desktop file controls, stream, null, eight trials, reports and export passed.");
} finally {
  await browser.close();
  await server.close();
}

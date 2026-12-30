// Built UI, synthetic spectrum and meters only.
import { resolve } from "node:path";
import { chromium, expect } from "@playwright/test";
import { preview } from "vite";

const output = resolve(process.argv[2] || "test-results/visualizer");
const server = await preview({ preview: { host: "127.0.0.1", port: 1439 }, logLevel: "warn" });
const browser = await chromium.launch({ args: ["--mute-audio"] });
try {
  for (const width of [1440, 390]) {
    const page = await browser.newPage({ viewport: { width, height: 980 } });
    page.setDefaultTimeout(6000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.addInitScript(() => {
      localStorage.setItem("avdsp-skin", "light");
      localStorage.setItem("avdsp-ui", JSON.stringify({ view: "visualizer", autoPreamp: true }));
      const clear = CanvasRenderingContext2D.prototype.clearRect;
      window.paints = [];
      CanvasRenderingContext2D.prototype.clearRect = function (...args) {
        if (this.canvas.classList.contains("viz-graph")) window.paints.push(performance.now());
        return clear.apply(this, args);
      };
    });
    async function visit() {
      await page.goto(server.resolvedUrls.local[0] + "?split&overlays=none&playing=48000");
      if (width === 390) {
        await page.locator("#menu-btn").click();
        await page.locator(".nav-main").filter({hasText:"Visualizer"}).click();
      }
      await page.locator(".viz-graph").waitFor();
    }
    await visit();
    const panel = page.locator(".viz-live");
    const button = name => panel.getByRole("button", { name, exact: true });
    const field = name => panel.getByRole("combobox", { name, exact:true });
    await button("Both").click();
    await button("Peak hold").click();
    await button("Settings").click();
    await field("Spectrum smoothing").selectOption("12");
    await field("Range").selectOption("120");
    await field("Attack").selectOption("10");
    await field("Release").selectOption("200");
    await field("Spectrogram").selectOption("12");
    await page.evaluate(() => { window.paints = []; });
    await page.waitForFunction(() => window.paints.length >= 25);
    const frames = await page.evaluate(() => window.paints);
    console.log(width, "mock spectrum repaints/s", ((frames.length - 1) * 1000 / (frames.at(-1) - frames[0])).toFixed(1));
    await page.screenshot({path: resolve(output, width + "-live.png")});
    expect(await panel.evaluate(p => p.scrollWidth - p.clientWidth)).toBeLessThanOrEqual(1);
    await button("Freeze").click();
    await expect(button("Resume")).toBeVisible();
    await field("Spectrogram").selectOption("0");
    await expect(panel.locator(".viz-key")).toHaveCount(0);
    await button("Resume").click();
    await visit();
    await button("Settings").click();
    await expect(field("Range")).toHaveValue("120");
    await expect(field("Spectrogram")).toHaveValue("0");
    await expect(button("Peak hold")).toHaveAttribute("aria-pressed","true");
    expect(errors).toEqual([]);
    await page.close();
  }
} finally {
  await browser.close();
  await server.close();
}

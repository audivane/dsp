// Exercise the React views and native bridge with a mock daemon and no audio.
import { chromium, expect } from "@playwright/test";
import { createServer } from "vite";
import { resolve } from "node:path";

const server = await createServer({ server: { host: "127.0.0.1", port: 1444, strictPort: false }, logLevel: "error" });
await server.listen();
const browser = await chromium.launch({ args: ["--mute-audio"] });
try {
  const page = await browser.newPage({ viewport: { width: 1140, height: 840 } });
  const errors = [];
  page.on("pageerror", (err) => errors.push(err.message));
  page.setDefaultTimeout(6000);
  const button = (name) => page.getByRole("button", { name, exact: true });
  const library = (name) => page.getByRole("combobox", { name: name + " library", exact: true });
  const chain = () => page.evaluate(() => window.avdsp.getState().config.chain);
  const shot = async (name) => {
    if (process.env.DSP_TEST_SHOTS)
      await page.screenshot({ path: resolve(process.env.DSP_TEST_SHOTS, "library-" + name + ".png") });
  };
  await page.goto(server.resolvedUrls.local[0]);
  await page.waitForSelector(".app");
  await page.evaluate(async () => {
    const { TauriTransport } = await import("/src/api/tauri.ts");
    const st = window.avdsp;
    Object.assign(st.transport, {
      desktopLibrary: TauriTransport.prototype.desktopLibrary,
      openCompanion: TauriTransport.prototype.openCompanion,
    });
    window.exports = { roomcal: true, speakerLab: true, speaker: [], headphone: [], brir: [], hrtf: [] };
    window.launches = [];
    window.__TAURI_INTERNALS__ = {
      invoke: async (name, args) => {
        if (name === "desktop_library") return structuredClone(window.exports);
        if (name === "companion_open") return window.launches.push(args.app);
        throw Error("Unexpected native command " + name);
      },
    };
    await st.setAbSource("off");
    st.setView("conv");
  });
  await page.evaluate(() => {
    const st = window.avdsp;
    st.set({ status: { ...st.getState().status, waiting_for_device: true } });
  });
  await expect(page.getByText("Connect an output device before measuring.")).toBeVisible();
  await button("Measure room").click();
  await button("Virtual speaker").click();
  await button("Open Speaker Lab").click();
  expect(await page.evaluate(() => window.launches)).toEqual(["roomcal", "speakerLab"]);
  const stages = await page.locator(".side .stage .nav-name").allTextContents();
  expect(stages.slice(stages.indexOf("Pitch"), stages.indexOf("Pitch") + 3)).toEqual(["Pitch", "Virtual speaker", "Stereo image"]);
  await expect(library("Speaker Lab")).toHaveCount(0);
  await page.evaluate(() => {
    Object.assign(window.exports, {
      speaker: ["/speaker/Studio.json"], headphone: ["/headphone/My headphones.wav"],
      brir: ["/brir/Room.wav"], hrtf: ["/hrtf/My ears.sofa"],
    });
    window.dispatchEvent(new Event("focus"));
  });
  await library("Speaker Lab").selectOption("/speaker/Studio.json");
  const speakerPower = page.locator(".stage-pwr");
  await expect(speakerPower).toBeVisible();
  await button("Load inactive").click();
  await expect(button("Remove Speaker Lab export")).toBeVisible();
  expect((await chain()).speaker?.enabled).toBe(false);
  await expect(speakerPower).toBeDisabled();
  expect((await chain()).convolution.some((c) => c.ir_path === "/headphone/My headphones.wav")).toBe(false);
  await button("Set fixed 48 kHz").click();
  await expect(speakerPower).toBeEnabled();
  await shot("speaker");
  await page.setViewportSize({ width: 420, height: 840 });
  await expect(page.locator(".app.compact")).toBeVisible();
  await shot("compact");
  expect(await page.locator(".speaker-lab").evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
  await page.setViewportSize({ width: 1140, height: 840 });
  await speakerPower.click();
  await page.evaluate(() => window.avdsp.whenIdle());
  await expect(button("Remove Speaker Lab export")).toBeVisible();
  expect((await chain()).speaker).toMatchObject({ path: "/speaker/Studio.json", enabled: true, drive_db: -6, trim_db: -24 });
  await shot("loaded");
  await expect(page.locator(".nav-main").filter({ hasText: "Signal path" })).toHaveCount(0);
  await page.locator(".side").getByRole("button", { name: "Virtual speaker on" }).click();
  await page.evaluate(() => window.avdsp.whenIdle());
  expect((await chain()).speaker.enabled).toBe(false);
  await button("Remove Speaker Lab export").click();
  await button("Roomcal in Convolution").click();
  await library("Headphone EQ").selectOption("/headphone/My headphones.wav");
  await shot("convolution");
  await button("Add filter").click();
  await expect(library("Headphone EQ")).toHaveCount(0);
  expect((await chain()).convolution.at(-1)).toMatchObject({ ir_path: "/headphone/My headphones.wav", gain_db: 0 });
  await button("Virtual speaker").click();
  await button("Binaural in Stereo image").click();
  await button("Virtual speaker").click();
  await button("Binaural in Stereo image").click();
  await library("Binaural").selectOption("/brir/Room.wav");
  await expect(page.getByText("Speaker angles")).toHaveCount(0);
  expect((await chain()).crossfeed?.mode).not.toBe("binaural");
  await page.evaluate(() => {
    window.exports.brir = [];
    window.dispatchEvent(new Event("focus"));
  });
  await expect(button("Apply binaural")).toBeDisabled();
  await library("Binaural").selectOption("/hrtf/My ears.sofa");
  await expect(page.getByText("Speaker angles")).toBeVisible();
  await shot("binaural");
  await button("Apply binaural").click();
  await page.evaluate(() => window.avdsp.whenIdle());
  expect((await chain()).crossfeed).toMatchObject({ mode: "binaural", binaural_path: "/hrtf/My ears.sofa" });
  await page.evaluate(() => {
    window.exports.roomcal = false;
    window.exports.brir = ["/brir/Room.wav"];
    window.dispatchEvent(new Event("focus"));
  });
  await expect(button("Open Roomcal")).toHaveCount(0);
  await library("Binaural").selectOption("/brir/Room.wav");
  await button("Apply binaural").click();
  await page.evaluate(() => window.avdsp.whenIdle());
  expect((await chain()).crossfeed).toMatchObject({ mode: "binaural", binaural_path: "/brir/Room.wav", enabled: false });
  expect(errors).toEqual([]);
} finally {
  await browser.close();
  await server.close();
}

// Exercise live comparison drafts and switching with the muted mock desktop.
import { chromium, expect } from "@playwright/test";
import { createServer } from "vite";

const server = await createServer({ server: { host: "127.0.0.1", port: 1446, strictPort: false }, logLevel: "error" });
await server.listen();
const browser = await chromium.launch({ args: ["--mute-audio"] });
try {
  const page = await browser.newPage({ viewport: { width: 1240, height: 950 } });
  page.setDefaultTimeout(5000);
  const errors = [];
  page.on("pageerror", (e) => errors.push(e.message));
  const view = (id) => page.evaluate((v) => window.avdsp.setView(v), id);
  const button = (name) => page.getByRole("button", { name, exact: true });
  const field = (name) => page.getByLabel(name, { exact: true });
  const enter = async (name, value) => {
    await field(name).fill(value);
    await field(name).press("Enter");
  };
  const config = () => page.evaluate(async () => {
    await window.avdsp.whenIdle();
    return window.avdsp.getState().config;
  });
  await page.goto(server.resolvedUrls.local[0]);
  await page.waitForSelector(".app");
  await page.evaluate(async () => {
    const st = window.avdsp;
    st.transport.desktopLibrary = async () => ({ speaker: ["/speaker/Studio.json"] });
    st.transport.speakerResponse = async (_path, level, gains) => {
      window.lastProbe = { level, gains };
      const hz = Array.from({ length: 150 }, (_, i) => 10 * 2000 ** (i / 149));
      const slope = hz.map(f => -10 * Math.log10(1 + (60 / f) ** 4));
      return {
        hz, db: [slope, slope.map(v => v - 1)],
        phase: [hz.map(f => 170 * Math.exp(-f / 250)), hz.map(f => 150 * Math.exp(-f / 350))],
        two_way: true, room_taps: [1024, 512], compensated: true, frames: 65536,
      };
    };
    await st.setAbSource("off");
    st.setView("opus");
  });
  await button("Set fixed 48 kHz").click();
  await field("Codec in A").selectOption("pcm16");
  await expect(page.getByText("1536 kbps · fixed")).toBeVisible();
  await field("Codec in A").selectOption("lc3");
  await field("LC3 bitrate").selectOption("320");
  await field("Codec in B").selectOption("lc3");
  await field("B LC3 bitrate").selectOption("192");
  await expect(field("B LC3 bitrate")).toHaveValue("192");
  await field("Codec in B").selectOption("opus");
  await enter("B Opus bitrate", "64");
  await view("speaker");
  await field("Virtual speaker in B").selectOption("/speaker/Studio.json");
  await enter("B speaker drive", "-12");
  await enter("B speaker trim", "-18");
  await enter("B speaker woofer", "-2");
  await enter("B speaker tweeter", "1");
  await button("Review in A/B compare").click();
  await expect(field("B Opus bitrate")).toHaveValue("64");
  await field("Name of B").fill("Studio test");
  await page.locator(".ab-name").getByRole("button", { name: "Save", exact: true }).click();
  await button("Compare").click();
  await expect(button("Stop compare")).toBeVisible();
  const pair = await config();
  expect(pair.chain.codec?.enabled).toBeFalsy();
  expect(pair.chain.speaker?.enabled).toBeFalsy();
  expect(pair.ab.chain_b).toMatchObject({
    codec: { enabled: true, kind: "opus", kbps: 64 },
    speaker: { enabled: true, path: "/speaker/Studio.json", drive_db: -12, trim_db: -18, woofer_db: -2, tweeter_db: 1 },
  });
  await page.locator(".ab-side").last().click();
  await expect(page.locator(".ab-side").last()).toHaveAttribute("aria-pressed", "true");
  await view("opus");
  await page.locator(".stage-pwr").click();
  await view("speaker");
  await button("Load Speaker Lab export").click();
  await expect(button("Remove Speaker Lab export")).toBeVisible();
  const response = page.getByRole("region", { name: "Fitted model response" });
  await enter("Woofer level", "-4");
  await expect.poll(() => page.evaluate(() => window.lastProbe.gains)).toEqual([-4, 0]);
  await button("Phase").click();
  await expect(response.getByRole("img", { name: "Phase in degrees" })).toBeVisible();
  await response.getByRole("combobox").selectOption("-12");
  await expect.poll(() => page.evaluate(() => window.lastProbe.level)).toBe(-12);
  await button("L − R phase").click();
  await expect(response.locator("svg path")).toHaveCount(1);
  await button("Reset drivers").click();
  await expect.poll(() => page.evaluate(() => window.lastProbe.gains)).toEqual([0, 0]);
  await button("Magnitude").click();
  for (const width of [1240, 420]) {
    await page.setViewportSize({ width, height: 930 });
    if (process.env.DSP_TEST_SHOTS) await response.screenshot({ path: process.env.DSP_TEST_SHOTS + "/fit-" + width + ".png" });
    expect(await response.evaluate(el => el.scrollWidth <= el.clientWidth + 1)).toBe(true);
  }
  await page.setViewportSize({ width: 1240, height: 950 });
  await view("crossfeed");
  const graph = page.getByRole("slider", { name: "Magnitude and phase at frequency" });
  await graph.press("End");
  await expect(graph).toHaveAttribute("aria-valuetext", /20000 Hz/);
  if (process.env.DSP_TEST_SHOTS) await graph.locator("..").screenshot({ path: process.env.DSP_TEST_SHOTS + "/stereo.png" });
  await view("ab");
  const both = await config();
  expect(both.chain.codec).toEqual({ enabled: true, kind: "lc3", kbps: 320 });
  expect(both.chain.speaker.path).not.toBe(pair.ab.chain_b.speaker.path);
  expect(both.ab.chain_b.codec.kbps).toBe(64);
  await field("Codec in B").selectOption("off");
  await field("Virtual speaker in B").selectOption("off");
  await button("Apply").click();
  await expect(button("Apply")).toHaveCount(0);
  expect((await config()).ab.b.patch).toEqual({ codec: null, speaker: null });
  await button("Studio test").click();
  await expect(field("B Opus bitrate")).toHaveValue("64");
  await expect(field("B speaker trim")).toHaveValue("-18");
  for (const width of [1240, 420]) {
    await page.setViewportSize({ width, height: 950 });
    await expect(page.locator(".ab-sideb")).toBeVisible();
    if (process.env.DSP_TEST_SHOTS) await page.locator(".ab-sideb").screenshot({ path: process.env.DSP_TEST_SHOTS + "/live-" + width + ".png" });
    expect(await page.locator(".ab-row.wide .ab-row-a").evaluateAll((cells) => cells.every((el) => el.scrollWidth <= el.clientWidth))).toBe(true);
    expect(await page.locator(".ab-sideb").evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
  }
  await button("Browse for B…").click();
  await expect(field("Virtual speaker in B")).toHaveValue("/examples/speaker/studio.json");
  await field("Virtual speaker in B").selectOption("");
  await button("Apply").click();
  await expect(button("Apply")).toHaveCount(0);
  const followed = await config();
  expect(followed.ab.b.patch).toEqual({ codec: { enabled: true, kind: "opus", kbps: 64 } });
  expect(followed.ab.chain_b.speaker).toEqual(followed.chain.speaker);
  expect(errors).toEqual([]);
} finally {
  await browser.close();
  await server.close();
}

// Exercise the built Device view against the local mock. No audio device.
import { resolve } from "node:path";
import { chromium, expect } from "@playwright/test";
import { preview } from "vite";

const output = resolve(process.argv[2] || "test-results/processing-block");
const server = await preview({ preview: { host: "127.0.0.1", port: 1437 }, logLevel: "warn" });
const browser = await chromium.launch({ args: ["--mute-audio"] });
try {
  for (const width of [1440, 390]) {
    const page = await browser.newPage({ viewport: { width, height: 950 } });
    page.setDefaultTimeout(5000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.addInitScript(() => {
      localStorage.setItem("avdsp-skin", "light");
      localStorage.setItem("avdsp-ui", JSON.stringify({ view: "device", autoPreamp: true }));
    });
    await page.goto(server.resolvedUrls.local[0] + "?split&overlays=none&playing=48000");
    const panel = page.locator(".dev-adv");
    const advanced = panel.getByRole("button", { name: /^Advanced/ });
    if (width === 390) {
      await page.locator("#menu-btn").click();
      await page.locator(".nav-main").filter({hasText: "Device"}).last().click();
    }
    await advanced.click();
    const block = panel.getByRole("combobox", { name: /Processing block/ });
    const queue = panel.getByRole("combobox", { name: /Main queue/ });
    const apply = panel.getByRole("button", { name: "Apply", exact: true }).first();
    await expect(block).toHaveValue("256");
    await expect(queue).toHaveValue("3");
    const normal = await block.locator("option:checked").innerText();
    await queue.selectOption("2");
    await expect(block.locator("option:checked")).not.toHaveText(normal);
    await block.scrollIntoViewIfNeeded();
    await block.click();
    const popup = page.locator("#av-select-menu");
    await expect(popup).toBeVisible();
    await page.screenshot({path: resolve(output, width + "-menu.png")});
    await page.keyboard.press("Escape");
    await block.selectOption("128");
    await apply.click();
    await expect(apply).toBeDisabled();
    await expect(queue).toHaveValue("2");
    await expect(block).toHaveValue("128");
    await panel.screenshot({path: resolve(output, width + "-applied.png")});
    expect(await panel.evaluate(p => p.scrollWidth - p.clientWidth)).toBeLessThanOrEqual(1);
    await panel.getByRole("button", {name:"Use default"}).click();
    await expect(block).toHaveValue("256");
    await expect(queue).toHaveValue("3");
    expect(errors).toEqual([]);
    await page.close();
    console.log("Applied and reset both settings at", width, normal);
  }
} finally {
  await browser.close();
  await server.close();
}

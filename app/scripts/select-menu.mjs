// After npm run build, run node scripts/select-menu.mjs [screenshot-directory].
import assert from "node:assert/strict";
import { resolve } from "node:path";
import { chromium, expect } from "@playwright/test";
import { preview } from "vite";

const output = resolve(process.argv[2] || "test-results/select-menu");
const server = await preview({ preview: { host: "127.0.0.1", port: 1437 }, logLevel: "warn" });
let browser;
try {
  browser = await chromium.launch({ args: ["--mute-audio"] });
  for (const skin of ["light", "dark"]) {
    const page = await browser.newPage({ viewport: { width: 1440, height: 950 } });
    page.setDefaultTimeout(8000);
    const errors = [];
    page.on("pageerror", error => errors.push(error.message));
    await page.addInitScript(skin => {
      localStorage.setItem("avdsp-skin", skin);
      localStorage.setItem("avdsp-ui", JSON.stringify({ view: "ups", autoPreamp: true }));
    }, skin);
    await page.goto(server.resolvedUrls.local[0] + "?split&overlays=none");
    await page.getByRole("group", { name: "Filter design" }).getByRole("button", { name: "Custom" }).click();
    await page.getByRole("button", { name: "Recommended", exact: true }).click();
    await page.getByRole("group", { name: "Length rule" }).getByRole("button", { name: "Taps", exact: true }).click();
    const select = page.getByLabel("Common tap counts");
    const taps = page.getByLabel("Taps", { exact: true });
    const menu = page.locator("#av-select-menu");
    const shot = state => page.screenshot({ path: resolve(output, skin + "-" + state + ".png") });
    await select.scrollIntoViewIfNeeded();
    await expect(select).toHaveCSS("appearance", "none");
    await shot("closed");
    await select.click();
    await expect(menu).toBeVisible();
    await expect(menu).toHaveCSS("background-color", skin === "light" ? "rgb(255, 255, 255)" : "rgb(32, 32, 36)");
    await expect(menu.locator('[aria-selected="true"]')).toHaveText("Common…");
    await shot("open");
    await menu.getByRole("option").nth(1).click();
    await expect(menu).toHaveCount(0);
    await expect(taps).toHaveValue(/16\D?384/);
    await expect(select).toHaveValue("");
    await expect(select).toBeFocused();
    await select.press("Space");
    await page.keyboard.press("ArrowDown");
    await page.keyboard.press("ArrowDown");
    await expect(menu.locator(".av-active")).toContainText(/32\D?768/);
    await shot("keyboard");
    await page.keyboard.press("Enter");
    await expect(taps).toHaveValue(/32\D?768/);
    await select.press("Alt+ArrowDown");
    await page.keyboard.press("End");
    await page.keyboard.press("Escape");
    await expect(menu).toHaveCount(0);
    await expect(taps).toHaveValue(/32\D?768/);
    // Exercise the fixed-position fallback in a modal at the viewport edge.
    await page.evaluate(() => {
      Object.defineProperty(HTMLElement.prototype, "showPopover", { value: undefined });
      const dialog = document.createElement("dialog");
      dialog.style.cssText = "position:fixed;inset:auto 0 0 auto;margin:0";
      dialog.innerHTML = `<form><select name="distance" class="plain" aria-label="Distance">
        <option>30 cm</option>
        <optgroup label="Unavailable" disabled><option>35 cm</option></optgroup>
        <optgroup label="More">${Array.from({ length: 45 }, (_, i) => "<option>" + (40 + i) + " cm</option>").join("")}</optgroup>
      </select><button type="button">Next</button></form>`;
      document.body.append(dialog);
      dialog.showModal();
    });
    const distance = page.getByLabel("Distance", { exact: true });
    await distance.click();
    await expect(menu.getByRole("group", { name: "Unavailable" }).getByRole("option")).toBeDisabled();
    await page.keyboard.press("ArrowDown");
    await expect(menu.locator(".av-active")).toHaveText("40 cm");
    await page.keyboard.press("End");
    await expect(menu.locator(".av-active")).toBeInViewport({ ratio: 1 });
    await expect(menu).toBeInViewport({ ratio: 1 });
    await page.keyboard.press("Enter");
    assert.equal(await distance.evaluate(el => new FormData(el.form).get("distance")), "84 cm");
    await distance.click();
    await page.keyboard.press("Tab");
    await expect(menu).toHaveCount(0);
    await expect(page.locator("dialog button")).toBeFocused();
    assert.deepEqual(errors, []);
    await page.close();
  }
  console.log("Light and dark select menus passed. Screenshots in " + output);
} finally {
  await browser?.close();
  await server.close();
}

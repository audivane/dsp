// Real in-page WASI engine, isolated profile and synthetic data. No playback.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import { chromium, expect } from "@playwright/test";
import { createServer, preview } from "vite";

const folder = process.env.DSP_WEB_BUILD;
const address = {host:"127.0.0.1", port:1446, strictPort:false};
const server = folder
  ? await preview({build:{outDir:resolve(folder)}, preview:address, logLevel:"error"})
  : await createServer({server:address, logLevel:"error"});
if (!folder) await server.listen();
const browser = await chromium.launch({args:["--mute-audio","--disable-audio-output","--disable-dev-shm-usage"]});
const page = await browser.newPage({ viewport:{width:1280,height:900} });
page.setDefaultTimeout(35000);
const errors = [];
page.on("pageerror",err=>errors.push(err.message));
page.on("console",msg=>{ if(msg.type()==="error" || msg.type()==="warning") console.log(msg.text().slice(0,280)); });
if (!folder) await page.route(/\/engine-web-(?:core\.wasm|full\.wasm|manifest\.json)$/, async route => {
  const name = new URL(route.request().url()).pathname.slice(1);
  await route.fulfill({path:resolve("../dist/wasm",name),contentType:name.endsWith(".wasm")?"application/wasm":"application/json"});
});
try {
  await page.goto(server.resolvedUrls.local[0]+"?engine");
  await page.getByRole("button",{name:"Start engine"}).click();
  await page.waitForSelector(".app");
  await page.locator(".side .nav-main").filter({has:page.getByText("Player",{exact:true})}).click();
  const n = 48001;
  const wave = Buffer.alloc(44+n*4);
  wave.write("RIFF"); wave.writeUInt32LE(wave.length-8,4); wave.write("WAVEfmt ",8);
  wave.writeUInt32LE(16,16); wave.writeUInt16LE(1,20); wave.writeUInt16LE(2,22);
  wave.writeUInt32LE(48000,24); wave.writeUInt32LE(192000,28); wave.writeUInt16LE(4,32);
  wave.writeUInt16LE(16,34); wave.write("data",36);wave.writeUInt32LE(n*4,40);
  for(let i=0;i<n;i++) wave.writeInt16LE(Math.round(1800*Math.sin(i*0.09)),44+i*4);
  await page.getByLabel("Choose audio files").setInputFiles({name:"Probe.wav",mimeType:"audio/wav",buffer:wave});
  const panel=page.getByRole("region",{name:"Preprocess"});
  await expect(panel).toBeVisible();
  let lastWav;
  const render = async (tolerance = 0) => {
    const button=panel.getByRole("button",{name:"Render track"});
    await button.click();
    await panel.locator("a[download], [role=alert]").first().waitFor();
    const save=panel.locator("a[download]");
    assert.ok(await save.count(),await panel.innerText());
    const download=page.waitForEvent("download");
    await save.click();
    const wav=await readFile(await (await download).path());
    lastWav=wav;
    const pos=wav.indexOf("data")+8;
    assert.ok(pos>=44);
    const rate=wav.readUInt32LE(24);
    assert.equal(wav.readUInt32LE(4),wav.length-8);
    assert.ok(Math.abs((wav.length-pos)/8-Math.ceil(n*rate/48000)) <= tolerance);
    let peak=0;
    for(let i=pos;i<wav.length;i+=4) peak=Math.max(peak,Math.abs(wav.readFloatLE(i)));
    assert.ok(peak>0 && Number.isFinite(peak));
    console.log("Exported",rate,"Hz",wav.length,"bytes, peak",peak);
    return peak;
  };
  const plain=await render();
  const nav = name => page.locator(".side .nav-main").filter({has:page.getByText(name,{exact:true})});
  const toggleOpus = async enabled => {
    await nav("Codec").click();
    const power=page.getByRole("region",{name:"Codec",exact:true}).getByRole("button",{name:"Codec on",exact:true});
    await power.click();
    await expect(power).toHaveAttribute("aria-pressed",String(enabled));
    if (enabled && process.env.DSP_TEST_SHOTS) await page.screenshot({path:resolve(process.env.DSP_TEST_SHOTS,"opus.png")});
    await nav("Player").click();
  };
  await toggleOpus(true);
  await expect(panel.getByText(/Includes Opus/)).toBeVisible();
  assert.notEqual(await render(),plain);
  const codecOnly=lastWav;
  // Exercise each inline implementation through the actual WASI engine.
  // These files have no speaker processing and retain the same frame count.
  const output = [codecOnly];
  for (const [kind, label] of [["lc3","LC3"], ["sbc","SBC"], ["aptx","aptX"], ["aptx_hd","aptX HD"], ["ldac","LDAC"], ["pcm16","PCM16"]]) {
    await nav("Codec").click();
    await page.getByLabel("Codec in A", { exact: true }).selectOption(kind);
    await expect(nav("Codec")).toContainText(label);
    await nav("Player").click();
    await expect(panel.getByText(`Includes ${label} at`, {exact:false})).toBeVisible();
    await render();
    assert.ok(output.every(previous => !previous.equals(lastWav)), kind + " duplicated another export");
    output.push(lastWav);
  }
  await nav("Codec").click();
  await page.getByLabel("Codec in A", { exact: true }).selectOption("opus");
  await nav("Player").click();
  await expect(panel.getByText(/Includes Opus/)).toBeVisible();
  const speakerNav = page.locator(".side .nav-main").filter({hasText:"Virtual speaker"});
  const speakerView = page.getByRole("region",{name:"Virtual speaker",exact:true});
  const match = speakerView.getByRole("checkbox",{name:"Match source level"});
  const loadModel = async (name, buffer, matched) => {
    await speakerNav.click();
    await expect(speakerView.getByRole("slider",{name:"Speaker drive"})).toHaveValue("-12");
    if (matched) await expect(match).toBeChecked();
    else await expect(match).not.toBeChecked();
    await expect(speakerView.getByRole("slider",{name:"Speaker trim"})).toHaveCount(matched ? 0 : 1);
    await speakerView.locator("input[type=file]").setInputFiles({name,mimeType:"application/json",buffer});
    await expect(speakerView.getByText(name,{exact:true})).toBeVisible();
    if (name !== "Physical.json") await expect(speakerView.getByRole("button",{name:"Reset design"})).toHaveCount(0);
    if (process.env.DSP_TEST_SHOTS) await page.screenshot({path:resolve(process.env.DSP_TEST_SHOTS,matched ? "web-speaker.png" : "web-speaker-manual.png")});
    await speakerView.getByRole("button",{name:"Open Player"}).click();
    await expect(panel.getByText("Virtual speaker · "+name)).toBeVisible();
    await expect(panel.locator("input[type=file], input[type=range]")).toHaveCount(0);
  };
  const design=await readFile(process.env.DSP_PHYSICAL_MODEL ?? "../test-support/fixtures/physical.json");
  await loadModel("Physical.json", design, true);
  const physical=await render();
  assert.ok(physical > 0 && physical <= plain + 1e-6);
  assert.ok(!lastWav.equals(codecOnly), "Physical processing was skipped");
  if (!process.env.DSP_PHYSICAL_MODEL) {
    const original = lastWav;
    await speakerNav.click();
    const controls = speakerView.getByRole("region", { name: "Physical speaker controls" });
    await expect(controls.getByLabel("Crossover")).toHaveValue("2200");
    await controls.getByLabel("Crossover").fill("0");
    await controls.getByLabel("Crossover").press("Enter");
    await expect(controls.getByLabel("Tweeter")).toBeDisabled();
    await nav("Player").click();
    await render();
    assert.ok(!lastWav.equals(original), "Edited crossover did not affect the export");
    await speakerNav.click();
    await controls.getByRole("button", { name: "Reset design" }).click();
    await expect(controls.getByLabel("Crossover")).toHaveValue("2200");
    await nav("Player").click();
    await render();
    assert.ok(lastWav.equals(original), "Reset must restore the imported design");
  }
  await toggleOpus(false);
  const ir=Array(16512).fill(0);ir[128]=1;
  const mode={gain:[1,0],feedback:[0,0],inputs:[[1,0],[0,0],[0,0]],outputs:[[1,0],[0,0],[0,0],[0,0],[0,0]]};
  const profile={version:"coupled-fit-1",rate:48000,peak:0.5,fir:{woofer:ir,tweeter:ir,volts:ir},
    weights:{woofer:Array(19).fill(0)},modes:[mode,{...mode,gain:[0,0],feedback:[0.95,0.1]}],feed:[0,1,0]};
  await loadModel("Model.json", Buffer.from(JSON.stringify(profile)), true);
  const matched = await render();
  await speakerNav.click();
  await match.uncheck();
  await expect(speakerView.getByRole("slider",{name:"Speaker trim"})).toHaveValue("-24");
  await nav("Player").click();
  const speaker=await render();
  assert.ok(speaker < plain*0.25 && Math.abs(matched / plain - 1) < 0.005);
  profile.destination="neutral-roomcal";
  profile.room={woofer:[[0.5],[0.5]],tweeter:[[0.5],[0.5]]};
  await loadModel("Room.json", Buffer.from(JSON.stringify(profile)), false);
  await panel.getByRole("button",{name:"Render track"}).click();
  await expect(panel.getByRole("alert")).toContainText("destination");
  await panel.getByLabel("Processing").selectOption("destination");
  const corrected=await render();
  assert.ok(Math.abs(corrected / speaker - 0.5) < 0.0001);
  if (process.env.DSP_TEST_SHOTS) await page.screenshot({path:resolve(process.env.DSP_TEST_SHOTS,"web-render.png")});
  await speakerNav.click();
  await speakerView.getByRole("button",{name:"Remove speaker model"}).click();
  await expect(match).toBeChecked();
  await nav("Player").click();
  await expect(panel.getByText(/Virtual speaker/)).toHaveCount(0);
  // Dispatch cancellation as soon as the button mounts, even on a fast machine.
  await panel.evaluate(async root => {
    const button = name => [...root.querySelectorAll("button")].find(b=>b.textContent===name);
    const observer=new MutationObserver(() => {
      const cancel=button("Cancel");
      if (cancel) {observer.disconnect();cancel.click();}
    });
    observer.observe(root,{childList:true,subtree:true});
    button("Render track").click();
  });
  await expect(panel.getByRole("button",{name:"Render track"})).toBeVisible();
  await expect(panel.locator("a[download]")).toHaveCount(0);
  const mp3=execFileSync("ffmpeg",["-v","error","-i","pipe:0","-c:a","libmp3lame","-b:a","128k","-f","mp3","pipe:1"],{input:wave});
  await page.getByLabel("Choose audio files").setInputFiles({name:"Probe.mp3",mimeType:"audio/mpeg",buffer:mp3});
  await panel.getByLabel("Track to render").selectOption({label:"Probe.mp3"});
  // Streaming MP3 lacks the seekable container's gapless length.
  await render(2304);
  assert.deepEqual(errors,[]);
} catch(e) {
  console.log((await page.locator("body").innerText()).slice(-1400),errors);
  throw e;
} finally {
  await browser.close();
  if (folder) server.httpServer.close();
  else await server.close();
}

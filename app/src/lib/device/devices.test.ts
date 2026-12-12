import { describe, expect, it } from "vitest";
import type { DeviceInfo } from "../../api/types";
import { isSameDevice, sameDeviceId } from "./devices";

const DEVICES: DeviceInfo[] = [
  { id: "hw:CARD=PCH,DEV=0", card: "PCH", index: 0, name: "Built-in Audio", hdmi: false, loopback: false, active: false, channels: [] },
  { id: "hw:CARD=HDMI,DEV=3", card: "HDMI", index: 1, name: "HDMI 0", hdmi: true, loopback: false, active: false, channels: [] },
  { id: "hw:CARD=USB,DEV=0", card: "USB", index: 2, name: "USB DAC", hdmi: false, loopback: false, active: true, channels: [] },
];

describe("isSameDevice", () => {
  const dac = DEVICES[2];

  it("matches every spelling of a device, as the engine resolves them", () => {
    for (const id of ["hw:CARD=USB,DEV=0", "hw:USB,0", "hw:USB", "hw:2,0", "hw:2", "hw:CARD=USB,DEV=0,SUBDEV=0", "hw:USB,0,0"]) {
      expect(isSameDevice(dac, id), id).toBe(true);
    }
    expect(sameDeviceId("hw:CARD=USB,DEV=0", "hw:USB,0")).toBe(true);
    expect(sameDeviceId("hw:USB,0", "hw:USB,1")).toBe(false);
    expect(sameDeviceId("hw:USB,0", "not a device")).toBe(false);
  });

  it("keeps another PCM device of the same card apart", () => {
    expect(isSameDevice(dac, "hw:CARD=USB,DEV=1")).toBe(false);
    expect(isSameDevice(dac, "hw:2,1")).toBe(false);
  });

  it("matches a card number only against the card's index", () => {
    expect(isSameDevice(dac, "hw:3,0")).toBe(false);
    expect(isSameDevice(dac, "hw:USB,1")).toBe(false);
  });
});

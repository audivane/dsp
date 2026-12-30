import { expect, it } from "vitest";
import type { CheckStep } from "../../api/phone";
import { phoneStepText } from "./panelState";

it("keeps the phone setup diagnosis and guided fix without terminal commands", () => {
  const step: CheckStep = {
    id: "firewall", state: "fail", can_fix: true,
    text: "Port 7380 is closed. Run `avdsp web setup` and answer yes.",
    todo: "Open port 7380 in the firewall", fix: ["sudo ufw allow 7380/tcp"],
  };
  expect(phoneStepText(step)).toBe("Port 7380 is closed.");
  expect(phoneStepText(step, true)).toBe("Open port 7380 in the firewall");
  expect(phoneStepText({ ...step, text: "Run sudo ufw allow 7380/tcp." })).toBe(step.todo);
  expect(phoneStepText({ ...step, text: "Volume ceiling set to -10.5 dB. No device can exceed it." }))
    .toBe("Volume ceiling set to -10.5 dB. No device can exceed it.");
});

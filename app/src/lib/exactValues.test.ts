import { expect, it } from "vitest";
import { exactFormat, exactLabel, exactLeaves, exactUnit, withExact } from "./exactValues";

it("names fields by their section, without paths", () => {
  expect(exactLabel(["levels_db", 2])).toBe("H4 level");
  expect(exactLabel(["clip", "positive", "headroom"])).toBe("Positive clip: headroom");
  expect(exactLabel(["clip", "blocking", "charge_ms"])).toBe("Grid blocking: charge time");
  expect(exactLabel(["tilt", "orders", 1, "low", "hz"])).toBe("H3 bass rise: corner");
  expect(exactLabel(["drive_db"])).toBe("Drive");
  expect(exactLabel(["some_new_field_ms"])).toBe("Some new field");
});

it("takes units from field names and rounds the display only", () => {
  expect(exactUnit("charge_ms")).toBe("ms");
  expect(exactUnit("reservoir_uf")).toBe("µF");
  expect(exactFormat("dB")(-35.94686280256869)).toBe("-35.95");
  expect(exactFormat("ms")(0.47000000000000003)).toBe("0.47");
  expect(exactFormat("Hz")(125000)).toBe("125000");
});

it("lists the chosen top-level fields and writes one back", () => {
  const layer = { enabled: true, preset: "x", drive_db: -12, clip: { positive: { knee: 2 } }, levels_db: [-20, null] };
  expect(exactLeaves(layer, ["clip"]).map((l) => l.label)).toEqual(["Positive clip: knee"]);
  expect(exactLeaves(layer).map((l) => l.label)).toEqual(["Drive", "Positive clip: knee", "H2 level"]);
  expect(withExact(layer, ["clip", "positive", "knee"], 2.5)).toEqual({ ...layer, clip: { positive: { knee: 2.5 } } });
});

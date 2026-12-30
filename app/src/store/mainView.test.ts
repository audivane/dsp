import { describe, expect, it } from "vitest";
import { knownView, startView, visibleView } from "./mainView";

describe("desktop file pages", () => {
  it("restores the appropriate speaker editor on the desktop and in-page engine", () => {
    expect(visibleView("speaker", true, "tauri")).toBe("speaker");
    expect(visibleView("speaker", true, "web")).toBe("eq");
    expect(visibleView("speaker", false, "engine")).toBe("speaker");
  });
  for (const view of ["files", "codec"] as const) {
    it(`restores ${view} in the desktop app and keeps it out of browsers`, () => {
      expect(knownView(view)).toBe(view);
      const options = { layout: "wide", editor: view, session: null } as const;
      expect(startView({ ...options, transport: "tauri" })).toBe(view);
      for (const transport of ["web", "engine", "mock"] as const) {
        expect(visibleView(view, false, transport)).toBe("eq");
        expect(startView({ ...options, transport })).toBe("eq");
        expect(startView({ ...options, transport, editor: "ab", session: view })).toBe("eq");
      }
    });
  }
});

it("drops retired pages from stored navigation", () => {
  expect(knownView("chain")).toBeNull();
  expect(knownView("dc_block")).toBeNull();
  expect(knownView("opus")).toBe("opus");
});

it("keeps the browser mixer available across layouts with desktop Stems off", () => {
  expect(visibleView("stems", false, "engine")).toBe("stems");
  for (const kind of ["mock", "web", "tauri"] as const) expect(visibleView("stems", false, kind)).toBe("eq");
  for (const layout of ["wide", "medium", "compact"] as const) {
    expect(startView({ layout, editor: "eq", session: "stems", transport: "engine" })).toBe("stems");
  }
});

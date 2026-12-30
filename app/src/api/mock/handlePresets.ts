// Preset storage calls and the device list. One slice of the call dispatcher (`handle.ts`): returns
// UNHANDLED for methods it does not own. Methods that throw through
// `bad` carry `this: MockDaemon`: TypeScript drops `never`-call narrowing
// when `this` comes from ThisType.


import type { MockDaemon } from "./daemon";
import { UNHANDLED, unhandled, type HandleContext } from "./handleContext";

export const presetsHandleMethods = {
  handlePresets(this: MockDaemon, ctx: HandleContext) {
    const { call, mutate } = ctx;
    switch (call.method) {
      case "list_presets":
        return this.listPresets();
      case "get_preset":
        return this.getPreset(call.params);
      case "save_preset":
        return this.savePreset(call.params);
      case "load_preset": {
        const p = call.params;
        return mutate(() => this.loadPreset(p));
      }
      case "blank_preset": {
        const p = call.params;
        return mutate(() => this.blankPreset(p));
      }
      case "delete_preset":
        return this.deletePreset(call.params);
      case "rename_preset":
        return this.renamePreset(call.params);
      case "import_apo":
        return this.importApo(call.params);
      case "list_devices":
        return this.listDevices();
      default:
        return unhandled(call);
    }
    return UNHANDLED;
  },
} satisfies ThisType<MockDaemon>;

export type PresetsHandleSlice = typeof presetsHandleMethods;

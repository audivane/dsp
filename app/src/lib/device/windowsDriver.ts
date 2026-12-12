import type { SinkChoice, Status, WindowsInput, WindowsInputSource } from "../../api/types";

type DriverStatus = Pick<Status, "windows_endpoints"> | null | undefined;

/** The limited Windows version: installed without the Audivane driver, so
 *  there are no Audivane Windows outputs to route to or take volume from. */
export function windowsDriverMissing(status: DriverStatus): boolean {
  return status?.windows_endpoints?.driver?.state === "not_installed";
}

/** One line about the Audivane driver for the Device page, or null when it
 *  runs (or the engine is not on Windows). */
export function windowsDriverNote(status: DriverStatus): string | null {
  const driver = status?.windows_endpoints?.driver;
  switch (driver?.state) {
    case "not_installed":
      return "Limited version: in your player, choose the Audivane DSP or Audivane Direct output. Windows sound output, routing and endpoint volume need the Audivane driver, which needs Windows Test Mode. Turn it on, restart and run setup again to add it.";
    case "not_loaded":
      return `The Audivane driver is installed but not running. ${driver.reason}`;
    case "pending":
      return "Restart Windows to finish setting up the Audivane driver.";
    default:
      return null;
  }
}

/** What Windows calls an input on the Device page. */
export function windowsInputName(input: Pick<WindowsInput, "sink" | "source">): string {
  const direct = input.sink === "direct";
  if (input.source === "player") return direct ? "Audivane Direct" : "Audivane DSP";
  return direct ? "Direct (Audivane)" : "DSP (Audivane)";
}

export interface WindowsInputsNote {
  text: string;
  muted: { sink: SinkChoice; source: WindowsInputSource; name: string }[];
}

/** One line for the Device page when an input is muted because another
 *  plays (first come, first served), with the muted ones to switch to. */
export function windowsInputsNote(status: DriverStatus): WindowsInputsNote | null {
  const inputs = status?.windows_endpoints?.inputs ?? [];
  const heard = inputs.find((i) => i.heard);
  const muted = inputs.filter((i) => !i.heard);
  if (!heard || muted.length === 0) return null;
  const names = muted.map(windowsInputName);
  const list = names.length === 1 ? names[0] : `${names.slice(0, -1).join(", ")} and ${names[names.length - 1]}`;
  return {
    text: `Playing from ${windowsInputName(heard)}. ${list} ${names.length === 1 ? "is" : "are"} muted until it stops.`,
    muted: muted.map((i) => ({ sink: i.sink, source: i.source, name: windowsInputName(i) })),
  };
}

import type { Status } from "../api/generated";
import { fmtRate } from "./format";

type ProjectionStatus = Pick<Status, "state" | "output_rate">
  & Partial<Pick<Status, "cpu_projection" | "outputs">>;

export function cpuProjectionWarning(status: ProjectionStatus | null | undefined): string | null {
  if (status?.state !== "playing") return null;
  const outputs = [
    { label: "Main output", rate: status.output_rate, price: status.cpu_projection },
    ...(status.outputs?.followers ?? []).filter((f) => f.state !== "parked").map((follower) => ({
      label: follower.device,
      rate: follower.device_rate,
      price: follower.cpu_projection,
    })),
  ];
  const pinned = outputs.find((output) => output.price?.pinned_solver_overload);
  return pinned
    ? `${pinned.label} at ${fmtRate(pinned.rate)} is over the CPU budget with a pinned Circuit Lab solver rate. The pin stays in effect.`
    : null;
}

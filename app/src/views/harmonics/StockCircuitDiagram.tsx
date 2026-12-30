import { useMemo } from "react";
import type { CircuitAssembly } from "../../lib/harmonics/harmonicsCircuitAssembly";
import type { WorkspacePart } from "./CircuitWorkspace";
import { CustomSchematic } from "./custom/CustomSchematic";
import { stockToSchematic } from "./stockToSchematic";

export function StockCircuitDiagram({ assembly, parts, selected, select }: {
  assembly: CircuitAssembly;
  parts: WorkspacePart[];
  selected: string;
  select: (id: string) => void;
}) {
  const { circuit, ownerOf } = useMemo(() => stockToSchematic(assembly), [assembly]);
  const edited = useMemo(() => new Set(parts.filter(p => p.edited).map(p => p.id)), [parts]);
  return <CustomSchematic circuit={circuit} selected={selected} select={select} edited={edited} ownerOf={ownerOf} />;
}

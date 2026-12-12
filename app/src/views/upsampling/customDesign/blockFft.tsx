// Spectral block designs: the block size (input or output frames) and the
// overlap between blocks.

import { Seg } from "../../../components/Seg";
import { fmtInt } from "../../../lib/format";
import type { FieldError, FilterDesign } from "../../../api/types";
import { blockChoices, blockSize } from "../../../lib/upsampling/filterDesign";
import { FieldErrors, Row } from "./parts";
import type { Edit } from "./types";

export function BlockRow({ design: d, onEdit, off, errors }: { design: Extract<FilterDesign, { kind: "block_fft" }>; onEdit: Edit; off: boolean; errors: FieldError[] | undefined }) {
  const { which, size } = blockSize(d.block);
  const choices = blockChoices(which);
  return (
    <>
      <Row label="Block" title="The size of each transformed block: longer is a sharper brick wall and more delay">
        <Seg<"input" | "output">
          label="Block counts"
          value={which}
          disabled={off}
          onChange={(w) => onEdit({ ...d, block: w === "input" ? { input: 16384 } : { output: 1 << 20 } })}
          options={[
            ["input", "Input frames", "The block is a number of input frames (1,024 to 65,536): the same time at every ratio"],
            ["output", "Output frames", "The block is a number of output frames (up to 4M): a shorter time at a higher ratio"],
          ]}
        />
        <select className="plain" aria-label="Block size" title="Frames per block, a power of two" disabled={off} value={String(size)} onChange={(e) => onEdit({ ...d, block: which === "input" ? { input: Number(e.target.value) } : { output: Number(e.target.value) } })}>
          {choices.map((n) => (
            <option key={n} value={String(n)}>
              {fmtInt(n)}
            </option>
          ))}
        </select>
      </Row>
      <FieldErrors errors={errors} />
      <Row label="Overlap">
        <Seg
          label="Block overlap"
          value={d.overlap}
          disabled={off}
          onChange={(overlap) => onEdit({ ...d, overlap })}
          options={[
            ["half", "Half", "Blocks overlap by half: lighter on CPU"],
            ["quarter_average", "Quarter, averaged", "Blocks step by a quarter and average: smoother, twice the work"],
          ]}
        />
      </Row>
    </>
  );
}

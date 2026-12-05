// The Custom filter editor: one `FilterDesign` edited field by field. Every
// edit goes through `onEdit` (the store checks it, then sends it or keeps it
// as a draft); the
// live `check_design` result shows each field's error next to it and the
// per-rate plan (taps, memory, CPU) under the controls.
//
// This file is the entry: the pieces are in ./customDesign (the check, the
// rows, a panel per design kind, the plan readout and the advanced fields).

export { AdvancedDesign } from "./customDesign/advanced";
export { BasisNote, baseLabel } from "./customDesign/basis";
export { useDesignCheck, type CheckState } from "./customDesign/check";
export { CustomDesignControls } from "./customDesign/controls";
export { FieldErrors } from "./customDesign/parts";
export { MixSlider } from "./customDesign/phase";
export type { CustomProps } from "./customDesign/types";

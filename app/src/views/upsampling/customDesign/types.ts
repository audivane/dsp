// The Custom design editor's shared types: the edit callback the store
// receives, and the props the design panels read.

import type { FieldError, FilterDesign, RateTarget, UpsamplerResponse } from "../../../api/types";
import type { CheckState } from "./check";

export type Edit = (d: FilterDesign, ok?: string) => void;

export interface CustomProps {
  design: FilterDesign;
  onEdit: Edit;
  /** Field errors to show: the live check's, plus a refusal the engine named a field in. */
  errors: readonly FieldError[];
  check: CheckState;
  target: RateTarget;
  off: boolean;
  /** The measured response, when it is for this design. */
  measured: UpsamplerResponse | null;
  /** Source rate the readouts are for. */
  readoutRate: number;
  /** Advanced is open: its errors show there, not in the general list. */
  advancedOpen: boolean;
  /** The design that plays now (the draft is compared with it). */
  applied?: FilterDesign | null;
  /** The preview's refusal of the shown draft, as the engine worded it. */
  previewError?: string | null;
}

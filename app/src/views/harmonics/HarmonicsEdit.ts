/** The stage edit callback the harmonics editors share. */

import type { HarmonicsConfig } from "../../api/types";

export type Edit = (fn: (c: HarmonicsConfig) => HarmonicsConfig, mode?: "drag" | "commit") => void;

import type { LayerSettings } from "../../lib/harmonics/harmonicsDevices";

export type LayerEdit = (fn: (c: LayerSettings) => LayerSettings, mode?: "drag" | "commit") => void;

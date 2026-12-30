// Where the player view finds its EnginePlayer: the engine transport's
// player, or the in-memory fake in the dev preview (`?player=fake`).

import type { EnginePlayer } from "../../api/engine/player";
import type { Transport } from "../../api/transport";
import { fakePlayerPreview } from "../../lib/engineUi";
import { createFakePlayer } from "./fakePlayer";

let preview: EnginePlayer | null = null;

export function previewFakePlayer(): EnginePlayer {
  if (!preview) preview = createFakePlayer();
  return preview;
}

export function playerFromTransport(transport: Transport): EnginePlayer | null {
  const candidate = (transport as Transport & { player?: EnginePlayer }).player;
  if (candidate && typeof candidate.add === "function") return candidate;
  if (fakePlayerPreview()) return previewFakePlayer();
  return null;
}

// The Media Session on the main thread: track metadata, artwork, position
// and the play/pause/seek/previous/next handlers, wired to the EnginePlayer.

import type { EnginePlayer, PlayerState, PlayerTrack } from "../../api/engine/player";

export interface MediaImageLike {
  src: string;
  sizes?: string;
  type?: string;
}

export interface MediaMetadataLike {
  title: string;
  artist: string;
  album: string;
  artwork: MediaImageLike[];
}

export type MediaPlaybackState = "none" | "paused" | "playing";

interface MediaSessionLike {
  metadata: unknown;
  playbackState: MediaPlaybackState;
  setActionHandler(action: MediaSessionAction, handler: ((details: MediaSessionActionDetails) => void) | null): void;
  setPositionState?(state?: MediaPositionState): void;
}

export function mediaSessionOrNull(): MediaSessionLike | null {
  try {
    if (typeof navigator !== "undefined" && "mediaSession" in navigator) {
      return navigator.mediaSession as unknown as MediaSessionLike;
    }
  } catch {
    /* no media session */
  }
  return null;
}

function mediaMetadataFor(track: PlayerTrack | null): MediaMetadataLike | null {
  if (!track) return null;
  return {
    title: track.title || track.fileName,
    artist: track.artist ?? "",
    album: track.album ?? "",
    artwork: track.coverUrl ? [{ src: track.coverUrl, sizes: "512x512" }] : [],
  };
}

/** Install the action handlers for one player; returns the cleanup. */
export function installMediaSession(player: EnginePlayer, session: MediaSessionLike | null = mediaSessionOrNull()): () => void {
  if (!session) return () => undefined;
  const handlers: Array<[MediaSessionAction, (details: MediaSessionActionDetails) => void]> = [
    ["play", () => player.play()],
    ["pause", () => player.pause()],
    [
      "seekto",
      (details) => {
        if (typeof details.seekTime === "number" && Number.isFinite(details.seekTime)) player.seek(details.seekTime);
      },
    ],
    ["previoustrack", () => player.previous()],
    ["nexttrack", () => player.next()],
  ];
  for (const [action, handler] of handlers) {
    try {
      session.setActionHandler(action, handler);
    } catch {
      /* action not supported here */
    }
  }
  return () => {
    for (const [action] of handlers) {
      try {
        session.setActionHandler(action, null);
      } catch {
        /* already gone */
      }
    }
  };
}

/** Push metadata, playback state and position into the Media Session. */
export function syncMediaSession(state: PlayerState, session: MediaSessionLike | null = mediaSessionOrNull()): void {
  if (!session) return;
  const track = state.queue[state.index] ?? null;
  const meta = mediaMetadataFor(track);
  if (meta) {
    try {
      session.metadata = typeof MediaMetadata !== "undefined" ? new MediaMetadata(meta) : meta;
    } catch {
      session.metadata = meta;
    }
  } else {
    session.metadata = null;
  }
  session.playbackState = state.playing ? "playing" : "paused";
  if (!session.setPositionState) return;
  if (track && track.duration !== null && Number.isFinite(track.duration) && track.duration > 0 && Number.isFinite(state.position)) {
    const position = Math.max(0, Math.min(track.duration, state.position));
    try {
      session.setPositionState({ duration: track.duration, playbackRate: 1, position });
    } catch {
      /* the browser refused this position */
    }
  }
}

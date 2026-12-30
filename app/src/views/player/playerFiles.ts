// Audio file picking for the player: multiple files, and a folder through
// `showDirectoryPicker` where the browser has it (otherwise the view's
// `webkitdirectory` input).

export const AUDIO_ACCEPT = "audio/*,.wav,.flac,.mp3,.m4a,.aac,.ogg,.oga,.opus,.webm,.mka,.aiff,.aif,.alac,.wv,.ape";

const AUDIO_EXT = /\.(wav|flac|mp3|m4a|aac|ogg|oga|opus|webm|mka|aiff|aif|alac|wv|ape)$/i;

export function isAudioFile(file: File): boolean {
  if (file.type && file.type.startsWith("audio/")) return true;
  return AUDIO_EXT.test(file.name);
}

interface DirectoryHandleLike {
  kind: string;
  name: string;
  values?: () => AsyncIterable<DirectoryHandleLike | FileHandleLike>;
  entries?: () => AsyncIterable<[string, DirectoryHandleLike | FileHandleLike]>;
}

interface FileHandleLike {
  kind: string;
  name: string;
  getFile: () => Promise<File>;
}

export function hasDirectoryPicker(): boolean {
  return typeof window !== "undefined" && typeof (window as unknown as { showDirectoryPicker?: unknown }).showDirectoryPicker === "function";
}

async function collectFolder(dir: DirectoryHandleLike, out: File[]): Promise<void> {
  if (dir.values) {
    for await (const handle of dir.values()) {
      if (handle.kind === "file") {
        const file = await (handle as FileHandleLike).getFile();
        if (isAudioFile(file)) out.push(file);
      } else if (handle.kind === "directory") {
        await collectFolder(handle as DirectoryHandleLike, out);
      }
    }
    return;
  }
  if (dir.entries) {
    for await (const [, handle] of dir.entries()) {
      if (handle.kind === "file") {
        const file = await (handle as FileHandleLike).getFile();
        if (isAudioFile(file)) out.push(file);
      } else if (handle.kind === "directory") {
        await collectFolder(handle as DirectoryHandleLike, out);
      }
    }
  }
}

/** Pick a folder with `showDirectoryPicker`; null when it is not available or cancelled. */
export async function pickFolderAudio(): Promise<File[] | null> {
  if (!hasDirectoryPicker()) return null;
  const picker = (window as unknown as { showDirectoryPicker: () => Promise<DirectoryHandleLike> }).showDirectoryPicker;
  try {
    const dir = await picker();
    const out: File[] = [];
    await collectFolder(dir, out);
    return out;
  } catch (e) {
    if (e instanceof DOMException && e.name === "AbortError") return [];
    if (e instanceof Error && e.name === "AbortError") return [];
    throw e;
  }
}

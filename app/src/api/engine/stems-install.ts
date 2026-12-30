// The daemon validates a private stage and reserves a single import slot.
// Restrict copy-based publication to that rename, never arbitrary directories.
export function isStemsInstall(from: string, to: string): boolean {
  return /^\/data\/stems\/\.import-0-\d+$/.test(from)
    && /^\/data\/stems\/[a-z0-9_-][a-z0-9._-]{0,63}$/.test(to);
}

const MANIFEST = "stems-model.json";

interface Directory {
  entries(): AsyncIterable<[string, Directory | FileSystemFileHandle]>;
  kind: "directory";
  getDirectoryHandle(name: string, options?: { create?: boolean }): Promise<Directory>;
  getFileHandle(name: string, options?: { create?: boolean }): Promise<FileSystemFileHandle>;
  removeEntry(name: string, options: { recursive: boolean }): Promise<void>;
}

export async function installStemsDirectory(
  parent: Directory,
  stage: Directory,
  stageName: string,
  id: string,
  copy: (file: File, target: FileSystemFileHandle) => Promise<void>,
): Promise<void> {
  try {
    await parent.getDirectoryHandle(id);
    throw new DOMException("Model already exists", "InvalidModificationError");
  } catch (e) {
    if ((e as Error).name !== "NotFoundError") throw e;
  }
  const manifest = await (await stage.getFileHandle(MANIFEST)).getFile();
  const dest = await parent.getDirectoryHandle(id, { create: true });
  async function copyGraphs(src: Directory, dst: Directory): Promise<void> {
    for await (const [name, entry] of src.entries()) {
      if (src === stage && name === MANIFEST) continue;
      if (entry.kind === "directory") {
        await copyGraphs(entry, await dst.getDirectoryHandle(name, { create: true }));
      } else {
        await copy(await entry.getFile(), await dst.getFileHandle(name, { create: true }));
      }
    }
  }
  try {
    await copyGraphs(stage, dest);
    // A valid manifest makes the model visible. Only create it after
    // every payload has been flushed and closed. Use the same bounded
    // copy on OPFS implementations with sync handles but no writable streams.
    await copy(manifest, await dest.getFileHandle(MANIFEST, { create: true }));
  } catch (e) {
    await parent.removeEntry(id, { recursive: true }).catch(() => {});
    throw e;
  }
  // Publication succeeded. A cleanup failure cannot undo the install.
  await parent.removeEntry(stageName, { recursive: true }).catch(() => {});
}

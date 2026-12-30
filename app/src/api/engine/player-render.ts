import type { EngineConfig } from "../types";
import type { EngineHost } from "./host";
import type { EngineIpc } from "./ipc-client";
import type { WavExportOptions } from "./player";

type RenderHost = Pick<EngineHost, "writeHostFile" | "readHostFile" | "removeHostPath">;

function wavBlob(bytes: Uint8Array | null): Blob {
  if (!bytes || bytes.length <= 44) throw new Error("The engine returned no WAV data.");
  if (bytes.length > 256 * 1024 * 1024) throw new Error("The exported WAV exceeds 256 MiB.");
  const header = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  // Hound writes fmt directly before data, using WAVE_FORMAT_EXTENSIBLE
  // for float32. Require complete stereo frames and a finalized header.
  const dataStart = 28 + header.getUint32(16, true);
  const size = bytes.length - dataStart;
  if (header.getUint32(0) !== 0x52494646 || header.getUint32(8) !== 0x57415645 ||
      header.getUint32(4, true) !== bytes.length - 8 || size <= 0 || size % 8 ||
      header.getUint16(22, true) !== 2 || header.getUint16(34, true) !== 32 ||
      header.getUint32(dataStart - 8) !== 0x64617461 || header.getUint32(dataStart - 4, true) !== size) {
    throw new Error("The engine returned an invalid or incomplete WAV file.");
  }
  // IoHost transfers a dedicated ArrayBuffer. Preserve the exact byte range.
  const data = bytes.buffer instanceof ArrayBuffer
    ? new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength)
    : bytes.slice();
  return new Blob([data], { type: "audio/wav" });
}

/** One offline job. Files live in the I/O worker, never on the player IPC ring. */
export class PlayerRender {
  private readonly id = crypto.randomUUID().replaceAll("-", "");
  private readonly dir = `/data/render/${this.id}`;
  private disconnected?: Error;
  private finish?: (error?: Error) => void;
  private timer?: ReturnType<typeof setTimeout>;

  constructor(
    private readonly host: RenderHost,
    private readonly ipc: EngineIpc,
    private readonly signal: AbortSignal,
  ) {}

  disconnect(reason: string): void {
    this.disconnected = new Error(reason);
    this.finish?.(this.disconnected);
  }

  handleEvent(event: Record<string, unknown>): void {
    if (event.id !== this.id || !this.finish) return;
    if (event.status === "started") {
      if (!this.signal.aborted) clearTimeout(this.timer);
    } else if (event.status === "done") {
      this.finish();
    } else if (event.status === "error") {
      this.finish(new Error(typeof event.message === "string" ? event.message : "WAV export failed."));
    }
  }

  private check(): void {
    this.signal.throwIfAborted();
    if (this.disconnected) throw this.disconnected;
  }

  private readonly cancel = () => {
    // Wait for the engine to close the output before removing its directory.
    this.ipc.send({ cmd: "cancel_render", id: this.id });
    clearTimeout(this.timer);
    this.timer = setTimeout(() => this.finish?.(new Error("WAV export cancellation timed out.")), 15000);
  };

  private async dispatch(path: string): Promise<void> {
    this.check();
    try {
      await new Promise<void>((resolve, reject) => {
        this.finish = (error) => error ? reject(error) : resolve();
        this.signal.addEventListener("abort", this.cancel, { once: true });
        this.timer = setTimeout(() => {
          this.ipc.send({ cmd: "cancel_render", id: this.id });
          reject(new Error("The engine did not start the WAV export in time."));
        }, 15000);
        this.ipc.send({ cmd: "render", id: this.id, path });
      });
    } finally {
      clearTimeout(this.timer);
      this.finish = undefined;
      this.signal.removeEventListener("abort", this.cancel);
    }
  }

  async run(path: string, cfg: EngineConfig, options: WavExportOptions): Promise<Blob> {
    const { stems, stemIndex } = options;
    const dry = stemIndex !== undefined;
    if (dry && (!stems || !Number.isInteger(stemIndex) || stemIndex < 0 || stemIndex >= 6)) {
      throw new Error("Select one of the six stems.");
    }
    if (!dry && (cfg.stems?.enabled || cfg.varispeed?.enabled)) throw new Error("Turn off stems and varispeed before exporting.");
    const { driveDb, destination, tail, matchLevel = true } = options;
    const speaker = dry ? undefined : options.speaker;
    const trimDb = matchLevel ? -24 : options.trimDb;
    if (!dry && !speaker && cfg.chain.speaker?.enabled) throw new Error("Choose the speaker model file for this export.");
    if (speaker && speaker.size > 64 * 1024 * 1024) throw new Error("The speaker model exceeds 64 MiB.");
    if (speaker && !(driveDb >= -36 && driveDb <= 0 && trimDb >= -60 && trimDb <= 0)) {
      throw new Error("Use speaker drive between -36 and 0 dB and trim between -60 and 0 dB.");
    }

    // Snapshot before any asynchronous work. Rust reads compensation from
    // the selected coefficients and checks it against the destination.
    const { quantum, volume } = cfg;
    const modelPath = `${this.dir}/speaker.json`;
    const chain = { ...cfg.chain, speaker: speaker ? {
      enabled: true, drive_db: driveDb, trim_db: trimDb, path: modelPath, compensated: false,
    } : undefined };
    const settings = new TextEncoder().encode(JSON.stringify({
      chain, quantum, volume, destination, tail, stems, stem_index: stemIndex, match_level: speaker ? matchLevel : undefined,
      physical_design: speaker ? options.physicalDesign : undefined,
    }));
    try {
      if (speaker) {
        const data = await speaker.arrayBuffer();
        this.check();
        await this.host.writeHostFile(modelPath, data);
        this.check();
      }
      await this.host.writeHostFile(`${this.dir}/settings.json`, settings);
      await this.dispatch(path);
      this.check();
      const bytes = await this.host.readHostFile(`${this.dir}/output.wav`);
      this.check();
      return wavBlob(bytes);
    } finally {
      // Storage can disappear with the engine. Cleanup must not hide a
      // render failure or discard an already completed download.
      await this.host.removeHostPath(this.dir, true).catch(() => undefined);
      this.check();
    }
  }
}

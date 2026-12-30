import { prepareComparison, type ComparisonAudio, type PreparedPair } from "./comparisonLogic";

export type ListeningPair = Pick<PreparedPair, "recipe" | "labels"> & { audio: ComparisonAudio };
type Reply = { ready: true } | { audio: ComparisonAudio } | { error: string };

export async function analyse(pair: PreparedPair, signal: AbortSignal): Promise<ListeningPair> {
  signal.throwIfAborted();
  let worker: Worker | undefined;
  let timeout: ReturnType<typeof setTimeout> | undefined;
  let stop: () => void = () => {};
  try {
    const audio = await new Promise<ComparisonAudio>((resolve, reject) => {
      stop = () => reject(Error("Cancelled"));
      signal.addEventListener("abort", stop, { once: true });
      worker = new Worker(new URL("./analysis.worker.ts", import.meta.url), { type: "module" });
      worker.onmessage = ({ data }: MessageEvent<Reply>) => {
        if ("ready" in data) worker!.postMessage(pair, [pair.a.buffer]);
        else if ("audio" in data) resolve(data.audio);
        else reject(Error(data.error));
      };
      worker.onerror = () => reject(Error("Audio analysis unavailable."));
      timeout = setTimeout(() => reject(Error("Analysis timed out.")), 30000);
    });
    return { audio, labels: pair.labels, recipe: pair.recipe };
  } catch (error) {
    // Some embedded webviews reject workers on a custom URL scheme.
    // Fall back only if worker startup failed before transferring the PCM.
    if (signal.aborted || pair.a.byteLength === 0) throw error;
    return { audio: prepareComparison(pair), labels: pair.labels, recipe: pair.recipe };
  } finally {
    clearTimeout(timeout);
    signal.removeEventListener("abort", stop);
    worker?.terminate();
  }
}

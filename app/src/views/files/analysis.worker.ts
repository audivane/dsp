import { prepareComparison, type PreparedPair } from "./comparisonLogic";

// Both views share the one native response. Return the six planar channels
// by transfer, then let the caller terminate this disposable worker.
self.onmessage = ({ data }: MessageEvent<PreparedPair>) => {
  try {
    const audio = prepareComparison(data);
    self.postMessage({ audio }, { transfer: audio.channels.flat().map((channel) => channel.buffer) });
  } catch (error) {
    self.postMessage({ error: error instanceof Error ? error.message : "Audio analysis failed." });
  }
};
self.postMessage({ ready: true });

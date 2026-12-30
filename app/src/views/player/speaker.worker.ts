import { inspectSpeaker } from "../../lib/physicalDesign";

// Room impulses can fill most of the 64 MiB file. Parse them off the main
// thread and pass only editable controls back to the view.
self.onmessage = async ({ data }: MessageEvent<File>) => {
  try {
    if (data.size > 64 * 1024 * 1024) throw Error("Choose a speaker model up to 64 MiB.");
    const source = inspectSpeaker(JSON.parse(await data.text()));
    self.postMessage({ source });
  } catch (e) {
    self.postMessage({ error: e instanceof Error && !(e instanceof SyntaxError) ? e.message : "Choose a valid Speaker Lab JSON export." });
  }
};

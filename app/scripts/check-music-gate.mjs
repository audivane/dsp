// Desktop build gate for the demo-only "Your music" engine.
//
// Usage (after `npm run build`, or via `npm run check:music-gate`):
//   node scripts/check-music-gate.mjs [distDir]
//
// Without VITE_DSP_DEMO_MUSIC=1, a desktop build must contain no `.wasm`
// asset and no render.worker chunk. With the flag set the build is the demo
// build and is only reported.
import { existsSync, readdirSync } from "node:fs";
import { join, relative, resolve } from "node:path";

const dist = resolve(process.argv[2] ?? "dist");
if (!existsSync(dist)) {
  console.error(`check-music-gate: ${dist} does not exist; run npm run build first`);
  process.exit(1);
}

const files = [];
const walk = (dir) => {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const path = join(dir, entry.name);
    if (entry.isDirectory()) walk(path);
    else files.push(relative(dist, path).split("\\").join("/"));
  }
};
walk(dist);

const wasm = files.filter((file) => /\.wasm$/i.test(file));
const workers = files.filter((file) => /(^|[\/._-])render[._-]?worker([\/._-]|$)/i.test(file));
const leaked = [...new Set([...wasm, ...workers])].sort();

if (process.env.VITE_DSP_DEMO_MUSIC === "1") {
  console.log(`check-music-gate: demo build, ${wasm.length} wasm asset(s), ${workers.length} render.worker chunk(s)`);
} else if (leaked.length > 0) {
  console.error(
    "check-music-gate: desktop build without VITE_DSP_DEMO_MUSIC=1 contains demo-only music assets:\n" +
      leaked.map((file) => `  ${file}`).join("\n"),
  );
  process.exit(1);
} else {
  console.log(`check-music-gate: desktop dist (${files.length} files) has no .wasm or render.worker chunk`);
}

import { readFileSync } from "node:fs";
import { defineConfig } from "vitest/config";
import type { Plugin } from "vite";
import react from "@vitejs/plugin-react";

const packageJson = JSON.parse(readFileSync(new URL("./package.json", import.meta.url), "utf8")) as { name?: string; version?: string };
const appVersion = packageJson.version ?? "0.0.0";

/** Emit the small build manifest the engine transport reads its version from. */
function appBuildManifest(): Plugin {
  return {
    name: "audivane-build-manifest",
    apply: "build",
    generateBundle() {
      this.emitFile({
        type: "asset",
        fileName: "build-manifest.json",
        source: `${JSON.stringify({ name: packageJson.name ?? "audivane-dsp-ui", version: appVersion }, null, 2)}\n`,
      });
    },
  };
}

// The wasm engine needs cross-origin isolation (SharedArrayBuffer + shared
// WebAssembly.Memory). The engine module itself is fetched from a runtime URL
// (engine-web.wasm), so a build never requires the Rust artifact.
const isolationHeaders = {
  "Cross-Origin-Opener-Policy": "same-origin",
  "Cross-Origin-Embedder-Policy": "require-corp",
  "Cross-Origin-Resource-Policy": "same-origin",
};

// Tauri expects a fixed port in dev and serves the built files from `dist`.
export default defineConfig({
  plugins: [react(), appBuildManifest()],
  define: {
    __APP_VERSION__: JSON.stringify(appVersion),
  },
  clearScreen: false,
  // The browser mock reads the engine's harmonics presets from crates/protocol/catalog.
  server: { port: 1430, strictPort: true, host: "127.0.0.1", headers: isolationHeaders, fs: { allow: [".", "../crates/protocol/catalog"] } },
  preview: { port: 1431, strictPort: true, host: "127.0.0.1", headers: isolationHeaders },
  worker: { format: "es" },
  envPrefix: ["VITE_", "TAURI_ENV_"],
  build: {
    target: "es2022",
    outDir: "dist",
    emptyOutDir: true,
    sourcemap: false,
    chunkSizeWarningLimit: 800,
    rolldownOptions: {
      output: {
        // Split the bundle along feature lines so no single chunk trips the
        // 800 kB warning. Static chunks keep load order identical.
        codeSplitting: {
          groups: [
            { name: "react", test: /node_modules[\\/](react|react-dom|scheduler)[\\/]/ },
            { name: "tauri", test: /node_modules[\\/]@tauri-apps[\\/]/ },
            { name: "desktop-files", test: /[\\/]src[\\/]views[\\/]files[\\/]/, priority: 20, includeDependenciesRecursively: false },
            { name: "harmonics", test: /[\\/]src[\\/]views[\\/]Harmonics/ },
            { name: "views", test: /[\\/]src[\\/]views[\\/]/ },
            { name: "app", test: /[\\/]src[\\/]/ },
          ],
        },
      },
    },
  },
  test: {
    environment: "node",
    include: ["src/**/*.test.ts"],
  },
});

import { defineConfig } from "vitest/config";
import react from "@vitejs/plugin-react";

// Tauri expects a fixed port in dev and serves the built files from `dist`.
export default defineConfig({
  plugins: [react()],
  clearScreen: false,
  // The browser mock reads the engine's harmonics presets from crates/protocol/catalog.
  server: { port: 1430, strictPort: true, host: "127.0.0.1", fs: { allow: [".", "../crates/protocol/catalog"] } },
  preview: { port: 1431, strictPort: true, host: "127.0.0.1" },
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

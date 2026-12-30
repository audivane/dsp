// This app's version, from the build manifest (vite.config.ts defines
// __APP_VERSION__ from package.json and emits build-manifest.json).

declare const __APP_VERSION__: string | undefined;

export const APP_VERSION: string | null = typeof __APP_VERSION__ !== "undefined" ? __APP_VERSION__ : null;

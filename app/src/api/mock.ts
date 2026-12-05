// In-memory stand-in for the daemon, used when the app runs in a plain
// browser (`npm run dev`, Playwright, vitest). It implements the protocol
// with the daemon's semantics (docs/control-plane.md): presets, devices,
// volume, split EQ, the IR chain and config/presets events. It echoes state
// like the daemon does and simulates meters at 30 Hz.
//
// URL switches (dev only): `?engine=down` starts with the engine "not
// running"; `?apps` starts in Selected-apps routing; `?split` starts with a
// split L/R EQ; `?overlays=demo` adds the built-in Harman target next to the
// simulated measurement the mock otherwise always has, and `?overlays=none`
// starts with no overlays at all (clean screenshots); `?measure=silent` makes
// "Match to this track" hear side B as silent (its no-match path).
//
// This file is the entry: the daemon's state and plumbing are in ./mock/daemon
// and its methods in the area modules beside it (see ./mock).

export { MOCK_APP_VERSION, MOCK_LIMITS } from "./mock/fixtures";
export { MockDaemon } from "./mock/daemon";
export { type MockLatency, MockTransport } from "./mock/transport";

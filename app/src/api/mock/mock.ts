// In-memory stand-in for the daemon, used when the app runs in a plain
// browser (the Vite dev server, the scripted captures, the tests). It implements the protocol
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
// This file is the entry: the daemon's state and plumbing are in ./daemon
// and its methods in the area modules beside it.

export { MOCK_APP_VERSION, MOCK_LIMITS } from "./fixtures";
export { MockDaemon } from "./daemon";
export { MockTransport } from "./transport";

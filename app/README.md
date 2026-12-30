# Audivane DSP desktop app

The desktop app uses Tauri 2, React 19, TypeScript and Vite, talking to the
`audivane-dsp` daemon over its local control socket
([docs/control-plane.md](../docs/control-plane.md)).

```text
app/
  src/                 React frontend
    api/generated/     TypeScript types generated from crates/protocol (ts-rs); do not edit
    api/types.ts       Re-exports of api/generated used by the UI
    api/mock/mock.ts   In-memory mock daemon for browser dev, Playwright and Vitest
    api/tauri.ts       Tauri IPC transport (commands and event channel)
    store/             App state (useSyncExternalStore) and meter buffer
    lib/               EQ maths, ParametricEQ.txt parser, passthrough wording, throttle, undo
    views/, components/
  src-tauri/           Rust shell: daemon client, tray, service control, windows
  scripts/             Type generation, screenshots and showcase captures
```

## Desktop file playback

See [Files](../docs/desktop-files.md) for routing and format limits.
`src-tauri/src/files` owns decoded audio, codec preparation and offline
delivery. Only the main window can call the file commands. The daemon's
existing configuration is read once per DSP job. No new daemon RPCs are
needed. `src/views/files` owns streaming playback and prepared trials.

Run `npm run test:files` with Playwright Chromium installed for the muted
desktop workflow using a synthetic command adapter. Native tests in
`cargo nextest run -p audivane-dsp-ui` exercise FFmpeg when available.

## Browser development (mock daemon)

```sh
cd app
npm ci
npm run dev            # http://127.0.0.1:1430
```

Outside Tauri, the frontend uses `MockDaemon` (`src/api/mock/mock.ts`), simulating
config, presets, streams, devices, A/B, volume and 30 Hz meters with daemon
protocol semantics (including `BAD_STATE` on preset name conflicts, EQ-only
imports, device capabilities and volume validation). In the browser console,
`window.avdsp` exposes the store and `window.avdspShell` exposes the mock
desktop shell. The demo build (`VITE_DSP_DEMO_MUSIC=1`) leaves both out, since
the store holds a blind run's secret; `VITE_DSP_TEST_HOOKS=1` or the dev
server brings them back.

### Your music (demo build only)

With `VITE_DSP_DEMO_MUSIC=1`, "Try your music" (in the website's demo bar, or
the app's own bar without one) and `?music` open a mode where the visitor's
own passage plays as side A ("Original") and its offline Harmonics render
(`set_amp` or `class_a_ss_amp`, stock drive, pinned wasm in a module worker)
as side B. `MusicEngine` (`src/api/music/engine.ts`) sits beside
`MockDaemon`: the daemon delegates `set_ab`, `ab_select`, `ab_blind`,
`ab_measure`, `status.ab` and meters to it, and refuses every hidden feature
by the call table in `src/api/musicMode.ts` (`musicMode.test.ts` fails on an
unclassified call). Only Your music and A/B compare show while it is on; "Back
to the simulated demo" restores the saved config. Desktop only: phones, small
screens, low-memory devices and browsers without WebAssembly, module workers,
Web Audio or `crypto.subtle` are refused before any file is read.

```sh
npm run build:demo-music   # demo build into test-results/dist-demo, plus its gate report
npx playwright test        # e2e/music.spec.ts in Chromium and Firefox (port 1441)
```

Supported URL query switches:

- `?engine=down`: start on the engine-not-running screen (Start engine brings
  it up).
- `?split`: start with split L/R EQ.
- `?apps`: start in Selected-apps routing mode.
- `?overlays=demo` or `?overlays=none`: add a built-in target overlay beside
  the simulated room measurement, or clear default overlays.
- `?device=SPK`: 48 kHz / S16-only USB speaker (caps rates, formats, ratio and
  dither).
- `?device=USB48`: 48 kHz-only DAC (exercises the engine bypass resampler).
- `?device=IFACE`: 8-channel interface (exercises output channel pair
  selection).
- `?device=USB`: hi-res DAC supporting 1.4112, 1.536, 2.8224 and 3.072 MHz in
  S32 (for ×32 and ×64).
- `?followers=USB,SPK`: start with follower outputs configured (SPK starts
  42 ms late, exercising the unaligned case).
- `?playing=<rate>`: set the initial playing rate.
- `?engine_version=<version>`: simulate a daemon version mismatch.
- `?legacy_streams`: simulate an older daemon without `set_stream_volume`.
- `?measure=silent`: make "Match to this track" see silence on side B.
- `?slow_build=<s>` and `?build_timeout=<s>`: simulate slow upsampler builds.
- `?window=popup|osd`: render the tray popup or on-screen display view.
- `?keys=none|declined|x11`, `?notray`, `?kde`, `?platform=windows|linux`:
  simulate desktop shell capabilities and OS differences.

## Checks and code generation

```sh
npm run typecheck      # tsc --noEmit
npm test               # Vitest unit suite
npm run build          # tsc + Vite production bundle into dist/
npm run screenshots -- --views eq,conv,ups,out,routing,ab,device
                       # effect views: pitch,crossfeed,harmonics,limiter
```

Regenerate derived assets after protocol, DSP or target changes:

```sh
npm run gen:types      # ts-rs export from crates/protocol (feature `ts`) into src/api/generated
npm run gen:eq-fixture # reference EQ responses from dsp-core for eqmath.test.ts
npm run gen:targets    # AutoEq target curves into src/assets/targets (network)
```

## Rust shell (`src-tauri`)

`app/src-tauri` (`audivane-dsp-ui`) is a Cargo workspace member excluded from
default members. All GTK and WebKitGTK code sits behind the `gui` feature, so
headless machines can still run its pure Rust tests (daemon client, socket
path, EQ, IR header and tray text):

```sh
# from the repository root
cargo nextest run --workspace
cargo test -p audivane-dsp-ui
```

Building the GUI binary requires `webkit2gtk-4.1`, `gtk3` and a built frontend
in `app/dist` (embedded at compile time):

```sh
cd app && npm ci && npm run build
cargo build -p audivane-dsp-ui --features gui          # debug binary
npx tauri build --no-bundle                            # release binary (enables `gui` via tauri.conf.json)
cargo build --profile release-ui -p audivane-dsp-ui --features custom-protocol
npx tauri dev                                          # live reload against a running daemon
```

### Rootless Arch sysroot build

On hosts without WebKitGTK headers, build inside `~/.cache/audivane-archroot`
(see `packaging/arch/archroot.sh`) using a separate target directory:

```sh
R=~/.cache/audivane-archroot/enter.sh
W=$PWD
$R bash -lc "cd $W/app && npm ci && npm run build"
$R bash -lc "cd $W && CARGO_TARGET_DIR=$W/target/arch cargo build -p audivane-dsp-ui --features gui"
$R bash -lc "cd $W && CARGO_TARGET_DIR=$W/target/arch cargo clippy -p audivane-dsp-ui --features gui --all-targets"
$R bash -lc "cd $W/app && CARGO_TARGET_DIR=$W/target/arch npx tauri build --no-bundle"
```

## Daemon transport and state model

- **Requests:** One pipelined socket connection (`src-tauri/src/client.rs`)
  handles `daemon_call({method, params?})`, preserving explicit
  `params` (such as `null` to clear EQ with `set_eq(null)`) and reopening
  automatically on the next call after a disconnect. The shell selects the
  daemon socket through `audivane_platform::paths`. Set a nonempty
  `AUDIVANE_DSP_SOCKET` to use a custom socket.
- **Events:** A second socket sends `subscribe` for `meters`, `status`,
  `streams`, `now_playing`, `config`, `presets` and `devices` (`ALL_TOPICS`),
  falling back to the original four (`BASE_TOPICS` in `client.rs`) on older
  daemons. `spectrum` subscribes separately on demand when a plot needs it.
  Events reach the webview over a `tauri::ipc::Channel`, with the latest
  non-meter payloads replayed on reload and reconnect backoff from 0.25 to 3 s.
- **Meter backpressure:** Meters (30 Hz) stop forwarding while the window is
  minimized, and both `meters` and `spectrum` unsubscribe while closed to the
  tray. At most one meter frame stays in flight until the webview acknowledges
  it on the next animation frame (`meters_ack`); newer frames replace queued
  ones. Status, streams, config and preset events are never dropped.
- **Socket discovery:** Uses `$AUDIVANE_DSP_SOCKET`, then
  `$XDG_RUNTIME_DIR/audivane-dsp.sock`, then `/tmp/audivane-dsp-<uid>.sock`.
- **Service start:** On Linux, Start engine calls
  `StartUnit("audivane-dsp.service", "replace")` on the systemd user manager
  over the D-Bus session bus (`zbus`). On Windows, it runs the user's scheduled
  task (`src-tauri/src/win/systemd.rs` over `audivane_platform::service::task`),
  registering it on first use; "Start the engine when I log in" controls the
  task's logon trigger and startup errors come from
  `%LOCALAPPDATA%\Audivane\DSP\engine.log`.
- **Serialized edits:** The daemon is the authority. Every mutation runs
  sequentially through `lib/queue.ts` as an intent (`config → config'`),
  reading current config via `get_config`, applying the intent and re-reading
  the daemon echo. Targeted methods (`set_eq`, `set_convolution`,
  `set_upsampler`, `set_pitch`, `set_varispeed`,
  `set_crossfeed`, `set_harmonics`, `set_limiter`, `set_volume`,
  `set_dsp_enabled`, `set_ab`, `set_routing_mode`, `set_output`, `set_formats`,
  `set_rate`, `set_device`, `set_follower`, `set_stream_volume`) are preferred
  over full `set_config` (used for volume settings). Live slider drags hold
  short-lived local drafts sent at up to ~25 updates per second, keeping at
  most one queued send and always committing the final value on release.
- **Live probe:** `examples/probe.rs --exercise IR1.wav IR2.wav`
  (`cargo run -p audivane-dsp-ui --example probe -- --exercise IR1.wav IR2.wav`)
  exercises UI IPC calls and `config`/`presets` events against a test daemon
  with its own `--socket` and `--config`.
- **Graceful degradation:** Optional calls on older daemons (`list_presets`,
  `list_devices`, `set_volume`, `right`/IR-chain support) disable only the
  affected controls with an inline explanation.

## UI mappings

- **Effect stages and bypass:** Effect stages (pitch, stereo image,
  harmonics, limiter) each have a sidebar tab and view
  (`views/effects/PitchView.tsx` and peers) and write through `AppStore.editStage`,
  showing daemon refusals in `InlineError`. Bypass calls
  `set_dsp_enabled { enabled: false }`, keeping stage settings and routing
  untouched. Stage power buttons preserve settings (`enabled: false` for
  pitch, stereo image and harmonics). Because the protocol has no
  separate disabled flag for EQ or upsampling, their power switches send
  `set_eq(null)` or target `off` while caching previous settings in local
  storage; Convolution off sets each IR's `enabled` flag to false and remembers
  which ones were on. The Pitch page combines pitch shift and varispeed under
  one switch (`AppStore.setPitchPageEnabled`, issuing `set_pitch` and
  `set_varispeed` only for what changed), including **Keep pitch**
  (`keep_pitch` in `views/effects/VarispeedPanel.tsx`: tempo-only mode adding about
  135 ms delay and extra CPU, up to 96 kHz). Shared view maths lives in
  `lib/effects.ts` and `lib/eq/tilt.ts`.
- **Harmonics (`views/harmonics/HarmonicsView.tsx`):** Edits a series device signal path
  (virtual DAC, recording, amplifier, load) from stock systems
  (`harmonics_systems`) or Blank, switching devices between Circuit and
  Approximation modes (`harmonics_circuit_presets`, `harmonics_presets`) with
  control explainers (`HarmonicsExplain`) and triggering background refits.
  Analysis combines test-signal readouts (`harmonics_readout`, including
  `under_load` with sag and bias, and `harmonics_spectrum` via
  `HarmonicsSpectrumPlot`) with live music polling (`harmonics_live` at 4 Hz in
  `HarmonicsLivePanel` while open, paused during blind tests) and Follow music
  (`lib/harmonics/harmonicsFollow.ts`, tracking the music's spectral centre and level).
  Ranges and series helpers live in `lib/effects.ts`.
- **Limiter and Virtual DAC headroom (`views/effects/LimiterView.tsx`):** DSP playback
  always runs the output limiter. Virtual DAC headroom toggles between Auto
  (`auto_headroom`) and Off (`limit`), displaying the held cut in the top bar
  and tray popup (`−1.5 dB held`, `components/HeldHeadroom.tsx`, driven by
  `Status.limiter_held_db` so the popup shows it with meters unsubscribed). If
  an older config clips with the limiter off, `clipNoLimiter` shows a warning
  with "Turn on limiter" (`components/ClipWarning.tsx`, enabling
  `auto_headroom`).
- **EQ, tone and tilt:** Auto preamp (default on) writes `preamp_db` from
  dsp-core's peak boost across bands, `EqProfile.tone` (`views/eq/TonePanel.tsx`,
  bass and treble shelves, ±6 dB) and `EqProfile.tilt` (`lib/eq/eqmath.ts` and
  `lib/eq/tilt.ts`, bounded to ±6 dB/oct and ±24 dB). Tilt curves and auto preamp
  are estimated from the ideal target (the engine's design stays within 0.1 dB
  away from the corners and 0.16 dB inside them at 6 dB/oct). Undo/redo tracks
  EQ edits per gesture and clears on preset load. ParametricEQ.txt import works
  in the EQ header (parsed in TypeScript) or in the preset menu (`import_apo`,
  EQ-only); Copy as ParametricEQ.txt writes `Channel: L/R` sections for a split
  EQ.
- **Convolution and room calibration (`views/effects/ConvolutionView.tsx`):** Displays
  loaded room calibration bundles above the IR list with an enable toggle
  (`bundle_enable`: when off, mains play unfiltered and bundle followers are
  muted), load/unload (`bundle_load`, `bundle_unload`) and per-part gain trims
  (`bundle_gain`). `store.convolution()` excludes tagged bundle items from the
  editable IR list.
- **Volume, balance and stream levels:** Master volume and balance are always
  digital in 64-bit float before dither on every path (DSP, Direct and Bypass),
  using perceptual tapers (`lib/volume/taper.ts`: 80% of volume travel for −40 to
  0 dB and the remaining 20% to the engine minimum; 70% of balance travel for
  ±3 dB and the rest to ±`BALANCE_MAX_DB`). Arrow keys and scroll wheel step
  0.5 dB (Shift 0.1 dB, Alt 0.01 dB, Page Up/Down 6 dB); double-click edits
  exact values or centres balance. `DIG` appears beside the volume while the
  engine scales the signal away from unity. Volume settings
  (`views/device/VolumeSettings.tsx`, bounds checked in `lib/volume/volumeSettings.ts`)
  configure the ceiling, desktop slider policy and volume guard (`off`, `lock`,
  `limit`, max rise rate and app stream cap) via `get_config` and `set_config`
  without overwriting level, balance or mute. "No rise limit (only the cap)"
  sends `max_rise_db_per_s: 0` and restores the last non-zero rate (or 6 dB/s)
  when turned off. On Linux, `views/device/HardwareVolume.tsx` also displays live
  per-card hardware mixer sliders (`get_hardware_volume` /
  `set_hardware_volume`), independent of the engine volume knob. Routing stream
  sliders show dB only (0 dB = 100 % down to −120 dB; desktop percent uses a
  cubic scale) and write via `set_stream_volume` (store `setStreamLevel`),
  disabling when `volume_db` is absent on older daemons.
- **A/B and blind tests (`views/ab/AbView.tsx`, `lib/ab/abCompare.ts`,
  `views/ab/BlindTest.tsx`, `lib/ab/abBlind.ts`):** Stage headers include
  `CompareButton` (`components/StageParts.tsx`), building side B merge patches
  like `avdsp ctl ab stage` via `set_ab` and clearing with `set_ab null`.
  Upsampling's `FilterCompare` sends `{"upsampler": {"preset", "design": null}}`
  like `ab filter`, and Output's Compare B patches `output.bits` and
  `output.dither` (`AppStore.compareOutput`, switching quantizers with a hard
  cut at the crossfade midpoint). Backquote flips sides (`AppStore.abFlip`).
  The A/B view displays `status.ab` (offset, gains, headroom, overs),
  `status.filter_latency_ms` (aligned to the slower side) and overload fallback
  (`status.overload` while `config.ab` is set). "Match to this track"
  (`AppStore.abMeasure`, `lib/ab/abMeasure.ts`) renders when `status.ab` carries
  `measuring`, driving `ab_measure` from `status.ab.measuring` (20 s minimum
  plus 10 s settling window), `level: measured` and `measure_error`. The mock
  runs at about 8 s of music per second and supports
  `daemon.simulateTrackChange()` and `?measure=silent`. Blind tests (ABX, blind
  A/B and preference, 1 to 100 trials) draw hidden sides against a committed
  secret (`lib/ab/abx/commitment.ts`), switch via `ab_select`, score with
  `lib/ab/abx/statistics.ts`, set the non-persisted blind mask (`ab_blind`) and
  export `audivane-blind-1` JSON records.
- **Followers and output pairs (`views/device/FollowersPanel.tsx`, `lib/device/followers.ts`,
  `views/device/OutputPairPicker.tsx`):** Lists saved DACs in order with
  `status.outputs` state chips and details. On Linux, Device > Advanced >
  Maximum extra outputs sets `outputs.max_followers` via `set_max_followers`
  (default 3, 0 for the main output alone). The approximate CPU suggestion
  from `get_follower_limit` only fills the field when selected. Apply confirms
  which devices will stop. Parked devices keep their settings and return
  muted when the limit rises or an earlier device is removed.
  Add, remove, enable, delay trim, volume, Follow main volume
  (`follow_volume`) and channel pair (`output_channels` via `set_device` /
  `set_follower`) send targeted `set_follower` writes (`addFollower`,
  `removeFollower`, `editFollower`); followers with custom stages display
  `own_chain` fields. Picking a follower's device as master offers "Remove it
  and switch" (`moveDeviceToFollower`). Older engines without `outputs` show an
  update note.
- **Per-page presets (`components/PresetMenu.tsx`, `lib/presetParts.ts`):**
  Each stage page mounts `PresetControl part` for its `PresetPart` (`eq`,
  `convolution`, `stereo`, `harmonics`, `upsampling` or `output`), alongside
  whole-chain presets and `blank_preset`. Active names and `modified` flags
  come from `status.preset` and `status.part_presets`.

## EQ graph overlays

The EQ view's Overlays menu (`lib/plot/overlays.ts`, `views/plot/OverlayLayer.tsx`) draws
targets, preference bounds, measurements and the predicted curve (`+EQ`) behind
the EQ graph.

- **Formats:** REW text/CSV, squig.link and AutoEq CSV, or plain `freq dB`
  separated by commas, tabs, semicolons or spaces, with optional headers and
  `*`, `#` or `;` comments. Bounds take `freq, lower, upper` or two
  single-curve files. At least 10 points are required; curves resample onto a
  1/24-octave log grid normalized at a chosen reference frequency (1 kHz
  default).
- **Built-in targets:** Derived from
  [AutoEq](https://github.com/jaakkopasanen/AutoEq) (MIT, revision `7ae0f56`):
  Harman over-ear 2018, Harman in-ear 2019 and diffuse field ISO 11904-1 in
  `src/assets/targets`, plus diffuse field B&K 5128, diffuse field GRAS KEMAR
  and oratory1990 Optimum HiFi in `src/assets/research-targets`, alongside a
  generated speaker tilt exploration band (−1.0 to −0.5 dB/oct), a tilt target
  and flat. Provenance and licences live in the `SOURCES.md` files; no
  published preference bounds are bundled.
- **Storage and rendering:** Stored as one JSON file per overlay in
  `$XDG_CONFIG_HOME/audivane-dsp/overlays/` (`~/.config/...`) via the Tauri
  commands `overlays_list`, `overlay_save` and `overlay_delete`
  (`src-tauri/src/overlays.rs`). `EqGraph.tsx` calls `paintOverlays` and
  `useOverlayRedraw`, and `lib/plot/overlays.ts::eqResponseDb` is the single wrapper
  querying EQ response.

## Upsampling view, plots and meters

- **Rate modes:** Off, Multiply (×1 to ×64), Highest (44.1 to 3072 kHz in the
  same rate family, or Best for DAC = `max_rate_any`) and Fixed rate
  (`{rate}`, fractional or downsampling). The ×32/×64 and 1.5M/3M buttons are
  gated by `dacHighRateBlock` against `status.device_caps` (checking for
  1411.2 kHz or 1536 kHz and 2822.4 or 3072 kHz).
- **Presets and custom designs (`views/upsampling/UpsamplingView.tsx`,
  `views/upsampling/CustomDesign.tsx`, `lib/upsampling/filterDesign.ts`):** Recommended
  (`lib/upsampling/upsamplerRecommended.ts`) sends `set_upsampler` with
  `target {max_rate: 768000}` and `preset: "recommended"`. Preset mode sets
  `UpsamplerConfig.preset` across hierarchical `FilterPreset` rows
  (`lib/upsampling/filterPresets.ts`), validating against rate limits like
  `validate_upsampler` and showing daemon refusals in `upsamplerError`. Edit as
  custom resolves a preset to a `FilterDesign` via `resolve_design` (setting
  `based_on` and comparing by value via `lib/upsampling/filterDesign.ts::sameDesign`).
  Custom edits accept shorthand tap counts (`2^20`, `64k`, `1M`, where
  k = 1024), debounce `check_design`, map errors to `design.…` fields, display
  Cost per rate beside the design rows at 1000 px width or wider, apply
  immediately when valid (`store.editCustomDesign`) and hold invalid edits as a
  local draft (`upsDraft`). Unavailable options remain focusable via
  `aria-disabled`, `aria-describedby` and `components/Why.tsx`.
- **CPU budget and overload:** Designs exceeding real-time limits are refused
  ("Too heavy for this CPU at 768 kHz: ..."). When the engine falls back on
  overload (`Status.overload`), a banner remains above the controls and plots
  are labelled "Saved setting" rather than "Playing now". The mock models both
  in `api/mock/cpuBudget.ts` and `MockDaemon.simulateOverload`.
- **Spectrum and zoomable response plots:** Live spectra (8192- and 32768-point
  FFTs in the daemon, 1/24-octave band power) smooth to 1/3, 1/6, 1/12 or 1/24
  octave via `lib/plot/spectrum.ts::smoothFractionalOctave` as monotone cubic curves.
  Upsampling plots (`views/plot/ZoomPlot.tsx`, `lib/plot/plotView.ts`, measured via
  `upsampler_response`) request zoomed frequency windows from the daemon over
  the analysis connection and list threshold crossings from −0.0001 to −150 dB.
- **Meters:** Status bar meters pause rendering while idle and display
  `peak −x dBFS` (1.5 s hold), `chain ±x dB` (`chain_peak_db − input_peak_db`),
  latched 0 dBFS clip state and a latency tooltip separating the output buffer
  from `filter_latency_ms`.

## Tray, windows and shortcuts

One frontend (`main.tsx`) serves three window labels (`main`, `popup` and
`osd`), each with its own store and event subscription. Linux launches
WebKit web processes on demand.

The main window zooms like a browser: Ctrl+=, Ctrl+-, Ctrl+0 and Ctrl+wheel
(`store/appZoom.ts`; plots keep Ctrl+wheel for their axes) step the `zoom`
app setting (80 to 150 %, Device → Window). The app process applies it with
the webview's own zoom (`windows::apply_zoom`) when the window is made and on
every change. WebKitGTK and WebView2 both count it in `devicePixelRatio`, and
the canvases resize their backing store when that changes
(`lib/plot/canvasScale.ts`). The popup and the on-screen display stay at 100 %.

### Linux

- **Tray (`src-tauri/src/tray.rs`):** Implements StatusNotifierItem over D-Bus
  (`ksni`) with no appindicator dependency. Left click opens the volume popup
  (`views/TrayPopup.tsx`, 320×184, running a secondary `AppStore` and
  `useVolumeModel`, placed near the icon on X11 by `placement.rs`) or menu;
  right click opens the menu; middle click opens the main window; scrolling
  steps volume per 120-unit notch with host direction detection from the
  StatusNotifier watcher owner or `XDG_CURRENT_DESKTOP` (`wheel.rs`) plus a
  manual reverse option.
- **Window lifecycle (`window_life.rs`):** Each WebKit web process uses about
  160 MB while meters run. Closing the main window while a StatusNotifier host
  is registered (`sni_watch.rs`, `IsStatusNotifierHostRegistered`) hides it,
  saves view and scroll position (`main-closing` / `main_close_ready`, 500 ms
  timeout; also saved every 250 ms while scrolling via `main_view_save`),
  queues `destroy()`, terminates its WebKit web process
  (`webkit_web_view_terminate_web_process`), keeps the process alive by
  refusing `ExitRequested`, and unsubscribes `meters` and `spectrum`. Reopening
  recreates the window (`create: false` in `tauri.conf.json`). Popup and OSD
  windows destroy 30 s after hiding. If no StatusNotifier host is present
  (including XEmbed-only panels), closing the main window quits the app.
  `audivane-dsp-ui --hidden` starts in the tray and opens the window after ~3 s
  if no tray host appears.
- **Autostart:** Start at login manages
  `$XDG_CONFIG_HOME/autostart/audivane-dsp-ui.desktop` with
  `Exec=<the app> --hidden` (pointing at the AppImage path when launched from
  an AppImage).
- **Volume keys (`shortcuts.rs`, `volume_step.rs`):** Disabled by default,
  using the GlobalShortcuts portal or X11 key grabs (desktop media keys must be
  unbound first). Repeat activates after 400 ms every 90 ms only when the
  backend reports key releases, capped at +6 dB per hold. Each step issues a
  guarded write (0.1 to 3 dB, default 1 dB, matching the browser mock's
  `volumeKey`) directly from the Rust process: a `STALE_REVISION` refusal
  re-reads status and retries once on the same instance, while `STALE_INSTANCE`
  drops the press. `cargo run -p audivane-dsp-ui --example shortcuts_probe`
  tests portal registration without opening the GUI.
- **On-screen display (~1.2 s):** Uses KDE Plasma's `org.kde.plasmashell`
  `/org/kde/osdService` (`osdService`, `plasma_osd.rs`) via
  `mediaPlayerVolumeChanged` (tapered against the ceiling as 100 %), falling
  back to `showText` for muted, notes, 0 % or failures. Elsewhere it opens the
  app's non-focusable `views/Osd.tsx` window (280×104; shown on non-Plasma
  Wayland only while an Audivane window has focus because GTK 3 cannot prevent
  focus stealing on new Wayland windows).
- **Settings:** Stored in `$XDG_CONFIG_HOME/audivane-dsp/app-settings.json`
  (`ui_settings.rs`) via `ui_settings`, `set_ui_settings` and `set_autostart`.
  All D-Bus operations run off the UI thread with ~2 s timeouts.

### Windows

- **Tray (`src-tauri/src/win/`, `tray/win.rs`):** Uses Tauri's
  notification-area icon (left click for popup or menu, right click for menu,
  middle or double click to show window; no wheel events, so Reverse wheel
  direction is hidden). Closing the window always minimizes to the tray.
- **Volume keys:** Uses global hotkeys via `RegisterHotKey`, suppressing
  Windows' own volume reaction while active and reporting key releases for
  hold-to-repeat.
- **On-screen display:** Always uses `views/Osd.tsx`, shown with
  `SW_SHOWNOACTIVATE` (avoiding Tauri's activating `show`).
- **Autostart and engine:** Start at login manages the `Audivane DSP` Run key
  (`"<app>" --hidden`, `audivane_platform::autostart`, respecting Windows
  Settings under Apps, Startup). Installed binaries place `audivane-dsp`,
  `audivane-dsp-supervisor.exe` and `avdsp` in the install `bin` folder on
  `PATH`. The engine runs under the per-user scheduled task
  `Audivane DSP engine (<user>)` via `audivane-dsp-supervisor.exe` (logging to
  `engine.log`, restarting 2 s after failure, up to 5 failures per minute),
  controlled by `avdsp service start|stop|restart|enable|disable|status`
  (`systemctl --user` on Linux); see
  [packaging/windows/README.md](../packaging/windows/README.md) for installer
  details.

## Fonts

The app bundles a Latin subset of Geist and renamed IBM Plex Mono Latin subsets
as `woff2` files in `src/assets/fonts` under the SIL Open Font License 1.1
(`OFL-Geist.txt`, `OFL-IBM-Plex.txt`; see
[docs/font-licensing.md](../docs/font-licensing.md)). No fonts are fetched over
the network.

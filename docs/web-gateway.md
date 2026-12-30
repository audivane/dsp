# Web gateway

`audivane-web` lets a paired browser on the home network control the engine:
a phone, a tablet or another computer. It is a separate user service
(`audivane-web.service` on Linux, a scheduled task on Windows), off by
default, built from [`crates/web`](../crates/web).
It is a client of the engine's [socket](control-plane.md#socket) like the
desktop app, so stopping or restarting it never touches playback.

The gateway serves the same UI as the desktop app. The page finds the
gateway through a marker in `index.html` and talks to it over one WebSocket
per tab. `avdsp web` pairs, lists and unpairs devices through a local admin
socket; the gateway is the only writer of pairing state.

Plain HTTP on the local network, no TLS. Pairing is the trust boundary: a
paired device is a full controller, like the desktop app.

To turn a computer into a box controlled from a phone, run `avdsp web setup`
(see [Setting up a box](#setting-up-a-box)). `avdsp web check` shows what a
computer still needs, changing nothing.

## Names and places

| Thing | Value |
|---|---|
| Program and unit | `audivane-web`, `audivane-web.service` (Linux), task `Audivane DSP web gateway (<user>)` running `audivane-dsp-supervisor.exe --web` (Windows) |
| Default port | 7380, on both IP stacks |
| Settings | `<config>/web.json`: `{"port": 7380, "extra_hosts": []}`. A missing file means the defaults. |
| Paired devices | `<config>/web-devices.json`, owner-only, token hashes only |
| Uploads | `<data>/files/ir/`, `<data>/files/binaural/`, `<data>/files/room/` |
| Admin socket | `<runtime>/audivane-web.sock`, owner-only |
| UI files | `/usr/share/audivane-dsp/web` when packaged on Linux, `web` beside the program elsewhere (`bin\web` in the Windows install), else `--ui <dir>` |
| Log (Windows) | `<state>\web.log`, started afresh past 1 MiB (the old one becomes `web.log.1`) |

`<config>`, `<data>` and `<runtime>` are the folders from
[`platform::paths`](../crates/platform/src/paths.rs): on Linux
`$XDG_CONFIG_HOME/audivane-dsp`, `$XDG_DATA_HOME/audivane-dsp` and
`$XDG_RUNTIME_DIR/audivane-dsp`; on Windows `%APPDATA%\Audivane\DSP` for
`<config>` and `%LOCALAPPDATA%\Audivane\DSP` for the others (`<state>` too).
There the folder of the admin socket admits only the user and SYSTEM, as for
the engine's socket, and the profile folders keep other users out of the
settings and uploads.

Options: `audivane-web [--ui DIR] [--port N] [--socket PATH]`. `--port`
replaces the settings file's port; `--socket` names the engine socket
(default: the engine's own, `$AUDIVANE_DSP_SOCKET` included).

## Request checks

Every request passes these checks, in order, before anything else.

1. **Peer address.** Loopback, 10/8, 172.16/12, 192.168/16, 100.64/10,
   169.254/16, fc00::/7, fe80::/10 and any address inside a subnet of the
   box's own interfaces. IPv4-mapped IPv6 peers are judged as IPv4.
   Forwarded headers are ignored. Otherwise 403.
2. **Host.** Exactly one `Host` header naming an address of the box's own
   interfaces, `localhost`, the host name, `<hostname>.local` or an entry of
   `extra_hosts`, with the gateway's port. Otherwise 421 with a short page
   naming a working address. This stops DNS rebinding.
3. **Origin.** Every non-GET method (DELETE included) and the WebSocket
   upgrade need `Origin` equal to `http://<Host>`. Missing or different: 403.
   No CORS headers are sent.
4. **Session.** Everything under `/api/` except `session` and `pair`, and
   `/ws`, need a valid device cookie. Otherwise 401.

Every reply carries `X-Content-Type-Options: nosniff`,
`Referrer-Policy: no-referrer`, `X-Frame-Options: DENY` and a content
security policy: `default-src 'self'; connect-src 'self';
frame-ancestors 'none'; base-uri 'none'; object-src 'none'`, scripts from the
page's origin plus the SHA-256 hash of each inline script in `index.html`,
inline styles, and `data:` images (the pairing QR code).

## HTTP

| Route | Behaviour |
|---|---|
| `GET /`, `GET /p/<code>`, `GET /P/<code>`, any other non-API path without a file extension | The built `index.html` with `<meta name="avdsp-gateway" content="<build>">` inserted into `<head>`, `Cache-Control: no-store`. `<build>` is the same value as `hello.build`. Public: it holds no engine data. |
| `GET /index.html` | 303 to `/`. No name serves the page without the marker. |
| `GET /assets/...` and other built files | Static. Files under `assets/` (hashed names) get `Cache-Control: public, max-age=31536000, immutable`, others `no-cache`. No directory listing, no hidden files, nothing outside the UI folder. |
| `GET /api/session` | 200 `{"paired": true, "device": {"id", "name"}, "api": 1, "version", "build", "platform"}`, or 401 `{"paired": false, "api": 1, "version", "build"}`. |
| `POST /api/pair` | Body `{"code": "483921", "name"?: "..."}`. 200 `{"device": {"id", "name"}}` and `Set-Cookie`. 403 `{"error": "invalid"}` for a wrong, used or expired code. 403 `{"error": "locked"}` once the codes are burned. |
| `POST /api/upload/<kind>/<name>` | Raw body, `Content-Type: application/octet-stream`, `kind` is `ir` or `binaural`. 200 `{"path": "<absolute path on the box>", "info": IrInfo or null}`. 400 for a name that leaves the folder, 404 for another kind, 409 while the device has another upload running, 413 over the cap, 415 wrong content or content type, 507 not enough room. |
| `POST /api/upload-set` | JSON `{"kind": "room" or "model", "files": [{"path", "bytes"}]}`. 200 `{"set": "<id>"}`. 400 with a reason for a bad list (a model path that is both a file and a folder included) or a model whose declared `.onnx` sizes fail the engine's memory estimate (same message as the engine), 409 while the device has another upload or set running, 507 not enough room. |
| `POST /api/upload-set/<id>/<path>` | Raw body for one declared file (a relative model path may contain `/`), `Content-Type: application/octet-stream`. 200 `{"ok": true}`; 400/413/415 for a name, size or content mismatch, 408 stalled, 507 write failure. |
| `POST /api/upload-set/<id>/finish` | Room: check the manifest and place the bundle folder with its unnamed WAVs left out; 200 `{"path": "<folder>/bundle.json", "label"}`. Model: check the JSON descriptions and call the engine's `import_stems_model` on the staging folder; 200 `{"import": n}`. 400 while files are still missing, 409 busy, 422 with `name` for an invalid room manifest or model JSON, or with `error` for an engine refusal (including not enough memory). A refusal leaves the set staged so finish can be retried. |
| `DELETE /api/upload-set/<id>` | Abandon the set: stop its running file uploads, then remove its staging folder, promise and upload slot. 200 `{"ok": true}`, 404 unknown set, 409 busy while a model import is running. |
| `GET /ws` | WebSocket upgrade. 503 when 16 sockets are open. |

- `version` is the gateway's package version. `build` is a hash of the built
  `index.html`, the page the marker goes into. `platform` is `linux` or
  `windows`.
- The cookie: `avdsp_device=<32 random bytes, base64url>; HttpOnly;
  SameSite=Strict; Path=/; Max-Age=315360000`. No `Secure` (plain HTTP).
  The gateway stores the SHA-256 of the token, never the token. Cookies do
  not depend on the port, so other web services on the same box can see it.
- JSON bodies need `Content-Type: application/json` and are capped at 64 KiB.

## Pairing

- A code is six digits from the operating system's random source, valid for
  10 minutes and good for one device. At most 3 are live; a fourth replaces
  the oldest.
- Five wrong tries in a row burn every live code. Pairing then answers
  `locked` until a new code is made. A success or a new code resets the
  count. Someone on the network can burn codes by guessing; the user makes
  another.
- The link is `http://<address>:<port>/p/<code>`. The QR code encodes it in
  upper case (`HTTP://192.168.1.20:7380/P/483921`), which fits the smaller
  alphanumeric mode: 25 by 25 modules for an IPv4 link. The page reads the
  code from the path in either case, posts `/api/pair`, then replaces the
  address with `/`. Opening the link does not use the code; only the POST does.
- Codes and tokens never go to logs or process arguments.
- A device name defaults to a guess from the user agent ("iPhone",
  "Windows computer") and is at most 40 characters.
- Devices never expire. They can be renamed and unpaired from the Devices
  page or with `avdsp web revoke`. With every device lost, `avdsp web pair`
  on the box makes a new code.
- A device paired at the IP address is not paired at the `.local` name, or
  after the address changes: the cookie belongs to the address. Reserve the
  box's address in the router.

## Uploads

- The body streams to a partial file in the gateway's own
  `<data>/files/.partial/` folder, on the same file system as the uploads.
  Once the last write is flushed and synced it moves to its name; a failure in either answers 507. Names with
  separators, `..`, drive letters or NUL are refused. Names are reduced to
  letters, digits, space, `.`, `-`, `_`, `(` and `)`, and given the extension
  of their content. A name that reduces to a Windows reserved device name
  (`CON`, `PRN`, `AUX`, `NUL`, `COM1` to `COM9`, `LPT1` to `LPT9`, `COM¹` to
  `COM³`, `LPT¹` to `LPT³`, `CONIN$`, `CONOUT$`, any case, with or without an
  extension) becomes `upload`. A second upload with the
  same content as a stored file
  returns that file's path. A different file with a taken name gets
  `name (2).wav`. The move never replaces a file: when
  another upload takes the name first, the next name is tried, so two
  devices never get one path for different content. On Windows a brief hold
  by antivirus on the move is retried for up to one second, then answers 409
  busy.
- `ir`: at most 128 MiB, RIFF/WAVE. `binaural`: at most 256 MiB, WAVE or SOFA
  (the HDF5 signature).
- The whole folder is capped at 4 GiB, and an upload that would leave
  under 1 GiB free on the disk is refused. An upload
  promises its declared length (or its kind's cap without one) when it
  starts, and running uploads on every device count against both limits
  until they finish or stop. A running upload's partial file is part of its
  promise; one left behind after its upload ended is just used space. The
  move that finishes an upload also ends its promise, in one step against
  the space check, so a file is never counted both as stored and as
  promised. A request that goes away while its space is being promised
  gives the promise back.
- A body that sends nothing for 30 s is stopped with 408 `stalled`: its
  partial file is removed and its promise and the device's upload slot go
  back. The folders are checked again first; one replaced meanwhile is left
  alone.
- Regular files in `.partial` and our `set-*` staging folders are deleted at
  start, and after one hour in the age sweep (a model staging folder whose
  import is still running is skipped). When the engine's status at start
  shows an import running, the `set-*` folders already there are kept and
  removed once that import is done or the engine instance changes. A set
  with no request for 120 s is abandoned: its staging folder is removed, its
  promise goes back and the device's upload slot is freed.
  Finished uploads are removed by the engine on request (see [Removing
  uploads](#removing-uploads)); a `.part` file someone put in a kind folder
  is left alone and not listed. Hidden names are not listed, and the
  gateway's space count includes `.removing-*` entries until the engine
  finishes deleting them, as well as every file of a room bundle.
- One upload or upload set at a time per device.
- `<data>/files/` and its `ir`, `binaural`, `room` and `.partial` folders must be plain folders,
  not links. The gateway checks that before it resolves or cleans anything,
  and again before each listing, path check, cleanup and upload. It refuses
  to start when they are links at start, and refuses those operations when
  one becomes a link later.

### Upload sets and room bundles

A room bundle is sent as an upload set: `POST /api/upload-set` with
`kind: "room"` and the declared files validates the list before any byte
moves (one `.json` manifest at most 1 MiB, typically named `bundle.json`,
WAV files at most 128 MiB each, at most 64 files and 256 MiB in all, flat
safe names, no Windows reserved names, no duplicates after Unicode
lowercasing), takes the device's
upload slot and promises the sum of the declared bytes against the folder
cap and free space. Each file then goes to
`POST /api/upload-set/<id>/<path>` with the slice 1 stream rules: raw
`application/octet-stream`, synced, 30 s stall, byte count equal to the
declared bytes, and RIFF/WAVE for WAV files. `POST .../finish` checks the
whole set: the manifest is a JSON object with `bundle_version` 1, and every
`devices[].matrix[].ir` is a relative single name matching an uploaded WAV
(case-insensitive on Windows). Absolute paths, `..`, separators or a
missing WAV refuse the set with 422 and the offending name (`name` in the
reply). Placement builds a folder with `bundle.json` and only the WAVs the
manifest names, so a refusal leaves the staged set untouched and finish can
be retried; WAVs the manifest does not name are dropped from the placed
folder. Everything else in the manifest is left to `bundle_load`.

Placement is one no-replace folder rename from the staging folder to
`<data>/files/room/<name>/`, where `<name>` is the manifest label sanitized
to a safe folder name (never a Windows reserved name, at most 100
characters), then `name (2)` and so on. On Linux the rename is
`renameat2(RENAME_NOREPLACE)` with a plain rename fallback for file systems
without it; on Windows it is `MoveFileExW` without replace in `\\?\`
long-path form, retrying for up to one second when antivirus holds the folder
and then answering 409 busy. A set whose sorted `(name, SHA-256)` list equals
a stored bundle's returns that bundle's path and removes the staging folder,
after confirming the stored bundle still exists; if it vanished meanwhile,
the staged set is placed instead. The placed manifest is
always `bundle.json`; the reply is `{"path": "<folder>/bundle.json",
"label"}`. Bundles are immutable once placed. The page then calls
`bundle_load` at once, like the desktop; a failed load keeps the uploaded
files so the user can fix the setup and load the bundle again.

A stem model is sent as an upload set with `kind: "model"`. Only `.json`
and `.onnx` files are accepted, at relative paths under the stems rule
(`/`-separated ASCII letters, digits, `.`, `_`, `-` parts, no empty,
`.` or `..` part, at most 200 bytes, no Windows reserved names), at most
64 files, 1 GiB in all and 512 MiB per graph; each JSON description is at
most 4 MiB. No declared path may be both a file and a folder
(`a.onnx` and `a.onnx/b.onnx`). A root `stems-model.json` or
`independent.json` is required in the declared list. Before any byte moves
or the upload slot is taken, the gateway applies the engine's cheap early
memory estimate (twice the declared `.onnx` bytes plus 16 MiB for the
import, three times plus 16 MiB for the loaded model) and refuses with the
same message when it does not fit the available memory. The set promises
twice its declared bytes against the folder cap and free space, because the
engine copies the graphs to `<data>/stems/.import-*` on the same disk. At
finish every declared file must be staged and every JSON description must
parse; the gateway then calls the engine's `import_stems_model {path:
<staging>}` on its own engine connection (never through `daemon_call`, so a
browser can never name a staging folder) and replies with the import number
`n`. The staging folder and the set's promise stay until the engine's
`status.stems.import` with number `n` is no longer running (done or failed),
a later import number from the same instance shows it was superseded, the
engine instance changes on a `status` event, or the first status naming an
instance arrives when the instance was unknown at finish; then the gateway
deletes the staging folder and gives the promise back. The device's upload
slot is freed at finish. `DELETE` while the import runs answers 409 busy,
and the hourly partial cleaner skips a set with a live import. Progress and
the result are read from `status.stems.import` as on the desktop; the
browser offers the folder upload only where `webkitdirectory` exists and
drops dot files and other files before uploading, and disables the model
upload button while an import runs. The bundled model's graphs are about
47 MB, well within the caps.

`DELETE /api/upload-set/<id>` abandons a set. A file of the set still
uploading stops on its next chunk; until that request ends, the device's
upload slot, the set's promise and its staging folder are held. A file
upload stalled for 30 s answers 408 and removes that file's partial copy;
the set stays until cancelled or its 120 s idle timeout.

### Removing uploads

The engine removes a finished upload on request: `files_remove { path,
ignore_presets? }` forwards `uploads_remove` on the gateway's own engine
connection, not through `daemon_call` (the browser cannot name a path
outside the engine's removal rule, and the gateway's path rule is not
involved). Only a plain file in `ir` or `binaural`, or a whole room bundle
folder in `room`, can be removed. Paths outside the uploads folder, hidden
names, `.partial`, links on the way, a folder outside `room`, and a file
inside a bundle folder are refused with `INVALID_PARAMS` "That file is not
in this box's uploads.".

The engine decides use from its current state: chain A, the materialized
A/B side B and its own calibration, each follower's materialized chain, the
loaded calibration (manifest, master and follower parts, set-aside parts
and their saved restores), and stored presets that name a file (preset
uses carry the preset's name). A file with a live use is refused with
`BAD_STATE` "In use: Convolution, A/B side B" and nothing changes. A file
named only by presets is also refused unless `ignore_presets: true`; the
page asks a second time first. A removal while a filter build holds the
build slot answers `BAD_STATE` "A filter is still building. Try again in a
moment." at once. A missing file with the uploads shape answers
`INVALID_PARAMS` "That file was already removed." (the page treats it as
success and relists). A failed rename answers `IO` with the OS text.

Under the build slot (taken with `try_lock`) and the mutation lock, the
engine checks the path and every file of the target against the current
uses, renames the target to a hidden `<data>/files/.removing-<nonce>`,
releases both locks, and then deletes it. A select arriving after the rename
fails its file check with `INVALID_PARAMS`, and no edit can commit a config
naming the removed file. Leftover `.removing-*` entries are deleted at
start and after each removal.

### File identity

Every comparison between a path in an engine config and an upload goes
through one function shared by the gateway and the engine
([`platform::identity`](../crates/platform/src/identity.rs)): canonical
paths with links, `.` and `..` resolved, repeated separators removed, and
names as stored on disk, so spellings that differ only in case match on a
file system that ignores case. On Linux the device and inode settle that
case too. A config path that is relative or cannot be resolved (a missing
or unreadable file) names every upload with the same file name, ignoring
case, since the caller cannot tell. For a file inside a room bundle folder
the bundle folder name must match too: manifests all share `bundle.json`
and calibration bundles commonly share IR names like `F_<x>.wav`, so a bare name would make every
stored bundle look in use.

`files_list` is a proxy for the engine's `uploads_list`, which computes use
from the engine's current state at listing time, so a listing sent after an
edit's reply sees the new selection before the subscription's `config`
event arrives. The reply keeps the earlier shape (`folder`, and `files`
with `kind`, `name`, `path`, `bytes`, `in_use`) and adds each entry's
`uses`, `files` (room bundle file count) and `label`, plus `can_remove`.
`in_use` is `uses` non-empty. Against an engine without `uploads_list`
(`INVALID_REQUEST` unknown method), or an engine the gateway cannot reach,
`files_list` falls back to computing `in_use` from a fresh `get_config`
(or the last config event) and the gateway's own folder, and replies
`can_remove: false`. `can_remove` is also false when the engine's
`uploads_list` folder differs from the gateway's uploads root (an engine
started with another data folder, or `--socket` pointing at another
engine); the mismatch is logged. Without `can_remove` the page shows no
Remove buttons and keeps the earlier delete-by-hand line.

When a browser request names a file inside the uploads folder, the gateway
forwards its canonical path, so the engine's config holds one spelling.

## Path rule

A browser may name a file path only when its canonical form (see [File
identity](#file-identity)) is a plain file inside `<data>/files/` with no
hidden name on the way, so a link that leads out of the folder is refused,
or when the same string already appears in the engine config the gateway
last saw in a `config` event. A path inside the folder goes on in canonical
form; a path from the config goes on as written. A path that lies inside
`<data>/files/` by its text is judged by the folder rules alone: when the
folder check fails it is refused, even when the config names it. It applies to
`ir_info` and, inside `daemon_call`, to:

- `ir_path` and `binaural_path` anywhere in the parameters (convolution,
  crossfeed, whole configs, A/B chains, follower patches);
- calibration `path` fields (`calibration`, `calibration_b`);
- `path` in `bundle_load`, `bundle_ab` and `import_stems_model`;
- `file` in the `measure_` calls.

A refused path answers `{"code": -32602, "message": "That file is not in
this box's uploads."}`.

The engine also reads a struct written as an array of its fields, where
those field names do not appear. So after the rule has run on the named
fields, the gateway reads the request as the engine's typed call, writes it
back with named fields and checks every path there: each must be one the
rule forwards unchanged, or the request is refused with the same error. The
request still goes on as the page wrote it, with only the named paths
rewritten: an omitted field stays omitted and a null stays null. A known
method whose parameters do not read is refused with -32602, as the engine
would; an unknown method goes on for the engine to refuse.

Some calls carry a chain patch as raw JSON that the engine merges onto a
chain of its own and only then reads as a typed chain: `b.patch` in
`set_ab`, `chain_patch` in `set_follower`, the same two in `set_config`
(`ab.b.patch`, `outputs.followers[i].chain_patch`), and the saved
`restore.convolution` of each follower part of a calibration. The gateway
checks the paths such a patch brings without needing the base chain. A
merge keeps only objects apart, so the patch's `convolution` always stands
alone and is read as the chain's own list, a `crossfeed` that is not an
object stands alone too, and a `crossfeed` object names its file in a named
field the first pass already checked. A patch that is not an object
replaces the whole chain and is read as one. Saved calibration items are
read one by one, as the engine reads them when it puts them back. A patch
whose path-carrying part does not read is refused with -32602. The rest of
a patch (EQ, Harmonics, the upsampler) carries no path and is left for the
engine to judge. The same reading feeds `in_use` in the gateway's fallback
`files_list` (against an older or unreachable engine), for the engine's
current config from any client; the engine's own `uploads_list` computes
`uses` from the same references and presets.

## WebSocket

One socket per tab. Text frames, one JSON object each, at most 1 MiB
inbound. A binary frame closes the socket (1003).

### Browser to gateway

Calls carry an `id`, a positive integer unique among the socket's
outstanding calls, and get exactly one reply:

```
{"id": 7, "cmd": "daemon_call", "args": {"request": {"method": "status"}}}
{"id": 7, "ok": <value>}
{"id": 7, "err": {"code": <i32>, "message": "<text>"}}
```

Error codes are the desktop client's (`-1` disconnected, `-2` timeout, `-3`
superseded) and the engine's `RpcError`, unchanged.

| `cmd` | `args` | `ok` |
|---|---|---|
| `daemon_call` | `{"request": {"method", "params"?, "lane"?}}`, as the desktop app sends it | the engine's reply |
| `start_engine`, `restart_engine` | none | `null` |
| `engine_at_login` | none | `true`, `false` or `null` |
| `set_engine_at_login` | `{"enabled": bool}` | `null` |
| `engine_last_error` | none | text or `null` |
| `app_version` | none | the gateway version |
| `ir_info` | `{"path"}` | `{"channels", "frames", "rate"}` or `null` |
| `impedance_parse` | `{"text", "name"}`, text at most 512 KiB so the message fits the frame cap | `{"curve", "raw_points", "clamped_phase_points", "thinned"}` |
| `overlays_list` | none | array |
| `overlay_save` | `{"name", "data"}` | `null` |
| `overlay_delete` | `{"name"}` | `null` |
| `devices_list` | none | `[{"id", "name", "created", "last_seen", "current", "online"}]`, times in Unix seconds |
| `device_rename` | `{"id", "name"}` | `null` |
| `device_revoke` | `{"id"}` | `null`. That device's sockets close with 4001 (its own after the reply). |
| `pair_new` | none | `{"code", "expires_in_s", "url", "qr_svg"}`. The link uses this socket's Host, or the box's first network address when that Host is loopback. |
| `pair_cancel` | `{"code"}` | `null` |
| `files_list` | none | `{"folder": "<absolute uploads folder>", "files": [{"kind", "name", "path", "bytes", "files", "label"?, "uses": [{"kind", "detail"?}], "in_use"}], "can_remove": bool}`. Proxies the engine's `uploads_list`; `in_use` is `uses` non-empty, kept for older pages. Falls back to the gateway's own listing with `can_remove: false` against an older or unreachable engine, and reports `can_remove: false` when the engine's folder differs from the gateway's (see [Removing uploads](#removing-uploads)). |
| `files_remove` | `{"path", "ignore_presets"?}` | `null`. Forwards the engine's `uploads_remove` on the gateway's engine connection; its errors (`INVALID_PARAMS`, `BAD_STATE`, `IO`) pass through unchanged. |

Notices carry no `id` and get no reply:

| `cmd` | `args` | Meaning |
|---|---|---|
| `meters_ack`, `spectrum_ack` | none | The page drew the last frame. The newest waiting one, if any, goes out. |
| `spectrum_enable` | `{"enabled": bool}` | This tab wants spectrum frames. |
| `visible` | `{"visible": bool}` | Whether the tab is visible (it starts visible). A hidden tab gets no meter or spectrum frames. |

### Gateway to browser

```
{"kind": "hello", "api": 1, "version": "0.15.0", "build": "<hash>", "platform": "linux", "device": {"id", "name"}}
{"kind": "connection", "state": "connecting" | "up" | "down", "detail": "<text>" | null}
{"kind": "event", "event": "<topic>", "data": <value>}
{"kind": "devices"}
```

- `hello` comes first. `connection` and `event` are the messages the desktop
  app's event channel carries.
- After `hello` a new socket gets the current connection state and the
  latest of every change-driven topic.
- Meters and spectrum: one frame outstanding per socket and topic, newest
  wins, the next goes out on the acknowledgment. The engine is asked for
  them only while a visible socket wants them.
- `devices` says the device list changed; the page fetches it again.

### Limits and closing

- At most 16 sockets and 16 outstanding calls per socket. A call over the
  limit answers code 1 (`BAD_STATE`).
- 256 queued change events per socket, and 8 MiB queued in all (events,
  replies and frames; one larger message still goes out alone). On overflow
  the socket closes with 4000.
- A ping goes out every 20 s. A socket that has sent no frame for 45 s, a
  pong or any other, closes with 4000, also while a send is blocked: the
  quiet deadline is checked again during the send without starting it
  over. A message that takes 45 s to send closes with 4000 too.

| Close code | Meaning | Browser |
|---|---|---|
| 4000 | Too slow | Reconnect. |
| 4001 | Not paired, or unpaired | Show the pairing page. |
| 4002 | Gateway stopping | Reconnect with backoff. |

The browser reconnects with a backoff from 250 ms to 3 s, and at once on
`visibilitychange` or `pageshow`. Calls outstanding at a drop reject with
`-1`. An edit is never sent again.

### Engine connections

Each socket owns its own engine client, so lanes, timeouts and superseded
analysis calls behave as in the desktop app, and one tab cannot cancel
another's plot. No client resends a call that was partly written: the
engine runs a last request line that ends without a newline when the
connection closes, so a resend could apply an edit twice. A call not yet
started when its socket closes is dropped. All sockets share one event
subscription.

A socket joins the hub only while its device is paired, checked under the
same lock as unpairing, so a device unpaired while its socket opens gets
4001 at once. Closing waits at most 2 s for the close frame.

## Version skew

The page reads its build from the `avdsp-gateway` marker of the document it
was loaded from. When `hello.build` differs it reloads once and then shows a
notice. The engine's version is compared with `app_version` as
in the desktop app.

## Admin socket

JSON lines in the engine's envelope: `{"id", "method", "params"?}` answered
by `{"id", "ok"}` or `{"id", "error": {"code", "message"}}`. Owner-only
(mode 0600 on Linux).

Both the CLI and the desktop app use it. A method the gateway does not know
answers `-32600` "unknown method", which a newer client reads as an older
gateway.

| Method | Reply |
|---|---|
| `status` | `{"api": 1, "version", "port", "hostname", "addresses": ["192.168.1.20"], "devices": <count>, "engine": "up" or "down"}` |
| `pair` | `{"code", "expires_in_s", "urls": ["http://192.168.1.20:7380/p/483921"], "qr_text": "<lines of half blocks>", "qr_svgs": ["<svg ...>"]}`. `qr_svgs` has one entry per `urls` entry, that link's QR code as an SVG (black on white, 4-module quiet zone), or `null` when it cannot be encoded. `params` may carry `{"invert": bool}`. |
| `devices` | as `devices_list`, without `current` |
| `revoke` | `params` `{"id": "<id>" or "all"}`, reply `null` |
| `rename` | `params` `{"id", "name"}`, reply `null`. The same rules and errors as `device_rename`. |
| `pair_cancel` | `params` `{"code"}`, reply `null`, as the browser's `pair_cancel` |
| `watch` | `null` at once; the connection then becomes a watcher (below) |

`api` is the socket's version; it changes only when a method changes in a
way an existing client would misread.

**Watchers.** After its `null` reply a `watch` connection has no read
timeout and gets one line `{"event":"devices"}` each time the browsers get
their `devices` notice (a pairing, a rename, an unpair) and each time a
device comes online or goes offline (its first socket opens or its last
closes; browsers are not told of those). The client reloads the list with
`devices`, on another connection. Nothing else is read from a watcher; it
ends when the client closes or the gateway stops (the gateway shuts the
connection down). At most 8 watchers at once; a ninth `watch` gets error `1`
and the connection stays usable. A slow watcher holds up nobody: each has
one pending line at most, further changes fold into it, and a watcher that
leaves a line unwritten for 5 s is closed.

`addresses` lists the box's IPv4 addresses, the likely home network first,
without loopback, link-local, container or virtual machine interfaces. The
terminal QR code uses half blocks with a 2-module quiet zone: 29 columns by
15 lines for an IPv4 link. By default it draws the light modules, for a
dark terminal; `invert` draws the dark ones, for a light terminal.

## `avdsp web`

```
avdsp web pair [--invert]   # QR code, links, and the address and code to type
avdsp web devices           # paired devices, when last seen
avdsp web revoke <id|all>   # unpair
avdsp web status            # version, port, addresses, devices, engine
avdsp web setup [--ceiling <dB|none>] [--invert] [--firewall ask|open|skip]
                            # set up this computer as a box, then pair
avdsp web check [--json]    # what this computer still needs; changes nothing
avdsp web fix <step> [--ceiling <dB|none>] [--json]
                            # run one step of setup (see Fixing one step)
avdsp web off [--firewall ask|open|skip] [--json]
                            # stop the gateway and do not start it at boot
                            # (Windows: at sign-in), and close the firewall again
```

`pair` prints the QR code, then the links, then
`Or open http://<address>:<port> and enter 483 921`.

## Setting up a box

A box is a computer that plays music with no desktop login: a mini PC next to
the DAC, controlled from a phone. On Linux the engine and the gateway are
systemd user services (`audivane-dsp.service`, `audivane-web.service`), kept
running from boot by lingering. Install the `.deb`, `.rpm` or Arch package,
then log in as the user who plays the music (over SSH is fine) and run:

```
avdsp web setup
```

It checks the box, step by step, and prints the exact fix under each check
that fails, then goes on to the next where it can. It is safe to run again
after a fix: a step that is already done is left as it is.

1. **User manager and user bus.** `systemctl --user` must answer and
   `$XDG_RUNTIME_DIR/bus` must exist. Log in as the user directly, not with
   `su` or `sudo`. Debian and Ubuntu need the `dbus-user-session` package.
2. **PipeWire and WirePlumber** are installed for the user. They need not run
   yet: the engine's unit starts them.
3. **Sound devices without a seat.** Without a desktop login, logind gives no
   access to `/dev/snd`, so the user needs the group that owns it, usually
   `audio`. The fix is `sudo usermod -aG audio <user>` and a reboot. When a
   desktop login already lets the user open the DAC, or no DAC is connected,
   this is only a note.
4. **rtkit** answers on the system bus. The engine's audio thread gets
   real-time priority only through rtkit, which works without a desktop
   session. Without it the engine plays at normal priority and may drop out
   under load. Install the `rtkit` package. `avdsp web check` does not start
   rtkit: when it is idle, an installed rtkit that D-Bus starts on demand
   passes.
5. **Lingering** is on, so the user's services start at boot and keep running
   after logout. Setup runs `loginctl enable-linger` and, when the system
   refuses, prints `sudo loginctl enable-linger <user>`.
6. **Both units** are enabled and started (`systemctl --user enable --now`).
7. **Volume ceiling.** `--ceiling <dB>` sets the engine's ceiling
   (`max_volume_db`, -120 to 0 dB, or `none` to remove it); no device can set
   the volume above it. Without the option setup shows the current ceiling.
8. **Firewall.** Setup touches the firewall only for the port the running
   gateway names in its status. When the gateway does not answer, setup
   leaves the firewall alone whatever `--firewall` says (another program
   may hold the port in `web.json`), and the gateway's failure to start is
   the item to fix, with `journalctl --user -u audivane-web -n 30` to see
   why. With firewalld running, setup reads only files before it has
   consent, never firewalld itself: firewalld checks every call to its own
   methods (even a query) with polkit and lets polkit show a password dialog,
   whatever the caller asks for. The only bus call is a ping to find
   firewalld (`busctl --system --auto-start=no
   --allow-interactive-authorization=no call org.fedoraproject.FirewallD1 /
   org.freedesktop.DBus.Peer Ping`), which the bus library answers. So the
   rule in force now is never read without root. The saved rule comes from
   the default zone's file, which anyone may read: the zone is `DefaultZone`
   in `/etc/firewalld/firewalld.conf` (read as firewalld reads it, so
   `DefaultZone = home` works), or `public` when the file or the line is
   missing, and its file is `/etc/firewalld/zones/<zone>.xml` when that
   exists, else `/usr/lib/firewalld/zones/<zone>.xml`. A `<port>` for TCP
   with the number, or a range holding it, directly inside `<zone>` keeps
   the port open; a file without one does not. The saved rule is unknown,
   and the root query decides after a yes, when the file cannot be read,
   when neither folder has one (firewalld then falls back to another zone),
   when the zone's name is quoted in `firewalld.conf`, or when the file
   holds a CDATA section, a document type, a `<port>` with a character
   reference (`&#48;`) or the port nested outside `<zone>` and rich rules.
   Of several `DefaultZone` lines the first counts. When the saved rule opens the port, the step
   passes in `check` and in setup with `--firewall ask` or `skip`, with
   `sudo firewall-cmd --add-port=7380/tcp` to run if a phone cannot
   connect. A port opened only in another zone reads as blocked. With ufw turned on
   (`ENABLED=yes` in `/etc/ufw/ufw.conf`) its rules need root to read, so
   the port is known to be open only from Audivane's own record: after the
   root helper opened it in ufw, `web-firewall.json` in the state folder
   (`~/.local/state/audivane-dsp`) holds the firewall and the port. With a
   record for the current port the step passes like firewalld's saved rule,
   saying that Audivane opened it and cannot see ufw's rules without
   administrator rights, with `sudo ufw allow 7380/tcp` to run if a phone
   cannot connect. A missing, unreadable or stale record (another port or
   firewall) means unknown. Otherwise setup asks once in a
   terminal: `The firewall (firewalld) may block port 7380, and its rules
   cannot be read from this login. Check it and open the port if needed, so
   phones can connect? This asks for your password. [Y/n]`. On yes, or with
   `--firewall open` (which acts even when the saved rule opens the port),
   it runs the packages' root helper once (see
   [The root helper](#the-root-helper)): as root it asks firewalld for both
   rules (`firewall-cmd --query-port=7380/tcp`, and with `--permanent`),
   then runs `firewall-cmd --add-port=7380/tcp` (open now) and
   `firewall-cmd --permanent --add-port=7380/tcp` (keep it after a
   restart), only the ones that are missing, never `--reload`, or
   `ufw allow 7380/tcp`. A port outside 1024 to 65535 is refused before
   anything asks for a password. In a terminal that is one sudo password. With
   `--firewall ask` declined or without a terminal, or with
   `--firewall skip`, nothing changes; `--firewall open` without a terminal
   runs the helper through `pkexec`, the desktop's password dialog. A saved
   rule that is missing or unknown is a failure with the `sudo` lines to
   type. One rule without the other found as root (open now but not after
   a restart, or the reverse, for example after a failed command) is a
   failure that names the missing rule and its one line. ufw is a note, but one the closing list
   names: setup then ends `Done, with 1 thing to check:`, the item being
   to run `avdsp web setup` in a terminal and answer yes, or
   `sudo ufw allow 7380/tcp`, and exits 0. See [The firewall](#the-firewall).
   Other firewalls are not checked.
9. **Pairing.** Setup waits for the gateway and prints the same output as
   `avdsp web pair`. Reserve the box's address in the router so paired
   devices keep finding it.

Then pick the DAC from the phone, or at the box with
`avdsp ctl device hw:CARD=USB,DEV=0`.

`avdsp web off` stops the gateway and disables it. The engine, lingering,
paired devices and uploaded files stay as they are; `avdsp web setup` turns
the gateway on again. When firewalld or ufw runs and the port may be open,
it then asks in a terminal `Close port 7380 in the firewall (firewalld)
again?` and on yes runs `firewall-cmd --remove-port=7380/tcp` and
`firewall-cmd --permanent --remove-port=7380/tcp`, or
`ufw delete allow 7380/tcp`, as root. firewalld's two rules are read
separately and as setup reads them, from files only: since the rule in
force now is never read without root, off asks whenever firewalld runs and
the saved rule is not known to be closed. With no saved rule for the port
(setup never opened it, since it always saves the rule too) off asks nothing
and prints nothing about the firewall; `--firewall open` still looks. After the yes the root helper
asks firewalld for both rules and closes whichever is still there, also
when only one is (after an earlier `off` closed the other), and `off`
says which; only an opening that is there is removed. Without a
terminal, declined or with `--firewall skip` it prints the lines for what
may still be open; `--firewall open` closes it without asking, through
`pkexec` without a terminal. A ufw close that worked removes the record.
When `ufw delete allow 7380/tcp` finds no such rule, off does not call the
port closed: it says that no Audivane rule was found and that another ufw
rule may still open the port. A failure to
close is printed with the lines for what is left and does not fail `off`
(with `--json` it is a failed step; see [Fixing one step](#fixing-one-step)).
`avdsp web revoke all` unpairs every device.

The gateway's unit runs sandboxed like the engine's. It may write only its
settings, paired devices and overlays (`~/.config/audivane-dsp`), uploads
(`~/.local/share/audivane-dsp/files`) and its admin socket
(`$XDG_RUNTIME_DIR/audivane-dsp`). It wants the engine's unit and starts after
it, but does not stop with it, so a phone can start the engine again.

If the box runs a firewall setup does not know (nftables or iptables rules
set by hand), allow TCP 7380 from the home network.

Package upgrades restart the gateway only where it was running. Removing the
package stops and disables both units.

The AppImage does not include the gateway: use a package for a box.

### Windows

Windows has no services that run for a user without a sign-in, so a Windows
box is a computer that signs in on its own after a restart and is controlled
from a phone. The engine and the gateway each run from a per-user scheduled
task at sign-in, with the user's own rights. The gateway's task runs
`audivane-dsp-supervisor.exe --web`, which runs `audivane-web.exe` and starts
it again after a failure (after 2 s, and stops after 5 failures in a minute),
just as the engine's supervisor does for the engine; ending the task ends the
supervisor and the gateway together. The installer ships the gateway
(`bin\audivane-web.exe`) and its UI (`bin\web`) in both setup modes, but leaves
it off. Open a terminal as the user who plays the music and run:

```
avdsp web setup
```

1. **Engine.** The engine's task exists and starts it at sign-in (setup
   registers it or turns that on), and the engine answers (setup starts it).
2. **Sign-in.** A note when Windows does not sign in on its own after a
   restart (`AutoAdminLogon`). Sysinternals Autologon sets that up. While the
   user is signed in, a locked screen does not matter.
3. **Windows Firewall.** Windows blocks inbound connections by default.
   Setup adds one rule, `Audivane DSP web gateway (<user>)` in the group
   `Audivane DSP`: inbound, the gateway program, TCP on its port, Private
   profile, remote addresses on the local subnet only. Changing the firewall
   needs an administrator, so this step shows one administrator prompt
   (Windows PowerShell), and only when the rule is missing or differs. It also
   removes Windows' own block rules for the gateway, which a declined "allow
   access" prompt leaves. When the prompt is declined, setup prints the
   `New-NetFirewallRule` command to run in PowerShell as administrator and
   goes on. When every connected network is Public, phones stay blocked until
   it is set to Private (Settings > Network & internet > the network >
   Network profile type). The rule goes in before the gateway first starts,
   so Windows never asks about it on the screen. When Windows PowerShell
   cannot read the rules (a policy blocks it, say), setup cannot check or
   add the rule either: a failure with the `New-NetFirewallRule` command.
4. **Gateway task.** Registered and started: `Audivane DSP web gateway
   (<user>)` runs `audivane-dsp-supervisor.exe --web`, which runs the
   gateway and starts it again after a failure; the gateway has no window.
   Its log and the supervisor's lines are in `web.log`. A task that starts
   the gateway of another installation (one that moved), or an old task that
   runs `audivane-web.exe` directly instead of through the supervisor, is
   re-registered by setup; `check` reports it as a failure setup fixes, also
   while a gateway runs. `avdsp web fix restart` and `avdsp web fix on`
   re-register it too.
5. **Volume ceiling**, as on Linux.
6. **Pairing**, as on Linux. A console that cannot draw the QR code (one with
   an East Asian code page, outside Windows Terminal) gets the link and the
   code only; they always print.

With `--firewall skip` setup does not add the rule: a missing or different
rule is a failure with the `New-NetFirewallRule` command to run by hand.
`ask` and `open` are the same on Windows: the administrator prompt is the
question.

`avdsp web off` stops the supervisor and the gateway together, removes its
task and removes the firewall rule (an administrator prompt when the rule is
there; declined, it prints the `Remove-NetFirewallRule` command).
`--firewall skip` leaves the rule. The engine, paired devices and uploaded
files stay as they are.

The installer stops the supervisor and gateway before it replaces files and
starts them again afterwards only when the gateway's task exists; an existing
task, including one from an older install that ran `audivane-web.exe`
directly, is re-registered for this installation. Uninstalling removes the
task and the firewall rule (a second administrator prompt when the rule is
there) and the UI files.

## Checking a box

`avdsp web check` runs the same steps as `avdsp web setup` on Linux and
Windows and changes nothing: it enables, starts and opens nothing, sets no
ceiling, makes no pairing code and asks no question. Where setup would act,
the step says what setup would do. In place of the pairing output it checks
that the gateway answers. A step that needs the gateway's port uses the
running gateway's, else the one in `web.json`, else 7380. It exits 0 when
nothing is left to do and 1 otherwise.

Each step prints one line: `ok`, `note`, `skip` (an earlier step failed or
the thing is stopped) or `FAIL` with `fix:` lines under it. `setup` and
`check` both end with a numbered list of what is left, one sentence each
with its action, so the end of the output says what to do:

```
2 things left before a phone can connect:
 1. Turn lingering on:
    sudo loginctl enable-linger ana
 2. Open port 7380 in the firewall: run `avdsp web setup` and answer yes, or
    sudo firewall-cmd --add-port=7380/tcp
    sudo firewall-cmd --permanent --add-port=7380/tcp
Then run `avdsp web check` to see that nothing is left.
```

Notes are not in the list, except a note that needs a look (ufw's rules,
which need root to read), which follows the failures. With nothing left,
`setup` ends with `Done.` and `check` names `avdsp web pair` when the
gateway runs, else `avdsp web setup`. With only such a note, the end says
so and the exit code stays 0:

```
Done, with 1 thing to check:
 1. Check that ufw lets port 7380 in: run `avdsp web setup` in a terminal and answer yes, or
    sudo ufw allow 7380/tcp
Run `avdsp web pair` to pair another device.
```

`check` words it the same way, starting `Nothing left to do, with 1 thing
to check:`.

`avdsp web check --json` prints one object and nothing else, built from the
same step results as the text:

```json
{"api": 1, "platform": "linux", "ready": false, "port": 7380,
 "gateway": "running",
 "steps": [{"id": "firewall", "state": "fail", "text": "...",
            "fix": ["sudo firewall-cmd --add-port=7380/tcp", "..."],
            "can_fix": true, "todo": "Open port 7380 in the firewall"}]}
```

- `ready`: no step failed (the exit code is 0).
- `port`: always a number: the running gateway's port, else the one in
  `web.json`, else 7380.
- `gateway`: always a string: `running` (it answers on its admin socket),
  `stopped`, `missing` (not installed) or `unknown` (the check stopped
  before it could tell, for example when run as root or SYSTEM).
- `state`: `ok`, `note`, `skip` or `fail`. `text` is the step's line, `fix`
  its fix lines, `todo` the sentence of the closing list, on failed steps
  and on a note that needs a look (ufw's rules).
- `scope`: `headless` for a step only a computer without a desktop login
  needs (Linux `linger` and `sound`, Windows `signin`), else `needed`.
- `can_fix`: a failed step, or a note with a `todo`, that
  `avdsp web fix <id>` fixes, with `id` one of the step ids `fix` takes on
  this system: on Linux the firewall, the units and lingering; on Windows
  the firewall (not when its rules cannot be read), the engine's task and
  a stopped engine. `setup` also starts the Windows gateway's task and
  re-registers an old task that runs `audivane-web.exe` directly, which
  `fix` covers with `on` and `restart` rather than its own id.
- `id`, stable per step:

| `id` | System | Step |
|---|---|---|
| `user` | both | Who runs it (not root, not SYSTEM) |
| `manager` | Linux | systemd user manager and user bus |
| `pipewire` | Linux | PipeWire and WirePlumber |
| `sound` | Linux | Access to the sound devices without a desktop login |
| `rtkit` | Linux | rtkit on the system bus |
| `linger` | Linux | Lingering |
| `units` | Linux | Both units run and start at boot |
| `autostart` | Windows | The engine's task starts it at sign-in |
| `engine` | Windows | The engine answers |
| `signin` | Windows | Windows signs in on its own |
| `install` | Windows | The gateway program is installed |
| `firewall` | both | The firewall lets the gateway's port in |
| `firewall_profile` | Windows | Windows Firewall is on for private networks |
| `network` | Windows | The network is Private |
| `gateway` | both | The gateway runs and answers (Windows `setup`: its task starts it) |
| `ceiling` | both | The volume ceiling |
| `pairing` | both, `setup` only | The pairing code |

## Fixing one step

`avdsp web fix <step>` runs one step of setup, as setup runs it after a
yes, and prints the report for the steps it ran (setup's lines and
closing list, or with `--json` one object as `check --json` prints it).
It exits 0 when no step failed, 1 otherwise, and 2 for bad usage (an id
this system does not take, `ceiling` without `--ceiling`, or `--ceiling`
with a step other than `ceiling` and `on`). Bad usage prints only to
standard error, so a caller treats exit 2 or empty standard output as an
error rather than a report. With `--json` it asks nothing,
reads nothing from standard input, and on Linux changes the firewall
through `pkexec`, never `sudo`.

| Step | System | What it runs |
|---|---|---|
| `units` | Linux | The user manager check, then `systemctl --user daemon-reload` and `enable --now` on both units |
| `linger` | Linux | `loginctl enable-linger`, or the `sudo` line when the system refuses |
| `autostart` | Windows | The engine's task at sign-in, then starting the engine |
| `engine` | Windows | Start the engine through its task when it is not running |
| `firewall` | both | Linux: the firewall step with one root helper run, as after a yes (a saved rule that opens the port is enough and asks nothing). Windows: the rule, with one administrator prompt when it is missing or differs. Both use the port `check` reads: the running gateway's, else the one in `web.json` |
| `ceiling` | both | `--ceiling <dB|none>` set in the engine, without waiting for it |
| `restart` | both | Restart the gateway, for one still running the version before an upgrade (Linux: `daemon-reload` and `restart` of the user unit; Windows: end its supervisor and gateway, register its task for this installation and start it), then wait for it to answer |
| `on` | both | What a desktop needs, the desktop app's Turn on. Linux: the units, the ceiling when `--ceiling` is given, the firewall when one runs and the port is not open, then whether the gateway answers. Windows: the engine's task and the engine (started when it is not running), the firewall rule, then the gateway's task, the ceiling when given, then whether the gateway answers; without the engine, or without the rule after a declined or failed administrator prompt, the gateway is not started and the report says so. Never lingering or auto sign-in, never a pairing code |

Every step first checks who runs it (not root, not SYSTEM). On Linux the
firewall step changes the firewall only for the port the running gateway
names, as in setup; when the gateway does not answer it is skipped and the
gateway is the failure.

`avdsp web off --json [--firewall open|skip]` stops the gateway as `off`
does and prints one object: a `gateway` step (stopped, or the failure),
then a `firewall` step when firewalld or ufw may still open the port
(Linux) or for the rule (Windows). `--firewall` defaults to `skip` with
`--json`: the port stays as it is and the step is a note with the
commands that close it. `open` closes it without asking: on Linux one
root helper run through `pkexec`, on Windows one administrator prompt.
A port that could not be closed (a declined prompt, no helper, a failed
command) is a failed step with what may still be open and the commands,
and the exit code is 1. `ask` with `--json` asks nothing: on Linux it
leaves the firewall as `skip` does.

### The firewall

`setup --firewall <ask|open|skip>` (default `ask`) says what setup may do to
the firewall, and `off` takes the same option for closing it.

- `ask`: on Linux, in a terminal (standard input and output both
  terminals) ask once, yes by default; without a terminal, change nothing.
  A firewalld port whose saved rule opens it passes without a question.
  On Windows the administrator prompt is the question, with or without a
  terminal: accepting it adds (or for `off` removes) the rule.
- `open`: change it without asking (on Windows, the same as `ask`). On
  Linux without a terminal this goes through `pkexec`, so it can show the
  desktop's password dialog. With firewalld it also checks, as root, the
  rule in force now when the saved rule already opens the port.
- `skip`: never change it. A blocked port stays a failure with its lines.

On Linux every change goes through the root helper, run once per `setup`,
`fix` or `off`: `sudo <helper> open <port>` on the terminal, so sudo asks
for the password there, or `pkexec <helper> open <port>` without a
terminal (the desktop app, `--json`), which shows the desktop's password
dialog once. sudo and pkexec go by their absolute path in `/usr/bin`,
`/usr/sbin`, `/bin` or `/sbin`, never from a folder on `PATH` that the
user can write to. Without a terminal pkexec runs with
`--disable-internal-agent`, so it never asks on a controlling terminal
(over SSH, say): with no graphical agent it exits 127. A port outside 1024
to 65535 is refused before sudo or pkexec runs. Without the helper (the AppImage and development builds
do not include it), without sudo or pkexec, or without a password dialog
(pkexec exits 127): a failure with the lines to type. A wrong password, a
closed dialog (pkexec exits 126) or a failed command is a failure with the
reason and the lines, and says what is open now and after a restart when
one of firewalld's rules changed and the other did not.

### The root helper

The Linux packages install `/usr/lib/audivane-dsp/audivane-web-firewall`
(crate `crates/web-firewall`, which links only the standard library) and
its polkit action `org.audivane.dsp.web-firewall` in
`/usr/share/polkit-1/actions/org.audivane.dsp.web-firewall.policy`:
`auth_admin` (an administrator's password every time, not kept), with the
message "Change the firewall so phones and other computers on your network
can reach Audivane DSP."

- Arguments: exactly `open <port>` or `close <port>`, the port in plain
  decimal from 1024 to 65535 (no sign, space or leading zero). Anything
  else exits 2.
- It reads no environment, no files and no standard input. It runs only
  `firewall-cmd` or `ufw`, found in `/usr/bin` or `/usr/sbin`, with fixed
  argument lists, no shell, an empty environment apart from a fixed `PATH`
  and `LC_ALL=C`, standard input closed and `/` as the working folder.
- firewalld (when `firewall-cmd --state` says it runs): it asks for the
  running and the saved rule (`--query-port`, `--permanent --query-port`),
  then adds (or, to close, removes) only what differs, the running rule
  first, never `--reload`. ufw (when `ufw status` says it is active): one
  `ufw allow <port>/tcp` or `ufw delete allow <port>/tcp`. The first
  failure ends the run.
- Output: one JSON line, then exit 0, or 1 when a firewall command failed:

```json
{"firewall": "firewalld", "action": "open", "port": 7380, "now": true,
 "kept": false, "changed": ["now"],
 "error": "`firewall-cmd --permanent --add-port=7380/tcp` failed (...)"}
```

  `firewall` is `firewalld`, `ufw` or null (neither runs; nothing
  changed). `now` and `kept` say whether the running and the saved rules
  open the port after the run, null when unknown (for ufw both are its one
  rule, null after a delete that found no such rule, since another rule
  may still open the port). `changed` lists the parts it changed (`now`, `kept`, or `rule`
  for ufw), and `error` names the command that failed, else null.

The Linux rule opens the port in firewalld's default zone (or a ufw rule
for any source), so it applies on every network that uses the default
zone: firewalld has no setting that follows the local subnet. An interface
assigned to another zone (say Wi-Fi in `home` while the default is
`public`) stays blocked until the port is opened in that zone too, for
example `sudo firewall-cmd --zone=home --add-port=7380/tcp` and the same
with `--permanent`. The gateway still refuses
peers outside private address ranges (see [Request checks](#request-checks))
and needs pairing for everything but the page and pairing itself. The
Windows rule admits only the local subnet on private networks.

### What a machine usually needs

| Setup | What `avdsp web setup` does | What the user does |
|---|---|---|
| Linux with firewalld (Fedora, openSUSE, EndeavourOS) | Starts the units, turns lingering on, opens the port after asking | Answer yes and type the password |
| Linux with ufw (Ubuntu when it is turned on) | The same, with `ufw allow` | Answer yes and type the password |
| Linux with no firewall (Debian, Arch) | Starts the units, turns lingering on, shows the code | Nothing beyond installing the package |
| Linux box without a desktop login | The same, over SSH | `sudo usermod -aG audio <user>` and a reboot; `sudo loginctl enable-linger <user>` when setup cannot turn lingering on |
| Windows on a Private network | Registers both tasks, adds the firewall rule after one administrator prompt | Accept the prompt; let Windows sign in on its own for a box without a screen |
| Windows on a Public network | The same | Set the network to Private (Settings > Network & internet > the network > Network profile type) |

# Audivane DSP Windows driver

Virtual audio render endpoints for Windows, written with ACX (the Audio
Class eXtension for KMDF). Windows apps play to "DSP (Audivane)" (the
full chain) or "Direct (Audivane)"; the Audivane engine will take that audio
through a control device and process it.

This folder is at an early stage:

- two stereo render endpoints, each 44.1 to 384 kHz, PCM 16, 24 (packed
  and in 32) and 32 bit, and float32 (the default shared format is float32
  at 48 kHz);
- each endpoint has a volume node (-96 to 0 dB in 1/256 dB steps) and a
  mute node. The driver only stores them and reports them in `GET_STATE`;
  Windows applies no software volume to an endpoint with these nodes, so
  the slider, media keys and mute reach the engine through
  `IAudioEndpointVolume`;
- each stream copies its packets into a FIFO. The attached client (the
  daemon) sets the clock with `SET_CLOCK` and takes the audio with one
  `EXCHANGE` per DAC period for both endpoints, which paces the packets
  Windows sees; it also publishes the presentation position. Without a
  client, or when the watchdog expires after three owner periods, four
  client packets or 100 ms (whichever is longest), the
  stream free-runs on a high-resolution timer and the audio is
  discarded;
- the control device `\\.\AudivaneDsp` supports `ATTACH`, `GET_STATE`,
  `SET_CLOCK` and `EXCHANGE`
  ([`include/audivane_ioctl.h`](include/audivane_ioctl.h), which also
  describes the clock);
- the endpoints report unplugged until a client attaches, and again 5 s
  after the attached client closes its handle;
- if the device is disabled or removed while a client has the control
  device open, the client is detached and its requests fail with
  `ERROR_DEVICE_REMOVED`; it closes the handle and opens the device again
  once it is back (the client contract is in the header).

Windows names a new endpoint after its form factor and the device, so
both would appear as "Speakers (Audivane)". `scripts\endpoint-names.ps1`
renames them "DSP" and "Direct" the way Sound settings does, so Windows
shows "DSP (Audivane)" and "Direct (Audivane)". It finds each endpoint by
its KS filter interface, which ends in the circuit name (`\audivanedsp` or
`\audivanedirect`; `driver-probe endpoints` shows it) and must belong to the
installed device instance. It renames only a unique match that still has
the default name, preserving custom names across updates. A custom name
equal to the default is indistinguishable from the default. The installer
passes the verified device instance ID after every install or update.
To retry manually, pass that ID as `-InstanceId`.

The driver and engine must use the same control contract version.
Version 4 adds the owner period to `SET_CLOCK` so large DAC periods
can keep the existing one-exchange-per-period cadence.

## Licence

This folder is under the [Microsoft Public License (MS-PL)](LICENSE), not
the AGPL of the rest of the repository. The driver is derived from the ACX
sample drivers in Microsoft's
[Windows-driver-samples](https://github.com/microsoft/Windows-driver-samples)
(`audio/Acx/Samples`, commit `bc620750`), which are MS-PL. Files based on a
sample say so in their header and keep Microsoft's copyright notice. Files
written for Audivane (the control device and the contract header) use the
same licence so the driver stays under one licence.

The test tool in [`../driver-probe/`](../driver-probe) is part of Audivane
and under the AGPL.

## Layout

| Path | Contents |
|---|---|
| `include/audivane_ioctl.h` | Control device contract, shared with user-mode clients |
| `src/driver.cpp`, `device.cpp` | Driver entry, device add, PnP callbacks |
| `src/render.cpp` | Render circuit: pins, formats, volume, mute, jack |
| `src/stream.cpp` | Stream engine: RT packets, FIFO, paced and free-run clocks |
| `src/control.cpp` | Control device, attach, reported state, jack grace timer |
| `inf/AudivaneDsp.inx` | INF template (stamped at build time) |
| `scripts/` | Test certificate, install, remove, Driver Verifier, ACL test |

## Build

Needs Visual Studio 2022 (or its Build Tools) with the C++ x64 build tools
and `nuget.exe` on `PATH`. The driver runs on Windows 11 22H2 or later. The WDK and SDK come from pinned NuGet packages
([`packages.config`](packages.config), 10.0.26100), so no separate WDK
install is needed.

```powershell
.\build.ps1                     # Release: build, test-sign, infverif
.\build.ps1 -Configuration Debug
.\build.ps1 -NoSign             # unsigned package and catalog (local test installers, submissions)
.\build.ps1 -DriverVersion 2026.1211.930.0   # pin the INF DriverVer version
```

The package lands in `out\package\` (`AudivaneDsp.sys`, `.inf`, `.cat`).
The INF DriverVer version defaults to the UTC build time
(`<yyyy>.<MMdd>.<HHmm>.<ss>`), so each build outranks every earlier one.
Signing uses a local test certificate created by `scripts\test-cert.ps1`
(the first run needs an elevated shell, because it creates the certificate
with a non-exportable key and adds it to the machine's Root and
TrustedPublisher stores). Installers built from the package trust it on
other machines; see `packaging/windows/SIGNING.md`.

## Install on a test machine

Test-signed drivers load only with test signing on, which needs Secure Boot
off in the firmware settings. From an elevated PowerShell:

```powershell
bcdedit /set testsigning on        # then reboot
.\scripts\verifier.ps1 -On         # optional: Driver Verifier, then reboot
.\scripts\install.ps1 -KmdfVerifier
```

`install.ps1` creates the local group "Audivane DSP Users", adds the current
user, writes the control device ACL to the service's `Parameters\ControlSddl`
value (SYSTEM and Administrators: all access; the group: read and write) and
installs the root-enumerated device `ROOT\AudivaneDsp`, then names the
endpoints (see above; a naming failure only warns). Group membership
applies from the next sign-in. It checks everything it needs before it
changes anything, creates only missing registry keys, and undoes its own
changes if a step fails. It checks that the devnode is bound to exactly
this package (by its INF and binary) and that the service loads its binary. If
Windows keeps an older package (it does not even stage a build with the
same version as one it has), it fails with "unchanged binding": build with
a higher `-DriverVersion` (a fresh build already has one).

To remove everything (close any client of `\\.\AudivaneDsp` first:
`remove.ps1` refuses while one is open, because the driver could then not
unload and a reinstall would need a reboot):

```powershell
.\scripts\remove.ps1 -RemoveGroup
.\scripts\verifier.ps1 -Off        # clears all Driver Verifier settings
bcdedit /set testsigning off       # then reboot
```

`remove.ps1` deletes the service and its registry key only after it has
checked that no device or driver package is left. Both scripts exit with 0
when done, 3010 when a reboot finishes the job, and 1 on failure.

## Test

With [`driver-probe`](../driver-probe) built for Windows:

```powershell
driver-probe state                 # one snapshot of the driver state
driver-probe watch --seconds 60    # attach and print every change
driver-probe endpoints             # render endpoints, the driver's with their circuit
driver-probe play --seconds 5      # shared mode, default format
driver-probe play --endpoint 1     # the same on "Audivane Direct"
driver-probe play --exclusive --rate 96000 --bits 24
driver-probe set-format --rate 44100 --bits 16
driver-probe selftest              # contract error paths and jack grace
.\scripts\test-access.ps1 -Probe driver-probe.exe

# The daemon-paced clock: pace acts as the daemon, on a clock 0.1 % fast.
driver-probe pace --seconds 60 --ppm 1000 --in-flight-ms 25
driver-probe play --seconds 50     # in a second shell, while pace runs

# Volume and mute nodes through IAudioEndpointVolume (attaches itself).
driver-probe volume --endpoint 0
driver-probe volume --endpoint 1 --keys    # media keys: on the desktop

# Bit-exact capture of an exclusive-mode file.
driver-probe gen-wav src.wav --rate 96000 --bits 24 --seconds 8
driver-probe pace --seconds 20 --wav cap.wav
driver-probe play --exclusive --file src.wav --seconds 15   # second shell
driver-probe compare src.wav cap.wav
```

`pace` attaches, sets both endpoints to the daemon-paced clock and runs
one `EXCHANGE` per period on its own QPC timer, keeping one endpoint's
frames (optionally into a WAV) and discarding the other's. It checks
every position the driver publishes against the contract's formula and
reports underruns, late packets and watchdog trips. `--stall-at` and
`--stall-ms` stop it once to trip the watchdog. `play` reports how fast
the client's `IAudioClock` position moves against wall time.

`volume` checks that the nodes are hardware volume and mute, then sets
levels by scalar, by dB and in steps, and mute, waiting each time for the
`IAudioEndpointVolume` notification and checking the level the driver
received. `--keys` makes the endpoint the default for a moment and presses
the volume and mute keys; it needs the interactive desktop. In testing,
shared-mode audio from a session without the desktop (over ssh) reached
the driver as silence, so run shared-mode captures on the desktop too
(`set-volume --level 0.5` then a shared `play --file` of a float32 48 kHz
file checks that Windows applies no software volume).

`watch` prints each state change the driver signals (stream state, format,
packet count and size, volume, mute, opener process, jack) and, while a
stream runs, the packet and `SetRenderPacket` counters once a second.
Only one handle to the control device can be open, so run `selftest`,
`state` and `test-access.ps1` while `watch` is not running.

Driver messages go to the debugger (or DebugView with kernel capture) under
the `IHVAUDIO` component.

# Windows installer smoke test

Run this checklist for every Windows installer that testers receive. It
covers install, upgrade and uninstall in both modes. Record the result of
each step with the installer file name, its SHA-256, the Windows build
(`winver`) and the DAC used.

## Machine and inputs

- Windows 11 x64 on real hardware or a VM with USB passthrough to one DAC,
  restored from a clean snapshot before each run. Microsoft Defender and
  SmartScreen stay at their defaults. Never turn them off for this test.
- A standard user account that can approve the administrator prompt, signed
  in at the desktop.
- The new installer `Audivane-DSP-<version>-x64-setup.exe`, checked against
  `SHA256SUMS` (`Get-FileHash -Algorithm SHA256 <file>` in PowerShell).
- For the upgrade run, use the previous installer and verify its hash. For
  the first public build, use a known earlier test build and record its version.
- A 64-bit player that lets you pick an output driver by name, and a
  browser or other app that plays through the Windows default output.

If Defender or SmartScreen blocks or quarantines any Audivane file at any
step, stop the run. Do not restore the file or work around the block.
Report it with the Windows Security Protection history entry, the file name
and the build version.

## 1. Fresh install, Player mode

Start with Windows Test Mode off: the desktop shows no "Test Mode"
watermark.

- [ ] Run setup. One administrator prompt appears.
- [ ] The finish page says Audivane DSP is installed in Player mode and
  lists the optional System-wide steps in the installation details.
- [ ] Files exist in `%LOCALAPPDATA%\Audivane DSP`, and a new PowerShell
  window finds `avdsp` on `PATH`.
- [ ] Task Scheduler lists `Audivane DSP engine (<user>)` and the engine
  runs (`avdsp ctl status`).
- [ ] In the app, choose the DAC. The status bar shows it open.
- [ ] In the 64-bit player, **Audivane DSP** and **Audivane Direct** are
  listed as outputs. Play to Audivane DSP: audio reaches the DAC and an EQ
  change is audible. Play to Audivane Direct: audio is unprocessed.
- [ ] Windows sounds and the browser still play through a separate Windows
  output while Audivane has exclusive access to the DAC, and Windows lists no "DSP (Audivane)" output.
- [ ] While the player plays to Audivane DSP, start a second source on
  Audivane Direct: only the first plays. Stop the first and wait 2 s: the
  second takes over.
- [ ] Sign out and back in: the engine and the tray app start.

## 2. Optional: System-wide mode (test driver)

Only on a test machine configured with Windows Test Mode. Follow the
steps in the installation details, restart, then:

- [ ] Run the same setup again. One administrator prompt appears; accept a
  restart if Windows asks, and setup finishes at the next sign-in.
- [ ] Windows lists "DSP (Audivane)" and "Direct (Audivane)", and
  "DSP (Audivane)" is the default output.
- [ ] Browser audio plays through Audivane to the DAC. Per-app routing in
  the app moves the browser to another output and back.
- [ ] The player outputs still work, one source at a time.
- [ ] Run setup with `/TIER=limited`: the driver is removed (after a restart
  if asked), Windows outputs return to their previous defaults, and Player
  mode works as in step 1. Run setup again without the flag: the earlier
  Audivane routes come back.

## 2b. Web gateway

Needs a phone or another computer on the same network, which Windows treats
as Private.

- [ ] Before setup, Task Scheduler lists no `Audivane DSP web gateway
  (<user>)` and nothing listens on port 7380.
- [ ] In a normal (not administrator) terminal run `avdsp web setup`. One
  administrator prompt (Windows PowerShell) appears for the firewall rule;
  accept it. Every step reports `ok` and the pairing output prints.
- [ ] Windows Defender Firewall lists the inbound rule `Audivane DSP web
  gateway (<user>)`: Private, TCP 7380, local subnet, the installed
  `audivane-web.exe`. No "allow access" prompt appeared.
- [ ] Scan the QR code or open the link on the phone: it pairs and shows the
  engine. Volume and mute work from the phone.
- [ ] Run `avdsp web setup` again: no administrator prompt.
- [ ] Sign out and back in: the gateway runs again and the phone reconnects.
- [ ] `avdsp web off`: one administrator prompt; the task and the rule are
  gone. Decline the prompt once on a second try to see the printed command.

## 3. Upgrade

From a clean snapshot, install the earlier build in Player mode,
choose the DAC, change one EQ band and save a preset.

- [ ] Run the new setup. It updates in place in the same folder with one
  administrator prompt.
- [ ] The DAC choice, EQ change and preset are kept.
- [ ] `avdsp --version` and the app show the new version, and the player
  outputs play as in step 1.
- [ ] Run the new setup a second time (same version): it completes and
  nothing changes.
- [ ] With the player playing to Audivane DSP during setup: setup completes,
  or the player output is replaced after the next restart.
- [ ] With the web gateway on (step 2b) during setup: it runs again after
  the update and the phone reconnects. With it off: it stays off.

## 4. Uninstall

- [ ] Uninstall from Windows Settings, leaving **Delete the application
  data** unchecked. One administrator prompt appears.
- [ ] `%LOCALAPPDATA%\Audivane DSP`, the scheduled task, the `PATH` entry,
  the Run value and `%ProgramFiles%\Audivane\player-out` are gone, and the
  player no longer lists the Audivane outputs. After System-wide mode, the
  Windows outputs and the driver are gone too (after a restart if asked).
- [ ] With the web gateway on before the uninstall: a second administrator
  prompt removes its firewall rule, and its task is gone.
- [ ] Settings and presets remain under `%APPDATA%\Audivane\DSP`.
- [ ] Reinstall, then uninstall with **Delete the application data**
  checked: `%APPDATA%\Audivane\DSP` and `%LOCALAPPDATA%\Audivane\DSP` are
  gone.
- [ ] Windows audio plays normally through the DAC and the built-in output.

## Report

List the tested installer, its SHA-256, the machine, the DAC, and the
result of each step. Attach `%LOCALAPPDATA%\Audivane\DSP\engine.log` and the
installer details (right-click, **Copy Details To Clipboard**) for any
failure.

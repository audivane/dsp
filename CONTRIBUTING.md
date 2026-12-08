# Contributing to Audivane DSP

Bug reports, hardware reports, documentation fixes and pull requests are
welcome.

## Reporting a problem

Open an [issue](https://github.com/audivane/dsp/issues) and include:

- your Linux distribution, PipeWire version (`pipewire --version`) and DAC
  model;
- what you did, what you expected and what happened;
- the output of `avdsp ctl status`;
- the engine log around the failure:
  `journalctl --user -u audivane-dsp --since "10 min ago"`.

For security issues, follow [SECURITY.md](SECURITY.md) instead of opening a
public issue.

## Pull requests

- Open an issue first for changes larger than a small fix so the approach can
  be agreed on beforehand.
- Keep each pull request scoped to one change and update affected docs
  (`docs/control-plane.md` for protocol changes, and run `npm run gen:types`
  in `app/`).
- Run the checks before pushing:

  ```sh
  cargo fmt --check
  cargo clippy --all-targets
  cargo test                 # or cargo nextest run
  (cd app && npm ci && npm run typecheck && npm test && npm run build)
  ```

See [DEV.md](DEV.md) for build dependencies, the loopback test rig and daemon
usage.

## Contributor License Agreement

Before a first pull request can be merged, you must sign the
[Audivane Contributor License Agreement](CLA.md). A bot comments on the pull
request with the required reply sentence; signing applies once per repository.

You retain copyright in your contributions. The CLA permits the maintainer to
distribute your work under AGPL-3.0-only and, if needed, under additional
licenses for dual-licensing, while keeping every public version that includes
your contribution available under an open-source license.

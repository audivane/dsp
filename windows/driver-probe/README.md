# driver-probe

Test tool for the [Audivane DSP Windows driver](../driver/README.md): reads
and watches the control device state, checks the contract's error paths and
plays test tones through WASAPI. Windows only; on other systems it builds to
a stub that exits.

```sh
cargo build --release                              # on Windows
cargo xwin build --release --target x86_64-pc-windows-msvc   # cross-build
```

It is a standalone crate (its own `[workspace]`), not part of the main
Cargo workspace. [`src/contract.rs`](src/contract.rs) mirrors
[`audivane_ioctl.h`](../driver/include/audivane_ioctl.h); the size and
offset asserts in both must agree. See the driver README for the commands.

`set-format` uses `IPolicyConfig`, the interface the Sound control panel
uses to set an endpoint's default format. It is undocumented, so treat the
command as a test convenience.

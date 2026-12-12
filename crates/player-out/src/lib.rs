//! Audivane player output: an x64 in-process COM DLL with two playback
//! drivers, "Audivane DSP" and "Audivane Direct", that players list as
//! outputs. Each one writes the player's stereo audio into the engine's
//! shared-memory ring for that endpoint
//! ([`audivane_win_player_out_contract`]); the engine consumes it once per
//! DAC period, so the DAC is the only clock.
//!
//! Setup copies the DLL to `%ProgramFiles%\Audivane\player-out\` and
//! registers both class IDs (`packaging/windows/driver-setup/PlayerOut.cs`).
//! Both versions register it: with the Audivane driver installed, the
//! player outputs work next to the Windows endpoints (the engine plays
//! one source at a time, first come, first served).
//!
//! Real-time path (the host thread in `driver.rs`): it waits on the
//! engine's space event, the stop event and the engine process, calls the
//! host's buffer switch and copies the finished half buffer into the ring.
//! No locks, allocation or IPC waits beyond that one wait.

pub mod abi;
pub mod plan;

#[cfg(windows)]
mod driver;

#[cfg(windows)]
pub use driver::{DllCanUnloadNow, DllGetClassObject};

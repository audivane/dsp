//! Device capabilities from `IsFormatSupported` in exclusive mode.
//!
//! Exclusive mode asks the driver directly, so the answer is what the
//! hardware takes, at each rate and format, with no resampling. Probe
//! before opening (the open can then plan its ratio and format, see
//! [`crate::WasapiOutput::open_with_ratio_fallback`]) and cache the result
//! per endpoint: a probe is one call per (count, rate, format).
//!
//! Each format is asked as `WAVEFORMATEXTENSIBLE` and, for mono or stereo
//! with every container bit valid, also as plain `WAVEFORMATEX` (some
//! drivers take those only in that form); the open tries the same forms.
//!
//! Some drivers accept a format here and still fail `Initialize`; the
//! open treats that as a refused rung and moves on, as the ALSA backend
//! does with a probe the driver disagrees with.

use std::cell::Cell;

use audivane_protocol::ipc::DeviceCapabilities;
use windows::Win32::Foundation::S_OK;
use windows::Win32::Media::Audio::{AUDCLNT_SHAREMODE_EXCLUSIVE, IAudioClient};

use crate::com::ComApartment;
use crate::endpoint;
use crate::error::{Result, WasapiError, hr};
use crate::output::{Wfx, activate_client, device_layout, wfx_forms};
use crate::wire::{WaveFormat, build_caps, channel_counts, channel_mask};

/// Probe endpoint `device` (an id) at every rate of `rates`, for the
/// fewest channels holding `min_channels` and for the device's own count
/// when wider. Not while this process holds the device in exclusive mode:
/// the driver then answers "in use" and the probe reads empty.
pub fn probe(device: &str, min_channels: u32, rates: &[u32]) -> Result<DeviceCapabilities> {
    probe_with_busy(device, min_channels, rates).map(|(caps, _)| caps)
}

/// [`probe`] that fails with `AUDCLNT_E_DEVICE_IN_USE`
/// ([`WasapiError::is_in_use`]) when any query answered "in use" (another
/// application, or this process, holds the device in exclusive mode),
/// instead of reading the device as playing nothing. For a cached probe
/// that a busy device must not overwrite.
pub fn probe_free(device: &str, min_channels: u32, rates: &[u32]) -> Result<DeviceCapabilities> {
    let (caps, busy) = probe_with_busy(device, min_channels, rates)?;
    if busy {
        return Err(WasapiError::os(
            "IAudioClient::IsFormatSupported",
            hr::AUDCLNT_E_DEVICE_IN_USE,
        ));
    }
    Ok(caps)
}

fn probe_with_busy(
    device: &str,
    min_channels: u32,
    rates: &[u32],
) -> Result<(DeviceCapabilities, bool)> {
    let _com = ComApartment::mta_or_current()?;
    let dev = endpoint::device(device)?;
    let client = activate_client(&dev)?;
    let layout = device_layout(&client);
    let counts = channel_counts(min_channels, layout.map(|(c, _)| c));
    let busy = Cell::new(false);
    let caps = build_caps(device, &counts, rates, |channels, rate, fmt| {
        let wf = WaveFormat::new(fmt, rate, channels, channel_mask(channels, layout));
        supported(&client, &wf, &busy)
    });
    Ok((caps, busy.get()))
}

fn supported(client: &IAudioClient, wf: &WaveFormat, busy: &Cell<bool>) -> bool {
    wfx_forms(wf).any(|form| supported_form(client, &form, busy))
}

fn supported_form(client: &IAudioClient, wfx: &Wfx, busy: &Cell<bool>) -> bool {
    // SAFETY: `wfx` lives across the call; exclusive mode takes no
    // closest-match pointer.
    let answer =
        unsafe { client.IsFormatSupported(AUDCLNT_SHAREMODE_EXCLUSIVE, wfx.as_ptr(), None) };
    if answer.0 == hr::AUDCLNT_E_DEVICE_IN_USE {
        busy.set(true);
    }
    answer == S_OK
}

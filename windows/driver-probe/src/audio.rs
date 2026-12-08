//! WASAPI test client: list endpoints, play a tone in shared or exclusive
//! mode, and set an endpoint's shared-mode format the way the Sound control
//! panel does (IPolicyConfig, undocumented but stable since Windows 7).

use std::f64::consts::TAU;
use std::time::{Duration, Instant};

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_SHAREMODE, AUDCLNT_SHAREMODE_EXCLUSIVE,
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, DEVICE_STATE,
    DEVICE_STATE_ACTIVE, IAudioClient, IAudioClock, IAudioRenderClient, IMMDevice,
    IMMDeviceEnumerator, ISimpleAudioVolume, MMDeviceEnumerator, WAVEFORMATEX, eRender,
};
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{GUID, HRESULT, PCWSTR, Result};

const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const SUBTYPE_PCM: GUID = GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71);
const SUBTYPE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
const SPEAKER_STEREO: u32 = 0x3;
/// DEVICE_STATE_ACTIVE | DISABLED | NOTPRESENT | UNPLUGGED
const DEVICE_STATEMASK_ALL: u32 = 0xF;

/// WAVEFORMATEXTENSIBLE (mmreg.h packs it to 1 byte).
#[repr(C, packed(1))]
#[derive(Clone, Copy)]
pub struct WaveFormatExtensible {
    pub format: WAVEFORMATEX,
    pub valid_bits: u16,
    pub channel_mask: u32,
    pub sub_format: GUID,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    F32,
    I16,
    I24,
    I24In32,
    I32,
}

impl SampleKind {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "f32" => Self::F32,
            "16" => Self::I16,
            "24" => Self::I24,
            "24in32" => Self::I24In32,
            "32" => Self::I32,
            _ => return None,
        })
    }

    fn container_bits(self) -> u16 {
        match self {
            Self::I16 => 16,
            Self::I24 => 24,
            Self::F32 | Self::I24In32 | Self::I32 => 32,
        }
    }

    fn valid_bits(self) -> u16 {
        match self {
            Self::I24 | Self::I24In32 => 24,
            k => k.container_bits(),
        }
    }
}

pub fn make_format(rate: u32, kind: SampleKind) -> WaveFormatExtensible {
    let channels = 2u16;
    let block_align = channels * kind.container_bits() / 8;
    WaveFormatExtensible {
        format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE,
            nChannels: channels,
            nSamplesPerSec: rate,
            nAvgBytesPerSec: rate * block_align as u32,
            nBlockAlign: block_align,
            wBitsPerSample: kind.container_bits(),
            cbSize: 22,
        },
        valid_bits: kind.valid_bits(),
        channel_mask: SPEAKER_STEREO,
        sub_format: if kind == SampleKind::F32 {
            SUBTYPE_FLOAT
        } else {
            SUBTYPE_PCM
        },
    }
}

pub fn com_init() -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }
}

pub struct Endpoint {
    pub device: IMMDevice,
    pub id: String,
    pub name: String,
    pub state: u32,
    /// The endpoint's KS filter interface path, lower case.
    pub filter: String,
}

/// The endpoint's KS filter interface ("{2}.\\?\...\<reference>").
/// Undocumented but stable; the driver's endpoints share a friendly name,
/// so the probe tells them apart by the reference string.
const PKEY_ENDPOINT_FILTER: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x233164c8_1b2c_4c7d_bc68_b671687a2567),
    pid: 1,
};

pub fn endpoints(all_states: bool) -> Result<Vec<Endpoint>> {
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let mask = if all_states {
            DEVICE_STATE(DEVICE_STATEMASK_ALL)
        } else {
            DEVICE_STATE_ACTIVE
        };
        let collection = enumerator.EnumAudioEndpoints(eRender, mask)?;
        let mut out = Vec::new();
        for i in 0..collection.GetCount()? {
            let device = collection.Item(i)?;
            let id_ptr = device.GetId()?;
            let id = id_ptr.to_string().unwrap_or_default();
            CoTaskMemFree(Some(id_ptr.0 as *const _));
            let store = device.OpenPropertyStore(STGM_READ)?;
            let name = store.GetValue(&PKEY_Device_FriendlyName)?.to_string();
            let filter = store
                .GetValue(&PKEY_ENDPOINT_FILTER)
                .map(|v| v.to_string().to_ascii_lowercase())
                .unwrap_or_default();
            let state = device.GetState()?.0;
            out.push(Endpoint {
                device,
                id,
                name,
                state,
                filter,
            });
        }
        Ok(out)
    }
}

pub fn state_name(state: u32) -> &'static str {
    match state {
        1 => "active",
        2 => "disabled",
        4 => "not present",
        8 => "unplugged",
        _ => "?",
    }
}

/// The driver endpoint's KS reference string, if `e` is one.
pub fn reference(e: &Endpoint) -> Option<&'static str> {
    crate::contract::ENDPOINT_REFERENCES
        .iter()
        .find(|r| e.filter.ends_with(&format!("\\{r}")))
        .copied()
}

/// The first endpoint matching `name`, preferring an active one: a removed
/// and reinstalled device leaves its old endpoints behind as not present.
/// An Audivane endpoint name matches by the driver's reference string.
pub fn find_endpoint(name: &str) -> Result<Endpoint> {
    let driver_ref = crate::contract::ENDPOINT_NAMES
        .iter()
        .position(|n| n.eq_ignore_ascii_case(name))
        .map(|i| crate::contract::ENDPOINT_REFERENCES[i]);
    let mut matches: Vec<Endpoint> = endpoints(true)?
        .into_iter()
        .filter(|e| match driver_ref {
            Some(r) => reference(e) == Some(r),
            None => e.name.eq_ignore_ascii_case(name) || e.name.contains(name),
        })
        .collect();
    let index = matches
        .iter()
        .position(|e| e.state == DEVICE_STATE_ACTIVE.0)
        .unwrap_or(0);
    (index < matches.len())
        .then(|| matches.swap_remove(index))
        .ok_or_else(|| {
            windows::core::Error::new(
                HRESULT(0x80070490u32 as i32),
                format!("no render endpoint named {name:?}"),
            )
        })
}

pub struct PlayOptions {
    /// Play this file (its own format) instead of a tone, then stop.
    pub file: Option<crate::wav::Wav>,
    pub exclusive: bool,
    pub rate: u32,
    pub kind: SampleKind,
    pub seconds: f64,
    pub frequency: f64,
    /// Stop and restart the stream this often (pause/resume), if set.
    pub pause_every_ms: Option<u64>,
    pub pause_ms: u64,
}

fn fail(message: String) -> windows::core::Error {
    windows::core::Error::new(E_FAIL, message)
}

/// Tracks IAudioClock positions; any step back is a failure. Also measures
/// how fast the position moves against wall time.
#[derive(Default)]
struct PositionCheck {
    last: u64,
    samples: u64,
    regressions: u64,
    max_back: u64,
    first: Option<(u64, Instant)>,
    latest: Option<(u64, Instant)>,
}

impl PositionCheck {
    unsafe fn sample(&mut self, clock: &IAudioClock) -> Result<u64> {
        let mut position = 0u64;
        unsafe { clock.GetPosition(&mut position, None)? };
        if position < self.last {
            self.regressions += 1;
            self.max_back = self.max_back.max(self.last - position);
        }
        self.last = position;
        self.samples += 1;
        if position > 0 {
            let now = Instant::now();
            self.first.get_or_insert((position, now));
            self.latest = Some((position, now));
        }
        Ok(position)
    }

    /// Position seconds per wall second, from the first moving sample on.
    fn rate(&self, frequency: u64) -> Option<f64> {
        let (p0, t0) = self.first?;
        let (p1, t1) = self.latest?;
        let wall = (t1 - t0).as_secs_f64();
        (wall > 1.0).then(|| (p1 - p0) as f64 / frequency as f64 / wall)
    }

    fn reset_rate(&mut self) {
        self.first = None;
        self.latest = None;
    }
}

impl SampleKind {
    pub fn of_wav(f: &crate::wav::WavFormat) -> Option<Self> {
        Some(match (f.float, f.container_bits, f.valid_bits) {
            (true, 32, _) => Self::F32,
            (false, 16, 16) => Self::I16,
            (false, 24, 24) => Self::I24,
            (false, 32, 24) => Self::I24In32,
            (false, 32, 32) => Self::I32,
            _ => return None,
        })
    }
}

enum Source<'a> {
    Tone(Tone),
    File {
        wav: &'a crate::wav::Wav,
        cursor: usize,
    },
}

impl Source<'_> {
    unsafe fn fill(&mut self, data: *mut u8, frames: usize) {
        match self {
            Source::Tone(t) => unsafe { t.fill(data, frames) },
            Source::File { wav, cursor } => {
                let b = wav.format.block_align();
                let take = frames.min(wav.frames().saturating_sub(*cursor));
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        wav.data.as_ptr().add(*cursor * b),
                        data,
                        take * b,
                    );
                    std::ptr::write_bytes(data.add(take * b), 0, (frames - take) * b);
                }
                *cursor += frames;
            }
        }
    }

    /// For a file: frames written past its end.
    fn past_end(&self) -> Option<usize> {
        match self {
            Source::Tone(_) => None,
            Source::File { wav, cursor } => Some(cursor.saturating_sub(wav.frames())),
        }
    }
}

/// Plays a -12 dBFS sine, event driven. Prints the stream parameters.
pub fn play(endpoint: &Endpoint, opts: &PlayOptions) -> Result<()> {
    unsafe {
        let format = make_format(opts.rate, opts.kind);
        let pformat = &format as *const WaveFormatExtensible as *const WAVEFORMATEX;
        let mode: AUDCLNT_SHAREMODE = if opts.exclusive {
            AUDCLNT_SHAREMODE_EXCLUSIVE
        } else {
            AUDCLNT_SHAREMODE_SHARED
        };

        let mut client: IAudioClient = endpoint.device.Activate(CLSCTX_ALL, None)?;
        let mut default_period = 0i64;
        let mut min_period = 0i64;
        client.GetDevicePeriod(Some(&mut default_period), Some(&mut min_period))?;

        let (flags, mut buffer_hns, mut period_hns) = if opts.exclusive {
            (
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
                default_period,
                default_period,
            )
        } else {
            (
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                0,
                0,
            )
        };

        let mut result = client.Initialize(mode, flags, buffer_hns, period_hns, pformat, None);
        if let Err(e) = &result
            && opts.exclusive
            && e.code() == AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED
        {
            // Align the period to the frame count the device wants.
            let frames = client.GetBufferSize()?;
            buffer_hns = (10_000_000.0 * frames as f64 / opts.rate as f64 + 0.5) as i64;
            period_hns = buffer_hns;
            client = endpoint.device.Activate(CLSCTX_ALL, None)?;
            result = client.Initialize(mode, flags, buffer_hns, period_hns, pformat, None);
        }
        result?;

        let event: HANDLE = CreateEventW(None, false, false, PCWSTR::null())?;
        client.SetEventHandle(event)?;
        let buffer_frames = client.GetBufferSize()?;
        let render: IAudioRenderClient = client.GetService()?;
        if !opts.exclusive {
            // Windows keeps a volume per app and endpoint; anything but
            // unity changes the samples.
            let session: ISimpleAudioVolume = client.GetService()?;
            println!(
                "play: session volume {:.4}, mute {}",
                session.GetMasterVolume()?,
                session.GetMute()?.as_bool()
            );
        }

        println!(
            "play: {} {} Hz {:?}, buffer {} frames, period {:.2} ms (device default {:.2} ms, min {:.2} ms)",
            if opts.exclusive {
                "exclusive"
            } else {
                "shared"
            },
            opts.rate,
            opts.kind,
            buffer_frames,
            period_hns as f64 / 10_000.0,
            default_period as f64 / 10_000.0,
            min_period as f64 / 10_000.0
        );

        let mut tone = match &opts.file {
            Some(wav) => Source::File { wav, cursor: 0 },
            None => Source::Tone(Tone::new(opts.frequency, opts.rate, opts.kind)),
        };
        // Pre-fill to avoid a startup glitch.
        let first = buffer_frames;
        let data = render.GetBuffer(first)?;
        tone.fill(data, first as usize);
        render.ReleaseBuffer(first, 0)?;

        let clock: IAudioClock = client.GetService()?;
        let clock_frequency = clock.GetFrequency()?;
        let mut positions = PositionCheck::default();

        client.Start()?;
        let started = Instant::now();
        let mut wakeups = 0u64;
        let mut timeouts = 0u64;
        let mut pauses = 0u64;
        let mut paused_moves = 0u64;
        let (mut wait, mut get, mut fill, mut release) = (
            Stat::default(),
            Stat::default(),
            Stat::default(),
            Stat::default(),
        );
        let mut next_pause = opts
            .pause_every_ms
            .map(|ms| started + Duration::from_millis(ms));
        // A file plays to its end and a 200 ms tail.
        let tail = (opts.rate / 5) as usize;
        while started.elapsed() < Duration::from_secs_f64(opts.seconds)
            && tone.past_end().is_none_or(|n| n < tail)
        {
            if let Some(at) = next_pause
                && Instant::now() >= at
            {
                // Pause: the position must hold still, then continue from
                // there after the restart.
                client.Stop()?;
                pauses += 1;
                let held = positions.sample(&clock)?;
                std::thread::sleep(Duration::from_millis(opts.pause_ms));
                if positions.sample(&clock)? != held {
                    paused_moves += 1;
                }
                client.Start()?;
                positions.reset_rate();
                next_pause = opts
                    .pause_every_ms
                    .map(|ms| Instant::now() + Duration::from_millis(ms));
            }

            let t0 = Instant::now();
            let waited = WaitForSingleObject(event, 2000);
            if waited == WAIT_TIMEOUT {
                timeouts += 1;
                if timeouts >= 3 {
                    let _ = client.Stop();
                    let _ = CloseHandle(event);
                    return Err(fail(format!(
                        "no buffer events for 6 s after {wakeups} wakeups"
                    )));
                }
                continue;
            }
            if waited != WAIT_OBJECT_0 {
                let error = windows::core::Error::from_thread();
                let _ = client.Stop();
                let _ = CloseHandle(event);
                return Err(error);
            }
            wait.add(t0.elapsed());
            wakeups += 1;
            let frames = if opts.exclusive {
                buffer_frames
            } else {
                buffer_frames - client.GetCurrentPadding()?
            };
            if frames > 0 {
                let t1 = Instant::now();
                let data = render.GetBuffer(frames)?;
                let t2 = Instant::now();
                tone.fill(data, frames as usize);
                let t3 = Instant::now();
                render.ReleaseBuffer(frames, 0)?;
                get.add(t2 - t1);
                fill.add(t3 - t2);
                release.add(t3.elapsed());
            }
            positions.sample(&clock)?;
        }
        client.Stop()?;
        let _ = CloseHandle(event);
        let elapsed = started.elapsed().as_secs_f64();
        println!(
            "play: done after {:.2} s, {} wakeups ({:.1}/s), {} timeouts",
            elapsed,
            wakeups,
            wakeups as f64 / elapsed,
            timeouts
        );
        println!(
            "play: ms avg/max: wait {} | GetBuffer {} | fill {} | ReleaseBuffer {}",
            wait.show(),
            get.show(),
            fill.show(),
            release.show()
        );
        println!(
            "play: position {} samples, final {} ({:.2} s), {} step(s) back (max {}), {} pause(s), {} moved while paused",
            positions.samples,
            positions.last,
            positions.last as f64 / clock_frequency as f64,
            positions.regressions,
            positions.max_back,
            pauses,
            paused_moves
        );
        if let Some(rate) = positions.rate(clock_frequency) {
            println!(
                "play: position rate {:.6} of wall time ({:+.0} ppm)",
                rate,
                (rate - 1.0) * 1e6
            );
        }
        if wakeups == 0 || positions.last == 0 {
            return Err(fail("the stream made no progress".into()));
        }
        if positions.regressions > 0 || paused_moves > 0 {
            return Err(fail("the position was not monotonic".into()));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Stat {
    n: u32,
    sum: Duration,
    max: Duration,
}

impl Stat {
    fn add(&mut self, d: Duration) {
        self.n += 1;
        self.sum += d;
        self.max = self.max.max(d);
    }

    fn show(&self) -> String {
        let avg = if self.n == 0 {
            0.0
        } else {
            self.sum.as_secs_f64() * 1e3 / self.n as f64
        };
        format!("{avg:.2}/{:.2}", self.max.as_secs_f64() * 1e3)
    }
}

struct Tone {
    phase: f64,
    step: f64,
    kind: SampleKind,
}

impl Tone {
    fn new(frequency: f64, rate: u32, kind: SampleKind) -> Self {
        Self {
            phase: 0.0,
            step: TAU * frequency / rate as f64,
            kind,
        }
    }

    unsafe fn fill(&mut self, data: *mut u8, frames: usize) {
        let amp = 0.25; // -12 dBFS
        for f in 0..frames {
            let v = amp * self.phase.sin();
            self.phase = (self.phase + self.step) % TAU;
            for ch in 0..2 {
                let i = f * 2 + ch;
                unsafe {
                    match self.kind {
                        SampleKind::F32 => (data as *mut f32).add(i).write_unaligned(v as f32),
                        SampleKind::I16 => (data as *mut i16)
                            .add(i)
                            .write_unaligned((v * 32767.0) as i16),
                        SampleKind::I24 => {
                            let s = (v * 8_388_607.0) as i32;
                            let p = data.add(i * 3);
                            p.write(s as u8);
                            p.add(1).write((s >> 8) as u8);
                            p.add(2).write((s >> 16) as u8);
                        }
                        SampleKind::I24In32 => (data as *mut i32)
                            .add(i)
                            .write_unaligned(((v * 8_388_607.0) as i32) << 8),
                        SampleKind::I32 => (data as *mut i32)
                            .add(i)
                            .write_unaligned((v * 2_147_483_647.0) as i32),
                    }
                }
            }
        }
    }
}

//
// IPolicyConfig: the methods up to SetDefaultEndpoint are declared (those
// not used with untyped pointers); the vtable order matches the interface
// Windows ships.
//
mod policy {
    #![allow(non_snake_case)]
    use std::ffi::c_void;
    use windows::Win32::Media::Audio::{ERole, WAVEFORMATEX};
    use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
    use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, PCWSTR, Result, interface};

    #[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
    unsafe trait IPolicyConfig: IUnknown {
        fn GetMixFormat(&self, device: PCWSTR, format: *mut *mut WAVEFORMATEX) -> HRESULT;
        fn GetDeviceFormat(
            &self,
            device: PCWSTR,
            default: i32,
            format: *mut *mut WAVEFORMATEX,
        ) -> HRESULT;
        fn ResetDeviceFormat(&self, device: PCWSTR) -> HRESULT;
        fn SetDeviceFormat(
            &self,
            device: PCWSTR,
            endpoint: *const WAVEFORMATEX,
            mix: *const WAVEFORMATEX,
        ) -> HRESULT;
        fn GetProcessingPeriod(
            &self,
            device: PCWSTR,
            default: i32,
            default_period: *mut i64,
            min_period: *mut i64,
        ) -> HRESULT;
        fn SetProcessingPeriod(&self, device: PCWSTR, period: *mut i64) -> HRESULT;
        fn GetShareMode(&self, device: PCWSTR, mode: *mut c_void) -> HRESULT;
        fn SetShareMode(&self, device: PCWSTR, mode: *mut c_void) -> HRESULT;
        fn GetPropertyValue(
            &self,
            device: PCWSTR,
            fx_store: i32,
            key: *const c_void,
            value: *mut c_void,
        ) -> HRESULT;
        fn SetPropertyValue(
            &self,
            device: PCWSTR,
            fx_store: i32,
            key: *const c_void,
            value: *mut c_void,
        ) -> HRESULT;
        fn SetDefaultEndpoint(&self, device: PCWSTR, role: ERole) -> HRESULT;
    }

    const CLSID_POLICY_CONFIG_CLIENT: GUID =
        GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

    pub fn set_device_format(
        device_id: &str,
        endpoint: *const WAVEFORMATEX,
        mix: *const WAVEFORMATEX,
    ) -> Result<()> {
        let id: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let policy: IPolicyConfig =
                CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)?;
            policy
                .SetDeviceFormat(PCWSTR(id.as_ptr()), endpoint, mix)
                .ok()
        }
    }

    pub fn set_default_endpoint(device_id: &str, role: ERole) -> Result<()> {
        let id: Vec<u16> = device_id.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let policy: IPolicyConfig =
                CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL)?;
            policy.SetDefaultEndpoint(PCWSTR(id.as_ptr()), role).ok()
        }
    }
}

/// Sets the shared-mode device format (and a float32 mix format at the same
/// rate), as choosing "Default Format" in the Sound control panel does.
pub fn set_device_format(endpoint: &Endpoint, rate: u32, kind: SampleKind) -> Result<()> {
    let device_format = make_format(rate, kind);
    let mix_format = make_format(rate, SampleKind::F32);
    policy::set_device_format(
        &endpoint.id,
        &device_format as *const WaveFormatExtensible as *const WAVEFORMATEX,
        &mix_format as *const WaveFormatExtensible as *const WAVEFORMATEX,
    )
}

/// Makes `id` the default render endpoint for `role`, as the Sound control
/// panel does.
pub fn set_default_endpoint(id: &str, role: windows::Win32::Media::Audio::ERole) -> Result<()> {
    policy::set_default_endpoint(id, role)
}

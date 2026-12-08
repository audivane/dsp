//! Endpoint volume checks: the volume and mute nodes as Windows sees them
//! through IAudioEndpointVolume, change notifications, the scalar round trip
//! down to the driver's node, and (with `keys`) the media keys.

use std::sync::Mutex;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::{Duration, Instant};

use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    AUDIO_VOLUME_NOTIFICATION_DATA, DEVICE_STATE_ACTIVE, ERole, IMMDeviceEnumerator,
    MMDeviceEnumerator, eCommunications, eConsole, eMultimedia, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput, VIRTUAL_KEY,
    VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::core::{GUID, implement};

use crate::audio::{self, Endpoint};
use crate::control::{Control, Event};

type AnyResult<T> = Result<T, Box<dyn std::error::Error>>;

const HW_VOLUME: u32 = 0x1;
const HW_MUTE: u32 = 0x2;
/// The driver's node range and step, in dB.
const NODE_MIN_DB: f32 = -96.0;
const NODE_MAX_DB: f32 = 0.0;
const NODE_STEP_DB: f32 = 1.0 / 256.0;
/// Event context for this tool's own changes.
const CONTEXT: GUID = GUID::from_u128(0x6b1f0d3c_5a4e_4c61_9f0e_2d7a51c8e4a1);

#[derive(Clone, Copy, Debug)]
pub struct Note {
    pub context: GUID,
    pub muted: bool,
    pub level: f32,
}

#[implement(IAudioEndpointVolumeCallback)]
struct Callback {
    tx: Mutex<Sender<Note>>,
}

impl IAudioEndpointVolumeCallback_Impl for Callback_Impl {
    fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        if data.is_null() {
            return Ok(());
        }
        let d = unsafe { &*data };
        let note = Note {
            context: d.guidEventContext,
            muted: d.bMuted.as_bool(),
            level: d.fMasterVolume,
        };
        if let Ok(tx) = self.tx.lock() {
            let _ = tx.send(note);
        }
        Ok(())
    }
}

/// Waits for a notification matching `want`, dropping others.
fn wait_note(rx: &Receiver<Note>, ms: u64, want: impl Fn(&Note) -> bool) -> Option<Note> {
    let deadline = Instant::now() + Duration::from_millis(ms);
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        match rx.recv_timeout(left) {
            Ok(n) if want(&n) => return Some(n),
            Ok(_) => continue,
            Err(_) => return None,
        }
    }
}

fn drain(rx: &Receiver<Note>) {
    while rx.try_recv().is_ok() {}
}

fn check(name: &str, ok: bool, detail: String, failures: &mut u32) {
    println!("{} {name}: {detail}", if ok { "ok  " } else { "FAIL" });
    if !ok {
        *failures += 1;
    }
}

/// Waits for the endpoint to be active (the jack follows the owner).
fn active_endpoint(name: &str) -> AnyResult<Endpoint> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let e = audio::find_endpoint(name)?;
        if e.state == DEVICE_STATE_ACTIVE.0 {
            return Ok(e);
        }
        if Instant::now() > deadline {
            return Err(format!("{name:?} is {}", audio::state_name(e.state)).into());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn endpoint_volume(e: &Endpoint) -> AnyResult<IAudioEndpointVolume> {
    Ok(unsafe { e.device.Activate(CLSCTX_ALL, None)? })
}

/// The driver's node level (dB) and mute for one endpoint.
fn node(control: &Control, index: usize) -> AnyResult<(f32, u32)> {
    let s = control.get_state()?;
    let e = &s.endpoints[index];
    Ok((e.volume_level as f32 / 65536.0, e.mute))
}

/// set-volume: set the level and optionally mute, without attaching.
pub fn set_volume(device: &str, level: Option<f32>, mute: Option<bool>) -> AnyResult<i32> {
    audio::com_init()?;
    let endpoint = active_endpoint(device)?;
    let volume = endpoint_volume(&endpoint)?;
    unsafe {
        if let Some(level) = level {
            volume.SetMasterVolumeLevelScalar(level, &CONTEXT)?;
        }
        if let Some(mute) = mute {
            volume.SetMute(mute, &CONTEXT)?;
        }
        println!(
            "{}: scalar {:.4} ({:.3} dB), mute {}",
            endpoint.name,
            volume.GetMasterVolumeLevelScalar()?,
            volume.GetMasterVolumeLevel()?,
            volume.GetMute()?.as_bool()
        );
    }
    Ok(0)
}

pub struct VolumeOptions<'a> {
    pub device: &'a str,
    /// The endpoint's index in GET_STATE.
    pub index: usize,
    /// Also test the media keys (needs the interactive desktop).
    pub keys: bool,
}

/// volume: attach, then check the nodes, notifications and round trips.
pub fn volume(opts: &VolumeOptions) -> AnyResult<i32> {
    audio::com_init()?;
    let mut failures = 0u32;

    let control = Control::open()?;
    let event = Event::new()?;
    control.attach(&event)?;
    let endpoint = active_endpoint(opts.device)?;
    let volume = endpoint_volume(&endpoint)?;
    println!("volume: {} (endpoint {})", endpoint.name, opts.index);

    let (tx, rx) = channel();
    let callback: IAudioEndpointVolumeCallback = Callback { tx: Mutex::new(tx) }.into();
    unsafe { volume.RegisterControlChangeNotify(&callback)? };

    let (orig_level, orig_mute) = unsafe {
        (
            volume.GetMasterVolumeLevelScalar()?,
            volume.GetMute()?.as_bool(),
        )
    };

    let result = run_checks(&control, &volume, &rx, opts, &mut failures);

    unsafe {
        let _ = volume.SetMasterVolumeLevelScalar(orig_level, &CONTEXT);
        let _ = volume.SetMute(orig_mute, &CONTEXT);
        let _ = volume.UnregisterControlChangeNotify(&callback);
    }
    if let Err(e) = result {
        println!("FAIL {e}");
        failures += 1;
    }
    println!(
        "volume: {}",
        if failures == 0 {
            "PASS".to_string()
        } else {
            format!("{failures} failure(s)")
        }
    );
    Ok(if failures == 0 { 0 } else { 1 })
}

fn run_checks(
    control: &Control,
    volume: &IAudioEndpointVolume,
    rx: &Receiver<Note>,
    opts: &VolumeOptions,
    failures: &mut u32,
) -> AnyResult<()> {
    let index = opts.index;
    unsafe {
        let hw = volume.QueryHardwareSupport()?;
        check(
            "hardware volume and mute",
            hw & (HW_VOLUME | HW_MUTE) == HW_VOLUME | HW_MUTE,
            format!("support 0x{hw:x}"),
            failures,
        );
        let (mut min, mut max, mut inc) = (0f32, 0f32, 0f32);
        volume.GetVolumeRange(&mut min, &mut max, &mut inc)?;
        check(
            "range",
            min == NODE_MIN_DB && max == NODE_MAX_DB && (inc - NODE_STEP_DB).abs() < 1e-6,
            format!("{min} to {max} dB, step {inc} dB"),
            failures,
        );
        let channels = volume.GetChannelCount()?;
        check("channels", channels == 2, format!("{channels}"), failures);
        let (mut step, mut steps) = (0u32, 0u32);
        volume.GetVolumeStepInfo(&mut step, &mut steps)?;
        println!("     steps: {steps} (at {step})");

        // Start unmuted, away from the first test level.
        volume.SetMute(false, &CONTEXT)?;
        volume.SetMasterVolumeLevelScalar(0.2, &CONTEXT)?;
        std::thread::sleep(Duration::from_millis(200));
        drain(rx);

        // Scalar round trip: notification, read back, and the node level.
        for &x in &[0.5f32, 0.0, 1.0, 0.123, 0.75, 1.0 / 3.0, 0.9, 0.02] {
            volume.SetMasterVolumeLevelScalar(x, &CONTEXT)?;
            let note = wait_note(rx, 1000, |n| n.context == CONTEXT);
            let back = volume.GetMasterVolumeLevelScalar()?;
            let db = volume.GetMasterVolumeLevel()?;
            let (node_db, _) = node(control, index)?;
            check(
                &format!("scalar {x:.4}"),
                note.is_some_and(|n| (n.level - x).abs() < 1e-4)
                    && (back - x).abs() < 1e-4
                    && (node_db - db).abs() <= NODE_STEP_DB + 1e-4,
                format!(
                    "notified {}, read back {back:.6}, {db:.4} dB, node {node_db:.4} dB",
                    note.map_or("none".into(), |n| format!("{:.6}", n.level))
                ),
                failures,
            );
        }

        // dB set: the node gets the level on its step grid.
        volume.SetMasterVolumeLevel(-12.5, &CONTEXT)?;
        let note = wait_note(rx, 1000, |n| n.context == CONTEXT);
        let (node_db, _) = node(control, index)?;
        check(
            "level -12.5 dB",
            note.is_some() && (node_db + 12.5).abs() <= NODE_STEP_DB,
            format!("node {node_db:.4} dB"),
            failures,
        );

        // Mute.
        for &m in &[true, false] {
            volume.SetMute(m, &CONTEXT)?;
            let note = wait_note(rx, 1000, |n| n.context == CONTEXT && n.muted == m);
            let (_, node_mute) = node(control, index)?;
            check(
                &format!("mute {m}"),
                note.is_some() && volume.GetMute()?.as_bool() == m && (node_mute != 0) == m,
                format!("notified {}, node mute {node_mute}", note.is_some()),
                failures,
            );
        }

        // Steps (the same path as the shell's volume flyout).
        volume.SetMasterVolumeLevelScalar(0.5, &CONTEXT)?;
        wait_note(rx, 1000, |n| n.context == CONTEXT);
        volume.VolumeStepUp(&CONTEXT)?;
        let up = wait_note(rx, 1000, |n| n.context == CONTEXT);
        let (up_db, _) = node(control, index)?;
        volume.VolumeStepDown(&CONTEXT)?;
        let down = wait_note(rx, 1000, |n| n.context == CONTEXT);
        let (down_db, _) = node(control, index)?;
        check(
            "step up and down",
            up.is_some_and(|n| n.level > 0.5)
                && down.is_some_and(|n| (n.level - 0.5).abs() < 0.01)
                && up_db > down_db,
            format!(
                "up {} ({up_db:.3} dB), down {} ({down_db:.3} dB)",
                up.map_or("none".into(), |n| format!("{:.4}", n.level)),
                down.map_or("none".into(), |n| format!("{:.4}", n.level)),
            ),
            failures,
        );
    }

    if opts.keys {
        media_keys(control, volume, rx, opts, failures)?;
    }
    Ok(())
}

fn default_id(enumerator: &IMMDeviceEnumerator, role: ERole) -> Option<String> {
    unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, role).ok()?;
        let id = device.GetId().ok()?;
        let s = id.to_string().ok();
        CoTaskMemFree(Some(id.0 as *const _));
        s
    }
}

fn press(key: VIRTUAL_KEY) -> AnyResult<()> {
    let input = |flags| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let inputs = [input(Default::default()), input(KEYEVENTF_KEYUP)];
    let sent = unsafe { SendInput(&inputs, size_of::<INPUT>() as i32) };
    if sent != inputs.len() as u32 {
        return Err(format!(
            "SendInput sent {sent} of {} (not on the interactive desktop?)",
            inputs.len()
        )
        .into());
    }
    Ok(())
}

/// Makes the endpoint the default for every role, presses the volume keys,
/// and restores the previous defaults.
fn media_keys(
    control: &Control,
    volume: &IAudioEndpointVolume,
    rx: &Receiver<Note>,
    opts: &VolumeOptions,
    failures: &mut u32,
) -> AnyResult<()> {
    let endpoint = audio::find_endpoint(opts.device)?;
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let roles = [eConsole, eMultimedia, eCommunications];
    let previous: Vec<Option<String>> = roles.iter().map(|&r| default_id(&enumerator, r)).collect();
    for &role in &roles {
        audio::set_default_endpoint(&endpoint.id, role)?;
    }
    std::thread::sleep(Duration::from_millis(500));

    let result = (|| -> AnyResult<()> {
        unsafe {
            volume.SetMute(false, &CONTEXT)?;
            volume.SetMasterVolumeLevelScalar(0.5, &CONTEXT)?;
        }
        std::thread::sleep(Duration::from_millis(200));
        drain(rx);
        let others = |n: &Note| n.context != CONTEXT;

        press(VK_VOLUME_UP)?;
        let up = wait_note(rx, 2000, others);
        let (up_db, _) = node(control, opts.index)?;
        press(VK_VOLUME_DOWN)?;
        let down = wait_note(rx, 2000, others);
        let (down_db, _) = node(control, opts.index)?;
        check(
            "volume keys",
            up.is_some_and(|n| n.level > 0.5)
                && down.is_some_and(|n| (n.level - 0.5).abs() < 0.01)
                && up_db > down_db,
            format!(
                "up {} ({up_db:.3} dB), down {} ({down_db:.3} dB)",
                up.map_or("none".into(), |n| format!("{:.4}", n.level)),
                down.map_or("none".into(), |n| format!("{:.4}", n.level)),
            ),
            failures,
        );
        for m in [true, false] {
            press(VK_VOLUME_MUTE)?;
            let note = wait_note(rx, 2000, |n| others(n) && n.muted == m);
            let (_, node_mute) = node(control, opts.index)?;
            check(
                &format!("mute key ({})", if m { "on" } else { "off" }),
                note.is_some() && (node_mute != 0) == m,
                format!("notified {}, node mute {node_mute}", note.is_some()),
                failures,
            );
        }
        Ok(())
    })();

    for (&role, id) in roles.iter().zip(&previous) {
        if let Some(id) = id {
            let _ = audio::set_default_endpoint(id, role);
        }
    }
    println!(
        "     default endpoints restored ({})",
        if previous.iter().all(Option::is_some) {
            "all roles"
        } else {
            "some roles had none"
        }
    );
    result
}

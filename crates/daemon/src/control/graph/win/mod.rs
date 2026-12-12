//! The COM side of the Windows session watcher: render endpoints and
//! their sessions (`IMMDeviceEnumerator`, `IAudioSessionManager2`), the
//! default endpoint and per-app endpoints (`policy`), and the change
//! notifications that wake the watcher.
//!
//! Everything here lives on the watcher thread, in the multithreaded
//! apartment. The callbacks run on Windows' own threads and only wake the
//! watcher, which then looks again from its own thread.

mod policy;

use crate::control::sessions::{
    Defaults, EndpointInfo, MixFormat, Role, SessionBackend, SessionInfo, Wake,
};
use audivane_io_wasapi::ComApartment;
use policy::{IAudioPolicyConfigFactory, IPolicyConfig};
use std::collections::HashMap;
use windows::Win32::Foundation::{CloseHandle, HANDLE, PROPERTYKEY, S_OK};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    AUDIO_VOLUME_NOTIFICATION_DATA, AudioSessionDisconnectReason, AudioSessionState,
    AudioSessionStateActive, AudioSessionStateExpired, DEVICE_STATE, DEVICE_STATE_ACTIVE,
    EDataFlow, ERole, IAudioClient, IAudioSessionControl, IAudioSessionControl2,
    IAudioSessionEvents, IAudioSessionEvents_Impl, IAudioSessionManager2,
    IAudioSessionNotification, IAudioSessionNotification_Impl, IMMDevice, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, ISimpleAudioVolume, MMDeviceEnumerator,
    WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eConsole, eMultimedia, eRender,
};
use windows::Win32::Storage::Packaging::Appx::{GetApplicationUserModelId, GetPackageFamilyName};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::core::{BOOL, GUID, PCWSTR, PWSTR, Ref, implement};

/// Marks the session volume writes made here, so their echo is known.
const EVENT_CONTEXT: GUID = GUID::from_u128(0x6d2b7d0e_5a54_4a8b_9b44_a7d1e0c3f001);

/// Format tags and the float subformat (`mmreg.h`, `ksmedia.h`).
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

/// `GetExitCodeProcess` for a process that is still running.
const STILL_ACTIVE: u32 = 259;

fn win_role(role: Role) -> ERole {
    match role {
        Role::Console => eConsole,
        Role::Multimedia => eMultimedia,
    }
}

/// Wakes the watcher on device changes.
#[implement(IMMNotificationClient)]
struct DeviceEvents {
    wake: Wake,
}

impl IMMNotificationClient_Impl for DeviceEvents_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.wake.wake();
        Ok(())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.wake.wake();
        Ok(())
    }
    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows::core::Result<()> {
        self.wake.wake();
        Ok(())
    }
    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        _: ERole,
        _: &PCWSTR,
    ) -> windows::core::Result<()> {
        if flow == eRender {
            self.wake.wake();
        }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows::core::Result<()> {
        // Frequent and rarely relevant (a renamed endpoint shows on the
        // next full look).
        Ok(())
    }
}

/// Wakes the watcher when a session appears on an endpoint.
#[implement(IAudioSessionNotification)]
struct NewSessions {
    wake: Wake,
}

impl IAudioSessionNotification_Impl for NewSessions_Impl {
    fn OnSessionCreated(&self, _: Ref<IAudioSessionControl>) -> windows::core::Result<()> {
        self.wake.wake();
        Ok(())
    }
}

/// Wakes the watcher when a session changes.
#[implement(IAudioSessionEvents)]
struct SessionEvents {
    wake: Wake,
}

impl IAudioSessionEvents_Impl for SessionEvents_Impl {
    fn OnDisplayNameChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        self.wake.wake();
        Ok(())
    }
    fn OnIconPathChanged(&self, _: &PCWSTR, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnSimpleVolumeChanged(&self, _: f32, _: BOOL, _: *const GUID) -> windows::core::Result<()> {
        self.wake.wake();
        Ok(())
    }
    fn OnChannelVolumeChanged(
        &self,
        _: u32,
        _: *const f32,
        _: u32,
        _: *const GUID,
    ) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnGroupingParamChanged(&self, _: *const GUID, _: *const GUID) -> windows::core::Result<()> {
        Ok(())
    }
    fn OnStateChanged(&self, _: AudioSessionState) -> windows::core::Result<()> {
        self.wake.wake();
        Ok(())
    }
    fn OnSessionDisconnected(&self, _: AudioSessionDisconnectReason) -> windows::core::Result<()> {
        self.wake.wake();
        Ok(())
    }
}

/// Wakes the watcher when an endpoint's volume or mute changes.
#[implement(IAudioEndpointVolumeCallback)]
struct VolumeEvents {
    wake: Wake,
}

impl IAudioEndpointVolumeCallback_Impl for VolumeEvents_Impl {
    fn OnNotify(&self, _: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        self.wake.wake();
        Ok(())
    }
}

/// An endpoint being watched: its session manager and volume, with their
/// notifications registered.
struct Watched {
    info: EndpointInfo,
    manager: Option<(IAudioSessionManager2, IAudioSessionNotification)>,
    volume: Option<(IAudioEndpointVolume, IAudioEndpointVolumeCallback)>,
}

impl Drop for Watched {
    fn drop(&mut self) {
        // SAFETY: unregistering what was registered, from the watcher
        // thread (never from a callback).
        unsafe {
            if let Some((manager, sink)) = &self.manager {
                let _ = manager.UnregisterSessionNotification(sink);
            }
            if let Some((volume, sink)) = &self.volume {
                let _ = volume.UnregisterControlChangeNotify(sink);
            }
        }
    }
}

/// A session being watched, with its events registered.
struct Tracked {
    control: IAudioSessionControl2,
    simple: Option<ISimpleAudioVolume>,
    events: IAudioSessionEvents,
}

impl Drop for Tracked {
    fn drop(&mut self) {
        // SAFETY: as for `Watched`.
        unsafe {
            let _ = self
                .control
                .UnregisterAudioSessionNotification(&self.events);
        }
    }
}

pub struct ComBackend {
    wake: Wake,
    enumerator: IMMDeviceEnumerator,
    devices: IMMNotificationClient,
    watched: HashMap<String, Watched>,
    tracked: HashMap<String, Tracked>,
    policy: Result<IPolicyConfig, String>,
    factory: Result<IAudioPolicyConfigFactory, String>,
    // Last: the apartment is left after every interface is released.
    _com: ComApartment,
}

impl ComBackend {
    pub fn new(wake: Wake) -> anyhow::Result<Self> {
        let com = ComApartment::mta()
            .map_err(|e| anyhow::anyhow!("cannot join the COM apartment: {e}"))?;
        // SAFETY: COM calls on a thread in the MTA.
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|e| anyhow::anyhow!("cannot reach the Windows audio service: {e}"))?;
        let devices: IMMNotificationClient = DeviceEvents { wake: wake.clone() }.into();
        // SAFETY: as above; unregistered in Drop.
        unsafe { enumerator.RegisterEndpointNotificationCallback(&devices) }
            .map_err(|e| anyhow::anyhow!("cannot watch audio devices: {e}"))?;
        let policy = IPolicyConfig::create()
            .map_err(|e| format!("the default output interface is missing ({e})"));
        let factory = IAudioPolicyConfigFactory::create()
            .map_err(|e| format!("the per-app output interface is missing ({e})"));
        if let Err(reason) = &policy {
            log::warn!("system-wide routing unavailable: {reason}");
        }
        if let Err(reason) = &factory {
            log::warn!("per-app routing unavailable: {reason}");
        }
        Ok(Self {
            wake,
            enumerator,
            devices,
            watched: HashMap::new(),
            tracked: HashMap::new(),
            policy,
            factory,
            _com: com,
        })
    }

    fn read_shared_format(&self, device: &IMMDevice, id: &str) -> Result<MixFormat, String> {
        let mut mix = read_mix(device)?;
        if let Ok(policy) = &self.policy
            && let Ok(format) = policy.device_format(id)
            && !format.is_null()
        {
            // SAFETY: PolicyConfig returned a CoTaskMemAlloc format. Its
            // encoding can reveal a Settings override at the same rate.
            unsafe {
                let (_, _, encoding) = describe_format(format);
                CoTaskMemFree(Some(format.cast()));
                mix.format = encoding;
            }
        }
        Ok(mix)
    }

    /// Start watching an endpoint: its session manager and volume, with
    /// their notifications, and its shared format.
    fn watch(&self, device: &IMMDevice, id: &str) -> Watched {
        let mut info = EndpointInfo {
            id: id.to_string(),
            audivane: audivane_io_wasapi::audivane_sink(device),
            name: friendly_name(device).unwrap_or_else(|| id.to_string()),
            ..EndpointInfo::default()
        };
        if info.audivane.is_none() {
            update_mix(&mut info, read_mix(device).unwrap_or_default());
        }
        // SAFETY: as above; registrations are undone in `Watched::drop`.
        let manager = unsafe {
            device
                .Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)
                .ok()
                .and_then(|manager| {
                    // Session notifications only start after one
                    // enumeration.
                    let _ = manager.GetSessionEnumerator();
                    let sink: IAudioSessionNotification = NewSessions {
                        wake: self.wake.clone(),
                    }
                    .into();
                    manager
                        .RegisterSessionNotification(&sink)
                        .ok()
                        .map(|()| (manager, sink))
                })
        };
        // SAFETY: as above.
        let volume = unsafe {
            device
                .Activate::<IAudioEndpointVolume>(CLSCTX_ALL, None)
                .ok()
                .and_then(|volume| {
                    let sink: IAudioEndpointVolumeCallback = VolumeEvents {
                        wake: self.wake.clone(),
                    }
                    .into();
                    volume
                        .RegisterControlChangeNotify(&sink)
                        .ok()
                        .map(|()| (volume, sink))
                })
        };
        if manager.is_none() {
            log::warn!("cannot watch the sessions of {}", info.name);
        }
        Watched {
            info,
            manager,
            volume,
        }
    }

    fn device_id(device: &IMMDevice) -> Option<String> {
        // SAFETY: the id string is copied, then freed.
        unsafe { device.GetId().ok().map(|p| take_pwstr(p)) }
    }

    fn default_of(&self, role: ERole) -> Option<String> {
        // SAFETY: COM call on the watcher thread.
        let device = unsafe { self.enumerator.GetDefaultAudioEndpoint(eRender, role) }.ok()?;
        Self::device_id(&device)
    }

    /// One session as the watcher sees it; `None` when it is expired, or
    /// its process is gone.
    fn read_session(
        &mut self,
        control: IAudioSessionControl,
        endpoint: &str,
    ) -> Option<SessionInfo> {
        let control: IAudioSessionControl2 = windows::core::Interface::cast(&control).ok()?;
        // SAFETY: COM calls on the watcher thread; strings are copied and
        // freed.
        unsafe {
            let state = control.GetState().ok()?;
            if state == AudioSessionStateExpired {
                return None;
            }
            let key = take_pwstr(control.GetSessionInstanceIdentifier().ok()?);
            let pid = control.GetProcessId().unwrap_or(0);
            let system = control.IsSystemSoundsSession() == S_OK;
            let (process, app_id, package_family) = if pid != 0 && !system {
                match process_image(pid) {
                    Process::Gone => return None,
                    Process::Running {
                        exe,
                        app_id,
                        package_family,
                    } => (exe, app_id, package_family),
                }
            } else {
                (None, None, None)
            };
            let display_name = control
                .GetDisplayName()
                .ok()
                .map(|p| take_pwstr(p))
                .filter(|n| !n.is_empty());
            let simple: Option<ISimpleAudioVolume> = windows::core::Interface::cast(&control).ok();
            let (volume, muted) = match &simple {
                Some(s) => (
                    s.GetMasterVolume().ok(),
                    s.GetMute().map(|m| m.as_bool()).unwrap_or(false),
                ),
                None => (None, false),
            };
            if !self.tracked.contains_key(&key) {
                let events: IAudioSessionEvents = SessionEvents {
                    wake: self.wake.clone(),
                }
                .into();
                if control.RegisterAudioSessionNotification(&events).is_ok() {
                    self.tracked.insert(
                        key.clone(),
                        Tracked {
                            control: control.clone(),
                            simple: simple.clone(),
                            events,
                        },
                    );
                }
            }
            Some(SessionInfo {
                key,
                endpoint: endpoint.to_string(),
                pid,
                exe: process,
                app_id,
                package_family,
                display_name,
                active: state == AudioSessionStateActive,
                volume,
                muted,
                system,
            })
        }
    }
}

impl Drop for ComBackend {
    fn drop(&mut self) {
        self.tracked.clear();
        self.watched.clear();
        // SAFETY: unregistering what `new` registered, on the same thread.
        unsafe {
            let _ = self
                .enumerator
                .UnregisterEndpointNotificationCallback(&self.devices);
        }
    }
}

impl SessionBackend for ComBackend {
    fn endpoints(&mut self) -> Vec<EndpointInfo> {
        // SAFETY: COM calls on the watcher thread.
        let devices: Vec<(IMMDevice, String)> = unsafe {
            let Ok(collection) = self
                .enumerator
                .EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)
            else {
                log::warn!("cannot list the audio outputs");
                return Vec::new();
            };
            let count = collection.GetCount().unwrap_or(0);
            (0..count)
                .filter_map(|i| collection.Item(i).ok())
                .filter_map(|d| Self::device_id(&d).map(|id| (d, id)))
                .collect()
        };
        self.watched
            .retain(|id, _| devices.iter().any(|(_, d)| d == id));
        let mut out = Vec::with_capacity(devices.len());
        for (device, id) in devices {
            if !self.watched.contains_key(&id) {
                let watched = self.watch(&device, &id);
                self.watched.insert(id.clone(), watched);
            }
            let Some(watched) = self.watched.get(&id) else {
                continue;
            };
            let mut info = watched.info.clone();
            if info.audivane.is_some() {
                update_mix(
                    &mut info,
                    self.read_shared_format(&device, &id).unwrap_or_default(),
                );
            }
            if let Some((volume, _)) = &watched.volume {
                // SAFETY: COM calls on the watcher thread.
                unsafe {
                    info.volume = volume
                        .GetMasterVolumeLevel()
                        .ok()
                        .map(|db| 10.0_f64.powf(f64::from(db) / 20.0));
                    info.muted = volume.GetMute().map(|m| m.as_bool()).unwrap_or(false);
                }
            }
            out.push(info);
        }
        out
    }

    fn set_shared_format(&mut self, id: &str, rate: u32) -> Result<MixFormat, String> {
        let format = WAVEFORMATEXTENSIBLE {
            Format: WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_EXTENSIBLE,
                nChannels: 2,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 22,
            },
            Samples: windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE_0 {
                wValidBitsPerSample: 32,
            },
            dwChannelMask: 3,
            SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
        };
        let policy = self.policy.as_ref().map_err(Clone::clone)?;
        policy
            .set_device_format(id, &format)
            .map_err(|err| format!("Windows could not set the shared format ({err})."))?;
        // SAFETY: the endpoint id lives across the COM call on this thread.
        let endpoint = windows::core::HSTRING::from(id);
        let device = unsafe { self.enumerator.GetDevice(PCWSTR(endpoint.as_ptr())) }
            .map_err(|err| format!("The endpoint is unavailable for readback ({err})."))?;
        self.read_shared_format(&device, id)
    }

    fn sessions(&mut self) -> Vec<SessionInfo> {
        let managers: Vec<(String, IAudioSessionManager2)> = self
            .watched
            .iter()
            .filter_map(|(id, w)| w.manager.as_ref().map(|(m, _)| (id.clone(), m.clone())))
            .collect();
        let mut out = Vec::new();
        for (endpoint, manager) in managers {
            // SAFETY: COM calls on the watcher thread.
            let controls: Vec<IAudioSessionControl> = unsafe {
                let Ok(list) = manager.GetSessionEnumerator() else {
                    continue;
                };
                let count = list.GetCount().unwrap_or(0);
                (0..count).filter_map(|i| list.GetSession(i).ok()).collect()
            };
            for control in controls {
                if let Some(session) = self.read_session(control, &endpoint) {
                    out.push(session);
                }
            }
        }
        self.tracked
            .retain(|key, _| out.iter().any(|s| &s.key == key));
        out
    }

    fn defaults(&mut self) -> Defaults {
        Defaults {
            console: self.default_of(eConsole),
            multimedia: self.default_of(eMultimedia),
        }
    }

    fn default_routing(&self) -> Result<(), String> {
        self.policy.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    fn set_default(&mut self, role: Role, endpoint: &str) -> Result<(), String> {
        let policy = self.policy.as_ref().map_err(Clone::clone)?;
        policy
            .set_default_endpoint(endpoint, win_role(role))
            .map_err(|e| e.to_string())
    }

    fn app_routing(&self) -> Result<(), String> {
        self.factory.as_ref().map(|_| ()).map_err(Clone::clone)
    }

    fn app_endpoint(&mut self, pid: u32, role: Role) -> Result<Option<String>, String> {
        let factory = self.factory.as_ref().map_err(Clone::clone)?;
        factory
            .persisted(pid, win_role(role))
            .map_err(|e| e.to_string())
    }

    fn set_app_endpoint(
        &mut self,
        pid: u32,
        role: Role,
        endpoint: Option<&str>,
    ) -> Result<(), String> {
        let factory = self.factory.as_ref().map_err(Clone::clone)?;
        factory
            .set_persisted(pid, win_role(role), endpoint)
            .map_err(|e| e.to_string())
    }

    fn set_session_volume(
        &mut self,
        key: &str,
        level: Option<f32>,
        muted: Option<bool>,
    ) -> Result<(), String> {
        let simple = self
            .tracked
            .get(key)
            .and_then(|t| t.simple.clone())
            .ok_or_else(|| "the session has no volume control".to_string())?;
        // SAFETY: COM calls on the watcher thread.
        unsafe {
            if let Some(level) = level {
                simple
                    .SetMasterVolume(level.clamp(0.0, 1.0), &EVENT_CONTEXT)
                    .map_err(|e| e.to_string())?;
            }
            if let Some(muted) = muted {
                simple
                    .SetMute(muted, &EVENT_CONTEXT)
                    .map_err(|e| e.to_string())?;
            }
        }
        Ok(())
    }
}

/// Copy a COM-allocated wide string and free it.
///
/// # Safety
/// `p` is null or a string allocated with `CoTaskMemAlloc`.
unsafe fn take_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: per the contract above.
    unsafe {
        let s = p.to_string().unwrap_or_default();
        CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn friendly_name(device: &IMMDevice) -> Option<String> {
    use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
    use windows::Win32::System::Com::STGM_READ;
    use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
    // SAFETY: COM calls on the watcher thread; the string is freed after
    // it is copied.
    unsafe {
        let store = device.OpenPropertyStore(STGM_READ).ok()?;
        let value = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let text = PropVariantToStringAlloc(&value).ok()?;
        Some(take_pwstr(text)).filter(|s| !s.is_empty())
    }
}

fn update_mix(info: &mut EndpointInfo, mix: MixFormat) {
    info.channels = mix.channels;
    info.rate = mix.rate;
    info.format = mix.format;
}

fn read_mix(device: &IMMDevice) -> Result<MixFormat, String> {
    // SAFETY: COM calls on the watcher thread. GetMixFormat returns a
    // CoTaskMemAlloc buffer that belongs to the caller.
    unsafe {
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|err| format!("Could not open the endpoint for format readback ({err})."))?;
        let format = client
            .GetMixFormat()
            .map_err(|err| format!("Could not read the Windows shared format ({err})."))?;
        if format.is_null() {
            return Err("Windows returned an empty shared format.".into());
        }
        let (channels, rate, name) = describe_format(format);
        CoTaskMemFree(Some(format.cast()));
        Ok(MixFormat {
            rate: Some(rate),
            channels: Some(channels),
            format: name,
        })
    }
}

/// Channels, rate and the format name of a mix format.
///
/// # Safety
/// `format` points at a valid `WAVEFORMATEX` (extended when its tag says
/// so).
unsafe fn describe_format(format: *const WAVEFORMATEX) -> (u32, u32, Option<String>) {
    // SAFETY: per the contract above.
    unsafe {
        let f = std::ptr::read_unaligned(format);
        let tag = f.wFormatTag;
        let float = if tag == WAVE_FORMAT_EXTENSIBLE {
            let ext = std::ptr::read_unaligned(format.cast::<WAVEFORMATEXTENSIBLE>());
            let sub = ext.SubFormat;
            sub == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        } else {
            tag == WAVE_FORMAT_IEEE_FLOAT
        };
        let name = match (float, f.wBitsPerSample) {
            (true, 32) => Some("F32LE".to_string()),
            (true, 64) => Some("F64LE".to_string()),
            (false, 16) => Some("S16LE".to_string()),
            (false, 24) => Some("S24_3LE".to_string()),
            (false, 32) => Some("S32LE".to_string()),
            _ => None,
        };
        (u32::from(f.nChannels), f.nSamplesPerSec, name)
    }
}

enum Process {
    /// Running; its executable's path when it could be read.
    Running {
        exe: Option<String>,
        app_id: Option<String>,
        package_family: Option<String>,
    },
    Gone,
}

/// Whether process `pid` still runs, and its executable.
fn process_image(pid: u32) -> Process {
    // SAFETY: plain calls; the handle is closed below.
    unsafe {
        let handle: HANDLE = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            // No such process (or one we may not look at, which still
            // counts as running).
            Err(e) if e.code() == windows::Win32::Foundation::E_INVALIDARG => return Process::Gone,
            Err(_) => {
                return Process::Running {
                    exe: None,
                    app_id: None,
                    package_family: None,
                };
            }
        };
        let mut code = 0u32;
        let alive = GetExitCodeProcess(handle, &mut code).is_err() || code == STILL_ACTIVE;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let exe = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .ok()
        .map(|()| String::from_utf16_lossy(&buf[..len as usize]));
        let mut app = [0u16; 256];
        let mut len = app.len() as u32;
        let app_id = (GetApplicationUserModelId(handle, &mut len, Some(PWSTR(app.as_mut_ptr())))
            == windows::Win32::Foundation::ERROR_SUCCESS
            && len > 1)
            .then(|| String::from_utf16_lossy(&app[..len as usize - 1]));
        let mut len = app.len() as u32;
        let package_family =
            (GetPackageFamilyName(handle, &mut len, Some(PWSTR(app.as_mut_ptr())))
                == windows::Win32::Foundation::ERROR_SUCCESS
                && len > 1)
                .then(|| String::from_utf16_lossy(&app[..len as usize - 1]));
        let _ = CloseHandle(handle);
        if alive {
            Process::Running {
                exe,
                app_id,
                package_family,
            }
        } else {
            Process::Gone
        }
    }
}

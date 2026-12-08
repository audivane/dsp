//! The driver's volume nodes store the desktop's controls. Gain and mute
//! are applied by the engine through the normal guarded volume path.

use crate::driver::SinkVolumePort;
use audivane_io_core::sink_volume::{SinkVolumeRequest, SinkVolumeView};
use audivane_io_wasapi::{ComApartment, audivane_endpoint, endpoint_volume};
use audivane_protocol::ipc::{SinkChoice, VOLUME_MIN_DB};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Media::Audio::Endpoints::{
    IAudioEndpointVolume, IAudioEndpointVolumeCallback, IAudioEndpointVolumeCallback_Impl,
};
use windows::Win32::Media::Audio::{
    AUDIO_VOLUME_NOTIFICATION_DATA, ENDPOINT_HARDWARE_SUPPORT_MUTE,
    ENDPOINT_HARDWARE_SUPPORT_VOLUME,
};
use windows::core::{GUID, implement};

const CONTEXT: GUID = GUID::from_u128(0xba74a8ad_3925_4289_b075_7810601428ad);
const POLL: Duration = Duration::from_millis(500);
const EPS_DB: f32 = 0.01;

#[implement(IAudioEndpointVolumeCallback)]
struct VolumeEvents(Arc<AtomicBool>);

impl IAudioEndpointVolumeCallback_Impl for VolumeEvents_Impl {
    fn OnNotify(&self, data: *mut AUDIO_VOLUME_NOTIFICATION_DATA) -> windows::core::Result<()> {
        if !data.is_null() && unsafe { (*data).guidEventContext != CONTEXT } {
            self.0.store(true, Ordering::Release);
        }
        Ok(())
    }
}

struct Watch {
    id: String,
    sink: SinkChoice,
    volume: IAudioEndpointVolume,
    events: IAudioEndpointVolumeCallback,
    changed: Arc<AtomicBool>,
    minimum: f32,
    last: Option<(f32, bool)>,
}

impl Watch {
    fn open(id: String, sink: SinkChoice) -> Option<Self> {
        let volume = endpoint_volume(&id).ok()?;
        let supported = unsafe { volume.QueryHardwareSupport() }.ok()?;
        let required = ENDPOINT_HARDWARE_SUPPORT_VOLUME | ENDPOINT_HARDWARE_SUPPORT_MUTE;
        if supported & required != required {
            return None;
        }
        let (mut minimum, mut maximum, mut increment) = (0.0, 0.0, 0.0);
        unsafe { volume.GetVolumeRange(&mut minimum, &mut maximum, &mut increment) }.ok()?;
        let changed = Arc::new(AtomicBool::new(false));
        let events = VolumeEvents(Arc::clone(&changed)).into();
        unsafe { volume.RegisterControlChangeNotify(&events) }.ok()?;
        Some(Self {
            id,
            sink,
            volume,
            events,
            changed,
            minimum,
            last: None,
        })
    }

    fn read(&self) -> windows::core::Result<(f32, bool)> {
        unsafe {
            Ok((
                self.volume.GetMasterVolumeLevel()?,
                self.volume.GetMute()?.as_bool(),
            ))
        }
    }

    fn reflect(&mut self, view: SinkVolumeView) -> windows::core::Result<()> {
        let desired = ((view.volume_db - view.ceiling_db) as f32).clamp(self.minimum, 0.0);
        let (level, mute) = self.read()?;
        unsafe {
            if (level - desired).abs() > EPS_DB {
                self.volume.SetMasterVolumeLevel(desired, &CONTEXT)?;
            }
            if mute != view.muted {
                self.volume.SetMute(view.muted, &CONTEXT)?;
            }
        }
        self.last = Some(self.read()?);
        Ok(())
    }

    fn request(&mut self, ceiling: f64) -> windows::core::Result<Option<SinkVolumeRequest>> {
        let external = self.changed.swap(false, Ordering::AcqRel);
        if !external {
            return Ok(None);
        }
        let current = self.read()?;
        let Some(last) = self.last.replace(current) else {
            return Ok(None);
        };
        let (level, mute) = current;
        let changed = (last.0 - level).abs() > EPS_DB;
        let mute_changed = mute != last.1;
        Ok((changed || mute_changed).then_some(SinkVolumeRequest {
            sink: self.sink,
            volume_db: changed
                .then_some((ceiling + f64::from(level)).clamp(VOLUME_MIN_DB, ceiling)),
            balance_db: None,
            muted: mute_changed.then_some(mute),
        }))
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = unsafe { self.volume.UnregisterControlChangeNotify(&self.events) };
    }
}

pub(crate) struct EndpointVolume {
    port: SinkVolumePort,
    watch: [Option<Watch>; 2],
    last_scan: Option<Instant>,
    revision: Option<u64>,
    _com: Option<ComApartment>,
}

impl EndpointVolume {
    pub(crate) fn new(port: SinkVolumePort) -> Self {
        Self {
            port,
            watch: [None, None],
            last_scan: None,
            revision: None,
            _com: ComApartment::mta().ok(),
        }
    }

    pub(crate) fn poll(&mut self) {
        let Ok(view) = self.port.view.lock().map(|v| *v) else {
            return;
        };
        let (follow, view, revision) = view;
        if !follow || self._com.is_none() {
            self.watch = [None, None];
            self.last_scan = None;
            self.revision = None;
            return;
        }
        let scan = self.last_scan.is_none_or(|at| at.elapsed() >= POLL);
        if scan {
            self.last_scan = Some(Instant::now());
        }
        for (slot, sink) in self
            .watch
            .iter_mut()
            .zip([SinkChoice::Dsp, SinkChoice::Direct])
        {
            if scan {
                let endpoint = audivane_endpoint(sink).ok();
                if slot.as_ref().map(|w| w.id.as_str()) != endpoint.as_ref().map(|e| e.id.as_str())
                {
                    *slot = endpoint.and_then(|e| Watch::open(e.id, sink));
                }
            }
            let Some(watch) = slot.as_mut() else { continue };
            if self.revision != Some(revision) || watch.last.is_none() {
                if watch.reflect(view).is_err() {
                    *slot = None;
                }
            } else {
                match watch.request(view.ceiling_db) {
                    Ok(Some(request)) => {
                        if let Ok(tx) = self.port.requests.lock()
                            && let Some(tx) = tx.as_ref()
                        {
                            let _ = tx.send(request);
                        }
                    }
                    Ok(None) => {}
                    Err(_) => *slot = None,
                }
            }
        }
        self.revision = Some(revision);
    }
}

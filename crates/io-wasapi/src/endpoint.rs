//! Active render endpoints and their identity.
//!
//! The config stores the endpoint id (`{0.0.0.00000000}.{guid}`): Windows
//! keeps it across reboots, driver updates and replugging into the same
//! port. The friendly name ("Speakers (USB DAC)") is what the UI shows,
//! and the fallback when the id is gone (the same DAC on another USB port
//! can get a new endpoint id), as long as exactly one active endpoint has
//! that name.

use audivane_protocol::ipc::SinkChoice;
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    HDEVINFO, SP_DEVICE_INTERFACE_DATA, SP_DEVINFO_DATA, SPDRP_HARDWAREID,
    SetupDiCreateDeviceInfoList, SetupDiDestroyDeviceInfoList, SetupDiGetDeviceInterfaceDetailW,
    SetupDiGetDeviceRegistryPropertyW, SetupDiOpenDeviceInterfaceW,
};
use windows::Win32::Devices::FunctionDiscovery::{
    PKEY_Device_DeviceDesc, PKEY_Device_FriendlyName, PKEY_DeviceInterface_FriendlyName,
};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, IMMDevice, IMMDeviceEnumerator, IMMEndpoint, MMDeviceEnumerator, eConsole,
    eRender,
};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, STGM_READ};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{GUID, HSTRING, Interface};

use crate::com::{ComApartment, os, take_pwstr};
use crate::error::{Result, WasapiError};

/// One active render endpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    /// The endpoint id: stable, opaque, what the config stores.
    pub id: String,
    /// "Speakers (USB DAC)": what Windows and the UI show.
    pub name: String,
    /// The adapter ("USB DAC"), when the driver names it.
    pub adapter: Option<String>,
    /// The endpoint's own description ("Speakers"), when set.
    pub description: Option<String>,
    /// The Audivane circuit, when this is one of its KS filter interfaces.
    pub audivane: Option<SinkChoice>,
    /// The default console render endpoint.
    pub default: bool,
}

/// What the config remembers about an output: the id, and the name for
/// display and as a fallback.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointIdentity {
    pub id: String,
    pub name: String,
}

impl From<&Endpoint> for EndpointIdentity {
    fn from(e: &Endpoint) -> Self {
        Self {
            id: e.id.clone(),
            name: e.name.clone(),
        }
    }
}

pub(crate) fn enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: COM is initialized on this thread by the caller's apartment.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .map_err(|e| os("CoCreateInstance(MMDeviceEnumerator)", &e))
}

/// Every active render endpoint, in Windows' order.
pub fn list_endpoints() -> Result<Vec<Endpoint>> {
    let _com = ComApartment::mta_or_current()?;
    let en = enumerator()?;
    let default_id = unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }
        .ok()
        .and_then(|d| device_id(&d).ok());
    // SAFETY: plain COM calls on live interfaces.
    let coll = unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }
        .map_err(|e| os("EnumAudioEndpoints", &e))?;
    let n = unsafe { coll.GetCount() }.map_err(|e| os("IMMDeviceCollection::GetCount", &e))?;
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let Ok(dev) = (unsafe { coll.Item(i) }) else {
            continue;
        };
        let Ok(mut ep) = describe(&dev) else {
            continue;
        };
        ep.default = default_id.as_deref() == Some(ep.id.as_str());
        out.push(ep);
    }
    Ok(out)
}

/// The default console render endpoint.
pub fn default_endpoint() -> Result<Endpoint> {
    let _com = ComApartment::mta_or_current()?;
    let en = enumerator()?;
    let dev = unsafe { en.GetDefaultAudioEndpoint(eRender, eConsole) }
        .map_err(|e| os("GetDefaultAudioEndpoint", &e))?;
    let mut ep = describe(&dev)?;
    ep.default = true;
    Ok(ep)
}

/// The active endpoint `device` names: an endpoint id, or else a friendly
/// name that exactly one active endpoint has.
pub fn resolve(device: &str) -> Result<Endpoint> {
    let all = list_endpoints()?;
    if let Some(e) = all.iter().find(|e| e.id.eq_ignore_ascii_case(device)) {
        return Ok(e.clone());
    }
    // Never fall through to a friendly name that happens to equal
    // the stored ID of a disconnected device.
    if device.starts_with("{0.0.0.") && device.contains("}.{") {
        return Err(WasapiError::NotFound(device.to_string()));
    }
    let mut named = all.iter().filter(|e| e.name == device);
    match (named.next(), named.next()) {
        (Some(e), None) => Ok(e.clone()),
        (Some(_), Some(_)) => Err(WasapiError::Ambiguous(device.to_string())),
        _ => Err(WasapiError::NotFound(device.to_string())),
    }
}

/// [`resolve`] for a remembered identity: the id, else the name.
pub fn resolve_output(device: &str) -> Result<Endpoint> {
    let endpoint = resolve(device)?;
    if endpoint.audivane.is_some() {
        return Err(WasapiError::Unsupported {
            device: endpoint.name,
            rejected: "an Audivane input endpoint".into(),
            supported: "a physical output".into(),
        });
    }
    Ok(endpoint)
}

/// Resolve the configured id, with its remembered name as a fallback.
pub fn resolve_identity(identity: &EndpointIdentity) -> Result<Endpoint> {
    match resolve(&identity.id) {
        Err(WasapiError::NotFound(_)) => resolve(&identity.name),
        r => r,
    }
}

/// The active physical render endpoint with exactly the id `id`: no
/// friendly-name fallback, never a capture endpoint and never one of
/// Audivane's own endpoints. A gone or disabled endpoint is
/// [`WasapiError::NotFound`] (a lost device); one that is not a physical
/// output is a refusal ([`WasapiError::Unsupported`]).
pub fn physical_output(id: &str) -> Result<Endpoint> {
    let _com = ComApartment::mta_or_current()?;
    let dev = match device(id) {
        Err(e) if e.is_device_lost() => return Err(WasapiError::NotFound(id.to_string())),
        r => r?,
    };
    // SAFETY: plain COM calls on a live device.
    let state = unsafe { dev.GetState() }.map_err(|e| os("IMMDevice::GetState", &e))?;
    if state != DEVICE_STATE_ACTIVE {
        return Err(WasapiError::NotFound(id.to_string()));
    }
    let flow = dev
        .cast::<IMMEndpoint>()
        .and_then(|ep| unsafe { ep.GetDataFlow() })
        .map_err(|e| os("IMMEndpoint::GetDataFlow", &e))?;
    let endpoint = describe(&dev)?;
    if flow != eRender || !endpoint.id.eq_ignore_ascii_case(id) {
        return Err(WasapiError::Unsupported {
            device: endpoint.name,
            rejected: "an input endpoint".into(),
            supported: "a physical output".into(),
        });
    }
    if endpoint.audivane.is_some() {
        return Err(WasapiError::Unsupported {
            device: endpoint.name,
            rejected: "an Audivane input endpoint".into(),
            supported: "a physical output".into(),
        });
    }
    Ok(endpoint)
}

/// The `IMMDevice` for an endpoint id (active or not; the caller's open
/// then fails for a gone device with a device-lost error).
pub(crate) fn device(id: &str) -> Result<IMMDevice> {
    let en = enumerator()?;
    // SAFETY: plain COM call; the HSTRING outlives it.
    unsafe { en.GetDevice(&HSTRING::from(id)) }
        .map_err(|e| os("IMMDeviceEnumerator::GetDevice", &e))
}

fn device_id(dev: &IMMDevice) -> Result<String> {
    // SAFETY: GetId returns a CoTaskMemAlloc string we own.
    let p = unsafe { dev.GetId() }.map_err(|e| os("IMMDevice::GetId", &e))?;
    Ok(unsafe { take_pwstr(p) })
}

fn describe(dev: &IMMDevice) -> Result<Endpoint> {
    let id = device_id(dev)?;
    let store = unsafe { dev.OpenPropertyStore(STGM_READ) }
        .map_err(|e| os("IMMDevice::OpenPropertyStore", &e))?;
    let name = string_prop(&store, &PKEY_Device_FriendlyName).unwrap_or_else(|| id.clone());
    Ok(Endpoint {
        id,
        name,
        adapter: string_prop(&store, &PKEY_DeviceInterface_FriendlyName),
        description: string_prop(&store, &PKEY_Device_DeviceDesc),
        audivane: filter_sink(&store),
        default: false,
    })
}

fn string_prop(store: &IPropertyStore, key: &PROPERTYKEY) -> Option<String> {
    // SAFETY: GetValue fills a PROPVARIANT we own and clear;
    // PropVariantToStringAlloc returns a CoTaskMemAlloc string.
    unsafe {
        let mut pv = store.GetValue(key).ok()?;
        let s = PropVariantToStringAlloc(&pv).ok().map(|p| take_pwstr(p));
        let _ = PropVariantClear(&mut pv);
        s.filter(|s| !s.is_empty())
    }
}

// The KS filter interface property also used by the driver installer.
const PKEY_ENDPOINT_FILTER: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x233164c8_1b2c_4c7d_bc68_b671687a2567),
    pid: 1,
};

fn filter_sink(store: &IPropertyStore) -> Option<SinkChoice> {
    let filter = string_prop(store, &PKEY_ENDPOINT_FILTER)?;
    let (_, circuit) = filter.rsplit_once('\\')?;
    let sink = if circuit.eq_ignore_ascii_case("audivanedsp") {
        SinkChoice::Dsp
    } else if circuit.eq_ignore_ascii_case("audivanedirect") {
        SinkChoice::Direct
    } else {
        return None;
    };
    // The MMDevice property can prefix a Win32 path with a connector index.
    let interface = &filter[filter.find(r"\\?\")?..];
    is_audivane_interface(interface).then_some(sink)
}

struct DeviceSet(HDEVINFO);

impl Drop for DeviceSet {
    fn drop(&mut self) {
        let _ = unsafe { SetupDiDestroyDeviceInfoList(self.0) };
    }
}

fn is_audivane_interface(path: &str) -> bool {
    let Ok(set) = (unsafe { SetupDiCreateDeviceInfoList(None, None) }) else {
        return false;
    };
    let set = DeviceSet(set);
    let mut interface = SP_DEVICE_INTERFACE_DATA {
        cbSize: size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
        ..Default::default()
    };
    let mut device = SP_DEVINFO_DATA {
        cbSize: size_of::<SP_DEVINFO_DATA>() as u32,
        ..Default::default()
    };
    let mut ids = [0u16; 512];
    // SAFETY: plain SetupAPI calls with initialized structs. Querying
    // detail without a path buffer still returns the devnode.
    let found = unsafe {
        SetupDiOpenDeviceInterfaceW(set.0, &HSTRING::from(path), 0, Some(&mut interface)).is_ok()
            && SetupDiGetDeviceInterfaceDetailW(set.0, &interface, None, 0, None, Some(&mut device))
                .is_err_and(|e| {
                    e.code() == windows::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER.to_hresult()
                })
            && SetupDiGetDeviceRegistryPropertyW(
                set.0,
                &device,
                SPDRP_HARDWAREID,
                None,
                Some(std::slice::from_raw_parts_mut(
                    ids.as_mut_ptr().cast(),
                    size_of_val(&ids),
                )),
                None,
            )
            .is_ok()
    };
    found
        && ids
            .split(|value| *value == 0)
            .any(|id| String::from_utf16_lossy(id).eq_ignore_ascii_case(r"ROOT\AudivaneDsp"))
}

/// Classify a live IMMDevice for session routing.
pub fn audivane_sink(device: &IMMDevice) -> Option<SinkChoice> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    filter_sink(&store)
}

/// The active endpoint of one Audivane circuit. Ambiguous matches fail.
pub fn audivane_endpoint(sink: SinkChoice) -> Result<Endpoint> {
    let mut endpoints = list_endpoints()?
        .into_iter()
        .filter(|ep| ep.audivane == Some(sink));
    match (endpoints.next(), endpoints.next()) {
        (Some(endpoint), None) => Ok(endpoint),
        (Some(_), Some(_)) => Err(WasapiError::Ambiguous(format!("{sink:?}"))),
        _ => Err(WasapiError::NotFound(format!("{sink:?}"))),
    }
}

/// Open a live endpoint's volume interface on the caller's apartment.
pub fn endpoint_volume(
    id: &str,
) -> Result<windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume> {
    unsafe { device(id)?.Activate(CLSCTX_ALL, None) }
        .map_err(|e| os("Activate(IAudioEndpointVolume)", &e))
}

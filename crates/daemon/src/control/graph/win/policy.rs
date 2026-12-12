//! The two undocumented routing interfaces, called through their vtables:
//!
//! - `IPolicyConfig` (the `PolicyConfigClient` coclass): sets the default
//!   endpoint per role, as the Sound control panel does.
//! - `IAudioPolicyConfigFactory` (the activation factory of
//!   `Windows.Media.Internal.AudioPolicyConfig`): the per-app endpoint the
//!   Settings app's "App volume and device preferences" page sets.
//!
//! Both layouts are the ones in use since Windows 10 21H2 (and on Windows
//! 11). The caller checks that each can be created; if Windows changes
//! one, creating it fails and routing reports the reason instead.

use std::ffi::c_void;
use windows::Win32::Media::Audio::{EDataFlow, ERole, WAVEFORMATEX, WAVEFORMATEXTENSIBLE, eRender};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::WinRT::RoGetActivationFactory;
use windows::core::{
    GUID, HRESULT, HSTRING, IInspectable_Vtbl, IUnknown, IUnknown_Vtbl, Interface, PCWSTR,
};

const CLSID_POLICY_CONFIG_CLIENT: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// The class whose activation factory routes apps.
const AUDIO_POLICY_CONFIG: &str = "Windows.Media.Internal.AudioPolicyConfig";

/// What per-app endpoints are given as: the endpoint id wrapped in its
/// device interface path.
const MMDEVAPI_PREFIX: &str = r"\\?\SWD#MMDEVAPI#";
const RENDER_INTERFACE_SUFFIX: &str = "#{e6327cad-dcec-4949-ae8a-991e976a79d2}";

#[repr(transparent)]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IPolicyConfig(IUnknown);

unsafe impl Interface for IPolicyConfig {
    type Vtable = IPolicyConfigVtbl;
    const IID: GUID = GUID::from_u128(0xf8679f50_850a_41cf_9c72_430f290290c8);
}

#[repr(C)]
#[doc(hidden)]
pub struct IPolicyConfigVtbl {
    base: IUnknown_Vtbl,
    _get_mix_format: usize,
    get_device_format:
        unsafe extern "system" fn(*mut c_void, PCWSTR, i32, *mut *mut WAVEFORMATEX) -> HRESULT,
    _reset_device_format: usize,
    set_device_format: unsafe extern "system" fn(
        *mut c_void,
        PCWSTR,
        *const WAVEFORMATEX,
        *const WAVEFORMATEX,
    ) -> HRESULT,
    // GetProcessingPeriod, SetProcessingPeriod, GetShareMode,
    // SetShareMode, GetPropertyValue, SetPropertyValue.
    _after_format: [usize; 6],
    set_default_endpoint: unsafe extern "system" fn(*mut c_void, PCWSTR, ERole) -> HRESULT,
    _set_endpoint_visibility: usize,
}

impl IPolicyConfig {
    pub fn create() -> windows::core::Result<Self> {
        // SAFETY: plain COM creation on a thread in the MTA.
        unsafe { CoCreateInstance(&CLSID_POLICY_CONFIG_CLIENT, None, CLSCTX_ALL) }
    }

    /// The configured endpoint format, which can differ in encoding
    /// from the audio engine's internal mix. The caller frees the buffer.
    pub fn device_format(&self, id: &str) -> windows::core::Result<*mut WAVEFORMATEX> {
        let id = HSTRING::from(id);
        let mut format = std::ptr::null_mut();
        // SAFETY: the vtable layout above and valid borrowed pointers.
        unsafe {
            (self.vtable().get_device_format)(self.as_raw(), PCWSTR(id.as_ptr()), 0, &mut format)
                .ok()?;
        }
        Ok(format)
    }

    pub fn set_device_format(
        &self,
        id: &str,
        format: &WAVEFORMATEXTENSIBLE,
    ) -> windows::core::Result<()> {
        let id = HSTRING::from(id);
        let format = std::ptr::from_ref(format).cast::<WAVEFORMATEX>();
        // SAFETY: the vtable layout above. The endpoint and mix formats
        // are the same and both pointers stay valid for the call.
        unsafe {
            (self.vtable().set_device_format)(self.as_raw(), PCWSTR(id.as_ptr()), format, format)
        }
        .ok()
    }

    pub fn set_default_endpoint(&self, id: &str, role: ERole) -> windows::core::Result<()> {
        let id = HSTRING::from(id);
        // SAFETY: the vtable layout above; `id` outlives the call.
        unsafe { (self.vtable().set_default_endpoint)(self.as_raw(), PCWSTR(id.as_ptr()), role) }
            .ok()
    }
}

#[repr(transparent)]
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct IAudioPolicyConfigFactory(IUnknown);

unsafe impl Interface for IAudioPolicyConfigFactory {
    type Vtable = IAudioPolicyConfigFactoryVtbl;
    const IID: GUID = GUID::from_u128(0xab3d4648_e242_459f_b02f_541c70306324);
}

#[repr(C)]
#[doc(hidden)]
pub struct IAudioPolicyConfigFactoryVtbl {
    base: IInspectable_Vtbl,
    // Volume context, ringer, volume group and chat application methods.
    _unused: [usize; 19],
    set_persisted:
        unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut c_void) -> HRESULT,
    get_persisted:
        unsafe extern "system" fn(*mut c_void, u32, EDataFlow, ERole, *mut *mut c_void) -> HRESULT,
    _clear_all: usize,
}

impl IAudioPolicyConfigFactory {
    pub fn create() -> windows::core::Result<Self> {
        // SAFETY: plain activation on a thread in the MTA.
        unsafe { RoGetActivationFactory(&HSTRING::from(AUDIO_POLICY_CONFIG)) }
    }

    /// The endpoint id process `pid`'s app is persisted to for this role.
    pub fn persisted(&self, pid: u32, role: ERole) -> windows::core::Result<Option<String>> {
        let mut raw: *mut c_void = std::ptr::null_mut();
        // SAFETY: the vtable layout above; the out HSTRING is taken over
        // below (freed when `id` drops).
        unsafe {
            (self.vtable().get_persisted)(self.as_raw(), pid, eRender, role, &mut raw).ok()?;
            let id: HSTRING = std::mem::transmute::<*mut c_void, HSTRING>(raw);
            Ok(unwrap_device_id(&id.to_string_lossy()))
        }
    }

    /// Persist the endpoint for this role. With `None`, follow the default.
    pub fn set_persisted(
        &self,
        pid: u32,
        role: ERole,
        id: Option<&str>,
    ) -> windows::core::Result<()> {
        let path = id
            .map(wrap_device_id)
            .map(HSTRING::from)
            .unwrap_or_default();
        // SAFETY: the vtable layout above. The HSTRING is borrowed for
        // the call (an empty one is the null handle).
        unsafe {
            let raw = std::mem::transmute_copy::<HSTRING, *mut c_void>(&path);
            (self.vtable().set_persisted)(self.as_raw(), pid, eRender, role, raw).ok()
        }
    }
}

fn wrap_device_id(id: &str) -> String {
    format!("{MMDEVAPI_PREFIX}{id}{RENDER_INTERFACE_SUFFIX}")
}

fn unwrap_device_id(path: &str) -> Option<String> {
    let path = path.trim();
    if path.is_empty() {
        return None;
    }
    let id = path.strip_prefix(MMDEVAPI_PREFIX).unwrap_or(path);
    let id = id.split('#').next().unwrap_or(id);
    (!id.is_empty()).then(|| id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_ids_wrap_and_unwrap() {
        let id = "{0.0.0.00000000}.{aaaaaaaa-1111-2222-3333-444444444444}";
        assert_eq!(unwrap_device_id(&wrap_device_id(id)).as_deref(), Some(id));
        assert_eq!(unwrap_device_id(""), None);
    }
}

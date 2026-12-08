//! COM apartment for the calling thread, and the small conversions every
//! module needs.

use std::sync::OnceLock;

use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoIncrementMTAUsage, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::core::PWSTR;

use crate::error::{Result, WasapiError};

/// The calling thread's membership in the multithreaded apartment, left
/// on drop. A stream holds one for its whole life on the thread that
/// opened it (see [`crate::output`]), so it releases its interfaces before
/// the thread leaves the apartment.
///
/// The first one also pins the MTA for the life of the process
/// (`CoIncrementMTAUsage`, never released). Without it, the last thread
/// leaving the MTA tears it down and unloads the audio DLLs, so a stream
/// opened on a control thread that then left would crash on the render
/// thread.
#[must_use = "the apartment is left when this is dropped"]
pub struct ComApartment {
    joined: bool,
    _not_send: std::marker::PhantomData<*const ()>,
}

impl ComApartment {
    /// Join the MTA. A thread already in a single-threaded apartment
    /// cannot: [`WasapiError::NotMta`].
    pub fn mta() -> Result<Self> {
        match Self::join()? {
            Some(c) => Ok(c),
            None => Err(WasapiError::NotMta),
        }
    }

    /// Join the MTA, or stay in the thread's single-threaded apartment
    /// (for objects used and released on this thread only: endpoint
    /// listing and probing).
    pub(crate) fn mta_or_current() -> Result<Self> {
        Ok(Self::join()?.unwrap_or(Self {
            joined: false,
            _not_send: std::marker::PhantomData,
        }))
    }

    /// `None` for a thread in an STA.
    fn join() -> Result<Option<Self>> {
        pin_mta()?;
        // SAFETY: plain call; balanced by CoUninitialize in Drop when it
        // succeeded (S_OK or S_FALSE).
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr == RPC_E_CHANGED_MODE {
            return Ok(None);
        }
        hr.ok().map_err(|e| os("CoInitializeEx", &e))?;
        Ok(Some(Self {
            joined: true,
            _not_send: std::marker::PhantomData,
        }))
    }
}

/// Keep the MTA (and the DLLs loaded into it) alive for the process.
fn pin_mta() -> Result<()> {
    static PINNED: OnceLock<std::result::Result<(), i32>> = OnceLock::new();
    PINNED
        .get_or_init(|| {
            // SAFETY: plain call; the cookie is deliberately never passed
            // to CoDecrementMTAUsage.
            unsafe { CoIncrementMTAUsage() }
                .map(|_| ())
                .map_err(|e| e.code().0)
        })
        .map_err(|hr| WasapiError::os("CoIncrementMTAUsage", hr))
}

impl Drop for ComApartment {
    fn drop(&mut self) {
        if self.joined {
            // SAFETY: balances the successful CoInitializeEx on this thread
            // (the type is not Send).
            unsafe { CoUninitialize() };
        }
    }
}

/// A Windows error as ours, keeping the HRESULT.
pub(crate) fn os(op: &'static str, e: &windows::core::Error) -> WasapiError {
    WasapiError::os(op, e.code().0)
}

/// Copy a COM-allocated wide string and free it.
///
/// # Safety
/// `p` is null or a NUL-terminated string from `CoTaskMemAlloc`.
pub(crate) unsafe fn take_pwstr(p: PWSTR) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: per the contract.
    let s = unsafe { p.to_string() }.unwrap_or_default();
    unsafe { CoTaskMemFree(Some(p.0 as *const _)) };
    s
}

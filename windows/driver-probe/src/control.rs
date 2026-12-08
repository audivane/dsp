//! Access to the driver's control device: open, ATTACH, GET_STATE.

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows_sys::Win32::Security::{
    ImpersonateLoggedOnUser, LOGON32_LOGON_INTERACTIVE, LOGON32_PROVIDER_DEFAULT, LogonUserW,
    RevertToSelf,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW, WaitForSingleObject,
};
use windows_sys::Win32::System::WindowsProgramming::GetUserNameW;

use crate::contract::{
    self, AttachIn, AttachOut, ExchangeIn, ExchangeOut, Header, SetClockIn, State,
};

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// An owned kernel handle.
pub struct Handle(pub HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            unsafe { CloseHandle(self.0) };
        }
    }
}

/// An auto-reset event.
pub struct Event(Handle);

impl Event {
    pub fn new() -> io::Result<Self> {
        let h = unsafe { CreateEventW(null(), 0, 0, null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Handle(h)))
    }

    pub fn raw(&self) -> HANDLE {
        self.0.0
    }

    /// Waits up to `ms`; true when signalled.
    pub fn wait(&self, ms: u32) -> io::Result<bool> {
        match unsafe { WaitForSingleObject(self.0.0, ms) } {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Ok(false),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

pub struct Control(Handle);

impl Control {
    /// Opens `\\.\AudivaneDsp` for read and write (no sharing).
    pub fn open() -> io::Result<Self> {
        let path = wide(contract::CONTROL_USER_PATH);
        let h = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        if h == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Handle(h)))
    }

    /// Raw DeviceIoControl; returns bytes written to `out`.
    pub fn ioctl(&self, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
        ioctl_on(self.0.0, code, input, out)
    }

    pub fn attach(&self, state_event: &Event) -> io::Result<AttachOut> {
        attach_on(self.0.0, state_event.raw())
    }

    pub fn attach_raw(&self, input: &AttachIn) -> io::Result<AttachOut> {
        attach_raw_on(self.0.0, input)
    }

    /// Gives up ownership of the handle, for a test that sends a request on
    /// one thread while another closes it (see `close_raw`).
    pub fn into_raw(self) -> HANDLE {
        let h = self.0.0;
        std::mem::forget(self);
        h
    }

    pub fn get_state(&self) -> io::Result<State> {
        let input = Header {
            size: size_of::<Header>() as u32,
            version: contract::CONTRACT_VERSION,
        };
        self.get_state_raw(&input)
    }

    /// ATTACH with a ready event too.
    pub fn attach_with_ready(
        &self,
        state_event: &Event,
        ready_event: &Event,
    ) -> io::Result<AttachOut> {
        let input = AttachIn {
            size: size_of::<AttachIn>() as u32,
            version: contract::CONTRACT_VERSION,
            state_event: state_event.raw() as usize as u64,
            ready_event: ready_event.raw() as usize as u64,
        };
        attach_raw_on(self.0.0, &input)
    }

    pub fn set_clock(&self, input: &SetClockIn) -> io::Result<()> {
        self.ioctl(contract::IOCTL_SET_CLOCK, as_bytes(input), &mut [])?;
        Ok(())
    }

    /// EXCHANGE into `out` (at least `size_of::<ExchangeOut>()` bytes);
    /// returns the reply header and the bytes used.
    pub fn exchange(&self, input: &ExchangeIn, out: &mut [u8]) -> io::Result<(ExchangeOut, usize)> {
        let n = self.ioctl(contract::IOCTL_EXCHANGE, as_bytes(input), out)?;
        if n < size_of::<ExchangeOut>() || out.len() < size_of::<ExchangeOut>() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("short EXCHANGE reply: {n} bytes"),
            ));
        }
        let header: ExchangeOut =
            unsafe { std::ptr::read_unaligned(out.as_ptr() as *const ExchangeOut) };
        check_reply(
            size_of::<ExchangeOut>(),
            size_of::<ExchangeOut>(),
            header.size,
            header.version,
        )?;
        Ok((header, n))
    }

    pub fn get_state_raw(&self, input: &Header) -> io::Result<State> {
        let mut out = State::default();
        let n = self.ioctl(
            contract::IOCTL_GET_STATE,
            as_bytes(input),
            as_bytes_mut(&mut out),
        )?;
        check_reply(n, size_of::<State>(), out.size, out.version)?;
        Ok(out)
    }
}

fn check_reply(returned: usize, expected: usize, size: u32, version: u32) -> io::Result<()> {
    if returned != expected || size as usize != expected || version != contract::CONTRACT_VERSION {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "bad reply: {returned} bytes, size {size}, version {version} (expected {expected}, v{})",
                contract::CONTRACT_VERSION
            ),
        ));
    }
    Ok(())
}

/// DeviceIoControl on a raw handle; returns bytes written to `out`.
pub fn ioctl_on(handle: HANDLE, code: u32, input: &[u8], out: &mut [u8]) -> io::Result<usize> {
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            input.as_ptr() as *const c_void,
            input.len() as u32,
            if out.is_empty() {
                null_mut()
            } else {
                out.as_mut_ptr() as *mut c_void
            },
            out.len() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(returned as usize)
}

/// ATTACH on a raw handle with `state_event` (a raw event handle).
pub fn attach_on(handle: HANDLE, state_event: HANDLE) -> io::Result<AttachOut> {
    let input = AttachIn {
        size: size_of::<AttachIn>() as u32,
        version: contract::CONTRACT_VERSION,
        state_event: state_event as usize as u64,
        ready_event: 0,
    };
    attach_raw_on(handle, &input)
}

fn attach_raw_on(handle: HANDLE, input: &AttachIn) -> io::Result<AttachOut> {
    let mut out = AttachOut::default();
    let n = ioctl_on(
        handle,
        contract::IOCTL_ATTACH,
        as_bytes(input),
        as_bytes_mut(&mut out),
    )?;
    check_reply(n, size_of::<AttachOut>(), out.size, out.version)?;
    Ok(out)
}

/// Closes a handle from `Control::into_raw`.
pub fn close_raw(handle: HANDLE) {
    drop(Handle(handle));
}

pub fn as_bytes<T: Copy>(v: &T) -> &[u8] {
    unsafe { std::slice::from_raw_parts(v as *const T as *const u8, size_of::<T>()) }
}

pub fn as_bytes_mut<T: Copy>(v: &mut T) -> &mut [u8] {
    unsafe { std::slice::from_raw_parts_mut(v as *mut T as *mut u8, size_of::<T>()) }
}

/// Executable name of a process, or a placeholder.
pub fn process_name(pid: u32) -> String {
    if pid == 0 {
        return "-".into();
    }
    if pid == 4 {
        return "System".into();
    }
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return format!("<pid {pid}: error {}>", GetLastError());
        }
        let h = Handle(h);
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        if QueryFullProcessImageNameW(h.0, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut len) == 0 {
            return format!("<pid {pid}: error {}>", GetLastError());
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        full.rsplit('\\').next().unwrap_or(&full).to_string()
    }
}

/// Runs the current thread as another local account until dropped, so an
/// elevated caller can check the control device ACL as a standard user
/// (the open is access-checked against the impersonation token).
pub struct Impersonation {
    _token: Handle,
}

impl Impersonation {
    pub fn logon(user: &str, password: &str) -> io::Result<Self> {
        let user = wide(user);
        let domain = wide(".");
        let password = wide(password);
        let mut token: HANDLE = null_mut();
        let ok = unsafe {
            LogonUserW(
                user.as_ptr(),
                domain.as_ptr(),
                password.as_ptr(),
                LOGON32_LOGON_INTERACTIVE,
                LOGON32_PROVIDER_DEFAULT,
                &mut token,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        let token = Handle(token);
        if unsafe { ImpersonateLoggedOnUser(token.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { _token: token })
    }
}

impl Drop for Impersonation {
    fn drop(&mut self) {
        unsafe { RevertToSelf() };
    }
}

/// The user name of the current thread (the impersonated one, if any).
pub fn current_user() -> String {
    let mut buf = [0u16; 257];
    let mut len = buf.len() as u32;
    if unsafe { GetUserNameW(buf.as_mut_ptr(), &mut len) } == 0 {
        return "?".into();
    }
    String::from_utf16_lossy(&buf[..len.saturating_sub(1) as usize])
}

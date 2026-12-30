//! The bundled C ABI. No environment overrides or dynamic-loader search names.

use super::{BLOCK, CAPACITY, Codec};
use libloading::Library;
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::NonNull;
use std::sync::Arc;

type Open = unsafe extern "C" fn(i32, i32) -> *mut c_void;
type Push = unsafe extern "C" fn(*mut c_void, *const f32, i32, *mut f32, i32) -> i32;
type Close = unsafe extern "C" fn(*mut c_void);

pub(super) struct Api {
    _library: Library,
    open: Open,
    push: Push,
    close: Close,
}

fn installed_path() -> PathBuf {
    const RELATIVE: &str = "lib/audivane-dsp/codecs/libaudivane-codecs.so";
    if let Ok(exe) = std::env::current_exe()
        && let Some(bin) = exe.parent()
        && let Some(prefix) = bin.parent()
    {
        if bin.ends_with(".local/lib/audivane-dsp") {
            return bin.join("codecs/libaudivane-codecs.so");
        }
        let path = prefix.join(RELATIVE);
        if bin.ends_with("bin") && path.is_file() {
            return path;
        }
    }
    PathBuf::from("/usr").join(RELATIVE)
}

impl Api {
    pub(super) fn load() -> Result<Self, String> {
        let path = installed_path();
        let error = |e| format!("Cannot load {}: {e}", path.display());
        // SAFETY: The installed codec library exports the three functions with
        // these signatures. Each stream keeps the library alive through close.
        unsafe {
            let library = Library::new(&path).map_err(error)?;
            Ok(Self {
                open: *library.get::<Open>(b"avlive_open").map_err(error)?,
                push: *library.get::<Push>(b"avlive_push").map_err(error)?,
                close: *library.get::<Close>(b"avlive_close").map_err(error)?,
                _library: library,
            })
        }
    }

    pub(super) fn open(self: &Arc<Self>, kind: i32, kbps: i32) -> Result<Stream, String> {
        // SAFETY: Open validates the configuration and returns null on error.
        let state = NonNull::new(unsafe { (self.open)(kind, kbps) })
            .ok_or_else(|| format!("Cannot initialize codec {kind} at {kbps} kbps"))?;
        Ok(Stream {
            api: self.clone(),
            state,
        })
    }
}

pub(super) struct Stream {
    api: Arc<Api>,
    state: NonNull<c_void>,
}

impl Codec for Stream {
    fn push(&mut self, input: &[f32; BLOCK * 2], output: &mut [f32]) -> i32 {
        // SAFETY: The worker exclusively owns the state. Both buffers are
        // disjoint interleaved stereo and the ABI lengths count stereo frames.
        unsafe {
            (self.api.push)(
                self.state.as_ptr(),
                input.as_ptr(),
                BLOCK as i32,
                output.as_mut_ptr(),
                (output.len() / 2).min(CAPACITY) as i32,
            )
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: Exactly one close for each non-null handle returned by open.
        unsafe { (self.api.close)(self.state.as_ptr()) };
    }
}

//! Read a local fit in a bounded background job. Only chart data returns
//! to the view. Opening the file nonblocking also handles a replaced FIFO.
use audivane_dsp_core::coupled_fit::{MAX_PROFILE_BYTES, response};
use std::{fs::OpenOptions, io::Read, path::Path, sync::Mutex};

pub fn read(path: &Path, level: f64, gains: [f64; 2]) -> Result<response::Response, String> {
    static SLOT: Mutex<()> = Mutex::new(());
    let _guard = SLOT.lock().unwrap_or_else(|e| e.into_inner());
    if !path
        .extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        return Err("Choose a native Speaker Lab model.".into());
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let error = |_| "Could not read the speaker model.".to_string();
    let file = options.open(path).map_err(error)?;
    let meta = file.metadata().map_err(error)?;
    if !meta.is_file() || meta.len() > MAX_PROFILE_BYTES as u64 {
        return Err("Choose a model up to 64 MiB.".into());
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_PROFILE_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(error)?;
    response::measure(&bytes, level, gains)
}

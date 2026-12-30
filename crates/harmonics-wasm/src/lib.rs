//! The isolated Harmonics stage for the browser, behind a raw C ABI (no
//! bindings generator): one `.wasm`, one hand-written adaptor on the
//! JavaScript side.
//!
//! A renderer is one stock system from a short allowlist ([`SYSTEMS`]),
//! built the way playback builds the stage (`chain/pipeline/build.rs`):
//! [`Harmonics::try_new`] from the stock config, unchanged (its own load,
//! drive and volume), then `set_source_clip(true)`. Not the full chain: no
//! device history, output limiter or dither.
//!
//! No export takes a raw pointer, length or layout from the caller. The
//! system id goes into a crate-owned 64-byte scratch buffer
//! ([`harmonics_scratch_ptr`] / [`harmonics_scratch_capacity`]) and
//! [`harmonics_renderer_new`] reads a length checked against that capacity.
//! Renderers are opaque nonzero handles indexing a crate-owned registry with
//! a per-slot generation counter: foreign, stale, freed and reused handles
//! are all rejected. When a slot's generation would wrap, the slot is
//! retired permanently and never reused, so a stale handle never becomes
//! valid again.
//!
//! **Handles are per wasm instance:** a handle indexes the registry inside
//! the instance that issued it. JavaScript must bind each handle to that
//! instance and must never pass it to another instance: the same integer can
//! name an unrelated renderer (or none) in a different instance.
//!
//! Each renderer owns a fixed, zero-initialized planar `f64` buffer of
//! [`BLOCK`] frames per channel, channel `c` at offset `c * BLOCK`
//! ([`harmonics_renderer_buffer_ptr`]). It is never reallocated.
//! [`harmonics_renderer_process`] runs the first `frames` frames (1..=1024)
//! of each channel in place; the state carries over between calls. The
//! output is delayed by [`harmonics_renderer_latency_frames`].
//!
//! **JavaScript views:** WebAssembly memory can grow during any call (for
//! example [`harmonics_renderer_new`]), which detaches every existing
//! `ArrayBuffer` view. JavaScript must recreate every typed-array view
//! (`new Uint8Array(wasm.memory.buffer, ptr, len)`,
//! `new Float64Array(wasm.memory.buffer, ptr, len)`) after memory growth,
//! and must check that every returned pointer is nonzero before making a
//! view.
//!
//! Errors: a zero handle or a nonzero status, with the message in
//! [`harmonics_last_error_ptr`] / [`harmonics_last_error_len`] (UTF-8),
//! separate from the scratch buffer. In the browser build a panic aborts
//! (traps); its message is recorded there first, so the caller can read it
//! before discarding the instance.

use audivane_dsp_core::Stage;
use audivane_dsp_core::harmonics::Harmonics;
use audivane_protocol::harmonics_system;
use std::cell::{RefCell, UnsafeCell};

/// The ABI's version: bumped on any change to an export's meaning.
pub const ABI_VERSION: u32 = 2;

/// Stock systems a renderer may be built from.
pub const SYSTEMS: [&str; 2] = ["set_amp", "class_a_ss_amp"];

/// Sample rates a renderer accepts.
pub const RATES: [u32; 2] = [44_100, 48_000];

pub const MAX_CHANNELS: u32 = 2;

/// Frames per processed block, and the per-channel capacity of a renderer's
/// buffer.
pub const BLOCK: usize = 1024;

/// Capacity of the crate-owned system-id scratch buffer.
pub const SCRATCH_CAPACITY: usize = 64;

thread_local! {
    /// The calling thread's last error (the browser has one thread).
    static LAST_ERROR: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// The calling thread's system-id scratch bytes.
    static SCRATCH: UnsafeCell<[u8; SCRATCH_CAPACITY]> =
        const { UnsafeCell::new([0; SCRATCH_CAPACITY]) };
    /// Opaque handles to live renderers, with a generation per slot.
    static REGISTRY: RefCell<Registry> = RefCell::new(Registry::default());
}

fn set_error(message: impl Into<String>) {
    LAST_ERROR.with(|last| {
        if let Ok(mut last) = last.try_borrow_mut() {
            *last = message.into().into_bytes();
        }
    });
}

fn clear_error() {
    set_error(String::new());
}

/// One stock system's isolated stage and its own fixed planar buffer.
pub struct Renderer {
    stage: Harmonics,
    channels: usize,
    buffer: [f64; MAX_CHANNELS as usize * BLOCK],
}

impl Renderer {
    /// The stage for allowlisted `system` at `rate` Hz with `channels`
    /// channels.
    pub fn new(system: &str, rate: u32, channels: u32) -> Result<Self, String> {
        if !SYSTEMS.contains(&system) {
            return Err(format!("unsupported system {system:?}"));
        }
        if !RATES.contains(&rate) {
            return Err(format!("unsupported sample rate {rate} Hz"));
        }
        if !(1..=MAX_CHANNELS).contains(&channels) {
            return Err(format!("unsupported channel count {channels}"));
        }
        let stock =
            harmonics_system(system).ok_or_else(|| format!("no stock system {system:?}"))?;
        let mut stage = Harmonics::try_new(&stock.config, f64::from(rate), channels as usize)
            .map_err(|e| e.to_string())?;
        // Playback: the Source point is the virtual DAC's output.
        stage.set_source_clip(true);
        Ok(Self {
            stage,
            channels: channels as usize,
            buffer: [0.0; MAX_CHANNELS as usize * BLOCK],
        })
    }

    pub fn latency_frames(&self) -> usize {
        self.stage.latency_frames()
    }

    /// Process the first `frames` frames of each channel in place in the
    /// renderer's own buffer. Non-finite input is refused before anything
    /// runs; non-finite output is an error after the call.
    fn process(&mut self, frames: usize) -> Result<(), String> {
        let channels = self.channels;
        if frames == 0 || frames > BLOCK {
            return Err(format!("frame count {frames} outside 1..={BLOCK}"));
        }
        for c in 0..channels {
            let start = c * BLOCK;
            let channel = &self.buffer[start..start + frames];
            if let Some(i) = channel.iter().position(|s| !s.is_finite()) {
                return Err(format!("non-finite input sample at channel {c}, frame {i}"));
            }
        }
        match channels {
            1 => {
                let frames = &mut self.buffer[..frames];
                self.stage.process(&mut [frames]);
            }
            _ => {
                let (left, right) = self.buffer.split_at_mut(BLOCK);
                let (left, right) = (&mut left[..frames], &mut right[..frames]);
                self.stage.process(&mut [left, right]);
            }
        }
        for c in 0..channels {
            let start = c * BLOCK;
            let channel = &self.buffer[start..start + frames];
            if let Some(i) = channel.iter().position(|s| !s.is_finite()) {
                return Err(format!(
                    "non-finite output sample at channel {c}, frame {i}"
                ));
            }
        }
        Ok(())
    }
}

#[derive(Default)]
struct Slot {
    generation: u16,
    renderer: Option<Box<Renderer>>,
    retired: bool,
}

#[derive(Default)]
struct Registry {
    slots: Vec<Slot>,
}

const INDEX_BITS: u32 = 16;
const INDEX_MASK: u32 = (1 << INDEX_BITS) - 1;

impl Registry {
    fn encode(index: usize, generation: u16) -> u32 {
        (u32::from(generation) << INDEX_BITS) | (index as u32 + 1)
    }

    fn decode(handle: u32) -> Option<(usize, u16)> {
        if handle == 0 {
            return None;
        }
        let index = (handle & INDEX_MASK).checked_sub(1)? as usize;
        let generation = (handle >> INDEX_BITS) as u16;
        if generation == 0 {
            return None;
        }
        Some((index, generation))
    }

    fn insert(&mut self, renderer: Renderer) -> Option<u32> {
        let mut free = None;
        for (index, slot) in self.slots.iter_mut().enumerate() {
            if slot.renderer.is_none() && !slot.retired {
                if slot.generation == u16::MAX {
                    // The next generation would wrap: retire permanently.
                    slot.retired = true;
                    continue;
                }
                free = Some(index);
                break;
            }
        }
        let index = match free {
            Some(index) => index,
            None => {
                if self.slots.len() as u32 >= INDEX_MASK {
                    return None;
                }
                self.slots.push(Slot::default());
                self.slots.len() - 1
            }
        };
        self.slots[index].generation += 1;
        let generation = self.slots[index].generation;
        self.slots[index].renderer = Some(Box::new(renderer));
        Some(Self::encode(index, generation))
    }

    fn valid_slot(&mut self, handle: u32) -> Option<&mut Slot> {
        let (index, generation) = Self::decode(handle)?;
        let slot = self.slots.get_mut(index)?;
        (slot.generation == generation && slot.renderer.is_some()).then_some(slot)
    }

    #[cfg(test)]
    fn slot_info(&self, handle: u32) -> Option<(u16, bool, bool)> {
        let (index, _) = Self::decode(handle)?;
        let slot = self.slots.get(index)?;
        Some((slot.generation, slot.retired, slot.renderer.is_some()))
    }
}

/// Test-only: set a live slot's generation and return its matching handle.
#[cfg(test)]
fn set_slot_generation_for_test(handle: u32, generation: u16) -> Option<u32> {
    if generation == 0 {
        return None;
    }
    REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        let (index, _) = Registry::decode(handle)?;
        let slot = registry.slots.get_mut(index)?;
        if slot.renderer.is_none() || slot.retired {
            return None;
        }
        slot.generation = generation;
        Some(Registry::encode(index, generation))
    })
}

/// Records a panic's message as the last error before the abort traps.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn install_panic_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| set_error(format!("panic: {info}"))));
    });
}

#[unsafe(no_mangle)]
pub extern "C" fn harmonics_abi_version() -> u32 {
    ABI_VERSION
}

/// Pointer to the crate-owned system-id scratch buffer.
#[unsafe(no_mangle)]
pub extern "C" fn harmonics_scratch_ptr() -> *mut u8 {
    SCRATCH.with(|scratch| scratch.get().cast::<u8>())
}

/// Capacity of the system-id scratch buffer in bytes.
#[unsafe(no_mangle)]
pub extern "C" fn harmonics_scratch_capacity() -> u32 {
    SCRATCH_CAPACITY as u32
}

/// A renderer for the stock system named by the first `id_len` UTF-8 bytes
/// of the scratch buffer, or 0 with the last error set.
#[unsafe(no_mangle)]
pub extern "C" fn harmonics_renderer_new(id_len: u32, rate: u32, channels: u32) -> u32 {
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    install_panic_hook();
    clear_error();
    if id_len as usize > SCRATCH_CAPACITY {
        set_error(format!(
            "system id length {id_len} exceeds scratch capacity {SCRATCH_CAPACITY}"
        ));
        return 0;
    }
    if id_len == 0 {
        set_error("empty system id");
        return 0;
    }
    let bytes = SCRATCH.with(|scratch| {
        // SAFETY: the calling thread is the only user of its scratch bytes
        // between exports, and `id_len <= SCRATCH_CAPACITY`.
        unsafe { &(&*scratch.get())[..id_len as usize] }.to_vec()
    });
    let Ok(id) = std::str::from_utf8(&bytes) else {
        set_error("system id is not UTF-8");
        return 0;
    };
    let renderer = match Renderer::new(id, rate, channels) {
        Ok(r) => r,
        Err(e) => {
            set_error(e);
            return 0;
        }
    };
    let handle = REGISTRY.with(|registry| registry.borrow_mut().insert(renderer));
    match handle {
        Some(handle) => handle,
        None => {
            set_error("renderer registry is full");
            0
        }
    }
}

/// The renderer's zero-initialized planar buffer (`f64`, channel `c` at
/// offset `c * BLOCK`), or null on a bad handle.
#[unsafe(no_mangle)]
pub extern "C" fn harmonics_renderer_buffer_ptr(handle: u32) -> *mut f64 {
    clear_error();
    let ptr = REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        registry
            .valid_slot(handle)
            .and_then(|slot| slot.renderer.as_mut())
            .map(|renderer| renderer.buffer.as_mut_ptr())
    });
    match ptr {
        Some(ptr) => ptr,
        None => {
            set_error(format!("invalid renderer handle {handle}"));
            std::ptr::null_mut()
        }
    }
}

/// The renderer's latency in frames, or negative on a bad handle.
#[unsafe(no_mangle)]
pub extern "C" fn harmonics_renderer_latency_frames(handle: u32) -> i32 {
    clear_error();
    let latency = REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        registry
            .valid_slot(handle)
            .and_then(|slot| slot.renderer.as_ref())
            .map(|renderer| i32::try_from(renderer.latency_frames()).unwrap_or(i32::MAX))
    });
    match latency {
        Some(latency) => latency,
        None => {
            set_error(format!("invalid renderer handle {handle}"));
            -1
        }
    }
}

/// Process the first `frames` frames (1..=1024) of each channel in place in
/// the renderer's buffer. 0: done; -1: refused or failed, the last error
/// says why.
#[unsafe(no_mangle)]
pub extern "C" fn harmonics_renderer_process(handle: u32, frames: u32) -> i32 {
    clear_error();
    let frames = frames as usize;
    if !(1..=BLOCK).contains(&frames) {
        set_error(format!("frame count {frames} outside 1..={BLOCK}"));
        return -1;
    }
    let Some((index, generation)) = Registry::decode(handle) else {
        set_error(format!("invalid renderer handle {handle}"));
        return -1;
    };
    let mut renderer = REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        let slot = registry.slots.get_mut(index)?;
        if slot.generation != generation {
            return None;
        }
        slot.renderer.take()
    });
    let Some(mut renderer) = renderer.take() else {
        set_error(format!("invalid renderer handle {handle}"));
        return -1;
    };
    let result = renderer.process(frames);
    let restored = REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        if let Some(slot) = registry.slots.get_mut(index)
            && slot.generation == generation
            && slot.renderer.is_none()
        {
            slot.renderer = Some(renderer);
            return true;
        }
        false
    });
    if !restored {
        set_error("renderer handle changed during processing");
        return -1;
    }
    match result {
        Ok(()) => 0,
        Err(e) => {
            set_error(e);
            -1
        }
    }
}

/// Free a renderer: 0 on success; -1 on a bad or already freed handle.
#[unsafe(no_mangle)]
pub extern "C" fn harmonics_renderer_free(handle: u32) -> i32 {
    clear_error();
    let removed = REGISTRY.with(|registry| {
        let mut registry = registry.borrow_mut();
        let (index, generation) = Registry::decode(handle)?;
        let slot = registry.slots.get_mut(index)?;
        if slot.generation != generation {
            return None;
        }
        let renderer = slot.renderer.take()?;
        if slot.generation == u16::MAX {
            // The next generation would wrap: retire permanently.
            slot.retired = true;
        }
        Some(renderer)
    });
    match removed {
        Some(renderer) => {
            drop(renderer);
            0
        }
        None => {
            set_error(format!("invalid renderer handle {handle}"));
            -1
        }
    }
}

/// The last error's UTF-8 bytes (valid until the next call), see
/// [`harmonics_last_error_len`].
#[unsafe(no_mangle)]
pub extern "C" fn harmonics_last_error_ptr() -> *const u8 {
    LAST_ERROR.with(|last| last.borrow().as_ptr())
}

/// The last error's length in bytes (0: none).
#[unsafe(no_mangle)]
pub extern "C" fn harmonics_last_error_len() -> usize {
    LAST_ERROR.with(|last| last.borrow().len())
}

#[cfg(test)]
mod tests;

//! Native tests through the exported C ABI, the browser's own calls.

use super::*;
use std::f64::consts::TAU;

fn last_error() -> String {
    let (ptr, len) = (harmonics_last_error_ptr(), harmonics_last_error_len());
    if len == 0 {
        return String::new();
    }
    assert!(!ptr.is_null(), "error pointer is null with len {len}");
    // SAFETY: the export's contract: `len` bytes at `ptr` until the next call.
    String::from_utf8(unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec()).unwrap()
}

fn write_scratch(bytes: &[u8]) {
    let ptr = harmonics_scratch_ptr();
    assert!(!ptr.is_null(), "scratch pointer is null");
    let capacity = harmonics_scratch_capacity() as usize;
    assert!(bytes.len() <= capacity);
    // SAFETY: the crate-owned scratch buffer has `capacity` writable bytes,
    // and no other reference is used here.
    unsafe { std::slice::from_raw_parts_mut(ptr, capacity)[..bytes.len()].copy_from_slice(bytes) };
}

fn new(system: &str, rate: u32, channels: u32) -> u32 {
    write_scratch(system.as_bytes());
    harmonics_renderer_new(system.len() as u32, rate, channels)
}

fn new_bytes(bytes: &[u8], rate: u32, channels: u32) -> u32 {
    write_scratch(bytes);
    harmonics_renderer_new(bytes.len() as u32, rate, channels)
}

/// Write planar input for `frames` into the renderer's fixed buffer.
fn load(handle: u32, input: &[f64], channels: usize, frames: usize, start: usize) {
    let ptr = harmonics_renderer_buffer_ptr(handle);
    assert!(!ptr.is_null(), "buffer pointer is null: {}", last_error());
    // SAFETY: the renderer owns `MAX_CHANNELS * BLOCK` samples, and no other
    // reference uses them here.
    let buffer = unsafe { std::slice::from_raw_parts_mut(ptr, MAX_CHANNELS as usize * BLOCK) };
    for c in 0..channels {
        buffer[c * BLOCK..c * BLOCK + frames]
            .copy_from_slice(&input[c * (input.len() / channels) + start..][..frames]);
    }
}

/// Read planar output for `frames` from the renderer's fixed buffer.
fn store(handle: u32, out: &mut [f64], channels: usize, frames: usize, start: usize) {
    let ptr = harmonics_renderer_buffer_ptr(handle);
    assert!(!ptr.is_null(), "buffer pointer is null: {}", last_error());
    // SAFETY: as in `load`.
    let buffer = unsafe { std::slice::from_raw_parts(ptr, MAX_CHANNELS as usize * BLOCK) };
    let total = out.len() / channels;
    for c in 0..channels {
        out[c * total + start..c * total + start + frames]
            .copy_from_slice(&buffer[c * BLOCK..c * BLOCK + frames]);
    }
}

/// Two tones and a loud burst, different on each channel, planar.
fn tone(rate: u32, frames: usize, channels: usize) -> Vec<f64> {
    let mut out = Vec::with_capacity(frames * channels);
    for c in 0..channels {
        for i in 0..frames {
            let t = i as f64 / f64::from(rate);
            let loud = if (frames / 2..frames / 2 + 2_000).contains(&i) {
                0.9
            } else {
                0.25
            };
            out.push(loud * (TAU * 220.0 * t + c as f64).sin() + 0.1 * (TAU * 3_100.0 * t).sin());
        }
    }
    out
}

/// The fixed one-second signal shared with `smoke.mjs`. Integer-only so the
/// input bits are identical on native and wasm.
fn signal_sample(i: usize, c: usize) -> f64 {
    let a = (i as u32)
        .wrapping_mul(1_103_515_245)
        .wrapping_add(12_345)
        .wrapping_add((c as u32).wrapping_mul(2_654_435_761));
    let b = a.wrapping_mul(1_103_515_245).wrapping_add(12_345);
    let u = f64::from(b >> 8) / 16_777_216.0;
    let phase = ((i + c * 137) % 500) as f64 / 250.0 - 1.0;
    0.25 * (u * 2.0 - 1.0) + 0.3 * phase
}

fn fixed_signal(rate: u32, channels: usize) -> Vec<f64> {
    let frames = rate as usize;
    let mut out = Vec::with_capacity(frames * channels);
    for c in 0..channels {
        for i in 0..frames {
            out.push(signal_sample(i, c));
        }
    }
    out
}

/// Render `input` through the ABI using `sizes` repeating call lengths (each
/// at most `BLOCK`; the final chunk is clipped to the remaining frames).
fn render_sizes(
    system: &str,
    rate: u32,
    channels: u32,
    input: &[f64],
    sizes: &[usize],
) -> Vec<f64> {
    let r = new(system, rate, channels);
    assert_ne!(r, 0, "{system}: {}", last_error());
    let ch = channels as usize;
    let frames = input.len() / ch;
    let mut out = vec![0.0; input.len()];
    let mut start = 0;
    let mut step = 0;
    while start < frames {
        let want = sizes[step % sizes.len()];
        let n = want.min(frames - start);
        assert!((1..=BLOCK).contains(&n));
        load(r, input, ch, n, start);
        let status = harmonics_renderer_process(r, n as u32);
        assert_eq!(status, 0, "{system}: {}", last_error());
        store(r, &mut out, ch, n, start);
        start += n;
        step += 1;
    }
    assert_eq!(harmonics_renderer_free(r), 0);
    out
}

/// Render in whole 1024-frame blocks, partial last block.
fn render(system: &str, rate: u32, channels: u32, input: &[f64]) -> Vec<f64> {
    render_sizes(system, rate, channels, input, &[BLOCK])
}

/// A live renderer accepts a nonzero finite chunk and produces finite,
/// nonzero output. Used after every rejected request.
fn assert_live_render(handle: u32, channels: u32, seed: usize) {
    let ch = channels as usize;
    let frames = 64;
    write_finite(handle, ch, frames, seed);
    let status = harmonics_renderer_process(handle, frames as u32);
    assert_eq!(status, 0, "live render failed: {}", last_error());
    assert_eq!(last_error(), "");
    let ptr = harmonics_renderer_buffer_ptr(handle);
    assert!(!ptr.is_null());
    // SAFETY: the renderer owns this buffer.
    let buffer = unsafe { std::slice::from_raw_parts(ptr, MAX_CHANNELS as usize * BLOCK) };
    let mut energy = 0.0;
    for c in 0..ch {
        for &s in &buffer[c * BLOCK..c * BLOCK + frames] {
            assert!(s.is_finite(), "live render produced non-finite output");
            energy += s * s;
        }
    }
    assert!(energy > 0.0, "live render was silent");
}

fn write_finite(handle: u32, channels: usize, frames: usize, seed: usize) {
    let ptr = harmonics_renderer_buffer_ptr(handle);
    assert!(!ptr.is_null());
    // SAFETY: the renderer owns this buffer.
    let buffer = unsafe { std::slice::from_raw_parts_mut(ptr, MAX_CHANNELS as usize * BLOCK) };
    for c in 0..channels {
        for i in 0..frames {
            let n = seed + i + c * 97;
            buffer[c * BLOCK + i] = 0.4 * ((n as f64) * 0.071).sin();
        }
    }
}

/// The renderer's whole planar buffer, as raw bits.
fn buffer_bits(handle: u32) -> Vec<u64> {
    let ptr = harmonics_renderer_buffer_ptr(handle);
    assert!(!ptr.is_null(), "buffer pointer is null: {}", last_error());
    // SAFETY: the renderer owns this buffer.
    let buffer = unsafe { std::slice::from_raw_parts(ptr, MAX_CHANNELS as usize * BLOCK) };
    buffer.iter().map(|s| s.to_bits()).collect()
}

/// Run a call that must be rejected and assert it left every `live`
/// renderer's whole buffer bit for bit as it was. Returns the call's result
/// and the last error, read before the buffers are checked (reading a buffer
/// pointer clears the error).
fn rejected<T>(live: &[u32], call: impl FnOnce() -> T) -> (T, String) {
    let before: Vec<_> = live.iter().map(|&h| buffer_bits(h)).collect();
    let out = call();
    let error = last_error();
    for (&h, bits) in live.iter().zip(&before) {
        assert_eq!(
            &buffer_bits(h),
            bits,
            "rejected call changed renderer {h}'s buffer"
        );
    }
    (out, error)
}

/// Drive `test` and `control` with the same fresh chunk and assert their
/// continuations match bit for bit on every channel.
fn assert_same_continuation(test: u32, control: u32, seed: usize) {
    let channels = 2;
    let frames = 64 + seed % 37;
    write_finite(test, channels, frames, seed);
    write_finite(control, channels, frames, seed);
    assert_eq!(
        harmonics_renderer_process(test, frames as u32),
        0,
        "{}",
        last_error()
    );
    assert_eq!(
        harmonics_renderer_process(control, frames as u32),
        0,
        "{}",
        last_error()
    );
    let pt = harmonics_renderer_buffer_ptr(test);
    let pc = harmonics_renderer_buffer_ptr(control);
    assert!(!pt.is_null() && !pc.is_null());
    // SAFETY: both renderers own their buffers.
    let (bt, bc) = unsafe {
        (
            std::slice::from_raw_parts(pt, MAX_CHANNELS as usize * BLOCK),
            std::slice::from_raw_parts(pc, MAX_CHANNELS as usize * BLOCK),
        )
    };
    for c in 0..channels {
        for i in 0..frames {
            assert_eq!(
                bt[c * BLOCK + i].to_bits(),
                bc[c * BLOCK + i].to_bits(),
                "continuation diverged on channel {c}, frame {i} after seed {seed}"
            );
        }
    }
}

/// The stage as `chain/pipeline/build.rs` builds it, driven directly.
fn direct(system: &str, rate: u32, channels: usize, input: &[f64]) -> Vec<f64> {
    let config = &audivane_protocol::harmonics_system(system).unwrap().config;
    let mut stage = Harmonics::try_new(config, f64::from(rate), channels).unwrap();
    stage.set_source_clip(true);
    let mut out = input.to_vec();
    let frames = out.len() / channels;
    if channels == 1 {
        for b in out.chunks_mut(BLOCK) {
            stage.process(&mut [b]);
        }
    } else {
        let (l, r) = out.split_at_mut(frames);
        for (l, r) in l.chunks_mut(BLOCK).zip(r.chunks_mut(BLOCK)) {
            stage.process(&mut [l, r]);
        }
    }
    out
}

#[test]
fn the_abi_version_is_two() {
    assert_eq!(harmonics_abi_version(), 2);
}

#[test]
fn scratch_buffer_is_crate_owned_and_byte_sized() {
    let ptr = harmonics_scratch_ptr();
    assert!(!ptr.is_null());
    assert_eq!(harmonics_scratch_capacity() as usize, SCRATCH_CAPACITY);
    assert_eq!(SCRATCH_CAPACITY, 64);
    assert_ne!(
        harmonics_scratch_ptr() as *const u8,
        harmonics_last_error_ptr()
    );
}

#[test]
fn bad_construction_requests_are_refused_and_a_live_renderer_still_works() {
    // One live renderer spans every rejected request; an untouched control
    // follows the same audio so any state corruption shows up bit for bit.
    let test = new("set_amp", 48_000, 2);
    let control = new("set_amp", 48_000, 2);
    assert_ne!(test, 0, "{}", last_error());
    assert_ne!(control, 0, "{}", last_error());
    let mut seed = 0_usize;

    // Bad id length: just over the scratch capacity, and the largest u32.
    for len in [SCRATCH_CAPACITY as u32 + 1, u32::MAX] {
        let (bad, error) = rejected(&[test, control], || harmonics_renderer_new(len, 48_000, 2));
        assert_eq!(bad, 0);
        assert!(error.contains("length"), "{error}");
        seed += 1;
        assert_same_continuation(test, control, seed);
    }

    // Empty id, unknown id, non-UTF-8 id.
    let (bad, error) = rejected(&[test, control], || new_bytes(&[], 48_000, 2));
    assert_eq!(bad, 0);
    assert!(error.contains("empty"), "{error}");
    seed += 1;
    assert_same_continuation(test, control, seed);

    for (system, want) in [
        ("class_d_amp", "unsupported system"),
        ("SET_AMP", "unsupported system"),
        ("set_amp\0", "unsupported system"),
    ] {
        let (bad, error) = rejected(&[test, control], || new(system, 48_000, 2));
        assert_eq!(bad, 0);
        assert!(error.contains(want), "{error}");
        seed += 1;
        assert_same_continuation(test, control, seed);
    }

    let bad_utf8 = [0xff_u8, 0xfe];
    let (bad, error) = rejected(&[test, control], || new_bytes(&bad_utf8, 48_000, 2));
    assert_eq!(bad, 0);
    assert!(error.contains("UTF-8"), "{error}");
    seed += 1;
    assert_same_continuation(test, control, seed);

    for (rate, channels, want) in [
        (0, 2, "sample rate"),
        (96_000, 2, "sample rate"),
        (44_000, 2, "sample rate"),
        (48_000, 3, "channel count"),
        (48_000, 0, "channel count"),
    ] {
        let (bad, error) = rejected(&[test, control], || new("set_amp", rate, channels));
        assert_eq!(bad, 0);
        assert!(error.contains(want), "{error}");
        seed += 1;
        assert_same_continuation(test, control, seed);
    }

    assert_eq!(harmonics_renderer_free(test), 0);
    assert_eq!(harmonics_renderer_free(control), 0);
}

#[test]
fn bad_handles_are_refused_and_live_handles_still_render() {
    // Every rejected call must leave both live buffers untouched, and `live`
    // must then continue bit for bit like an untouched control.
    let live = new("set_amp", 48_000, 2);
    let control = new("set_amp", 48_000, 2);
    assert_ne!(live, 0);
    assert_ne!(control, 0);
    let both = [live, control];

    // Foreign handle.
    let foreign = 0xDEAD_BEEF;
    assert_ne!(foreign, live);
    assert_ne!(foreign, control);
    let (ptr, error) = rejected(&both, || harmonics_renderer_buffer_ptr(foreign));
    assert!(ptr.is_null());
    assert!(error.contains("handle"), "{error}");
    assert_same_continuation(live, control, 10);
    let (latency, _) = rejected(&both, || harmonics_renderer_latency_frames(foreign));
    assert!(latency < 0);
    assert_same_continuation(live, control, 11);
    let (status, _) = rejected(&both, || harmonics_renderer_process(foreign, 16));
    assert_eq!(status, -1);
    assert_same_continuation(live, control, 12);
    let (status, _) = rejected(&both, || harmonics_renderer_free(foreign));
    assert_eq!(status, -1);
    assert_same_continuation(live, control, 13);

    // Stale handle after free, and double free.
    let stale = new("class_a_ss_amp", 48_000, 2);
    assert_ne!(stale, 0);
    assert_eq!(harmonics_renderer_free(stale), 0);
    let (status, error) = rejected(&both, || harmonics_renderer_process(stale, 16));
    assert_eq!(status, -1);
    assert!(error.contains("handle"), "{error}");
    assert_same_continuation(live, control, 14);
    let (status, _) = rejected(&both, || harmonics_renderer_free(stale));
    assert_eq!(status, -1);
    assert_same_continuation(live, control, 15);
    let (ptr, _) = rejected(&both, || harmonics_renderer_buffer_ptr(stale));
    assert!(ptr.is_null());
    assert_same_continuation(live, control, 16);
    let (latency, _) = rejected(&both, || harmonics_renderer_latency_frames(stale));
    assert!(latency < 0);
    assert_same_continuation(live, control, 17);

    // Reused slot: a fresh handle must differ from the freed one, and the
    // stale handle is still refused without touching the new renderer.
    let fresh = new("class_a_ss_amp", 44_100, 1);
    assert_ne!(fresh, 0);
    assert_ne!(fresh, stale, "reused slot kept the old handle");
    let (status, _) = rejected(&[live, control, fresh], || {
        harmonics_renderer_process(stale, 8)
    });
    assert_eq!(status, -1);
    assert_same_continuation(live, control, 18);
    assert_live_render(fresh, 1, 19);
    assert_eq!(harmonics_renderer_free(fresh), 0);
    assert_eq!(harmonics_renderer_free(live), 0);
    assert_eq!(harmonics_renderer_free(control), 0);
}

#[test]
fn generation_wrap_retires_the_slot_and_never_reissues_old_handles() {
    let old = new("set_amp", 48_000, 2);
    assert_ne!(old, 0, "{}", last_error());
    let old_index = Registry::decode(old).expect("old handle").0;

    // Bring the slot's generation to the last encodable value. The previous
    // handle is now stale while the current handle still renders.
    let at_max = set_slot_generation_for_test(old, u16::MAX).expect("live slot");
    assert_ne!(at_max, old);
    assert_eq!(harmonics_renderer_process(old, 8), -1);
    assert!(last_error().contains("handle"), "{}", last_error());
    assert!(harmonics_renderer_buffer_ptr(old).is_null());
    assert!(harmonics_renderer_latency_frames(old) < 0);
    assert_eq!(harmonics_renderer_free(old), -1);
    assert_live_render(at_max, 2, 30);

    // Freeing the last generation retires the slot permanently.
    assert_eq!(harmonics_renderer_free(at_max), 0);
    assert_eq!(harmonics_renderer_process(at_max, 8), -1);
    assert_eq!(harmonics_renderer_free(at_max), -1);
    let (generation, retired, occupied) = REGISTRY
        .with(|registry| registry.borrow().slot_info(at_max))
        .unwrap();
    assert_eq!(generation, u16::MAX);
    assert!(retired);
    assert!(!occupied);

    // A new renderer gets another slot; neither old handle is reissued.
    let fresh = new("set_amp", 48_000, 2);
    assert_ne!(fresh, 0, "{}", last_error());
    assert_ne!(Registry::decode(fresh).unwrap().0, old_index);
    assert_eq!(harmonics_renderer_process(old, 8), -1);
    assert_eq!(harmonics_renderer_process(at_max, 8), -1);
    assert_live_render(fresh, 2, 31);
    assert_eq!(harmonics_renderer_free(fresh), 0);

    // Freeing and creating again still never reissues the retired slot.
    let another = new("class_a_ss_amp", 44_100, 1);
    assert_ne!(another, 0, "{}", last_error());
    assert_ne!(Registry::decode(another).unwrap().0, old_index);
    assert_live_render(another, 1, 32);
    assert_eq!(harmonics_renderer_free(another), 0);

    // One below the limit: freeing generation 65534 leaves the slot reusable,
    // and the next handle gets generation 65535.
    let below = new("set_amp", 48_000, 2);
    assert_ne!(below, 0, "{}", last_error());
    let below_index = Registry::decode(below).unwrap().0;
    let near = set_slot_generation_for_test(below, u16::MAX - 1).expect("live slot");
    assert_eq!(harmonics_renderer_free(near), 0);
    let (generation, retired, occupied) = REGISTRY
        .with(|registry| registry.borrow().slot_info(near))
        .unwrap();
    assert_eq!(generation, u16::MAX - 1);
    assert!(!retired);
    assert!(!occupied);
    let reused = new("set_amp", 48_000, 2);
    assert_ne!(reused, 0, "{}", last_error());
    let (index, generation) = Registry::decode(reused).unwrap();
    assert_eq!(index, below_index);
    assert_eq!(generation, u16::MAX);
    assert_live_render(reused, 2, 33);
    assert_eq!(harmonics_renderer_free(reused), 0);
}

#[test]
fn bad_process_requests_are_refused_and_state_is_intact() {
    let input = tone(48_000, 2048, 2);
    let test = new("set_amp", 48_000, 2);
    let control = new("set_amp", 48_000, 2);
    assert_ne!(test, 0);
    assert_ne!(control, 0);

    // Drive both with the first 1024 frames.
    load(test, &input, 2, BLOCK, 0);
    load(control, &input, 2, BLOCK, 0);
    assert_eq!(harmonics_renderer_process(test, BLOCK as u32), 0);
    assert_eq!(harmonics_renderer_process(control, BLOCK as u32), 0);

    // Rejected frame counts: each leaves both buffers untouched, and the
    // state then continues bit for bit like the control.
    for (i, frames) in [0_u32, 1025, u32::MAX].into_iter().enumerate() {
        let (status, error) = rejected(&[test, control], || {
            harmonics_renderer_process(test, frames)
        });
        assert_eq!(status, -1);
        assert!(error.contains("frame count"), "{error}");
        assert_same_continuation(test, control, 20 + i);
    }

    // Non-finite input: NaN, +inf, -inf, poisoned on each channel
    // separately, including the last active sample of channel 2. Each is
    // refused before touching state; the buffer stays exactly as loaded and a
    // valid chunk then continues bit-for-bit like the control renderer.
    let placements = [(0_usize, false), (1, false), (1, true)];
    for (index, bad) in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY]
        .into_iter()
        .enumerate()
    {
        for (placement, (poison_channel, at_last)) in placements.into_iter().enumerate() {
            let frames = 53 + index;
            let poison_frame = if at_last { frames - 1 } else { 7 + index };

            // Load the same finite input into test and control.
            for handle in [test, control] {
                let ptr = harmonics_renderer_buffer_ptr(handle);
                assert!(!ptr.is_null());
                // SAFETY: handle owns its buffer.
                let buffer =
                    unsafe { std::slice::from_raw_parts_mut(ptr, MAX_CHANNELS as usize * BLOCK) };
                for c in 0..2 {
                    for i in 0..frames {
                        let n = index * 101 + placement * 37 + i + c * 211;
                        buffer[c * BLOCK + i] = 0.3 * ((n as f64) * 0.053).sin();
                    }
                }
            }

            // Poison only the selected sample on the test renderer.
            let ptr = harmonics_renderer_buffer_ptr(test);
            assert!(!ptr.is_null());
            // SAFETY: test owns the buffer.
            let buffer =
                unsafe { std::slice::from_raw_parts_mut(ptr, MAX_CHANNELS as usize * BLOCK) };
            buffer[poison_channel * BLOCK + poison_frame] = bad;

            let test_before = buffer_bits(test);
            let control_before = buffer_bits(control);

            // Refusal happens before state changes; the whole buffer is
            // unchanged, including the poison bits and the control.
            assert_eq!(harmonics_renderer_process(test, frames as u32), -1);
            let error = last_error();
            assert!(error.contains("non-finite input"), "{error}");
            assert!(
                error.contains(&format!("channel {poison_channel}, frame {poison_frame}")),
                "{error}"
            );
            assert_eq!(
                buffer_bits(test),
                test_before,
                "rejected {bad:?} touched buffer"
            );
            assert_eq!(
                buffer_bits(control),
                control_before,
                "control buffer changed"
            );

            // Followed by a successful render on both test and control with
            // the same fresh chunk.
            let chunk = 128 + index * 17 + placement;
            let seed = 100 + index * 10 + placement;
            write_finite(test, 2, chunk, seed);
            write_finite(control, 2, chunk, seed);
            assert_eq!(harmonics_renderer_process(test, chunk as u32), 0);
            assert_eq!(harmonics_renderer_process(control, chunk as u32), 0);
            let pt = harmonics_renderer_buffer_ptr(test);
            let pc = harmonics_renderer_buffer_ptr(control);
            // SAFETY: both own their buffers.
            let (bt, bc) = unsafe {
                (
                    std::slice::from_raw_parts(pt, 2 * BLOCK),
                    std::slice::from_raw_parts(pc, 2 * BLOCK),
                )
            };
            for ch in 0..2 {
                for i in 0..chunk {
                    assert_eq!(
                        bt[ch * BLOCK + i].to_bits(),
                        bc[ch * BLOCK + i].to_bits(),
                        "state diverged after rejecting {bad:?} at channel {poison_channel}, frame {poison_frame}"
                    );
                }
            }
        }
    }

    assert_eq!(harmonics_renderer_free(test), 0);
    assert_eq!(harmonics_renderer_free(control), 0);
}

#[test]
fn block_split_consistency_1024_vs_mixed_sizes() {
    for system in SYSTEMS {
        for (rate, channels) in [(44_100, 1), (44_100, 2), (48_000, 1), (48_000, 2)] {
            let frames = BLOCK * 3 + 333;
            let input = fixed_signal(rate, channels as usize)
                .into_iter()
                .take(frames * channels as usize)
                .collect::<Vec<_>>();
            let whole = render(system, rate, channels, &input);
            let mixed = render_sizes(
                system,
                rate,
                channels,
                &input,
                &[700, 324, 1000, 24, 512, 512, 1, 1023, 1024, 256, 768],
            );
            assert_eq!(
                whole.len(),
                mixed.len(),
                "{system} {rate} x{channels} length"
            );
            for (i, (a, b)) in whole.iter().zip(&mixed).enumerate() {
                assert_eq!(
                    a.to_bits(),
                    b.to_bits(),
                    "{system} {rate} x{channels}: sample {i} differs: {a} vs {b}"
                );
            }
        }
    }
}

#[test]
fn wet_differs_from_dry() {
    for system in SYSTEMS {
        for (rate, channels) in [(44_100, 1), (44_100, 2), (48_000, 1), (48_000, 2)] {
            let input = fixed_signal(rate, channels as usize);
            let probe = new(system, rate, channels);
            assert_ne!(probe, 0, "{}", last_error());
            let latency = harmonics_renderer_latency_frames(probe);
            assert!(
                latency >= 0,
                "{system} {rate} x{channels}: latency {latency}"
            );
            assert_eq!(harmonics_renderer_free(probe), 0);
            let latency = latency as usize;
            let wet = render(system, rate, channels, &input);
            let frames = rate as usize;
            let ch = channels as usize;
            assert!(latency < frames);
            let mut sum = 0.0;
            let mut peak = 0.0_f64;
            for c in 0..ch {
                for i in 0..frames - latency {
                    let a = wet[c * frames + latency + i];
                    let b = input[c * frames + i];
                    let d = (a - b).abs();
                    peak = peak.max(d);
                    sum += d * d;
                }
            }
            let count = ((frames - latency) * ch) as f64;
            let rms = (sum / count).sqrt();
            assert!(
                peak > 1e-3 && rms > 1e-4,
                "{system} {rate} x{channels}: wet matches dry (peak {peak:e}, rms {rms:e})"
            );
        }
    }
}

#[test]
fn every_allowed_system_renders_finite_sound_like_the_stage_itself() {
    for system in SYSTEMS {
        for (rate, channels) in [(44_100, 2), (48_000, 2), (48_000, 1)] {
            let frames = rate as usize / 4 + 333;
            let input = tone(rate, frames, channels);
            let out = render(system, rate, channels as u32, &input);
            assert!(out.iter().all(|s| s.is_finite()), "{system} {rate}");
            let energy: f64 = out.iter().map(|s| s * s).sum();
            assert!(energy > 1.0, "{system} {rate} x{channels}: silent");
            let reference = direct(system, rate, channels, &input);
            assert!(
                out.iter()
                    .zip(&reference)
                    .all(|(a, b)| a.to_bits() == b.to_bits()),
                "{system} {rate} x{channels}: differs from the stage"
            );
        }
    }
}

#[test]
fn renders_repeat_bit_for_bit_and_report_a_stable_latency() {
    let input = tone(48_000, 10_000, 2);
    let a = render_sizes("set_amp", 48_000, 2, &input, &[BLOCK]);
    let b = render_sizes("set_amp", 48_000, 2, &input, &[384, 640]);
    assert!(a.iter().zip(&b).all(|(x, y)| x.to_bits() == y.to_bits()));
    let c = render_sizes("set_amp", 48_000, 2, &input, &[BLOCK]);
    assert!(a.iter().zip(&c).all(|(x, y)| x.to_bits() == y.to_bits()));
    for system in SYSTEMS {
        let r = new(system, 44_100, 2);
        let latency = harmonics_renderer_latency_frames(r);
        assert!(latency >= 0);
        let config = &audivane_protocol::harmonics_system(system).unwrap().config;
        let mut stage = Harmonics::try_new(config, 44_100.0, 2).unwrap();
        stage.set_source_clip(true);
        assert_eq!(latency as usize, stage.latency_frames());
        assert_eq!(harmonics_renderer_free(r), 0);
    }
}

#[test]
fn reference_outputs_when_dir_set() {
    let Ok(dir) = std::env::var("HARMONICS_WASM_REFERENCE_DIR") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    std::fs::create_dir_all(&dir).unwrap();
    for system in SYSTEMS {
        for rate in RATES {
            for channels in 1..=MAX_CHANNELS {
                let input = fixed_signal(rate, channels as usize);
                let out = render(system, rate, channels, &input);
                let path = dir.join(format!("{system}_{rate}_{channels}ch.f64"));
                let mut bytes = Vec::with_capacity(out.len() * 8);
                for sample in &out {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
                std::fs::write(&path, bytes).unwrap();
            }
        }
    }
}

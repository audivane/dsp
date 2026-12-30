//! The random engine the vendored Signalsmith Stretch uses for time factors
//! above `maxCleanStretch`: `std::default_random_engine` (libstdc++'s
//! `minstd_rand0`) and `std::uniform_real_distribution<double>`
//! (`std::generate_canonical`). The pitch path never draws from it, and the
//! time-stretch path only does above 2x (below 0.5x speed), or on the first
//! block of a stream while its spectrum is still zero.

const MODULUS: u64 = 2_147_483_647;
const MULTIPLIER: u64 = 16_807;
const MIN: u32 = 1;
const MAX: u32 = 2_147_483_646;

/// libstdc++'s `minstd_rand0` (`linear_congruential_engine<uint_fast32_t,
/// 16807, 0, 2147483647>`), including its seed rule (a zero seed becomes 1).
#[derive(Clone, Copy, Debug)]
pub(super) struct RandomEngine {
    state: u32,
}

impl RandomEngine {
    /// The default seed of `std::random_device{}()`: a fresh value per
    /// instance, from the clock, address space and a process counter.
    pub(super) fn new() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos() as u64);
        let stack = &nanos as *const u64 as u64;
        let seq = NEXT.fetch_add(1, Ordering::Relaxed) as u64;
        let mut seed = nanos ^ stack.rotate_left(17) ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        seed ^= seed >> 33;
        seed = seed.wrapping_mul(0xff51_afd7_ed55_8ccd);
        seed ^= seed >> 33;
        let state = seed % MODULUS;
        // linear_congruential_engine zero-seed rule when c % m == 0.
        let state = if state == 0 { 1 } else { state } as u32;
        Self { state }
    }

    #[inline]
    pub(super) fn next_u32(&mut self) -> u32 {
        let next = (u64::from(self.state) * MULTIPLIER) % MODULUS;
        self.state = next as u32;
        self.state
    }

    /// `std::generate_canonical<double, 53>` as libstdc++ computes it for
    /// this engine (range 2147483646 < 2^30, so two draws).
    fn canonical(&mut self) -> f64 {
        const RANGE: f64 = (MAX - MIN + 1) as f64; // 2147483646, exact
        let mut sum = 0.0f64;
        let mut tmp = 1.0f64;
        for _ in 0..2 {
            let x = f64::from(self.next_u32() - MIN);
            sum += x * tmp;
            tmp *= RANGE;
        }
        let mut ret = sum / tmp;
        if ret >= 1.0 {
            ret = f64::from_bits(1.0f64.to_bits() - 1);
        }
        ret
    }

    /// `std::uniform_real_distribution<double>(a, b)(engine)`.
    #[inline]
    pub(super) fn uniform(&mut self, a: f64, b: f64) -> f64 {
        self.canonical() * (b - a) + a
    }
}

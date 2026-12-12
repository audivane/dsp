use audivane_protocol::ipc::CpuStage;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// A callback measurement made off the playback thread.
#[derive(Clone, Debug)]
pub struct HarmonicsPrice {
    pub micros: Arc<AtomicU64>,
    pub share_per_microsecond: f64,
}

impl HarmonicsPrice {
    fn share(&self) -> Option<f64> {
        let value = f64::from_bits(self.micros.load(Ordering::Relaxed));
        value
            .is_finite()
            .then_some(value * self.share_per_microsecond)
    }
}

/// Cost of the built route. A/B renders both sides of the comparison.
#[derive(Default)]
pub struct SwapLoad {
    pub base: f64,
    pub dominant_base: Option<(CpuStage, f64)>,
    pub inline: [Option<HarmonicsPrice>; 2],
    pub worker: [Option<HarmonicsPrice>; 2],
    pub high_solver_pinned: bool,
    pub inline_floor: bool,
}

impl SwapLoad {
    fn harmonics(&self, workers: [bool; 2]) -> Option<f64> {
        workers
            .into_iter()
            .enumerate()
            .try_fold(0.0, |sum, (side, worker)| {
                let share = |prices: &[Option<HarmonicsPrice>; 2]| {
                    prices[side]
                        .as_ref()
                        .map_or(Some(0.0), HarmonicsPrice::share)
                };
                let cost = if worker {
                    let work = share(&self.worker)?;
                    if self.inline_floor {
                        work.max(share(&self.inline)?)
                    } else {
                        work
                    }
                } else {
                    share(&self.inline)?
                };
                Some(sum + cost)
            })
    }

    pub fn share(&self, workers: [bool; 2]) -> f64 {
        // A chain whose callback has yet to be probed takes the serial path.
        self.harmonics(workers)
            .map_or(f64::INFINITY, |harmonics| self.base + harmonics)
    }

    pub fn projection(&self, workers: [bool; 2]) -> (Option<f64>, Option<CpuStage>, bool) {
        let harmonics = self.harmonics(workers);
        let dominant = match (harmonics, self.dominant_base) {
            (None, _) => Some(CpuStage::Harmonics),
            (Some(share), base) if share > base.map_or(0.0, |(_, cost)| cost) => {
                Some(CpuStage::Harmonics)
            }
            (_, base) => base.map(|(stage, _)| stage),
        };
        (
            harmonics.map(|share| self.base + share),
            dominant,
            self.high_solver_pinned,
        )
    }
}

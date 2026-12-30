use audivane_protocol::ipc::{CpuProjection, CpuStage};
use std::sync::atomic::{AtomicU64, Ordering};

/// One coherent publication per landing, without taking a lock in playback.
#[derive(Debug, Default)]
pub(super) struct ProjectionMeter(AtomicU64);

impl ProjectionMeter {
    // The low four bits hold the stage and overload flag, the next 28
    // identify the installed chain, and the upper word holds the load.
    fn tag(identity: u64) -> u64 {
        let stream = (identity >> 32).wrapping_mul(0x9e37_79b9);
        ((identity ^ stream) & 0x0fff_ffff) << 4
    }

    pub(super) fn publish(&self, identity: u64, projection: Option<CpuProjection>) {
        let bits = projection.map_or(0, |projection| {
            let stage = match projection.dominant_stage {
                CpuStage::Harmonics => 1,
                CpuStage::Upsampling => 2,
                CpuStage::RoomCorrection => 3,
                CpuStage::Binaural => 4,
                CpuStage::Output => 5,
                CpuStage::Codec => 6,
            };
            let load = projection.load.map_or(f32::NAN, |load| load as f32);
            (u64::from(load.to_bits()) << 32)
                | (u64::from(projection.pinned_solver_overload) << 3)
                | Self::tag(identity)
                | stage
        });
        self.0.store(bits, Ordering::Relaxed);
    }

    pub(super) fn read(&self, identity: u64) -> Option<CpuProjection> {
        let bits = self.0.load(Ordering::Relaxed);
        if bits & 0xffff_fff0 != Self::tag(identity) {
            return None;
        }
        let dominant_stage = match bits & 7 {
            1 => CpuStage::Harmonics,
            2 => CpuStage::Upsampling,
            3 => CpuStage::RoomCorrection,
            4 => CpuStage::Binaural,
            5 => CpuStage::Output,
            6 => CpuStage::Codec,
            _ => return None,
        };
        let load = f64::from(f32::from_bits((bits >> 32) as u32));
        Some(CpuProjection {
            load: load.is_finite().then_some(load),
            dominant_stage,
            pinned_solver_overload: bits & 8 != 0,
        })
    }
}

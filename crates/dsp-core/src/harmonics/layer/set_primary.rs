//! Loaded SET primary estimate shared by the fixed-drive and clipping paths.

use crate::harmonics::DC_BLOCK_HZ;
use crate::harmonics::layer::load::EMPHASIS_STATES;
use crate::harmonics::output_stage::OutputFilter;
use audivane_protocol::{ChebyshevLayer, output_stage::OutputStage};
use std::{f64::consts::TAU, sync::Arc};

const FLUSH: f64 = crate::FLUSH_BELOW_2_POW_MINUS_100;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct PrimaryState {
    path: [f64; EMPHASIS_STATES],
    current: f64,
    voltage_memory: f64,
    grid: f64,
    peak: f64,
    grid_peak: f64,
    bass_reference: f64,
    bass_reference_peak: f64,
    bass_dc: (f64, f64),
}

/// Estimate the magnetizing current from the loaded primary divider and a
/// pole set by its inductance. At DC the winding shorts the load, so the
/// current gain relative to the nominal load is (R_s + R_nom) / R_s.
#[derive(Clone, Debug)]
pub(crate) struct PrimaryDrive {
    path: Option<Arc<OutputFilter>>,
    step: f64,
    voltage_step: f64,
    grid_step: f64,
    bass_reference_step: f64,
    peak_decay: f64,
    gain: f64,
    grid_gain: f64,
    polarity: f64,
    bass_hpf: Option<(f64, f64)>,
}

impl PrimaryDrive {
    // The even correction's absolute source swing per unit of grid drive.
    const BASS_LIMIT: f64 = 0.1;

    pub(crate) fn new(
        layer: &ChebyshevLayer,
        stage: &OutputStage,
        rate: f64,
        dc_block: bool,
    ) -> Result<Option<Self>, String> {
        let Some(coupling) = layer
            .load_law
            .and_then(|law| law.primary_cutoff)
            .filter(|&x| x > 0.0)
        else {
            return Ok(None);
        };
        let Some((fc, _)) = stage.core_corners_hz().filter(|_| stage.source_ohm > 0.0) else {
            return Ok(None);
        };
        let gain = coupling * (stage.source_ohm + stage.nominal_ohm) / stage.source_ohm;
        if !gain.is_finite() {
            return Err("nonfinite primary current gain".into());
        }
        let bass_hpf = dc_block.then(|| {
            let k = (0.5 * TAU * DC_BLOCK_HZ.min(0.1 * rate) / rate).tan();
            (1.0 / (1.0 + k), (k - 1.0) / (1.0 + k))
        });
        Ok(Some(Self {
            path: crate::harmonics::layer::flux::transformer::flux_path(stage, fc, rate)?,
            step: -(-TAU * fc / rate).exp_m1(),
            voltage_step: -(-2.0 * TAU * fc / rate).exp_m1(),
            grid_step: -(-TAU * (1.6 * fc) / rate).exp_m1(),
            bass_reference_step: -(-TAU * (7.0 * fc) / rate).exp_m1(),
            peak_decay: (-1.0 / (0.16 * rate)).exp(),
            gain,
            grid_gain: coupling / 0.45,
            polarity: if layer.invert_even { 1.0 } else { -1.0 },
            bass_hpf,
        }))
    }

    pub(crate) fn polarity(&self) -> f64 {
        self.polarity
    }

    pub(crate) fn path_l1(&self) -> f64 {
        self.path.as_ref().map_or(1.0, |p| p.l1())
    }

    /// Current and a band-limited winding voltage (L di/dt), in driven
    /// grid units. The filter history itself stays in input units.
    #[inline(always)]
    pub(crate) fn tick(&self, st: &mut PrimaryState, x: f64, drive: f64) -> (f64, f64) {
        let x = self
            .path
            .as_ref()
            .map_or(x, |p| p.tick(&mut st.path[..p.stride()], x));
        st.current += self.step * (x - st.current);
        st.voltage_memory += self.voltage_step * (st.current - st.voltage_memory);
        let scale = self.gain * drive;
        let current = scale * st.current;
        let voltage = scale * (st.current - st.voltage_memory);
        (current, voltage)
    }

    // The large-signal fit uses a smoothly limited primary current and
    // contracts cutoff headroom as that current approaches saturation.
    const CURRENT_LIMIT_SQUARED: f64 = 1.0 / 1.9;
    const VOLTAGE_SHARE: f64 = 0.5273;
    const HEADROOM_LOSS: f64 = 0.49;

    #[inline(always)]
    pub(crate) fn cutoff_shift(&self, current: f64, voltage: f64) -> (f64, f64) {
        let limited = current / (1.0 + current * current / Self::CURRENT_LIMIT_SQUARED).sqrt();
        let shift = self.polarity * Self::HEADROOM_LOSS * limited * limited;
        (limited + Self::VOLTAGE_SHARE * voltage, shift)
    }

    /// The current limiter has slope at most one. The voltage high pass has
    /// L1 at most two. The headroom shift's slope is bounded at the current limit.
    pub(crate) fn cutoff_lipschitz(&self) -> f64 {
        let shift = 2.0 * Self::HEADROOM_LOSS * Self::CURRENT_LIMIT_SQUARED.sqrt();
        self.gain * (1.0 + 2.0 * Self::VOLTAGE_SHARE + shift)
    }

    /// Incremental even term of the loaded plate's weak-signal response.
    /// The large-signal fit takes over before the grid reaches its edge.
    #[inline(always)]
    pub(crate) fn bass(
        &self,
        st: &mut PrimaryState,
        x: f64,
        drive: f64,
        current: f64,
        voltage: f64,
    ) -> f64 {
        // Keep the peak and filtered grid in input units during Drive Follow.
        // The peak release bridges the half cycles of a bass tone.
        st.grid += self.grid_step * (x - st.grid);
        st.bass_reference += self.bass_reference_step * (x - st.bass_reference);
        st.peak = x.abs().max(st.peak * self.peak_decay);
        st.grid_peak = st.grid.abs().max(st.grid_peak * self.peak_decay);
        st.bass_reference_peak = st
            .bass_reference
            .abs()
            .max(st.bass_reference_peak * self.peak_decay);
        let level = ((0.46 - drive * st.peak) / (0.46 - 0.30)).clamp(0.0, 1.0);
        // Fade outside the fitted range of the primary response. Compare
        // two bass-band peaks, since midband input contributes little to
        // the primary's magnetizing current. The separate level window
        // still responds to the total swing as the tube approaches cutoff.
        let bass_floor = 0.50 * st.bass_reference_peak;
        if level == 0.0 || st.grid_peak <= bass_floor {
            return 0.0;
        }
        let bass = ((st.grid_peak - bass_floor) / (0.18 * st.bass_reference_peak)).min(1.0);
        let grid = (self.grid_gain * drive * st.grid).clamp(-1.0, 1.0);
        let current = current.clamp(-1.0, 1.0);
        let voltage = voltage.clamp(-1.0, 1.0);
        // A residual of the plate-current quadratic, fitted to complex H2.
        // The winding history and low-passed grid make all terms decay
        // through the midband, where the calibrated curve takes over.
        let quadratic = -0.1260 * current * current
            + voltage * (0.6300 * grid - 0.1466 * current - 0.3747 * voltage);
        let smoothstep = |t: f64| t * t * (3.0 - 2.0 * t);
        let window = smoothstep(level) * smoothstep(bass);
        let limit = Self::BASS_LIMIT * drive;
        (self.polarity * window * quadratic).clamp(-limit, limit)
    }

    #[inline(always)]
    pub(crate) fn block_bass(&self, st: &mut PrimaryState, even: f64) -> f64 {
        if let Some((b0, a1)) = self.bass_hpf {
            let y = b0 * (even - st.bass_dc.0) - a1 * st.bass_dc.1;
            st.bass_dc = (even, y);
            y
        } else {
            even
        }
    }

    /// Norm of the absolute swing after the optional DC blocker, per unit
    /// of grid drive. Applied to samples after their drive makeup.
    pub(crate) fn bass_bound(&self) -> f64 {
        Self::BASS_LIMIT * self.bass_hpf.map_or(1.0, |(b0, _)| 2.0 * b0)
    }

    pub(crate) fn flush(&self, st: &mut PrimaryState) {
        if let Some(path) = &self.path {
            path.flush(&mut st.path[..path.stride()]);
        }
        for value in [
            &mut st.current,
            &mut st.voltage_memory,
            &mut st.grid,
            &mut st.peak,
            &mut st.grid_peak,
            &mut st.bass_reference,
            &mut st.bass_reference_peak,
            &mut st.bass_dc.0,
            &mut st.bass_dc.1,
        ] {
            if !(value.abs() >= FLUSH && value.is_finite()) {
                *value = 0.0;
            }
        }
    }
}

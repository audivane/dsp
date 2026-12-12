//! Signal recovery with continuous supply time and independent lane fades.

#[derive(Clone, Copy, Debug, PartialEq)]
pub(in crate::harmonics::circuit) struct Recovery {
    from: f64,
    down: usize,
    good: usize,
}

impl Recovery {
    pub(in crate::harmonics::circuit) fn fade_len(rate: f64) -> usize {
        (rate * 0.001).ceil().max(1.0) as usize
    }

    pub(in crate::harmonics::circuit) fn begin(
        previous: Option<Self>,
        rendered: f64,
        length: usize,
    ) -> Self {
        let (from, down) = previous
            .filter(|r| r.down > 0)
            .map_or((rendered, length), |r| (r.from, r.down));
        Self {
            from,
            down,
            good: 0,
        }
    }

    #[inline]
    pub(in crate::harmonics::circuit) fn drive(&self, input: f64, length: usize) -> f64 {
        input * fade(self.good, 2 * length)
    }

    /// Fade an accepted electrical solution. The solver and the stage
    /// output guard supply the physical bounds.
    pub(in crate::harmonics::circuit) fn render(
        recovery: &mut Option<Self>,
        clean: Option<f64>,
        length: usize,
    ) -> f64 {
        let Some(r) = recovery else {
            return clean.unwrap_or(0.0);
        };
        if r.down > 0 {
            let output = r.from * fade(r.down, length);
            r.down -= 1;
            return output;
        }
        let Some(value) = clean.filter(|value| value.is_finite()) else {
            return 0.0;
        };
        // Ramp drive for 2 ms, qualify for one more ms, then fade in.
        let opening = r.good.saturating_sub(3 * length);
        let output = value * fade(opening, 2 * length);
        r.good += 1;
        // Keep the normal drive and output level after the fade while
        // the solver checks stability through the settling interval.
        if r.good >= 100 * length {
            *recovery = None;
        }
        output
    }
}

fn fade(elapsed: usize, length: usize) -> f64 {
    let t = elapsed.min(length) as f64 / length as f64;
    t * t * (3.0 - 2.0 * t)
}

use super::group::dcoef_of;
use super::tilt::TiltFilter;
use super::tube_dynamics::Terms;
use crate::harmonics::LEN;

/// A sag/bias layer's curve terms with the drive following the volume
/// ([`crate::harmonics::layer::tube_dynamics::Terms`]): each value `v + (i + 1) d` at sample
/// `i` of a sub-block, the filtered orders through their own filters at
/// unit gain.
#[derive(Clone, Debug)]
pub(crate) struct TermsRamp {
    coef_v: [f64; LEN],
    coef_d: [f64; LEN],
    weight_v: [f64; LEN],
    weight_d: [f64; LEN],
    /// `(k + 1) a_{k+1}` of the held terms (`coef_v`).
    dcoef_v: [f64; LEN],
    /// The filtered orders with weight 0 while held (bit `k − 2`; 0 while
    /// it ramps).
    zero: u8,
    pub(crate) filters: [Option<TiltFilter>; LEN],
    /// Held: each filtered order's filter scaled by its amplitude (`None`
    /// at 0), the configured core's form
    /// ([`crate::harmonics::layer::tube_dynamics::Terms::scaled`]).
    scaled: [Option<TiltFilter>; LEN],
    top: usize,
    top_all: usize,
    pub(crate) tilted: bool,
    /// Whether it ramps this sub-block (held: the values are `v`, nothing
    /// to compute per sample).
    pub(crate) moving: bool,
    /// The layer's drive (linear) as the terms' values, `v + (i + 1) d`
    /// (a plain sag/bias layer's follow: its curve's end and its
    /// envelopes' grid swing).
    drive_v: f64,
    drive_d: f64,
}

impl TermsRamp {
    /// Held at zero terms, with `filters` on the orders that have one and
    /// `top` the highest unfiltered order that can carry a term.
    pub(crate) fn new(filters: [Option<TiltFilter>; LEN], top: usize) -> Self {
        let top_all = (2..LEN)
            .filter(|&k| filters[k].is_some())
            .fold(top, usize::max);
        Self {
            coef_v: [0.0; LEN],
            coef_d: [0.0; LEN],
            weight_v: [0.0; LEN],
            weight_d: [0.0; LEN],
            dcoef_v: [0.0; LEN],
            zero: 0,
            tilted: filters.iter().any(Option::is_some),
            moving: false,
            drive_v: 1.0,
            drive_d: 0.0,
            scaled: [None; LEN],
            filters,
            top,
            top_all,
        }
    }

    /// Whether an order is filtered.
    pub(crate) fn filtered(&self, k: usize) -> bool {
        self.filters.get(k).is_some_and(Option::is_some)
    }

    /// The layer's amplitudes `a` (by order) split into unfiltered terms
    /// and filtered weights.
    fn split(&self, a: &[f64; LEN]) -> ([f64; LEN], [f64; LEN]) {
        let mut coef = [0.0; LEN];
        let mut weight = [0.0; LEN];
        for k in 2..LEN {
            if self.filtered(k) {
                weight[k] = a[k];
            } else {
                coef[k] = a[k];
            }
        }
        (coef, weight)
    }

    /// Hold at amplitudes `a` (by order).
    pub(crate) fn hold(&mut self, a: &[f64; LEN]) {
        (self.coef_v, self.weight_v) = self.split(a);
        self.coef_d = [0.0; LEN];
        self.weight_d = [0.0; LEN];
        self.drive_d = 0.0;
        self.held();
    }

    /// Hold at amplitudes `a` and drive `drive` (linear).
    pub(crate) fn hold_at(&mut self, a: &[f64; LEN], drive: f64) {
        self.hold(a);
        self.drive_v = drive;
    }

    /// [`Self::toward`] with the drive moving to `drive` too.
    pub(crate) fn toward_at(&mut self, a: &[f64; LEN], drive: f64, n: usize) {
        self.toward(a, n);
        let nf = n.max(1) as f64;
        self.drive_d = (drive - self.drive_v) / nf;
        self.drive_v = drive - nf * self.drive_d;
    }

    /// Held at `coef_v` and `weight_v`: their derived values.
    fn held(&mut self) {
        self.moving = false;
        dcoef_of(&self.coef_v, &mut self.dcoef_v);
        self.zero = 0;
        for k in 2..LEN {
            let w = self.weight_v[k];
            self.scaled[k] = self.filters[k].filter(|_| w != 0.0).map(|f| f.scaled(w));
            if self.filtered(k) && w == 0.0 {
                self.zero |= 1 << (k - 2);
            }
        }
    }

    /// The scale of each order's blocker state in its form now: the held
    /// amplitude in the configured form, 1 in the ramping one (module docs
    /// of [`crate::harmonics::layer::tube_dynamics::Terms`]).
    pub(crate) fn forms(&self) -> [f64; LEN] {
        std::array::from_fn(|k| {
            if !self.moving && self.scaled[k].is_some() {
                self.weight_v[k]
            } else {
                1.0
            }
        })
    }

    /// Move from where it is to amplitudes `a` over the next `n` samples
    /// (the end lands on `a` exactly).
    pub(crate) fn toward(&mut self, a: &[f64; LEN], n: usize) {
        let (coef, weight) = self.split(a);
        let inv = 1.0 / n.max(1) as f64;
        let nf = n.max(1) as f64;
        for k in 0..LEN {
            self.coef_d[k] = (coef[k] - self.coef_v[k]) * inv;
            self.coef_v[k] = coef[k] - nf * self.coef_d[k];
            self.weight_d[k] = (weight[k] - self.weight_v[k]) * inv;
            self.weight_v[k] = weight[k] - nf * self.weight_d[k];
        }
        self.moving = true;
        self.zero = 0;
    }

    /// The sub-block is over: hold where it ended.
    pub(crate) fn settle(&mut self, n: usize) {
        if !self.moving {
            return;
        }
        let k = n.max(1) as f64;
        for j in 0..LEN {
            self.coef_v[j] += k * self.coef_d[j];
            self.weight_v[j] += k * self.weight_d[j];
        }
        self.drive_v += k * self.drive_d;
        self.coef_d = [0.0; LEN];
        self.weight_d = [0.0; LEN];
        self.drive_d = 0.0;
        self.held();
    }

    /// The values at sample `i` of a moving sub-block, into `v` (the
    /// unfiltered terms, their `S'` weights and the filtered weights).
    #[inline(always)]
    pub(super) fn ramp_at(&self, i: usize, v: &mut [[f64; LEN]; 3]) {
        let k = (i + 1) as f64;
        let [coef, dcoef, weight] = v;
        for j in 2..LEN {
            coef[j] = self.coef_v[j] + k * self.coef_d[j];
            weight[j] = self.weight_v[j] + k * self.weight_d[j];
        }
        dcoef_of(coef, dcoef);
    }

    /// The terms at sample `i` of the sub-block (`scratch` holds a moving
    /// one's values).
    #[inline(always)]
    pub(crate) fn at<'a>(&'a self, i: usize, scratch: &'a mut [[f64; LEN]; 3]) -> Terms<'a> {
        if self.moving {
            self.ramp_at(i, scratch);
            self.terms_at(Some(&*scratch), i)
        } else {
            self.terms(None)
        }
    }

    /// The held terms (outside a ramp).
    #[inline(always)]
    pub(crate) fn held_terms(&self) -> Terms<'_> {
        self.terms(None)
    }

    /// The terms over `v` ([`Self::ramp_at`]; `None`: held).
    #[inline(always)]
    pub(super) fn terms<'a>(&'a self, v: Option<&'a [[f64; LEN]; 3]>) -> Terms<'a> {
        self.terms_at(v, 0)
    }

    /// The drive now (held: its value; ramping: at sample `i`).
    #[inline(always)]
    pub(crate) fn drive_at(&self, i: usize) -> f64 {
        if self.moving {
            self.drive_v + (i + 1) as f64 * self.drive_d
        } else {
            self.drive_v
        }
    }

    /// [`Self::terms`] at sample `i` of the sub-block.
    #[inline(always)]
    pub(super) fn terms_at<'a>(&'a self, v: Option<&'a [[f64; LEN]; 3]>, i: usize) -> Terms<'a> {
        let drive = self.drive_at(i);
        let (coef, dcoef, weight) = match v {
            Some([c, d, w]) => (c, d, w),
            None => (&self.coef_v, &self.dcoef_v, &self.weight_v),
        };
        Terms {
            coef,
            dcoef,
            weight,
            zero: self.zero,
            filters: &self.filters,
            scaled: &self.scaled,
            top: self.top,
            top_all: self.top_all,
            drive,
        }
    }
}

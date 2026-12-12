//! A fixed sparse LU for the circuit's Newton matrix. The pivot order
//! eliminates the small local blocks before closing the global loop.
//! The matrix stores only the entries the factorization can touch, so
//! copying, stamping and factoring stay in a few cache lines.

use super::super::solver::fast_math::Number;
use super::step::{FIXED, REACTIVE_BRANCHES};
use super::{BJTS, Connection, N, Vector};

const fn link(pattern: &mut [u32; N], a: usize, b: usize) {
    if a < N && b < N {
        pattern[a] |= 1 << b;
    }
}

const fn branch_pattern(pattern: &mut [u32; N], a: Connection) {
    link(pattern, a.0, a.1);
    link(pattern, a.1, a.0);
}

const fn plan() -> ([u32; N], [u32; N]) {
    let mut mask = [0; N];
    let mut i = 0;
    while i < FIXED.len() {
        branch_pattern(&mut mask, FIXED[i]);
        i += 1;
    }
    i = 0;
    while i < REACTIVE_BRANCHES.len() {
        branch_pattern(&mut mask, REACTIVE_BRANCHES[i]);
        i += 1;
    }
    i = 0;
    while i < BJTS.len() {
        let t = BJTS[i];
        branch_pattern(&mut mask, t.be);
        branch_pattern(&mut mask, t.bc);
        branch_pattern(&mut mask, t.ce);
        i += 1;
    }
    let mut right = [0; N];
    let mut below = [0; N];
    let mut pivot = 0;
    while pivot < N {
        right[pivot] = mask[pivot] & !((1 << (pivot + 1)) - 1);
        let mut row = pivot + 1;
        while row < N {
            if mask[row] & (1 << pivot) != 0 {
                below[pivot] |= 1 << row;
                mask[row] |= right[pivot];
            }
            row += 1;
        }
        pivot += 1;
    }
    (right, below)
}

const PLAN: ([u32; N], [u32; N]) = plan();

/// The entries of each row after fill-in, the diagonal included.
const fn filled() -> [u32; N] {
    let mut rows = [0; N];
    let mut pivot = 0;
    while pivot < N {
        rows[pivot] |= (1 << pivot) | PLAN.0[pivot];
        let mut below = PLAN.1[pivot];
        while below != 0 {
            let row = below.trailing_zeros() as usize;
            below &= below - 1;
            rows[row] |= 1 << pivot;
        }
        pivot += 1;
    }
    rows
}

const FILLED: [u32; N] = filled();

/// The number of stored entries.
pub(super) const ENTRIES: usize = {
    let mut count = 0;
    let mut row = 0;
    while row < N {
        count += FILLED[row].count_ones() as usize;
        row += 1;
    }
    count
};

/// Storage slot of each entry, row by row. Absent entries hold `u8::MAX`,
/// which is out of bounds.
const SLOT: [[u8; N]; N] = {
    const { assert!(ENTRIES < u8::MAX as usize) };
    let mut slot = [[u8::MAX; N]; N];
    let mut next = 0;
    let mut row = 0;
    while row < N {
        let mut col = 0;
        while col < N {
            if FILLED[row] & (1 << col) != 0 {
                slot[row][col] = next;
                next += 1;
            }
            col += 1;
        }
        row += 1;
    }
    slot
};

/// The Newton matrix in fill-in storage. Every index the solver uses is a
/// compile-time constant after inlining, so slot lookups fold away.
#[derive(Clone, Copy, Debug)]
pub(super) struct Matrix<T = f64>([T; ENTRIES]);

impl<T: Number> Matrix<T> {
    pub(super) const fn zero() -> Self {
        Self([T::ZERO; ENTRIES])
    }

    #[inline(always)]
    pub(super) fn at(&self, row: usize, col: usize) -> T {
        self.0[SLOT[row][col] as usize]
    }

    #[inline(always)]
    pub(super) fn at_mut(&mut self, row: usize, col: usize) -> &mut T {
        &mut self.0[SLOT[row][col] as usize]
    }

    /// The same matrix in dense storage, for the research solve.
    pub(super) fn dense(&self) -> [[T; N]; N] {
        std::array::from_fn(|row| {
            std::array::from_fn(|col| {
                if FILLED[row] & (1 << col) != 0 {
                    self.at(row, col)
                } else {
                    T::ZERO
                }
            })
        })
    }
}

#[inline(always)]
fn substitute<const P: usize, T: Number>(a: &Matrix<T>, b: &mut Vector<T>) {
    let mut right = PLAN.0[P];
    while right != 0 {
        let col = right.trailing_zeros() as usize;
        right &= right - 1;
        b[P] -= a.at(P, col) * b[col];
    }
}

#[inline(always)]
fn eliminate<const P: usize, T: Number>(a: &mut Matrix<T>, b: &mut Vector<T>) -> bool {
    let diag = a.at(P, P);
    if !diag.valid_pivot() {
        return false;
    }
    let inv = diag.recip();
    let mut below = PLAN.1[P];
    while below != 0 {
        let row = below.trailing_zeros() as usize;
        below &= below - 1;
        let factor = a.at(row, P) * inv;
        *a.at_mut(row, P) = factor;
        let mut right = PLAN.0[P];
        while right != 0 {
            let col = right.trailing_zeros() as usize;
            right &= right - 1;
            let update = factor * a.at(P, col);
            *a.at_mut(row, col) -= update;
        }
        b[row] -= factor * b[P];
    }
    b[P] = b[P] * inv;
    *a.at_mut(P, P) = inv;
    let mut right = PLAN.0[P];
    while right != 0 {
        let col = right.trailing_zeros() as usize;
        right &= right - 1;
        *a.at_mut(P, col) = a.at(P, col) * inv;
    }
    true
}

#[inline(always)]
fn forward<const P: usize, T: Number>(a: &Matrix<T>, b: &mut Vector<T>) {
    let mut below = PLAN.1[P];
    while below != 0 {
        let row = below.trailing_zeros() as usize;
        below &= below - 1;
        b[row] -= a.at(row, P) * b[P];
    }
    b[P] = b[P] * a.at(P, P);
}

macro_rules! pivots {
    ($a:ident, $b:ident; $pivot:literal, $($rest:literal,)*) => {
        if !eliminate::<$pivot, _>($a, $b) {
            return false;
        }
        pivots!($a, $b; $($rest,)*);
        substitute::<$pivot, _>($a, $b);
    };
    ($a:ident, $b:ident;) => {};
    (reuse $a:ident, $b:ident; $pivot:literal, $($rest:literal,)*) => {
        forward::<$pivot, _>($a, $b);
        pivots!(reuse $a, $b; $($rest,)*);
        substitute::<$pivot, _>($a, $b);
    };
    (reuse $a:ident, $b:ident;) => {};
}

pub(super) fn solve<T: Number>(a: &mut Matrix<T>, b: &mut Vector<T>) -> bool {
    #[cfg(feature = "classab-research-solver")]
    super::research::factorization();
    const { assert!(N == 22) };
    pivots!(a, b; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,);
    true
}

/// Solve a new right-hand side with the same local linearization.
pub(super) fn reuse<T: Number>(a: &Matrix<T>, b: &mut Vector<T>) {
    pivots!(reuse a, b; 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,);
}

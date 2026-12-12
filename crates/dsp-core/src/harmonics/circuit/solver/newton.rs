//! Bounded Newton iteration for port and nodal systems.

use std::ops::ControlFlow;

/// A sample's remaining device evaluations. Retries borrow the same budget;
/// a backtracking probe spends one evaluation just like a Newton point.
pub(in crate::harmonics::circuit) struct Budget {
    capacity: usize,
    remaining: usize,
}

impl Budget {
    pub(in crate::harmonics::circuit) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            remaining: capacity,
        }
    }

    pub(in crate::harmonics::circuit) fn used(&self) -> usize {
        self.capacity - self.remaining
    }

    pub(in crate::harmonics::circuit) fn remaining(&self) -> usize {
        self.remaining
    }

    #[inline]
    pub(in crate::harmonics::circuit) fn evaluate<T>(
        &mut self,
        evaluate: impl FnOnce() -> T,
    ) -> Option<T> {
        self.claim().then(evaluate)
    }

    #[inline]
    fn claim(&mut self) -> bool {
        if self.remaining == 0 {
            return false;
        }
        self.remaining -= 1;
        true
    }
}

pub(in crate::harmonics::circuit) enum Next {
    Evaluate,
    CheckedTrial,
}

/// Run one strategy's residual evaluation and correction per iteration.
/// Backtracking borrows the same budget before evaluating another point.
#[inline]
pub(in crate::harmonics::circuit) fn solve<R>(
    budget: &mut Budget,
    cap: usize,
    mut iteration: impl FnMut(&mut Budget, usize, bool) -> ControlFlow<R, Next>,
) -> Option<R> {
    let mut next = Next::Evaluate;
    for n in 1..=cap {
        if matches!(next, Next::Evaluate) && !budget.claim() {
            break;
        }
        let can_correct = n < cap && budget.remaining() > 0;
        next = match iteration(budget, n, can_correct) {
            ControlFlow::Break(result) => return Some(result),
            ControlFlow::Continue(next) => next,
        };
    }
    None
}

/// Retry the same sample interval at h/2, then h/4. Each attempt starts
/// from the accepted state and returns a result only after all of its
/// substeps pass the solver's physical checks.
#[inline]
pub(in crate::harmonics::circuit) fn retry_substeps<T>(
    budget: &mut Budget,
    minimum_evaluations: impl Fn(usize) -> usize,
    mut attempt: impl FnMut(usize, usize, &mut Budget) -> Option<T>,
) -> Option<(usize, T)> {
    for (level, divisions) in [2, 4].into_iter().enumerate() {
        if budget.remaining() < minimum_evaluations(divisions) {
            break;
        }
        if let Some(accepted) = attempt(level, divisions, budget) {
            return Some((divisions, accepted));
        }
    }
    None
}

/// DK substeps bound their own Newton solves and return the work spent,
/// including the work on a failed trial.
#[inline]
pub(in crate::harmonics::circuit) fn retry_dk(
    limit: usize,
    used: usize,
    minimum: usize,
    mut attempt: impl FnMut(usize, usize, usize) -> (usize, bool),
) -> (usize, Option<usize>) {
    let mut budget = Budget {
        capacity: limit,
        remaining: limit - used,
    };
    let accepted = retry_substeps(
        &mut budget,
        |_| minimum,
        |level, divisions, budget| {
            let (used, accepted) = attempt(level, divisions, budget.remaining());
            budget.remaining -= used;
            accepted.then_some(())
        },
    );
    (budget.used(), accepted.map(|(divisions, ())| divisions))
}

/// A factorization is eligible only as long as the residual contracts.
/// The strategy decides when its linearization is suitable for reuse.
pub(in crate::harmonics::circuit) struct FactorReuse<T>(
    pub(in crate::harmonics::circuit) Option<T>,
);

impl<T> FactorReuse<T> {
    #[inline]
    pub(in crate::harmonics::circuit) fn allowed(
        &self,
        contracts: impl FnOnce(&T) -> bool,
    ) -> bool {
        self.0.as_ref().is_some_and(contracts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checked_trial_uses_its_original_evaluation_credit() {
        let mut budget = Budget::new(2);
        let result = solve(&mut budget, 2, |budget, n, more| {
            if n == 1 {
                assert!(more);
                assert_eq!(budget.evaluate(|| 42), Some(42));
                ControlFlow::Continue(Next::CheckedTrial)
            } else {
                assert!(!more);
                assert!(budget.evaluate(|| ()).is_none());
                ControlFlow::Break(42)
            }
        });
        assert_eq!(result, Some(42));
        assert_eq!(budget.used(), 2);
    }

    #[test]
    fn timestep_retries_share_the_full_attempts_evaluation_budget() {
        let (used, accepted) = retry_dk(16, 5, 4, |level, divisions, remaining| {
            if level == 0 {
                assert_eq!((divisions, remaining), (2, 11));
                (6, false)
            } else {
                assert_eq!((divisions, remaining), (4, 5));
                (5, true)
            }
        });
        assert_eq!((used, accepted), (16, Some(4)));

        let (used, accepted) = retry_dk(16, 9, 4, |level, divisions, remaining| {
            assert_eq!((level, divisions, remaining), (0, 2, 7));
            (5, false)
        });
        assert_eq!((used, accepted), (14, None));
    }
}

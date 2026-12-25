//! Correct the local token estimate by what the provider counts.
use agentor_context::ContextBudget;

/// Ratios are in thousandths of the estimate.
const EXACT: u32 = 1000;
const MAX: u32 = 2000;
/// Smaller requests are mostly envelope and say little about the ratio.
const MIN_ESTIMATE: u64 = 512;

/// The learned ratio of the provider's input count to the estimate, which counts with
/// one tokenizer for every model. It never shrinks the estimate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::session) struct InputScale {
    observed: u32,
    /// Set by a rejection: the provider has less room than its window promises, and
    /// usage reports of smaller requests do not disprove that.
    rejected: u32,
}

impl Default for InputScale {
    fn default() -> Self {
        Self {
            observed: EXACT,
            rejected: EXACT,
        }
    }
}

impl InputScale {
    /// Follow an increase at once, because underestimating loses a request. Forget it
    /// gradually, so that a single outlier does not narrow the window for good.
    pub(in crate::session) fn observe(&mut self, estimated: u64, actual: u64) {
        if estimated < MIN_ESTIMATE {
            return;
        }
        let ratio = (actual.saturating_mul(u64::from(EXACT)) / estimated)
            .clamp(u64::from(EXACT), u64::from(MAX)) as u32;
        self.observed = if ratio >= self.observed {
            ratio
        } else {
            self.observed - (self.observed - ratio).div_ceil(4)
        };
    }

    /// The provider rejected a request that fit the estimate.
    pub(in crate::session) fn reject(&mut self) {
        self.rejected = (self.value().saturating_mul(4) / 3).min(MAX);
    }

    pub(in crate::session) fn is_exact(self) -> bool {
        self.value() == EXACT
    }

    pub(in crate::session) fn value(self) -> u32 {
        self.observed.max(self.rejected)
    }

    /// The budget in estimate units: a window the provider counts larger than the
    /// estimate does holds proportionally less estimated input and output.
    pub(in crate::session) fn apply(self, budget: ContextBudget) -> ContextBudget {
        if self.is_exact() {
            return budget;
        }
        let shrink =
            |tokens: u64| tokens.saturating_mul(u64::from(EXACT)) / u64::from(self.value());
        let window = shrink(budget.window);
        let response_reserve = budget.response_reserve.min(window / 4);
        ContextBudget {
            window,
            response_reserve,
            protocol_reserve: window.saturating_sub(response_reserve) / 16,
            max_input: budget.max_input.map(shrink),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outlier_fades_and_a_rejection_does_not() {
        let mut scale = InputScale::default();
        scale.observe(100, 1000);
        assert!(scale.is_exact());
        scale.observe(1000, 1800);
        assert_eq!(scale.value(), 1800);
        scale.observe(1000, 1000);
        assert_eq!(scale.value(), 1600);
        for _ in 0..40 {
            scale.observe(1000, 900);
        }
        assert!(scale.is_exact());

        scale.reject();
        let rejected = scale.value();
        assert!(rejected > EXACT);
        scale.observe(1000, 1000);
        assert_eq!(scale.value(), rejected);
        scale.observe(1000, 9000);
        assert_eq!(scale.value(), MAX);
    }
}

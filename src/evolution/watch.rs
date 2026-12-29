//! Watching the result after a swap.
//!
//! A new version can pass every gate and still do worse in service. Two
//! watchers notice that. [`Race`] is for a control loop with a model of its
//! plant: the version that was replaced keeps driving a copy of the model, and
//! the two results are compared step by step. [`OutcomeWatch`] is for
//! everything else: it compares the costs reported since the swap with those
//! of the version before.

use std::collections::VecDeque;

/// How much worse than the version before counts as worse.
pub const WORSE: f64 = 1.25;

/// Adds up how far the new version falls behind the one it replaced.
///
/// Falling behind is counted, being ahead only pays off what was counted
/// before (a CUSUM test). So a version that did well for an hour has no credit
/// left to spend when it goes wrong.
#[derive(Debug, Clone)]
pub struct Race {
    behind: f64,
    most: f64,
    /// A difference too small to matter, for each step.
    slack: f64,
    limit: f64,
}

impl Race {
    pub fn new(slack: f64, limit: f64) -> Self {
        Self {
            behind: 0.0,
            most: 0.0,
            slack,
            limit,
        }
    }

    /// One step's costs; `true` once the new version is too far behind.
    pub fn step(&mut self, old: f64, new: f64) -> bool {
        let gap = new - WORSE * old - self.slack;
        // A cost that is no number is as bad as it gets.
        self.behind = if gap.is_nan() {
            f64::INFINITY
        } else {
            (self.behind + gap).max(0.0)
        };
        self.most = self.most.max(self.behind);
        self.behind > self.limit
    }

    pub fn behind(&self) -> f64 {
        self.behind
    }

    /// The furthest behind it ever was.
    pub fn most(&self) -> f64 {
        self.most
    }
}

/// Costs needed on both sides before they are compared.
pub const MIN_OUTCOMES: usize = 8;
const KEPT_OUTCOMES: usize = 64;
/// How many standard errors the two means must be apart.
const CERTAIN: f64 = 4.0;

/// Compares the costs reported for the running generation with those of the
/// generation it replaced.
#[derive(Debug, Clone, Default)]
pub struct OutcomeWatch {
    generation: u64,
    /// The generation it replaced; 0 for none.
    replaced: u64,
    /// The highest number any generation had.
    newest: u64,
    before: VecDeque<f64>,
    since: VecDeque<f64>,
}

fn keep(costs: &mut VecDeque<f64>, cost: f64) {
    if costs.len() == KEPT_OUTCOMES {
        costs.pop_front();
    }
    costs.push_back(cost);
}

/// Mean, and the variance of that mean.
fn mean_of(costs: &VecDeque<f64>) -> (f64, f64) {
    let n = costs.len() as f64;
    let mean = costs.iter().sum::<f64>() / n;
    let spread = costs.iter().map(|c| (c - mean).powi(2)).sum::<f64>() / (n - 1.0);
    (mean, spread / n)
}

impl OutcomeWatch {
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            newest: generation,
            ..Self::default()
        }
    }

    /// Takes the cost of one piece of work done by `generation` (0 is
    /// perfect). Gives the reason to undo the last swap, if there is one.
    ///
    /// # Errors
    /// A cost must be a number from 0.
    pub fn record(&mut self, generation: u64, cost: f64) -> Result<Option<String>, String> {
        if !cost.is_finite() || cost < 0.0 {
            return Err(format!("a cost must be a number from 0, found {cost}"));
        }
        if generation != self.generation {
            // Late news. It counts for the version before, not for one that
            // was undone.
            if generation == self.replaced {
                keep(&mut self.before, cost);
            }
            return Ok(None);
        }
        keep(&mut self.since, cost);
        if self.before.len() < MIN_OUTCOMES || self.since.len() < MIN_OUTCOMES {
            return Ok(None);
        }
        let (old, old_error) = mean_of(&self.before);
        let (new, new_error) = mean_of(&self.since);
        let sure = new - old > CERTAIN * (old_error + new_error).sqrt();
        Ok((new > WORSE * old && sure).then(|| {
            format!(
                "the result got worse: mean cost {new:.6} over {} since the swap, {old:.6} over {} before",
                self.since.len(),
                self.before.len()
            )
        }))
    }

    /// A new generation runs: what the last one did is now the measure.
    pub fn promoted(&mut self, generation: u64) {
        self.replaced = std::mem::replace(&mut self.generation, generation);
        self.newest = self.newest.max(generation);
        for cost in std::mem::take(&mut self.since) {
            keep(&mut self.before, cost);
        }
    }

    /// The generation before runs again, and its costs count as its own.
    pub fn rolled_back(&mut self, restored: u64) {
        self.generation = restored;
        self.replaced = 0;
        self.since = std::mem::take(&mut self.before);
    }

    /// Whether there ever was such a generation.
    pub fn knows(&self, generation: u64) -> bool {
        (1..=self.newest).contains(&generation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_race_notices_a_version_that_goes_wrong_late() {
        let mut race = Race::new(0.01, 5.0);
        for _ in 0..100_000 {
            assert!(!race.step(1.0, 0.5));
        }
        let steps = (1..100).find(|_| race.step(1.0, 3.0));
        assert_eq!(steps, Some(3), "good times must not count as credit");
    }

    #[test]
    fn a_race_allows_small_differences_and_refuses_what_is_no_number() {
        let mut race = Race::new(0.01, 5.0);
        for _ in 0..100_000 {
            assert!(!race.step(1.0, 1.2));
            assert!(!race.step(0.0, 0.005));
        }
        assert!(race.step(1.0, f64::NAN));
    }

    /// Costs that jump about, the same every run.
    fn noisy(i: u64, mean: f64) -> f64 {
        let r = (i.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as f64 / (1u64 << 24) as f64;
        mean * (0.5 + r)
    }

    #[test]
    fn outcomes_undo_a_worse_version_and_leave_an_equal_one() {
        let mut watch = OutcomeWatch::new(1);
        for i in 0..40 {
            assert_eq!(watch.record(1, noisy(i, 1.0)), Ok(None));
        }
        watch.promoted(2);
        for i in 40..2000 {
            assert_eq!(watch.record(2, noisy(i, 1.0)), Ok(None), "at {i}");
        }
        watch.promoted(3);
        let undone = (2000..2100).find(|i| watch.record(3, noisy(*i, 2.0)).unwrap().is_some());
        assert!(undone.is_some_and(|i| i < 2030), "{undone:?}");
    }

    #[test]
    fn after_an_undo_the_restored_version_is_the_measure_again() {
        let mut watch = OutcomeWatch::new(1);
        for _ in 0..10 {
            watch.record(1, 1.0).unwrap();
        }
        watch.promoted(2);
        let undone = (0..20).find(|_| watch.record(2, 5.0).unwrap().is_some());
        assert_eq!(undone, Some(MIN_OUTCOMES - 1));
        watch.rolled_back(1);
        for _ in 0..50 {
            assert_eq!(watch.record(1, 1.0), Ok(None));
            // Late news of the version that was undone changes nothing.
            assert_eq!(watch.record(2, 100.0), Ok(None));
        }
        assert!(watch.knows(2) && !watch.knows(3) && !watch.knows(0));
        watch.promoted(3);
        let undone = (0..20).find(|_| watch.record(3, 2.0).unwrap().is_some());
        assert_eq!(undone, Some(MIN_OUTCOMES - 1));
    }

    #[test]
    fn a_version_that_goes_wrong_late_is_noticed() {
        let mut watch = OutcomeWatch::new(1);
        for i in 0..20 {
            watch.record(1, noisy(i, 1.0)).unwrap();
        }
        watch.promoted(2);
        for i in 0..500 {
            assert_eq!(watch.record(2, noisy(i, 0.5)), Ok(None));
        }
        assert!((0..80).any(|i| watch.record(2, noisy(i, 3.0)).unwrap().is_some()));
        assert!(watch.record(2, f64::NAN).is_err());
        assert!(watch.record(2, -1.0).is_err());
    }
}

/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 * All rights reserved.
 *
 * This source code is licensed under the BSD-style license found in the
 * LICENSE file in the root directory of this source tree.
 */

//! Checked, additive RCB accounting for staged compute. Legacy callers and
//! their serialized clocks are unchanged. This proves arithmetic, not the
//! provenance of the supplied clock, counter or installed multiplier.

use super::*;

/// The already installed accounting mode. Uniform and weighted ONE are
/// distinct: the latter initializes Q32 history even for a zero-count update.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RcbAccounting {
    Uniform,
    Weighted(RcbTimeMultiplier),
    /// `no_rcb_time` requires deadline advances, not an RCB-derived charge.
    Disabled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RcbProgressError {
    DisabledAccounting,
    InvalidMultiplier,
    InvalidWeightedFactor,
    InvalidWeightedHistory,
    InvalidInheritance,
    CounterOverflow,
    WeightedOverflow,
    ProjectionOverflow,
    EpochOverflow,
    ClockOverflow,
    ClockRegression,
}

impl fmt::Display for RcbProgressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RCB compute progress refused: {self:?}")
    }
}

impl std::error::Error for RcbProgressError {}

/// An immutable staged result. Only checked accounting constructs its fields.
#[derive(Clone, Debug)]
pub struct RcbAdvance {
    after: DetTime,
    rcbs: u64,
    nanos: u64,
}

impl RcbAdvance {
    pub fn after(&self) -> &DetTime {
        &self.after
    }

    pub fn rcbs(&self) -> u64 {
        self.rcbs
    }

    pub fn nanos(&self) -> u64 {
        self.nanos
    }
}

impl PartialEq for RcbAdvance {
    fn eq(&self, other: &Self) -> bool {
        self.rcbs == other.rcbs
            && self.nanos == other.nanos
            && self.after.same_history(&other.after)
    }
}

impl Eq for RcbAdvance {}

impl DetTime {
    /// Exact history equality for staged clocks. Ordinary `DetTime` equality
    /// deliberately compares only its projected scalar and remains unchanged.
    pub(crate) fn same_history(&self, other: &Self) -> bool {
        self.syscalls == other.syscalls
            && self.syscall_nanos == other.syscall_nanos
            && self.rcbs == other.rcbs
            && self.weighted_rcbs == other.weighted_rcbs
            && self.nondet_instrs == other.nondet_instrs
            && self.extra_nanos == other.extra_nanos
            && self.starting_micros == other.starting_micros
            && self.multiplier.to_bits() == other.multiplier.to_bits()
            && self.inherited_nanos == other.inherited_nanos
    }

    /// Apply exactly the existing uniform/weighted RCB update to a clone and
    /// derive new work from the cumulative projections. No caller duration,
    /// per-update rounding policy, inherited-work charge or clock mutation.
    pub fn checked_rcb_advance(
        &self,
        delta: u64,
        accounting: RcbAccounting,
    ) -> Result<RcbAdvance, RcbProgressError> {
        let factor = match accounting {
            RcbAccounting::Disabled => return Err(RcbProgressError::DisabledAccounting),
            RcbAccounting::Uniform => None,
            RcbAccounting::Weighted(factor) if factor.units() == 0 => {
                return Err(RcbProgressError::InvalidWeightedFactor);
            }
            RcbAccounting::Weighted(factor) => Some(factor.units()),
        };
        let before = self.checked_projection()?;
        let mut after = self.clone();
        after.rcbs = self
            .rcbs
            .checked_add(delta)
            .ok_or(RcbProgressError::CounterOverflow)?;
        if self.weighted_rcbs.is_some() || factor.is_some() {
            let previous = self
                .weighted_rcbs
                .unwrap_or(u128::from(self.rcbs) * u128::from(RCB_TIME_MULTIPLIER_SCALE));
            let addition = u128::from(delta)
                .checked_mul(u128::from(factor.unwrap_or(RCB_TIME_MULTIPLIER_SCALE)))
                .ok_or(RcbProgressError::WeightedOverflow)?;
            after.weighted_rcbs = Some(
                previous
                    .checked_add(addition)
                    .ok_or(RcbProgressError::WeightedOverflow)?,
            );
        }
        let nanos = after
            .checked_projection()?
            .checked_sub(before)
            .ok_or(RcbProgressError::ClockRegression)?;
        Ok(RcbAdvance {
            after,
            rcbs: delta,
            nanos,
        })
    }

    /// The same expression association and casts as `as_nanos`, with checks
    /// before casts/additions. 2^64 is exclusive: `u64::MAX as f64` rounds up.
    fn checked_projection(&self) -> Result<u64, RcbProgressError> {
        fn project(value: f64) -> Result<u64, RcbProgressError> {
            if value.is_finite() && (0.0..18_446_744_073_709_551_616.0).contains(&value) {
                Ok(value as u64)
            } else {
                Err(RcbProgressError::ProjectionOverflow)
            }
        }
        if !self.multiplier.is_finite() || self.multiplier <= 0.0 {
            return Err(RcbProgressError::InvalidMultiplier);
        }
        // Every historical positive Q32 factor is in [1, u64::MAX]. These
        // bounds also accept uniform history, whose factor is 2^32.
        if self.weighted_rcbs.is_some_and(|weighted| {
            weighted < u128::from(self.rcbs)
                || weighted > u128::from(self.rcbs) * u128::from(u64::MAX)
        }) {
            return Err(RcbProgressError::InvalidWeightedHistory);
        }
        let syscall_nanos = match self.syscall_nanos {
            Some(nanos) => nanos,
            None => project(self.syscalls as f64 * NANOS_PER_SYSCALL)?,
        };
        let rcb_nanos = self.weighted_rcbs.map_or_else(
            || self.rcbs as f64 * NANOS_PER_RCB,
            |weighted| weighted as f64 * NANOS_PER_RCB / RCB_TIME_MULTIPLIER_SCALE as f64,
        );
        let epoch = self
            .starting_micros
            .checked_mul(1000)
            .ok_or(RcbProgressError::EpochOverflow)?;
        let syscalls = project(syscall_nanos as f64 * self.multiplier)?;
        let branches = project(rcb_nanos * self.multiplier)?;
        let elapsed = self
            .extra_nanos
            .checked_add(syscalls)
            .and_then(|sum| sum.checked_add(branches))
            .ok_or(RcbProgressError::ClockOverflow)?;
        let elapsed = elapsed
            .checked_add(project(
                self.nondet_instrs as f64 * NANOS_PER_NONDET_INSTR * self.multiplier,
            )?)
            .ok_or(RcbProgressError::ClockOverflow)?;
        if self.inherited_nanos.as_nanos() > elapsed {
            return Err(RcbProgressError::InvalidInheritance);
        }
        epoch
            .checked_add(elapsed)
            .ok_or(RcbProgressError::ClockOverflow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wire(clock: &DetTime) -> Vec<u8> {
        bincode::serde::encode_to_vec((clock, 0x1234_5678_u64), bincode::config::legacy()).unwrap()
    }

    fn legacy_step(clock: &mut DetTime, delta: u64, accounting: RcbAccounting) {
        match accounting {
            RcbAccounting::Uniform => clock.add_rcbs(delta),
            RcbAccounting::Weighted(factor) => clock.add_rcbs_with_multiplier(delta, factor),
            RcbAccounting::Disabled => unreachable!(),
        }
    }

    fn assert_step(clock: &DetTime, delta: u64, mode: RcbAccounting) -> RcbAdvance {
        let original = wire(clock);
        let mut legacy = clock.clone();
        legacy_step(&mut legacy, delta, mode);
        let advance = clock.checked_rcb_advance(delta, mode).unwrap();
        assert_eq!(advance.rcbs(), delta);
        assert_eq!(
            advance.nanos(),
            (legacy.as_nanos() - clock.as_nanos()).as_nanos()
        );
        assert_eq!(wire(advance.after()), wire(&legacy));
        assert_eq!(
            serde_json::to_vec(advance.after()).unwrap(),
            serde_json::to_vec(&legacy).unwrap()
        );
        assert_eq!(wire(clock), original, "the source clock is immutable");
        let ((decoded, following), used): ((DetTime, u64), usize) =
            bincode::serde::decode_from_slice(&wire(advance.after()), bincode::config::legacy())
                .unwrap();
        assert_eq!(used, wire(&legacy).len());
        assert_eq!(following, 0x1234_5678);
        assert!(decoded.same_history(&legacy));
        advance
    }

    #[test]
    fn checked_updates_match_legacy_state_through_mode_and_batch_transitions() {
        let modes = [
            RcbAccounting::Uniform,
            RcbAccounting::Weighted(RcbTimeMultiplier::ONE),
            RcbAccounting::Weighted(RcbTimeMultiplier::from_f64(0.15)),
            RcbAccounting::Weighted(RcbTimeMultiplier::from_f64(2.5)),
            RcbAccounting::Uniform,
        ];
        for multiplier in [0.1, 0.15, 1.0, 2.7, 1e-300, 1e8] {
            let mut clock = DetTime::zero().with_multiplier(multiplier);
            clock.add_syscall_with_cost(13);
            clock.add_cpuid();
            clock.advance_to(clock.as_nanos() + LogicalTime::from_nanos(7));
            for mode in modes {
                for delta in [0, 1, 2, 15, 513] {
                    clock = assert_step(&clock, delta, mode).after().clone();
                }
            }
        }
        // Both sides of the f64 integer precision boundary use the same
        // existing projection; no new per-delta integer conversion is inserted.
        for count in [(1 << 53) - 1, 1 << 53, (1 << 53) + 1] {
            let mut clock = DetTime::zero().with_multiplier(1e-6);
            clock.add_rcbs(count);
            for mode in modes {
                clock = assert_step(&clock, 1, mode).after().clone();
            }
        }
    }

    #[test]
    fn zero_weighted_update_preserves_legacy_history_promotion() {
        let mut clock = DetTime::zero();
        clock.add_rcbs(11);
        let uniform = assert_step(&clock, 0, RcbAccounting::Uniform);
        let weighted = assert_step(&clock, 0, RcbAccounting::Weighted(RcbTimeMultiplier::ONE));
        assert_eq!(uniform.nanos(), 0);
        assert_eq!(weighted.nanos(), 0);
        assert_eq!(uniform.after().weighted_rcbs, None);
        assert_eq!(weighted.after().weighted_rcbs, Some(11_u128 << 32));
        assert_eq!(
            uniform.after(),
            weighted.after(),
            "legacy scalar equality is intentionally weaker"
        );
        assert_ne!(uniform, weighted, "staged results compare complete history");
    }

    #[test]
    fn full_fractional_trajectory_telescopes_without_per_delta_rounding() {
        let start = DetTime::zero().with_multiplier(0.15);
        let mut clock = start.clone();
        let mut charges = Vec::new();
        for _ in 0..20 {
            let advance = assert_step(&clock, 1, RcbAccounting::Uniform);
            charges.push(advance.nanos());
            clock = advance.after().clone();
        }
        assert_eq!(charges, [1, 2].repeat(10));
        let batch = assert_step(&start, 20, RcbAccounting::Uniform);
        assert_eq!(charges.iter().sum::<u64>(), batch.nanos());
        assert!(clock.same_history(batch.after()));

        let mut start = start;
        start.add_rcbs_with_multiplier(17, RcbTimeMultiplier::from_f64(0.7));
        let factor = RcbAccounting::Weighted(RcbTimeMultiplier::from_f64(1.3));
        let mut split = start.clone();
        let mut sum = 0;
        for count in [1, 3, 0, 19, 7] {
            let step = assert_step(&split, count, factor);
            sum += step.nanos();
            split = step.after().clone();
        }
        let batched = assert_step(&start, 30, factor);
        assert_eq!(sum, batched.nanos());
        assert!(split.same_history(batched.after()));
    }

    #[test]
    fn inherited_and_exec_histories_charge_only_new_branches() {
        let mut parent = DetTime::zero().with_multiplier(0.15);
        parent.add_rcbs_with_multiplier(13, RcbTimeMultiplier::from_f64(0.7));
        parent.add_rdtsc();
        parent.add_syscall_with_cost(71);
        parent.advance_to(parent.as_nanos() + LogicalTime::from_nanos(17));
        for _ in 0..3 {
            let child = parent.clone_for_child();
            assert_eq!(assert_step(&child, 0, RcbAccounting::Uniform).nanos(), 0);
            let advance = assert_step(
                &child,
                7,
                RcbAccounting::Weighted(RcbTimeMultiplier::from_f64(1.1)),
            );
            assert_eq!(advance.after().inherited_nanos(), child.inherited_nanos());
            parent = advance.after().clone();
        }
        // Existing exec reload starts a fresh event history then restores the
        // absolute clock. The new helper neither resets it nor charges it.
        let mut reloaded = DetTime::zero().with_multiplier(0.15);
        reloaded.advance_to(parent.as_nanos());
        assert_eq!(assert_step(&reloaded, 0, RcbAccounting::Uniform).nanos(), 0);
        assert_step(&reloaded, 1, RcbAccounting::Uniform);

        let mut instruction_history = DetTime::zero().with_multiplier(0.15);
        instruction_history.add_rdtsc();
        let advance = assert_step(&instruction_history, 1, RcbAccounting::Uniform);
        assert_eq!(advance.nanos(), 1);
        assert_eq!(
            (advance.after().user_cpu_time() - instruction_history.user_cpu_time()).as_nanos(),
            2,
            "global compute charge is not the differently associated CPU-time projection"
        );
    }

    fn refuses(clock: DetTime, delta: u64, accounting: RcbAccounting, expected: RcbProgressError) {
        let original = wire(&clock);
        assert_eq!(
            clock.checked_rcb_advance(delta, accounting).unwrap_err(),
            expected
        );
        assert_eq!(wire(&clock), original);
    }

    #[test]
    fn invalid_or_exhausted_clocks_refuse_without_mutation_or_saturation() {
        for multiplier in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            refuses(
                DetTime::zero().with_multiplier(multiplier),
                1,
                RcbAccounting::Uniform,
                RcbProgressError::InvalidMultiplier,
            );
        }
        refuses(
            DetTime::zero(),
            1,
            RcbAccounting::Disabled,
            RcbProgressError::DisabledAccounting,
        );
        refuses(
            DetTime::zero(),
            1,
            RcbAccounting::Weighted(RcbTimeMultiplier(0)),
            RcbProgressError::InvalidWeightedFactor,
        );
        let mut clock = DetTime::zero().with_multiplier(1e-30);
        clock.rcbs = u64::MAX;
        refuses(
            clock,
            1,
            RcbAccounting::Uniform,
            RcbProgressError::CounterOverflow,
        );
        for weighted in [0, u128::MAX] {
            let mut clock = DetTime::zero().with_multiplier(1e-30);
            clock.rcbs = 1;
            clock.weighted_rcbs = Some(weighted);
            refuses(
                clock,
                1,
                RcbAccounting::Uniform,
                RcbProgressError::InvalidWeightedHistory,
            );
        }
        refuses(
            DetTime::zero().with_multiplier(f64::MAX),
            1,
            RcbAccounting::Uniform,
            RcbProgressError::ProjectionOverflow,
        );
        // Exactly 2^64 must not silently saturate to u64::MAX.
        refuses(
            DetTime::zero().with_multiplier(18_446_744_073_709_551_616.0 / 10.0),
            1,
            RcbAccounting::Uniform,
            RcbProgressError::ProjectionOverflow,
        );
        let mut clock = DetTime::zero();
        clock.starting_micros = u64::MAX;
        refuses(
            clock,
            0,
            RcbAccounting::Uniform,
            RcbProgressError::EpochOverflow,
        );
        let mut clock = DetTime::zero();
        clock.extra_nanos = u64::MAX - 5;
        refuses(
            clock,
            1,
            RcbAccounting::Uniform,
            RcbProgressError::ClockOverflow,
        );
        let mut clock = DetTime::zero();
        clock.inherited_nanos = LogicalTime::from_nanos(1);
        refuses(
            clock,
            0,
            RcbAccounting::Uniform,
            RcbProgressError::InvalidInheritance,
        );
        let mut clock = DetTime::zero();
        clock.syscalls = u64::MAX;
        clock.syscall_nanos = None;
        refuses(
            clock,
            0,
            RcbAccounting::Uniform,
            RcbProgressError::ProjectionOverflow,
        );
    }
}

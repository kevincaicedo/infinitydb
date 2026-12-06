//! Scheduler groups v0: deficit-weighted budgets for the reactor loop's
//! EXECUTE and MAINTAIN steps (master plan §5.2, Seastar's discipline).
//!
//! Three classes — `Foreground` (parse/execute), `Maintenance` (expiry,
//! eviction, stats flush), and `Checkpoint` (the M2-S10 fuzzy-checkpoint
//! slice; its own group so a 10 GB walk cannot starve expiry and vice
//! versa — ADR-0221 D11, §5.2 names it as a first-class group). Each
//! iteration refills every group's deficit by `quantum × weight`; work
//! charges against the deficit; the cap keeps an idle group from hoarding an
//! unbounded burst. Budgets are abstract work units — the loop charges one
//! unit per command executed / maintenance item processed / KiB streamed.

/// Scheduling class. Indexes into the group table.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum GroupClass {
    Foreground = 0,
    Maintenance = 1,
    Checkpoint = 2,
}

const GROUPS: usize = 3;

#[derive(Copy, Clone, Debug)]
struct Group {
    weight: u32,
    deficit: u32,
}

/// Deficit-weighted group scheduler. See module docs.
#[derive(Debug)]
pub struct GroupScheduler {
    groups: [Group; GROUPS],
    quantum: u32,
    max_deficit: u32,
}

impl GroupScheduler {
    /// `quantum` is the per-iteration refill per weight point; `max_deficit`
    /// caps accumulated burst (idle groups don't hoard).
    ///
    /// # Panics
    /// Panics if any weight or the quantum is zero — a zero-weight group
    /// would silently starve, which is exactly what this scheduler exists to
    /// prevent — or if `quantum × weight` does not fit `u32` (the initial
    /// deficit, which would otherwise wrap in release).
    pub fn new(
        quantum: u32,
        max_deficit: u32,
        fg_weight: u32,
        maint_weight: u32,
        ckpt_weight: u32,
    ) -> GroupScheduler {
        assert!(quantum > 0, "zero quantum");
        assert!(fg_weight > 0, "zero fg_weight");
        assert!(maint_weight > 0, "zero maint_weight");
        assert!(ckpt_weight > 0, "zero ckpt_weight");
        let deficit = |weight: u32| {
            quantum.checked_mul(weight).expect("quantum × weight must fit u32 (initial deficit)")
        };
        GroupScheduler {
            groups: [
                Group { weight: fg_weight, deficit: deficit(fg_weight) },
                Group { weight: maint_weight, deficit: deficit(maint_weight) },
                Group { weight: ckpt_weight, deficit: deficit(ckpt_weight) },
            ],
            quantum,
            max_deficit,
        }
    }

    /// M0 defaults: foreground-heavy (8:1:1), one-command quantum
    /// granularity scaled for pipelined batches; checkpoint sits at the
    /// maintenance tier with its own deficit (ADR-0221 D11).
    pub fn m0_default() -> GroupScheduler {
        GroupScheduler::new(64, 4096, 8, 1, 1)
    }

    /// Per-iteration refill (loop step boundary).
    pub fn refill(&mut self) {
        for g in &mut self.groups {
            g.deficit = (g.deficit + self.quantum * g.weight).min(self.max_deficit);
        }
    }

    /// Work units `class` may spend this iteration.
    pub fn budget(&self, class: GroupClass) -> u32 {
        self.groups[class as usize].deficit
    }

    /// Charge spent work. Saturating: overspending a slice (one oversized
    /// batch) zeroes the deficit and the group sits out following slices —
    /// bounded, not punished forever.
    pub fn charge(&mut self, class: GroupClass, used: u32) {
        let g = &mut self.groups[class as usize];
        g.deficit = g.deficit.saturating_sub(used);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Batch 61 (lane L11 `sched.rs:58-60`): the initial deficit is
    /// `quantum × weight`; a product past `u32` is refused by name, not
    /// wrapped in release.
    #[test]
    #[should_panic(expected = "quantum × weight")]
    fn a_quantum_weight_product_past_u32_is_refused() {
        let _ = GroupScheduler::new(1 << 20, 4096, 1 << 12, 1, 1);
    }

    #[test]
    fn weighted_refill_and_cap() {
        let mut s = GroupScheduler::new(10, 100, 8, 1, 1);
        assert_eq!(s.budget(GroupClass::Foreground), 80);
        assert_eq!(s.budget(GroupClass::Maintenance), 10);
        assert_eq!(s.budget(GroupClass::Checkpoint), 10);
        for _ in 0..20 {
            s.refill();
        }
        assert_eq!(s.budget(GroupClass::Foreground), 100, "cap bounds the burst");
        assert_eq!(s.budget(GroupClass::Maintenance), 100);
        assert_eq!(s.budget(GroupClass::Checkpoint), 100);
    }

    #[test]
    fn charge_is_saturating() {
        let mut s = GroupScheduler::new(10, 100, 1, 1, 1);
        s.charge(GroupClass::Foreground, 9999);
        assert_eq!(s.budget(GroupClass::Foreground), 0);
        s.refill();
        assert_eq!(s.budget(GroupClass::Foreground), 10, "recovers by quantum, not debt");
    }

    #[test]
    fn maintenance_keeps_progressing_under_foreground_load() {
        // The HoL guarantee in miniature: however much foreground charges,
        // maintenance's refill is untouched.
        let mut s = GroupScheduler::new(10, 1000, 8, 1, 1);
        for _ in 0..100 {
            s.refill();
            let fg = s.budget(GroupClass::Foreground);
            s.charge(GroupClass::Foreground, fg); // saturate foreground
            s.charge(GroupClass::Maintenance, 5);
            s.charge(GroupClass::Checkpoint, 5);
        }
        assert!(s.budget(GroupClass::Maintenance) >= 5, "maintenance never starved");
        assert!(s.budget(GroupClass::Checkpoint) >= 5, "checkpoint never starved");
    }
}

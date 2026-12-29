//! What the tiered namespaces may take of this machine's memory. Each cell keeps
//! up to `MEM-BUDGET` + `MAINTAIN-SLICE` of a namespace's records in memory
//! (ADR-0053 D1), and `maxmemory` counts none of them: budgets whose sum passes
//! the machine's memory are met first by its out-of-memory killer. So the
//! catalog's writer, which every `CREATE`, `SET` and `DROP` passes, compares the
//! two; it says so and refuses nothing.

use std::sync::atomic::{AtomicU64, Ordering};

use inf_runtime::lines::say;
use inf_store::NsSpec;

use super::{CatalogWriter, ControlHandle, DdlGauges};

/// The budgets' sum over cells and namespaces, and the memory it is held
/// against; 0 memory is not known, and nothing passes it.
#[derive(Default, Debug)]
pub(super) struct TierBudgets {
    sum: AtomicU64,
    memory: AtomicU64,
}

impl TierBudgets {
    fn read(&self) -> (u64, u64) {
        (self.sum.load(Ordering::Relaxed), self.memory.load(Ordering::Relaxed))
    }

    fn over(&self) -> bool {
        let (sum, memory) = self.read();
        memory > 0 && sum > memory
    }

    /// Changes one of the two, and gives the line to say where the sum is past
    /// the memory now and was not before.
    fn moved(&self, change: impl FnOnce(&TierBudgets)) -> Option<String> {
        let before = self.over();
        change(self);
        let (sum, memory) = self.read();
        (self.over() && !before).then(|| {
            format!(
                "WARNING: the tiered namespaces may keep {sum} bytes in memory (cells x \
                 (MEM-BUDGET + MAINTAIN-SLICE), each namespace), and this process may take \
                 {memory}: lower a budget with INF.NS SET (INFO tiering_budget_over_memory:1)"
            )
        })
    }
}

/// What `specs` may keep in memory over `cells` cells.
fn budgets(specs: &[NsSpec], cells: usize) -> u64 {
    let slice = |bytes| if cfg!(inf_canary_tier_budget_drops_slice) { 0 } else { bytes };
    let tiers = specs.iter().filter_map(|spec| spec.tier.as_ref());
    let cell = tiers.fold(0_u64, |sum, tier| {
        sum.saturating_add(tier.mem_budget_bytes).saturating_add(slice(tier.maintain_slice_bytes))
    });
    cell.saturating_mul(cells as u64)
}

impl CatalogWriter {
    /// The budgets of the section last shaped, against the memory.
    pub(super) fn judge_tier_budgets(&self) {
        let sum = budgets(&self.namespaces.entries, self.handle.ckpt_board().cell_count());
        let held = &self.handle.gauges.tier_budgets;
        held.moved(|held| held.sum.store(sum, Ordering::Relaxed)).into_iter().for_each(say);
    }
}

impl ControlHandle {
    /// What this process may take, read by the host once and before any cell
    /// serves: the budgets of the catalog it booted are held against it here.
    pub fn set_machine_memory(&self, bytes: u64) {
        let held = &self.gauges.tier_budgets;
        held.moved(|held| held.memory.store(bytes, Ordering::Relaxed)).into_iter().for_each(say);
    }
}

impl DdlGauges {
    /// The tiered budgets' sum, the memory it is held against (0: not known),
    /// and whether it is past it.
    pub fn tier_budgets(&self) -> (u64, u64, bool) {
        let (sum, memory) = self.tier_budgets.read();
        (sum, memory, self.tier_budgets.over())
    }
}

#[cfg(test)]
mod tests {
    use inf_store::{NsMode, TierSpec};

    use super::*;

    const BUDGET: u64 = 32 << 20;
    const SLICE: u64 = 2 << 20;

    fn spec(id: u32, tiered: bool) -> NsSpec {
        let tier = TierSpec { maintain_slice_bytes: SLICE, ..TierSpec::for_budget(BUDGET) };
        NsSpec {
            id: inf_log::NsId(id),
            name: format!("ns{id}").into_bytes(),
            mode: NsMode::Durable,
            fsync: Some(inf_log::FsyncClass::Always),
            policy: None,
            maxmemory: None,
            tier: tiered.then_some(tier),
            path_entries_max: None,
        }
    }

    /// The sum is each tiered namespace's budget and slice, on every cell. A
    /// line is given as it first passes the memory, by either of the two, and
    /// again only once it has been back under it.
    #[test]
    fn the_tiered_budgets_are_held_against_the_machines_memory() {
        const CELLS: usize = 3;
        let one = CELLS as u64 * (BUDGET + SLICE);
        let held = TierBudgets::default();
        let specs = [spec(16, true), spec(17, false), spec(18, true)];
        let sum = |count: usize| budgets(&specs[..count], CELLS);
        assert_eq!([0, 1, 2, 3].map(sum), [0, one, one, 2 * one], "A SUM WITHOUT ITS SLICES");
        let to = |count| held.moved(|held| held.sum.store(sum(count), Ordering::Relaxed));
        let memory = |bytes| held.moved(|held| held.memory.store(bytes, Ordering::Relaxed));
        assert_eq!(to(3), None, "no memory is known");
        let line = memory(2 * one - 1).expect("a boot over its memory says so");
        assert!(line.contains(&(2 * one).to_string()) && line.contains(&(2 * one - 1).to_string()));
        assert_eq!((to(3), held.over()), (None, true), "said once");
        assert_eq!((to(1), held.over()), (None, false), "back under it");
        assert!(to(3).is_some(), "and past it again");
        assert_eq!((memory(2 * one), held.over()), (None, false), "all of it is not past it");
    }
}

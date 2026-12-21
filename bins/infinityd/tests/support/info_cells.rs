//! A cell's own `INFO` counter, summed over every cell of a node. The node
//! places each connection on one cell, whose `INFO` names it (`cell:`), so
//! the sum reads one fresh connection's `INFO` at a time until each cell has
//! answered.

/// The counter `name` of each of `CELLS` cells, summed; `None` when a cell's
/// `INFO` has no such line. `info` answers one fresh connection's `INFO` text.
/// 64 connections a cell reach every cell; past them it panics.
pub fn cells_summed<const CELLS: usize>(
    name: &str,
    mut info: impl FnMut() -> String,
) -> Option<u64> {
    let mut counts: [Option<Option<u64>>; CELLS] = [None; CELLS];
    for _ in 0..64 * CELLS {
        let text = info();
        let field = |name: &str| {
            text.lines().find_map(|line| line.strip_prefix(name)?.trim().parse::<u64>().ok())
        };
        let cell = usize::try_from(field("cell:").expect("INFO names its cell")).expect("cell");
        counts[cell] = Some(field(name));
        if counts.iter().all(Option::is_some) {
            return counts.into_iter().map(|count| count.expect("read above")).sum();
        }
    }
    panic!("{} connections left a cell unreached: {counts:?}", 64 * CELLS);
}

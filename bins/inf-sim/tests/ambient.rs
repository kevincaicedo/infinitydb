//! Lives of `m45-ambient` short enough for the edit loop: the corpus's stand in
//! one test with every other scenario's, a hundred seconds long. The sweep is
//! what judges the scenario; these say that a life still runs and is green.

use inf_sim::ql_dst::run_ambient_single;

fn green(cells: u16, seeds: [u64; 2]) {
    for seed in seeds {
        let report = run_ambient_single(seed);
        assert!(report.ql.ok(), "seed {seed:#x}: {:?}", report.ql.violations);
        assert_eq!(report.ql.cells, cells, "seed {seed:#x} drew another cell count");
    }
}

/// A stopped writer and two repairs; a stopped writer and four.
#[test]
fn two_lives_at_two_cells_are_green() {
    green(2, [0xD5EE_0103, 0xD5EE_0050]);
}

/// Boots refused after a stop; five of them after a cut.
#[test]
fn two_lives_at_four_cells_are_green() {
    green(4, [0xD5EE_0104, 0xD5EE_0029]);
}

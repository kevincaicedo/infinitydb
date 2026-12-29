//! What a durable row asks of the drive before it boots a node on it, and
//! what each such node then tells of the drive it met (ADR-0279 D9).
//!
//! A node probes the drive as it boots and paces its tier flush at the rate
//! it read for its whole life (ADR-0088), so one that boots while the drive
//! digests the bytes before it runs slow ever after. The wait stands before
//! each boot, the same for every arm and before any figure exists. Both are
//! told; no row is judged by them.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::Path;
use std::time::Instant;

use crate::cli::Flags;
use crate::gaterun::{max_field, sum_field};

const MIB: usize = 1 << 20;
/// The write that asks: sequential, one file, one `fdatasync`.
const ASK_MIB: usize = 32;
/// Half of what this write gives on the drive at rest: 2,056 MiB/s by the
/// median of ten, 1,610 the least (2026-12-29).
const AWAKE_MIB_S: f64 = 1028.0;
/// Rests a run takes beyond its rows' own, all its nodes together
/// (`--drive-rests`): past them a node boots on the drive as it is.
const RESTS: u32 = 5;

/// The drive under a run's durable nodes: the rests it may still take, and
/// how long one is.
#[derive(Debug)]
pub(crate) struct Drive {
    rest_s: u64,
    rests: u32,
    left: u32,
}

impl Default for Drive {
    fn default() -> Drive {
        Drive { rest_s: 0, rests: RESTS, left: RESTS }
    }
}

impl Drive {
    /// A rest is as long as a row's own idle before a leg.
    pub(crate) fn of(flags: &Flags) -> Result<Drive, String> {
        let rests = flags
            .get("drive-rests")
            .map_or(Ok(RESTS), str::parse)
            .map_err(|e| format!("--drive-rests: {e}"))?;
        Ok(Drive { rest_s: crate::m45rows::reference_idle_s(flags)?, rests, left: rests })
    }

    /// Waits for an awake drive under `root`, where `node` is about to boot:
    /// a line for each try.
    pub(crate) fn awake(&mut self, root: &Path, node: &str) -> Result<Vec<String>, String> {
        let rest_s = self.rest_s;
        std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
        self.wait(
            node,
            || ask(root),
            || {
                #[allow(clippy::disallowed_methods)] // bench orchestration idle, not cell code
                std::thread::sleep(std::time::Duration::from_secs(rest_s));
            },
        )
    }

    fn wait(
        &mut self,
        node: &str,
        mut ask: impl FnMut() -> Result<f64, String>,
        mut rest: impl FnMut(),
    ) -> Result<Vec<String>, String> {
        let mut told = Vec::new();
        loop {
            let rate = ask()?;
            let line = format!("drive before {node}: {rate:.0} MiB/s over {ASK_MIB} MiB synced");
            if rate >= AWAKE_MIB_S {
                told.push(line);
                return Ok(told);
            }
            if self.left == 0 {
                told.push(format!(
                    "{line}, under {AWAKE_MIB_S:.0} with its {} rests taken: it boots all the same",
                    self.rests
                ));
                return Ok(told);
            }
            told.push(format!(
                "{line}, under {AWAKE_MIB_S:.0}: rests {} s, {} of {}",
                self.rest_s,
                self.rests - self.left + 1,
                self.rests
            ));
            self.left -= 1;
            rest();
        }
    }
}

/// One write of [`ASK_MIB`] into a file of its own under `root`, synced:
/// MiB a second. The file goes with it.
fn ask(root: &Path) -> Result<f64, String> {
    let path = root.join(format!("inf-drive-ask-{}", std::process::id()));
    let failed = |e: std::io::Error| format!("{}: {e}", path.display());
    let block = vec![0xA5_u8; MIB];
    let mut file = std::fs::File::create(&path).map_err(failed)?;
    let began = Instant::now();
    let wrote =
        (0..ASK_MIB).try_for_each(|_| file.write_all(&block)).and_then(|()| file.sync_data());
    let took = began.elapsed().as_secs_f64().max(1e-9);
    drop(file);
    let removed = std::fs::remove_file(&path);
    wrote.and(removed).map_err(failed)?;
    Ok(ASK_MIB as f64 / took)
}

/// A node's line: the write rate its boot probe read, all cells together (0
/// where it booted without a model), and the slowest thousandth of its syncs
/// since boot, on the worst cell. Read where the row's `fill` ended, it is
/// what the fill left; a later leg's figure tells no sync that was quicker.
pub(crate) fn node_line(node: &str, fill: bool, infos: &[BTreeMap<String, String>]) -> String {
    let probed = sum_field(infos, "io_budget_write_bytes_per_s") / MIB as u64;
    let sync = max_field(infos, "fsync_latency_p999_us");
    let after = if fill { "fill" } else { "boot" };
    format!("node {node}: probed_write_mib_s={probed} {after}_sync_us={sync}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `drive`'s tries before one node, over these rates: its lines, and how
    /// often it rested.
    fn tries(drive: &mut Drive, rates: &[f64]) -> (Vec<String>, u32) {
        let (mut rates, mut rested) = (rates.iter(), 0);
        let told = drive
            .wait(
                "n",
                || rates.next().copied().ok_or("asked once too often".into()),
                || rested += 1,
            )
            .expect("each try has a rate");
        assert_eq!(rates.next(), None, "a rate was never asked for");
        (told, rested)
    }

    #[test]
    fn a_node_waits_until_the_drive_is_awake() {
        let mut drive = Drive { rest_s: 40, ..Drive::default() };
        let (told, rested) = tries(&mut drive, &[1028.0]);
        assert_eq!(
            (told, rested),
            (vec!["drive before n: 1028 MiB/s over 32 MiB synced".into()], 0)
        );
        let (told, rested) = tries(&mut drive, &[41.0, 1027.0, 2056.0]);
        assert_eq!(rested, 2);
        assert_eq!(
            told[0],
            "drive before n: 41 MiB/s over 32 MiB synced, under 1028: rests 40 s, 1 of 5"
        );
        assert!(told[1].ends_with("rests 40 s, 2 of 5"), "{told:?}");
        assert_eq!(told[2], "drive before n: 2056 MiB/s over 32 MiB synced");
    }

    #[test]
    fn a_run_rests_so_often_and_then_boots_all_the_same() {
        let mut drive = Drive::default();
        let (told, rested) = tries(&mut drive, &[41.0; 6]);
        assert_eq!((told.len(), rested), (6, 5));
        assert!(
            told[5].ends_with("under 1028 with its 5 rests taken: it boots all the same"),
            "{told:?}"
        );
        // The next node of the run asks once and takes no rest of its own.
        assert_eq!(tries(&mut drive, &[41.0]).1, 0);
        let none = &mut Drive { rests: 0, left: 0, ..Drive::default() };
        assert_eq!(tries(none, &[41.0]).1, 0);
    }

    #[test]
    fn the_write_that_asks_leaves_no_file() {
        let root = std::env::temp_dir().join(format!("inf-bench-drive-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("a directory of its own");
        assert!(ask(&root).expect("it writes") > 0.0);
        assert_eq!(std::fs::read_dir(&root).expect("it is there").count(), 0);
        std::fs::remove_dir(&root).expect("empty");
        assert!(ask(&root).is_err(), "no directory, no rate");
    }

    #[test]
    fn a_nodes_line_adds_its_cells_rates_and_takes_the_worst_sync() {
        let cell = |rate: &str, sync: &str| {
            BTreeMap::from([
                ("io_budget_write_bytes_per_s".to_owned(), rate.to_owned()),
                ("fsync_latency_p999_us".to_owned(), sync.to_owned()),
            ])
        };
        let infos = [cell("119734272", "5000"), cell("119734272", "121126")];
        assert_eq!(
            node_line("s29 rep0", true, &infos),
            "node s29 rep0: probed_write_mib_s=228 fill_sync_us=121126"
        );
        assert_eq!(node_line("s36", false, &[]), "node s36: probed_write_mib_s=0 boot_sync_us=0");
    }
}

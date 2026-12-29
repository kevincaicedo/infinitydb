//! What a durable row asks of the drive before it boots a node on it, and
//! what each such node then tells of the drive it met (ADR-0279 D9).
//!
//! A data directory's first boot probes the drive once and keeps the figure
//! (ADR-0091 D1), and its node paces its checkpoints and its tier flush by it
//! (ADR-0088): one that boots while the drive digests the bytes before it
//! runs slow ever after. The wait stands before each boot, the same for every
//! arm and before any figure exists. A probe writes some 6.4 GB itself, so a
//! campaign probes once and lays its file into each node's directory: the
//! state of any node after its first start. All is told here, judged nowhere.

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::cli::Flags;
use crate::gaterun::{max_field, sum_field};

const MIB: usize = 1 << 20;
/// The write that asks: sequential, one file, one `fdatasync`.
const ASK_MIB: usize = 32;
/// Half of what this write gives on the drive at rest: 2,056 MiB/s by the
/// median of ten, 1,610 the least (2026-12-29). The boot probe's own synced
/// writes of 1 MiB read 1,939 to 2,149 on an awake drive, 74 to 155 else.
const AWAKE_MIB_S: f64 = 1028.0;
/// Rests a run takes beyond its rows' own, all its nodes together
/// (`--drive-rests`): past them a node boots on the drive as it is.
const RESTS: u32 = 5;

/// The drive under a run's durable nodes: the rests it may still take, how
/// long one is, and the campaign's own probe of it.
#[derive(Debug)]
pub(crate) struct Drive {
    rest: Duration,
    rests: u32,
    left: u32,
    model: Option<PathBuf>,
}

impl Drive {
    /// A rest is as long as a row's own idle before a leg.
    pub(crate) fn of(flags: &Flags) -> Result<Drive, String> {
        let rests = flags
            .get("drive-rests")
            .map_or(Ok(RESTS), str::parse)
            .map_err(|e| format!("--drive-rests: {e}"))?;
        let rest = Duration::from_secs(crate::m45rows::reference_idle_s(flags)?);
        Ok(Drive { rest, rests, left: rests, model: crate::m2rows::probe_file(flags) })
    }

    /// Lays the campaign's `io-properties.toml`, where it has one, into the
    /// fresh data directory of a node about to boot, which then probes nothing.
    pub(crate) fn give_model(&self, dir: &Path) -> Result<bool, String> {
        crate::m2rows::lay_probe_file(self.model.as_deref(), dir)
    }

    /// Waits for an awake drive under `root`, where `node` is about to boot:
    /// a line for each try.
    pub(crate) fn awake(&mut self, root: &Path, node: &str) -> Result<Vec<String>, String> {
        std::fs::create_dir_all(root).map_err(|e| format!("{}: {e}", root.display()))?;
        #[allow(clippy::disallowed_methods)] // bench orchestration idle, not cell code
        let rest = std::thread::sleep;
        self.wait(node, || ask(root), rest)
    }

    fn wait(
        &mut self,
        node: &str,
        mut ask: impl FnMut() -> Result<f64, String>,
        mut rest: impl FnMut(Duration),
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
                self.rest.as_secs(),
                self.rests - self.left + 1,
                self.rests
            ));
            self.left -= 1;
            rest(self.rest);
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

/// A node's line: the write rate of its device model, all cells together (0
/// where it booted without one), by its own word where the model is from and
/// whether it is this drive's (`file:verified`, `probed-at-boot:verified`), and
/// the slowest thousandth of its syncs since boot, on the worst cell. Read
/// where the row's `fill` ended, it is what the fill left; a later leg's figure
/// tells no sync that was quicker.
pub(crate) fn node_line(node: &str, fill: bool, infos: &[BTreeMap<String, String>]) -> String {
    let probed = sum_field(infos, "io_budget_write_bytes_per_s") / MIB as u64;
    let sync = max_field(infos, "fsync_latency_p999_us");
    let said = |info: &BTreeMap<String, String>, key| {
        info.get(key).map_or("untold", String::as_str).to_owned()
    };
    let models: BTreeSet<String> = infos
        .iter()
        .map(|info| {
            said(info, "io_properties_source") + ":" + &said(info, "io_properties_identity")
        })
        .collect();
    let model = models.into_iter().collect::<Vec<_>>().join(",");
    let after = if fill { "fill" } else { "boot" };
    format!("node {node}: probed_write_mib_s={probed} model={model} {after}_sync_us={sync}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drive(args: &[&str]) -> Result<Drive, String> {
        let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
        let known = ["reference-box", "leg-idle-s", "drive-rests", "data-root", "model-absent"];
        let alone = ["reference-box", "model-absent"];
        Drive::of(&Flags::parse(&args, &alone, &known).expect("flags"))
    }

    /// `drive`'s tries before one node, over these rates: its lines, and the
    /// seconds that it rested.
    fn tries(drive: &mut Drive, rates: &[f64]) -> (Vec<String>, u64) {
        let (mut rates, mut rested) = (rates.iter(), 0);
        let told = drive
            .wait(
                "n",
                || rates.next().copied().ok_or("asked once too often".into()),
                |rest| rested += rest.as_secs(),
            )
            .expect("each try has a rate");
        assert_eq!(rates.next(), None, "a rate was never asked for");
        (told, rested)
    }

    #[test]
    fn a_node_waits_until_the_drive_is_awake() {
        let mut drive = drive(&["--reference-box"]).expect("a drive");
        let (told, rested) = tries(&mut drive, &[1028.0]);
        assert_eq!(
            (told, rested),
            (vec!["drive before n: 1028 MiB/s over 32 MiB synced".into()], 0)
        );
        let (told, rested) = tries(&mut drive, &[41.0, 1027.0, 2056.0]);
        assert_eq!(rested, 80);
        assert_eq!(
            told[0],
            "drive before n: 41 MiB/s over 32 MiB synced, under 1028: rests 40 s, 1 of 5"
        );
        assert!(told[1].ends_with("rests 40 s, 2 of 5"), "{told:?}");
        assert_eq!(told[2], "drive before n: 2056 MiB/s over 32 MiB synced");
    }

    #[test]
    fn a_run_rests_so_often_and_then_boots_all_the_same() {
        let mut run = drive(&["--leg-idle-s", "7"]).expect("a drive");
        let (told, rested) = tries(&mut run, &[41.0; 6]);
        assert_eq!((told.len(), rested), (6, 35));
        assert!(
            told[5].ends_with("under 1028 with its 5 rests taken: it boots all the same"),
            "{told:?}"
        );
        // The next node of the run asks once and takes no rest of its own.
        assert_eq!(tries(&mut run, &[41.0]).1, 0);
        // A part's later run has what the runs before it left.
        let mut later = drive(&["--reference-box", "--drive-rests", "1"]).expect("a drive");
        let (told, rested) = tries(&mut later, &[41.0; 2]);
        assert_eq!(rested, 40);
        assert!(told[1].ends_with("with its 1 rests taken: it boots all the same"), "{told:?}");
        assert!(drive(&["--drive-rests", "many"]).is_err());
    }

    #[test]
    fn a_run_that_named_no_drive_boots_no_node_on_it() {
        let mut run = crate::gaterun::Measurements::owing(&[]);
        assert_eq!(run.await_drive("/", "n"), Err("this run named no drive to ask".into()));
        assert_eq!(run.give_model("/"), Err("this run named no drive to ask".into()));
    }

    #[test]
    fn a_node_gets_the_campaigns_model_where_there_is_one() {
        let root = std::env::temp_dir().join(format!("inf-bench-model-{}", std::process::id()));
        let node = root.join("node");
        std::fs::create_dir_all(&node).expect("directories of its own");
        let named = ["--data-root", root.to_str().expect("UTF-8")];
        let laid = node.join("io-properties.toml");
        let given = |args: &[&str]| drive(args).expect("a drive").give_model(&node);
        assert_eq!((given(&named), laid.exists()), (Ok(false), false));
        std::fs::write(root.join("io-properties.toml"), "a model").expect("it writes");
        assert_eq!(given(&[&named[..], &["--model-absent"]].concat()), Ok(false));
        assert!(!laid.exists(), "withheld");
        assert_eq!(given(&named), Ok(true));
        assert_eq!(std::fs::read_to_string(&laid).expect("it is laid"), "a model");
        std::fs::remove_dir_all(&root).expect("its own");
        assert!(given(&named).is_ok_and(|laid| !laid), "a root that is gone has no model");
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
        let cell = |rate: &str, sync: &str, source: &str| {
            BTreeMap::from([
                ("io_budget_write_bytes_per_s".to_owned(), rate.to_owned()),
                ("fsync_latency_p999_us".to_owned(), sync.to_owned()),
                ("io_properties_source".to_owned(), source.to_owned()),
                ("io_properties_identity".to_owned(), "verified".to_owned()),
            ])
        };
        let infos = [cell("119734272", "5000", "file"), cell("119734272", "121126", "file")];
        assert_eq!(
            node_line("s29 rep0", true, &infos),
            "node s29 rep0: probed_write_mib_s=228 model=file:verified fill_sync_us=121126"
        );
        let mixed = [cell("0", "7", "file"), cell("0", "5", "absent"), BTreeMap::new()];
        assert_eq!(
            node_line("s36", false, &mixed),
            "node s36: probed_write_mib_s=0 model=absent:verified,file:verified,untold:untold \
             boot_sync_us=7"
        );
    }
}

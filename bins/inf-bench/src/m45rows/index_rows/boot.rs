//! The boot row: a durable node of four cells, 10⁷ documents of the corpus
//! under four indexes, killed and booted cold.
//!
//! The image is a boundary checkpoint, the indexes' sidecars among it, and a
//! tail of documents written after it. The node is killed with every write
//! acknowledged, the image left idle and its files dropped from the page
//! cache before each boot. A boot runs from the spawn to `loading:0` on every
//! cell; the row reads the median of its boots, and their own spread is its
//! control: one binary on one image.
//!
//! The drive is settled first, by boots the row never reads: it still writes
//! back what the fill and the checkpoint gave it, and the first boot stands
//! behind that. [`SETTLED`] says when it is; one that never is gives no row.
//!
//! Engagement is the recovery's own count: every document recovered, every
//! index loaded from its sidecar and none rebuilt, the image read from the
//! device, and equalities that answer from both sides of the checkpoint.
//! Planted in every session: a small image with no index read as this one and
//! one booted from the page cache, each `VACUOUS`, and a boot of this one held
//! stopped past the bar, `RED`.

use crate::gaterun::launch_infinityd;
use crate::gaterun::proc::read_io_bytes;
use crate::load::split::Placement;
use crate::m2rows::copy_probe_file;
use crate::m45rows::ql_talk::{Ask, QueryClass};
use crate::m45rows::s39d::{
    S39D_PHASE_NAMES, S39dPhases, s39d_cache_evict, s39d_checkpoint_wait, s39d_recovered,
    s39d_settle_truncation,
};
use crate::m45rows::{S35_LEG_IDLE_S, s35_idle};

use super::query_leg::{Judge, Leg, expect, note_rows, until_decided, vacuous_for};
use super::*;

use std::os::unix::fs::MetadataExt;

/// How far apart the boots may stand, and how far from its bar a reading must.
const BOOT_BUDGET_PERCENT: f64 = 10.0;
/// When the drive is settled, fixed before any boot is read: two boots in a
/// row no further apart than half of the row's budget. Which boots the row
/// counts never depends on what a counted one reads.
const SETTLED: Settled = Settled { apart_percent: 5.0, boots_max: 8 };
/// Equalities a booted node answers: enough to meet the tail's documents,
/// one in fifty.
const EQUALITIES_A_SECOND: u64 = 10_000;
/// What a cold boot reads from the device of the log it holds. The checkpoint
/// is owed whole: ten times the log, it would hide one read from the cache.
const COLD_LOG_PERCENT: u64 = 90;

/// One image and what is owed of a boot of it.
struct Image<'r> {
    run: &'r Run<'r>,
    dir: String,
    /// Documents under the checkpoint, and written after it.
    warm: u64,
    tail: u64,
}

/// One boot, read.
struct Boot {
    wall_s: f64,
    /// Each cell's phases, by its own clock.
    cells: Vec<S39dPhases>,
    /// What the process read from the device before it served.
    read_bytes: u64,
    /// The log the device held before the boot, over the cells.
    log_held: u64,
    /// Indexes loaded from their sidecars, those rebuilt, damaged sections,
    /// and the entries loaded, over the cells.
    sidecars: [u64; 4],
    /// Why its equalities were no answer.
    wrong: Option<String>,
}

impl fmt::Display for Boot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let slowest = self.cells.iter().max_by_key(|cell| cell.total_us);
        let phases: Vec<String> = slowest
            .into_iter()
            .flat_map(|cell| S39D_PHASE_NAMES.iter().zip(cell.phase_us()))
            .map(|(name, us)| format!("{name} {:.2} s", us as f64 / 1e6))
            .collect();
        let [loaded, rebuilt, damaged, entries] = self.sidecars;
        write!(
            f,
            "{:.2} s to serve, its slowest cell: {} · {} records · {} KiB of checkpoint and {} \
             of log read, {} of log written, {} from the device · sidecars \
             loaded {loaded}, rebuilt {rebuilt}, damaged sections {damaged}, entries {entries}",
            self.wall_s,
            phases.join(", "),
            self.records(),
            self.phase_bytes()[0] >> 10,
            self.phase_bytes()[1] >> 10,
            self.log_held >> 10,
            self.read_bytes >> 10,
        )
    }
}

impl Boot {
    fn records(&self) -> u64 {
        self.cells.iter().map(|cell| cell.records).sum()
    }

    /// What the phases read of the checkpoint and of the log, over the cells.
    fn phase_bytes(&self) -> [u64; 2] {
        let bytes = self.cells.iter().map(S39dPhases::bytes);
        bytes.fold([0; 2], |sum, at| [sum[0] + at[0], sum[1] + at[1]])
    }

    /// The least a cold boot of `image` reads from the device: the checkpoint,
    /// which holds each document written before it, and the log's share. The
    /// phases read a segment's holes too, for which no device is asked, and
    /// some of the log twice, so what it held before the boot is counted; it
    /// holds each document of the tail.
    fn cold_bytes(&self, image: &Image<'_>) -> u64 {
        let ([checkpoint, log], document) = (self.phase_bytes(), DOCUMENT_BYTES as u64);
        let log = log.min(self.log_held).max(image.tail * document);
        checkpoint.max(image.warm * document) + log / 100 * COLD_LOG_PERCENT
    }

    /// What the boot lacks to be a cold one of `image` under `indexes`.
    fn short(&self, image: &Image<'_>, indexes: u64) -> Option<String> {
        let written = image.warm + image.tail;
        let recovered = self.records();
        if recovered < written {
            return Some(format!("{recovered} of {written} records recovered"));
        }
        let [loaded, rebuilt, _, entries] = self.sidecars;
        let owed = indexes * CELLS.get() as u64;
        if (loaded, rebuilt) != (owed, 0) {
            return Some(format!("{loaded} of {owed} indexes loaded, {rebuilt} rebuilt"));
        }
        if entries < indexes * image.warm {
            return Some(format!("{entries} of {} entries loaded", indexes * image.warm));
        }
        let cold = self.cold_bytes(image);
        (self.read_bytes < cold)
            .then(|| format!("{} of {cold} bytes from the device: no cold boot", self.read_bytes))
    }
}

impl<'r> Image<'r> {
    /// Writes an image under `indexes` indexes and kills its node.
    fn written(
        run: &'r Run<'r>,
        dir: String,
        (warm, tail): (u64, u64),
        indexes: usize,
        log: &mut Log,
    ) -> Result<Image<'r>, String> {
        let image = Image { run, dir, warm, tail };
        std::fs::create_dir_all(&image.dir).map_err(|e| format!("{}: {e}", image.dir))?;
        copy_probe_file(run.flags, std::path::Path::new(&image.dir))?;
        let mut node = Node::launch(run.infinityd, &image.dir, (CELLS, warm), run.size)?;
        let (port, cells, began) = (node.guard.port, CELLS.get() as u16, Instant::now());
        acknowledged(port, &["INF.NS", "CREATE", "docs", "MODE", "durable", "FSYNC", "always"])?;
        node.store("docs", warm, DOCUMENT_BYTES)?;
        let filled_s = began.elapsed().as_secs_f64();
        node.index("docs", &FIELDS[..indexes], warm)?;
        let checkpoint_s = s39d_checkpoint_wait(port)?;
        let smoke = run.size.noise_percent.is_some();
        let settle = Duration::from_millis(if smoke { 250 } else { 2_000 });
        let bound = Duration::from_secs(60);
        s39d_settle_truncation(port, cells, None, began, settle, bound)?;
        let corpus = &node.corpus;
        fill(port, CELLS, "docs", tail, |index, scratch, tx| {
            corpus.push_fill(warm + index, DOCUMENT_BYTES, scratch, tx);
        })?;
        log.note(format!(
            "an image of {warm} documents, indexes: {indexes}, filled in {filled_s:.0} s, its \
             checkpoint in {checkpoint_s:.1} s, and {tail} documents after it"
        ));
        Ok(image)
    }

    /// Boots the image cold and reads it, the process held stopped for `held`
    /// from its spawn. The node is killed after.
    fn boot(&self, held: Duration) -> Result<Boot, String> {
        s39d_cache_evict(self.run.flags, self.run.infinityd, &self.dir, "index-rows")?;
        self.boot_as_it_is(held)
    }

    /// [`Image::boot`] with the files left in the page cache.
    fn boot_as_it_is(&self, held: Duration) -> Result<Boot, String> {
        let (run, cells) = (self.run, CELLS.get() as u16);
        let log_held = log_held(&self.dir)?;
        let mut args = vec!["--data-dir", self.dir.as_str()];
        args.extend(NODE_PINS);
        let (mut guard, spawned) = launch_infinityd(run.infinityd, cells, &args)?;
        if !held.is_zero() {
            signal(guard.pid(), "-STOP")?;
            #[allow(clippy::disallowed_methods)] // a bench driver's thread, no cell's
            std::thread::sleep(held);
            signal(guard.pid(), "-CONT")?;
        }
        let (wall_s, infos) = s39d_recovered(&mut guard, cells, spawned)?;
        let read_bytes = read_io_bytes(guard.pid(), None)
            .map_err(|e| format!("the booted node's /proc/<pid>/io: {e}"))?;
        let sums = [
            "idx_sidecar_loaded",
            "idx_sidecar_rebuilt",
            "idx_sidecar_damaged",
            "idx_sidecar_entries_loaded",
        ];
        Ok(Boot {
            wall_s,
            cells: infos.iter().map(S39dPhases::from_info).collect(),
            read_bytes,
            log_held,
            sidecars: sums.map(|name| sum_field(&infos, name)),
            wrong: self.equalities(guard)?,
        })
    }

    /// Why a second of equalities over the image's documents is no answer.
    fn equalities(&self, guard: ServerGuard) -> Result<Option<String>, String> {
        let mut node = Node::on(guard, (CELLS, self.warm + self.tail), self.run.size)?;
        let leg = Leg {
            ask: Ask::Only(QueryClass::Equality),
            offered: Some(EQUALITIES_A_SECOND),
            connections: 16,
            placement: Placement::Balance,
            timed: false,
            turns: crate::m45rows::ql_load::Turns::Alike,
            writes: None,
            duration: Duration::from_secs(1),
        };
        let read = node.query(leg)?;
        Ok(read.fault(self.run.size).or_else(|| read.short_of_points(0)))
    }
}

/// The bytes the segments under `dir` hold on the device, their holes left out.
fn log_held(dir: &str) -> Result<u64, String> {
    let mut held = 0;
    for cell in 0..CELLS.get() {
        let log = format!("{dir}/shard-{cell}/log");
        let at = |e: std::io::Error| format!("{log}: {e}");
        for entry in std::fs::read_dir(&log).map_err(at)? {
            let meta = entry.and_then(|entry| entry.metadata()).map_err(at)?;
            // `st_blocks` counts 512 bytes whatever the filesystem's block.
            held += meta.len().min(meta.blocks() * 512);
        }
    }
    Ok(held)
}

/// `kill <signal> <pid>`.
fn signal(pid: u32, signal: &str) -> Result<(), String> {
    let kill = std::process::Command::new("kill")
        .args([signal, &pid.to_string()])
        .status()
        .map_err(|e| format!("kill {signal}: {e}"))?;
    if !kill.success() {
        return Err(format!("kill {signal} {pid}: {kill}"));
    }
    Ok(())
}

/// `boots` of `image` read as the row's, under four indexes.
fn reading(boots: &[Boot], image: &Image<'_>) -> Reading {
    let mut walls: Vec<f64> = boots.iter().map(|boot| boot.wall_s).collect();
    let least = walls.iter().copied().reduce(f64::min).unwrap_or(f64::NAN);
    let most = walls.iter().copied().reduce(f64::max).unwrap_or(f64::NAN);
    let short = boots.iter().find_map(|boot| boot.short(image, INDEXED as u64));
    // A node with no index answers no equality on one: what it lacks is
    // named first.
    let wrong = boots.iter().find_map(|boot| boot.wrong.clone());
    Reading {
        fault: wrong.filter(|_| short.is_none()),
        short,
        lifted: None,
        lowered: None,
        control: Control::Pair([least, most]),
        value: median(&mut walls),
        range: [least, most],
    }
}

/// The rule by which the drive is settled before the boots that count.
struct Settled {
    apart_percent: f64,
    boots_max: usize,
}

impl Settled {
    /// Whether the last two of `walls` say so.
    fn by(&self, walls: &[f64]) -> bool {
        let [.., before, last] = walls else { return false };
        let (least, most) = (before.min(*last), before.max(*last));
        (most / least - 1.0) * 100.0 <= self.apart_percent
    }

    /// Boots until the drive is settled, each one's seconds in the log. None
    /// of them is the row's.
    fn wait(
        &self,
        log: &mut Log,
        mut boot: impl FnMut() -> Result<f64, String>,
    ) -> Result<(), String> {
        let mut walls = Vec::with_capacity(self.boots_max);
        while walls.len() < self.boots_max {
            walls.push(boot()?);
            if self.by(&walls) {
                log.note(format!("the drive settled by boots not counted: {walls:.2?} s"));
                return Ok(());
            }
        }
        Err(format!("the drive did not settle in {} boots: {walls:.2?} s", self.boots_max))
    }
}

pub(super) fn session(run: &Run<'_>, dir: &str, log: &mut Log) -> Result<Session, String> {
    let size = run.size;
    let judge = Judge::exact(run, "idx_recovery_boot_s", BOOT_BUDGET_PERCENT)?;
    let shape = (size.boot_documents, size.boot_tail);
    let image = Image::written(run, format!("{dir}/image"), shape, INDEXED, log)?;
    let idle_s = if size.noise_percent.is_some() { 0 } else { S35_LEG_IDLE_S };
    s35_idle(idle_s, "the image's boots");
    let settled = SETTLED.wait(log, || Ok(image.boot(Duration::ZERO)?.wall_s));
    // A smoke's boots are milliseconds on a busy box: no two need agree.
    if size.noise_percent.is_none() {
        settled?;
    }
    let boots = until_decided(
        size.pure_replicates,
        log,
        |at, log| {
            let boot = image.boot(Duration::ZERO)?;
            log.leg(&format!("boot {at}"), &boot);
            Ok(boot)
        },
        |boots| vec![judge.row(reading(boots, &image))],
    )?;
    let rows = vec![judge.row(reading(&boots, &image))];
    note_rows(&rows, log);

    let small = (size.boot_plant_documents, size.boot_tail.min(size.boot_plant_documents));
    let plain = Image::written(run, format!("{dir}/plain"), small, 0, log)?;
    let plain = judge.row(reading(&[plain.boot(Duration::ZERO)?], &plain));
    let cached = Image::written(run, format!("{dir}/cached"), small, INDEXED, log)?;
    let cached = judge.row(reading(&[cached.boot_as_it_is(Duration::ZERO)?], &cached));
    let slow = judge.row(reading(&[image.boot(judge.past_bar())?], &image));
    let red = |verdict: &Verdict| *verdict == Verdict::Red;
    let no_index = |verdict: &Verdict| vacuous_for(verdict, "0 of 16 indexes loaded");
    let not_cold = |verdict: &Verdict| vacuous_for(verdict, "no cold boot");
    let planted = [
        expect("a node with no index", &plain, no_index, "VACUOUS", log),
        expect("a boot from the page cache", &cached, not_cold, "VACUOUS", log),
        expect("a boot held stopped", &slow, red, "RED", log),
    ];
    Ok(Session { rows, faults: Vec::new(), planted: planted.into_iter().flatten().collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOCUMENTS: u64 = 1_000;
    /// The four cells' checkpoints, and the log they hold: the rest of the
    /// 2,800,000 bytes of it the phases read is holes.
    const LOG_HELD: u64 = 500_000;
    const COLD_BYTES: u64 = 1_200_000 + LOG_HELD / 100 * 90;

    fn boot(wall_s: f64) -> Boot {
        let cell = |records| {
            let phases = "recover_ckpt_us:900000\r\nrecover_total_us:1000000\r\n\
                          recover_ckpt_bytes:300000\r\nrecover_replay_bytes:100000\r\n\
                          recover_audit_bytes:600000\r\n";
            let info = format!("{phases}recover_records:{records}\r\n");
            S39dPhases::from_info(&crate::resp::parse_info(info.as_bytes()))
        };
        Boot {
            wall_s,
            cells: vec![cell(275); 4],
            read_bytes: COLD_BYTES,
            log_held: LOG_HELD,
            sidecars: [16, 0, 0, 4 * DOCUMENTS],
            wrong: None,
        }
    }

    fn read(boots: &[Boot]) -> Verdict {
        let run = Run {
            flags: &Flags::parse(&[], &[], &[]).expect("no flag"),
            infinityd: &crate::node::NodeBinary::for_test(""),
            data_root: "",
            gates: &[],
            size: &PASS,
        };
        let image = Image { run: &run, dir: String::new(), warm: DOCUMENTS, tail: 100 };
        let bar = Bar { side: Side::AtMost, threshold: 15.0 };
        verdict(&reading(boots, &image), bar, BOOT_BUDGET_PERCENT)
    }

    #[test]
    fn a_boot_is_the_median_of_its_walls_and_their_spread_its_control() {
        assert_eq!(read(&[boot(8.0), boot(8.5), boot(8.2)]), Verdict::Pass);
        assert_eq!(read(&[boot(17.5)]), Verdict::Red);
        assert_eq!(read(&[boot(14.0), boot(14.1), boot(14.2)]), Verdict::Unresolved);
        assert_eq!(read(&[boot(13.4)]), Verdict::Pass);
        assert_eq!(read(&[boot(13.4), boot(14.2), boot(14.3)]), Verdict::Unresolved);
        assert!(matches!(read(&[boot(8.0), boot(9.0), boot(8.2)]), Verdict::Void(_)));
    }

    #[test]
    fn the_drive_is_settled_by_two_boots_in_a_row_and_never_by_two_apart() {
        for (walls, settled) in [
            (&[11.3][..], false),
            (&[20.0, 11.3], false),
            (&[20.0, 11.3, 11.0], true),
            (&[11.0, 11.5], true),
            (&[11.0, 11.6], false),
            (&[11.6, 11.0], false),
            (&[11.3, 20.0, 11.3], false),
        ] {
            assert_eq!(SETTLED.by(walls), settled, "{walls:?}");
        }
    }

    #[test]
    fn a_drive_that_never_settles_ends_at_its_bound_with_no_row() {
        let mut boots = 0;
        let mut log = Log::default();
        let settled = SETTLED.wait(&mut log, || {
            boots += 1;
            Ok(if boots % 2 == 0 { 20.0 } else { 11.0 })
        });
        assert!(settled.is_err_and(|why| why.contains("did not settle in 8 boots")));
        assert_eq!(boots, SETTLED.boots_max);
        boots = 0;
        let settled = SETTLED.wait(&mut log, || {
            boots += 1;
            Ok(if boots == 1 { 20.0 } else { 11.0 })
        });
        assert_eq!((settled, boots), (Ok(()), 3));
    }

    /// What is not the sidecar path from a cold device decides nothing.
    #[test]
    fn a_boot_that_did_not_load_its_image_is_vacuous() {
        let with = |sidecars, read_bytes| Boot { sidecars, read_bytes, ..boot(8.0) };
        let (loaded, bytes) = ([16, 0, 0, 4 * DOCUMENTS], COLD_BYTES);
        assert_eq!(read(&[with(loaded, bytes)]), Verdict::Pass);
        for (short, said) in [
            (with([0, 0, 0, 0], bytes), "0 of 16 indexes loaded"),
            (with([15, 1, 1, 4 * DOCUMENTS], bytes), "1 rebuilt"),
            (with([16, 0, 0, 4 * DOCUMENTS - 1], bytes), "3999 of 4000 entries"),
            (with(loaded, bytes - 1), "1649999 of 1650000 bytes from the device"),
            // One of the two from the page cache.
            (with(loaded, 1_200_000), "no cold boot"),
            (with(loaded, LOG_HELD), "no cold boot"),
        ] {
            let read = read(&[short]);
            let Verdict::Vacuous(why) = &read else { panic!("{read}") };
            assert!(why.contains(said), "{why}");
        }
        // Phases that counted no byte owe the documents all the same.
        let uncounted = "recover_ckpt_us:900000\r\nrecover_total_us:1000000\r\n\
                         recover_audit_bytes:600000\r\nrecover_records:275\r\n";
        let uncounted = S39dPhases::from_info(&crate::resp::parse_info(uncounted.as_bytes()));
        let uncounted = Boot { cells: vec![uncounted; 4], ..boot(8.0) };
        let half = Boot { read_bytes: 1_000 * 1_024, ..uncounted };
        assert!(matches!(read(&[half]), Verdict::Vacuous(why) if why.contains("of 1474000")));
        let lost = Boot { cells: vec![boot(8.0).cells[0]; 3], ..boot(8.0) };
        assert!(matches!(read(&[lost]), Verdict::Vacuous(why) if why.contains("825 of 1100")));
        let wrong = Boot { wrong: Some("a point without d:7".into()), ..boot(8.0) };
        assert!(matches!(read(&[wrong]), Verdict::Invalid(_)));
    }
}

//! Schema-1 loop snapshots and checked loaded-window arithmetic (ADR-0136).

use std::collections::BTreeMap;

use inf_foundation::LogHistogram;

/// Dense decimal counts need at most 40319 bytes; metadata fits in the remainder.
pub const REPLY_BYTES_MAX: usize = 64 * 1024;

#[derive(Debug)]
pub struct Snapshot {
    pub cell: u16,
    pub cells: u16,
    pub run_id: String,
    pub samples: u64,
    submits: u64,
    sqes: u64,
    counts: Box<[u64; LogHistogram::BUCKET_COUNT]>,
}

fn field<'a>(info: &'a BTreeMap<String, String>, name: &str) -> Result<&'a str, String> {
    info.get(name).map(String::as_str).ok_or_else(|| format!("missing {name}"))
}

fn integer(value: &str) -> Result<u64, String> {
    if value.is_empty() || value.len() > 20 || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid histogram integer".into());
    }
    value.parse().map_err(|_| "histogram integer overflow".into())
}

fn number(info: &BTreeMap<String, String>, name: &str) -> Result<u64, String> {
    integer(field(info, name)?).map_err(|error| format!("{name}: {error}"))
}

/// Fixed width and bounded bytes; a truncated list is never a zero tail.
pub fn decode_counts(text: &str) -> Result<Box<[u64; LogHistogram::BUCKET_COUNT]>, String> {
    if text.len() > LogHistogram::BUCKET_COUNT * 21 - 1 {
        return Err("histogram counts exceed schema-1 byte bound".into());
    }
    let mut counts = Box::new([0; LogHistogram::BUCKET_COUNT]);
    let mut fields = text.split(',');
    for count in counts.iter_mut() {
        *count = integer(fields.next().ok_or("histogram buckets missing")?)?;
    }
    if fields.next().is_some() {
        return Err("extra histogram buckets".into());
    }
    Ok(counts)
}

impl Snapshot {
    /// Persist the arithmetic inputs with the run, independently of rounded gate values.
    pub fn render(&self) -> String {
        use core::fmt::Write;
        let mut text = format!(
            "cell={} cells={} run_id={} samples={} submits={} sqes={}\ncounts=",
            self.cell, self.cells, self.run_id, self.samples, self.submits, self.sqes
        );
        for (index, count) in self.counts.iter().enumerate() {
            if index != 0 {
                text.push(',');
            }
            let _ = write!(text, "{count}");
        }
        text.push('\n');
        text
    }

    /// Decode only the schema's bounded fields, rejecting duplicate INFO names.
    pub fn decode_info(reply: &[u8]) -> Result<Option<Self>, String> {
        if reply.len() > REPLY_BYTES_MAX {
            return Err("loop histogram reply exceeds byte budget".into());
        }
        let text = core::str::from_utf8(reply).map_err(|_| "invalid loop histogram UTF-8")?;
        let mut info = BTreeMap::new();
        for line in text.lines() {
            let Some((name, value)) = line.split_once(':') else { continue };
            if !matches!(name, "cell" | "cells" | "run_id") && !name.starts_with("loop_histogram_")
            {
                continue;
            }
            if info.len() == 16 || name.len() > 64 {
                return Err("too many loop histogram fields".into());
            }
            if info.insert(name.to_owned(), value.to_owned()).is_some() {
                return Err(format!("duplicate loop histogram field {name}"));
            }
        }
        Self::parse(&info)
    }

    /// `None` is the explicitly pending first request, never a usable measurement.
    pub fn parse(info: &BTreeMap<String, String>) -> Result<Option<Self>, String> {
        if field(info, "loop_histogram_schema")? != "1" {
            return Err("unsupported loop histogram schema".into());
        }
        let cell = u16::try_from(number(info, "cell")?).map_err(|_| "invalid cell")?;
        let cells = u16::try_from(number(info, "cells")?).map_err(|_| "invalid cells")?;
        let run_id = field(info, "run_id")?;
        if cell >= cells || run_id.len() != 40 || !run_id.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("invalid loop histogram identity".into());
        }
        if info.contains_key("loop_histogram_pending") {
            if field(info, "loop_histogram_pending")? != "1"
                || info.keys().any(|key| {
                    key.starts_with("loop_histogram_")
                        && key != "loop_histogram_schema"
                        && key != "loop_histogram_pending"
                })
            {
                return Err("invalid pending loop histogram".into());
            }
            return Ok(None);
        }
        let counts = decode_counts(field(info, "loop_histogram_counts")?)?;
        let samples = number(info, "loop_histogram_samples")?;
        let sum = counts.iter().try_fold(0u64, |sum, count| sum.checked_add(*count));
        if sum != Some(samples) || samples != number(info, "loop_histogram_iterations")? {
            return Err("inconsistent loop histogram sample count".into());
        }
        Ok(Some(Self {
            cell,
            cells,
            run_id: run_id.to_owned(),
            samples,
            counts,
            submits: number(info, "loop_histogram_submits")?,
            sqes: number(info, "loop_histogram_sqes")?,
        }))
    }
}

/// The loop tripwire: a cell's loaded-window p99.9 is strictly under it
/// (ADR-0136 D5).
pub const TRIPWIRE_US: u64 = 500;

/// One cell's reading over a loaded window, by ADR-0136 D5's one estimator:
/// p99.9 is the upper bound of the bucket holding the rank ⌈0.999 n⌉ of the
/// window's n iterations; `over` counts the iterations in buckets whose
/// upper bound is at or over the caller's bar, so a reading is at most one
/// bucket early and never late.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowReading {
    pub samples: u64,
    pub p999_us: u64,
    /// The bucket p99.9 reads, for distances in buckets.
    pub p999_bucket: usize,
    pub over: u64,
    /// The highest occupied bucket's upper bound.
    pub top_us: u64,
}

impl WindowReading {
    /// The bar's iterations reach the rank: p99.9 reads at or over the bar.
    /// The least such count is ⌊n ÷ 1,000⌋ + 1.
    pub fn engaged(&self) -> bool {
        self.over > self.samples / 1_000
    }

    /// The count of iterations at or over the bar that p99.9 ranks.
    pub fn rank_count(&self) -> u64 {
        self.samples / 1_000 + 1
    }
}

/// `after` less `before`, both of one cell and one incarnation (ADR-0136
/// D1, D6), read once: a missing, empty, non-monotone or inconsistent
/// window is an error, never a reading.
pub fn window_reading(
    before: &Snapshot,
    after: &Snapshot,
    bar_us: u64,
) -> Result<WindowReading, String> {
    if before.cell != after.cell || before.cells != after.cells || before.run_id != after.run_id {
        return Err("loop histogram identity changed across window".into());
    }
    let samples = delta(before.samples, after.samples, "loop histogram samples")?;
    if samples == 0 {
        return Err("empty loop histogram window".into());
    }
    let rank = (u128::from(samples) * 999).div_ceil(1000);
    let (mut seen, mut over) = (0u128, 0u128);
    let (mut p999, mut top_us) = (None, None);
    for (index, (&begin, &end)) in before.counts.iter().zip(after.counts.iter()).enumerate() {
        let count = delta(begin, end, "loop histogram bucket")?;
        if count == 0 {
            continue;
        }
        let upper = LogHistogram::bucket_upper_bound(index).ok_or("a bucket past the schema")?;
        seen += u128::from(count);
        if seen >= rank && p999.is_none() {
            p999 = Some((index, upper));
        }
        if upper >= bar_us {
            over += u128::from(count);
        }
        top_us = Some(upper);
    }
    if seen != u128::from(samples) {
        return Err("inconsistent loop histogram delta".into());
    }
    let (p999_bucket, p999_us) = p999.ok_or("missing loop histogram percentile")?;
    Ok(WindowReading {
        samples,
        p999_us,
        p999_bucket,
        // At most `seen`, which equals the u64 `samples`.
        over: u64::try_from(over).map_err(|_| "loop histogram over-bar count")?,
        top_us: top_us.ok_or("missing loop histogram top")?,
    })
}

/// A window's quantile: its bucket's upper bound and width.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quantile {
    pub upper_us: u64,
    pub width_us: u64,
}

/// The `per_mille` quantile of `after` less `before`, by the exact ceiling
/// of its rank, under [`window_reading`]'s checks.
pub fn window_quantile(
    before: &Snapshot,
    after: &Snapshot,
    per_mille: u16,
) -> Result<Quantile, String> {
    let samples = window_reading(before, after, 0)?.samples;
    let rank = (u128::from(samples) * u128::from(per_mille)).div_ceil(1000);
    let (mut seen, mut below) = (0u128, 0);
    for (index, (&begin, &end)) in before.counts.iter().zip(after.counts.iter()).enumerate() {
        let upper = LogHistogram::bucket_upper_bound(index).ok_or("a bucket past the schema")?;
        seen += u128::from(delta(begin, end, "loop histogram bucket")?);
        if seen >= rank {
            return Ok(Quantile { upper_us: upper, width_us: upper - below });
        }
        below = upper;
    }
    Err("missing loop histogram percentile".into())
}

#[derive(Debug)]
pub struct CellWindow {
    pub cell: u16,
    pub samples: u64,
    pub p999_us: u64,
    submits: u64,
    sqes: u64,
}

fn delta(before: u64, after: u64, field: &str) -> Result<u64, String> {
    after.checked_sub(before).ok_or_else(|| format!("non-monotone {field}"))
}

impl CellWindow {
    fn between(before: &Snapshot, after: &Snapshot) -> Result<Self, String> {
        let reading = window_reading(before, after, TRIPWIRE_US)?;
        Ok(Self {
            cell: before.cell,
            samples: reading.samples,
            p999_us: reading.p999_us,
            submits: delta(before.submits, after.submits, "raw_submits")?,
            sqes: delta(before.sqes, after.sqes, "raw_sqes")?,
        })
    }
}

#[derive(Debug)]
pub struct LoadWindow {
    pub cells: Vec<CellWindow>,
    pub sqes_per_submit: f64,
    pub p999_us: u64,
}

impl LoadWindow {
    pub fn between(before: &[Snapshot], after: &[Snapshot]) -> Result<Self, String> {
        let expected = before.first().ok_or("no loop histogram cells")?.cells;
        if before.len() != usize::from(expected) || after.len() != before.len() {
            return Err("incomplete loop histogram cell set".into());
        }
        let mut cells = Vec::with_capacity(before.len());
        let (mut submits, mut sqes, mut p999_us) = (0u64, 0u64, 0);
        for (index, (begin, end)) in before.iter().zip(after).enumerate() {
            if usize::from(begin.cell) != index
                || begin.cells != expected
                || begin.run_id != before[0].run_id
            {
                return Err("inconsistent loop histogram cell set".into());
            }
            let window = CellWindow::between(begin, end)?;
            submits = submits.checked_add(window.submits).ok_or("raw_submits sum overflow")?;
            sqes = sqes.checked_add(window.sqes).ok_or("raw_sqes sum overflow")?;
            p999_us = p999_us.max(window.p999_us);
            cells.push(window);
        }
        if submits == 0 {
            return Err("empty submission window".into());
        }
        Ok(Self { cells, sqes_per_submit: sqes as f64 / submits as f64, p999_us })
    }
}

#[cfg(test)]
impl Snapshot {
    /// A snapshot holding `count` iterations of each `value`, in the buckets
    /// the cell's own histogram files them under.
    pub(crate) fn of_values(cell: u16, cells: u16, values: &[(u64, u64)]) -> Snapshot {
        let mut counts = Box::new([0u64; LogHistogram::BUCKET_COUNT]);
        for &(value, count) in values {
            let mut histogram = LogHistogram::new();
            histogram.record(value);
            let index = histogram.bucket_counts().iter().position(|&n| n == 1).unwrap();
            counts[index] += count;
        }
        Snapshot {
            cell,
            cells,
            run_id: "0".repeat(40),
            samples: counts.iter().sum(),
            submits: 0,
            sqes: 0,
            counts,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(cell: u16, cells: u16, values: &[(u64, u64)]) -> Snapshot {
        Snapshot::of_values(cell, cells, values)
    }

    fn wire(snapshot: &Snapshot) -> Vec<u8> {
        format!(
            "cell:{}\r\ncells:{}\r\nrun_id:{}\r\nloop_histogram_schema:1\r\n\
             loop_histogram_samples:{}\r\nloop_histogram_iterations:{}\r\n\
             loop_histogram_submits:{}\r\nloop_histogram_sqes:{}\r\n\
             loop_histogram_counts:{}\r\n",
            snapshot.cell,
            snapshot.cells,
            snapshot.run_id,
            snapshot.samples,
            snapshot.samples,
            snapshot.submits,
            snapshot.sqes,
            snapshot.counts.iter().map(u64::to_string).collect::<Vec<_>>().join(",")
        )
        .into_bytes()
    }

    #[test]
    fn cheap_history_and_a_busy_peer_cannot_dilute_the_slow_cell() {
        let before = [snapshot(0, 2, &[(0, 1_000_000)]), snapshot(1, 2, &[(0, 1_000_000)])];
        let mut after =
            [snapshot(0, 2, &[(0, 11_000_000)]), snapshot(1, 2, &[(0, 1_000_000), (1000, 200)])];
        after[0].submits = 100;
        after[0].sqes = 1600;
        after[1].submits = 10;
        after[1].sqes = 160;
        let window = LoadWindow::between(&before, &after).unwrap();
        assert_eq!(window.p999_us, 1007);
        assert_eq!(window.cells[1].samples, 200);
        assert_eq!(window.cells[0].p999_us, 0);
        assert_eq!(window.sqes_per_submit, 16.0);
    }

    #[test]
    fn percentile_rank_uses_exact_ceiling_at_zero_one_and_extreme_counts() {
        let before = snapshot(0, 1, &[]);
        let rank = u64::MAX - u64::MAX / 1000;
        for (values, expected) in [
            (vec![(0, 999), (1000, 1)], 0),
            (vec![(0, 998), (1000, 2)], 1007),
            (vec![(500, 1)], 503),
            (vec![(0, rank - 1), (1000, u64::MAX - rank + 1)], 1007),
            (vec![(u64::MAX, u64::MAX)], u64::MAX),
        ] {
            let after = snapshot(0, 1, &values);
            assert_eq!(CellWindow::between(&before, &after).unwrap().p999_us, expected);
        }
        assert!(CellWindow::between(&before, &before).unwrap_err().contains("empty"));
    }

    /// ADR-0136 D5's rank at n = 1,000 and 1,001, and a rank landing in
    /// bucket 0 reads that bucket's bound, 0, not the next bucket's.
    #[test]
    fn the_rank_reads_its_own_bucket_at_n_1000_and_1001() {
        let before = snapshot(0, 1, &[]);
        let read = |values: &[(u64, u64)]| {
            window_reading(&before, &snapshot(0, 1, values), 2_000).unwrap()
        };
        let at_zero = read(&[(0, 999), (3, 1)]);
        assert_eq!((at_zero.samples, at_zero.p999_us, at_zero.p999_bucket), (1_000, 0, 0));
        assert_eq!(at_zero.top_us, 3);
        assert_eq!(read(&[(0, 998), (3, 2)]).p999_us, 3, "rank 999 of 1,000 past 998");
        assert_eq!(read(&[(0, 999), (3, 2)]).p999_us, 3, "rank 1,000 of 1,001 past 999");
        assert_eq!(read(&[(0, 1_000), (3, 1)]).p999_us, 0, "rank 1,000 of 1,001 at 1,000");
    }

    /// 1,000 iterations of which one is slow: p99.9 is the quick one's bucket, and p100 the slow's.
    #[test]
    fn a_quantile_reads_its_ranks_bucket_and_its_width() {
        let before = snapshot(0, 2, &[(7, 5)]);
        let after = snapshot(0, 2, &[(7, 1_004), (4_000, 1)]);
        let read = |per_mille| window_quantile(&before, &after, per_mille).expect("a window");
        assert_eq!(read(999), Quantile { upper_us: 7, width_us: 1 });
        assert_eq!(read(500), read(999));
        let slow = read(1000);
        assert!(slow.upper_us >= 4_000 && slow.width_us == 64, "{slow:?}");
        assert!(window_quantile(&after, &after, 999).is_err(), "an empty window");
    }

    /// The bar's bucket, [1,984, 2,016), is counted over a 2 ms bar and the
    /// bucket below it is not; p99.9 reads over exactly when the count over
    /// reaches ⌊n ÷ 1,000⌋ + 1.
    #[test]
    fn the_bars_bucket_is_counted_over_and_engages_at_the_rank() {
        let before = snapshot(0, 1, &[]);
        let read = |values: &[(u64, u64)]| {
            window_reading(&before, &snapshot(0, 1, values), 2_000).unwrap()
        };
        let bar = read(&[(300, 999), (1_984, 1)]);
        assert_eq!((bar.over, bar.top_us), (1, 2_015));
        assert_eq!(read(&[(300, 999), (1_983, 1)]).over, 0, "[1,952, 1,984) is under");
        for (n, over, engaged) in [(1_000, 1, false), (1_000, 2, true), (1_001, 2, true)] {
            let reading = read(&[(300, n - over), (1_999, over)]);
            assert_eq!(reading.engaged(), engaged, "n {n} over {over}");
            assert_eq!(reading.p999_us >= 2_000, engaged, "n {n} over {over}");
            assert_eq!(reading.rank_count(), 2);
        }
    }

    #[test]
    fn bucket_rollback_is_refused_even_when_total_samples_increase() {
        let before = snapshot(0, 1, &[(0, 10), (1000, 10)]);
        let after = snapshot(0, 1, &[(0, 100), (1000, 9)]);
        assert!(CellWindow::between(&before, &after).unwrap_err().contains("bucket"));
        assert!(CellWindow::between(&after, &before).unwrap_err().contains("samples"));
    }

    #[test]
    fn every_cell_is_validated_before_counter_aggregation() {
        let mut before = [snapshot(0, 2, &[(0, 1)]), snapshot(1, 2, &[(0, 1)])];
        let mut after = [snapshot(0, 2, &[(0, 2)]), snapshot(1, 2, &[(0, 2)])];
        before[0].submits = 1;
        after[1].submits = 100;
        assert!(LoadWindow::between(&before, &after).unwrap_err().contains("raw_submits"));
        before[0].submits = 0;
        before[0].sqes = 1;
        after[1].sqes = 1600;
        assert!(LoadWindow::between(&before, &after).unwrap_err().contains("raw_sqes"));
        before[0].sqes = 0;
        after[0].submits = u64::MAX;
        assert!(LoadWindow::between(&before, &after).unwrap_err().contains("sum overflow"));
        after[0].submits = 0;
        after[1].submits = 0;
        assert!(LoadWindow::between(&before, &after).unwrap_err().contains("empty submission"));
    }

    #[test]
    fn missing_duplicate_and_restarted_cells_cannot_produce_a_window() {
        let before = [snapshot(0, 2, &[(0, 1)]), snapshot(1, 2, &[(0, 1)])];
        let mut after = [snapshot(0, 2, &[(0, 2)]), snapshot(1, 2, &[(0, 2)])];
        assert!(LoadWindow::between(&[], &[]).is_err());
        assert!(LoadWindow::between(&before, &after[..1]).is_err());
        after[1].cell = 0;
        assert!(LoadWindow::between(&before, &after).unwrap_err().contains("identity"));
        after[1].cell = 1;
        after[1].run_id = "1".repeat(40);
        assert!(LoadWindow::between(&before, &after).unwrap_err().contains("identity"));
    }

    #[test]
    fn decoder_rejects_truncation_excess_duplicates_overflow_and_missing_fields() {
        let valid = wire(&snapshot(0, 1, &[(0, 1000)]));
        assert_eq!(Snapshot::decode_info(&valid).unwrap().unwrap().samples, 1000);
        let text = String::from_utf8(valid).unwrap();
        for bad in [
            text.replace("schema:1", "schema:2"),
            text.replace("samples:1000", "samples:999"),
            text.replace("iterations:1000", "iterations:999"),
            text.replace("submits:0", "submits:+1"),
            text.replace("sqes:0", "sqes:18446744073709551616"),
            text.replace("cell:0", "cell:1"),
            text.replace("cells:1", "cells:0"),
            text.replace("loop_histogram_submits:0\r\n", ""),
            format!("{text}loop_histogram_samples:1000\r\n"),
            format!("{text}loop_histogram_pending:1\r\n"),
        ] {
            assert!(Snapshot::decode_info(bad.as_bytes()).is_err(), "{bad}");
        }
        let counts = "0,".repeat(LogHistogram::BUCKET_COUNT - 1) + "0";
        for bad in [
            counts[..counts.len() - 2].to_owned(),
            counts.clone() + ",0",
            counts.replacen('0', "-1", 1),
            "0".repeat(REPLY_BYTES_MAX),
        ] {
            assert!(decode_counts(&bad).is_err());
        }
        let mut overflow = snapshot(0, 1, &[(0, u64::MAX)]);
        overflow.counts[1] = 1;
        assert!(Snapshot::decode_info(&wire(&overflow)).unwrap_err().contains("sample count"));
        assert!(Snapshot::decode_info(&[255]).is_err());
        assert!(Snapshot::decode_info(&vec![0; REPLY_BYTES_MAX + 1]).is_err());
    }
}

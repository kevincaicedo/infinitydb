//! Row: index memory (ADR-0214). An index tree's overhead an entry, its
//! total bytes less the key's own, at every key shape the gate binds. The
//! `ordered_memory` bench fills a tree a shape and prints what it holds
//! beside what a counting allocator saw it keep; this reads that log. A
//! row that holds fewer entries than the gate's count, unless its gate is a
//! capacity row and the heap refused it with its addresses held, or whose
//! two counts differ, is no measurement: its gate stays unmeasured, which
//! refuses the report.

use std::collections::BTreeMap;

use crate::gaterun::Measurements;
use crate::gates::Gate;

/// A row's entries, unless the suffix heap addresses fewer.
const ENTRIES: u64 = 10_000_000;

/// The gate sources this row owns.
const SOURCE_PREFIX: &str = "idxmem:";

/// What a gate's unit says when its keys are too long for `ENTRIES`.
const CAPACITY_UNIT: &str = "the heap's capacity";

/// The largest heap chunk, in bytes (`inf-store`'s `HEAP_CHUNK_BYTES_MAX`).
const HEAP_CHUNK_BYTES: u64 = 1 << 20;

/// The bytes the suffix heap's addresses name, about 3.94 GiB: eight chunks
/// a size from 4 KiB doubling to 1 MiB, then 1 MiB chunks to 4,096
/// (`inf-store`'s limits; its heap test pins this figure).
const HEAP_ADDRESSED_BYTES: u64 = 8 * 4_096 * 255 + (4_096 - 64) * HEAP_CHUNK_BYTES;

/// What a capacity row may hold short of those addresses: the frontier's
/// chunk, and the 1/512 of its values a documents row's refill gives back
/// so that each value keeps all its documents (`ordered_memory`'s `var_row`).
const HEAP_SHORT_MAX: u64 = HEAP_CHUNK_BYTES + HEAP_ADDRESSED_BYTES / 512;

/// One `row=memory` line.
#[derive(Clone, Debug, Default, PartialEq)]
struct MemoryRow {
    entries: u64,
    heap_full: bool,
    /// The heap's bytes an entry.
    heap: f64,
    overhead: f64,
    total: f64,
    memory_bytes: u64,
    counted_bytes: u64,
}

impl MemoryRow {
    /// Why the line is no measurement of its row; `capacity` when its gate
    /// binds at the heap's capacity.
    fn refusal(&self, capacity: bool) -> Option<String> {
        let held = self.heap * self.entries as f64;
        let addressed = held >= (HEAP_ADDRESSED_BYTES - HEAP_SHORT_MAX) as f64;
        let short = self.entries < ENTRIES && !(capacity && self.heap_full && addressed);
        if short || self.entries == 0 {
            return Some(format!(
                "{} entries, under {ENTRIES}, and no capacity row whose heap holds its addresses",
                self.entries
            ));
        }
        (self.memory_bytes != self.counted_bytes).then(|| {
            let (read, counted) = (self.memory_bytes, self.counted_bytes);
            format!("the tree says {read} B, the allocator {counted} B")
        })
    }
}

fn parse_row(line: &str) -> Result<Option<(String, MemoryRow)>, String> {
    let fields: BTreeMap<&str, &str> =
        line.split_whitespace().filter_map(|word| word.split_once('=')).collect();
    if fields.get("row") != Some(&"memory") {
        return Ok(None);
    }
    let text = |name: &str| fields.get(name).copied().ok_or(format!("no `{name}` in: {line}"));
    let count = |name: &str| text(name)?.parse::<u64>().map_err(|e| format!("{name}: {e}: {line}"));
    let real = |name: &str| text(name)?.parse::<f64>().map_err(|e| format!("{name}: {e}: {line}"));
    let row = MemoryRow {
        entries: count("entries")?,
        heap_full: text("ended")? == "heap_full",
        heap: real("heap")?,
        overhead: real("overhead")?,
        total: real("total")?,
        memory_bytes: count("memory_bytes")?,
        counted_bytes: count("counted_bytes")?,
    };
    Ok(Some((text("id")?.to_string(), row)))
}

fn parse_log(text: &str) -> Result<BTreeMap<String, MemoryRow>, String> {
    let mut rows = BTreeMap::new();
    for line in text.lines() {
        if let Some((id, row)) = parse_row(line)?
            && rows.insert(id.clone(), row).is_some()
        {
            return Err(format!("row {id} is in the log twice"));
        }
    }
    Ok(rows)
}

/// Binds `log`'s rows to the gates that name them; `base` is the same log of
/// the base's own binary, the control, which is reported and never bound.
fn bind(log: &str, base: Option<&str>, gates: &[Gate], m: &mut Measurements) -> Result<(), String> {
    let mut rows = parse_log(log)?;
    let control = base.map(parse_log).transpose()?.unwrap_or_default();
    let mut raw = String::new();
    for gate in gates {
        let Some(id) = gate.source.strip_prefix(SOURCE_PREFIX) else { continue };
        let Some(row) = rows.remove(id) else {
            m.note(format!("{}: no row {id} in the log", gate.id));
            continue;
        };
        let beside = control
            .get(id)
            .map_or("no control".to_string(), |base| format!("base {:.2}", base.overhead));
        raw.push_str(&format!(
            "{id}: overhead {:.2} B, total {:.2} B, {} entries ({beside})\n",
            row.overhead, row.total, row.entries
        ));
        match row.refusal(gate.unit.contains(CAPACITY_UNIT)) {
            Some(reason) => m.note(format!("{}: not measured: {reason}", gate.id)),
            None => m.set(gate.source.clone(), row.overhead),
        }
    }
    for id in rows.keys() {
        m.fail(format!("row {id} of the index memory log is no gate's"));
    }
    m.row_open("index memory");
    m.row_write_amp("n/a (no device: one in-memory tree a row)");
    m.raw_section("index memory, bytes an entry", &raw);
    Ok(())
}

/// Reads the bench's log at `path`, and the base's at `base`.
pub(super) fn index_memory_row(
    path: &str,
    base: Option<&str>,
    gates: &[Gate],
    m: &mut Measurements,
) -> Result<(), String> {
    let read = |path: &str| std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"));
    let base = base.map(read).transpose()?;
    bind(&read(path)?, base.as_deref(), gates, m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gates() -> Vec<Gate> {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4.5-gates.toml");
        let all = crate::gates::load(path).expect("the gate table parses");
        all.into_iter().filter(|gate| gate.source.starts_with(SOURCE_PREFIX)).collect()
    }

    fn line(id: &str, entries: u64, ended: &str, overhead: f64, counted: u64) -> String {
        held(id, entries, ended, 1.0, overhead, counted)
    }

    /// A line whose heap holds `heap` B an entry.
    fn held(id: &str, entries: u64, ended: &str, heap: f64, overhead: f64, counted: u64) -> String {
        format!(
            "row=memory id={id} fanout=32 entries={entries} ended={ended} leaf=1 internal=1 \
             heap={heap:.4} slack=1 total=90.0 key=56.0 overhead={overhead:.4} memory_bytes=900 \
             counted_bytes={counted}\n"
        )
    }

    /// A whole log, every gated row at `overhead`.
    fn log(overhead: f64) -> String {
        gates()
            .iter()
            .map(|gate| line(&gate.source[SOURCE_PREFIX.len()..], ENTRIES, "n", overhead, 900))
            .collect()
    }

    fn bound(log: &str) -> Result<Measurements, String> {
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        bind(log, None, &gates(), &mut m).map(|()| m)
    }

    #[test]
    fn the_table_binds_every_key_shape() {
        let gates = gates();
        let gated = gates.iter().filter(|gate| !gate.informational).count();
        assert_eq!((gated, gates.len()), (28, 32), "the shapes, and four reported beside them");
        let capacity = gates.iter().filter(|gate| gate.unit.contains(CAPACITY_UNIT)).count();
        assert_eq!(capacity, 11, "the rows whose keys the heap holds fewer than 10M of");
        for gate in &gates {
            assert!(gate.passes(40.0) && !gate.passes(40.0001), "{}: 40 B", gate.id);
            assert_eq!(gate.tier, "any", "{}: a count has no box", gate.id);
            assert_eq!(gate.informational, gate.id.ends_with("_ascending"), "{}", gate.id);
        }
    }

    #[test]
    fn a_whole_log_binds_every_row() {
        let m = bound(&log(38.8)).expect("a log");
        for gate in gates() {
            let read = m.measured(&gate.source).expect("measured");
            assert!(gate.passes(read), "{}", gate.id);
        }
        // Planted: every row over the gate.
        let m = bound(&log(40.01)).expect("a log");
        for gate in gates() {
            assert!(!gate.passes(m.measured(&gate.source).expect("measured")), "{}", gate.id);
        }
    }

    #[test]
    fn a_row_that_measured_less_is_not_measured() {
        let read = |row: String| {
            let m = bound(&row).expect("a log");
            m.measured("idxmem:len73")
        };
        assert_eq!(read(line("len73", ENTRIES, "n", 33.0, 900)), Some(33.0));
        assert_eq!(read(line("len73", ENTRIES - 1, "n", 33.0, 900)), None, "short of its count");
        assert_eq!(read(line("len73", 4_200_000, "heap_full", 33.0, 900)), None, "no capacity row");
        assert_eq!(read(line("len73", 0, "heap_full", 33.0, 900)), None, "nothing held");
        let long = |entries: u64, ended: &str, heap: f64| {
            let m = bound(&held("len1017", entries, ended, heap, 33.0, 900)).expect("a log");
            m.measured("idxmem:len1017")
        };
        let at = (HEAP_ADDRESSED_BYTES - HEAP_SHORT_MAX) as f64 / 1e6;
        assert_eq!(long(1_000_000, "heap_full", at + 1e-4), Some(33.0), "the heap held");
        assert_eq!(long(1_000_000, "heap_full", at - 0.01), None, "the heap short of it");
        assert_eq!(long(1_000_000, "n", at + 1e-4), None, "short of its count, not refused");
        assert_eq!(HEAP_ADDRESSED_BYTES, 4_236_214_272, "about 3.94 GiB, the heap's addresses");
        assert_eq!(read(line("len73", ENTRIES, "n", 33.0, 901)), None, "the counts differ");
        assert_eq!(read(String::new()), None, "no row");
    }

    #[test]
    fn a_log_no_gate_reads_is_refused() {
        assert!(bound(&log(33.0)).is_ok_and(|m| m.failures().is_empty()), "every row is a gate's");
        let unknown = line("len74", ENTRIES, "n", 33.0, 900);
        let m = bound(&(log(33.0) + &unknown)).expect("a log");
        assert_eq!(m.measured("idxmem:len74"), None);
        assert_eq!(m.failures(), ["row len74 of the index memory log is no gate's"]);
        let twice = line("len73", ENTRIES, "n", 33.0, 900).repeat(2);
        assert!(bound(&twice).is_err_and(|e| e.contains("twice")));
        assert!(bound("row=memory id=len73 entries=x").is_err());
    }
}

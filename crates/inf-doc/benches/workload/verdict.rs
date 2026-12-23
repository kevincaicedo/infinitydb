//! The rules that turn the curves into dispositions, fixed before a figure
//! was read: a walk is a budget when, at the widest point, it adds more than
//! one whole small command costs the server; below that it is no issue, and
//! its share of a command says so.

use crate::points::{COUNTS, POSITIONS, SIZES, Series, Spec, WIDTHS};
use crate::reading::{Reading, Unit};

/// What a walk is held against: one `JSON.GET` of a leaf four levels down in
/// a 1 KiB document, in user instructions of the server's cell, 256 commands
/// a batch, where the loop's own share is least. Its nanoseconds are the
/// box's, so a run of `times` is told them.
pub const COMMAND_INSTRUCTIONS: f64 = 9_600.0;

/// More than any core copies in the time of one command (3 us at 40 GB/s):
/// an image past it is a budget with no clock read. Instructions do not
/// count a copy, which moves 32 bytes or a whole block in one.
const COPY_BYTES_FREE_MAX: u64 = 128 << 10;

/// One curve: the same work at its near and its far end.
struct Curve {
    name: &'static str,
    unit_name: &'static str,
    near: Spec,
    far: Spec,
}

pub fn label(spec: Spec) -> String {
    let Spec { series, width, at } = spec;
    match series {
        Series::AppendPacked => format!("ARRAPPEND, {width} B of items"),
        Series::AppendPadded => format!("ARRAPPEND, {width} B, 8 items"),
        Series::Member => format!("member {at} of {width}"),
        Series::MemberAbsent => format!("absent member of {width}"),
        Series::Length => format!("ARRLEN of {width}"),
        Series::Last => format!("[-1] of {width}"),
        Series::Pop => format!("ARRPOP of {width}"),
        Series::ElementTape => format!("element {at} of {width}, tape"),
        Series::ElementTree => format!("element {at} of {width}, tree"),
    }
}

fn curves() -> Vec<Curve> {
    let widest = WIDTHS[WIDTHS.len() - 1];
    let member = |at| Spec { series: Series::Member, width: widest, at };
    let counted = |series, width| Spec { series, width, at: width - 1 };
    let element = |series, at| Spec { series, width: 10_000, at };
    let (few, many) = (COUNTS[0], COUNTS[COUNTS.len() - 1]);
    let (first, last) = (POSITIONS[0], POSITIONS[POSITIONS.len() - 1]);
    let curve = |name, unit_name, near, far| Curve { name, unit_name, near, far };
    let ends = |series| (counted(series, few), counted(series, many));
    let mut curves = vec![curve("member lookup", "key", member(0), member(widest - 1))];
    for (name, series) in [
        ("array length", Series::Length),
        ("last element", Series::Last),
        ("pop of the last", Series::Pop),
    ] {
        let (near, far) = ends(series);
        curves.push(curve(name, "element", near, far));
    }
    for (name, series) in [
        ("element by position, tape", Series::ElementTape),
        ("element by position, tree", Series::ElementTree),
    ] {
        curves.push(curve(name, "element", element(series, first), element(series, last)));
    }
    curves
}

pub fn table(unit: Unit, command: f64, readings: &[Reading]) -> String {
    let mut out = format!(
        "One command: {command:.0} {}.\n\n| curve | model | at its far end | disposition |\n\
         |---|---|---|---|\n",
        unit.name()
    );
    out.push_str(&append_row(unit, command, readings));
    for curve in curves() {
        out.push_str(&row(&curve, command, readings));
    }
    out
}

fn find(readings: &[Reading], spec: Spec) -> &Reading {
    readings.iter().find(|reading| reading.spec == spec).expect("each curve's ends are points")
}

/// The cost at `spec`, if its point was read.
fn cost(readings: &[Reading], spec: Spec) -> Option<f64> {
    find(readings, spec).cost.as_ref().ok().map(|cost| cost.value)
}

fn row(curve: &Curve, command: f64, readings: &[Reading]) -> String {
    let (name, unit_name) = (curve.name, curve.unit_name);
    let (Some(near), Some(far)) = (cost(readings, curve.near), cost(readings, curve.far)) else {
        return format!("| {name} | | | UNREAD: an end of the curve has no cost |\n");
    };
    let passed = |spec: Spec| match spec.series {
        Series::Member | Series::ElementTape | Series::ElementTree => spec.at,
        Series::Length | Series::Last | Series::Pop => spec.width,
        Series::AppendPacked | Series::AppendPadded | Series::MemberAbsent => {
            unreachable!("no curve of this table ends there")
        }
    };
    let added = far - near;
    let each = added / (passed(curve.far) - passed(curve.near)) as f64;
    let disposition = disposition(added, each, command, unit_name);
    format!(
        "| {name} | {near:.0} + {each:.2} per {unit_name} | {far:.0}, {:.2} commands | \
         {disposition} |\n",
        added / command
    )
}

fn disposition(added: f64, each: f64, command: f64, unit_name: &str) -> String {
    if added > command {
        format!("budget: past {:.0} {unit_name}s it costs a second command", command / each)
    } else {
        format!("non-issue: {:.2} of a command at the far end", added / command)
    }
}

/// The append's two costs: the image's bytes, from the documents that are
/// nearly all one string, and the items walked, from what the packed document
/// costs beside the padded one of the same size.
fn append_row(unit: Unit, command: f64, readings: &[Reading]) -> String {
    let at = |series, width| Spec { series, width, at: width };
    let (small, large) = (SIZES[1], SIZES[SIZES.len() - 1]);
    let padded = [small, large].map(|size| at(Series::AppendPadded, size));
    let packed = at(Series::AppendPacked, large);
    let [Some(near), Some(far)] = padded.map(|spec| cost(readings, spec)) else {
        return "| append, bytes | | | UNREAD: an end of the curve has no cost |\n".to_string();
    };
    let Some(items) = cost(readings, packed) else {
        return "| append, items | | | UNREAD: an end of the curve has no cost |\n".to_string();
    };
    let work = |spec| find(readings, spec).work;
    let [near_bytes, far_bytes] = padded.map(|spec| work(spec).written_bytes);
    let each_byte = (far - near) / (far_bytes - near_bytes) as f64;
    let walked = work(packed).entries - work(padded[1]).entries;
    let each_entry = (items - far) / walked as f64;
    let bytes_said = match unit {
        Unit::Instructions if far_bytes > COPY_BYTES_FREE_MAX => {
            format!("budget: {far_bytes} B written for one of 1 B; its size waits for times")
        }
        Unit::Instructions => format!("non-issue: {far_bytes} B written"),
        Unit::Nanoseconds => disposition(far - near, each_byte, command, "byte"),
    };
    format!(
        "| append, bytes | {near:.0} at {near_bytes} B + {:.4} per byte | {far:.0}, \
         {:.2} commands | {bytes_said} |\n\
         | append, items | {each_entry:.2} per item walked | {:.0}, {:.2} commands | {} |\n",
        // Two instruction counts a few hundred apart are no price of a byte.
        each_byte.max(0.0),
        (far - near).max(0.0) / command,
        items - far,
        (items - far) / command,
        disposition(items - far, each_entry, command, "item"),
    )
}

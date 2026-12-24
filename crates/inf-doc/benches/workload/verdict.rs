//! The rules that turn the curves into dispositions: a walk is a budget when
//! a container of [`WIDE_ENTRIES`] costs more than one whole small command
//! costs the server; below that it is no issue, and its share of a command
//! says so.

use crate::points::{COUNTS, POSITIONS, SIZES, Series, Spec, WIDTHS, items};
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

/// The least container a walk is judged at, the narrower of the two wide
/// objects. The curves reach twenty times as far, where the rule could say
/// one thing: half an instruction an element is a command there, and no walk
/// is that cheap. Here a walk passes under ten instructions an entry.
const WIDE_ENTRIES: f64 = 1_000.0;

/// The same for an image a clock prices: the wire's larger document.
const LARGE_BYTES: f64 = 1_048_576.0;

/// One curve: the same work at its near end, between, and at its far end.
struct Curve {
    name: &'static str,
    unit_name: &'static str,
    near: Spec,
    between: Spec,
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
    let [_, _, widest] = WIDTHS;
    let member = |at| Spec { series: Series::Member, width: widest, at };
    let mut curves = vec![Curve {
        name: "member lookup",
        unit_name: "key",
        near: member(0),
        between: member(widest / 2),
        far: member(widest - 1),
    }];
    let [few, _, between, many] = COUNTS;
    for (name, series) in [
        ("array length", Series::Length),
        ("last element", Series::Last),
        ("pop of the last", Series::Pop),
    ] {
        let [near, between, far] =
            [few, between, many].map(|width| Spec { series, width, at: width - 1 });
        curves.push(Curve { name, unit_name: "element", near, between, far });
    }
    let [first, _, between, last] = POSITIONS;
    for (name, series) in [
        ("element by position, tape", Series::ElementTape),
        ("element by position, tree", Series::ElementTree),
    ] {
        let [near, between, far] =
            [first, between, last].map(|at| Spec { series, width: 10_000, at });
        curves.push(Curve { name, unit_name: "element", near, between, far });
    }
    curves
}

pub fn table(unit: Unit, command: f64, readings: &[Reading]) -> String {
    let mut out = format!(
        "One command: {command:.0} {}. A walk is judged at {WIDE_ENTRIES:.0} entries.\n\n\
         | curve | model | between the ends | at its far end | disposition |\n\
         |---|---|---|---|---|\n",
        unit.name()
    );
    out.push_str(&append_rows(unit, command, readings));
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
    let ends = [curve.near, curve.between, curve.far].map(|spec| cost(readings, spec));
    let [Some(near), Some(between), Some(far)] = ends else {
        return format!("| {name} | | | | UNREAD: a point of the curve has no cost |\n");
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
    let line = near + each * (passed(curve.between) - passed(curve.near)) as f64;
    format!(
        "| {name} | {near:.0} + {each:.2} per {unit_name} | {between:.0}, {:+.1} % off the line | \
         {far:.0}, {:.2} commands | {} |\n",
        (between / line - 1.0) * 100.0,
        added / command,
        disposition(each, WIDE_ENTRIES, command, unit_name)
    )
}

/// What `wide` units at `each` cost, against one command.
fn disposition(each: f64, wide: f64, command: f64, unit_name: &str) -> String {
    let share = (each * wide / command).max(0.0);
    if share > 1.0 {
        format!("budget: past {:.0} {unit_name}s it costs a second command", command / each)
    } else {
        format!("non-issue: {wide:.0} {unit_name}s are {share:.2} of a command")
    }
}

/// The append's two costs: the image's bytes, from the documents that are
/// nearly all one string, and the items walked, from what the packed document
/// costs beside a padded one of as many bytes.
fn append_rows(unit: Unit, command: f64, readings: &[Reading]) -> String {
    let at = |series, width| Spec { series, width, at: width };
    let [_, small, _, large] = SIZES;
    let padded = [small, large].map(|size| at(Series::AppendPadded, size));
    let packed = at(Series::AppendPacked, large);
    let [Some(near), Some(far)] = padded.map(|spec| cost(readings, spec)) else {
        return "| append, bytes | | | | UNREAD: an end of the curve has no cost |\n".to_string();
    };
    let Some(walked) = cost(readings, packed) else {
        return "| append, items | | | | UNREAD: an end of the curve has no cost |\n".to_string();
    };
    let written = |spec| find(readings, spec).work.written_bytes;
    let [near_bytes, far_bytes] = padded.map(written);
    // Two instruction counts a few hundred apart are no price of a byte.
    let each_byte = ((far - near) / (far_bytes - near_bytes) as f64).max(0.0);
    // By the items the two hold, not the entries charged: a walk that is gone
    // charges none.
    let more = items(Series::AppendPacked, large) - items(Series::AppendPadded, large);
    // Of one text size, the packed document is the smaller image.
    let spared = each_byte * far_bytes.saturating_sub(written(packed)) as f64;
    let added = walked - (far - spared);
    let each_item = added / more as f64;
    let bytes_said = match unit {
        Unit::Instructions if far_bytes > COPY_BYTES_FREE_MAX => {
            format!("budget: {far_bytes} B written for one of 1 B; its size waits for times")
        }
        Unit::Instructions => format!("non-issue: {far_bytes} B written"),
        Unit::Nanoseconds => disposition(each_byte, LARGE_BYTES, command, "byte"),
    };
    format!(
        "| append, bytes | {near:.0} at {near_bytes} B + {each_byte:.4} per byte | | {far:.0}, \
         {:.2} commands | {bytes_said} |\n\
         | append, items | {each_item:.2} per item walked | | {added:.0}, {:.2} commands | {} |\n",
        (far - near).max(0.0) / command,
        added / command,
        disposition(each_item, WIDE_ENTRIES, command, "item"),
    )
}

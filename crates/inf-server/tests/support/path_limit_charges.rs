//! `S48_CHARGES`: each `JSON.*` command's own charge V over one document and
//! one path, pinned once and read by both legs of the namespace limit's
//! falsifier (ADR-0244 D1): the store tier and the node at four cells each
//! create a namespace at V and one at V − 1 and judge the replies. The meter
//! refuses exactly a charge past its limit, so V is the least limit a
//! command answers at, and a V that drifts from what the command charges is
//! red at V or at V − 1.
//!
//! The document is a 40-deep `{"a":…}` chain; the path `$..a..a..a..a..zz`
//! passes 2,382,385 entries (k = 5), and its tail matches nothing, so no
//! match cap fires and no write changes the document.

#![allow(dead_code, reason = "each including target reads its own part of the table")]

/// The chain's depth.
pub const CHAIN_DEPTH: usize = 40;

/// The path every row walks.
pub const PATH: &str = "$..a..a..a..a..zz";

/// The key every row reads or writes.
pub const KEY: &str = "d";

/// `depth` nested `{"a":…}` around `{}`.
pub fn chain(depth: usize) -> String {
    format!("{}{{}}{}", r#"{"a":"#.repeat(depth), "}".repeat(depth))
}

/// One command over [`KEY`] and [`PATH`], and the entries it charges.
pub struct Charge {
    /// The command's name.
    pub command: &'static str,
    /// The words after the path.
    pub tail: &'static [&'static str],
    /// V: the entries the command charges its meter, to its end.
    pub entries: u64,
}

impl Charge {
    /// The command's words: its name, the key, the path, its tail.
    pub fn argv(&self) -> Vec<&'static str> {
        let mut argv = vec![self.command, KEY, PATH];
        argv.extend_from_slice(self.tail);
        argv
    }
}

/// `JSON.GET`'s row, which the node's restart and leg rows read.
pub const JSON_GET: Charge = Charge { command: "JSON.GET", tail: &[], entries: 2_382_386 };

/// One row a `JSON.*` command of the registry but `JSON.DEBUG`, which reads
/// no path; a row whose V is under 2 is no row, since V − 1 sets no limit.
pub const S48_CHARGES: &[Charge] = &[
    Charge { command: "JSON.SET", tail: &["1"], entries: 2_382_385 },
    JSON_GET,
    Charge { command: "JSON.MGET", tail: &[], entries: 2_382_386 },
    Charge { command: "JSON.DEL", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.FORGET", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.TYPE", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.NUMINCRBY", tail: &["1"], entries: 2_382_386 },
    Charge { command: "JSON.NUMMULTBY", tail: &["2"], entries: 2_382_386 },
    Charge { command: "JSON.STRAPPEND", tail: &["\"x\""], entries: 2_382_386 },
    Charge { command: "JSON.STRLEN", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.TOGGLE", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.CLEAR", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.ARRAPPEND", tail: &["1"], entries: 2_382_385 },
    Charge { command: "JSON.ARRINSERT", tail: &["0", "1"], entries: 2_382_385 },
    Charge { command: "JSON.ARRINDEX", tail: &["1"], entries: 2_382_385 },
    Charge { command: "JSON.ARRLEN", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.ARRPOP", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.ARRTRIM", tail: &["0", "1"], entries: 2_382_385 },
    Charge { command: "JSON.OBJKEYS", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.OBJLEN", tail: &[], entries: 2_382_385 },
    Charge { command: "JSON.MERGE", tail: &["{}"], entries: 2_382_385 },
];

/// `depth` nested `{"a":…}` around `{}`, the object at level 4 holding
/// `"zz":1` first: [`PATH`]'s four `..a` reach it by one route, so it
/// matches once, and it walks the chain as it does [`chain`].
pub fn chain_with_zz(depth: usize) -> String {
    let mut text = "{}".to_string();
    for level in (0..depth).rev() {
        let zz = if level == 4 { r#""zz":1,"# } else { "" };
        text = format!(r#"{{{zz}"a":{text}}}"#);
    }
    text
}

/// A write over [`chain_with_zz`] that changes it, at its own charge: the
/// write a node admits at v = V and replays after a restart to the same
/// document, since replay reads no limit (ADR-0244 F3's wire leg).
pub const REPLAYED_WRITE: Charge =
    Charge { command: "JSON.NUMINCRBY", tail: &["1"], entries: 2_382_433 };

/// The elements of the array each `INF.QL` row's residual reads.
pub const QL_ELEMENTS: usize = 1_000;

/// `{"price":<price>,"a":[0,…]}`, [`QL_ELEMENTS`] zeros: [`QL_RESIDUAL`]
/// reads every one and matches none.
pub fn ql_document(price: u32) -> String {
    format!(r#"{{"price":{price},"a":[{}]}}"#, vec!["0"; QL_ELEMENTS].join(","))
}

/// Every row's residual: a document's whole array, compared.
pub const QL_RESIDUAL: &str = "a[*] = 1";

/// The index a range row's statement reads, over [`ql_document`]'s price.
pub const QL_INDEX_PATH: &str = "$.price";

/// An `INF.QL` leg whose meter starts at its namespace's limit, one row a
/// leg start (ADR-0244 D1): a `$key` point's page and its count, an index
/// range's page and its count, a `.SCAN`'s page and its count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Leg {
    PointPage,
    PointCount,
    RangePage,
    RangeCount,
    ScanPage,
    ScanCount,
}

impl Leg {
    /// The statement of this leg over `ns`, `key` the point's key.
    pub fn statement(self, ns: &str, key: &str) -> String {
        let (projection, target, condition) = match self {
            Leg::PointPage => ("*", ns.to_string(), format!("$key = '{key}' AND ")),
            Leg::PointCount => ("COUNT(*)", ns.to_string(), format!("$key = '{key}' AND ")),
            Leg::RangePage => ("*", ns.to_string(), "price >= 0 AND ".to_string()),
            Leg::RangeCount => ("COUNT(*)", ns.to_string(), "price >= 0 AND ".to_string()),
            Leg::ScanPage => ("*", format!("{ns}.SCAN"), String::new()),
            Leg::ScanCount => ("COUNT(*)", format!("{ns}.SCAN"), String::new()),
        };
        format!("SELECT {projection} FROM {target} WHERE {condition}{QL_RESIDUAL}")
    }
}

/// One leg over one [`ql_document`] on its cell, and the entries it
/// charges its meter: the least limit at which its namespace answers as
/// with none, read at the crate tier.
pub struct LegCharge {
    pub leg: Leg,
    pub entries: u64,
}

/// Every leg start's row; a row whose V is under 2 is no row.
pub const QL_CHARGES: &[LegCharge] = &[
    LegCharge { leg: Leg::PointPage, entries: 1_002 },
    LegCharge { leg: Leg::PointCount, entries: 1_002 },
    LegCharge { leg: Leg::RangePage, entries: 1_002 },
    LegCharge { leg: Leg::RangeCount, entries: 1_002 },
    LegCharge { leg: Leg::ScanPage, entries: 1_002 },
    LegCharge { leg: Leg::ScanCount, entries: 1_002 },
];

/// The filter rows' path (ADR-0246 F2): a filter whose tests charge the
/// meter, then a descend that matches nothing, so no write changes the
/// document and no `JSON.SET` or `JSON.MERGE` creates (a descend binds its
/// name: no parent).
pub const FILTER_PATH: &str = "$.a[?(@.p > 1)]..zz";

/// The filter rows' document: three elements, two selected.
pub const FILTER_DOCUMENT: &str =
    r#"{"a":[{"p":0,"q":[1,2,3]},{"p":2,"q":[4,5,6]},{"p":3,"q":{"r":1}}]}"#;

/// One command over [`KEY`] and [`FILTER_PATH`], and the entries it charges,
/// each test's fuel included.
pub struct FilterCharge {
    pub command: &'static str,
    pub tail: &'static [&'static str],
    pub entries: u64,
}

impl FilterCharge {
    pub fn argv(&self) -> Vec<&'static str> {
        let mut argv = vec![self.command, KEY, FILTER_PATH];
        argv.extend_from_slice(self.tail);
        argv
    }
}

/// One filter row a path-taking `JSON.*` command of the registry, its V the
/// least limit it answers at as with none.
pub const FILTER_CHARGES: &[FilterCharge] = &[
    FilterCharge { command: "JSON.SET", tail: &["1"], entries: 36 },
    FilterCharge { command: "JSON.GET", tail: &[], entries: 37 },
    FilterCharge { command: "JSON.MGET", tail: &[], entries: 37 },
    FilterCharge { command: "JSON.DEL", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.FORGET", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.TYPE", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.NUMINCRBY", tail: &["1"], entries: 37 },
    FilterCharge { command: "JSON.NUMMULTBY", tail: &["2"], entries: 37 },
    FilterCharge { command: "JSON.STRAPPEND", tail: &["\"x\""], entries: 37 },
    FilterCharge { command: "JSON.STRLEN", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.TOGGLE", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.CLEAR", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.ARRAPPEND", tail: &["1"], entries: 36 },
    FilterCharge { command: "JSON.ARRINSERT", tail: &["0", "1"], entries: 36 },
    FilterCharge { command: "JSON.ARRINDEX", tail: &["1"], entries: 36 },
    FilterCharge { command: "JSON.ARRLEN", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.ARRPOP", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.ARRTRIM", tail: &["0", "1"], entries: 36 },
    FilterCharge { command: "JSON.OBJKEYS", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.OBJLEN", tail: &[], entries: 36 },
    FilterCharge { command: "JSON.MERGE", tail: &["{}"], entries: 36 },
];

/// The committing filter row (ADR-0246 F2's write leg): a write through the
/// filter that changes both selected elements, and V, the entries it charges
/// to its end, each test's fuel included. At V it commits; at V − 1 the
/// meter stops it before any element changes, which a write that tested and
/// edited element by element would not do.
pub const FILTER_WRITE: FilterWrite =
    FilterWrite { argv: ["JSON.SET", KEY, "$.a[?(@.p > 1)].p", "9"], entries: 30 };

/// A write over [`FILTER_DOCUMENT`] and the entries it charges.
pub struct FilterWrite {
    pub argv: [&'static str; 4],
    pub entries: u64,
}


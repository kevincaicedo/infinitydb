//! `m45-index-equiv`: five typed indexes against the documents they index,
//! one life a seed on two cells. The truth is [`crate::index_truth`]'s: its
//! own evaluator over what the store holds, values never encoded.
//!
//! A life: the corpus, two indexes declared before it and three after; in one
//! life of two a checkpoint begun; a storm of writes, path verbs, deadlines
//! and renames; check 1, and a page of three statements whose cursors the life
//! keeps ([`carried`]); a drawn rebuild, or a drop and its re-creation, under a
//! second storm, and a check there too where the cut waits for its end; one
//! power cut at a drawn stage ([`stage`]), or one over documents whose
//! deadlines the boot meets ([`dated`]); the rebuild window; check 2; a third
//! storm; check 3. One seed in four runs the eviction arm instead: a memory
//! namespace under a budget its corpus is past, no cut, ending at check 1.
//!
//! A check stands after each storm because a rebuild or a boot's walk repairs
//! a wrong tree: check 2 reads what the boot walked, or loaded from the
//! checkpoint's sidecars and carried over the log's tail. No write lands
//! between two slices of a walk a check then reads: a cell's documents are one
//! tick's walk, and the walk stage's more are cut at its first slice.
//! `m45-ddl-cut`'s wide corpus holds that.
//!
//! The clauses:
//! - `equiv-tree`: a served copy, decoded in tree order, is the truth's rows
//!   sorted by value then reference, so one comparison holds both content and
//!   order;
//! - `equiv-rebuilt`: a storm no DDL runs in walks no document again: a copy
//!   stopped and rebuilt is right whatever write it missed;
//! - `equiv-docs`: the scan's documents over the cells are the wire's
//!   `EXISTS`;
//! - `equiv-probe`: a drained statement's items are the truth's rows in its
//!   range, in order, each once, with the text `JSON.GET` answers;
//! - `equiv-unready`: no page answers a statement at no step of whose bracket
//!   every cell served the index, under the DDL and from the boot's first step;
//! - `equiv-window`: the boot's first page of each index is its statement's
//!   rows, and a statement sent once every cell serves is not refused for one
//!   that does not;
//! - `equiv-declared`: the boot reads every index but one the cut met between
//!   its `DROP` and its `CREATE`;
//! - `equiv-reply`: a write answers no error its row of [`MIX`] does not
//!   name;
//! - `cut-cursor`, `cut-scan`: a cursor kept over the cut answers its exact
//!   rest or a line of its class; `kept-cursor`, one of the arm that cuts
//!   nothing, its exact rest ([`carried`]).
//!
//! A stall is a violation, and an engagement under its least count is
//! `VACUOUS <count>:` on a single life; a sweep's shard allows one short seed
//! a count, and none short of its `checks`.

mod carried;
mod dated;
mod stage;

use std::collections::BTreeMap;

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos};
use inf_store::{AttachState, IndexKeyType, NsId};

use carried::{Bracket, Carried, Count, CutTally};
use dated::{DOOR_SEEDS_JUDGED, DOORS, doors_short};
use stage::{STAGES, Stage};

use super::{DdlScenario, LIMIT_LINES, MiniClient, Node, Run, STEPS_MAX, key_of, meta, ns_id};
use crate::document::corpus_documents;
use crate::driver::{Clause, Violations};
use crate::durable::TraceObserver;
use crate::index_truth::{Met, Row, Typed, difference, tree_rows, truth};
use crate::ql_dst::Page;
use crate::ql_dst::lines::{Class, allowed, line_of};

const NS: &[u8] = b"ex";
const CELLS: u16 = 2;
/// Keys of the pool, each a document of the corpus.
const DOCS: u64 = 200;
/// A document's pad, below this: a leg's reply is 64 KiB of items, so at 3 KB
/// a document a wide range ends a leg on its bytes, a quarter of a page in,
/// and a page is merged under a bound its legs set.
const PAD_BYTES_MAX: usize = 6_000;
const STEP_NS_MAX: u64 = 2_000_000;
/// Commands of the first storm, and of the second and the third.
const STORM_COMMANDS: u32 = 300;
const SHORT_STORM_COMMANDS: u32 = 100;
/// Steps after its DDL is sent in which a cut inside the second storm lands.
const CUT_STEPS: u64 = 160;
/// Pages a drained statement may take.
const PAGES_MAX: u32 = 64;
/// Steps at rest before a check: the eviction arm's tick reaches its budget.
const REST_STEPS: u32 = 64;
/// Seeds of a shard past which each of its own counts must have been met: a
/// shard of 40 misses the eviction arm's quarter about once in 10⁵.
const SHARD_SEEDS_JUDGED: u64 = 40;
/// The same for the counts of a cut and its cursors that fewer than one life
/// in four meets: the rarest, a stale cursor, is met about once in 18 seeds, so
/// none in 200 about once in 10⁵.
const CUT_SEEDS_JUDGED: u64 = 200;
/// Draws of a stage past which a shard must have landed a cut inside it.
const STAGE_DRAWS_JUDGED: u64 = 8;
/// The string half the draws are, so an equality on it spans pages.
const COMMON_STRING: &str = "common";

/// One index under test: its name, its path, how a statement spells it, its
/// type and the type's name, and whether only equality is an access step.
struct Index {
    name: &'static str,
    path: &'static str,
    spelled: &'static str,
    key_type: IndexKeyType,
    type_name: &'static str,
    points_only: bool,
}

/// The first two are declared before the corpus, the others after it.
static INDEXES: [Index; 5] = [
    Index {
        name: "i",
        path: "$.i",
        spelled: "i",
        key_type: IndexKeyType::I64,
        type_name: "i64",
        points_only: false,
    },
    Index {
        name: "s",
        path: "$.t[*]",
        spelled: "t[*]",
        key_type: IndexKeyType::Utf8,
        type_name: "string",
        points_only: true,
    },
    Index {
        name: "f",
        path: "$.o.f",
        spelled: "o.f",
        key_type: IndexKeyType::F64,
        type_name: "f64",
        points_only: false,
    },
    Index {
        name: "b",
        path: "$.t2[1]",
        spelled: "t2[1]",
        key_type: IndexKeyType::Bool,
        type_name: "bool",
        points_only: false,
    },
    // Every string directly in a fuzz corpus document's array or object.
    Index {
        name: "x",
        path: "$.blob[*]",
        spelled: "blob[*]",
        key_type: IndexKeyType::Utf8,
        type_name: "string",
        points_only: true,
    },
];

const TWO_POW_53: i64 = 1 << 53;
const I64_EDGES: [i64; 10] = [
    i64::MIN,
    i64::MIN + 1,
    -1,
    0,
    1,
    TWO_POW_53 - 1,
    TWO_POW_53,
    TWO_POW_53 + 1,
    i64::MAX - 1,
    i64::MAX,
];
const F64_EDGES: [f64; 9] = [
    f64::MIN,
    -1.5,
    -0.0,
    0.0,
    5e-324,
    0.1,
    9_007_199_254_740_992.0,
    9_223_372_036_854_775_808.0,
    f64::MAX,
];

/// The string edges: the longest text a key admits, its terminator a byte of
/// the cap, and one byte over, which has no row.
fn string_edges() -> [String; 8] {
    let longest = "x".repeat(inf_store::ORDERED_KEY_MAX - 1);
    let over = format!("{longest}x");
    ["", "a", "a\0", "a\0b", "a\u{ff}", "\u{10ffff}", &longest, &over].map(str::to_owned)
}

/// The edges of an index's type, as the truth holds a value of it.
fn edges(key_type: IndexKeyType) -> Vec<Typed> {
    match key_type {
        IndexKeyType::I64 => I64_EDGES.into_iter().map(Typed::I64).collect(),
        IndexKeyType::F64 => F64_EDGES.into_iter().map(Typed::F64).collect(),
        IndexKeyType::Utf8 => string_edges().into_iter().map(Typed::Utf8).collect(),
        IndexKeyType::Bool => vec![Typed::Bool(false), Typed::Bool(true)],
    }
}

fn below(rng: &mut SplitMix64, bound: usize) -> usize {
    (rng.next_u64() % bound as u64) as usize
}

/// `text` as a JSON string.
fn json_string(text: &str) -> String {
    let mut out = String::from('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => out.extend(['\\', c]),
            c if c.is_control() => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The `i64` index's member: an edge, a coerced, an inexact or a sparse
/// value, or a small number many documents share.
fn drawn_i(rng: &mut SplitMix64) -> String {
    let small = below(rng, 40).cast_signed() - 20;
    match below(rng, 10) {
        0..=2 => I64_EDGES[below(rng, I64_EDGES.len())].to_string(),
        3 => format!("{small}.0"),
        4 => ["3.5", "\"7\"", "null"][below(rng, 3)].to_owned(),
        _ => small.to_string(),
    }
}

/// The `f64` index's member, a negative as often as not.
fn drawn_f(rng: &mut SplitMix64) -> String {
    let small = below(rng, 40).cast_signed() - 20;
    match below(rng, 10) {
        0..=2 => format!("{:?}", F64_EDGES[below(rng, F64_EDGES.len())]),
        3 => small.to_string(),
        4 => ["1152921504606846977", "\"7.0\"", "null"][below(rng, 3)].to_owned(),
        _ => format!("{:?}", small as f64 / 4.0),
    }
}

fn drawn_string(rng: &mut SplitMix64) -> String {
    let edges = string_edges();
    match below(rng, 8) {
        0 | 1 => json_string(&edges[below(rng, edges.len())]),
        2..=5 => json_string(COMMON_STRING),
        _ => json_string(&format!("s{}", below(rng, 30))),
    }
}

/// The members of a document, each a `(name, value)` of its text: absent
/// parents and an array where an object stood among them.
fn drawn_members(rng: &mut SplitMix64) -> Vec<String> {
    let mut members = vec![format!(r#""i":{}"#, drawn_i(rng))];
    match below(rng, 10) {
        0 => {}
        1 => members.push(format!(r#""o":[{}]"#, drawn_f(rng))),
        _ => members.push(format!(r#""o":{{"f":{}}}"#, drawn_f(rng))),
    }
    match below(rng, 12) {
        0 => {}
        1 => members.push(r#""t":null"#.to_owned()),
        2 => members.push(format!(r#""t":{{"k":{},"n":{{"d":"deep"}}}}"#, drawn_string(rng))),
        _ => {
            let strings: Vec<String> = (0..below(rng, 5)).map(|_| drawn_string(rng)).collect();
            members.push(format!(r#""t":[{}]"#, strings.join(",")));
        }
    }
    match below(rng, 8) {
        0 => {}
        1 => members.push(r#""t2":[true]"#.to_owned()),
        _ => members.push(format!(r#""t2":[0,{}]"#, ["true", "false", "null"][below(rng, 3)])),
    }
    members
}

/// A document no index holds the most of: its pad is the bulk, so half the
/// corpus outweighs what a storm's first deadlines add to a cell's tables.
/// One in five carries a document of the `json_parse` fuzz corpus whole, and
/// one in sixteen names `i` twice.
fn drawn_document(rng: &mut SplitMix64) -> Vec<u8> {
    let mut members = drawn_members(rng);
    if below(rng, 5) == 0 {
        let corpus = corpus_documents();
        let text = &corpus[below(rng, corpus.len())].canonical_text;
        members.push(format!(r#""blob":{}"#, String::from_utf8_lossy(text)));
    }
    if below(rng, 16) == 0 {
        members.push(format!(r#""i":{}"#, drawn_i(rng)));
    }
    members.push(format!(r#""pad":"{}""#, "p".repeat(below(rng, PAD_BYTES_MAX))));
    format!("{{{}}}", members.join(",")).into_bytes()
}

fn drawn_key(rng: &mut SplitMix64) -> Vec<u8> {
    key_of(rng.next_u64() % DOCS)
}

fn argv(words: &[&[u8]]) -> Vec<Vec<u8>> {
    words.iter().map(|word| word.to_vec()).collect()
}

/// One row of the storm's mix: its share of a hundred, what it sends, and the
/// errors a document's absence or kind may answer it.
struct Mix {
    share: usize,
    draw: fn(&mut SplitMix64) -> Vec<Vec<u8>>,
    errors: &'static [&'static [u8]],
}

const NO_KEY: &[u8] = b"-ERR no such key\r\n";
/// A command whose two keys two cells own has no form in a named namespace.
const SPANS: &[u8] =
    b"-ERR multi-key commands spanning cells are not supported in named namespaces\r\n";
/// `COPY` has no form in a named namespace; the row holds its line.
const NO_COPY: &[u8] = b"-ERR COPY within a named namespace is not supported\r\n";
/// `JSON.NUMINCRBY` past an `i64`: the edges are a step from it.
const OVERFLOW: &[u8] = b"-ERR arithmetic overflows a 64-bit integer\r\n";
const NO_DOCUMENT: &[u8] = b"-ERR could not perform this operation on a key that doesn't exist\r\n";
/// A statement at a cell whose boot has not recovered it.
const LOADING: &[u8] = b"-LOADING Redis is loading the dataset in memory\r\n";
/// What a statement answers on an index `?` a DDL moves beside it: its own
/// cell's state, its absence between a `DROP` and the `CREATE`, or a leg's
/// refusal of the binding.
const REFUSED_UNREADY: [&str; 5] = [
    "-ERR index '?' is declared; only ready indexes serve queries\r\n",
    "-ERR index '?' is backfilling; only ready indexes serve queries\r\n",
    "-ERR index '?' is dropping; only ready indexes serve queries\r\n",
    "-ERR unknown index '?'\r\n",
    "-ERR stale query, re-issue the statement\r\n",
];
/// The eviction arm's: nothing left to evict for a write.
const NO_MEMORY: &[u8] = b"-OOM command not allowed when used memory > 'maxmemory'.\r\n";

const MIX: [Mix; 10] = [
    Mix {
        share: 35,
        draw: |rng| argv(&[b"JSON.SET", &drawn_key(rng), b"$", &drawn_document(rng)]),
        errors: &[],
    },
    Mix {
        share: 10,
        draw: |rng| {
            let members = drawn_members(rng);
            let patch = match below(rng, 5) {
                0 => r#"{"o":null}"#.to_owned(),
                _ => format!("{{{}}}", members[below(rng, members.len())]),
            };
            argv(&[b"JSON.MERGE", &drawn_key(rng), b"$", patch.as_bytes()])
        },
        errors: &[],
    },
    Mix { share: 15, draw: |rng| argv(&[b"DEL", &drawn_key(rng)]), errors: &[] },
    Mix {
        share: 8,
        draw: |rng| {
            let by = ["1", "-3", "2.5"][below(rng, 3)];
            argv(&[b"JSON.NUMINCRBY", &drawn_key(rng), b"$.i", by.as_bytes()])
        },
        errors: &[NO_DOCUMENT, OVERFLOW],
    },
    Mix {
        share: 7,
        draw: |rng| {
            let text = drawn_string(rng);
            argv(&[b"JSON.ARRAPPEND", &drawn_key(rng), b"$.t", text.as_bytes()])
        },
        errors: &[NO_DOCUMENT],
    },
    Mix {
        share: 5,
        draw: |rng| argv(&[b"JSON.ARRPOP", &drawn_key(rng), b"$.t"]),
        errors: &[NO_DOCUMENT],
    },
    Mix {
        share: 5,
        draw: |rng| {
            let path = ["$.i", "$.o.f", "$.o", "$.t[0]", "$.t2[1]", "$.blob"][below(rng, 6)];
            argv(&[b"JSON.DEL", &drawn_key(rng), path.as_bytes()])
        },
        errors: &[],
    },
    Mix {
        share: 10,
        draw: |rng| {
            let after_ms = (1 + below(rng, 60)).to_string();
            argv(&[b"PEXPIRE", &drawn_key(rng), after_ms.as_bytes()])
        },
        errors: &[],
    },
    Mix { share: 3, draw: |rng| moved_key(rng, &[b"RENAME"], &[]), errors: &[NO_KEY, SPANS] },
    Mix {
        share: 2,
        draw: |rng| moved_key(rng, &[b"COPY"], &[b"REPLACE"]),
        errors: &[NO_COPY, SPANS],
    },
];

/// A `RENAME` or `COPY` of a drawn key over another, three in four held to
/// one cell by [`same_cell`].
fn moved_key(rng: &mut SplitMix64, head: &[&[u8]], tail: &[&[u8]]) -> Vec<Vec<u8>> {
    let mut words = argv(head);
    words.extend([drawn_key(rng), drawn_key(rng)]);
    words.extend(argv(tail));
    words
}

/// The second key of a two-key write moved to the first's cell, three times
/// in four: across cells the row holds the line it answers.
fn same_cell(run: &mut Run<'_>, words: &mut [Vec<u8>]) {
    let [_, source, target, ..] = words else { return };
    if !target.starts_with(b"d:") || below(&mut run.rng, 4) == 0 {
        return;
    }
    let owner = (0..CELLS).map(inf_foundation::CellId).find(|&c| run.router.is_local(source, c));
    let owner = owner.expect("a key has an owner");
    if !run.router.is_local(target, owner) {
        let mut at: u64 = std::str::from_utf8(&target[2..]).expect("digits").parse().expect("n");
        while !run.router.is_local(&key_of(at), owner) {
            at = (at + 1) % DOCS;
        }
        *target = key_of(at);
    }
}

/// What the life's DDL does under the second storm.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    None,
    Rebuild,
    Recreate,
}

/// Where a storm stops for the power cut.
#[derive(Clone, Copy)]
enum Cut<'a> {
    /// The storm and its DDL answered.
    Answered,
    /// This many steps after the DDL was sent, or at the storm's end.
    Within(u64),
    /// The first step that holds this of the node, or at the storm's end.
    At(&'a dyn Fn(&Node) -> bool),
}

/// How a storm stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stormed {
    ToCut,
    ToEnd,
}

/// What the lives met, each count named by its own field.
#[derive(Clone, Copy, Debug, Default)]
pub struct EquivTally {
    pub checks: u64,
    pub trees_compared: u64,
    pub trees_empty: u64,
    pub probes_sent: u64,
    pub probes_at_an_edge: u64,
    pub items_served: u64,
    pub pages: u64,
    pub multi_page: u64,
    /// Entries converged trees lost to the first and the third storm.
    pub removes: u64,
    pub expired: u64,
    pub evicted: u64,
    /// Statements of the rebuild window refused as not ready, and answered.
    pub refused_unready: u64,
    pub window_pages: u64,
    /// Writes refused while the DDL moved an index or the budget was met.
    pub writes_refused: u64,
    pub coerced: u64,
    pub zeros: u64,
    pub inexact: u64,
    pub sparse: u64,
    pub too_long: u64,
    /// What the cuts and the cursors kept over them met.
    pub cut: CutTally,
    /// The cuts drawn at each stage, and those that landed inside it.
    pub drawn: [u64; STAGES.len()],
    pub landed: [u64; STAGES.len()],
    /// The lives whose boot went through each door ([`dated`]).
    pub doors: [u64; DOORS.len()],
}

impl EquivTally {
    fn met(&mut self, met: Met) {
        self.coerced += met.coerced;
        self.zeros += met.zeros;
        self.inexact += met.inexact;
        self.sparse += met.sparse;
        self.too_long += met.too_long;
    }

    /// The counts a shard owes once each, by name.
    fn of_a_shard(&self) -> [(&'static str, u64); 7] {
        [
            ("refused_unready", self.refused_unready),
            ("coerced", self.coerced),
            ("inexact", self.inexact),
            ("sparse", self.sparse),
            ("zeros", self.zeros),
            ("expired", self.expired),
            ("evicted", self.evicted),
        ]
    }

    /// The counts a coverage line and a manifest print.
    fn printed(&self) -> [(&'static str, u64); 18] {
        let Self { checks, trees_compared, probes_sent, probes_at_an_edge, .. } = *self;
        let [refused, coerced, inexact, sparse, zeros, expired, evicted] = self.of_a_shard();
        [
            ("checks", checks),
            ("trees_compared", trees_compared),
            ("probes", probes_sent),
            ("edge_probes", probes_at_an_edge),
            ("items_served", self.items_served),
            ("pages", self.pages),
            ("multi_page", self.multi_page),
            ("removes", self.removes),
            ("window_pages", self.window_pages),
            ("writes_refused", self.writes_refused),
            ("too_long", self.too_long),
            refused,
            coerced,
            inexact,
            sparse,
            zeros,
            expired,
            evicted,
        ]
    }

    fn line(&self) -> String {
        let counts = self.printed().into_iter().chain(self.cut.printed());
        let mut fields: Vec<String> =
            counts.map(|(name, count)| format!("{name}={count}")).collect();
        for ((_, name), (landed, drawn)) in STAGES.iter().zip(self.landed.iter().zip(self.drawn)) {
            fields.push(format!("cut_{name}={landed}/{drawn}"));
        }
        let doors = DOORS.iter().zip(self.doors);
        fields.extend(doors.map(|(door, lives)| format!("door_{door}={lives}")));
        fields.join(" ")
    }

    fn absorb(&mut self, life: &EquivTally) {
        let Self {
            checks,
            trees_compared,
            trees_empty,
            probes_sent,
            probes_at_an_edge,
            items_served,
            pages,
            multi_page,
            removes,
            expired,
            evicted,
            refused_unready,
            window_pages,
            writes_refused,
            coerced,
            zeros,
            inexact,
            sparse,
            too_long,
            cut,
            drawn,
            landed,
            doors,
        } = self;
        doors.iter_mut().zip(life.doors).for_each(|(sum, one)| *sum += one);
        cut.absorb(&life.cut);
        for (sums, ones) in [(drawn, life.drawn), (landed, life.landed)] {
            sums.iter_mut().zip(ones).for_each(|(sum, one)| *sum += one);
        }
        for (sum, one) in [
            (checks, life.checks),
            (trees_compared, life.trees_compared),
            (trees_empty, life.trees_empty),
            (probes_sent, life.probes_sent),
            (probes_at_an_edge, life.probes_at_an_edge),
            (items_served, life.items_served),
            (pages, life.pages),
            (multi_page, life.multi_page),
            (removes, life.removes),
            (expired, life.expired),
            (evicted, life.evicted),
            (refused_unready, life.refused_unready),
            (window_pages, life.window_pages),
            (writes_refused, life.writes_refused),
            (coerced, life.coerced),
            (zeros, life.zeros),
            (inexact, life.inexact),
            (sparse, life.sparse),
            (too_long, life.too_long),
        ] {
            *sum += one;
        }
    }
}

/// One life's report.
#[derive(Debug, Default)]
pub struct EquivReport {
    pub seed: u64,
    pub violations: Violations,
    pub tally: EquivTally,
    /// The counts under their least, each with its line.
    pub shortfalls: BTreeMap<&'static str, Vec<String>>,
    pub scheduler_steps: u64,
    pub trace_hash: u64,
    pub state_hash: u64,
}

impl EquivReport {
    #[must_use]
    pub fn ok(&self) -> bool {
        self.violations.is_empty()
    }
}

/// The life's own state beside the driver's run.
#[derive(Default)]
struct Life {
    tally: EquivTally,
    /// Documents past the pool, which no index holds and no storm writes: a
    /// walk stage's ([`stage::FILLER`]), else none.
    filler: u64,
    /// The checks the life's arm and its cut's stage come to.
    checks_owed: u64,
    /// A checkpoint was begun as the first storm was.
    checkpointed: bool,
    /// The index the last storm stopped with a `DROP` sent and its `CREATE` not
    /// answered: the one a boot may not read.
    recreating: Option<&'static str>,
    shortfalls: BTreeMap<&'static str, Vec<String>>,
}

impl Life {
    /// `count` met `got` times where it owes `least`: kept for the verdict,
    /// a single life's or a shard's.
    fn owes(&mut self, count: &'static str, row: &str, got: u64, least: u64) {
        if got < least {
            let line = format!("VACUOUS {count}: {row}: {got}, at least {least}");
            self.shortfalls.entry(count).or_default().push(line);
        }
    }
}

/// The clients of one boot: four that write, one that sends the DDL.
struct Clients {
    writers: Vec<MiniClient>,
    ddl: MiniClient,
}

fn violation(run: &mut Run<'_>, clause: &'static str, text: String) {
    run.report.violations.push_named(clause, text);
}

fn connect(run: &mut Run<'_>, node: &mut Node) -> Clients {
    let cells = usize::from(CELLS);
    let mut writers: Vec<MiniClient> =
        (0..4).map(|at| MiniClient::connect(node, at % cells)).collect();
    for writer in &mut writers {
        let used = run.call(node, writer, &[b"INF.NS", b"USE", NS]);
        run.expect_reply("equiv-setup", &used, b"+OK\r\n");
    }
    Clients { writers, ddl: MiniClient::connect(node, 0) }
}

fn create_argv(index: &Index) -> Vec<Vec<u8>> {
    let (name, path, kind) = (index.name, index.path, index.type_name);
    let words = ["INF.IDX", "CREATE", name, "ON", "ex", "PATH", path, "TYPE", kind];
    words.map(|word| word.as_bytes().to_vec()).to_vec()
}

fn words(argv: &[Vec<u8>]) -> Vec<&[u8]> {
    argv.iter().map(Vec::as_slice).collect()
}

/// Whether `cell` serves `index`: its copy's binding accepted and its attach
/// state a serving one.
fn serves(node: &Node, cell: usize, ns: NsId, index: &Index) -> bool {
    let ks = node.plane(cell).keyspace();
    let Some(spec) = ks.idx_registry().get(ns, index.name.as_bytes()) else { return false };
    let bound = ks.idx_registry().validate_binding(ns, spec.id, spec.generation).is_ok();
    let phase = ks.idx_phase(ns, spec.id);
    bound && matches!(phase, Some(AttachState::Converged | AttachState::Loaded))
}

/// Whether every cell does.
fn served(node: &Node, ns: NsId, index: &Index) -> bool {
    (0..usize::from(CELLS)).all(|cell| serves(node, cell, ns, index))
}

fn declared(node: &Node, ns: NsId, index: &Index) -> bool {
    node.plane(0).keyspace().idx_registry().get(ns, index.name.as_bytes()).is_some()
}

fn all_served(node: &Node, ns: NsId) -> bool {
    node.control.ddl_holder().is_none() && INDEXES.iter().all(|index| served(node, ns, index))
}

/// The namespace, its corpus and its indexes, two of them before the
/// corpus.
fn setup(run: &mut Run<'_>, node: &mut Node, arm: Arm) -> Option<(NsId, Clients)> {
    let mut c0 = MiniClient::connect(node, 0);
    let evicts = arm == Arm::Evicts;
    let fsync: &[u8] = if arm == Arm::Always { b"always" } else { b"everysec" };
    let durable: [&[u8]; 7] = [b"INF.NS", b"CREATE", NS, b"MODE", b"durable", b"FSYNC", fsync];
    // A budget from the start, so the cells count the namespace apart from the pool.
    let memory: [&[u8]; 9] = [
        b"INF.NS",
        b"CREATE",
        NS,
        b"MODE",
        b"memory",
        b"EVICTION",
        b"allkeys-lru",
        b"MAXMEMORY",
        b"1gb",
    ];
    let created = run.call(node, &mut c0, if evicts { &memory } else { &durable });
    run.expect_reply("equiv-setup", &created, b"+OK\r\n");
    let ns = ns_id(node, NS)?;
    let mut clients = connect(run, node);
    for (at, index) in INDEXES.iter().enumerate() {
        if at == 2 {
            load(run, node, &mut clients.writers[0])?;
        }
        let reply = run.call(node, &mut clients.ddl, &words(&create_argv(index)));
        run.expect_reply("equiv-setup", &reply, b"+OK\r\n");
    }
    if !run.until(node, "equiv-setup", |node| all_served(node, ns)) || run.red() {
        return None;
    }
    if evicts {
        let budget = budget_of_half(node, ns).to_string();
        let set: [&[u8]; 5] = [b"INF.NS", b"SET", NS, b"MAXMEMORY", budget.as_bytes()];
        let reply = run.call(node, &mut clients.ddl, &set);
        run.expect_reply("equiv-setup", &reply, b"+OK\r\n");
    }
    (!run.red()).then_some((ns, clients))
}

/// The budget the arm's namespace is evicted under: what it holds, trees and
/// tables among it, less half its documents, where eviction's low watermark
/// (15/16 of a cell's share) comes to rest.
fn budget_of_half(node: &Node, ns: NsId) -> u64 {
    let (mut held, mut documents) = (0, 0);
    for cell in 0..usize::from(CELLS) {
        let ks = node.plane(cell).keyspace();
        held += ks.used_bytes() - ks.pool_used_bytes();
        let report = ks.ns_store(ns).expect("the arm's namespace").report();
        documents += report.records_live_bytes + report.doc_tape_bytes + report.doc_arena_bytes;
    }
    (held - documents / 2) / 15 * 16
}

/// Every key of the pool with a drawn document.
fn load(run: &mut Run<'_>, node: &mut Node, client: &mut MiniClient) -> Option<()> {
    let sets: Vec<Vec<Vec<u8>>> = (0..DOCS)
        .map(|i| argv(&[b"JSON.SET", &key_of(i), b"$", &drawn_document(&mut run.rng)]))
        .collect();
    loaded(run, node, client, &sets)
}

/// `sets` pipelined, each answered `+OK`.
fn loaded(
    run: &mut Run<'_>,
    node: &mut Node,
    client: &mut MiniClient,
    sets: &[Vec<Vec<u8>>],
) -> Option<()> {
    let replies = pipelined(run, node, client, sets)?;
    let refused = replies.iter().find(|reply| *reply != b"+OK\r\n");
    if let Some(reply) = refused {
        violation(run, "equiv-setup", format!("the corpus answered {:?}", lossy(reply)));
    }
    refused.is_none().then_some(())
}

fn lossy(reply: &[u8]) -> String {
    String::from_utf8_lossy(&reply[..reply.len().min(200)]).into_owned()
}

/// Every command sent, then every reply read, in order.
fn pipelined(
    run: &mut Run<'_>,
    node: &mut Node,
    client: &mut MiniClient,
    commands: &[Vec<Vec<u8>>],
) -> Option<Vec<Vec<u8>>> {
    for command in commands {
        client.send(node, &words(command));
    }
    let mut replies = Vec::with_capacity(commands.len());
    for _ in 0..STEPS_MAX {
        while let Some(reply) = client.recv(node) {
            replies.push(reply);
        }
        if replies.len() == commands.len() {
            return Some(replies);
        }
        if !run.step(node) {
            return None;
        }
    }
    let read = replies.len();
    violation(run, "equiv-stall", format!("{read} of {} pipelined replies", commands.len()));
    None
}

/// The DDL a storm runs beside its writes: its commands in turn, each
/// answered `+OK` before the next.
struct Moving {
    ns: NsId,
    index: &'static Index,
    commands: Vec<Vec<Vec<u8>>>,
    sent: usize,
    answered: usize,
    /// Steps since the first was sent.
    steps: u64,
}

impl Moving {
    fn of(act: Act, ns: NsId, index: &'static Index) -> Moving {
        let on = |verb: &str| {
            ["INF.IDX", verb, index.name, "ON", "ex"].map(|w| w.as_bytes().to_vec()).to_vec()
        };
        let commands = match act {
            Act::None => Vec::new(),
            Act::Rebuild => vec![on("REBUILD")],
            Act::Recreate => vec![on("DROP"), create_argv(index)],
        };
        Moving { ns, index, commands, sent: 0, answered: 0, steps: 0 }
    }

    fn done(&self) -> bool {
        self.answered == self.commands.len()
    }

    /// The index, between its `DROP` and its `CREATE`'s answer.
    fn recreating(&self) -> Option<&'static str> {
        let recreates = self.commands.len() == 2;
        (recreates && self.sent > 0 && !self.done()).then_some(self.index.name)
    }

    fn poll(&mut self, run: &mut Run<'_>, node: &mut Node, client: &mut MiniClient) {
        if self.sent > self.answered
            && let Some(reply) = client.recv(node)
        {
            run.expect_reply("equiv-ddl", &reply, b"+OK\r\n");
            self.answered += 1;
        }
        if self.sent == self.answered && self.sent < self.commands.len() {
            client.send(node, &words(&self.commands[self.sent]));
            self.sent += 1;
        }
        self.steps += 1;
    }
}

/// `commands` writes over four connections, one outstanding on each, beside
/// `moving`, to `cut` or to the storm's end; `None` is a red.
fn storm(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &mut Life,
    (commands, mut moving, cut): (u32, Moving, Cut<'_>),
) -> Option<Stormed> {
    let mut left = commands;
    let mut waiting: [Option<usize>; 4] = [None; 4];
    let moves = !moving.commands.is_empty();
    let mut standing = moves.then(|| Standing::on(node, moving.index, false));
    for _ in 0..STEPS_MAX {
        for (writer, waiting) in clients.writers.iter_mut().zip(&mut waiting) {
            if waiting.is_none() && left > 0 {
                let row = drawn_row(&mut run.rng);
                let mut command = (MIX[row].draw)(&mut run.rng);
                same_cell(run, &mut command);
                writer.send(node, &words(&command));
                *waiting = Some(row);
                left -= 1;
            }
        }
        moving.poll(run, node, &mut clients.ddl);
        let ended = left == 0 && waiting.iter().all(Option::is_none) && moving.done();
        let at_cut = match cut {
            Cut::Answered => false,
            Cut::Within(steps) => moving.steps > steps,
            Cut::At(reached) => reached(node),
        };
        if ended || at_cut || run.red() {
            let end = if at_cut { Stormed::ToCut } else { Stormed::ToEnd };
            life.recreating = moving.recreating();
            return (!run.red()).then_some(end);
        }
        if let Some(standing) = &mut standing {
            standing.send(node, moving.ns, run.clock.now());
        }
        if !run.step(node) {
            return None;
        }
        if let Some(standing) = &mut standing {
            standing.paged(run, node, moving.ns, life);
        }
        for (writer, waiting) in clients.writers.iter_mut().zip(&mut waiting) {
            if let Some(row) = *waiting
                && let Some(reply) = writer.recv(node)
            {
                *waiting = None;
                judge_write(run, life, row, &reply, moves);
            }
        }
    }
    violation(run, "equiv-stall", format!("a storm of {commands} stalled, {left} unsent"));
    None
}

fn drawn_row(rng: &mut SplitMix64) -> usize {
    let mut at = below(rng, 100);
    for (row, mix) in MIX.iter().enumerate() {
        if at < mix.share {
            return row;
        }
        at -= mix.share;
    }
    unreachable!("the shares of the mix are a hundred")
}

const _: () = {
    let (mut sum, mut at) = (0, 0);
    while at < MIX.len() {
        sum += MIX[at].share;
        at += 1;
    }
    assert!(sum == 100, "the shares of the mix are a hundred");
};

/// A write's reply: anything but an error, or an error its row names; while
/// an index moves, or on the eviction arm, the refusals those answer.
fn judge_write(run: &mut Run<'_>, life: &mut Life, row: usize, reply: &[u8], moves: bool) {
    if reply.first() != Some(&b'-') || MIX[row].errors.contains(&reply) {
        return;
    }
    let refused = (moves && LIMIT_LINES.contains(&reply)) || (evicts(run) && reply == NO_MEMORY);
    if refused {
        life.tally.writes_refused += 1;
        return;
    }
    let mut again = SplitMix64::new(0);
    let verb = lossy(&(MIX[row].draw)(&mut again)[0]);
    violation(run, "equiv-reply", format!("{verb} answered {:?}", lossy(reply)));
}

/// A life's namespace: a memory one under a budget, one seed in four, or a
/// durable one of either sync class.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arm {
    Evicts,
    Always,
    Everysec,
}

impl Arm {
    /// By a mix of the seed, never its residue: a sweep's shard is a residue
    /// class of the seeds, and each shard owes every arm's counts.
    fn of(seed: u64) -> Arm {
        match SplitMix64::new(seed).next_u64() % 8 {
            0 | 1 => Arm::Evicts,
            2..=4 => Arm::Always,
            _ => Arm::Everysec,
        }
    }
}

fn evicts(run: &Run<'_>) -> bool {
    Arm::of(run.scenario.seed) == Arm::Evicts
}

/// The cells' deaths and removals so far, since the node's boot.
fn deaths(node: &Node, ns: NsId) -> (u64, u64, u64) {
    let mut sums = (0, 0, 0);
    for cell in 0..usize::from(CELLS) {
        let ks = node.plane(cell).keyspace();
        let Some(store) = ks.ns_store(ns) else { continue };
        let stats = store.stats();
        sums.0 += stats.expired_lazy + stats.expired_active;
        sums.1 += stats.evicted_keys;
        sums.2 += ks.idx_counters_total().maint_removes;
    }
    sums
}

/// A storm of writes alone, then the rest a check stands on: every copy
/// served, no deadline armed and no store owing a sweep.
fn settled_storm(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &mut Life,
    (commands, ns, row): (u32, NsId, &'static str),
) -> bool {
    let (before, walked) = (deaths(node, ns), documents_walked(node));
    let still = Moving::of(Act::None, ns, &INDEXES[0]);
    if storm(run, node, clients, life, (commands, still, Cut::Answered)).is_none() {
        return false;
    }
    let rested = rest(run, node, ns, row);
    let after = deaths(node, ns);
    life.tally.expired += after.0 - before.0;
    life.tally.evicted += after.1 - before.1;
    life.tally.removes += after.2 - before.2;
    let again = documents_walked(node) - walked;
    if again > 0 {
        let text = format!("{row}: {again} documents walked again under a storm of writes alone");
        violation(run, "equiv-rebuilt", text);
    }
    rested && again == 0
}

/// The documents every backfill of the node has walked, since its boot.
fn documents_walked(node: &Node) -> u64 {
    let walked = |cell| node.plane(cell).keyspace().idx_backfill_info().docs_scanned_total;
    (0..usize::from(CELLS)).map(walked).sum()
}

fn rest(run: &mut Run<'_>, node: &mut Node, ns: NsId, row: &'static str) -> bool {
    let clock = run.clock.clone();
    let settled = move |node: &Node| {
        let now = clock.now();
        all_served(node, ns)
            && (0..usize::from(CELLS)).all(|cell| {
                let ks = node.plane(cell).keyspace();
                ks.ns_store(ns).is_none_or(|s| s.wheel_armed() == 0 && s.expiry_settled(now))
            })
    };
    run.until(node, row, settled) && (0..REST_STEPS).all(|_| run.step(node))
}

/// Each index's rows over the node's cells, in order.
type Truths = [Vec<Row>; INDEXES.len()];

/// What a check read of the node at rest: each index's rows, and each key's
/// text.
struct Quiet {
    truths: Truths,
    texts: Texts,
}

/// Trees, documents, the cursors kept over the cut and probes at one quiet
/// point; `None` is a red.
fn check(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &mut Life,
    (ns, row, carried): (NsId, &'static str, &Carried),
) -> Option<Quiet> {
    life.tally.checks += 1;
    let (truths, documents) = trees_hold(run, node, life, (ns, row));
    let texts = texts(run, node, &mut clients.writers[1], (documents, life.filler, row))?;
    if run.red() {
        return None;
    }
    let quiet = Quiet { truths, texts };
    carried.at_rest(run, node, clients, life, (ns, &quiet, true));
    if run.red() {
        return None;
    }
    let Quiet { truths, texts } = &quiet;
    let before = life.tally;
    if !cfg!(inf_canary_equiv_vacuous) {
        for (index, held) in INDEXES.iter().zip(truths) {
            for nth in 0..3 {
                let probe = drawn_probe(&mut run.rng, index, held, nth);
                life.tally.probes_at_an_edge += u64::from(probe.at_an_edge);
                life.tally.probes_sent += 1;
                run_probe(run, node, clients, life, &Asked { index, held, texts, probe });
                if run.red() {
                    return None;
                }
            }
        }
    }
    let sent = life.tally.probes_sent - before.probes_sent;
    let edges = life.tally.probes_at_an_edge - before.probes_at_an_edge;
    life.owes("probes_sent", row, sent, 8);
    life.owes("probes_at_an_edge", row, edges, 2);
    run.trace.extend_from_slice(row.as_bytes());
    run.trace.extend_from_slice(&run.report.scheduler_steps.to_le_bytes());
    let rows = inf_foundation::hash64(format!("{truths:?}").as_bytes(), 0);
    run.trace.extend_from_slice(&rows.to_le_bytes());
    Some(quiet)
}

/// `equiv-tree` over every cell and index; answers the node's rows of each
/// index in order, and the documents the scans met.
fn trees_hold(
    run: &mut Run<'_>,
    node: &Node,
    life: &mut Life,
    (ns, row): (NsId, &'static str),
) -> (Truths, u64) {
    let now = run.clock.now();
    let mut truths = Truths::default();
    let (mut documents, mut compared) = (0, 0);
    for (index, truths) in INDEXES.iter().zip(&mut truths) {
        documents = 0;
        for cell in 0..usize::from(CELLS) {
            let ks = node.plane(cell).keyspace();
            let spec = ks.idx_registry().get(ns, index.name.as_bytes());
            let bound = spec.filter(|spec| {
                ks.idx_registry().validate_binding(ns, spec.id, spec.generation).is_ok()
            });
            let Some(spec) = bound else {
                let text = format!("{row}: cell {cell} does not serve {}", index.name);
                violation(run, "equiv-tree", text);
                continue;
            };
            let truth = truth(&ks, ns, index.path, index.key_type, now);
            let tree = tree_rows(&ks, ns, spec.id, index.key_type);
            let empty = truth.rows.is_empty();
            compared += u64::from(!empty);
            life.tally.trees_empty += u64::from(empty);
            life.tally.met(truth.met);
            if index.name == "x" {
                life.tally.cut.add(Count::CorpusRows, truth.rows.len() as u64);
            }
            documents += truth.docs;
            if let Some(parts) = tree_fault(&truth.rows, &tree) {
                let text =
                    format!("{row}: cell {cell}'s {} is not its documents': {parts}", index.name);
                violation(run, "equiv-tree", text);
            }
            truths.extend(truth.rows);
        }
        truths.sort();
    }
    life.tally.trees_compared += compared;
    life.owes("trees_compared", row, compared, 8);
    (truths, documents)
}

/// How a tree, its rows in its own order, is not its documents' rows in
/// theirs; `None` where it is.
fn tree_fault(truth: &[Row], tree: &[Row]) -> Option<String> {
    (tree != truth).then(|| difference(truth, tree))
}

/// How a drained statement's items are not the ones wanted, each a document's
/// key and text in its place; `None` where they are.
fn items_fault(items: &[Item], wanted: &[Item]) -> Option<String> {
    if items == wanted {
        return None;
    }
    let at = items.iter().zip(wanted).take_while(|(a, b)| a == b).count();
    let pair = |items: &[Item]| items.get(at).map(|(key, text)| (lossy(key), lossy(text)));
    Some(format!(
        "{} items, {} of the documents; at {at} {:?}, not {:?}",
        items.len(),
        wanted.len(),
        pair(items),
        pair(wanted)
    ))
}

/// A document as the wire answers it: its key, and its text or its reply.
type Item = (Vec<u8>, Vec<u8>);
/// Each key's item, by its reference.
type Texts = BTreeMap<u64, Item>;

/// `equiv-docs`, one `EXISTS` a key (a named namespace answers no command
/// whose keys span cells), then each key of the pool's text as `JSON.GET`
/// answers it, by its reference.
fn texts(
    run: &mut Run<'_>,
    node: &mut Node,
    client: &mut MiniClient,
    (documents, filler, row): (u64, u64, &'static str),
) -> Option<Texts> {
    let of_each_key = |verb: &[u8], keys: u64| -> Vec<Vec<Vec<u8>>> {
        (0..keys).map(|i| argv(&[verb, &key_of(i)])).collect()
    };
    let keys = DOCS + filler;
    let exists = pipelined(run, node, client, &of_each_key(b"EXISTS", keys))?;
    let live = exists.iter().filter(|reply| *reply == b":1\r\n").count() as u64;
    let absent = exists.iter().filter(|reply| *reply == b":0\r\n").count() as u64;
    if live != documents || live + absent != keys {
        let text = format!("{row}: {documents} scanned, EXISTS answers {live} and {absent} absent");
        violation(run, "equiv-docs", text);
    }
    let texts = pipelined(run, node, client, &of_each_key(b"JSON.GET", DOCS))?;
    let hasher = node.plane(0).keyspace().hasher();
    let keyed = (0..DOCS).map(key_of).zip(texts);
    Some(keyed.map(|(key, reply)| (hasher.hash(&key), (key, reply))).collect())
}

/// A statement's range: `[lo, hi)`, or `lo` alone.
#[derive(Clone)]
struct Probe {
    lo: Typed,
    hi: Option<Typed>,
    at_an_edge: bool,
}

impl Probe {
    fn reads(&self, value: &Typed) -> bool {
        // An `f64` literal −0.0 is 0.0's key.
        let zeroed = |value: &Typed| match value {
            Typed::F64(f) if *f == 0.0 => Typed::F64(0.0),
            Typed::Bool(_) | Typed::I64(_) | Typed::F64(_) | Typed::Utf8(_) | Typed::Unread(_) => {
                value.clone()
            }
        };
        let lo = zeroed(&self.lo);
        match &self.hi {
            None => *value == lo,
            Some(hi) => lo <= *value && *value < zeroed(hi),
        }
    }
}

/// Where a probe's value is drawn from: half edges and half held values is
/// the pool.
enum From {
    Held,
    Edges,
    Pool,
}

/// The first probe is a point at a value held, the second a point at an edge
/// of the type, the third a range between two draws of the pool; a path of
/// many matches has points alone.
fn drawn_probe(rng: &mut SplitMix64, index: &Index, held: &[Row], nth: u32) -> Probe {
    let edges = edges(index.key_type);
    let mut draw = |from: From| {
        let edge = match from {
            From::Held => held.is_empty(),
            From::Edges => true,
            From::Pool => held.is_empty() || below(rng, 2) == 0,
        };
        let value = if edge {
            edges[below(rng, edges.len())].clone()
        } else {
            held[below(rng, held.len())].0.clone()
        };
        (value, edge)
    };
    match nth {
        0 => {
            let (lo, at_an_edge) = draw(From::Held);
            Probe { lo, hi: None, at_an_edge }
        }
        1 => Probe { lo: draw(From::Edges).0, hi: None, at_an_edge: true },
        _ if index.points_only => {
            let (lo, at_an_edge) = draw(From::Pool);
            Probe { lo, hi: None, at_an_edge }
        }
        _ => {
            let ((a, first), (b, second)) = (draw(From::Pool), draw(From::Pool));
            let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
            Probe { lo, hi: Some(hi), at_an_edge: first || second }
        }
    }
}

/// A value as the statement grammar spells it.
fn literal(value: &Typed) -> String {
    match value {
        Typed::Bool(true) => "TRUE".to_owned(),
        Typed::Bool(false) => "FALSE".to_owned(),
        Typed::I64(v) => v.to_string(),
        Typed::F64(f) => format!("{f:?}"),
        Typed::Utf8(text) => format!("'{}'", text.replace('\'', "''")),
        Typed::Unread(key) => unreachable!("a truth row or an edge is typed, not {key:02x?}"),
    }
}

/// One probe and what answers it.
struct Asked<'a> {
    index: &'a Index,
    held: &'a [Row],
    texts: &'a Texts,
    probe: Probe,
}

impl Asked<'_> {
    fn statement(&self) -> String {
        let Index { name, spelled, .. } = self.index;
        let lo = literal(&self.probe.lo);
        let condition = match &self.probe.hi {
            None => format!("{spelled} = {lo}"),
            Some(hi) => format!("{spelled} >= {lo} AND {spelled} < {}", literal(hi)),
        };
        format!("SELECT * FROM ex.{name} WHERE {condition}")
    }

    /// The truth's rows in the range.
    fn rows(&self) -> impl Iterator<Item = &Row> {
        self.held.iter().filter(|(value, _)| self.probe.reads(value))
    }

    /// Those rows as items: each document's key, and its text as a page
    /// carries it.
    fn wanted(&self) -> Vec<Item> {
        let absent = || (b"(no key of the pool)".to_vec(), Vec::new());
        self.rows()
            .map(|(_, at)| self.texts.get(at).cloned().unwrap_or_else(absent))
            .map(|(key, reply)| (key, bulk_text(&reply).unwrap_or(reply)))
            .collect()
    }
}

/// `equiv-probe`: the statement drained, its items the truth's.
fn run_probe(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &mut Life,
    asked: &Asked<'_>,
) {
    let statement = asked.statement();
    let reader = below(&mut run.rng, clients.writers.len());
    let (mut items, mut cursor, mut pages) = (Vec::new(), None::<Vec<u8>>, 0);
    let short: String = statement.chars().take(120).collect();
    loop {
        let mut request: Vec<&[u8]> = vec![b"INF.QL", statement.as_bytes()];
        request.extend(cursor.as_deref());
        let reply = run.call(node, &mut clients.writers[reader], &request);
        let Some(page) = Page::parse(&reply) else {
            return violation(
                run,
                "equiv-probe",
                format!("{short:?} answered {:?}", lossy(&reply)),
            );
        };
        pages += 1;
        items.extend(page.items);
        cursor = page.cursor;
        if cursor.is_none() {
            break;
        }
        if pages == PAGES_MAX {
            return violation(
                run,
                "equiv-probe",
                format!("{short:?} did not end in {pages} pages"),
            );
        }
    }
    life.tally.pages += u64::from(pages);
    life.tally.multi_page += u64::from(pages > 1);
    life.tally.items_served += items.len() as u64;
    if let Some(parts) = items_fault(&items, &asked.wanted()) {
        violation(run, "equiv-probe", format!("{short:?}: {parts}"));
    }
}

/// The text a `JSON.GET` reply carries.
fn bulk_text(reply: &[u8]) -> Option<Vec<u8>> {
    let at = reply.strip_prefix(b"$")?;
    let end = at.windows(2).position(|w| w == b"\r\n")?;
    Some(at.get(end + 2..at.len().checked_sub(2)?)?.to_vec())
}

/// The boot after the cut, a statement on each index the cut kept standing
/// from its first step to its first page, and beside them each cursor kept
/// over the cut, to its first answer. A copy once served stays served: no DDL
/// runs here.
fn rebuild_window(
    run: &mut Run<'_>,
    node: &mut Node,
    life: &mut Life,
    (ns, carried): (NsId, &Carried),
) {
    let Some(book) = meta(&run.disk) else {
        return violation(run, "equiv-window", "META unreadable at the cut".to_owned());
    };
    let bindings: BTreeMap<_, _> =
        book.index.entries.into_iter().map(|e| (e.name, (e.id, e.generation))).collect();
    let kept = |index: &&Index| bindings.contains_key(index.name.as_bytes());
    let mut open: Vec<Standing<'_>> =
        INDEXES.iter().filter(kept).map(|index| Standing::on(node, index, true)).collect();
    let mut early = carried.early(node);
    let step = carried::BootStep { ns, bindings: &bindings };
    for _ in 0..STEPS_MAX {
        let read_at = run.clock.now();
        open.iter_mut().for_each(|standing| standing.send(node, ns, read_at));
        early.iter_mut().for_each(|cursor| cursor.send(node, ns, read_at));
        if (open.is_empty() && early.is_empty()) || !run.step(node) {
            return;
        }
        open.retain_mut(|standing| !standing.paged(run, node, ns, life));
        early.retain_mut(|cursor| !cursor.answered(run, node, life, &step));
    }
    violation(run, "equiv-stall", "a statement of the rebuild window has no page".to_owned());
}

/// A statement on one index sent again at each reply, so one is in flight at
/// every step an index moves: a page is admissible only where every cell
/// served the index at some step of its own bracket.
struct Standing<'a> {
    index: &'a Index,
    /// Over a boot, whose cells flip the index the cut left where it was: no
    /// writer runs, so its page has one right answer. `None` under a DDL,
    /// beside its writers.
    boot: Option<Bracket<'a>>,
    client: MiniClient,
    statement: String,
    sent: bool,
    /// Every cell served the index at some step since the statement was sent.
    served: bool,
}

impl<'a> Standing<'a> {
    fn on(node: &mut Node, index: &'a Index, boots: bool) -> Standing<'a> {
        let edge = edges(index.key_type)[0].clone();
        let (name, spelled) = (index.name, index.spelled);
        let statement = format!("SELECT * FROM ex.{name} WHERE {spelled} = {}", literal(&edge));
        let probe = Probe { lo: edge, hi: None, at_an_edge: true };
        Standing {
            index,
            boot: boots.then(|| Bracket::of(index, probe, None)),
            client: MiniClient::connect(node, 0),
            statement,
            sent: false,
            served: false,
        }
    }

    /// A step's start, by the clock its cells read: the statement sent, where
    /// none is outstanding.
    fn send(&mut self, node: &mut Node, ns: NsId, read_at: Nanos) {
        let sends = !std::mem::replace(&mut self.sent, true);
        if sends {
            self.client.send(node, &[b"INF.QL", self.statement.as_bytes()]);
            self.served = served(node, ns, self.index);
        }
        if let Some(bracket) = &mut self.boot {
            if sends {
                bracket.sent(node, ns);
            }
            bracket.step_starts(read_at);
        }
    }

    /// One step's end: whether a page answered.
    fn paged(&mut self, run: &mut Run<'_>, node: &mut Node, ns: NsId, life: &mut Life) -> bool {
        self.served = self.served || served(node, ns, self.index);
        if let Some(bracket) = &mut self.boot {
            bracket.step_ends(node, ns);
        }
        let Some(reply) = self.client.recv(node) else { return false };
        self.sent = false;
        let name = self.index.name;
        let refused = match &self.boot {
            None => {
                let lines = REFUSED_UNREADY.map(|line| line.replace('?', name));
                lines.iter().any(|line| line.as_bytes() == reply)
            }
            Some(bracket) => line_of(&reply, "ex", name).is_some_and(|line| {
                allowed(&[Class::BootKept], false, line) && bracket.admits(line)
            }),
        };
        if refused {
            life.tally.refused_unready += 1;
            return false;
        }
        if reply == LOADING {
            return false;
        }
        let Some(page) = Page::parse(&reply) else {
            violation(run, "equiv-window", format!("{name} answered {:?}", lossy(&reply)));
            return true;
        };
        let now = run.clock.now();
        if !self.served {
            let text = format!("{name}: a page, and no step served the index on every cell");
            violation(run, "equiv-unready", text);
        } else if self.boot.as_ref().is_some_and(|bracket| !bracket.holds(node, ns, &page, now)) {
            let served = page.items.len();
            let text = format!("{name}: a page of {served} that is not its documents' rows");
            violation(run, "equiv-window", text);
        } else {
            life.tally.window_pages += 1;
        }
        true
    }
}

/// The index a cut lost between its `DROP` and its `CREATE`, declared again:
/// any other the boot does not read is a declaration lost, and no rest to wait
/// for: `false`.
fn redeclare(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    (ns, recreating): (NsId, Option<&'static str>),
) -> bool {
    for index in &INDEXES {
        if declared(node, ns, index) {
            continue;
        }
        if recreating != Some(index.name) {
            let text = format!("the boot reads no {}, and nothing dropped it", index.name);
            violation(run, "equiv-declared", text);
            return false;
        }
        let reply = run.call(node, &mut clients.ddl, &words(&create_argv(index)));
        run.expect_reply("equiv-setup", &reply, b"+OK\r\n");
    }
    true
}

/// A checkpoint begun as the first storm is: the boot after the cut loads each
/// tree its sidecars hold and takes the storms' writes over it, the log's tail.
fn checkpoint(run: &mut Run<'_>, node: &mut Node) {
    let mut client = MiniClient::connect(node, 0);
    let reply = run.call(node, &mut client, &[b"INF.CKPT"]);
    run.expect_reply("equiv-setup", &reply, b"+OK\r\n");
}

fn run_life(run: &mut Run<'_>, mut node: Node, life: &mut Life) {
    let evicts = evicts(run);
    life.checks_owed = if evicts { 1 } else { 3 };
    let Some((ns, mut clients)) = setup(run, &mut node, Arm::of(run.scenario.seed)) else { return };
    life.checkpointed = !evicts && below(&mut run.rng, 2) == 0;
    if life.checkpointed {
        checkpoint(run, &mut node);
    }
    let storm_a = (STORM_COMMANDS, ns, "check 1");
    if !settled_storm(run, &mut node, &mut clients, life, storm_a) {
        return;
    }
    let none = Carried::default();
    let one = check(run, &mut node, &mut clients, life, (ns, "check 1", &none));
    let Some(quiet) = one.filter(|_| !run.red()) else { return };
    let carried = carried::first_pages(run, &mut node, &mut clients, life, (ns, &quiet));
    if evicts || run.red() {
        return carried.at_rest(run, &mut node, &mut clients, life, (ns, &quiet, false));
    }
    let Some((mut node, mut clients)) = over_the_cut(run, node, clients, life, (ns, &carried))
    else {
        return;
    };
    if check(run, &mut node, &mut clients, life, (ns, "check 2", &carried)).is_none() {
        return;
    }
    let storm_c = (SHORT_STORM_COMMANDS, ns, "check 3");
    if run.red() || !settled_storm(run, &mut node, &mut clients, life, storm_c) {
        return;
    }
    check(run, &mut node, &mut clients, life, (ns, "check 3", &none));
}

/// The second storm to the cut's stage, the cut, the boot and its rebuild
/// window, to the second check's rest.
fn over_the_cut(
    run: &mut Run<'_>,
    mut node: Node,
    mut clients: Clients,
    life: &mut Life,
    (ns, carried): (NsId, &Carried),
) -> Option<(Node, Clients)> {
    let dated = dated::Shape::of(run.scenario.seed);
    let carries_storms = if let Some(shape) = dated {
        dated::run_to(run, &mut node, &mut clients, life, (shape, ns))?;
        run.trace.extend_from_slice(b"dated");
        false
    } else {
        let at = stage::drawn(run.scenario.seed);
        let (stage, label) = STAGES[at];
        let landed = stage::run_to(run, &mut node, &mut clients, life, (stage, ns))?;
        life.tally.drawn[at] += 1;
        life.tally.landed[at] += u64::from(landed);
        run.trace.extend_from_slice(label.as_bytes());
        run.trace.push(u8::from(landed));
        life.checkpointed && stage != Stage::Tail
    };
    drop(clients);
    run.power_off(node, "equiv-boot");
    let (mut node, rowless) = match dated {
        Some(shape) => dated::boot(run, life, (shape, ns))?,
        None => (run.start("equiv-boot")?, Vec::new()),
    };
    let pages = life.tally.window_pages;
    rebuild_window(run, &mut node, life, (ns, carried));
    if !run.red() {
        // Each index's, but the one a cut may have met between its `DROP` and
        // its `CREATE`.
        let least = INDEXES.len() as u64 - 1;
        life.owes("window_pages", "the boot", life.tally.window_pages - pages, least);
    }
    // A red of the window goes on to the check, whose trees say what stood
    // behind a wrong page.
    if !run.until(&mut node, "equiv-boot", Node::ready) {
        return None;
    }
    let loaded = |cell| node.plane(cell).keyspace().idx_sidecar_info().loaded;
    let loaded: u64 = (0..usize::from(CELLS)).map(|cell| u64::from(loaded(cell))).sum();
    life.tally.cut.add(Count::SidecarsLoaded, loaded);
    if carries_storms {
        life.tally.cut.add(Count::LoadedUnderStorms, loaded);
    }
    let mut clients = connect(run, &mut node);
    if let Some(shape) = dated {
        dated::booted(run, &mut node, &mut clients, life, (shape, &rowless))?;
    }
    carried.of_no_index(run, &mut node, &mut clients, life, ns);
    served_to_rest(run, &mut node, &mut clients, life, ns).then_some((node, clients))
}

/// The second check's rest, every index the cut kept having served: a copy
/// walked again since had stopped, and its walk hides why.
fn served_to_rest(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &Life,
    ns: NsId,
) -> bool {
    let walked = documents_walked(node);
    let rested =
        redeclare(run, node, clients, (ns, life.recreating)) && rest(run, node, ns, "check 2");
    let again = documents_walked(node) - walked;
    if life.recreating.is_none() && again > 0 {
        let text = format!("check 2: {again} documents walked again after the boot served");
        violation(run, "equiv-rebuilt", text);
    }
    rested
}

/// One life of the scenario.
#[must_use]
pub fn run_equiv_scenario(seed: u64) -> EquivReport {
    let scenario = DdlScenario { seed, cells: CELLS, docs: DOCS, step_ns_max: STEP_NS_MAX };
    let observer = TraceObserver::default();
    let mut life = Life::default();
    let report = super::run_observed(&scenario, observer.clone(), |run, node| {
        run_life(run, node, &mut life);
    });
    if report.violations.is_empty() {
        life.owes("checks", "the life", life.tally.checks, life.checks_owed);
        life.owes("items_served", "the life", life.tally.items_served, 1);
        life.owes("removes", "the life", life.tally.removes, 1);
    }
    EquivReport {
        seed,
        violations: report.violations,
        tally: life.tally,
        shortfalls: life.shortfalls,
        scheduler_steps: report.scheduler_steps,
        trace_hash: report.trace_hash,
        state_hash: observer.seal().state_hash,
    }
}

/// A single life's verdict: its shortfalls are its violations.
#[must_use]
pub fn run_equiv_single(seed: u64) -> EquivReport {
    let mut report = run_equiv_scenario(seed);
    for (count, lines) in std::mem::take(&mut report.shortfalls) {
        for line in lines {
            report.violations.push(Clause::named(count), line);
        }
    }
    report
}

/// The CLI's arm: a single life, or a sweep whose shard judges engagement by
/// its counts.
#[must_use]
pub fn run_cli(
    seed: u64,
    verify: crate::driver::Verify,
    sweep: Option<&crate::driver::Sweep>,
) -> crate::driver::Exit {
    const NAME: &str = "m45-index-equiv";
    if let Some(sweep) = sweep {
        return crate::driver::run_sweep(NAME, sweep, EquivFold::default(), run_equiv_scenario);
    }
    crate::driver::run_single(seed, verify, run_equiv_single, |report| {
        println!(
            "inf-sim: scenario {NAME} seed {seed:#x}: {}, {} steps, hash {:#018x}",
            report.tally.line(),
            report.scheduler_steps,
            report.trace_hash
        );
        Ok(())
    })
}

/// A sweep's shard: each seed's shortfalls printed, more than one seed short
/// of a count red (ADR-0119 D3's scope), and the counts a shard owes.
#[derive(Default)]
pub struct EquivFold {
    seeds: u64,
    short: BTreeMap<&'static str, u64>,
    tally: EquivTally,
    steps: u64,
    steps_max: u64,
}

impl crate::driver::Fold for EquivFold {
    type Report = EquivReport;

    fn absorb(&mut self, report: &EquivReport) {
        self.seeds += 1;
        self.tally.absorb(&report.tally);
        self.steps += report.scheduler_steps;
        self.steps_max = self.steps_max.max(report.scheduler_steps);
        for (&count, lines) in &report.shortfalls {
            for line in lines {
                eprintln!("inf-sim: seed {:#x} short: {line}", report.seed);
            }
            *self.short.entry(count).or_default() += 1;
        }
    }

    fn coverage(&self) -> String {
        let (steps, most) = (self.steps, self.steps_max);
        format!(
            "{} seeds, {}, {steps} steps, most a life {most}, short seeds by count {:?}",
            self.seeds,
            self.tally.line(),
            self.short
        )
    }

    fn manifest_tail(&self) -> String {
        let short: u64 = self.short.values().sum();
        let (steps, most) = (self.steps, self.steps_max);
        format!("{} short_seeds={short} steps={steps} steps_max={most}", self.tally.line())
    }

    fn shard_end_clauses(&self) -> Vec<String> {
        // A life's draws may leave any count short but its checks, which its
        // arm and its cut's stage alone set.
        let allowed = |count: &str| u64::from(count != "checks");
        let over = self.short.iter().filter(|(count, seeds)| **seeds > allowed(count));
        let over = over.map(|(count, seeds)| {
            format!("VACUOUS {count}: {seeds} seeds of {} short", self.seeds)
        });
        let of_the_life = self.tally.of_a_shard().map(|count| (SHARD_SEEDS_JUDGED, count));
        let owed = of_the_life
            .into_iter()
            .chain(self.tally.cut.of_a_shard())
            .filter(|&(judged, (_, met))| met == 0 && self.seeds >= judged)
            .map(|(_, (count, _))| format!("VACUOUS {count}: none in {} seeds", self.seeds));
        let stages = STAGES.iter().zip(self.tally.drawn.iter().zip(self.tally.landed));
        let missed = stages
            .filter(|&(_, (&drawn, landed))| drawn >= STAGE_DRAWS_JUDGED && landed == 0)
            .map(|((_, name), (drawn, _))| format!("VACUOUS cut_{name}: none of {drawn} landed"));
        let doors = self.seeds >= DOOR_SEEDS_JUDGED;
        let doors = doors.then(|| doors_short(&self.tally.doors, self.seeds));
        over.chain(owed).chain(missed).chain(doors.into_iter().flatten()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Arm, CutTally, DOOR_SEEDS_JUDGED, DOORS, EquivFold, EquivReport, EquivTally, Item, Row,
        SHARD_SEEDS_JUDGED, Typed, items_fault, tree_fault,
    };
    use crate::driver::Fold;

    fn report(short: &[&'static str], tally: EquivTally) -> EquivReport {
        let shortfalls = short.iter().map(|&count| (count, vec![String::new()])).collect();
        EquivReport { shortfalls, tally, ..EquivReport::default() }
    }

    /// Each count a shard owes, met once.
    fn each_met() -> EquivTally {
        EquivTally {
            refused_unready: 1,
            coerced: 1,
            inexact: 1,
            sparse: 1,
            zeros: 1,
            expired: 1,
            evicted: 1,
            cut: CutTally::once(),
            ..EquivTally::default()
        }
    }

    /// Every shard of a sweep, a residue class of its seeds, draws every arm
    /// in its first forty.
    #[test]
    fn every_shard_draws_every_arm() {
        for shard in 0..8u64 {
            for arm in [Arm::Evicts, Arm::Always, Arm::Everysec] {
                let drawn = (0..40).any(|n| Arm::of(0xD5EE_0000 + shard + 8 * n) == arm);
                assert!(drawn, "shard {shard}/8 never draws {arm:?}");
            }
        }
    }

    /// A tree holding exactly its documents' rows, two of them out of place,
    /// is a wrong tree: by value, and by document under one value.
    #[test]
    fn a_trees_order_is_its_rows_own() {
        let row = |value: i64, at: u64| -> Row { (Typed::I64(value), at) };
        let truth = [row(-1, 7), row(3, 2), row(3, 9)];
        assert_eq!(tree_fault(&truth, &truth), None);
        for (a, b) in [(0, 1), (1, 2)] {
            let mut tree = truth.clone();
            tree.swap(a, b);
            let parts = tree_fault(&truth, &tree).expect("a tree out of its order");
            assert!(parts.starts_with("0 missing, 0 stale;"), "{parts}");
        }
    }

    /// A statement that serves as many items as its documents, one of them
    /// another document, another text, one twice or two out of order, is
    /// wrong: the items are compared, never their count.
    #[test]
    fn a_probes_items_are_compared_and_not_their_count() {
        let item = |key: &str, text: &str| -> Item { (key.into(), text.into()) };
        let wanted = [item("d:1", "{}"), item("d:2", r#"{"i":1}"#), item("d:3", r#"{"i":1}"#)];
        assert_eq!(items_fault(&wanted, &wanted), None);
        let with = |at: usize, other: Item| {
            let mut items = wanted.clone();
            items[at] = other;
            items
        };
        let mut swapped = wanted.clone();
        swapped.swap(1, 2);
        let another = with(2, item("d:4", r#"{"i":1}"#));
        let texts = with(2, item("d:3", r#"{"i":2}"#));
        let twice = with(2, wanted[1].clone());
        for items in [another, texts, twice, swapped] {
            let parts = items_fault(&items, &wanted).expect("not the documents' items");
            assert!(parts.starts_with("3 items, 3 of the documents;"), "{parts}");
        }
        assert!(items_fault(&wanted[..2], &wanted).is_some(), "one short");
    }

    /// A cut's counts are owed past the seeds their rarity asks: those a life in
    /// four meets past forty, an early page and a copy loaded under the storms
    /// among them, and every one past two hundred.
    #[test]
    fn a_shard_owes_a_cuts_counts_by_their_rarity() {
        let none_met = |seeds: u64| -> Vec<String> {
            let doors = [seeds; DOORS.len()];
            let tally = EquivTally { cut: CutTally::default(), doors, ..each_met() };
            EquivFold { seeds, tally, ..EquivFold::default() }.shard_end_clauses()
        };
        let owed = |names: &[&str], seeds: u64| -> Vec<String> {
            names.iter().map(|name| format!("VACUOUS {name}: none in {seeds} seeds")).collect()
        };
        assert!(none_met(39).is_empty());
        let often = [
            "cursors_kept",
            "early_paged",
            "exact_rests",
            "shared_key_rests",
            "scans_restarted",
            "sidecars_loaded",
            "loaded_under_storms",
        ];
        assert_eq!(none_met(40), owed(&often, 40));
        assert_eq!(none_met(199), owed(&often, 199));
        let every = [
            "cursors_kept",
            "early_refused",
            "early_paged",
            "exact_rests",
            "shared_key_rests",
            "stale_cursors",
            "scans_restarted",
            "stamps_repeated",
            "sidecars_loaded",
            "loaded_under_storms",
            "corpus_rows",
        ];
        assert_eq!(none_met(200), owed(&every, 200));
    }

    /// A door too few boots went through is a red that names it, in a shard
    /// that is long enough to be judged.
    #[test]
    fn a_shard_owes_every_door() {
        let clauses = |seeds, doors| {
            let tally = EquivTally { doors, ..each_met() };
            EquivFold { seeds, tally, ..EquivFold::default() }.shard_end_clauses()
        };
        assert!(clauses(1_000, [20; DOORS.len()]).is_empty());
        let missed = clauses(1_000, [20, 20, 19, 20, 20]);
        assert_eq!(missed, ["VACUOUS door_missing_base: 19 lives of 1000, owed 20"]);
        assert_eq!(clauses(DOOR_SEEDS_JUDGED, [0; DOORS.len()]).len(), DOORS.len());
        assert!(clauses(DOOR_SEEDS_JUDGED - 1, [0; DOORS.len()]).is_empty());
    }

    /// One seed short of a count is a shard's allowance and a second is red,
    /// but no seed is allowed a check short; a count the shard itself owes is
    /// red at zero, once enough seeds ran.
    #[test]
    fn a_shard_judges_its_counts() {
        let met = each_met();
        let mut fold = EquivFold::default();
        fold.absorb(&report(&["removes"], met));
        assert!(fold.shard_end_clauses().is_empty());
        fold.absorb(&report(&["removes"], met));
        assert_eq!(fold.shard_end_clauses(), ["VACUOUS removes: 2 seeds of 2 short"]);
        let mut fold = EquivFold::default();
        fold.absorb(&report(&["checks"], met));
        assert_eq!(fold.shard_end_clauses(), ["VACUOUS checks: 1 seeds of 1 short"]);
        let mut fold = EquivFold::default();
        for _ in 0..SHARD_SEEDS_JUDGED {
            assert!(fold.shard_end_clauses().is_empty());
            fold.absorb(&report(&[], EquivTally { zeros: 0, ..met }));
        }
        assert_eq!(fold.shard_end_clauses(), ["VACUOUS zeros: none in 40 seeds"]);
    }
}

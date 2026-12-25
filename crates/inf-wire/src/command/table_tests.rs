//! P1: `resolve` against a literal model over fixture rows, and the name
//! index against ASCII case-insensitive equality (ADR-0143 A2.5).

#![allow(clippy::disallowed_types, reason = "test-only: std containers in test code (ADR-0163 D2)")]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use super::model::{Cell, Row, Shape, Want, admits, answer};
use super::*;
use crate::writer::{Protocol, ReplyStream};

const fn form(sub: SubId, arity: i8) -> Form {
    Form {
        sub,
        arity,
        flags: CmdFlags::NONE,
        unavailable: WhenUnavailable::Refused,
        subscriber: InSubscriberMode::Refused,
        fan: Fan::Local,
        reply: ReplyClass::Generated,
    }
}

const fn sub(name: &'static str, sub: SubId, arity: i8) -> SubRow {
    SubRow { name, form: form(sub, arity) }
}

const fn row(name: &'static str, row_flags: CmdFlags, forms: Forms) -> CommandRow {
    CommandRow { id: TableId::InfQl, name, row_flags, forms }
}

/// Every shape, with `INTERNAL` and without, at a least and an exact arity;
/// one row of `SUB_ROWS_MAX` sub-rows, names of one length among them; a
/// name at the bound. A `SubId` is a form's own within its row.
static FIXTURES: [CommandRow; 11] = [
    row("T.PLAIN", CmdFlags::NONE, Forms::Plain(form(SubId::Ql, 3))),
    row("T.PLAIN-LEAST", CmdFlags::NONE, Forms::Plain(form(SubId::Ql, -2))),
    row("T.PLAIN.I", CmdFlags::INTERNAL, Forms::Plain(form(SubId::Ql, 3))),
    row("T.PLAIN-LEAST.I", CmdFlags::INTERNAL, Forms::Plain(form(SubId::Ql, -2))),
    row("T.SUBS", CmdFlags::NONE, Forms::Subs { subs: &FULL }),
    row("T.SUBS.I", CmdFlags::INTERNAL, Forms::Subs { subs: &FEW }),
    row("T.OTHER", CmdFlags::NONE, Forms::SubsOrOther { base: form(SubId::Ql, -2), subs: &QUERY }),
    row(
        "T.OTHER-EXACT",
        CmdFlags::NONE,
        Forms::SubsOrOther { base: form(SubId::Ql, 2), subs: &EXACT },
    ),
    row(
        "T.OTHER.I",
        CmdFlags::INTERNAL,
        Forms::SubsOrOther { base: form(SubId::Ql, -2), subs: &QUERY },
    ),
    row(
        "T.OTHER-EXACT.I",
        CmdFlags::INTERNAL,
        Forms::SubsOrOther { base: form(SubId::Ql, 2), subs: &EXACT },
    ),
    row("T.ANY", CmdFlags::NONE, Forms::SubsOrOther { base: form(SubId::Ql, -1), subs: &EXACT }),
];

static FULL: [SubRow; 16] = [
    sub("CREATE", SubId::IdxCreate, -3),
    sub("DROP", SubId::IdxDrop, 3),
    sub("LIST", SubId::IdxList, 2),
    sub("REBUILD", SubId::IdxRebuild, 3),
    sub("SET-ACTIVE-EXPIRE", SubId::Test0, 3),
    sub("ABCDEFGHIJKLMN", SubId::Test1, 2),
    sub("OPQRSTUVWXYZ", SubId::Test2, -2),
    sub("0123456789", SubId::Test3, 2),
    sub("Q0Z", SubId::Test4, 2),
    sub("Q1Z", SubId::Test5, 2),
    sub("Q2Z", SubId::Test6, 2),
    sub("Q3Z", SubId::Test7, 2),
    sub("Q4Z", SubId::Test8, 2),
    sub("Q5Z", SubId::Test9, 2),
    sub("Q6Z", SubId::Test10, 2),
    sub("Q7Z", SubId::Ql, 2),
];

static FEW: [SubRow; 2] = [sub("KEEP", SubId::IdxCreate, -3), sub("DROP", SubId::IdxDrop, 3)];

static QUERY: [SubRow; 2] = [sub("EXPLAIN", SubId::IdxCreate, 3), sub("A-B9", SubId::IdxDrop, 2)];

static EXACT: [SubRow; 1] = [sub("A-B", SubId::IdxCreate, 2)];

static INDEX: RowIndex<128> = RowIndex::build_fixture(&FIXTURES);

const FULL_MODEL: &[(&str, i8, SubId)] = &[
    ("CREATE", -3, SubId::IdxCreate),
    ("DROP", 3, SubId::IdxDrop),
    ("LIST", 2, SubId::IdxList),
    ("REBUILD", 3, SubId::IdxRebuild),
    ("SET-ACTIVE-EXPIRE", 3, SubId::Test0),
    ("ABCDEFGHIJKLMN", 2, SubId::Test1),
    ("OPQRSTUVWXYZ", -2, SubId::Test2),
    ("0123456789", 2, SubId::Test3),
    ("Q0Z", 2, SubId::Test4),
    ("Q1Z", 2, SubId::Test5),
    ("Q2Z", 2, SubId::Test6),
    ("Q3Z", 2, SubId::Test7),
    ("Q4Z", 2, SubId::Test8),
    ("Q5Z", 2, SubId::Test9),
    ("Q6Z", 2, SubId::Test10),
    ("Q7Z", 2, SubId::Ql),
];

const FEW_MODEL: &[(&str, i8, SubId)] =
    &[("KEEP", -3, SubId::IdxCreate), ("DROP", 3, SubId::IdxDrop)];

const QUERY_MODEL: &[(&str, i8, SubId)] =
    &[("EXPLAIN", 3, SubId::IdxCreate), ("A-B9", 2, SubId::IdxDrop)];

const EXACT_MODEL: &[(&str, i8, SubId)] = &[("A-B", 2, SubId::IdxCreate)];

const fn model_row(
    name: &'static str,
    internal: bool,
    shape: Shape,
    own: Option<i8>,
    subs: &'static [(&'static str, i8, SubId)],
) -> Row<SubId> {
    let own = match own {
        Some(arity) => Some((arity, SubId::Ql)),
        None => None,
    };
    Row { name, internal, shape, own, subs }
}

/// The fixtures again, as literals.
static MODEL: [Row<SubId>; 11] = [
    model_row("T.PLAIN", false, Shape::Plain, Some(3), &[]),
    model_row("T.PLAIN-LEAST", false, Shape::Plain, Some(-2), &[]),
    model_row("T.PLAIN.I", true, Shape::Plain, Some(3), &[]),
    model_row("T.PLAIN-LEAST.I", true, Shape::Plain, Some(-2), &[]),
    model_row("T.SUBS", false, Shape::Subs, None, FULL_MODEL),
    model_row("T.SUBS.I", true, Shape::Subs, None, FEW_MODEL),
    model_row("T.OTHER", false, Shape::SubsOrOther, Some(-2), QUERY_MODEL),
    model_row("T.OTHER-EXACT", false, Shape::SubsOrOther, Some(2), EXACT_MODEL),
    model_row("T.OTHER.I", true, Shape::SubsOrOther, Some(-2), QUERY_MODEL),
    model_row("T.OTHER-EXACT.I", true, Shape::SubsOrOther, Some(2), EXACT_MODEL),
    model_row("T.ANY", false, Shape::SubsOrOther, Some(-1), EXACT_MODEL),
];

fn all_names() -> Vec<&'static [u8]> {
    let names: BTreeSet<&[u8]> =
        MODEL.iter().flat_map(|row| row.subs).map(|(name, ..)| name.as_bytes()).collect();
    names.into_iter().collect()
}

fn mixed_case(name: &[u8]) -> Vec<u8> {
    let flip = |(i, byte): (usize, &u8)| if i % 2 == 0 { byte.to_ascii_lowercase() } else { *byte };
    name.iter().enumerate().map(flip).collect()
}

/// `name` with each of the 256 bytes at each position.
fn substitutions(name: &[u8]) -> Vec<Vec<u8>> {
    let mut spellings = Vec::new();
    for position in 0..name.len() {
        for byte in 0..=u8::MAX {
            let mut spelling = name.to_vec();
            spelling[position] = byte;
            spellings.push(spelling);
        }
    }
    spellings
}

/// Words at every argc of the axis.
fn words_at_every_argc() -> Vec<Vec<u8>> {
    let mut words = vec![Vec::new()];
    words.extend((0..=u8::MAX).map(|byte| vec![byte]));
    for name in all_names() {
        words.extend([name.to_vec(), name.to_ascii_lowercase(), mixed_case(name)]);
        words.push(name[..name.len() - 1].to_vec());
        words.extend([b"\0", b" ", b"X"].map(|more| [name, more].concat()));
    }
    let bound = SUB_NAME_LEN_MAX;
    words.extend([bound, bound + 1, 127, 128, 129, 2000].map(|len| vec![b'A'; len]));
    words.push(vec![0xFF; 2000]);
    words.push([vec![b'A'; 127], b"\xC3\xA9".to_vec()].concat());
    words.push([vec![b'A'; 100], vec![0], vec![b'B'; 100]].concat());
    let tricky: [&[u8]; 9] = [
        b"ab\0cd",
        b"a\rb\rc",
        b"a\nb\nc",
        b"a\r\nb\r\nc",
        b"ab\r\n",
        b"\r\nab",
        b"a\xFFb",
        b"FoO",
        b"it's",
    ];
    words.extend(tricky.map(<[u8]>::to_vec));
    words
}

/// Words at argc 2 and 3 alone: every two-byte string and every name with
/// every byte at every position.
fn words_at_argc_2_and_3() -> Vec<Vec<u8>> {
    let mut words: Vec<Vec<u8>> = (0..=u16::MAX).map(|pair| pair.to_be_bytes().to_vec()).collect();
    words.extend(all_names().into_iter().flat_map(substitutions));
    words
}

const ARGCS: [usize; 16] =
    [2, 3, 4, 5, 127, 128, 129, 255, 256, 257, 32_767, 32_768, 32_769, 65_535, 65_536, 65_537];

/// How an argc sits against a form's arity.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Fit {
    Under,
    Admitted,
    Over,
}

fn fit(arity: i8, argc: usize) -> Fit {
    if admits(arity, argc) {
        Fit::Admitted
    } else if argc < usize::from(arity.unsigned_abs()) {
        Fit::Under
    } else {
        Fit::Over
    }
}

/// What one fixture row's cases saw, all of it read from the model: the
/// cells by origin, and each form by its fit. A refusal is judged apart.
#[derive(Default)]
struct Judged {
    cells: BTreeSet<(Cell, bool)>,
    fits: BTreeSet<(Option<&'static str>, Fit)>,
    differs: BTreeMap<(Shape, Cell), (u64, String)>,
}

/// One fixture row against its model over one name spelling and origin.
struct Case<'r> {
    row: &'static CommandRow,
    model: &'static Row<SubId>,
    client: bool,
    judged: &'r mut Judged,
    reply: ReplyStream,
    text: String,
}

impl Case<'_> {
    fn judge(&mut self, argv: &[&[u8]]) {
        let word = argv.get(1).copied();
        let (cell, want) = answer(self.model, self.client, argv.len(), word);
        self.judged.cells.insert((cell, self.client));
        if cell != Cell::Fenced {
            let sub = word.and_then(|word| {
                self.model.subs.iter().find(|(name, ..)| name.as_bytes().eq_ignore_ascii_case(word))
            });
            let arity = sub.map(|&(_, arity, _)| arity).or(self.model.own.map(|(arity, _)| arity));
            if let Some(arity) = arity {
                self.judged.fits.insert((sub.map(|&(name, ..)| name), fit(arity, argv.len())));
            }
        }
        let origin = if self.client { Origin::Client } else { Origin::Program };
        // command-predicate-allow: P1 judges resolve against its literal model
        let got = resolve(self.row, argv, origin);
        // The form whole (its name, the row's id and its arity) or the whole reply.
        let agrees = match (&got, &want) {
            (Ok(got), Want::Form { name, id, arity }) => {
                self.text.clear();
                write!(self.text, "{}", got.name()).expect("a string grows");
                self.text == *name
                    && got.form().sub == *id
                    && got.form().arity == *arity
                    && got.id() == self.row.id
            }
            (Err(ResolveError::UnknownCommand), Want::UnknownCommand) => true,
            (Err(ResolveError::Refused(refusal)), Want::Reply(reply)) => {
                self.reply.discard();
                refusal.write(&mut RespWriter::new(self.reply.open(), Protocol::Resp2));
                self.reply.as_bytes() == reply
            }
            _ => false,
        };
        if !agrees {
            let differs = &mut self.judged.differs;
            let entry = differs.entry((self.model.shape, cell)).or_insert_with(|| {
                let word = word.map(|word| word.escape_ascii().to_string());
                let argc = argv.len();
                (
                    0,
                    format!(
                        "{} argc {argc} word {word:?}: {got:?}, want {want:?}",
                        self.model.name
                    ),
                )
            });
            entry.0 += 1;
        }
    }
}

fn judge_row(
    row: &'static CommandRow,
    model: &'static Row<SubId>,
    wide: &[Vec<u8>],
    sweep: &[Vec<u8>],
) -> Judged {
    let mut judged = Judged::default();
    for client in [true, false] {
        for name in [model.name.as_bytes().to_vec(), model.name.to_ascii_lowercase().into_bytes()] {
            let reply = ReplyStream::new(Vec::new());
            let text = String::new();
            let mut case = Case { row, model, client, judged: &mut judged, reply, text };
            case.judge(&[]);
            case.judge(&[&name]);
            for argc in ARGCS {
                let mut argv: Vec<&[u8]> = vec![b"x"; argc];
                argv[0] = &name;
                let swept = if argc <= 3 { sweep } else { &[] };
                for word in wide.iter().chain(swept) {
                    argv[1] = word;
                    case.judge(&argv);
                }
            }
        }
    }
    judged
}

/// Every cell of A2.2 a row's shape has, and each way an argc can sit
/// against each of its forms, were judged.
fn assert_engaged(model: &Row<SubId>, judged: &Judged) {
    let own_cells: &[Cell] = match model.shape {
        Shape::Plain => &[Cell::Absent, Cell::NamesNone],
        Shape::Subs | Shape::SubsOrOther => &[Cell::Absent, Cell::Named, Cell::NamesNone],
    };
    for client in [true, false] {
        let fenced: &[Cell] = &[Cell::Fenced];
        for cell in if model.internal && client { fenced } else { own_cells } {
            let seen = judged.cells.contains(&(*cell, client));
            assert!(seen, "VACUOUS P1: {} {cell:?} client {client}", model.name);
        }
    }
    let own = model.own.iter().map(|&(arity, _)| (None, arity, 0));
    let subs = model.subs.iter().map(|&(name, arity, _)| (Some(name), arity, 2));
    for (form, arity, argc_min) in own.chain(subs) {
        let mut fits = vec![Fit::Admitted];
        if i32::from(arity).abs() > argc_min {
            fits.push(Fit::Under);
        }
        if arity >= 0 {
            fits.push(Fit::Over);
        }
        for fit in fits {
            let seen = judged.fits.contains(&(form, fit));
            assert!(seen, "VACUOUS P1: {} {form:?} {fit:?}", model.name);
        }
    }
}

/// `resolve` answers as A2.2's table, for every fixture row over the whole
/// product of P1's axes. The message names the shapes and cells that differ,
/// so a red is read by where it lies.
#[test]
fn resolve_answers_as_the_model_over_every_shape_origin_argc_and_word() {
    let names = all_names();
    let bytes: BTreeSet<u8> = names.iter().flat_map(|name| name.iter().copied()).collect();
    let set: BTreeSet<u8> = (b'A'..=b'Z').chain(b'0'..=b'9').chain([b'-']).collect();
    assert_eq!(bytes, set, "VACUOUS P1: the names hold every byte of the set");
    let longest = names.iter().map(|name| name.len()).max();
    assert_eq!(longest, Some(SUB_NAME_LEN_MAX), "VACUOUS P1: a name at the bound");
    let widest = MODEL.iter().map(|row| row.subs.len()).max();
    assert_eq!(widest, Some(SUB_ROWS_MAX), "VACUOUS P1: a row of SUB_ROWS_MAX sub-rows");

    let (wide, sweep) = (words_at_every_argc(), words_at_argc_2_and_3());
    let judged: Vec<Judged> = std::thread::scope(|scope| {
        let rows: Vec<_> = FIXTURES
            .iter()
            .zip(&MODEL)
            .map(|(row, model)| scope.spawn(|| judge_row(row, model, &wide, &sweep)))
            .collect();
        rows.into_iter().map(|row| row.join().expect("a row is judged")).collect()
    });
    let mut differs: BTreeMap<(Shape, Cell), (u64, String)> = BTreeMap::new();
    for (class, (count, first)) in judged.iter().flat_map(|judged| &judged.differs) {
        differs.entry(*class).or_insert_with(|| (0, first.clone())).0 += count;
    }
    if !differs.is_empty() {
        let classes: Vec<String> =
            differs.keys().map(|(shape, cell)| format!("{shape:?}/{cell:?}")).collect();
        panic!("P1 differs at [{}]: {differs:#?}", classes.join(" "));
    }
    for (model, judged) in MODEL.iter().zip(&judged) {
        assert_engaged(model, judged);
    }
}

/// The shipped `INF.QL` row as literals (ADR-0143 A2.5's P1 over a real
/// row): written here, never read from the table.
static SHIPPED_QL: Row<SubId> = Row {
    name: "INF.QL",
    internal: false,
    shape: Shape::SubsOrOther,
    own: Some((-2, SubId::Ql)),
    subs: &[("EXPLAIN", 3, SubId::QlExplain)],
};

/// `resolve` answers the shipped `INF.QL` row as its literal over P1's axes:
/// `EXPLAIN` in any letter case its sub-row at argc 3 and its arity error at
/// any other argc, every other `argv[1]` the base form's statement.
#[test]
fn resolve_answers_the_shipped_query_row_as_its_literal() {
    let row = TABLE.find(SHIPPED_QL.name.as_bytes()).expect("INF.QL is a shipped row");
    let judged = judge_row(row, &SHIPPED_QL, &words_at_every_argc(), &words_at_argc_2_and_3());
    assert!(judged.differs.is_empty(), "P1 differs on INF.QL: {:#?}", judged.differs);
    assert_engaged(&SHIPPED_QL, &judged);
}

/// Both name indexes, the fixture's and the shipped table's, find a row by
/// exactly its name in some letter case: each name and its case spellings,
/// every byte at every position, one byte short and long, and every legacy
/// name, against the standard library's equality over the fixture rows and
/// over the rows the table lists, whatever rows a build holds. No fixture or
/// shipped name is a legacy `lookup`'s, so a name resolves in one table, and
/// every shipped row is found.
#[test]
fn the_index_agrees_with_case_insensitive_equality() {
    let mut spellings: Vec<Vec<u8>> = vec![Vec::new(), vec![b'T'; MAX_NAME_LEN + 1]];
    spellings.extend(COMMANDS.iter().map(|meta| meta.name.as_bytes().to_vec()));
    for name in FIXTURES.iter().map(|row| row.name).chain(rows().map(|row| row.name)) {
        assert!(crate::lookup(name.as_bytes()).is_none(), "{name} is in both tables");
        let name = name.as_bytes();
        spellings.extend([name.to_vec(), name.to_ascii_lowercase(), mixed_case(name)]);
        spellings.push(name[..name.len() - 1].to_vec());
        spellings.extend([b"\0", b" ", b"X"].map(|more| [name, more].concat()));
        spellings.extend(substitutions(name));
    }
    let mut found = BTreeSet::new();
    for spelling in spellings {
        let want = FIXTURES.iter().find(|row| row.name.as_bytes().eq_ignore_ascii_case(&spelling));
        let got = INDEX.find(&spelling);
        assert_eq!(got.map(|row| row.name), want.map(|row| row.name), "{spelling:?}");
        let listed = rows().find(|row| row.name.as_bytes().eq_ignore_ascii_case(&spelling));
        // command-predicate-allow: the name index is judged against the shipped rows
        let shipped = resolve_name(&TABLE, &spelling);
        assert_eq!(shipped.map(|row| row.name), listed.map(|row| row.name), "{spelling:?}");
        found.extend(shipped.map(|row| row.name));
    }
    let every: BTreeSet<&str> = rows().map(|row| row.name).collect();
    assert_eq!(found, every, "VACUOUS: a shipped row no spelling found");
}

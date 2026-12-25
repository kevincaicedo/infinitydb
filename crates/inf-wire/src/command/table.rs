//! The command table (ADR-0143): a command that is not one of the closed
//! legacy registry is one row, and what the server does with it is read
//! from the row's forms. [`resolve_name`] finds a row on the legacy
//! [`lookup`](super::lookup)'s miss arm; [`resolve`] settles the INTERNAL
//! fence, the form and the form's arity, and is the only constructor of a
//! [`Resolved`], so a guard, a router or a handler that holds one holds a
//! form its caller may reach, at an argc it admits.
//!
//! A table command is a [`TableId`] and never a
//! [`CommandId`](super::CommandId): the old dispatch lanes cannot be handed
//! one, and no conversion exists (ADR-0143 A1.5).

#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use core::fmt;

use super::{
    Bucket, COMMANDS, CmdFlags, FixedShape, MAX_NAME_LEN, ReplyClass, bucket_of, fold_for_hash,
    pack_folded,
};
use crate::limits::{ECHO_BYTES_MAX, SUB_NAME_LEN_MAX, SUB_ROWS_MAX};
use crate::writer::RespWriter;

#[cfg(any(test, fuzzing))]
pub mod model;
#[cfg(doctest)]
mod refusals;
#[cfg(test)]
#[path = "table_tests.rs"]
mod table_tests;

/// A command of the table, by its row.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum TableId {
    /// `INF.IDX`: index declaration and catalog.
    InfIdx,
    /// `INF.QL`: a query statement.
    InfQl,
    /// No value: its field is uninhabited, so a `match` by value omits it and
    /// one by reference names it as `Uncastable(n) => match *n {}`. It makes
    /// an `as` cast of the enum a compile error, so no code turns a command
    /// into a number of its own to index a list by (ADR-0143 A1.4).
    #[doc(hidden)]
    Uncastable(core::convert::Infallible),
}

/// A form of the table: one value for each, a plain form and a base
/// included, and no form shares one ([`check_rows`]). The lanes match on it,
/// so a form with no handler does not build (ADR-0143 A2.3).
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum SubId {
    /// `INF.IDX CREATE`
    IdxCreate,
    /// `INF.IDX DROP`
    IdxDrop,
    /// `INF.IDX LIST`
    IdxList,
    /// `INF.IDX REBUILD`
    IdxRebuild,
    /// `INF.QL <statement>`
    Ql,
    /// `INF.QL EXPLAIN <statement>`
    QlExplain,
    #[cfg(test)]
    Test0,
    #[cfg(test)]
    Test1,
    #[cfg(test)]
    Test2,
    #[cfg(test)]
    Test3,
    #[cfg(test)]
    Test4,
    #[cfg(test)]
    Test5,
    #[cfg(test)]
    Test6,
    #[cfg(test)]
    Test7,
    #[cfg(test)]
    Test8,
    #[cfg(test)]
    Test9,
    #[cfg(test)]
    Test10,
    /// No value, as [`TableId::Uncastable`]: no `as` cast of a form builds.
    #[doc(hidden)]
    Uncastable(core::convert::Infallible),
}

impl SubId {
    /// The form's slot in [`check_rows`]'s table of the forms seen: a
    /// `match`, since the enum refuses an `as` cast. Private, so the slot is
    /// no index any other code can key a list by.
    const fn slot(self) -> usize {
        match self {
            SubId::IdxCreate => 0,
            SubId::IdxDrop => 1,
            SubId::IdxList => 2,
            SubId::IdxRebuild => 3,
            SubId::Ql => 4,
            SubId::QlExplain => 5,
            #[cfg(test)]
            SubId::Test0 => 6,
            #[cfg(test)]
            SubId::Test1 => 7,
            #[cfg(test)]
            SubId::Test2 => 8,
            #[cfg(test)]
            SubId::Test3 => 9,
            #[cfg(test)]
            SubId::Test4 => 10,
            #[cfg(test)]
            SubId::Test5 => 11,
            #[cfg(test)]
            SubId::Test6 => 12,
            #[cfg(test)]
            SubId::Test7 => 13,
            #[cfg(test)]
            SubId::Test8 => 14,
            #[cfg(test)]
            SubId::Test9 => 15,
            #[cfg(test)]
            SubId::Test10 => 16,
        }
    }
}

/// One row of the command table.
#[derive(Debug)]
pub struct CommandRow {
    pub id: TableId,
    /// Upper case, at most 16 bytes, and no legacy command's.
    pub name: &'static str,
    /// [`CmdFlags::INTERNAL`] or [`CmdFlags::NONE`]: the fence is the row's
    /// and has this one carrier (ADR-0143 A2.1).
    pub row_flags: CmdFlags,
    pub forms: Forms,
}

/// What a command is at one shape of its argv. A column enters with its
/// first reader, and then every form states its value.
#[derive(Debug)]
pub struct Form {
    pub sub: SubId,
    /// Redis convention: positive = exact argv length (the command name
    /// included); negative = at least `|arity|`.
    pub arity: i8,
    /// `LOADING`, `DENYOOM`, `ADMIN` and `FAST`: `INTERNAL` is the row's,
    /// and `READONLY`, `WRITE` and `STREAMED` are no form's
    /// ([`Forms::check`]). The
    /// origin's guards read `LOADING` (ADR-0143 A1.2).
    pub flags: CmdFlags,
    /// Read by the origin's guards, for a connection whose required default
    /// namespace is unavailable.
    pub unavailable: WhenUnavailable,
    /// Read by the origin's guards, for a RESP2 connection in subscriber mode.
    pub subscriber: InSubscriberMode,
    /// Where the form runs once the origin's guards pass.
    pub fan: Fan,
    /// What the form answers (ADR-0143 A1.2).
    pub reply: ReplyClass,
}

/// Whether a form runs for a connection whose required default namespace
/// cannot be resolved.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum WhenUnavailable {
    Refused,
    Allowed,
}

/// Whether a form runs for a RESP2 connection that holds a subscription.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum InSubscriberMode {
    Refused,
    Allowed,
}

/// Where a form runs once the origin's guards pass. A placement enters with
/// the first row that takes it (ADR-0143 D1, A1.2).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Fan {
    /// On the connection's cell, which owns what the form reads.
    Local,
    /// The compiled access step decides point or every cell (ADR-0143 D1):
    /// the table says that it is decided there, so dispatch has no special
    /// case. No statement is placed before it compiles, so the form runs on
    /// the connection's cell, its guards checked as `Local`'s, and its
    /// handler sends its legs.
    ByStatement,
}

/// A form `argv[1]` names.
#[derive(Debug)]
pub struct SubRow {
    /// Of `[A-Z0-9-]`, at most [`SUB_NAME_LEN_MAX`] bytes.
    pub name: &'static str,
    pub form: Form,
}

/// The forms a row declares. A row without a base has no `Form` of its own,
/// so nothing can fall back to one nobody declared (ADR-0143 A2.1).
#[derive(Debug)]
pub enum Forms {
    /// No sub-row: `argv[1]` is an argument.
    Plain(Form),
    /// Sub-rows alone.
    Subs { subs: &'static [SubRow] },
    /// The base where `argv[1]` names no sub-row or is absent.
    SubsOrOther { base: Form, subs: &'static [SubRow] },
}

impl Forms {
    /// Refuses, at compile time, a declaration whose forms cannot each be
    /// reached, named and printed (ADR-0143 A2.1).
    pub const fn check(&self) {
        match self {
            Forms::Plain(form) => check_flags(form),
            Forms::Subs { subs } => check_subs(subs),
            Forms::SubsOrOther { base, subs } => {
                check_flags(base);
                check_subs(subs);
                assert!(arity_admits(base.arity, 2), "a base for any other word refuses argc 2");
                check_printed(base.arity, subs);
            }
        }
    }
}

/// The Redis arity convention, for a form: an arity of 0 or more admits that
/// argc alone, a negative one its magnitude and every argc above it. The
/// legacy registry's `arity_ok` keeps its own body, so no legacy caller's
/// code moves with the table (ADR-0143 A1.5).
#[inline(always)]
const fn arity_admits(arity: i8, argc: usize) -> bool {
    let least = arity.unsigned_abs() as usize;
    if arity >= 0 { argc == least } else { argc >= least }
}

/// A form's flags: the fence is the row's alone, a write class is no flag of
/// a form (ADR-0143 A2.1), and no form streams by the legacy rows' bit.
const fn check_flags(form: &Form) {
    let class = CmdFlags::READONLY.union(CmdFlags::WRITE);
    let refused = CmdFlags::INTERNAL.union(class).union(CmdFlags::STREAMED);
    assert!(
        form.flags.0 & refused.0 == 0,
        "a form's flags hold INTERNAL, READONLY, WRITE or STREAMED"
    );
}

/// The refusals of a sub-row list: its count, each name, flags and arity.
const fn check_subs(subs: &[SubRow]) {
    assert!(!subs.is_empty(), "a row with sub-rows declares none");
    assert!(subs.len() <= SUB_ROWS_MAX, "a row declares more than SUB_ROWS_MAX sub-rows");
    let mut rest = subs;
    while let [sub, tail @ ..] = rest {
        check_sub_name(sub.name.as_bytes());
        check_flags(&sub.form);
        let exact = sub.form.arity >= 0;
        assert!(!exact || sub.form.arity >= 2, "a sub-row admits no argc that names it");
        let mut others = tail;
        while let [other, more @ ..] = others {
            let same = sub.name.as_bytes().eq_ignore_ascii_case(other.name.as_bytes());
            assert!(!same, "two sub-rows of one row share a name");
            others = more;
        }
        rest = tail;
    }
}

const fn check_sub_name(name: &[u8]) {
    assert!(!name.is_empty(), "a sub-row's name is empty");
    assert!(name.len() <= SUB_NAME_LEN_MAX, "a sub-row's name exceeds SUB_NAME_LEN_MAX");
    let mut rest = name;
    while let [byte, tail @ ..] = rest {
        let of_set = byte.is_ascii_uppercase() || byte.is_ascii_digit() || *byte == b'-';
        assert!(of_set, "a sub-row's name holds a byte outside [A-Z0-9-]");
        rest = tail;
    }
}

/// Refuses a printed arity that refuses an argc some sub-row admits: a
/// client that checks argc against it would refuse what the server runs.
const fn check_printed(printed: i8, subs: &[SubRow]) {
    let mut rest = subs;
    while let [sub, tail @ ..] = rest {
        let least = sub.form.arity.unsigned_abs();
        let least = if least < 2 { 2 } else { least as usize };
        let open = sub.form.arity < 0;
        assert!(
            arity_admits(printed, least) && (!open || printed < 0),
            "a printed arity refuses an argc a sub-row admits"
        );
        rest = tail;
    }
}

/// Refuses, at compile time, a table no name or form of which is its own:
/// beside each row's [`Forms::check`], a `row_flags` bit that is not
/// `INTERNAL`, a [`SubId`] in two forms (ADR-0143 A2.1), and a name that is
/// empty, too long, a legacy command's or another row's (A1.5).
pub const fn check_rows(rows: &[CommandRow]) {
    let mut seen = [false; 256];
    let mut rest = rows;
    while let [row, tail @ ..] = rest {
        check_row_name(row.name.as_bytes(), tail);
        assert!(row.row_flags.0 & !CmdFlags::INTERNAL.0 == 0, "a row flag is not INTERNAL");
        row.forms.check();
        match &row.forms {
            Forms::Plain(form) => mark(&mut seen, form),
            Forms::Subs { subs } => mark_subs(&mut seen, subs),
            Forms::SubsOrOther { base, subs } => {
                mark(&mut seen, base);
                mark_subs(&mut seen, subs);
            }
        }
        rest = tail;
    }
}

const fn check_row_name(name: &[u8], later: &[CommandRow]) {
    assert!(!name.is_empty(), "a table name is empty");
    assert!(name.len() <= MAX_NAME_LEN, "a table name exceeds MAX_NAME_LEN");
    let mut legacy: &[super::CommandMeta] = &COMMANDS;
    while let [meta, tail @ ..] = legacy {
        let same = meta.name.as_bytes().eq_ignore_ascii_case(name);
        assert!(!same, "a table name is a legacy command's");
        legacy = tail;
    }
    let mut rows = later;
    while let [row, tail @ ..] = rows {
        let same = row.name.as_bytes().eq_ignore_ascii_case(name);
        assert!(!same, "two table rows share a name");
        rows = tail;
    }
}

const fn mark_subs(seen: &mut [bool; 256], subs: &[SubRow]) {
    let mut rest = subs;
    while let [sub, tail @ ..] = rest {
        mark(seen, &sub.form);
        rest = tail;
    }
}

const fn mark(seen: &mut [bool; 256], form: &Form) {
    let slot = &mut seen[form.sub.slot()];
    assert!(!*slot, "two forms share a SubId");
    *slot = true;
}

// ---- The name ---------------------------------------------------------------

/// A perfect hash from a table name to its row, built at compile time over
/// the legacy table's hash words and verify. Two names in one bucket fail
/// the build: raise `BUCKETS`, or search the multipliers again.
#[derive(Debug)]
pub struct RowIndex<const BUCKETS: usize> {
    buckets: [Bucket<CommandRow>; BUCKETS],
}

impl<const BUCKETS: usize> RowIndex<BUCKETS> {
    const BITS: u32 = {
        assert!(BUCKETS.is_power_of_two(), "a bucket count is a power of two");
        assert!(BUCKETS > 1, "a hash of no bits probes no bucket");
        BUCKETS.trailing_zeros()
    };

    /// The index of `rows`, which [`check_rows`] admits first: `resolve`
    /// folds only a name's letters, so it reads no row the check refused.
    #[must_use]
    pub const fn build(rows: &'static [CommandRow]) -> RowIndex<BUCKETS> {
        check_rows(rows);
        Self::index(rows)
    }

    /// [`build`](Self::build) over a test's fixture table, whose rows reuse
    /// a form across rows (a shape each, over few `SubId`s): each row passes
    /// [`check_rows`] alone. No shipped build holds this constructor.
    #[cfg(any(test, fuzzing))]
    #[must_use]
    pub const fn build_fixture(rows: &'static [CommandRow]) -> RowIndex<BUCKETS> {
        let mut rest = rows;
        while let [row, tail @ ..] = rest {
            check_rows(core::slice::from_ref(row));
            rest = tail;
        }
        Self::index(rows)
    }

    const fn index(rows: &'static [CommandRow]) -> RowIndex<BUCKETS> {
        let mut buckets = [const { Bucket::EMPTY }; BUCKETS];
        let mut rest = rows;
        while let [row, tail @ ..] = rest {
            let name = row.name.as_bytes();
            let bucket = bucket_of(pack_folded(name), Self::BITS);
            assert!(buckets[bucket].row.is_none(), "two table names share a bucket");
            buckets[bucket] = Bucket::of(name, row);
            rest = tail;
        }
        RowIndex { buckets }
    }

    /// The row whose name equals `name` under ASCII case folding of letters.
    /// Private to the table's module in a shipped build: all other code
    /// reaches a table name through [`resolve_name`] alone, whose calls the
    /// command-predicate gate holds to the fork's two sites (ADR-0143 A1.4).
    /// A test or a fuzz target judges its own fixture index with it.
    #[cfg(not(any(test, fuzzing)))]
    #[inline]
    #[must_use]
    fn find(&self, name: &[u8]) -> Option<&'static CommandRow> {
        self.probe(name)
    }

    /// The row whose name equals `name`, as the shipped build's `find`.
    #[cfg(any(test, fuzzing))]
    #[inline]
    #[must_use]
    pub fn find(&self, name: &[u8]) -> Option<&'static CommandRow> {
        self.probe(name)
    }

    #[inline(always)]
    fn probe(&self, name: &[u8]) -> Option<&'static CommandRow> {
        let len = name.len();
        if len == 0 || len > MAX_NAME_LEN {
            return None;
        }
        let raw = load_raw(name);
        self.buckets[bucket_of(fold_for_hash(raw, len), Self::BITS)].resolve(raw, len)
    }
}

/// [`pack_raw`](super::pack_raw) of an input of 1 to `MAX_NAME_LEN` bytes,
/// at run time: the legacy `lookup`'s load, which keeps its own body so no
/// legacy caller's code moves with the table (ADR-0143 A1.5).
#[inline(always)]
fn load_raw(name: &[u8]) -> [u64; 2] {
    let mut padded = [0u8; 16];
    // Fixed-length arms: each lowers to plain register loads. A
    // runtime-length `copy_from_slice` lowered to a memcpy call that
    // dominated the whole probe (measured on Raptor Lake, see the wire
    // bench artifact).
    match name.len() {
        1 => padded[..1].copy_from_slice(name),
        2 => padded[..2].copy_from_slice(name),
        3 => padded[..3].copy_from_slice(name),
        4 => padded[..4].copy_from_slice(name),
        5 => padded[..5].copy_from_slice(name),
        6 => padded[..6].copy_from_slice(name),
        7 => padded[..7].copy_from_slice(name),
        8 => padded[..8].copy_from_slice(name),
        9 => padded[..9].copy_from_slice(name),
        10 => padded[..10].copy_from_slice(name),
        11 => padded[..11].copy_from_slice(name),
        12 => padded[..12].copy_from_slice(name),
        13 => padded[..13].copy_from_slice(name),
        14 => padded[..14].copy_from_slice(name),
        15 => padded[..15].copy_from_slice(name),
        _ => padded.copy_from_slice(name),
    }
    [
        u64::from_le_bytes(padded[..8].try_into().expect("8 bytes")),
        u64::from_le_bytes(padded[8..].try_into().expect("8 bytes")),
    ]
}

/// One `INF.IDX` form, run on the connection's cell, the program's origin:
/// no flags, whatever the connection's namespace, and not in RESP2's
/// subscriber mode.
const fn idx_form(sub: SubId, arity: i8, reply: ReplyClass) -> Form {
    Form {
        sub,
        arity,
        flags: CmdFlags::NONE,
        unavailable: WhenUnavailable::Allowed,
        subscriber: InSubscriberMode::Refused,
        fan: Fan::Local,
        reply,
    }
}

/// `+OK`: what a declaration answers once it is durable.
const DECLARED: ReplyClass = ReplyClass::Fixed(FixedShape::Status);

/// `INF.IDX`'s forms (ADR-0143 A2.1): `CREATE <name> ON <ns> PATH <path>
/// TYPE <type>`, `DROP <name> ON <ns>`, `LIST` and `REBUILD <name> ON <ns>`.
const IDX_SUBS: [SubRow; 4] = [
    SubRow { name: "CREATE", form: idx_form(SubId::IdxCreate, 9, DECLARED) },
    SubRow { name: "DROP", form: idx_form(SubId::IdxDrop, 5, DECLARED) },
    SubRow { name: "LIST", form: idx_form(SubId::IdxList, 2, ReplyClass::Generated) },
    SubRow { name: "REBUILD", form: idx_form(SubId::IdxRebuild, 5, DECLARED) },
];

/// `INF.IDX`: index declaration and catalog, a row of sub-rows alone.
const INF_IDX: CommandRow = CommandRow {
    id: TableId::InfIdx,
    name: "INF.IDX",
    row_flags: CmdFlags::NONE,
    forms: Forms::Subs { subs: &IDX_SUBS },
};

/// One table row as `COMMAND` lists it.
#[derive(Copy, Clone, Debug)]
pub struct ListedRow {
    pub name: &'static str,
    /// A plain form's or a base's own; a row of sub-rows alone at least its
    /// name and one word, −2 (ADR-0143 A2.1's `Listed`).
    pub arity: i8,
    /// What its plain form or its base answers; none of a row of sub-rows
    /// alone.
    pub reply: Option<ReplyClass>,
    /// Its sub-rows, each with what it answers.
    pub subs: &'static [SubRow],
}

/// What [`rows`] lists the table's rows through.
pub type ListedRows =
    core::iter::Map<core::slice::Iter<'static, CommandRow>, fn(&'static CommandRow) -> ListedRow>;

/// The shipped table's rows, in their order, as `COMMAND` lists them
/// (ADR-0143 A2.5's `rows()`): `matrixgen` declares each, as it does the
/// registry's commands.
pub fn rows() -> ListedRows {
    let listed: fn(&'static CommandRow) -> ListedRow = |row| {
        let (arity, reply, subs) = match &row.forms {
            Forms::Plain(form) => (form.arity, Some(form.reply), &[][..]),
            Forms::SubsOrOther { base, subs } => (base.arity, Some(base.reply), *subs),
            Forms::Subs { subs } => (-2, None, *subs),
        };
        ListedRow { name: row.name, arity, reply, subs }
    };
    ROWS.iter().map(listed)
}

/// `INF.QL EXPLAIN '<statement>'` (ADR-0143 A2.4): the statement compiled as
/// the base form compiles it, and its program's text answered; nothing runs,
/// so it fans nothing. Any other `argv[1]` is the base form's statement, so a
/// misspelt `EXPLAIN` reaches the compiler and is its typed refusal.
const QL_SUBS: [SubRow; 1] = [SubRow {
    name: "EXPLAIN",
    form: Form {
        sub: SubId::QlExplain,
        arity: 3,
        flags: CmdFlags::NONE,
        unavailable: WhenUnavailable::Refused,
        subscriber: InSubscriberMode::Refused,
        fan: Fan::Local,
        reply: ReplyClass::Generated,
    },
}];

/// `INF.QL '<statement>' [cursor]` (ADR-0143 A2): one statement of the
/// PartiQL subset, answered as one page, run on the connection's cell, the
/// statement's coordinator. The namespace read is the statement's `FROM`;
/// a connection whose own namespace is unavailable, or in RESP2's
/// subscriber mode, takes the guard's line. The base form of a row whose
/// one sub-row is `EXPLAIN`.
const INF_QL: CommandRow = CommandRow {
    id: TableId::InfQl,
    name: "INF.QL",
    row_flags: CmdFlags::NONE,
    forms: Forms::SubsOrOther {
        base: Form {
            sub: SubId::Ql,
            arity: -2,
            flags: CmdFlags::NONE,
            unavailable: WhenUnavailable::Refused,
            subscriber: InSubscriberMode::Refused,
            fan: Fan::ByStatement,
            reply: ReplyClass::Page,
        },
        subs: &QL_SUBS,
    },
};

/// The table. A bench's liveness leg sends `INF.QL`, the one row every
/// build holds that changes nothing. Canary: `inf_canary_bench_fixture_dropped`
/// builds the table without it, so that leg answers unknown command.
#[cfg(not(inf_canary_bench_fixture_dropped))]
static ROWS: [CommandRow; 2] = [INF_IDX, INF_QL];

#[cfg(inf_canary_bench_fixture_dropped)]
static ROWS: [CommandRow; 1] = [INF_IDX];

/// Buckets of the table's index: raised, like the legacy table's, when a
/// new name collides.
const ROW_BUCKETS: usize = 16;

/// The index a server resolves table names with: the shipped [`TABLE`], or
/// a test's fixture rows, built with [`RowIndex::build`], which
/// [`check_rows`] admits first.
pub type TableIndex = RowIndex<ROW_BUCKETS>;

/// The shipped table's index.
pub static TABLE: TableIndex = RowIndex::build(&ROWS);

/// The row of `index` named `name`, for a name the legacy `lookup` missed.
#[inline]
#[must_use]
pub fn resolve_name(index: &TableIndex, name: &[u8]) -> Option<&'static CommandRow> {
    index.find(name)
}

// ---- The form ---------------------------------------------------------------

/// Who composed the argv (ADR-0115 D2, D3): a connection, or a plane
/// program, whose fabric frames carry the program mark.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Origin {
    Client,
    Program,
}

/// A form its caller may reach, at an argc the form admits.
#[derive(Copy, Clone, Debug)]
pub struct Resolved {
    id: TableId,
    name: FormName,
    form: &'static Form,
}

impl Resolved {
    #[inline]
    #[must_use]
    pub fn id(&self) -> TableId {
        self.id
    }

    /// The columns every guard, router and handler reads.
    #[inline]
    #[must_use]
    pub fn form(&self) -> &'static Form {
        self.form
    }

    /// The name a refusal prints.
    #[inline]
    #[must_use]
    pub fn name(&self) -> FormName {
        self.name
    }
}

/// A form's name as a refusal prints it, from the table and never from
/// argv: `inf.idx`, `inf.idx|create` (ADR-0143 A2.2).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct FormName {
    row: &'static str,
    sub: Option<&'static str>,
}

impl fmt::Display for FormName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.row.to_ascii_lowercase())?;
        let Some(sub) = self.sub else { return Ok(()) };
        write!(f, "|{}", sub.to_ascii_lowercase())
    }
}

/// The client's word in an unknown-subcommand reply: its first
/// [`ECHO_BYTES_MAX`] bytes, cut at the first NUL, as Redis cuts them. The
/// one value of a refusal that holds a byte of argv, and [`resolve`] alone
/// builds it (ADR-0143 A2.2).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct Echo<'a> {
    word: &'a [u8],
}

impl<'a> Echo<'a> {
    fn of(word: &'a [u8]) -> Echo<'a> {
        let head = word.get(..ECHO_BYTES_MAX).unwrap_or(word);
        Echo { word: head.split(|&byte| byte == 0).next().unwrap_or(head) }
    }
}

/// A refusal a table row writes itself.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum TypedError<'a> {
    /// `argv[1]` names no sub-row of a row with no base for it.
    UnknownSubcommand { row: &'static str, word: Echo<'a> },
    /// The form does not admit the argc, or the row has no form without a
    /// sub-row's name.
    Arity(FormName),
    /// The node is loading its data, and the form does not run then.
    Loading,
    /// The connection's required default namespace cannot be resolved, and
    /// the form does not run without it.
    Unavailable,
    /// A RESP2 connection holds a subscription, and the form does not run
    /// in subscriber mode.
    Subscriber(FormName),
    /// The connection's namespace is gone at the cell that runs the form.
    Dropped,
}

impl TypedError<'_> {
    /// Writes the refusal's reply, each in the legacy lanes' text but for
    /// the name, which is the form's and never argv's. The echo goes out
    /// raw: the writer makes each CR and LF of an error line a space
    /// (ADR-0097 D2).
    pub fn write(&self, w: &mut RespWriter<'_>) {
        let text = match self {
            TypedError::UnknownSubcommand { row, word } => {
                [b"ERR unknown subcommand '", word.word, b"'. Try ", row.as_bytes(), b" HELP."]
                    .concat()
            }
            TypedError::Arity(name) => {
                format!("ERR wrong number of arguments for '{name}' command").into_bytes()
            }
            TypedError::Loading => b"LOADING Redis is loading the dataset in memory".to_vec(),
            TypedError::Unavailable => {
                b"ERR configured default namespace is unavailable; use SELECT or INF.NS USE"
                    .to_vec()
            }
            TypedError::Subscriber(name) => format!(
                "ERR Can't execute '{name}': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / \
                 QUIT / RESET are allowed in this context"
            )
            .into_bytes(),
            TypedError::Dropped => {
                b"ERR the selected namespace was dropped (INF.NS USE again)".to_vec()
            }
        };
        w.error_bytes(&text);
    }
}

/// Why argv is no [`Resolved`].
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ResolveError<'a> {
    /// The name is unknown to this origin: the caller answers the reply of
    /// a name no table holds (ADR-0115 D1).
    UnknownCommand,
    /// The row's own refusal.
    Refused(TypedError<'a>),
}

/// The form `argv` asks of `row`, or the refusal that answers it. The
/// INTERNAL fence, then the form, then the form's arity: no guard runs on
/// an argv this refuses, and arity never chooses the form (ADR-0143 A2.2).
/// Total over `argv`: an empty one is one with no `argv[1]`.
pub fn resolve<'a>(
    row: &'static CommandRow,
    argv: &[&'a [u8]],
    origin: Origin,
) -> Result<Resolved, ResolveError<'a>> {
    // An INTERNAL row is unknown to every client (ADR-0115 D1).
    let fenced = match origin {
        Origin::Client => row.row_flags.contains(CmdFlags::INTERNAL),
        Origin::Program => false,
    };
    if fenced && !cfg!(inf_canary_base_fence_after_form) {
        return Err(ResolveError::UnknownCommand);
    }
    let named = |subs| argv.get(1).and_then(|word| find_sub(subs, word));
    let (sub, form) = match &row.forms {
        Forms::Plain(form) => (None, form),
        Forms::Subs { subs } => match (argv.get(1), named(subs)) {
            (None, _) => return Err(arity_refusal(row, None)),
            (Some(word), None) => return Err(unknown_sub(row, word)),
            (Some(_), Some(sub)) => (Some(sub), &sub.form),
        },
        Forms::SubsOrOther { base, subs } => match named(subs) {
            Some(sub)
                if cfg!(inf_canary_base_on_sub_arity)
                    && !arity_admits(sub.form.arity, argv.len()) =>
            {
                (None, base)
            }
            Some(sub) => (Some(sub), &sub.form),
            None => match argv.get(1) {
                Some(word) if cfg!(inf_canary_base_other_refused) => {
                    return Err(unknown_sub(row, word));
                }
                Some(_) | None => (None, base),
            },
        },
    };
    // Reached fenced only under the canary that judges the fence late.
    if fenced {
        return Err(ResolveError::UnknownCommand);
    }
    if !arity_admits(form.arity, argv.len()) {
        return Err(arity_refusal(row, sub));
    }
    Ok(Resolved { id: row.id, name: form_name(row, sub), form })
}

/// The sub-row `word` names: the name's length, then its bytes with the
/// case of ASCII letters ignored, as `lookup` compares a command's. The
/// length is compared first, so no byte of a longer word is read.
fn find_sub(subs: &'static [SubRow], word: &[u8]) -> Option<&'static SubRow> {
    subs.iter().find(|sub| {
        let name = sub.name.as_bytes();
        let sized = if cfg!(inf_canary_base_prefix_names) {
            word.len() >= name.len()
        } else {
            word.len() == name.len()
        };
        sized && same_letters(word, name)
    })
}

/// `name` is upper case ([`Forms::check`]), so the word alone folds.
fn same_letters(word: &[u8], name: &[u8]) -> bool {
    let compared = match name {
        [head @ .., _] if cfg!(inf_canary_base_last_byte_ignored) => head,
        _ => name,
    };
    word.iter().zip(compared).all(|(&byte, &letter)| {
        if cfg!(inf_canary_base_fold_bit5) {
            byte & 0xDF == letter & 0xDF
        } else {
            byte.to_ascii_uppercase() == letter
        }
    })
}

const fn form_name(row: &CommandRow, sub: Option<&SubRow>) -> FormName {
    FormName {
        row: row.name,
        sub: match sub {
            Some(sub) => Some(sub.name),
            None => None,
        },
    }
}

#[cold]
fn arity_refusal<'a>(row: &CommandRow, sub: Option<&SubRow>) -> ResolveError<'a> {
    ResolveError::Refused(TypedError::Arity(form_name(row, sub)))
}

#[cold]
fn unknown_sub<'a>(row: &CommandRow, word: &'a [u8]) -> ResolveError<'a> {
    let word = Echo::of(word);
    ResolveError::Refused(TypedError::UnknownSubcommand { row: row.name, word })
}

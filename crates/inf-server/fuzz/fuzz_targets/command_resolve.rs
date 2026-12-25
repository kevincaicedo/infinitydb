//! `resolve` on arbitrary argv, against the literal model its own product
//! test judges by: total, and each answer (the form whole, or the whole
//! reply) is the model's (ADR-0143 A2.5). The name index is judged on the
//! same bytes by the standard library's case-insensitive equality: the
//! fixture's against its model, the shipped table's against the rows the
//! table lists, so a row the table gains or loses moves the expected answer.
//! `command_surface` drives `execute_slices`, which never reaches either.
#![no_main]

use inf_wire::table_model::{Row, Shape, Want, answer};
use inf_wire::{
    CmdFlags, CommandRow, Fan, Form, Forms, InSubscriberMode, Origin, Protocol, ReplyStream,
    ReplyClass, ResolveError, RespWriter, RowIndex, SubId, SubRow, TABLE, TableId,
    WhenUnavailable, lookup, resolve, resolve_name, rows,
};
use libfuzzer_sys::fuzz_target;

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

static INDEX_SUBS: [SubRow; 4] = [
    sub("CREATE", SubId::IdxCreate, -3),
    sub("DROP", SubId::IdxDrop, 3),
    sub("LIST", SubId::IdxList, 2),
    sub("RE-BUILD-9", SubId::IdxRebuild, 3),
];

static QUERY_SUBS: [SubRow; 2] =
    [sub("EXPLAIN", SubId::IdxCreate, 3), sub("A-B9", SubId::IdxDrop, 2)];

const QL: Form = form(SubId::Ql, -2);

static ROWS: [CommandRow; 6] = [
    row("F.PLAIN", CmdFlags::NONE, Forms::Plain(QL)),
    row("F.SUBS", CmdFlags::NONE, Forms::Subs { subs: &INDEX_SUBS }),
    row("F.OTHER", CmdFlags::NONE, Forms::SubsOrOther { base: QL, subs: &QUERY_SUBS }),
    row("F.PLAIN.I", CmdFlags::INTERNAL, Forms::Plain(QL)),
    row("F.SUBS.I", CmdFlags::INTERNAL, Forms::Subs { subs: &INDEX_SUBS }),
    row("F.OTHER.I", CmdFlags::INTERNAL, Forms::SubsOrOther { base: QL, subs: &QUERY_SUBS }),
];

static INDEX: RowIndex<128> = RowIndex::build_fixture(&ROWS);

const INDEX_MODEL: &[(&str, i8, SubId)] = &[
    ("CREATE", -3, SubId::IdxCreate),
    ("DROP", 3, SubId::IdxDrop),
    ("LIST", 2, SubId::IdxList),
    ("RE-BUILD-9", 3, SubId::IdxRebuild),
];

const QUERY_MODEL: &[(&str, i8, SubId)] =
    &[("EXPLAIN", 3, SubId::IdxCreate), ("A-B9", 2, SubId::IdxDrop)];

const fn model_row(
    name: &'static str,
    internal: bool,
    shape: Shape,
    own: Option<(i8, SubId)>,
    subs: &'static [(&'static str, i8, SubId)],
) -> Row<SubId> {
    Row { name, internal, shape, own, subs }
}

static MODEL: [Row<SubId>; 6] = [
    model_row("F.PLAIN", false, Shape::Plain, Some((-2, SubId::Ql)), &[]),
    model_row("F.SUBS", false, Shape::Subs, None, INDEX_MODEL),
    model_row("F.OTHER", false, Shape::SubsOrOther, Some((-2, SubId::Ql)), QUERY_MODEL),
    model_row("F.PLAIN.I", true, Shape::Plain, Some((-2, SubId::Ql)), &[]),
    model_row("F.SUBS.I", true, Shape::Subs, None, INDEX_MODEL),
    model_row("F.OTHER.I", true, Shape::SubsOrOther, Some((-2, SubId::Ql)), QUERY_MODEL),
];

/// A word that starts as one of the row's sub-names and takes `edits`, each
/// two bytes: a position and the byte put there, or past the end the byte
/// pushed. No edit is the name itself.
fn edited(model: &Row<SubId>, pick: u8, edits: &[u8]) -> Vec<u8> {
    let names = model.subs.len().max(1);
    let name = model.subs.get(usize::from(pick) % names).map_or("", |(name, ..)| name);
    let mut word = name.as_bytes().to_vec();
    for edit in edits.chunks_exact(2).take(4) {
        match word.get_mut(usize::from(edit[0])) {
            Some(byte) => *byte = edit[1],
            None => word.push(edit[1]),
        }
    }
    word
}

fuzz_target!(|data: &[u8]| {
    let [pick, how, argc_lo, argc_hi, rest @ ..] = data else { return };
    let index = usize::from(*pick) % ROWS.len();
    let (row, model) = (&ROWS[index], &MODEL[index]);
    let client = how & 1 == 0;
    // The word is the rest of the input, or a sub-name that takes it as edits.
    let word = if how & 2 == 0 { rest.to_vec() } else { edited(model, how >> 2, rest) };
    let argc = usize::from(u16::from_le_bytes([*argc_lo, *argc_hi]) % 1100);
    let mut argv: Vec<&[u8]> = vec![b"x"; argc];
    if let Some(slot) = argv.get_mut(1) {
        *slot = &word;
    }

    let (cell, want) = answer(model, client, argc, argv.get(1).copied());
    let origin = if client { Origin::Client } else { Origin::Program };
    // command-predicate-allow: the fuzz target drives resolve against its model
    match (resolve(row, &argv, origin), &want) {
        (Ok(got), Want::Form { name, id, arity }) => {
            assert_eq!(got.name().to_string(), *name, "{cell:?}");
            assert_eq!((got.form().sub, got.form().arity), (*id, *arity), "{cell:?}");
            assert_eq!(got.id(), TableId::InfQl, "{cell:?}");
        }
        (Err(ResolveError::UnknownCommand), Want::UnknownCommand) => {}
        (Err(ResolveError::Refused(refusal)), Want::Reply(reply)) => {
            let mut stream = ReplyStream::new(Vec::new());
            refusal.write(&mut RespWriter::new(stream.open(), Protocol::Resp2));
            assert_eq!(stream.as_bytes(), reply, "{cell:?}");
        }
        (got, want) => panic!("{cell:?}: {got:?}, the model's {want:?}"),
    }

    let named = MODEL.iter().find(|row| row.name.as_bytes().eq_ignore_ascii_case(&word));
    assert_eq!(INDEX.find(&word).map(|row| row.name), named.map(|row| row.name));
    let listed = rows().find(|row| row.name.as_bytes().eq_ignore_ascii_case(&word));
    // command-predicate-allow: the name index is fuzzed against the shipped rows
    let shipped = resolve_name(&TABLE, &word);
    assert_eq!(shipped.map(|row| row.name), listed.map(|row| row.name), "the shipped index");
    let legacy = lookup(&word).is_some();
    assert!(named.is_none() || !legacy, "a fixture name resolves in one table");
    assert!(shipped.is_none() || !legacy, "a shipped name resolves in one table");
});

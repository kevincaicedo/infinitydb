//! What a table row answers, as a literal model (ADR-0143 A2.2): a list of
//! each row's fence, shape, names and arities, scanned with the standard
//! library. It names no type of the table, so it shares no code with what
//! it judges. The `command_resolve` fuzz target judges by it too.

#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Shape {
    Plain,
    Subs,
    SubsOrOther,
}

/// A row: its own form's arity and id where its shape has one, and its
/// sub-rows' names, arities and ids.
pub struct Row<I: 'static> {
    pub name: &'static str,
    pub internal: bool,
    pub shape: Shape,
    pub own: Option<(i8, I)>,
    pub subs: &'static [(&'static str, i8, I)],
}

/// The cell of A2.2's table a case falls in, or the fence before it.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Cell {
    Fenced,
    Absent,
    Named,
    NamesNone,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Want<I> {
    UnknownCommand,
    Form { name: String, id: I, arity: i8 },
    Reply(Vec<u8>),
}

pub fn admits(arity: i8, argc: usize) -> bool {
    let least = usize::from(arity.unsigned_abs());
    if arity < 0 { argc >= least } else { argc == least }
}

pub fn form_name(row: &str, sub: Option<&str>) -> String {
    match sub {
        None => row.to_lowercase(),
        Some(sub) => format!("{}|{}", row.to_lowercase(), sub.to_lowercase()),
    }
}

fn arity_error(name: &str) -> Vec<u8> {
    format!("-ERR wrong number of arguments for '{name}' command\r\n").into_bytes()
}

fn unknown_subcommand(row: &str, word: &[u8]) -> Vec<u8> {
    let mut reply = b"-ERR unknown subcommand '".to_vec();
    for &byte in word.iter().take(128) {
        match byte {
            0 => break,
            b'\r' | b'\n' => reply.push(b' '),
            byte => reply.push(byte),
        }
    }
    reply.extend(b"'. Try ");
    reply.extend(row.as_bytes());
    reply.extend(b" HELP.\r\n");
    reply
}

/// The cell and the answer of `row` to an argv of `argc` words whose second
/// is `word`.
pub fn answer<I: Copy>(
    row: &Row<I>,
    client: bool,
    argc: usize,
    word: Option<&[u8]>,
) -> (Cell, Want<I>) {
    if row.internal && client {
        return (Cell::Fenced, Want::UnknownCommand);
    }
    let sub = word.and_then(|word| {
        row.subs.iter().find(|(name, ..)| name.as_bytes().eq_ignore_ascii_case(word))
    });
    let cell = match (word, sub) {
        (None, _) => Cell::Absent,
        (Some(_), Some(_)) => Cell::Named,
        (Some(_), None) => Cell::NamesNone,
    };
    let form = |sub: Option<&str>, arity: i8, id: I| {
        let name = form_name(row.name, sub);
        if admits(arity, argc) {
            Want::Form { name, id, arity }
        } else {
            Want::Reply(arity_error(&name))
        }
    };
    let want = match (cell, sub, row.own, word) {
        (_, Some(&(name, arity, id)), ..) => form(Some(name), arity, id),
        (_, None, Some((arity, id)), _) => form(None, arity, id),
        (_, None, None, None) => Want::Reply(arity_error(&form_name(row.name, None))),
        (_, None, None, Some(word)) => Want::Reply(unknown_subcommand(row.name, word)),
    };
    (cell, want)
}

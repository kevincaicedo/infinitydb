//! The table lane over fixture rows on the scripted node, a table command
//! at each entry: deferred to the pump in pipeline order, behind a blocked
//! command, inside a staged batch; refused in the guards' order; unknown on
//! an `Apply`; a queue run to its end after a disconnect. Every fixture is
//! `Local`. A fixture names a shipped form, so one whose form has a handler
//! answers from it: `T.IDX LIST` is `INF.IDX LIST`'s node fold, `T.CALM`
//! `INF.IDX CREATE`'s syntax error (ADR-0143 A1.1 step 4).

#![allow(clippy::disallowed_types, reason = "test-only: std containers in test code (ADR-0163 D2)")]

use inf_foundation::time::Clock;
use inf_store::NsSpec;
use inf_wire::{
    CmdFlags, CommandRow, Fan, Form, Forms, InSubscriberMode, ReplyClass, RowIndex, SubId, SubRow,
    TableId, TableIndex, WhenUnavailable, check_rows,
};

use crate::plane::wire_rig::{Rig, frame};
use crate::plane::*;

const NS_NAME: &[u8] = b"lane";

const fn form(sub: SubId, arity: i8, flags: CmdFlags, allowed: bool) -> Form {
    let (unavailable, subscriber) = if allowed {
        (WhenUnavailable::Allowed, InSubscriberMode::Allowed)
    } else {
        (WhenUnavailable::Refused, InSubscriberMode::Refused)
    };
    let (fan, reply) = (Fan::Local, ReplyClass::Generated);
    Form { sub, arity, flags, unavailable, subscriber, fan, reply }
}

const fn row(id: TableId, name: &'static str, row_flags: CmdFlags, forms: Forms) -> CommandRow {
    CommandRow { id, name, row_flags, forms }
}

static IDX_SUBS: [SubRow; 2] = [
    SubRow { name: "LIST", form: form(SubId::IdxList, 2, CmdFlags::NONE, false) },
    SubRow { name: "DROP", form: form(SubId::IdxDrop, 3, CmdFlags::NONE, false) },
];

/// A plain form every guard refuses, a row of sub-rows, a plain form every
/// guard allows, and an `INTERNAL` row.
static FIXTURES: [CommandRow; 4] = [
    row(
        TableId::InfQl,
        "T.LANE",
        CmdFlags::NONE,
        Forms::Plain(form(SubId::Ql, -1, CmdFlags::NONE, false)),
    ),
    row(TableId::InfIdx, "T.IDX", CmdFlags::NONE, Forms::Subs { subs: &IDX_SUBS }),
    row(
        TableId::InfQl,
        "T.CALM",
        CmdFlags::NONE,
        Forms::Plain(form(SubId::IdxCreate, -1, CmdFlags::LOADING, true)),
    ),
    row(
        TableId::InfQl,
        "T.FENCED",
        CmdFlags::INTERNAL,
        Forms::Plain(form(SubId::IdxRebuild, -1, CmdFlags::NONE, false)),
    ),
];

const _: () = check_rows(&FIXTURES);

static FIXTURE_INDEX: TableIndex = RowIndex::build(&FIXTURES);

/// `T.LANE x`'s reply: `INF.QL`'s handler, its statement refused.
const LANE: &str = "-ERR expected SELECT at offset 0\r\n";

/// `T.IDX LIST`'s reply on the two-cell node with no index: one element a
/// cell, each its cell id, its empty rows and its empty reclaim queue.
const LIST_FOLD: &str = "*2\r\n\
    *3\r\n:0\r\n*0\r\n*4\r\n$7\r\nentries\r\n:0\r\n$6\r\nchunks\r\n:0\r\n\
    *3\r\n:1\r\n*0\r\n*4\r\n$7\r\nentries\r\n:0\r\n$6\r\nchunks\r\n:0\r\n";

/// `T.CALM`'s reply: `INF.IDX CREATE`'s handler reads its argv as too short.
const CALM: &str = "-ERR syntax error\r\n";

fn spec() -> NsSpec {
    NsSpec {
        id: inf_store::NsId(21),
        name: NS_NAME.to_vec(),
        mode: inf_store::NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    }
}

/// A two-cell node whose fork resolves the fixtures, the connection's
/// default namespace `default_ns` at accept.
fn node(default_ns: Option<&[u8]>) -> Rig {
    let rig = Rig::with_namespaces(2, &[spec()]);
    for cell in &rig.cells {
        cell.plane.shared.table.set(&FIXTURE_INDEX);
    }
    *rig.cells[0].plane.shared.node.conn_default_ns.borrow_mut() = default_ns.map(<[u8]>::to_vec);
    rig
}

fn frames(argvs: &[&[&[u8]]]) -> Vec<u8> {
    argvs.iter().flat_map(|argv| frame(argv)).collect()
}

/// What the cell wrote to `fd` after `bytes`, at most `rounds` later.
fn exchange(rig: &mut Rig, fd: RawFd, bytes: &[u8]) -> String {
    let before = rig.written(0, fd).len();
    rig.send(0, fd, bytes);
    rig.rounds(32);
    String::from_utf8_lossy(&rig.written(0, fd)[before..]).into_owned()
}

fn counters(rig: &Rig) -> (u64, u64) {
    let node = &rig.cells[0].plane.shared.node;
    (node.table_commands_resolved_cell.get(), node.table_handlers_run_cell.get())
}

/// Alone, between registry commands in one buffer and inside a staged
/// batch, on either pump dispatcher: each table command answers at its
/// place, from its handler, never inline (inline, the registry's unknown
/// command would answer).
#[test]
fn a_table_command_runs_on_the_pump_in_pipeline_order() {
    for (staged, fast) in [(false, false), (true, false), (false, true), (true, true)] {
        let mut rig = node(None);
        rig.cells[0].plane.shared.parse_prefetch.set(staged);
        rig.cells[0].plane.shared.deasync_dispatch.set(fast);
        let local = rig.key_on(0, "lk");
        rig.accept(0, 7);
        rig.rounds(2);
        let alone = exchange(&mut rig, 7, &frame(&[b"t.lane", b"x"]));
        assert_eq!(alone, LANE, "staged {staged} fast {fast}");
        let bytes = frames(&[
            &[b"SET", &local, b"v"],
            &[b"T.IDX", b"list"],
            &[b"GET", &local],
            &[b"T.LANE", b"x"],
            &[b"PING"],
        ]);
        let want = format!("+OK\r\n{LIST_FOLD}$1\r\nv\r\n{}+PONG\r\n", LANE);
        assert_eq!(exchange(&mut rig, 7, &bytes), want, "staged {staged} fast {fast}");
        assert_eq!(counters(&rig), (3, 3));
    }
}

/// Behind a `GET` parked on a frozen owner, a table command answers
/// nothing until the `GET` does, then in order.
#[test]
fn a_table_command_waits_behind_a_blocked_command() {
    let mut rig = node(None);
    let remote = rig.key_on(1, "rk");
    rig.accept(0, 7);
    rig.rounds(2);
    rig.freeze(1, true);
    let bytes = frames(&[&[b"GET", &remote], &[b"T.LANE", b"x"], &[b"T.CALM"]]);
    assert_eq!(exchange(&mut rig, 7, &bytes), "", "nothing answers before the GET");
    // Dispatched into the pump's window at once, as a local registry command
    // is; its reply waits for the GET's.
    assert_eq!(counters(&rig), (2, 2), "dispatched behind the GET");
    rig.freeze(1, false);
    rig.rounds(32);
    let want = format!("$-1\r\n{}{CALM}", LANE);
    assert_eq!(String::from_utf8_lossy(&rig.written(0, 7)), want);
}

/// A table command is refused in one order: `resolve`'s refusals before any
/// guard (no guard ran: the resolved count stays 0), then the origin's half
/// (the loading node, the unavailable namespace, the RESP2 subscriber), then
/// the owner's (its dropped namespace).
#[test]
fn table_refusals_come_resolve_then_origin_then_owner() {
    let mut rig = node(None);
    rig.accept(0, 7);
    rig.rounds(2);
    let unknown_sub = exchange(&mut rig, 7, &frame(&[b"T.IDX", b"no\r\npe"]));
    assert_eq!(unknown_sub, "-ERR unknown subcommand 'no  pe'. Try T.IDX HELP.\r\n");
    let arity = exchange(&mut rig, 7, &frame(&[b"T.IDX", b"DROP"]));
    assert_eq!(arity, "-ERR wrong number of arguments for 't.idx|drop' command\r\n");
    let fenced = exchange(&mut rig, 7, &frame(&[b"T.FENCED", b"a"]));
    assert_eq!(fenced, "-ERR unknown command 'T.FENCED', with args beginning with: 'a' \r\n");
    assert_eq!(counters(&rig), (0, 0), "no guard ran on a refusal of resolve's");

    for cell in &rig.cells {
        cell.plane.shared.loading.set(true);
    }
    let loading =
        exchange(&mut rig, 7, &frames(&[&[b"T.IDX", b"DROP"], &[b"T.LANE", b"x"], &[b"T.CALM"]]));
    let want = format!(
        "-ERR wrong number of arguments for 't.idx|drop' command\r\n\
         -LOADING Redis is loading the dataset in memory\r\n{CALM}"
    );
    assert_eq!(loading, want, "arity before the loading node; LOADING forms run");
    for cell in &rig.cells {
        cell.plane.shared.loading.set(false);
    }

    rig.accept(0, 8);
    rig.rounds(2);
    exchange(&mut rig, 8, &frame(&[b"SUBSCRIBE", b"ch"]));
    let subscriber = exchange(&mut rig, 8, &frames(&[&[b"T.IDX", b"LIST"], &[b"T.CALM"]]));
    let want = format!(
        "-ERR Can't execute 't.idx|list': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT \
         / RESET are allowed in this context\r\n{CALM}"
    );
    assert_eq!(subscriber, want, "the form's name, never argv's bytes");
    rig.accept(0, 9);
    rig.rounds(2);
    exchange(&mut rig, 9, &frames(&[&[b"HELLO", b"3"], &[b"SUBSCRIBE", b"ch"]]));
    let resp3 = exchange(&mut rig, 9, &frame(&[b"T.LANE", b"x"]));
    assert_eq!(resp3, LANE, "RESP3 lifts subscriber mode");

    let mut rig = node(Some(b"missing"));
    rig.accept(0, 7);
    rig.rounds(2);
    let unavailable = exchange(&mut rig, 7, &frames(&[&[b"T.LANE", b"x"], &[b"T.CALM"]]));
    let want = format!(
        "-ERR configured default namespace is unavailable; use SELECT or INF.NS USE\r\n{CALM}"
    );
    assert_eq!(unavailable, want);

    let mut rig = node(Some(NS_NAME));
    rig.accept(0, 7);
    rig.rounds(2);
    assert_eq!(exchange(&mut rig, 7, &frame(&[b"T.LANE", b"x"])), LANE);
    for cell in &rig.cells {
        cell.plane.shared.store.borrow_mut().ns_drop_uncataloged(NS_NAME).expect("drop");
    }
    let dropped = exchange(&mut rig, 7, &frame(&[b"T.LANE", b"x"]));
    assert_eq!(dropped, "-ERR the selected namespace was dropped (INF.NS USE again)\r\n");
    assert_eq!(counters(&rig), (2, 1), "no handler runs on a dropped namespace");
}

/// The shipped table holds no row: a fixture's name is the registry's
/// unknown command, on the inline lane and at the pump.
#[test]
fn the_shipped_table_resolves_no_fixture() {
    let mut rig = node(None);
    for cell in &rig.cells {
        cell.plane.shared.table.set(&inf_wire::TABLE);
    }
    rig.accept(0, 7);
    rig.rounds(2);
    let bytes = frames(&[&[b"T.LANE", b"x"], &[b"INF.NS", b"LIST"], &[b"T.LANE", b"x"]]);
    let replies = exchange(&mut rig, 7, &bytes);
    let unknown = "-ERR unknown command 'T.LANE', with args beginning with: 'x' \r\n";
    assert!(replies.starts_with(unknown), "{replies}");
    assert!(replies.ends_with(unknown), "{replies}");
    assert_eq!(counters(&rig), (0, 0));
}

/// A table command crosses the fabric only as its own typed op: an `Apply`
/// whose argv names one, with or without the program mark, is unknown at
/// the owner, and no handler runs.
#[test]
fn an_apply_naming_a_table_command_is_unknown_at_the_owner() {
    let rig = node(None);
    let owner = &rig.cells[1].plane.shared;
    for program in [false, true] {
        let args = inf_fabric::ApplyArgs::new(&[b"T.LANE", b"x"]).expect("args fit");
        let slot = inf_store::SlotRouter::slot_of(b"x");
        let op = Op::Apply { token: FabricToken(1), slot, cmd: 2, args, program };
        let mut scratch = ReplyStream::new(Vec::new());
        let (mut staged, mut orphans) = (Vec::new(), 0u64);
        let now = rig.clock.now();
        super::super::fabric::handle_fabric_op(
            owner,
            now,
            CellId(0),
            op,
            &mut scratch,
            &mut staged,
            &mut orphans,
        );
        let Some((_, _, StagedReply::Bytes(start, end, _))) = staged.first() else {
            panic!("an Apply is answered with bytes");
        };
        let reply = String::from_utf8_lossy(&scratch.as_bytes()[*start..*end]).into_owned();
        assert!(reply.starts_with("-ERR unknown command 'T.LANE'"), "program {program}: {reply}");
    }
    let node = &owner.node;
    assert_eq!(node.table_handlers_run_cell.get(), 0);
}

/// A reset with three table commands queued behind a blocked one: the
/// queue runs to its end with its replies dropped, each command once.
#[test]
fn a_disconnect_runs_the_queue_to_its_end_unanswered() {
    let mut rig = node(None);
    let remote = rig.key_on(1, "rk");
    rig.accept(0, 7);
    rig.rounds(2);
    rig.freeze(1, true);
    let bytes =
        frames(&[&[b"GET", &remote], &[b"T.LANE", b"x"], &[b"T.IDX", b"LIST"], &[b"T.CALM"]]);
    rig.send(0, 7, &bytes);
    rig.rounds(8);
    rig.reset(0, 7);
    rig.rounds(8);
    rig.freeze(1, false);
    rig.rounds(64);
    assert_eq!(counters(&rig), (3, 3), "each queued command ran once");
    assert!(rig.written(0, 7).is_empty(), "nothing is answered after the reset");
    assert!(rig.closed(0).contains(&7), "the slot retires");
}

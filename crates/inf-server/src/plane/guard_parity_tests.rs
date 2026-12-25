//! P2, the guard halves against the old lanes (ADR-0143 A1.3, A2.5). For
//! every registry row and container sub-form, at three
//! arity points, over every state the built checks read (2 protocols × 3
//! `ConnNamespace` values × subscribed or not × client or program × loading
//! or not × dropped or not), the halves are asked through a test row whose
//! columns are today's predicates, and the old lane's reply is classed on
//! the scripted node. Any difference outside `KNOWN` is red.
//!
//! The halves' answer: a container's sub-form is judged by `argv[1]` first,
//! as its handler reads it (`SUBS`, test data: the 91's shapes are stage
//! 2's); then [`admit`] (the INTERNAL fence, the arity, the origin's half)
//! for a client, or `resolve` for a program, whose origin checks are not the
//! owner's; then [`ExecGuards::check`]. A form's guard columns are its
//! row's, since today's predicates read the id. Client lanes: L1 alone,
//! first key on the origin cell; L2 alone, first key on the other cell; L3
//! behind a `PING` in one buffer; L4 behind a `GET` parked on a frozen cell
//! (compared only where that `GET` parks), each on both pump dispatchers.
//! The program lane: an `Apply` (an `ApplyNs` on a named namespace) with
//! the program mark, at the owner. A state the base cannot build is counted
//! `UNREACHABLE`: a subscriber on an unavailable default; for a program, a
//! subscription or an unavailable default. A client's `INF.NS CREATE`,
//! `SET` or `DROP` runs on a node with a detached control plane, so the DDL
//! program it reaches answers it; every other form on a node without one.

// A slim build answers the JSON rows unknown command: the product reads the
// shipping surface.
#![cfg(feature = "doc")]
#![allow(clippy::disallowed_types, reason = "test-only: std containers in test code (ADR-0163 D2)")]

use std::collections::BTreeMap;

use inf_foundation::time::Clock;
use inf_store::{NsSpec, SlotRouter};
use inf_wire::{
    COMMANDS, CommandMeta, CommandRow, Fan, Form as TableForm, Forms, InSubscriberMode, Origin,
    ResolveError, Resolved, SubId, TableId, TypedError, WhenUnavailable, resolve,
};

use super::{Admission, ConnState, ExecGuards, GuardOutcome, NodeFacts, OwnerNs, admit};
use crate::plane::wire_rig::{Rig, frame};
use crate::plane::*;

const NS_NAME: &[u8] = b"probe";
const NS_ID: u32 = 20;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Class {
    Loading,
    Unavailable,
    Subscriber,
    Dropped,
    Unknown,
    /// A container refused its sub-command, or a sub-form's argc, in its
    /// own text ("unknown … subcommand").
    SubRow,
    Arity,
    Ran,
    NoReply,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Ns {
    Default,
    Named,
    Unavailable,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct State {
    resp3: bool,
    ns: Ns,
    subscribed: bool,
    loading: bool,
    dropped: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Point {
    WellFormed,
    LeastMinusOne,
    GreatestPlusOne,
    /// A container whose row's points hold no `argv[1]` (`COMMAND`, arity
    /// −1): one unknown sub-command.
    UnknownSub,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Lane {
    L1Local,
    L2Remote,
    L3BehindPing,
    L4BehindBlocked,
    Program,
}

const CLIENT_LANES: [Lane; 4] =
    [Lane::L1Local, Lane::L2Remote, Lane::L3BehindPing, Lane::L4BehindBlocked];

/// A client lane runs on the pump's async dispatcher, and again on its
/// de-async one (ADR-0030 D4), which is off by default.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Dispatcher {
    Async,
    Fast,
    /// The program lane, which no pump dispatches.
    Owner,
}

/// A container's sub-form, as its handler reads `argv[1]` and the argc:
/// the registry holds no sub-row, so these are read from the handlers of
/// `COMMAND`, `CONFIG`, `INF.NS`, `CLIENT`, `DEBUG` (`admin.rs`), `OBJECT`
/// (`exec.rs`), `PUBSUB` (`plane/publish.rs`) and `JSON.DEBUG` (`json.rs`).
struct Sub {
    row: &'static str,
    name: &'static str,
    least: usize,
    greatest: Option<usize>,
    /// The class of the handler's refusal of an argc outside the bounds.
    miss: Class,
    /// The DDL program answers it, and that program needs a control plane.
    control_plane: bool,
}

const fn sub(
    row: &'static str,
    name: &'static str,
    least: usize,
    greatest: Option<usize>,
    miss: Class,
) -> Sub {
    Sub { row, name, least, greatest, miss, control_plane: false }
}

/// A sub-form the namespace-DDL program answers.
const fn ddl(name: &'static str, least: usize, greatest: Option<usize>) -> Sub {
    Sub { control_plane: true, ..sub("INF.NS", name, least, greatest, Class::Arity) }
}

/// Built at run time, so no name stands in a static table beside the
/// registry's.
fn subs() -> &'static [Sub] {
    Box::leak(
        vec![
            sub("CLIENT", "ID", 2, None, Class::SubRow),
            sub("CLIENT", "GETNAME", 2, None, Class::SubRow),
            sub("CLIENT", "SETNAME", 3, Some(3), Class::Arity),
            sub("CLIENT", "LIST", 2, None, Class::SubRow),
            sub("CLIENT", "INFO", 2, None, Class::SubRow),
            sub("CLIENT", "KILL", 2, None, Class::SubRow),
            sub("COMMAND", "COUNT", 2, None, Class::SubRow),
            sub("COMMAND", "INFO", 2, None, Class::SubRow),
            sub("COMMAND", "DOCS", 2, None, Class::SubRow),
            sub("COMMAND", "GETKEYS", 3, None, Class::SubRow),
            sub("CONFIG", "GET", 3, None, Class::SubRow),
            sub("CONFIG", "SET", 4, None, Class::SubRow),
            sub("CONFIG", "RESETSTAT", 2, None, Class::SubRow),
            sub("CONFIG", "REWRITE", 2, None, Class::SubRow),
            sub("DEBUG", "SLEEP", 3, Some(3), Class::Arity),
            sub("DEBUG", "JMAP", 2, None, Class::SubRow),
            sub("DEBUG", "SET-ACTIVE-EXPIRE", 2, None, Class::SubRow),
            sub("DEBUG", "OBJECT", 3, Some(3), Class::Arity),
            ddl("CREATE", 3, None),
            sub("INF.NS", "USE", 3, Some(3), Class::Arity),
            ddl("SET", 5, None),
            ddl("DROP", 3, Some(3)),
            sub("INF.NS", "LIST", 2, None, Class::SubRow),
            sub("INF.NS", "INFO", 3, Some(3), Class::Arity),
            sub("OBJECT", "HELP", 2, None, Class::SubRow),
            sub("OBJECT", "ENCODING", 3, Some(3), Class::SubRow),
            sub("OBJECT", "REFCOUNT", 3, Some(3), Class::SubRow),
            sub("OBJECT", "IDLETIME", 3, Some(3), Class::SubRow),
            sub("OBJECT", "FREQ", 3, Some(3), Class::SubRow),
            sub("PUBSUB", "CHANNELS", 2, Some(3), Class::SubRow),
            sub("PUBSUB", "NUMSUB", 2, None, Class::SubRow),
            sub("PUBSUB", "NUMPAT", 2, Some(2), Class::SubRow),
            sub("JSON.DEBUG", "MEMORY", 3, Some(3), Class::Arity),
        ]
        .into_boxed_slice(),
    )
}

fn is_container(subs: &[Sub], name: &str) -> bool {
    subs.iter().any(|s| s.row == name)
}

/// One form of the product at one arity point.
#[derive(Clone, Copy)]
struct Form {
    row: usize,
    sub: Option<&'static Sub>,
    argc: usize,
    point: Point,
    container: bool,
}

impl Form {
    fn label(&self) -> String {
        match self.sub {
            Some(sub) => format!("{} {}", COMMANDS[self.row].name, sub.name),
            None => COMMANDS[self.row].name.to_owned(),
        }
    }

    /// The form puts a sub-command where its container reads one.
    fn at_sub(&self) -> bool {
        self.container && self.argc >= 2
    }

    /// The form runs on the node with a control plane.
    fn on_control_plane(&self) -> bool {
        self.sub.is_some_and(|sub| sub.control_plane)
    }
}

fn forms(subs: &'static [Sub]) -> Vec<Form> {
    let mut out = Vec::new();
    for (row, meta) in COMMANDS.iter().enumerate() {
        let container = is_container(subs, meta.name);
        let n = usize::from(meta.arity.unsigned_abs());
        let points = [
            (Point::WellFormed, Some(n)),
            (Point::LeastMinusOne, (n > 1).then(|| n - 1)),
            (Point::GreatestPlusOne, (meta.arity > 0).then_some(n + 1)),
        ];
        let before = out.len();
        for (point, argc) in points {
            if let Some(argc) = argc {
                out.push(Form { row, sub: None, argc, point, container });
            }
        }
        if container && !out[before..].iter().any(|f| f.argc >= 2) {
            out.push(Form { row, sub: None, argc: 2, point: Point::UnknownSub, container });
        }
    }
    for sub in subs {
        let row = COMMANDS.iter().position(|m| m.name == sub.row).expect("a container row");
        let points = [
            (Point::WellFormed, Some(sub.least)),
            (Point::LeastMinusOne, (sub.least > 2).then(|| sub.least - 1)),
            (Point::GreatestPlusOne, sub.greatest.map(|g| g + 1)),
        ];
        for (point, argc) in points {
            if let Some(argc) = argc {
                out.push(Form { row, sub: Some(sub), argc, point, container: true });
            }
        }
    }
    out
}

/// The test rows the halves read: each registry row as a plain form whose
/// columns are today's predicates (ADR-0143 D7's first step, in test code).
/// The halves read `LOADING` alone of the flags; `INTERNAL` is the row's.
fn table_rows() -> Vec<&'static CommandRow> {
    let rows = COMMANDS.iter().map(|meta| {
        let flag = |flag: CmdFlags| if meta.flags.contains(flag) { flag } else { CmdFlags::NONE };
        let form = TableForm {
            sub: SubId::Ql,
            arity: meta.arity,
            flags: flag(CmdFlags::LOADING),
            unavailable: match crate::exec::unavailable_default_allows(meta.id) {
                true => WhenUnavailable::Allowed,
                false => WhenUnavailable::Refused,
            },
            subscriber: match crate::pubsub::allowed_in_subscriber_mode(meta.id) {
                true => InSubscriberMode::Allowed,
                false => InSubscriberMode::Refused,
            },
            fan: Fan::Local,
            reply: meta.reply,
        };
        let row_flags = flag(CmdFlags::INTERNAL);
        let row = CommandRow {
            id: TableId::InfQl,
            name: meta.name,
            row_flags,
            forms: Forms::Plain(form),
        };
        &*Box::leak(Box::new(row))
    });
    rows.collect()
}

fn conn_ns(ns: Ns) -> ConnNamespace {
    match ns {
        Ns::Default => ConnNamespace::Default,
        Ns::Named => ConnNamespace::Named(inf_store::NsId(NS_ID)),
        Ns::Unavailable => ConnNamespace::RequiredUnavailable,
    }
}

/// A refusal's class, read from the bytes it writes, as a lane's reply is.
fn class_of(refusal: &TypedError<'_>) -> Class {
    let mut stream = ReplyStream::new(Vec::new());
    refusal.write(&mut RespWriter::new(stream.open(), Protocol::Resp2));
    classify(Some(stream.as_bytes()))
}

/// The halves' answer for one case.
fn halves(form: &Form, rows: &[&'static CommandRow], s: State, program: bool) -> Class {
    if form.at_sub() {
        let Some(sub) = form.sub else { return Class::SubRow };
        if form.argc < sub.least || sub.greatest.is_some_and(|g| form.argc > g) {
            return sub.miss;
        }
    }
    let words = argv_for(form, b"k");
    let argv: Vec<&[u8]> = words.iter().map(Vec::as_slice).collect();
    let row = rows[form.row];
    let resolved: Resolved = if program {
        // command-predicate-allow: P2 resolves a program's argv as its owner would
        match resolve(row, &argv, Origin::from(ApplyOrigin::Program)) {
            Ok(resolved) => resolved,
            Err(ResolveError::UnknownCommand) => return Class::Unknown,
            Err(ResolveError::Refused(refusal)) => return class_of(&refusal),
        }
    } else {
        let proto = if s.resp3 { Protocol::Resp3 } else { Protocol::Resp2 };
        let conn = ConnState { proto, ns: conn_ns(s.ns), subscribed: s.subscribed };
        match admit(row, &argv, &conn, &NodeFacts { loading: s.loading }) {
            Admission::Unknown => return Class::Unknown,
            Admission::Unresolved(refusal) => return class_of(&refusal),
            Admission::Refused(refusal) => return class_of(&refusal),
            Admission::Routed(routed) => *routed.resolved(),
        }
    };
    let owner = match (s.ns, s.dropped) {
        (Ns::Named, true) => OwnerNs::Dropped,
        (Ns::Named, false) => OwnerNs::Live,
        (Ns::Default | Ns::Unavailable, _) => OwnerNs::Unnamed,
    };
    match ExecGuards::check(&resolved, &owner) {
        GuardOutcome::Run(_) => Class::Ran,
        GuardOutcome::Refuse(refusal) => class_of(&refusal),
    }
}

fn classify(reply: Option<&[u8]>) -> Class {
    let Some(reply) = reply else { return Class::NoReply };
    if !matches!(reply.first(), Some(b'-' | b'!')) {
        return Class::Ran;
    }
    let text = String::from_utf8_lossy(reply);
    let lower = text.to_ascii_lowercase();
    if text.starts_with("-LOADING") {
        Class::Loading
    } else if text.contains("configured default namespace is unavailable") {
        Class::Unavailable
    } else if text.contains("allowed in this context") {
        Class::Subscriber
    } else if text.contains("the selected namespace was dropped") {
        Class::Dropped
    } else if lower.contains("unknown") && lower.contains("subcommand") {
        // Every handler's text: "unknown subcommand", "Unknown PUBSUB
        // subcommand", "unknown JSON.DEBUG subcommand".
        Class::SubRow
    } else if text.contains("unknown command") {
        Class::Unknown
    } else if text.contains("wrong number of arguments") {
        Class::Arity
    } else {
        Class::Ran
    }
}

/// A difference the halves keep from an old lane, by its rule: a row is
/// its class, the cases it covers (it only shrinks) and its owner. Each is
/// one of four, measured, not read; all go with the old lanes
/// at the registry's migration (ADR-0143 A1.1).
struct Known {
    class: &'static str,
    holds: fn(&Form, State, Lane, Class, Class) -> bool,
    cases: u64,
}

const KNOWN: [Known; 4] = [
    // The inline lane answers -LOADING before the arity; a table command
    // settles its arity first (ADR-0143 A1, the owner's mark).
    Known {
        class: "1-loading-before-arity",
        holds: |form, s, lane, old, half| {
            s.loading
                && !form.at_sub()
                && matches!(form.point, Point::LeastMinusOne | Point::GreatestPlusOne)
                && lane != Lane::Program
                && (old, half) == (Class::Loading, Class::Arity)
        },
        cases: KNOWN_CASES[0],
    },
    // The inline lane answers -LOADING before the INTERNAL fence; `resolve`
    // fences first (ADR-0143 A2.2).
    Known {
        class: "2-loading-before-internal",
        holds: |form, s, lane, old, half| {
            s.loading
                && matches!(form.point, Point::WellFormed | Point::LeastMinusOne)
                && lane != Lane::Program
                && (old, half) == (Class::Loading, Class::Unknown)
        },
        cases: KNOWN_CASES[1],
    },
    // A form that never reads its store runs on a dropped namespace; the
    // owner's half refuses every form there (the scope column, read when the
    // registry migrates). `INF.NS CREATE`, `SET` and `DROP` are of it: the
    // DDL program runs on any connection's namespace.
    Known {
        class: "3-dropped-no-store",
        holds: |form, s, _, old, half| {
            s.ns == Ns::Named
                && s.dropped
                && form.point == Point::WellFormed
                && (old, half) == (Class::Ran, Class::Dropped)
        },
        cases: KNOWN_CASES[2],
    },
    // A container's unknown sub-command or a sub-form's argc: `resolve`
    // refuses it before any guard (ADR-0143 D2); the old lane answers a
    // guard, or the row's arity, first.
    Known {
        class: "4-subrow-first",
        holds: |form, _, _, old, half| {
            form.at_sub()
                && matches!(half, Class::SubRow | Class::Arity)
                && matches!(
                    old,
                    Class::Loading
                        | Class::Unavailable
                        | Class::Subscriber
                        | Class::Dropped
                        | Class::Arity
                )
                && old != half
        },
        cases: KNOWN_CASES[3],
    },
];

/// The cases each `KNOWN` row covers, measured on this tree.
const KNOWN_CASES: [u64; 4] = [11_280, 720, 704, 5_662];

/// Client cases compared on the node with a control plane: the DDL
/// program's forms at every state, lane and dispatcher, measured.
const CONTROL_PLANE_CASES: u64 = 1_918;

struct Case {
    form: usize,
    lane: Lane,
    fd: RawFd,
    argv: Vec<Vec<u8>>,
}

fn spec() -> NsSpec {
    NsSpec {
        id: inf_store::NsId(NS_ID),
        name: NS_NAME.to_vec(),
        mode: inf_store::NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    }
}

fn argv_for(form: &Form, key: &[u8]) -> Vec<Vec<u8>> {
    let mut argv = vec![COMMANDS[form.row].name.as_bytes().to_vec()];
    if let Some(sub) = form.sub {
        argv.push(sub.name.as_bytes().to_vec());
    }
    while argv.len() < form.argc {
        argv.push(key.to_vec());
    }
    argv
}

/// Hands each `(fd, bytes)` to cell 0 in batches the fixture pool can hold
/// (256 buffers), running the node between batches.
fn send_batched(rig: &mut Rig, sends: &[(RawFd, Vec<u8>)]) {
    for batch in sends.chunks(32) {
        for (fd, bytes) in batch {
            rig.send(0, *fd, bytes);
        }
        rig.rounds(6);
    }
}

type Outside = BTreeMap<(Lane, Dispatcher, Class, Class, Point, State), Vec<String>>;

#[derive(Default)]
struct Tally {
    cases: u64,
    unreachable_cases: u64,
    unreachable_client_states: u64,
    unreachable_program_states: u64,
    l4_parked: u64,
    control_plane: u64,
    /// Agreeing cases per lane and class: the engagement read.
    agree: BTreeMap<(Lane, Dispatcher, Class), u64>,
    known: BTreeMap<&'static str, u64>,
    known_by_lane: BTreeMap<(&'static str, Lane, Dispatcher), u64>,
    outside: Outside,
}

impl Tally {
    #[allow(clippy::too_many_arguments, reason = "one case's coordinates")]
    fn read(
        &mut self,
        form: &Form,
        lane: Lane,
        dispatcher: Dispatcher,
        s: State,
        old: Class,
        half: Class,
        reply: Option<&[u8]>,
    ) {
        let text = reply.map(String::from_utf8_lossy);
        assert!(
            !text.is_some_and(|text| text.contains("requires the node control plane")),
            "engagement: a DDL form runs where a control plane answers it ({})",
            form.label()
        );
        self.cases += 1;
        self.control_plane += u64::from(form.on_control_plane());
        if old == half {
            *self.agree.entry((lane, dispatcher, old)).or_default() += 1;
            return;
        }
        match KNOWN.iter().find(|known| (known.holds)(form, s, lane, old, half)) {
            Some(known) => {
                *self.known.entry(known.class).or_default() += 1;
                *self.known_by_lane.entry((known.class, lane, dispatcher)).or_default() += 1;
            }
            None => {
                let key = (lane, dispatcher, old, half, form.point, s);
                self.outside.entry(key).or_default().push(form.label());
            }
        }
    }
}

/// Every client case of one state on a fresh node, on one pump dispatcher:
/// the forms that need a control plane on a node with one, or the others.
fn client_state(
    s: State,
    dispatcher: Dispatcher,
    control_plane: bool,
    cx: &Product,
    tally: &mut Tally,
) {
    let mut rig = match control_plane {
        true => Rig::with_control(2, &[spec()]),
        false => Rig::with_namespaces(2, &[spec()]),
    };
    rig.cells[0].plane.shared.deasync_dispatch.set(dispatcher == Dispatcher::Fast);
    let local = rig.key_on(0, "lk");
    let remote = rig.key_on(1, "rk");
    let blocker = rig.key_on(1, "bk");
    let default_ns = match s.ns {
        Ns::Default => None,
        Ns::Named => Some(NS_NAME.to_vec()),
        Ns::Unavailable => Some(b"missing".to_vec()),
    };
    *rig.cells[0].plane.shared.node.conn_default_ns.borrow_mut() = default_ns;
    let mut cases = Vec::new();
    let mut fd: RawFd = 1000;
    let forms = cx.forms.iter().enumerate().filter(|(_, f)| f.on_control_plane() == control_plane);
    for (i, form) in forms {
        for lane in CLIENT_LANES {
            let key = if lane == Lane::L2Remote { &remote } else { &local };
            cases.push(Case { form: i, lane, fd, argv: argv_for(form, key) });
            fd += 1;
        }
    }
    for case in &cases {
        rig.accept(0, case.fd);
    }
    let mut setup = Vec::new();
    if s.resp3 {
        setup.extend(frame(&[b"HELLO", b"3"]));
    }
    if s.subscribed {
        setup.extend(frame(&[b"SUBSCRIBE", b"probe-ch"]));
    }
    let skip_setup = usize::from(s.resp3) + usize::from(s.subscribed);
    if !setup.is_empty() {
        let sends: Vec<(RawFd, Vec<u8>)> = cases.iter().map(|c| (c.fd, setup.clone())).collect();
        send_batched(&mut rig, &sends);
        rig.rounds(8);
    }
    let base: Vec<usize> = cases
        .iter()
        .map(|case| {
            let written = rig.written(0, case.fd);
            if skip_setup > 0 {
                assert!(
                    nth_reply(&written, skip_setup - 1).is_some(),
                    "engagement: setup answered"
                );
            }
            written.len()
        })
        .collect();
    // Engagement: every connection holds the state asked for, or none does.
    let mut held = 0usize;
    rig.cells[0].plane.shared.conns.borrow_mut().for_each_mut(|conn| {
        let subscribed = !conn.cx.subscriptions.is_empty();
        let ns = match conn.cx.ns {
            ConnNamespace::Default => Ns::Default,
            ConnNamespace::Named(_) => Ns::Named,
            ConnNamespace::RequiredUnavailable => Ns::Unavailable,
        };
        let resp3 = conn.cx.proto == Protocol::Resp3;
        held += usize::from(subscribed == s.subscribed && ns == s.ns && resp3 == s.resp3);
    });
    if held != cases.len() {
        assert_eq!(held, 0, "a state is held by every connection or by none");
        tally.unreachable_client_states += 1;
        return;
    }
    if s.dropped {
        for cell in &rig.cells {
            cell.plane.shared.store.borrow_mut().ns_drop_uncataloged(NS_NAME).expect("drop");
        }
    }
    if s.loading {
        for cell in &rig.cells {
            cell.plane.shared.loading.set(true);
        }
    }
    rig.freeze(1, true);
    let sends: Vec<(RawFd, Vec<u8>)> = cases
        .iter()
        .filter(|c| c.lane == Lane::L4BehindBlocked)
        .map(|case| {
            let mut bytes = frame(&[b"GET", &blocker]);
            let argv: Vec<&[u8]> = case.argv.iter().map(Vec::as_slice).collect();
            bytes.extend(frame(&argv));
            (case.fd, bytes)
        })
        .collect();
    send_batched(&mut rig, &sends);
    // L4, read twice: before the unfreeze, what each connection answered
    // (deliveries left out); after, the GET's own reply. Where a guard or
    // the drop refused the GET at the origin nothing blocked: counted, not
    // compared.
    let get =
        Form { row: cx.get_row, sub: None, argc: 2, point: Point::WellFormed, container: false };
    let get_half = halves(&get, &cx.rows, s, false);
    let answered_frozen: Vec<bool> = cases
        .iter()
        .zip(&base)
        .map(|(case, base)| {
            case.lane == Lane::L4BehindBlocked
                && !replies(&rig.written(0, case.fd)[*base..]).0.is_empty()
        })
        .collect();
    rig.freeze(1, false);
    rig.rounds(16);
    let sends: Vec<(RawFd, Vec<u8>)> = cases
        .iter()
        .filter(|c| c.lane != Lane::L4BehindBlocked)
        .map(|case| {
            let argv: Vec<&[u8]> = case.argv.iter().map(Vec::as_slice).collect();
            let mut bytes = Vec::new();
            if case.lane == Lane::L3BehindPing {
                bytes.extend(frame(&[b"PING"]));
            }
            bytes.extend(frame(&argv));
            (case.fd, bytes)
        })
        .collect();
    send_batched(&mut rig, &sends);
    rig.rounds(64);
    // The DDL programs run one at a time on the node (ADR-0108 D1): rounds
    // until each case has its reply, bounded.
    let answered = |rig: &Rig| {
        cases.iter().zip(&base).all(|(case, base)| {
            let skip = usize::from(case.lane != Lane::L1Local && case.lane != Lane::L2Remote);
            nth_reply(&rig.written(0, case.fd)[*base..], skip).is_some()
        })
    };
    for _ in 0..64 {
        if !control_plane || answered(&rig) {
            break;
        }
        rig.rounds(16);
    }
    for ((case, base), answered_frozen) in cases.iter().zip(base).zip(answered_frozen) {
        let written = rig.written(0, case.fd);
        let form = &cx.forms[case.form];
        if case.lane == Lane::L4BehindBlocked {
            let get_class = classify(nth_reply(&written[base..], 0));
            let parked = get_class == Class::Ran;
            // The halves answer L4's blocking GET too: one that differs is a
            // difference of its own, read before L4's case.
            if parked != (get_half == Class::Ran) {
                let key = (case.lane, dispatcher, get_class, get_half, Point::WellFormed, s);
                tally.outside.entry(key).or_default().push("GET, L4's blocker".to_owned());
            }
            if !parked {
                tally.unreachable_cases += 1;
                continue;
            }
            assert!(!answered_frozen, "L4: nothing answers before the unfreeze: {s:?}");
            tally.l4_parked += 1;
        }
        let skip = usize::from(matches!(case.lane, Lane::L3BehindPing | Lane::L4BehindBlocked));
        let reply = nth_reply(&written[base..], skip);
        let half = halves(form, &cx.rows, s, false);
        tally.read(form, case.lane, dispatcher, s, classify(reply), half, reply);
    }
}

/// Every program case of one state: an `Apply` (an `ApplyNs` on a named
/// namespace) with the program mark, handed to the owner, cell 1.
fn program_state(s: State, cx: &Product, tally: &mut Tally) {
    if s.subscribed || s.ns == Ns::Unavailable {
        tally.unreachable_program_states += 1;
        return;
    }
    let rig = Rig::with_namespaces(2, &[spec()]);
    let key = rig.key_on(1, "pk");
    let owner = &rig.cells[1].plane.shared;
    if s.dropped {
        owner.store.borrow_mut().ns_drop_uncataloged(NS_NAME).expect("drop");
    }
    owner.loading.set(s.loading);
    let now = rig.clock.now();
    for (i, form) in cx.forms.iter().enumerate() {
        let argv = argv_for(form, &key);
        let slices: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        let args = inf_fabric::ApplyArgs::new(&slices).expect("args fit");
        let token = FabricToken(u64::try_from(i).expect("form") + 1);
        let slot = SlotRouter::slot_of(&key);
        let cmd = if s.resp3 { 3 } else { 2 };
        let op = match s.ns {
            Ns::Named => Op::ApplyNs {
                token,
                slot,
                cmd,
                ns: NS_ID,
                args,
                program: true,
                lane: inf_fabric::LaneNumber::default(),
            },
            Ns::Default | Ns::Unavailable => Op::Apply { token, slot, cmd, args, program: true },
        };
        let mut scratch = ReplyStream::new(Vec::new());
        let (mut staged, mut orphans) = (Vec::new(), 0u64);
        crate::plane::fabric::handle_fabric_op(
            owner,
            now,
            CellId(0),
            op,
            &mut scratch,
            &mut staged,
            &mut orphans,
        );
        let bytes = match staged.first() {
            Some((_, _, StagedReply::Bytes(start, end, _))) => {
                Some(scratch.as_bytes()[*start..*end].to_vec())
            }
            _ => None,
        };
        let old = match staged.first() {
            Some((_, _, StagedReply::Bytes(..))) => classify(bytes.as_deref()),
            Some((_, _, StagedReply::Refused)) => Class::Unknown,
            Some(_) => Class::Ran,
            None => Class::NoReply,
        };
        let half = halves(form, &cx.rows, s, true);
        tally.read(form, Lane::Program, Dispatcher::Owner, s, old, half, bytes.as_deref());
    }
}

/// What every state's run shares.
struct Product {
    forms: Vec<Form>,
    rows: Vec<&'static CommandRow>,
    get_row: usize,
}

fn states() -> Vec<State> {
    let mut out = Vec::new();
    for resp3 in [false, true] {
        for ns in [Ns::Default, Ns::Named, Ns::Unavailable] {
            for subscribed in [false, true] {
                for loading in [false, true] {
                    for dropped in [false, true] {
                        out.push(State { resp3, ns, subscribed, loading, dropped });
                    }
                }
            }
        }
    }
    out
}

/// The product. Red on a difference outside `KNOWN`, on a `KNOWN` row whose
/// cases moved, and on a lane where a class never agrees (`VACUOUS`).
// nextest-long: 46 s
#[test]
fn the_guard_halves_answer_as_the_old_lanes() {
    let subs = subs();
    let forms = forms(subs);
    // command-predicate-allow: P2 parks its L4 lane behind a GET
    let get_row = COMMANDS.iter().position(|m| m.name == "GET").expect("GET");
    let cx = Product { forms, rows: table_rows(), get_row };
    let mut tally = Tally::default();
    let states = states();
    for s in &states {
        for dispatcher in [Dispatcher::Async, Dispatcher::Fast] {
            client_state(*s, dispatcher, false, &cx, &mut tally);
            client_state(*s, dispatcher, true, &cx, &mut tally);
        }
        program_state(*s, &cx, &mut tally);
    }
    for ((class, lane, dispatcher), n) in &tally.known_by_lane {
        eprintln!("FACT-DATA known class={class} lane={lane:?} dispatcher={dispatcher:?} n={n}");
    }
    let known: Vec<u64> =
        KNOWN.iter().map(|k| tally.known.get(k.class).copied().unwrap_or(0)).collect();
    eprintln!(
        "FACT-DATA states={} forms={} cases={} known={known:?} unreachable_client_states={} \
         unreachable_program_states={} unreachable_l4_cases={} l4_parked={} control_plane={}",
        states.len() * 2,
        cx.forms.len(),
        tally.cases,
        tally.unreachable_client_states,
        tally.unreachable_program_states,
        tally.unreachable_cases,
        tally.l4_parked,
        tally.control_plane,
    );
    if !tally.outside.is_empty() {
        let mut lines = Vec::new();
        for ((lane, dispatcher, old, half, point, s), rows) in &tally.outside {
            lines.push(format!(
                "{lane:?}/{dispatcher:?} lane={old:?} halves={half:?} {point:?} {s:?} n={} {}",
                rows.len(),
                rows.iter().take(6).cloned().collect::<Vec<_>>().join(",")
            ));
        }
        panic!("P2 differs outside KNOWN: {} classes\n{}", lines.len(), lines.join("\n"));
    }
    for (known, n) in KNOWN.iter().zip(&known) {
        assert_eq!(*n, known.cases, "KNOWN {}: the cases it covers moved", known.class);
    }
    assert_eq!(tally.unreachable_client_states, 32, "a subscriber on an unavailable default");
    assert_eq!(tally.unreachable_program_states, 32, "a program: no subscription, no default");
    assert_eq!(tally.control_plane, CONTROL_PLANE_CASES, "the DDL cases moved");
    assert!(tally.l4_parked > 0, "VACUOUS: L4 never parks behind the blocked GET");
    // Engagement: each refusal class, unknown command, the arity error and a
    // run agree at least once on every lane and dispatcher they can occur on.
    // A guard or the drop that refuses `GET` leaves L4 unbuilt, and a program
    // reads no origin guard and no INTERNAL fence.
    let guards = [Class::Loading, Class::Unavailable, Class::Subscriber];
    let lanes = CLIENT_LANES
        .into_iter()
        .flat_map(|lane| [(lane, Dispatcher::Async), (lane, Dispatcher::Fast)])
        .chain([(Lane::Program, Dispatcher::Owner)]);
    for (lane, dispatcher) in lanes {
        for class in guards.into_iter().chain([
            Class::Dropped,
            Class::Unknown,
            Class::SubRow,
            Class::Arity,
            Class::Ran,
        ]) {
            let can_occur = match lane {
                Lane::Program => !guards.contains(&class) && class != Class::Unknown,
                Lane::L4BehindBlocked => !guards.contains(&class) && class != Class::Dropped,
                Lane::L1Local | Lane::L2Remote | Lane::L3BehindPing => true,
            };
            let seen = tally.agree.contains_key(&(lane, dispatcher, class));
            assert!(
                !can_occur || seen,
                "VACUOUS: {class:?} never agrees on {lane:?}/{dispatcher:?}"
            );
        }
    }
}

/// The forms table's shapes (ADR-0143 A2.2), as P2 reads a container.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Shape {
    Plain,
    Subs,
    SubsOrAbsent,
    SubsOrOther,
}

/// What A2.2's table answers in `shape`, for a container whose sub-rows
/// are `subs`, to `word` in `argv[1]` (none: argc 1) at `argc`.
fn predicted(
    shape: Shape,
    meta: &CommandMeta,
    subs: &[&Sub],
    word: Option<&[u8]>,
    argc: usize,
) -> Class {
    let base = if inf_wire::arity_ok(meta, argc) { Class::Ran } else { Class::Arity };
    let named = word.and_then(|w| subs.iter().find(|s| s.name.as_bytes().eq_ignore_ascii_case(w)));
    let sub = |sub: &Sub| {
        let inside = argc >= sub.least && sub.greatest.is_none_or(|g| argc <= g);
        if inside { Class::Ran } else { sub.miss }
    };
    match (shape, word, named) {
        (Shape::Plain, ..) => base,
        (_, Some(_), Some(named)) => sub(named),
        (Shape::Subs, None, _) => Class::Arity,
        (Shape::SubsOrAbsent | Shape::SubsOrOther, None, _) => base,
        (Shape::Subs | Shape::SubsOrAbsent, Some(_), None) => Class::SubRow,
        (Shape::SubsOrOther, Some(_), None) => base,
    }
}

/// P2's containers, where no guard refuses: each sub-row's name in two
/// cases at an argc of its own; absent, empty, a name and one byte, the
/// sub-row name bound and one more, and 0xFF, at each argc some sub-row
/// takes. Each container's reply classes fit a row of A2.2's table, and
/// `COMMAND`'s is `SubsOrAbsent`; read as `SubsOrOther` it fits not (the
/// oracle's plant, red when it fits).
#[test]
fn every_container_fits_a_shape_of_the_forms_table() {
    let subs = subs();
    let mut rig = Rig::new(2);
    let local = rig.key_on(0, "lk");
    let mut fd: RawFd = 2000;
    let mut fits_by_row: BTreeMap<&str, Vec<Shape>> = BTreeMap::new();
    let shapes = [Shape::Plain, Shape::Subs, Shape::SubsOrAbsent, Shape::SubsOrOther];
    for meta in COMMANDS.iter().filter(|meta| is_container(subs, meta.name)) {
        let own: Vec<&Sub> = subs.iter().filter(|s| s.row == meta.name).collect();
        let mut cases: Vec<(Option<Vec<u8>>, usize)> = vec![(None, 1)];
        for sub in &own {
            cases.push((Some(sub.name.as_bytes().to_vec()), sub.least));
            cases.push((Some(sub.name.to_ascii_lowercase().into_bytes()), sub.least));
        }
        let mut argcs: Vec<usize> =
            own.iter().flat_map(|s| [s.least, s.greatest.unwrap_or(s.least + 1)]).collect();
        argcs.sort_unstable();
        argcs.dedup();
        let bound = inf_wire::limits::SUB_NAME_LEN_MAX;
        let mut others: Vec<Vec<u8>> = vec![Vec::new(), vec![b'A'; bound], vec![b'A'; bound + 1]];
        others.push(vec![0xFF]);
        others.extend(own.iter().map(|s| [s.name.as_bytes(), b"X"].concat()));
        for argc in argcs {
            cases.extend(others.iter().map(|word| (Some(word.clone()), argc)));
        }
        let mut fits = shapes.to_vec();
        for (word, argc) in cases {
            let mut argv = vec![meta.name.as_bytes().to_vec()];
            argv.extend(word.clone());
            while argv.len() < argc {
                argv.push(local.clone());
            }
            let slices: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
            rig.accept(0, fd);
            rig.rounds(2);
            rig.send(0, fd, &frame(&slices));
            rig.rounds(16);
            let written = rig.written(0, fd);
            let old = classify(nth_reply(&written, 0));
            fd += 1;
            fits.retain(|&shape| predicted(shape, meta, &own, word.as_deref(), argc) == old);
        }
        assert!(!fits.is_empty(), "{} fits no row of A2.2's table", meta.name);
        fits_by_row.insert(meta.name, fits);
    }
    eprintln!("FACT-DATA fits {fits_by_row:?}");
    assert_eq!(fits_by_row.len(), 8, "VACUOUS: the eight containers");
    let command = &fits_by_row["COMMAND"];
    assert!(command.contains(&Shape::SubsOrAbsent), "COMMAND is SubsOrAbsent: {command:?}");
    assert!(!command.contains(&Shape::SubsOrOther), "the plant: COMMAND read as SubsOrOther fits");
}

/// The length of the first whole RESP2/RESP3 reply in `b`.
fn reply_len(b: &[u8]) -> Option<usize> {
    let line_end = b.windows(2).position(|w| w == [b'\r', b'\n'])?;
    let head = &b[1..line_end];
    let num = || std::str::from_utf8(head).ok()?.parse::<i64>().ok();
    let after = line_end + 2;
    match b.first()? {
        b'+' | b'-' | b':' | b'_' | b',' | b'#' | b'(' => Some(after),
        b'$' | b'!' | b'=' => {
            let n = num()?;
            if n < 0 {
                return Some(after);
            }
            let end = after + usize::try_from(n).ok()? + 2;
            (b.len() >= end).then_some(end)
        }
        b'*' | b'~' | b'>' | b'%' | b'|' => {
            let n = num()?;
            if n < 0 {
                return Some(after);
            }
            let items = usize::try_from(n).ok()? * if matches!(b[0], b'%' | b'|') { 2 } else { 1 };
            let mut at = after;
            for _ in 0..items {
                at += reply_len(&b[at..])?;
            }
            if b[0] == b'|' {
                at += reply_len(&b[at..])?;
            }
            Some(at)
        }
        _ => None,
    }
}

/// A pub/sub delivery (`message`, `pmessage`), in either protocol: a push
/// another connection's `PUBLISH` caused, not a reply to this one.
fn is_delivery(r: &[u8]) -> bool {
    [&b"\r\n$7\r\nmessage\r\n"[..], b"\r\n$8\r\npmessage\r\n"]
        .iter()
        .any(|tag| matches!(r.first(), Some(b'*' | b'>')) && r.get(2..2 + tag.len()) == Some(*tag))
}

/// The whole replies in `b`, deliveries left out, and how many deliveries.
fn replies(b: &[u8]) -> (Vec<&[u8]>, usize) {
    let (mut out, mut deliveries, mut at) = (Vec::new(), 0, 0);
    while let Some(len) = reply_len(&b[at..]) {
        let r = &b[at..at + len];
        if is_delivery(r) {
            deliveries += 1;
        } else {
            out.push(r);
        }
        at += len;
    }
    (out, deliveries)
}

/// The `skip`-th reply after `skip` earlier ones, if whole.
fn nth_reply(b: &[u8], skip: usize) -> Option<&[u8]> {
    replies(b).0.get(skip).copied()
}

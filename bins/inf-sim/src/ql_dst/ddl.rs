//! `m45-ql-ddl`: a statement's index rebuilt and dropped, and its namespace
//! dropped, between its pages and inside one (W6), every page judged as the
//! storm's are (W1 to W5, W8). A round's reader holds the cursor its page 1
//! issued; another connection sends the DDL. Sent back after the DDL's
//! `+OK`, the old cursor answers a line of that DDL's set, never a page; once
//! the moved index serves again (a fresh statement on the reader's own
//! connection pages, so its coordinator and every leg serve), it answers the
//! stale line alone: an index's id and a namespace's are never reused. The
//! statement is then issued again with no cursor and paged to its end.
//!
//! A mid round sends the DDL zero to three steps after page 2's request, so
//! the DDL may land inside page 2's bracket: page 2 is then a page that
//! passes W1 and W2's at-most-once, or a line of the DDL's set. Two writers
//! write at about a third of the storm's rate, so the first rounds page under
//! writes; around a namespace drop they pause, and use the new incarnation
//! after it.
//!
//! Every round's page 1 ends with a cursor: a count reads the whole domain,
//! past the scan quota one count page's legs share at any cell count, and a
//! range reads 300 values of `p`, past one page's items.

use super::judge::{self, Ending, Open};
use super::lines::{self, Class, Line};
use super::shadow::Mark;
use super::statement::{Access, Projection, Residual, Statement};
use super::{
    Bound, Key, KeyClass, KeyState, Life, PAGES_MAX, Page, QlReport, WAIT_STEPS_MAX, Writer,
    WriterKind,
};

const NS: &str = "qs";
const INDEX: &str = "by_p";
/// The end of `p`'s domain, exclusive.
const P_END: i64 = 1_000;

/// The DDL life's shape: each field a limit of the life.
#[derive(Clone, Copy, Debug)]
pub struct QlDdlScenario {
    pub seed: u64,
    pub cells: u16,
    /// The corpus, written whole again after each namespace drop.
    pub docs: usize,
    /// Keys of the TTL class among the documents: the writers' deadlines.
    pub ttl_keys: usize,
    /// Regular keys no corpus write creates: the writers' creates.
    pub spare: usize,
    pub writers: usize,
    pub writer_commands: u64,
    /// The most steps a writer thinks between a reply and its next command:
    /// at 37, a command about every 26 steps, 30 % of the storm's rate.
    pub writer_think_max: u32,
    /// Rounds of each class, the classes' order drawn by the seed.
    pub rounds_per_class: u32,
    /// The values of `p` a range round reads.
    pub range_values: i64,
    /// A mid round's DDL is sent this many steps after page 2's request, at
    /// most.
    pub mid_offset_max: u64,
    pub step_ns_max: u64,
}

impl QlDdlScenario {
    /// The smoke life: four cells.
    #[must_use]
    pub fn m45_ql_ddl(seed: u64) -> QlDdlScenario {
        QlDdlScenario {
            seed,
            cells: 4,
            docs: 3_000,
            ttl_keys: 300,
            spare: 200,
            writers: 2,
            writer_commands: 300,
            writer_think_max: 37,
            rounds_per_class: 3,
            range_values: 300,
            mid_offset_max: 3,
            step_ns_max: 2_000_000,
        }
    }
}

/// What moves the statement's index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ddl {
    /// `INF.IDX REBUILD`: a new generation.
    Rebuild,
    /// `INF.IDX DROP`, then `CREATE` of the same name, path and type.
    Drop,
    /// `INF.NS DROP`, then the namespace, its index and its corpus again.
    NsDrop,
}

/// Where the DDL lands in the statement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum When {
    /// After page 1's reply, before any other request.
    Between,
    /// Zero to three steps after page 2's request.
    Mid,
}

/// The round classes, `rounds_per_class` of each a life.
const CLASSES: [(Ddl, When); 5] = [
    (Ddl::Rebuild, When::Between),
    (Ddl::Drop, When::Between),
    (Ddl::Rebuild, When::Mid),
    (Ddl::Drop, When::Mid),
    (Ddl::NsDrop, When::Between),
];

/// The life's connections.
struct Rig {
    /// One reader a cell: round `n` pages on cell `n % cells`.
    readers: Vec<usize>,
    /// The DDL client's, on cell 0.
    ddl: usize,
}

pub fn run(scenario: &QlDdlScenario) -> QlReport {
    let mut life = match Life::boot(scenario.seed, scenario.cells, scenario.step_ns_max) {
        Ok(life) => life,
        Err(why) => {
            let mut report =
                QlReport { seed: scenario.seed, cells: scenario.cells, ..Default::default() };
            report.violations.push_named("ql-premise", why);
            return report;
        }
    };
    keys(&mut life, scenario);
    if life.setup(NS).is_none() {
        return life.finish(&[]);
    }
    spare(&mut life, scenario);
    let readers = (0..usize::from(scenario.cells)).map(|cell| life.connect(cell)).collect();
    let rig = Rig { readers, ddl: life.connect(0) };
    life.tally.phase_steps[0] = life.steps;
    for w in 0..scenario.writers {
        let conn = life.connect_ns(w % usize::from(scenario.cells), NS);
        let (remaining, think_max) = (scenario.writer_commands, scenario.writer_think_max);
        let kind = WriterKind::Storm;
        life.writers.push(Writer { conn, kind, remaining, think: 0, think_max, inflight: None });
    }
    let order = order(&mut life, scenario);
    for (n, &class) in (0u32..).zip(&order) {
        if !round(&mut life, scenario, &rig, (n, class)) {
            break;
        }
    }
    life.tally.phase_steps[1] = life.steps - life.tally.phase_steps[0];
    life.wait("the writers", WAIT_STEPS_MAX, |life| {
        life.writers.iter().all(|w| w.remaining == 0 && w.inflight.is_none())
    });
    life.writers.clear();
    life.tally.phase_steps[2] = life.steps - life.tally.phase_steps[..2].iter().sum::<u64>();
    let t = life.tally;
    let rounds = order.len() as u64;
    let engagement = [
        ("ql-ddl", "rounds_moved", t.rounds_moved, Bound::Least(rounds)),
        ("ql-ddl", "mid_overlapped", t.mid_overlapped, Bound::Least(1)),
        ("ql-ddl", "reissued_drained", t.reissued_drained, Bound::Least(rounds)),
    ];
    life.finish(&engagement)
}

/// The corpus's keys: the TTL class, then the regular rest.
fn keys(life: &mut Life, scenario: &QlDdlScenario) {
    for i in 0..scenario.docs {
        let (pk, class) = if i < scenario.ttl_keys {
            (format!("t:{i}"), KeyClass::Ttl)
        } else {
            (format!("d:{i}"), KeyClass::Regular)
        };
        let fields = life.small_fields();
        life.keys.push(Key { pk: pk.into_bytes(), class, state: KeyState::Absent, fields });
    }
}

/// Regular keys the corpus never writes: the writers create them.
fn spare(life: &mut Life, scenario: &QlDdlScenario) {
    for i in 0..scenario.spare {
        let pk = format!("d:{}", scenario.docs + i).into_bytes();
        let fields = life.small_fields();
        life.keys.push(Key { pk, class: KeyClass::Regular, state: KeyState::Absent, fields });
    }
}

/// The rounds' classes, `rounds_per_class` of each, in an order the seed
/// draws.
fn order(life: &mut Life, scenario: &QlDdlScenario) -> Vec<(Ddl, When)> {
    let each = scenario.rounds_per_class as usize;
    let mut order: Vec<(Ddl, When)> =
        CLASSES.iter().flat_map(|&class| std::iter::repeat_n(class, each)).collect();
    for i in (1..order.len()).rev() {
        let j = life.draw(i as u64 + 1) as usize;
        order.swap(i, j);
    }
    order
}

/// Round `n`'s statement. The named and the path form alternate round by
/// round, range and count statements every two rounds, so the four pairs
/// take turns. A count reads the whole domain with no residual; a range
/// reads `range_values` values of `p` from a drawn `lo`, the named form's
/// under `t = 'a'`.
fn statement(life: &mut Life, scenario: &QlDdlScenario, n: u32) -> Statement {
    let named = n.is_multiple_of(2);
    let (lo, width, residual, projection) = if (n / 2) % 2 == 1 {
        (0, P_END, Residual::None, Projection::Count)
    } else {
        let lo = life.draw((P_END - scenario.range_values + 1) as u64) as i64;
        let residual = if named { Residual::Equals(b'a') } else { Residual::None };
        (lo, scenario.range_values, residual, Projection::Rows)
    };
    let access = if named {
        Access::Named { lo, hi: lo + width }
    } else {
        Access::Path { lo, hi: lo + width - 1 }
    };
    Statement { ns: NS, index: INDEX, access, residual, projection, limit: None }
}

/// The lines an old cursor may answer once `ddl` was sent: its class.
fn moving(ddl: Ddl, statement: &Statement) -> Class {
    let path = matches!(statement.access, Access::Path { .. });
    match ddl {
        Ddl::Rebuild => Class::Rebuilding,
        Ddl::Drop if path => Class::DroppedPath,
        Ddl::Drop => Class::DroppedNamed,
        Ddl::NsDrop => Class::NsDropped,
    }
}

fn ddl_argv(ddl: Ddl) -> Vec<Vec<u8>> {
    let (ns, index) = (NS.as_bytes(), INDEX.as_bytes());
    let words: Vec<&[u8]> = match ddl {
        Ddl::Rebuild => vec![b"INF.IDX", b"REBUILD", index, b"ON", ns],
        Ddl::Drop => vec![b"INF.IDX", b"DROP", index, b"ON", ns],
        Ddl::NsDrop => vec![b"INF.NS", b"DROP", ns],
    };
    words.into_iter().map(<[u8]>::to_vec).collect()
}

/// One round: page 1 holds the cursor `c`; the DDL between pages or inside
/// page 2; `c` after the DDL's `+OK`; the moved index serving again, then
/// `c` once more; the statement issued again to its end. False when the life
/// cannot go on.
fn round(
    life: &mut Life,
    scenario: &QlDdlScenario,
    rig: &Rig,
    (n, class): (u32, (Ddl, When)),
) -> bool {
    let Some(ns) = life.shadow_ns else { return false };
    let (ddl, when) = class;
    let conn = rig.readers[n as usize % rig.readers.len()];
    let statement = statement(life, scenario, n);
    let label = format!("round {n} ({ddl:?} {when:?}) on conn {conn}");
    let mut open = Open::new(statement.clone(), ns, life.mark(), label.clone());
    let Some((ending, recv)) = page(life, conn, &mut open, &[Class::Quiet]) else { return false };
    if let Some(ending) = ending {
        // Page 1 ended the statement: the round holds no cursor and meets
        // nothing (the life's `rounds_moved` falls short).
        end(life, &open, ending, &recv);
        return reissue(life, conn, statement, &label);
    }
    let cursor = open.cursor.clone().expect("a page that left its statement open holds a cursor");
    // The plant: the rounds send no DDL, so no old cursor meets a moved index.
    if cfg!(inf_canary_ql_dst_vacuous) {
        end(life, &open, Ending::Abandoned, &recv);
        return reissue(life, conn, statement, &label);
    }
    let paused = (ddl == Ddl::NsDrop).then(|| pause(life));
    let line_class = moving(ddl, &statement);
    let sent = match when {
        When::Between => between(life, rig, conn, (&open, &cursor), (ddl, line_class)),
        When::Mid => {
            let offset = life.draw(scenario.mid_offset_max + 1);
            let sent = mid(life, rig, conn, &mut open, (ddl, line_class), offset);
            // The statement ended at page 2; `c` was issued before the DDL's send.
            sent && old(life, conn, (&statement, &cursor), line_class, &label).is_some()
        }
    };
    if !sent || !restore(life, scenario, rig, (conn, ddl)) {
        return false;
    }
    if let Some(writers) = paused {
        resume(life, writers);
    }
    // The moved index serves again: the old cursor owes the stale line alone.
    if old(life, conn, (&statement, &cursor), Class::MovedServing, &label).is_none() {
        return false;
    }
    life.tally.rounds_moved += 1;
    !life.stalled && reissue(life, conn, statement, &label)
}

/// Sends `open`'s next request on `conn`, awaits its reply and judges it
/// against `classes` (W1, W5, W8): the statement's ending, if it ended, and
/// the reply's mark; `None` when no reply came (its `ql-stall` pushed).
fn page(
    life: &mut Life,
    conn: usize,
    open: &mut Open,
    classes: &[Class],
) -> Option<(Option<Ending>, Mark)> {
    let argv = open.argv();
    open.sent = life.send(conn, &argv);
    let reply = life.await_reply(conn)?;
    let recv = life.mark();
    let (tally, violations) = (&mut life.tally, &mut life.violations);
    let ending = judge::reply(&life.shadow, open, (&reply, &recv), classes, (tally, violations));
    Some((ending, recv))
}

/// W2 and W3 over a statement that ended at `last`.
fn end(life: &mut Life, open: &Open, ending: Ending, last: &Mark) {
    let (tally, violations) = (&mut life.tally, &mut life.violations);
    judge::ended(&life.shadow, open, (ending, last), false, (tally, violations));
}

/// The old cursor sent back unchanged with its statement on `conn`. W6 owes a
/// line, never a page (`ql-cursor-moved`), and W5 a line of `class`'s set
/// (`ql-line`). The line when allowed, and the reply's mark; `None` when no
/// reply came (its `ql-stall` pushed).
fn old(
    life: &mut Life,
    conn: usize,
    (statement, cursor): (&Statement, &[u8]),
    class: Class,
    label: &str,
) -> Option<(Option<Line>, Mark)> {
    let text = statement.text();
    let reply = life.call(conn, &[b"INF.QL", &text, cursor])?;
    let recv = life.mark();
    if Page::parse(&reply).is_some() {
        let what = format!("{label}: the old cursor answered a page where {class:?} owes a line");
        life.violations.push_named("ql-cursor-moved", what);
        return Some((None, recv));
    }
    match lines::line_of(&reply, statement.ns, statement.index) {
        Some(line) if lines::allowed(&[class], false, line) => {
            life.tally.lines += 1;
            Some((Some(line), recv))
        }
        Some(_) | None => {
            let got = String::from_utf8_lossy(&reply[..reply.len().min(160)]).into_owned();
            let what = format!("{label}: the old cursor, {class:?}: {got:?}");
            life.violations.push_named("ql-line", what);
            Some((None, recv))
        }
    }
}

/// The DDL between pages: sent on the DDL client's connection after page 1,
/// its `+OK` awaited, then the old cursor, whose line ends the statement
/// (W2's at-most-once).
fn between(
    life: &mut Life,
    rig: &Rig,
    conn: usize,
    (open, cursor): (&Open, &[u8]),
    (ddl, class): (Ddl, Class),
) -> bool {
    let argv = ddl_argv(ddl);
    let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
    if !life.expect(rig.ddl, &argv, b"+OK\r\n") {
        return false;
    }
    let Some((line, recv)) = old(life, conn, (&open.statement, cursor), class, &open.label) else {
        return false;
    };
    end(life, open, line.map_or(Ending::Abandoned, Ending::Lined), &recv);
    !life.stalled
}

/// Page 2's request, then the DDL `offset` steps after it on the DDL client's
/// connection, both replies awaited. Page 2 is judged against the DDL's set
/// (W1, W5) and ends the statement, at most once (W2). The round counts as
/// overlapped when the DDL was sent before page 2's reply was read. False
/// when the DDL did not answer `+OK` or the life cannot go on.
fn mid(
    life: &mut Life,
    rig: &Rig,
    conn: usize,
    open: &mut Open,
    (ddl, class): (Ddl, Class),
    offset: u64,
) -> bool {
    let argv = open.argv();
    open.sent = life.send(conn, &argv);
    let (mut page2, mut answer, mut sent) = (None, None, false);
    for at in 0..WAIT_STEPS_MAX {
        if at == offset {
            life.send(rig.ddl, &ddl_argv(ddl));
            sent = true;
            life.tally.mid_overlapped += u64::from(page2.is_none());
        }
        if page2.is_some() && answer.is_some() {
            break;
        }
        if !life.step() {
            return false;
        }
        if page2.is_none() {
            page2 = life.recv(conn).map(|reply| (reply, life.mark()));
        }
        if sent && answer.is_none() {
            answer = life.recv(rig.ddl);
        }
    }
    let (Some((reply, recv)), Some(answer)) = (page2, answer) else {
        life.violations.push_named("ql-stall", format!("{}: page 2 and its DDL", open.label));
        life.stalled = true;
        return false;
    };
    let (tally, violations) = (&mut life.tally, &mut life.violations);
    let ending = judge::reply(&life.shadow, open, (&reply, &recv), &[class], (tally, violations));
    let ending = match ending {
        Some(Ending::Lined(line)) => Ending::Lined(line),
        Some(Ending::Drained | Ending::Abandoned) | None => Ending::Abandoned,
    };
    end(life, open, ending, &recv);
    if answer != b"+OK\r\n" {
        let got = String::from_utf8_lossy(&answer).into_owned();
        life.violations
            .push_named("ql-premise", format!("{}: the DDL answered {got:?}", open.label));
        return false;
    }
    !life.stalled
}

/// The moved index serving again: re-created after a drop, and its namespace
/// and corpus too after a namespace drop; then a fresh statement on the
/// reader's own connection pages, so its coordinator and every leg serve.
fn restore(
    life: &mut Life,
    scenario: &QlDdlScenario,
    rig: &Rig,
    (conn, ddl): (usize, Ddl),
) -> bool {
    let restored = match ddl {
        Ddl::Rebuild => true,
        Ddl::Drop => {
            let create: [&[u8]; 9] = [
                b"INF.IDX",
                b"CREATE",
                INDEX.as_bytes(),
                b"ON",
                NS.as_bytes(),
                b"PATH",
                b"$.p",
                b"TYPE",
                b"i64",
            ];
            life.expect(rig.ddl, &create, b"+OK\r\n")
        }
        Ddl::NsDrop => recreate(life, scenario),
    };
    restored && life.serving(conn, NS, &[Class::Rebuilding])
}

/// The namespace, its index and its corpus again after `INF.NS DROP`: every
/// key absent, the corpus written whole under new stamps into the new
/// incarnation, whose shadow the life then reads; the spare keys left for the
/// writers' creates.
fn recreate(life: &mut Life, scenario: &QlDdlScenario) -> bool {
    let spare = life.keys.split_off(scenario.docs);
    for key in &mut life.keys {
        key.state = KeyState::Absent;
    }
    let created = life.setup(NS).is_some();
    life.keys.extend(spare.into_iter().map(|key| Key { state: KeyState::Absent, ..key }));
    created
}

/// The writers, once none has a command in flight, held out of the life's
/// steps: a namespace drop takes their keys with it.
fn pause(life: &mut Life) -> Vec<Writer> {
    life.wait("the writers before a namespace drop", WAIT_STEPS_MAX, |life| {
        life.writers.iter().all(|w| w.inflight.is_none())
    });
    std::mem::take(&mut life.writers)
}

/// The writers back, each connection using the namespace's new incarnation.
fn resume(life: &mut Life, writers: Vec<Writer>) {
    for writer in &writers {
        life.expect(writer.conn, &[b"INF.NS", b"USE", NS.as_bytes()], b"+OK\r\n");
    }
    life.writers = writers;
}

/// The statement issued again with no cursor on `conn` and paged to its end,
/// zero to three steps of think time between pages: W1 to W3, W8.
fn reissue(life: &mut Life, conn: usize, statement: Statement, label: &str) -> bool {
    let Some(ns) = life.shadow_ns else { return false };
    let mut open = Open::new(statement, ns, life.mark(), format!("{label} re-issued"));
    for _ in 0..=PAGES_MAX {
        let Some((ending, recv)) = page(life, conn, &mut open, &[Class::Quiet]) else {
            return false;
        };
        if let Some(ending) = ending {
            end(life, &open, ending, &recv);
            life.tally.reissued_drained += u64::from(ending == Ending::Drained);
            return !life.stalled;
        }
        for _ in 0..life.draw(4) {
            if !life.step() {
                return false;
            }
        }
    }
    !life.stalled
}

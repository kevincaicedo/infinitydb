//! `m45-ql-storm`: statements paged across cells while writers overwrite,
//! create, delete and expire documents (W1 to W5, W8), a quiesced control in
//! the same life before and after (W7), and a fetch race in which a fair coin
//! each step merges a turned `t` into the large document an open statement's
//! range holds first, so a stub's fetch reads the other `t` one time in two.

use std::collections::BTreeSet;

use inf_store::NsId;

use crate::net::Delivery;

use super::judge::{self, Ending, Open};
use super::lines::Class;
use super::statement::{Access, Fields, Projection, Residual, Statement};
use super::{
    Bound, FlipWriter, Key, KeyClass, KeyState, LARGE_PAD, Life, QlReport, Writer, WriterKind,
};

const NS: &str = "qs";
/// The values of `p` no small document takes, the cursor writer's moves
/// included: the large documents sit at all but one, so a fetch-race range
/// from a large document's `p` holds it first in index order.
pub(super) const RESERVED_P: [i64; 9] = [100, 200, 300, 400, 500, 600, 700, 800, 900];
/// A fetch-race range's widest span of `p`, from its large document's.
const FETCH_WIDTH_MAX: u64 = 16;

/// The storm's shape: each field a limit of the life.
#[derive(Clone, Copy, Debug)]
pub struct StormScenario {
    pub seed: u64,
    pub cells: u16,
    pub docs: usize,
    pub large: usize,
    /// Keys of the TTL class among the documents.
    pub ttl_keys: usize,
    /// Regular keys no corpus write creates: the writers' creates.
    pub spare: usize,
    pub writers: usize,
    pub writer_commands: u64,
    pub readers: usize,
    pub reader_statements: u32,
    pub fetch_statements: u32,
    pub quiesced_statements: u32,
    pub step_ns_max: u64,
}

impl StormScenario {
    /// The smoke life: four cells.
    #[must_use]
    pub fn m45_ql_storm(seed: u64) -> StormScenario {
        StormScenario {
            seed,
            cells: 4,
            docs: 2_000,
            large: 8,
            ttl_keys: 300,
            spare: 200,
            writers: 3,
            writer_commands: 800,
            readers: 4,
            reader_statements: 40,
            fetch_statements: 128,
            quiesced_statements: 8,
            step_ns_max: 2_000_000,
        }
    }
}

/// One reader: its connection, its statement and where its request stands.
pub(super) struct Reader {
    pub(super) conn: usize,
    pub(super) open: Option<Open>,
    pub(super) inflight: bool,
    pub(super) think: u32,
    pub(super) done: u32,
}

/// What a phase's readers run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Quiesced,
    Storm,
    Fetch,
}

/// The cursor writer: on a page in four that ends with a cursor, one command
/// on the page's last emitted item, while that reader holds its next request
/// until the command's reply, so the write has applied on the item's cell
/// before the request is sent. A moved document goes back once that reader's
/// next page is read.
#[derive(Default)]
struct CursorWriter {
    conn: usize,
    inflight: Option<CursorCommand>,
    back: Vec<MoveBack>,
}

/// A moved document owed its `p` back: its key, the fields to write again,
/// and the reader whose next page is read first (`None` once read).
struct MoveBack {
    index: usize,
    fields: Fields,
    after: Option<usize>,
}

/// The cursor writer's command in flight and the key it writes.
#[derive(Clone, Copy, Debug)]
enum CursorCommand {
    /// A `DEL` of a reader's last emitted item; that reader held.
    Delete { index: usize, reader: usize },
    /// An overwrite moving that item's `p` past the cursor; that reader held.
    Move { index: usize, reader: usize },
    /// A moved document's `p` back; no reader held.
    Back { index: usize },
}

impl CursorWriter {
    /// The reader (by connection) whose next request waits on the command in
    /// flight.
    fn holds(&self) -> Option<usize> {
        match self.inflight? {
            CursorCommand::Delete { reader, .. } | CursorCommand::Move { reader, .. } => {
                Some(reader)
            }
            CursorCommand::Back { .. } => None,
        }
    }
}

pub fn run(scenario: &StormScenario) -> QlReport {
    let mut life = match Life::boot(scenario.seed, scenario.cells, scenario.step_ns_max) {
        Ok(life) => life,
        Err(why) => {
            let mut report =
                QlReport { seed: scenario.seed, cells: scenario.cells, ..Default::default() };
            report.violations.push_named("ql-premise", why);
            return report;
        }
    };
    life.reserved_p = RESERVED_P.to_vec();
    keys(&mut life, scenario);
    let Some(ns) = life.setup(NS) else { return life.finish(&[]) };
    if !merge_premise(&mut life, ns) || !placement(&mut life, ns) {
        return life.finish(&[]);
    }
    spare(&mut life, scenario);
    let mut readers: Vec<Reader> = (0..scenario.readers)
        .map(|r| Reader {
            conn: life.connect(r % usize::from(scenario.cells)),
            open: None,
            inflight: false,
            think: 0,
            done: 0,
        })
        .collect();
    let quiet = scenario.quiesced_statements;
    life.tally.phase_steps[0] = life.steps;
    phase(&mut life, ns, &mut readers, Phase::Quiesced, quiet.div_ceil(scenario.readers as u32));
    life.tally.phase_steps[1] = life.steps - life.tally.phase_steps[0];
    let before = life.tally;
    let mut cursor = CursorWriter { conn: life.connect_ns(0, NS), ..CursorWriter::default() };
    storm(&mut life, scenario, ns, &mut readers, &mut cursor);
    let storm_tally = delta(&life.tally, &before);
    let mut at = life.steps;
    life.tally.phase_steps[2] = at - before.phase_steps.iter().sum::<u64>();
    fetch(&mut life, scenario, ns, &mut readers);
    life.tally.phase_steps[3] = life.steps - at;
    at = life.steps;
    drain(&mut life, ns, &mut readers, quiet);
    life.tally.phase_steps[4] = life.steps - at;
    let t = life.tally;
    // Statements of two pages or more drained, in the storm phase alone.
    let multi_page_drained = storm_tally.multi_page_drained;
    let cursor_writes = t.cursor_deletes + t.cursor_moves;
    let engagement = [
        ("ql-pages", count!(multi_page_drained), Bound::Least(40)),
        ("ql-pages", count!(t.items), Bound::Least(5_000)),
        ("ql-pages", count!(t.fetched_stubs), Bound::Least(8)),
        ("ql-pages", count!(t.straddles), Bound::Least(8)),
        ("ql-pages", count!(t.merges_late), Bound::Ceiling(0)),
        ("ql-pages", count!(t.cursor_deletes), Bound::Least(4)),
        ("ql-pages", count!(t.cursor_moves), Bound::Least(4)),
        ("ql-pages", count!(cursor_writes), Bound::Least(16)),
        ("ql-pages", count!(t.scans_drained), Bound::Least(4)),
    ];
    life.finish(&engagement)
}

fn delta(after: &super::Tally, before: &super::Tally) -> super::Tally {
    super::Tally {
        multi_page_drained: after.multi_page_drained - before.multi_page_drained,
        ..*after
    }
}

/// The life's keys: the large documents, each at a reserved `p` (one value
/// spare, drawn), the TTL class, the regular rest.
fn keys(life: &mut Life, scenario: &StormScenario) {
    assert!(scenario.large < RESERVED_P.len(), "harness: a reserved p spare");
    let spare = life.draw(RESERVED_P.len() as u64) as usize;
    let mut large_p = (0..RESERVED_P.len()).filter(|&i| i != spare).map(|i| RESERVED_P[i]);
    for i in 0..scenario.docs {
        let (pk, class) = if i < scenario.large {
            (format!("L:{i}"), KeyClass::Large)
        } else if i < scenario.large + scenario.ttl_keys {
            (format!("t:{i}"), KeyClass::Ttl)
        } else {
            (format!("d:{i}"), KeyClass::Regular)
        };
        let mut fields = life.small_fields();
        if class == KeyClass::Large {
            let p = large_p.next().expect("a reserved p a large document");
            fields = Fields { p, t: b'a', pad: LARGE_PAD, ..fields };
        }
        life.keys.push(Key { pk: pk.into_bytes(), class, state: KeyState::Absent, fields });
    }
}

/// The setup's merge premise: a `JSON.MERGE` of `t` and `v` into the
/// document the whole-write premise read, then `JSON.GET` of it must answer
/// the text the shadow generates for the merged version, else nothing is
/// judged (`ql-premise`).
fn merge_premise(life: &mut Life, ns: NsId) -> bool {
    let Some(key) = life.keys.first().cloned() else { return false };
    let conn = life.connect_ns(0, NS);
    let (stamp, argv) = life.merge(&key.pk, key.fields);
    let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
    if !life.expect(conn, &argv, b"+OK\r\n") {
        return false;
    }
    let Some(reply) = life.call(conn, &[b"JSON.GET", &key.pk]) else { return false };
    let applied = life.shadow.history(ns, &key.pk).and_then(|h| h.segments.last()?.version);
    let text = super::statement::document(stamp, &key.fields);
    let mut want = format!("${}\r\n", text.len()).into_bytes();
    want.extend_from_slice(&text);
    want.extend_from_slice(b"\r\n");
    if applied != Some(stamp) || reply != want {
        let got = String::from_utf8_lossy(&reply[..reply.len().min(120)]).into_owned();
        let text = format!("JSON.GET after a merge (version {applied:?}) answered {got:?}");
        life.violations.push_named("ql-premise", text);
        return false;
    }
    true
}

/// The placement premise: the large documents' events name two cells or
/// more, so every reader has a large document on another cell.
fn placement(life: &mut Life, ns: NsId) -> bool {
    let large = life.keys.iter().filter(|k| k.class == KeyClass::Large);
    let cells: BTreeSet<usize> =
        large.filter_map(|k| life.shadow.history(ns, &k.pk).map(|h| h.cell)).collect();
    if cells.len() < 2 {
        let text = format!("the large documents' events name {} cells, under 2", cells.len());
        life.violations.push_named("ql-premise", text);
        return false;
    }
    true
}

/// Regular keys the corpus never wrote: the writers create them.
fn spare(life: &mut Life, scenario: &StormScenario) {
    for i in 0..scenario.spare {
        let pk = format!("d:{}", scenario.docs + i).into_bytes();
        let fields = life.small_fields();
        life.keys.push(Key { pk, class: KeyClass::Regular, state: KeyState::Absent, fields });
    }
}

/// A statement drawn for the storm: a named range 40 %, a path range 20 %, a
/// count 20 %, a range with `LIMIT` 10 %, a point 10 %; a reader's 20th and
/// 40th are `.SCAN` statements, half `COUNT(*)`.
fn draw(life: &mut Life, nth: u32) -> Statement {
    let base = Statement {
        ns: NS,
        index: "by_p",
        access: Access::Scan,
        residual: Residual::None,
        projection: Projection::Rows,
        limit: None,
    };
    if nth % 20 == 19 {
        let projection = if nth % 40 == 39 { Projection::Count } else { Projection::Rows };
        return Statement { residual: Residual::Equals(b'a'), projection, ..base };
    }
    // A range holds 100 to 500 entries, about two a value of `p`: a page reads
    // at most its budget of entries, so 2 to 5 pages whatever the residual
    // keeps.
    let entries = 100 + life.draw(401) as i64;
    let width = entries / 2;
    let lo = life.draw((1_000 - width) as u64) as i64;
    let (lo, hi) = (lo, lo + width);
    match life.draw(10) {
        0..=3 => {
            Statement { access: Access::Named { lo, hi }, residual: Residual::Equals(b'a'), ..base }
        }
        4 | 5 => Statement { access: Access::Path { lo, hi: hi - 1 }, ..base },
        6 | 7 => {
            let access = Access::Named { lo, hi };
            Statement {
                access,
                residual: Residual::Differs(b'b'),
                projection: Projection::Count,
                ..base
            }
        }
        8 => {
            let limit = Some(1 + life.draw(250) as u32);
            Statement { access: Access::Named { lo, hi }, limit, ..base }
        }
        _ => {
            let index = life.draw(life.keys.len() as u64) as usize;
            let pk = life.keys[index].pk.clone();
            let projection = if life.draw(2) == 0 { Projection::Rows } else { Projection::Count };
            Statement {
                access: Access::Point { pk },
                residual: Residual::Equals(b'a'),
                projection,
                ..base
            }
        }
    }
}

/// A fetch-race statement and the large document it ranges over: `p >= P AND
/// p < P + w AND t = 'a'`, `P` the `p` of a large document whose events name
/// another cell than the reader's, so its fetch crosses the fabric, and `w` 1
/// to 16. No small document takes `P`, so the range holds that document first
/// in index order, and no other large document (they stand 100 apart).
fn draw_fetch(life: &mut Life, ns: NsId, reader_cell: usize) -> (Statement, usize) {
    let foreign = |&i: &usize| {
        let k = &life.keys[i];
        let cell = life.shadow.history(ns, &k.pk).map(|h| h.cell);
        k.class == KeyClass::Large && cell.is_some_and(|cell| cell != reader_cell)
    };
    let large: Vec<usize> = (0..life.keys.len()).filter(foreign).collect();
    // Never empty: the placement premise puts the large documents on two
    // cells or more.
    let target = large[life.draw(large.len() as u64) as usize];
    let lo = life.keys[target].fields.p;
    let hi = lo + 1 + life.draw(FETCH_WIDTH_MAX) as i64;
    let statement = Statement {
        ns: NS,
        index: "by_p",
        access: Access::Named { lo, hi },
        residual: Residual::Equals(b'a'),
        projection: Projection::Rows,
        limit: None,
    };
    (statement, target)
}

/// A quiesced phase: each reader runs `per_reader` statements, no writer.
fn phase(life: &mut Life, ns: NsId, readers: &mut [Reader], kind: Phase, per_reader: u32) {
    for reader in readers.iter_mut() {
        reader.done = 0;
    }
    let mut cursor = None;
    drive(life, ns, readers, kind, per_reader, &mut cursor);
}

fn storm(
    life: &mut Life,
    scenario: &StormScenario,
    ns: NsId,
    readers: &mut [Reader],
    cursor: &mut CursorWriter,
) {
    for w in 0..scenario.writers {
        let conn = life.connect_ns(w % usize::from(scenario.cells), NS);
        life.writers.push(Writer {
            conn,
            kind: WriterKind::Storm,
            remaining: scenario.writer_commands,
            think: 0,
            think_max: 1,
            inflight: None,
        });
    }
    for reader in readers.iter_mut() {
        reader.done = 0;
    }
    let mut cursor = Some(cursor);
    drive(life, ns, readers, Phase::Storm, scenario.reader_statements, &mut cursor);
    life.wait("the storm's writers", super::WAIT_STEPS_MAX, |life| {
        life.writers.iter().all(|w| w.remaining == 0 && w.inflight.is_none())
    });
    if let Some(cursor) = cursor {
        settle_cursor_writer(life, cursor);
    }
    life.writers.clear();
}

/// The fetch race, under whole delivery on every cell's net (set at its
/// start, restored at its end): one flip writer a cell, its connection armed
/// by a command answered before the race, merges each step on its coins
/// (`Life::flips_send`) while every reader runs its share of the race's
/// statements; then every merge's reply is awaited.
///
/// The plant `inf_canary_ql_dst_vacuous` leaves the race chunked, so a merge
/// may span reaps and apply a step late: `merges_late` reads it.
fn fetch(life: &mut Life, scenario: &StormScenario, ns: NsId, readers: &mut [Reader]) {
    for cell in 0..usize::from(scenario.cells) {
        let conn = life.connect_ns(cell, NS);
        life.flips.push(FlipWriter { conn, owed: Vec::new() });
    }
    let deliveries: Vec<Delivery> = if cfg!(inf_canary_ql_dst_vacuous) {
        Vec::new()
    } else {
        life.node.nets.iter().map(|net| net.borrow_mut().deliver_whole()).collect()
    };
    for reader in readers.iter_mut() {
        reader.done = 0;
    }
    let per_reader = scenario.fetch_statements.div_ceil(readers.len() as u32);
    drive(life, ns, readers, Phase::Fetch, per_reader, &mut None);
    life.flip_targets.clear();
    life.wait("the flip writers' replies", super::WAIT_STEPS_MAX, |life| {
        life.flips.iter().all(|flip| flip.owed.is_empty())
    });
    for (net, delivery) in life.node.nets.iter().zip(deliveries) {
        net.borrow_mut().restore_delivery(delivery);
    }
    life.flips.clear();
}

/// The writers stopped, the clock past every deadline the shadow holds: a
/// quiesced phase again.
fn drain(life: &mut Life, ns: NsId, readers: &mut [Reader], statements: u32) {
    let latest = life.shadow.keys(ns).filter_map(|(_, h)| h.segments.last()?.deadline_ms).max();
    if let Some(latest) = latest {
        life.wait("the drain's deadlines", super::WAIT_STEPS_MAX, |life| life.now_ms() > latest);
    }
    phase(life, ns, readers, Phase::Quiesced, statements.div_ceil(readers.len() as u32));
}

/// Runs `readers` until each has ended `per_reader` statements.
fn drive(
    life: &mut Life,
    ns: NsId,
    readers: &mut [Reader],
    kind: Phase,
    per_reader: u32,
    cursor: &mut Option<&mut CursorWriter>,
) {
    let start = life.steps;
    while readers.iter().any(|r| r.done < per_reader || r.open.is_some()) {
        if life.steps - start > super::WAIT_STEPS_MAX * 4 {
            life.violations.push_named("ql-stall", format!("a {kind:?} phase's readers"));
            life.stalled = true;
            return;
        }
        let held = cursor.as_deref().and_then(CursorWriter::holds);
        for reader in readers.iter_mut() {
            if held != Some(reader.conn) {
                send_next(life, ns, reader, kind, per_reader);
            }
        }
        if let Some(cursor) = cursor.as_deref_mut() {
            cursor_send(life, cursor);
        }
        if !life.step() {
            return;
        }
        if let Some(cursor) = cursor.as_deref_mut() {
            cursor_read(life, cursor);
        }
        for reader in readers.iter_mut() {
            read_reply(life, reader, kind, cursor);
        }
    }
}

fn send_next(life: &mut Life, ns: NsId, reader: &mut Reader, kind: Phase, per_reader: u32) {
    if reader.inflight {
        return;
    }
    if reader.think > 0 {
        reader.think -= 1;
        return;
    }
    if reader.open.is_none() {
        if reader.done >= per_reader {
            return;
        }
        let statement = match kind {
            Phase::Fetch => {
                let cell = life.conns[reader.conn].cell();
                let (statement, target) = draw_fetch(life, ns, cell);
                life.flip_targets.insert(reader.conn, target);
                statement
            }
            Phase::Quiesced | Phase::Storm => draw(life, reader.done),
        };
        let label = format!("{kind:?} reader {} statement {}", reader.conn, reader.done);
        reader.open = Some(Open::new(statement, ns, life.mark(), label));
    }
    let open = reader.open.as_mut().expect("an open statement");
    let argv = open.argv();
    open.sent = life.send(reader.conn, &argv);
    reader.inflight = true;
}

fn read_reply(
    life: &mut Life,
    reader: &mut Reader,
    kind: Phase,
    cursor: &mut Option<&mut CursorWriter>,
) {
    if !reader.inflight {
        return;
    }
    let Some(reply) = life.recv(reader.conn) else { return };
    reader.inflight = false;
    if let Some(cursor) = cursor.as_deref_mut() {
        for back in cursor.back.iter_mut().filter(|back| back.after == Some(reader.conn)) {
            back.after = None;
        }
    }
    let recv = life.mark();
    let open = reader.open.as_mut().expect("a reply to an open statement");
    let (shadow, tally, violations) = (&life.shadow, &mut life.tally, &mut life.violations);
    let ending = judge::reply(shadow, open, (&reply, &recv), &[Class::Quiet], (tally, violations));
    let quiesced = kind == Phase::Quiesced;
    let resolution = (life.tally.two, life.tally.more);
    if open.statement.is_point()
        && let Some(page) = super::Page::parse(&reply)
    {
        judge::point(&life.shadow, open, &page, &recv, &mut life.violations);
    }
    if quiesced && (life.tally.two, life.tally.more) != resolution {
        life.violations
            .push_named("ql-control", format!("{}: an item's resolution not exact", open.label));
    }
    // The plant: every storm statement is abandoned after its first page, so
    // no statement drains across pages.
    let abandon = cfg!(inf_canary_ql_dst_vacuous) && kind == Phase::Storm;
    let ending = if abandon && ending.is_none() { Some(Ending::Abandoned) } else { ending };
    let Some(ending) = ending else {
        reader.think = life.draw(4) as u32;
        if let Some(cursor) = cursor.as_deref_mut()
            && life.draw(4) == 0
        {
            cursor_write(life, cursor, reader);
        }
        return;
    };
    let open = reader.open.take().expect("the statement that ended");
    life.flip_targets.remove(&reader.conn);
    judge::ended(
        &life.shadow,
        &open,
        (ending, &recv),
        quiesced,
        (&mut life.tally, &mut life.violations),
    );
    reader.done += 1;
}

/// The cursor writer's command on the page's last emitted item, a regular
/// key: a `DEL`, or an overwrite moving its `p` past the cursor, moved back
/// later. The reader holds its next request until the command's reply, then
/// thinks 1 to 3 steps.
fn cursor_write(life: &mut Life, cursor: &mut CursorWriter, reader: &mut Reader) {
    let Some(open) = reader.open.as_ref() else { return };
    let Some((pk, p)) = open.emitted.last().cloned() else { return };
    if cursor.inflight.is_some() || !open.statement.ordered() {
        return;
    }
    let Some(index) = life.keys.iter().position(|k| k.pk == pk) else { return };
    let key = &life.keys[index];
    if key.class != KeyClass::Regular || key.state != KeyState::Live {
        return;
    }
    reader.think = 1 + life.draw(3) as u32;
    let held = reader.conn;
    let (command, argv) = if life.draw(2) == 0 {
        (CursorCommand::Delete { index, reader: held }, life.delete(&pk))
    } else {
        let old = life.keys[index].fields;
        cursor.back.push(MoveBack { index, fields: old, after: Some(held) });
        let mut moved = p + 1 + life.draw(40) as i64;
        // A move never lands on a reserved `p`; the reserved values stand
        // 100 apart, so the next value is free.
        if RESERVED_P.contains(&moved) {
            moved += 1;
        }
        let mut fields = Fields { p: moved, ..old };
        let argv = life.version(&pk, &mut fields);
        life.keys[index].fields = fields;
        (CursorCommand::Move { index, reader: held }, argv)
    };
    life.keys[index].state = KeyState::Busy;
    cursor.inflight = Some(command);
    life.send(cursor.conn, &argv);
}

/// A moved document goes back when the cursor writer is idle and the reader
/// it held has read its next page; one a writer deleted since stays gone.
fn cursor_send(life: &mut Life, cursor: &mut CursorWriter) {
    if cursor.inflight.is_some() {
        return;
    }
    let Some(&MoveBack { index, fields, after }) = cursor.back.first() else { return };
    if after.is_some() {
        return;
    }
    match life.keys[index].state {
        KeyState::Live => {}
        KeyState::Busy => return,
        KeyState::Absent | KeyState::Expiring(_) => {
            cursor.back.remove(0);
            return;
        }
    }
    cursor.back.remove(0);
    let pk = life.keys[index].pk.clone();
    let mut fields = fields;
    let argv = life.version(&pk, &mut fields);
    life.keys[index].fields = fields;
    cursor.inflight = Some(CursorCommand::Back { index });
    life.keys[index].state = KeyState::Busy;
    life.send(cursor.conn, &argv);
}

/// The cursor writer's reply. A held reader's command counts where it landed,
/// a `DEL` answered `:1` or a move `+OK`, read before that reader's next
/// request is sent; the reader is then released (`CursorWriter::holds`).
fn cursor_read(life: &mut Life, cursor: &mut CursorWriter) {
    let Some(command) = cursor.inflight else { return };
    let Some(reply) = life.recv(cursor.conn) else { return };
    cursor.inflight = None;
    let index = match command {
        CursorCommand::Delete { index, .. } => {
            life.tally.cursor_deletes += u64::from(reply == b":1\r\n");
            index
        }
        CursorCommand::Move { index, .. } => {
            life.tally.cursor_moves += u64::from(reply == b"+OK\r\n");
            index
        }
        CursorCommand::Back { index } => index,
    };
    life.keys[index].state = life.state_after(index, KeyState::Live, &reply);
}

/// After the storm's readers: every moved document still owed goes back,
/// its reader's pages all read; past a wait's bound, `ql-stall`.
fn settle_cursor_writer(life: &mut Life, cursor: &mut CursorWriter) {
    for back in &mut cursor.back {
        back.after = None;
    }
    life.until("the cursor writer's moves back", super::WAIT_STEPS_MAX, |life| {
        cursor_read(life, cursor);
        if cursor.inflight.is_none() && cursor.back.is_empty() {
            return Some(());
        }
        cursor_send(life, cursor);
        None
    });
}

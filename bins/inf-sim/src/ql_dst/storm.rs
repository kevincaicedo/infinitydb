//! `m45-ql-storm`: statements paged across cells while writers overwrite,
//! create, delete and expire documents (W1 to W5, W8), a quiesced control in
//! the same life before and after (W7), and a fetch race in which a large
//! document is written again inside an open statement's range each step.

use inf_store::NsId;

use super::judge::{self, Ending, Open};
use super::lines::Class;
use super::statement::{Access, Fields, Projection, Residual, Statement};
use super::{Key, KeyClass, KeyState, LARGE_PAD, Life, QlReport, Writer, WriterKind};

const NS: &str = "qs";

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
            fetch_statements: 64,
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
/// on the page's last emitted item before the reader's next request; a moved
/// document is moved back later.
#[derive(Default)]
struct CursorWriter {
    conn: usize,
    inflight: Option<(usize, KeyState)>,
    back: Vec<(usize, Fields)>,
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
    keys(&mut life, scenario);
    let Some(ns) = life.setup(NS) else { return life.finish(&[]) };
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
    let fetched = life.tally;
    let least = [
        (
            "ql-pages",
            "storm statements of 2 pages or more drained",
            storm_tally.multi_page_drained,
            40,
        ),
        ("ql-pages", "items", fetched.items, 5_000),
        ("ql-pages", "fetched stubs", fetched.fetched_stubs, 8),
        ("ql-pages", "straddles", fetched.straddles, 8),
        ("ql-pages", "cursor deletes", fetched.cursor_deletes, 4),
        ("ql-pages", "cursor moves", fetched.cursor_moves, 4),
        ("ql-pages", "cursor writes", fetched.cursor_deletes + fetched.cursor_moves, 16),
        ("ql-pages", ".SCAN statements drained", fetched.scans_drained, 4),
    ];
    life.finish(&least)
}

fn delta(after: &super::Tally, before: &super::Tally) -> super::Tally {
    super::Tally {
        multi_page_drained: after.multi_page_drained - before.multi_page_drained,
        ..*after
    }
}

/// The life's keys: the large documents, the TTL class, the regular rest.
fn keys(life: &mut Life, scenario: &StormScenario) {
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
            fields = Fields { t: b'a', pad: LARGE_PAD, ..fields };
        }
        life.keys.push(Key { pk: pk.into_bytes(), class, state: KeyState::Absent, fields });
    }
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

/// A fetch-race statement: a named range with `t = 'a'` around one large
/// document another cell than the reader's owns, as its events name it, so
/// its fetch crosses the fabric; the range holds no other large document, and
/// the flip writers rewrite the one it holds.
fn draw_fetch(life: &mut Life, ns: NsId, reader_cell: usize) -> Statement {
    let foreign = |&i: &usize| {
        let k = &life.keys[i];
        let cell = life.shadow.history(ns, &k.pk).map(|h| h.cell);
        k.class == KeyClass::Large && (life.cells == 1 || cell != Some(reader_cell))
    };
    let large: Vec<usize> = (0..life.keys.len()).filter(foreign).collect();
    let target = large[life.draw(large.len() as u64) as usize];
    let p = life.keys[target].fields.p;
    let others = life.keys.iter().filter(|k| k.class == KeyClass::Large && k.fields.p != p);
    let below = others.clone().map(|k| k.fields.p).filter(|&q| q < p).max().unwrap_or(i64::MIN);
    let above = others.map(|k| k.fields.p).filter(|&q| q > p).min().unwrap_or(i64::MAX);
    let lo = (p - life.draw(50) as i64).max(below.saturating_add(1));
    let hi = (p + 1 + life.draw(50) as i64).min(above);
    life.flip_targets.push(vec![target]);
    if life.flip_targets.len() > 2 {
        life.flip_targets.remove(0);
    }
    let access = Access::Named { lo, hi };
    Statement {
        ns: NS,
        index: "by_p",
        access,
        residual: Residual::Equals(b'a'),
        projection: Projection::Rows,
        limit: None,
    }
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

/// The fetch race: two flip writers on each cell rewrite, a step each in
/// turn, an open statement's large document that cell owns.
fn fetch(life: &mut Life, scenario: &StormScenario, ns: NsId, readers: &mut [Reader]) {
    let commands = u64::from(scenario.fetch_statements) * 64;
    for cell in (0..usize::from(scenario.cells)).flat_map(|cell| [cell, cell]) {
        let conn = life.connect_ns(cell, NS);
        let kind = WriterKind::Flip;
        life.writers.push(Writer {
            conn,
            kind,
            remaining: commands,
            think: 0,
            think_max: 0,
            inflight: None,
        });
    }
    let racing_count = 2.min(readers.len());
    let racing = &mut readers[..racing_count];
    for reader in racing.iter_mut() {
        reader.done = 0;
    }
    let per_reader = scenario.fetch_statements.div_ceil(racing.len() as u32);
    drive(life, ns, racing, Phase::Fetch, per_reader, &mut None);
    for writer in &mut life.writers {
        writer.remaining = 0;
    }
    life.wait("the flip writer", super::WAIT_STEPS_MAX, |life| {
        life.writers.iter().all(|w| w.inflight.is_none())
    });
    life.writers.clear();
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
        for reader in readers.iter_mut() {
            send_next(life, ns, reader, kind, per_reader);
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
                draw_fetch(life, ns, cell)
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
/// later. The reader's next request waits 1 to 3 steps.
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
    let before = key.state;
    reader.think = 1 + life.draw(3) as u32;
    let argv = if life.draw(2) == 0 {
        life.tally.cursor_deletes += 1;
        vec![b"DEL".to_vec(), pk.clone()]
    } else {
        life.tally.cursor_moves += 1;
        let old = life.keys[index].fields;
        cursor.back.push((index, old));
        let fields = Fields { p: p + 1 + life.draw(40) as i64, ..old };
        life.keys[index].fields = fields;
        life.version(&pk, fields)
    };
    life.keys[index].state = KeyState::Busy;
    cursor.inflight = Some((index, before));
    life.send(cursor.conn, &argv);
}

/// A moved document goes back when the cursor writer is idle.
fn cursor_send(life: &mut Life, cursor: &mut CursorWriter) {
    if cursor.inflight.is_some() {
        return;
    }
    let Some(&(index, fields)) = cursor.back.first() else { return };
    if life.keys[index].state != KeyState::Live {
        return;
    }
    cursor.back.remove(0);
    let pk = life.keys[index].pk.clone();
    life.keys[index].fields = fields;
    let argv = life.version(&pk, fields);
    cursor.inflight = Some((index, KeyState::Live));
    life.keys[index].state = KeyState::Busy;
    life.send(cursor.conn, &argv);
}

fn cursor_read(life: &mut Life, cursor: &mut CursorWriter) {
    let Some((index, before)) = cursor.inflight else { return };
    let Some(reply) = life.recv(cursor.conn) else { return };
    cursor.inflight = None;
    life.keys[index].state = life.state_after(index, before, &reply);
}

fn settle_cursor_writer(life: &mut Life, cursor: &mut CursorWriter) {
    for _ in 0..super::WAIT_STEPS_MAX {
        if cursor.inflight.is_none()
            && cursor.back.iter().all(|(i, _)| life.keys[*i].state != KeyState::Live)
        {
            return;
        }
        cursor_send(life, cursor);
        if !life.step() {
            return;
        }
        cursor_read(life, cursor);
    }
}

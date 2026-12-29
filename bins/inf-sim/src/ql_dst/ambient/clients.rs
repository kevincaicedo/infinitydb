//! The storm's writers and readers. A write answered is a write its owner
//! applied, and one refused moved nothing there; a refusal needs a strike of
//! its own span. A reader's line needs a strike, or an index that did not serve,
//! moved or was absent inside it.

use inf_server::fault::REPLY_RECEIVER_REFUSED;
use inf_store::{NsId, fault as store};

use super::super::judge::{self, Ending, Open};
use super::super::lines::{Class, Line};
use super::super::shadow::{Segment, Write};
use super::super::statement::{Access, Fields, Projection, Residual, Statement};
use super::super::{Key, KeyClass, KeyState, Life, Page};
use super::NS;
use super::verbs::held_on;
use super::watch::Watch;

/// Tries of one page whose request a strike failed.
const PAGE_TRIES_MAX: u32 = 8;
/// The points whose strike refuses a write of memory.
const REFUSE_MEMORY: [&str; 3] =
    [store::IDX_RESERVE_REFUSE, store::IDX_SCRATCH_REFUSE, store::IDX_BACKING_REFUSE];

/// A write sent and unanswered.
#[derive(Debug)]
pub(super) struct Sent {
    pub(super) index: usize,
    /// The key as the harness knew it, its fields, and its last answered
    /// segment.
    before: KeyState,
    fields: Fields,
    pub(super) segment: Segment,
    write: Write,
    step: u64,
}

/// A writer: one command in flight, so a key has at most one.
#[derive(Debug, Default)]
pub(super) struct Writer {
    pub(super) conn: usize,
    pub(super) left: u32,
    pub(super) sent: Option<Sent>,
}

impl Writer {
    pub(super) fn send(&mut self, life: &mut Life, ns: NsId) {
        if self.sent.is_some() || self.left == 0 {
            return;
        }
        let Some((sent, argv)) = command(life, ns) else { return };
        self.left -= 1;
        self.sent = Some(sent);
        life.send(self.conn, &argv);
    }

    /// The write's reply: applied, and its key's owner opened its segment; or
    /// refused by a strike, and the owner holds what it held.
    pub(super) fn read(&mut self, life: &mut Life, ns: NsId, watch: &mut Watch) {
        if self.sent.is_none() {
            return;
        }
        let Some(mut reply) = life.recv(self.conn) else { return };
        let Some(sent) = self.sent.take() else { return };
        // The plant: a refused write is answered as an applied one is.
        if cfg!(inf_canary_ambient_refusal_reads_ok) && reply.starts_with(b"-") {
            reply = sent.write.success().to_vec();
        }
        let pk = life.keys[sent.index].pk.clone();
        let answered = reply == sent.write.success();
        let now = life.shadow.last(ns, &pk);
        let stands =
            if answered { sent.write.opened(sent.segment, now) } else { now == sent.segment };
        if !stands {
            let got = String::from_utf8_lossy(&reply).into_owned();
            let text = format!("{sent:?} of {pk:?} answered {got:?}, and its owner holds {now:?}");
            life.violations.push_named("amb-line", text);
        }
        if !answered {
            let struck = match reply.as_slice() {
                b"-OOM index reservation refused\r\n" => {
                    watch.strikes.spend(&REFUSE_MEMORY, sent.step)
                }
                b"-ERR index limit reached\r\n" => {
                    watch.strikes.spend(&[store::IDX_HEAP_FULL], sent.step)
                }
                _ => false,
            };
            if !struck {
                let got = String::from_utf8_lossy(&reply).into_owned();
                let text = format!("a write of {pk:?} answered {got:?} with no strike left");
                life.violations.push_named("amb-line", text);
            }
            if let Some(history) = life.shadow.history(ns, &pk) {
                watch.refused_write(history.cell);
            }
            life.keys[sent.index].fields = sent.fields;
        }
        life.keys[sent.index].state = life.state_after(sent.index, sent.before, &reply);
    }
}

/// A command drawn: an overwrite 35 %, a merge 25 %, a create 15 %, a `DEL`
/// 15 %, a `PEXPIRE` 10 %; the write as sent at this step, and its argv.
fn command(life: &mut Life, ns: NsId) -> Option<(Sent, Vec<Vec<u8>>)> {
    let now_ms = life.now_ms();
    let live = |state: KeyState| state == KeyState::Live;
    let gone = |state: KeyState| match state {
        KeyState::Absent => true,
        KeyState::Expiring(deadline) => deadline < now_ms,
        KeyState::Live | KeyState::Busy => false,
    };
    let draw = life.draw(100);
    let index = match draw {
        0..=59 if draw < 35 => life.pick(&[KeyClass::Regular], live),
        0..=59 => life.pick(&[KeyClass::Regular, KeyClass::Large], live),
        60..=74 => life.pick(&[KeyClass::Regular, KeyClass::Ttl], gone),
        75..=89 => life.pick(&[KeyClass::Regular], live),
        _ => life.pick(&[KeyClass::Ttl], live),
    }?;
    let Key { pk, state: before, fields, .. } = life.keys[index].clone();
    let segment = life.shadow.last(ns, &pk);
    let (write, argv) = match draw {
        35..=59 => {
            let t = if fields.t == b'a' { b'z' } else { b'a' };
            let merged = Fields { t, ..fields };
            life.keys[index].fields = merged;
            let (stamp, argv) = life.merge(&pk, merged);
            (Write::Version(stamp), argv)
        }
        75..=89 => (Write::Delete, life.delete(&pk)),
        90.. => {
            let ms = 10 + life.draw(191);
            (Write::ExpireIn(ms), life.expire(&pk, ms, false))
        }
        _ => {
            let mut drawn = super::small(life);
            let argv = life.version(&pk, &mut drawn);
            life.keys[index].fields = drawn;
            (Write::Version(drawn.seed), argv)
        }
    };
    life.keys[index].state = KeyState::Busy;
    Some((Sent { index, before, fields, segment, write, step: life.steps }, argv))
}

/// What a reader asked: a statement paged to its end, or its program.
#[derive(Debug)]
enum Asked {
    Page(Box<Open>),
    Explain(Statement),
}

#[derive(Default)]
pub(super) struct Reader {
    pub(super) conn: usize,
    pub(super) left: u32,
    think: u64,
    asked: Option<Asked>,
    /// The step the statement's first request was sent at, and the request
    /// in flight's.
    first: u64,
    sent: Option<u64>,
    tries: u32,
}

/// What it asked, and since when it waits.
impl std::fmt::Debug for Reader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let asked = match &self.asked {
            Some(Asked::Page(open)) => (open.statement.text(), open.pages),
            Some(Asked::Explain(statement)) => (statement.text(), 0),
            None => (Vec::new(), 0),
        };
        let (text, pages) = (String::from_utf8_lossy(&asked.0), asked.1);
        let Reader { conn, left, tries, sent, .. } = self;
        write!(f, "reader {conn}: {left} left, {text:?} page {pages}, try {tries}, sent {sent:?}")
    }
}

impl Reader {
    pub(super) fn new(conn: usize, left: u32) -> Reader {
        Reader { conn, left, ..Reader::default() }
    }

    pub(super) fn idle(&self) -> bool {
        self.asked.is_none()
    }

    pub(super) fn in_flight(&self) -> bool {
        self.sent.is_some()
    }

    /// Sends the open statement's next request, or a drawn statement's first.
    pub(super) fn send(&mut self, life: &mut Life, ns: NsId) {
        if self.sent.is_some() || (self.asked.is_none() && self.left == 0) {
            return;
        }
        if self.think > 0 {
            self.think -= 1;
            return;
        }
        if self.asked.is_none() {
            let statement = draw(life);
            self.left -= 1;
            self.tries = 0;
            self.first = life.steps;
            self.asked = Some(if life.draw(8) == 0 {
                Asked::Explain(statement)
            } else {
                let label = format!("reader {} at step {}", self.conn, self.first);
                Asked::Page(Box::new(Open::new(statement, ns, life.mark(), label)))
            });
        }
        self.sent = Some(life.steps);
        match self.asked.as_mut() {
            Some(Asked::Page(open)) => {
                let argv = open.argv();
                open.sent = life.send(self.conn, &argv);
            }
            Some(Asked::Explain(statement)) => {
                let argv = [b"INF.QL".to_vec(), b"EXPLAIN".to_vec(), statement.text()];
                life.send(self.conn, &argv);
            }
            None => {}
        }
    }

    pub(super) fn read(&mut self, life: &mut Life, watch: &mut Watch, pages_struck: &mut u64) {
        let Some(sent) = self.sent else { return };
        let Some(reply) = life.recv(self.conn) else { return self.closed(life, watch, sent) };
        self.sent = None;
        self.think = life.draw(4);
        match self.asked.take() {
            Some(Asked::Page(open)) => self.page(life, watch, (open, sent), &reply),
            Some(Asked::Explain(statement)) => {
                program(life, watch, (&statement, sent), &reply);
            }
            None => {}
        }
        *pages_struck += u64::from(watch.strikes.any() && Page::parse(&reply).is_some());
    }

    /// A page whose stream lost its receiver once a byte was served closes its
    /// connection (ADR-0249 D4), by a strike alone. The cursor sent is good on
    /// another.
    fn closed(&mut self, life: &mut Life, watch: &mut Watch, sent: u64) {
        if !life.conns[self.conn].closed(&life.node) {
            return;
        }
        if !watch.strikes.spend(&[REPLY_RECEIVER_REFUSED], sent) {
            life.violations.push_named("amb-line", format!("{self:?}: closed with no strike"));
        }
        let cell = life.conns[self.conn].cell();
        self.conn = life.connect(cell);
        self.sent = None;
        self.tries += 1;
        if self.tries > PAGE_TRIES_MAX {
            self.asked = None;
        }
    }

    /// A page judged (W1 to W5, W8). A line a strike put in a page's place
    /// leaves the cursor sent good, so the same request goes again.
    fn page(
        &mut self,
        life: &mut Life,
        watch: &mut Watch,
        (mut open, sent): (Box<Open>, u64),
        reply: &[u8],
    ) {
        let recv = life.mark();
        let line = super::super::lines::line_of(reply, NS, open.statement.index);
        let classes = classes(watch, &open.statement, (self.first, sent), line);
        let (tally, violations) = (&mut life.tally, &mut life.violations);
        let ending =
            judge::reply(&life.shadow, &mut open, (reply, &recv), &classes, (tally, violations));
        if open.statement.is_point()
            && let Some(page) = Page::parse(reply)
        {
            judge::point(&life.shadow, &open, &page, &recv, &mut life.violations);
        }
        let failed = matches!(ending, Some(Ending::Lined(line)) if line.point().is_some());
        if failed && self.tries < PAGE_TRIES_MAX {
            self.tries += 1;
            self.asked = Some(Asked::Page(open));
            return;
        }
        let Some(ending) = ending else {
            self.tries = 0;
            self.asked = Some(Asked::Page(open));
            return;
        };
        let (tally, violations) = (&mut life.tally, &mut life.violations);
        judge::ended(&life.shadow, &open, (ending, &recv), false, (tally, violations));
    }
}

/// The reply of a statement of one page: a page, or a line with its cause.
pub(super) fn judged(
    life: &mut Life,
    watch: &mut Watch,
    (mut open, sent): (Open, u64),
    reply: &[u8],
) {
    let recv = life.mark();
    let line = super::super::lines::line_of(reply, NS, open.statement.index);
    let classes = classes(watch, &open.statement, (sent, sent), line);
    let (tally, violations) = (&mut life.tally, &mut life.violations);
    let ending =
        judge::reply(&life.shadow, &mut open, (reply, &recv), &classes, (tally, violations));
    if let Some(ending) = ending {
        let (tally, violations) = (&mut life.tally, &mut life.violations);
        judge::ended(&life.shadow, &open, (ending, &recv), false, (tally, violations));
    }
}

/// The classes a line of this request is judged by: each needs its cause in
/// the span. A strike's line spends it.
fn classes(
    watch: &mut Watch,
    statement: &Statement,
    (first, sent): (u64, u64),
    line: Option<Line>,
) -> Vec<Class> {
    let mut classes = Vec::new();
    if let Some(point) = line.and_then(Line::point)
        && watch.strikes.spend(&[point], sent)
    {
        classes.push(Class::Struck);
    }
    if watch.absent(statement.index, sent) {
        classes.push(Class::Absent);
    }
    if watch.closed(statement.index, sent) {
        classes.push(Class::Closed);
    }
    if watch.moved(statement.index, first) {
        classes.push(Class::MovedServing);
    }
    classes
}

/// `EXPLAIN`'s program names the index as some cell held it in the span, or
/// is a line the statement itself might answer.
fn program(life: &mut Life, watch: &mut Watch, (statement, sent): (&Statement, u64), reply: &[u8]) {
    let text = String::from_utf8_lossy(reply).into_owned();
    let line = super::super::lines::line_of(reply, NS, statement.index);
    let classes = classes(watch, statement, (sent, sent), line);
    let indexed = matches!(
        statement.access,
        Access::Named { .. } | Access::Path { .. } | Access::Text { .. }
    );
    let legal = match line {
        Some(line) => super::super::lines::allowed(&classes, false, line),
        None if !indexed => reply.starts_with(b"$"),
        None => {
            let moved = watch.moved(statement.index, sent);
            let named = (0..usize::from(life.cells)).any(|cell| {
                held_on(watch, cell, statement.index).is_some_and(|held| {
                    text.contains(&format!("index={} gen={} ", held.id.0, held.generation))
                })
            });
            reply.starts_with(b"$") && (moved || named)
        }
    };
    if !legal {
        let asked = String::from_utf8_lossy(&statement.text()).into_owned();
        life.violations.push_named("amb-catalog", format!("EXPLAIN {asked:?}: {text:?}"));
    }
}

/// A statement drawn: a named range 30 %, a path range 15 %, a count 15 %, a
/// `LIMIT` 10 %, a point 10 %, an equality on the long string 10 %, `.SCAN`
/// 10 %.
fn draw(life: &mut Life) -> Statement {
    let nth = life.draw(FORMS as u64) as usize;
    form(life, nth)
}

/// The forms' draws, by their share: each form is some number below this.
pub(super) const FORMS: usize = 20;

pub(super) fn form(life: &mut Life, nth: usize) -> Statement {
    let width = 60 + life.draw(700) as i64;
    let lo = life.draw((1_000 - width) as u64) as i64;
    let hi = lo + width;
    let index = life.draw(life.keys.len() as u64) as usize;
    let Key { pk, fields, .. } = life.keys[index].clone();
    let base = Statement {
        ns: NS,
        index: "by_p",
        access: Access::Named { lo, hi },
        residual: Residual::None,
        projection: Projection::Rows,
        limit: None,
    };
    match nth {
        0..=5 => Statement { residual: Residual::Equals(b'a'), ..base },
        6..=8 => Statement { access: Access::Path { lo, hi }, ..base },
        9..=11 => {
            Statement { residual: Residual::Differs(b'b'), projection: Projection::Count, ..base }
        }
        12 | 13 => Statement { limit: Some(1 + life.draw(250) as u32), ..base },
        14 => Statement { access: Access::Point { pk }, ..base },
        15 => Statement { access: Access::Point { pk }, projection: Projection::Count, ..base },
        16 | 17 => {
            let access = Access::Text { byte: fields.pad_byte(), len: fields.pad.min(200) };
            Statement { index: "by_x", access, ..base }
        }
        18 => Statement { access: Access::Scan, residual: Residual::Equals(b'a'), ..base },
        _ => Statement { access: Access::Scan, projection: Projection::Count, ..base },
    }
}

/// A count over most of `by_p`.
pub(super) fn statement_count(life: &mut Life) -> Statement {
    let lo = life.draw(200) as i64;
    let access = Access::Named { lo, hi: 1_000 };
    Statement {
        ns: NS,
        index: "by_p",
        access,
        residual: Residual::Differs(b'b'),
        projection: Projection::Count,
        limit: None,
    }
}

//! `impl CellPlane for ServerPlane` — the reactor-facing loop: completion
//! handling, timers, PARSE+EXECUTE, FABRIC-IN, MAINTAIN, and the park/seal/
//! respond hooks. Nothing here holds a lease across a suspension (L6).

use super::stream_budget::StallMs;
use super::stream_consumer::step_pass;
use super::*;

/// PARSE's staged fast-path batch (M2.5 Phase H, ADR-0029 lever 2) over
/// one take of the inbox: flushed at each barrier and at each buffer's end.
struct Staging<'s> {
    enabled: bool,
    stage: &'s mut Vec<StagedParse>,
    bytes: &'s mut Vec<u8>,
    /// The staged commands' receivers, and the next ones' (ADR-0249 D8):
    /// spent with the stage.
    run: ReplyRun,
}

impl Staging<'_> {
    fn flush<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
        &mut self,
        shared: &Shared<O, F>,
        origin: ExecOrigin,
        conn_cx: &mut ConnCx,
        out: &mut ReplySink<'_>,
    ) {
        let run = core::mem::take(&mut self.run);
        flush_parse_stage(shared, self.stage, self.bytes, origin, conn_cx, (out, run));
    }
}

/// Where a reply PARSE writes goes: `Out`, the one borrow of the slot's
/// account PARSE takes, when the pump owes the connection nothing; else
/// `Owed`, behind the replies owed before it.
enum ReplyRoute<'r, 'a> {
    Out(&'r mut ReplySink<'a>),
    Owed,
}

/// One connection's feeds: the slot's sink, whether the pump owed the
/// connection a reply when they began, and the queue they defer to.
struct ParseInto<'a> {
    sink: Sink<'a>,
    pump_busy: bool,
    queue: &'a mut ConnQueue,
    /// Canary: the feed runs no admit test ([`untested`], `false` in a plain build).
    untested: bool,
}

impl<'a> ParseInto<'a> {
    /// Whether a frame parsed now defers: the pump owes the connection a
    /// reply, or a command of these feeds deferred. A parked pump's queue
    /// was empty when they began.
    fn defers(&self) -> bool {
        self.pump_busy || !self.queue.is_empty()
    }

    /// The reader's admit test, before each frame (ADR-0229 D7): a frame
    /// that would defer behind a queue at a high water is not read.
    fn stops(&mut self) -> bool {
        if NO_TEST_PLANTED && self.untested {
            return false;
        }
        self.defers() && self.queue.at_high_water()
    }

    /// The reply route, read by the three writes PARSE makes (an inline
    /// command, `-LOADING`, a protocol error): `Owed` while the pump owes
    /// the connection a reply or a command of these feeds deferred, else
    /// the sink. Returns it beside the queue the feeds fill.
    fn route(&mut self) -> (ReplyRoute<'_, 'a>, &mut ConnQueue) {
        let owed = self.defers();
        let route = match &mut self.sink {
            Sink::Out(out) if !owed => ReplyRoute::Out(out),
            Sink::Out(_) | Sink::Owed => ReplyRoute::Owed,
        };
        (route, self.queue)
    }

    /// Canary: the reply is written into the lent output whatever the route.
    #[cfg(inf_canary_parse_reply_around_queue)]
    fn around_queue(&mut self) -> (ReplyRoute<'_, 'a>, &mut ConnQueue) {
        let route = match &mut self.sink {
            Sink::Out(out) => ReplyRoute::Out(out),
            Sink::Owed => ReplyRoute::Owed,
        };
        (route, self.queue)
    }
}

/// Whether the build plants a feed with no admit test.
const NO_TEST_PLANTED: bool = cfg!(any(
    inf_canary_stopped_reader_parses,
    inf_canary_closing_parse_unadmitted,
    inf_canary_active_parse_unadmitted,
    inf_canary_resume_carry_untested
));

/// Canaries: the feeds with no admit test, a stopped reader's buffer, a reader's whose stream
/// ended, an active slot's buffer, and the pass's first, its carry.
fn untested(stopped: bool, ended: bool, pass: bool) -> bool {
    (cfg!(inf_canary_stopped_reader_parses) && stopped)
        || (cfg!(inf_canary_closing_parse_unadmitted) && ended)
        || (cfg!(inf_canary_active_parse_unadmitted) && !ended && !pass)
        || (cfg!(inf_canary_resume_carry_untested) && pass)
}

/// The bytes a reader that is not open kept of a buffer.
fn note_kept(node: &NodeInfo, stash_bytes: usize, moved_bytes: u64) {
    node.conn_stash_bytes_max.set(node.conn_stash_bytes_max.get().max(stash_bytes as u64));
    node.conn_stash_bytes_moved.set(node.conn_stash_bytes_moved.get() + moved_bytes);
}

/// A buffer a stash refused, so its connection closes.
fn note_refused(node: &NodeInfo, refusal: StashRefusal) {
    let count = match refusal {
        StashRefusal::PastBound => &node.conn_stash_closes,
        StashRefusal::Allocator => &node.conn_stash_alloc_refused,
    };
    count.set(count.get() + 1);
}

/// What one feed did: its commands, and where it ended.
struct Fed {
    commands: u32,
    end: FeedEnd,
}

/// Where a feed ended. The parser's carry keeps what it did not read.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FeedEnd {
    /// Its bytes ran out, a partial frame carried.
    RanOut,
    /// The queue admitted no frame: the reader stops.
    Stopped,
    /// A `QUIT` or a protocol error: the slot is marked.
    Marked,
}

/// What the resume pass did at one slot.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Visit {
    /// The slot's reader stopped, ran out or ended, or none was resuming.
    Done,
    /// The pass met its budget there, the reader still Resuming.
    Cut,
}

/// Whether a parsed command lets the buffer go on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Flow {
    Next,
    Quit,
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// The everysec role's delivery: the durable plane's tick, then the
    /// successor a second on from the delivery's time (the tick schedules
    /// from the current injected time; no missed tick is caught up).
    fn everysec_tick<'n>(&self, cx: &mut LoopCx<'_>, notice: &'n TimerNotice) -> TimerOutcome<'n> {
        {
            let mut durable = self.shared.durable.borrow_mut();
            let Some(cell) = durable.as_mut() else { return TimerOutcome::Complete };
            cell.on_everysec_tick();
        }
        // Canary: the tick hands back no successor, so it runs once.
        if cfg!(inf_canary_everysec_no_successor) {
            return TimerOutcome::Complete;
        }
        let deadline = cx.now.saturating_add(Nanos::from_secs(1));
        let next = cx
            .timers()
            .successor(notice, deadline)
            .expect("the everysec successor arms inside the clock's range");
        TimerOutcome::Successor(next)
    }

    /// The tier-file retirement role's delivery (ADR-0154 A1): one compare
    /// of the latest retry's due with the turn, no I/O. A later due is the
    /// successor's deadline; else every retry is due and this iteration's
    /// walk offers them. A refused successor leaves the role Idle, the
    /// retries offered at the first turn past their due.
    fn tier_retire_tick<'n>(
        &self,
        cx: &mut LoopCx<'_>,
        notice: &'n TimerNotice,
    ) -> TimerOutcome<'n> {
        let due = self.shared.tier.borrow().as_ref().and_then(|tier| tier.retire_role_due(cx.now));
        let Some(due) = due else { return TimerOutcome::Complete };
        match cx.timers().successor(notice, due) {
            Ok(next) => TimerOutcome::Successor(next),
            Err(_) => TimerOutcome::Complete,
        }
    }

    /// The scan pace's delivery (ADR-0241 D6): the oldest parked `.SCAN` leg
    /// walks if a token exists, its reply to its origin, and the successor
    /// is armed for the next token while a leg is still parked. A refused
    /// successor is owed to MAINTAIN, which arms it.
    #[cfg(feature = "query")]
    fn scan_pace_tick<'n>(&self, cx: &mut LoopCx<'_>, notice: &'n TimerNotice) -> TimerOutcome<'n> {
        self.shared.now.set(cx.now);
        let Some(deadline) = self.shared.scan.fire(&self.shared, cx.now) else {
            return TimerOutcome::Complete;
        };
        match cx.timers().successor(notice, deadline) {
            Ok(next) => TimerOutcome::Successor(next),
            Err(_) => {
                self.shared.scan.owe_arm(deadline);
                TimerOutcome::Complete
            }
        }
    }

    /// A build with no query surface arms no scan pace.
    #[cfg(not(feature = "query"))]
    fn scan_pace_tick<'n>(&self, _: &mut LoopCx<'_>, _: &'n TimerNotice) -> TimerOutcome<'n> {
        debug_assert!(false, "a build with no query surface never arms the scan pace");
        TimerOutcome::Complete
    }

    fn arm_initial_listener(&mut self, cx: &mut LoopCx<'_>) -> bool {
        use crate::cache_boot::CacheBootStatus;

        match self.shared.node.cache_boot.status() {
            CacheBootStatus::Pending => return false,
            CacheBootStatus::Failed => {
                self.boot_error.get_or_insert_with(|| {
                    std::io::Error::other("a peer failed its cache or plane build before admission")
                });
                return false;
            }
            CacheBootStatus::Ready => {}
        }
        self.started = true;
        // The listener owns the reserved slot, outside the connection slab.
        cx.push(IoOp::AcceptArm {
            listener: self.listener,
            token: CompletionToken::new(TokenClass::Accept, CONN_SLOT_CAP, 0),
        });
        true
    }

    /// The turn's cold delivery (ADR-0181 R1, R2) from the iteration's
    /// allowance: the cold handle is cloned under a short tier borrow, which
    /// is released before any gate wake or orphan cleanup runs, and the
    /// allowance is lent only when the host holds ready delivery, so an
    /// iteration with nothing ready builds no turn. Out of line, so a cell
    /// with no cold engine carries none of it in its iteration
    /// (`inf-runtime`'s `cold_path` bench, its server-shaped reactor legs).
    /// Wakes each parked peer pump whose queue FABRIC-IN filled (ADR-0177
    /// D2): the flag clears in the step that wakes, and the pump reads
    /// its queue in the poll that follows, so no wake is lost. Owner-side
    /// `always` applies (ADR-0015 D6): the fabric reply is deferred, and the
    /// cell's one `gated` task publishes every reply the watermark covers
    /// (flushed by the next FABRIC-OUT). Tiered and paced applies run on
    /// each origin's FIFO pump; fabric-origin `PUBLISH`es fan out on the
    /// owner pump, one long-lived task over the origins' FIFOs.
    fn wake_peer_pumps(&self, cx: &mut LoopCx<'_>) {
        let Some(Some(pumps)) = self.shared.peer_pumps.get() else {
            return;
        };
        if self.shared.gated_pump_parked.get() && self.shared.gated.waits() {
            self.shared.gated_pump_parked.set(false);
            let _ = cx.executor.wake(pumps.gated);
        }
        {
            let queues = self.shared.ns_applies.borrow();
            if queues.waits() {
                let mut pumps_now = self.shared.ns_pumps.borrow_mut();
                for origin in queues.origins_waiting() {
                    let now = &mut pumps_now[usize::from(origin.0)];
                    if *now == PumpState::Idle {
                        *now = PumpState::Runs;
                        let _ = cx.executor.wake(pumps.ns_apply(self.shared.cell, origin));
                    }
                }
            }
        }
        if self.shared.pub_pump_parked.get() && self.shared.owner_pubs.borrow().waits() {
            self.shared.pub_pump_parked.set(false);
            let _ = cx.executor.wake(pumps.owner_pub);
        }
    }

    /// One inbox entry, by PARSE's one match on its slot: the four states
    /// that hold a reader (Active, and Flushing, Closing and Draining
    /// `Peer`) parse it by one function, the rest release it (ADR-0196 D1,
    /// D2, A1.1). A reader that is not open keeps the buffer's bytes in its
    /// stash instead (ADR-0229 D7). A closing or draining reader's inline
    /// replies render into a recycled buffer, discarded at the entry's end:
    /// the slot holds no `out`. Returns the commands parsed.
    fn parse_entry(
        &mut self,
        cx: &mut LoopCx<'_>,
        key: ConnKey,
        buf: BufferId,
        len: u32,
        staging: &mut Staging<'_>,
    ) -> u32 {
        // The parked pump to wake once the deferred commands are queued.
        let mut wake_pump: Option<TaskId> = None;
        let mut dropped_out: Option<OpenReply> = None;
        let mut refused = false;
        let node = &self.shared.node;
        let (commands, draining) = {
            let mut conns = self.shared.conns.borrow_mut();
            let Some(conn) = conns.get_mut(key) else { return 0 };
            conn.touch_link(cx.now);
            let ended = !matches!(conn.slot(), ConnSlot::Active { .. });
            let make_sink = || OpenReply::new(self.shared.take_reply_buf());
            let Some(target) = conn.parse_target(&mut dropped_out, make_sink) else {
                return 0;
            };
            let ParseTarget { reader, cx: conn_cx, queue, sink, pump_busy, draining } = target;
            let data = &cx.pool.bytes(buf)[..len as usize];
            let untested = untested(!reader.is_open(), ended, false);
            let stash_bound = cx.pool.capacity() * cx.pool.buf_size();
            let commands = match reader.take(data, stash_bound) {
                Received::Parse(parser) => {
                    let mut into = ParseInto { sink, pump_busy, queue, untested };
                    let fed = self.feed_parser(key, parser, conn_cx, &mut into, data, staging);
                    wake_pump = self.settle_feeds(cx, key, conn, fed.end);
                    fed.commands
                }
                Received::Kept { moved_bytes } => {
                    note_kept(node, reader.stash_bytes(), moved_bytes);
                    0
                }
                Received::Refused(refusal) => {
                    note_refused(node, refusal);
                    refused = true;
                    0
                }
            };
            (commands, draining)
        };
        if let Some(out) = dropped_out {
            self.shared.recycle_reply_buf(out.finish().into_bytes());
        }
        if draining {
            node.closed_reader_entries.set(node.closed_reader_entries.get() + 1);
        }
        if refused {
            self.close_on_stash(cx, key);
        }
        if let Some(pump) = wake_pump {
            let _ = cx.executor.wake(pump);
        }
        commands
    }

    /// The slot's step once its feeds returned, the last at `end`: a stop
    /// disarms the receive and a `QUIT` or a protocol error marks the slot.
    /// Returns the parked pump to wake for the commands they queued: the
    /// flag clears in this step, and the pump reads its queue in the poll
    /// the wake queues.
    fn settle_feeds(
        &self,
        cx: &mut LoopCx<'_>,
        key: ConnKey,
        conn: &mut Conn,
        end: FeedEnd,
    ) -> Option<TaskId> {
        let node = &self.shared.node;
        match end {
            FeedEnd::RanOut => {}
            FeedEnd::Stopped => {
                node.conn_stops.set(node.conn_stops.get() + 1);
                if let Some(fd) = conn.stop_reader() {
                    cx.push(IoOp::RecvDisarm { fd });
                    node.conn_recv_disarms.set(node.conn_recv_disarms.get() + 1);
                }
            }
            FeedEnd::Marked => {
                if conn.mark(self.shared.step_at(key)) {
                    self.shared.mark_rearms.borrow_mut().push(key);
                }
            }
        }
        node.conn_queue_bytes_max.set(node.conn_queue_bytes_max.get().max(conn.queue.bytes()));
        if let Some(link) = conn.link_mut() {
            link.note_charge(node);
        }
        // Canary: the command is queued and its parked pump is never woken,
        // so the client waits for a reply nothing makes.
        if conn.queue.is_empty() || cfg!(inf_canary_parked_pump_not_woken) {
            return None;
        }
        conn.take_parked_pump()
    }

    /// PARSE's resume pass, owed by the pump's pop that resumed a reader or
    /// by a pass its budget cut (ADR-0229 D7): one lap of the slab from the
    /// cursor, each resuming reader fed its carry, then its stash, before the
    /// inbox hands it a later byte. At [`crate::limits::CONN_RESUME_PASS_BYTES`]
    /// the cursor stays on the reader it cut and the next PARSE goes on there,
    /// so a reader waits at most the passes the ones ahead of it take.
    fn resume_pass(&self, cx: &mut LoopCx<'_>, staging: &mut Staging<'_>) {
        let indices = self.shared.conns.borrow().indices();
        let begin = self.shared.resume_cursor.get();
        let mut spend = ResumeSpend::default();
        let mut cut = false;
        for step in 0..indices {
            let index = (begin + step) % indices;
            if self.resume_slot(cx, index, &mut spend, staging) == Visit::Cut {
                // Canary: the cursor stays where the pass its budget cut began.
                let next = if cfg!(inf_canary_resume_cursor_unmoved) { begin } else { index };
                self.shared.resume_cursor.set(next);
                // Canary: a pass its budget cut leaves the next one unowed.
                self.shared.resume_owed.set(!cfg!(inf_canary_resume_budget_unowed));
                cut = true;
                break;
            }
        }
        let node = &self.shared.node;
        node.resume_passes.set(node.resume_passes.get() + 1);
        node.resume_laps.set(node.resume_laps.get() + u64::from(!cut));
        node.resume_visits.set(node.resume_visits.get() + spend.visits);
        node.resume_pass_bytes_max.set(node.resume_pass_bytes_max.get().max(spend.fed_bytes()));
    }

    /// The pass at one slot: its reader, if it is resuming, parses its carry
    /// and then its stash a receive buffer at a time, until the queue stops
    /// it, a frame marks the slot, the pass meets its budget, or its bytes
    /// run out and the receive is armed again.
    fn resume_slot(
        &self,
        cx: &mut LoopCx<'_>,
        index: usize,
        spend: &mut ResumeSpend,
        staging: &mut Staging<'_>,
    ) -> Visit {
        let mut dropped_out: Option<OpenReply> = None;
        let mut commands = 0;
        spend.visits += 1;
        let (visit, wake_pump) = {
            let mut conns = self.shared.conns.borrow_mut();
            let Some(key) = conns.key_at(index) else { return Visit::Done };
            let Some(conn) = conns.get_mut(key) else { return Visit::Done };
            if !conn.is_resuming() {
                return Visit::Done;
            }
            let ended = !matches!(conn.slot(), ConnSlot::Active { .. });
            let make_sink = || OpenReply::new(self.shared.take_reply_buf());
            let Some(target) = conn.parse_target(&mut dropped_out, make_sink) else {
                return Visit::Done;
            };
            let ParseTarget { reader, cx: conn_cx, queue, sink, pump_busy, draining: _ } = target;
            let mut into =
                ParseInto { sink, pump_busy, queue, untested: untested(false, ended, true) };
            let mut at = ResumeAt::Carry;
            let (visit, end) = loop {
                match reader.next_feed(&mut at, spend, cx.pool.buf_size()) {
                    ResumeFeed::Cut => break (Visit::Cut, FeedEnd::RanOut),
                    ResumeFeed::RanOut => {
                        if let Some(fd) = conn.open_reader() {
                            cx.push(IoOp::RecvArm {
                                fd,
                                token: Self::token(TokenClass::Recv, key),
                            });
                        }
                        break (Visit::Done, FeedEnd::RanOut);
                    }
                    ResumeFeed::Feed(parser, data) => {
                        cx.note_feed();
                        let fed = self.feed_parser(key, parser, conn_cx, &mut into, data, staging);
                        #[cfg(inf_canary_resume_carry_untested)]
                        {
                            into.untested = false;
                        }
                        commands += fed.commands;
                        if fed.end != FeedEnd::RanOut {
                            break (Visit::Done, fed.end);
                        }
                    }
                }
            };
            (visit, self.settle_feeds(cx, key, conn, end))
        };
        if let Some(out) = dropped_out {
            self.shared.recycle_reply_buf(out.finish().into_bytes());
        }
        if let Some(pump) = wake_pump {
            let _ = cx.executor.wake(pump);
        }
        cx.charge(GroupClass::Foreground, commands);
        visit
    }

    /// One feed of a slot's parser, the one function every parsing state and
    /// the resume pass run (L13), the admit test before each frame: inline
    /// commands execute into `out`, deferred ones queue behind the first
    /// that must defer, and a `QUIT` or a protocol error ends the feed
    /// (Redis discards what follows either). The iterator's drop keeps the
    /// bytes a stop left unread in the parser's carry.
    fn feed_parser(
        &self,
        key: ConnKey,
        parser: &mut ConnParser,
        conn_cx: &mut ConnCx,
        into: &mut ParseInto<'_>,
        data: &[u8],
        staging: &mut Staging<'_>,
    ) -> Fed {
        let origin = ExecOrigin::Conn(key.slot, key.generation);
        let mut fed = Fed { commands: 0, end: FeedEnd::RanOut };
        let mut iter = parser.feed(data);
        loop {
            // Canary: the test runs once a feed, after its last frame.
            if into.stops() && !cfg!(inf_canary_reader_admits_per_buffer) {
                fed.end = FeedEnd::Stopped;
                break;
            }
            // Matched where it is returned: a binding first moves each frame's argument views
            // once more.
            match iter.next() {
                None => break,
                Some(Parsed::Command(argv) | Parsed::Inline(argv)) => {
                    fed.commands += 1;
                    if self.run_parsed(&argv, conn_cx, into, origin, staging) == Flow::Quit {
                        fed.end = FeedEnd::Marked;
                        break;
                    }
                }
                Some(Parsed::Incomplete) => {}
                Some(Parsed::ProtocolError(e)) => {
                    // Display, not Debug: the Redis phrasing the compat
                    // harness diffs.
                    let error = format!("ERR Protocol error: {e}");
                    self.parse_reply(conn_cx, into, origin, staging, &error);
                    fed.end = FeedEnd::Marked;
                    break;
                }
            }
        }
        // End of the feed: the staged batch executes with its record
        // lines prefetched across the whole batch.
        if let (ReplyRoute::Out(out), _) = into.route() {
            staging.flush(&self.shared, origin, conn_cx, out);
        }
        // The stage is the cell's: a command left in it would write its reply
        // into the next connection's output (ADR-0229 D8). One compare a feed.
        assert!(
            staging.stage.is_empty(),
            "parse-stage-left: a feed ended with a command of its connection staged"
        );
        drop(iter);
        if cfg!(inf_canary_reader_admits_per_buffer) && fed.end == FeedEnd::RanOut && into.stops() {
            fed.end = FeedEnd::Stopped;
        }
        // Canary: a stop drops the bytes it left unread.
        if cfg!(inf_canary_stop_drops_tail) && fed.end == FeedEnd::Stopped {
            *parser = ConnParser::new(parser.limits());
        }
        let node = &self.shared.node;
        let carry = parser.buffered() as u64;
        node.conn_carry_bytes_max.set(node.conn_carry_bytes_max.get().max(carry));
        fed
    }

    /// One parsed command: refused while loading, deferred to the pump,
    /// staged, or executed inline.
    fn run_parsed(
        &self,
        argv: &ArgvRef<'_>,
        conn_cx: &mut ConnCx,
        into: &mut ParseInto<'_>,
        origin: ExecOrigin,
        staging: &mut Staging<'_>,
    ) -> Flow {
        let meta = lookup(argv.arg(0));
        if self.loading_refuses(meta) {
            self.parse_reply(
                conn_cx,
                into,
                origin,
                staging,
                "LOADING Redis is loading the dataset in memory",
            );
            return Flow::Next;
        }
        let (route, queue) = into.route();
        let out = match route {
            ReplyRoute::Out(out) => out,
            ReplyRoute::Owed => {
                queue.push(Queued::Command(OwnedCmd::from_argv_into(
                    argv,
                    self.shared.take_cmd_buf(),
                )));
                return Flow::Next;
            }
        };
        // Named-namespace commands always ride the pump: durable
        // acks suspend, staging admission may park, and emission lives
        // there — one `Option` load on the memory fast path.
        if conn_cx.ns.named().is_some() || conn_cx.ns.unavailable() || self.needs_fabric(argv) {
            // Pump replies emit after the fast-path replies already in
            // `out` — flush so the staged batch keeps its pipeline position.
            staging.flush(&self.shared, origin, conn_cx, out);
            queue.push(Queued::Command(OwnedCmd::from_argv_into(argv, self.shared.take_cmd_buf())));
            return Flow::Next;
        }
        let grant = if staging.enabled && parse_stageable(meta, argv) {
            if let Some(receiver) = self.staged_receiver(conn_cx, out, origin, staging) {
                self.stage_parsed(meta, argv, conn_cx, (staging, receiver));
                return Flow::Next;
            }
            None
        } else {
            staging.flush(&self.shared, origin, conn_cx, out);
            Self::reserve_reply(out)
        };
        // The stage is empty: nothing runs behind a command the pump holds.
        let Some(grant) = grant else {
            queue.push(Queued::Command(OwnedCmd::from_argv_into(argv, self.shared.take_cmd_buf())));
            return Flow::Next;
        };
        self.execute_inline(meta, argv, conn_cx, (out, grant), origin)
    }

    /// The receiver of a reply PARSE writes itself (ADR-0249 D8), the stage
    /// empty; `None` for a command the pump holds from its queue.
    #[must_use = "a promised receiver returns to its connection's account"]
    #[inline]
    fn reserve_reply(out: &mut ReplySink<'_>) -> Option<ReplyGrant> {
        out.reserve(Wants::ONE).ok()
    }

    /// The receiver of a command about to be staged, from the stage's run.
    /// A spent run executes the stage first, its receivers spent on replies
    /// that may leave room, and the next one is promised. `None`, the stage
    /// empty, where none fits.
    #[must_use = "a promised receiver returns to its connection's account"]
    #[inline]
    fn staged_receiver(
        &self,
        conn_cx: &mut ConnCx,
        out: &mut ReplySink<'_>,
        origin: ExecOrigin,
        staging: &mut Staging<'_>,
    ) -> Option<Spent> {
        if let Some(receiver) = staging.run.take() {
            return Some(receiver);
        }
        // Canary: the stage is left standing behind a command it queued.
        if cfg!(inf_canary_reply_stage_left_standing) && !staging.stage.is_empty() {
            return None;
        }
        staging.flush(&self.shared, origin, conn_cx, out);
        staging.run = out.reserve_run();
        staging.run.take()
    }

    /// A reply PARSE writes itself, `-LOADING` or a protocol error, by the
    /// route: into `out` after the staged batch when the pump owes the
    /// connection nothing, else rendered once into a recycled buffer and
    /// queued behind the replies owed before it, so it leaves in pipeline
    /// order. A closing or draining parser's reply is dropped: the slot
    /// writes no `out`, so the route is not read.
    fn parse_reply(
        &self,
        conn_cx: &mut ConnCx,
        into: &mut ParseInto<'_>,
        origin: ExecOrigin,
        staging: &mut Staging<'_>,
        error: &str,
    ) {
        if let Sink::Out(ReplySink::Dropped(_)) = into.sink {
            return;
        }
        #[cfg(inf_canary_parse_reply_around_queue)]
        let (route, queue) = into.around_queue();
        #[cfg(not(inf_canary_parse_reply_around_queue))]
        let (route, queue) = into.route();
        let granted = match route {
            ReplyRoute::Out(out) => {
                staging.flush(&self.shared, origin, conn_cx, out);
                Self::reserve_reply(out).map(|grant| (out, grant))
            }
            ReplyRoute::Owed => None,
        };
        match granted {
            Some((out, grant)) => {
                out.write(grant, |reply| RespWriter::new(reply, conn_cx.proto).error(error));
            }
            None => {
                let mut reply = OpenReply::new(self.shared.take_reply_buf());
                RespWriter::new(reply.reply(), conn_cx.proto).error(error);
                queue.push(Queued::Reply(reply.finish()));
                let node = &self.shared.node;
                node.parse_replies_queued.set(node.parse_replies_queued.get() + 1);
            }
        }
    }

    /// M2-S15 `-LOADING` gate: while the node loads, only LOADING-flagged
    /// commands run; the rest answer exactly Redis's error (oracle capture
    /// artifact). Unknown commands keep their normal error — Redis
    /// resolves the command first. The board re-check serves commands that
    /// arrive in the same iteration the last cell flips ready.
    fn loading_refuses(&self, meta: Option<&inf_wire::CommandMeta>) -> bool {
        if !self.shared.loading.get()
            || meta.is_none_or(|meta| meta.flags.contains(CmdFlags::LOADING))
        {
            return false;
        }
        if self.loading_board.as_deref().is_some_and(RecoveryBoard::all_ready) {
            self.shared.loading.set(false);
            return false;
        }
        true
    }

    /// M2.5 Phase H (ADR-0029 lever 2): stages the fast-path command — flat
    /// argv copy + key hash + phase-1 index-line prefetch; the batch
    /// executes at the next barrier or end of buffer with its record lines
    /// prefetched.
    fn stage_parsed(
        &self,
        meta: Option<&'static inf_wire::CommandMeta>,
        argv: &ArgvRef<'_>,
        conn_cx: &ConnCx,
        (staging, receiver): (&mut Staging<'_>, Spent),
    ) {
        let expiry = asks_for_expiry(argv.len());
        let (hash, has_key) = match argv.len() >= 2 {
            true => {
                let hash = self.shared.hasher.hash(argv.arg(1));
                if let Some(store) = self.shared.store.borrow().db(usize::from(conn_cx.db)) {
                    store.prefetch(hash);
                    if expiry {
                        store.prefetch_expiry(hash);
                    }
                }
                (hash, true)
            }
            false => (0, false),
        };
        let cleared = !staging.stage.is_empty() || staging.bytes.is_empty();
        debug_assert!(cleared, "stage-bytes-kept: a flush left its commands' bytes");
        let off = stage_argv_block_argv(staging.bytes, argv);
        staging.stage.push(StagedParse { off, hash, has_key, expiry, meta, receiver });
    }

    /// An inline command executed into `out`: `Flow::Quit` when it was
    /// `QUIT`, which stops the buffer (Redis discards anything pipelined
    /// after `QUIT`); the slot is marked and closes once the `+OK` flushed.
    fn execute_inline(
        &self,
        meta: Option<&'static inf_wire::CommandMeta>,
        argv: &ArgvRef<'_>,
        conn_cx: &mut ConnCx,
        (out, grant): (&mut ReplySink<'_>, ReplyGrant),
        origin: ExecOrigin,
    ) -> Flow {
        let argv_slices: Vec<&[u8]> = argv.iter().collect();
        let now = self.shared.now.get();
        let scope = ExecScope::of(conn_cx);
        let (db, proto) = (conn_cx.db, conn_cx.proto);
        out.write(grant, |reply| {
            #[cfg(not(inf_canary_entry_skips_bracket))]
            self.shared.with_index_bracket(db, meta, &argv_slices, proto, &mut *reply, |reply| {
                execute(argv, &mut self.shared.store.borrow_mut(), conn_cx, now, reply);
            });
            // Canary: the inline lane writes an indexed database unbracketed.
            #[cfg(inf_canary_entry_skips_bracket)]
            {
                let _ = (db, meta, proto);
                execute(argv, &mut self.shared.store.borrow_mut(), conn_cx, now, reply);
            }
            self.shared.observer.execute(
                &self.shared.store,
                crate::plane::RetainedStep::Command,
                self.shared.cell,
                (origin, scope),
                (&argv_slices, reply.bytes()),
                now,
            );
        });
        if let Some(dur) = stall_request(&argv_slices) {
            self.shared.stall_until.set(now.saturating_add(dur));
        }
        if conn_cx.close_requested.get() {
            conn_cx.close_requested.set(false);
            return Flow::Quit;
        }
        Flow::Next
    }

    /// FABRIC-IN's answers once its drain gave the fabric back: each
    /// orphan reply counted, the producer's step results and the staged
    /// replies sent, and all published now.
    fn ship_answers(&mut self, cx: &mut LoopCx<'_>, orphans: u64) {
        let mut fabric = self.shared.fabric.borrow_mut();
        for _ in 0..orphans {
            fabric.note_orphan_reply();
        }
        #[cfg(test)]
        if self.reverse_replies {
            self.staged_replies.reverse();
            self.reversed_batch_max = self.reversed_batch_max.max(self.staged_replies.len());
        }
        #[cfg(feature = "doc")]
        let mut had_replies = self.producer_out.send(&self.shared, &mut fabric);
        #[cfg(not(feature = "doc"))]
        let mut had_replies = false;
        for (to, token, reply) in self.staged_replies.drain(..) {
            had_replies = true;
            fabric.reply(to, token, &staged_outcome(self.reply_scratch.as_bytes(), &reply));
        }
        // Publish replies NOW instead of at FABRIC-OUT: the origin is
        // blocked on them, and waiting for step 8 adds most of an iteration
        // to every hop RTT (M0-R1 latency finding — hops were
        // window-latency-bound, not just CPU-bound).
        if had_replies {
            let published = fabric.flush();
            if published > 0 {
                cx.note_fabric(published as u64);
            }
        }
    }

    /// One `Send` from a slot's staged output, when a send buffer is free
    /// and no send is in flight. The offer stores `timeout`'s clock. `None`
    /// with nothing sent, else whether a stream's copied chunk left whole.
    fn send_out(
        cx: &mut LoopCx<'_>,
        key: ConnKey,
        link: &mut Link,
        stall: StallMs,
    ) -> Option<bool> {
        if link.out_is_empty() || link.send_inflight() {
            return None;
        }
        let buf = cx.pool.try_lease(LeaseKind::Send)?;
        let unsent = link.unsent();
        let n = unsent.len().min(cx.pool.buf_size());
        cx.pool.bytes_mut(buf)[..n].copy_from_slice(&unsent[..n]);
        let chunk_sent = link.sent(n);
        link.send_issued(cx.now, stall);
        #[cfg(inf_canary_reply_send_freed_on_cancel)]
        {
            link.planted_send = Some(buf);
        }
        cx.push(IoOp::Send {
            fd: link.fd,
            buf,
            len: n as u32,
            token: Self::token(TokenClass::Send, key),
        });
        Some(chunk_sent)
    }

    /// The marks' owed `RecvArm`s (ADR-0196 A1.3): one for each marked
    /// slot still `Flushing` `Open`, which has not read its end of stream.
    fn push_mark_rearms(&self, cx: &mut LoopCx<'_>) {
        let keys = core::mem::take(&mut *self.shared.mark_rearms.borrow_mut());
        for key in keys {
            let fd = self.shared.with_conn(key, |conn| match conn.slot() {
                ConnSlot::Flushing { link, stream: PeerStream::Open } => Some(link.fd),
                ConnSlot::Flushing { stream: PeerStream::Ended { .. }, .. }
                | ConnSlot::Active { .. }
                | ConnSlot::Closing { .. }
                | ConnSlot::Draining { .. } => None,
            });
            if let Some(Some(fd)) = fd {
                cx.push(IoOp::RecvArm { fd, token: Self::token(TokenClass::Recv, key) });
            }
        }
    }

    /// The peer's end of stream on `key` (ADR-0196 A1.1): a mark of the
    /// flush shape that keeps the parser, so the entries reaped before it
    /// parse and are answered; no `Close` is pushed. The slot's pump is
    /// woken, so its empty read runs the run-out.
    fn end_of_stream(&mut self, cx: &mut LoopCx<'_>, key: ConnKey) {
        // Canary: the end of stream initiates the close at once, as the
        // peer's departure: Active → Closing `Peer`.
        #[cfg(inf_canary_eof_closes_at_once)]
        return self.peer_gone(cx, key);
        #[cfg(not(inf_canary_eof_closes_at_once))]
        {
            let takes = self.shared.inbox_takes.get();
            let at = self.shared.step_at(key);
            let wake = self.shared.with_conn(key, |conn| conn.end_of_stream(at, takes)).flatten();
            // Canary: the end-of-stream arm re-arms the half-closed slot's
            // receive.
            #[cfg(inf_canary_rearm_after_eof)]
            if let Some(Some(fd)) = self.shared.with_conn(key, |conn| match conn.slot() {
                ConnSlot::Flushing { link, stream: PeerStream::Ended { .. } } => Some(link.fd),
                ConnSlot::Active { .. }
                | ConnSlot::Flushing { stream: PeerStream::Open, .. }
                | ConnSlot::Closing { .. }
                | ConnSlot::Draining { .. } => None,
            }) {
                cx.push(IoOp::RecvArm { fd, token: Self::token(TokenClass::Recv, key) });
            }
            if let Some(pump) = wake {
                let _ = cx.executor.wake(pump);
            }
        }
    }

    /// `Closed` on `key`, or a `Close`-class error: the closing slot moves
    /// into `Draining` with its queue and its `Peer` parser; the client
    /// leaves `CLIENT LIST` for good and `active`; the local registries are
    /// not touched (the drain's end drops them); the pump is woken.
    fn on_closed(&mut self, cx: &mut LoopCx<'_>, key: ConnKey) {
        let takes = self.shared.inbox_takes.get();
        // The move into `Draining` is the slab's, which counts it, so
        // `draining <= live` holds (ADR-0123 A1).
        if !self.shared.conns.borrow_mut().closed(self.shared.step_at(key), takes) {
            return;
        }
        let moved = self.shared.with_conn(key, |conn| {
            // Canary: `Closed` drops the queue, as a removed slot did.
            #[cfg(inf_canary_closed_conn_queue_dropped)]
            for entry in conn.queue.drain() {
                entry.recycle(&self.shared);
            }
            // Canary: the registry removal and the 1→0 capture at `Closed`,
            // before the drain.
            #[cfg(inf_canary_registry_dropped_at_closed)]
            {
                conn.closed_notes = Some(unsubscribe_closed_conn(&self.shared, key, conn));
            }
            // Each of its streams with no step out owes its Cancel now, its
            // reply's turn come or not. Canary: the close tells no cursor.
            #[cfg(not(inf_canary_reply_close_wants_nothing))]
            for owes in conn.streams.owed_at_close() {
                self.shared.fabric.borrow_mut().want_step(key.slot, owes);
            }
            (conn.cx.id, conn.take_close_wake())
        });
        let Some((id, pump)) = moved else { return };
        // Canary: the slot is vacated at `Closed`, before its pump returns.
        #[cfg(inf_canary_conn_slot_frees_at_closed)]
        let _ = self.shared.conns.borrow_mut().remove(key);
        self.shared.node.clients.borrow_mut().unregister(id);
        // Canary: the parked pump is not woken at `Closed`, so its draining
        // slot never retires.
        #[cfg(not(inf_canary_closed_pump_not_woken))]
        if let Some(pump) = pump {
            let _ = cx.executor.wake(pump);
        }
        #[cfg(inf_canary_closed_pump_not_woken)]
        let _ = pump;
    }

    #[inline(never)]
    fn deliver_cold(&self, cx: &mut LoopCx<'_>) {
        let cold = self.shared.tier.borrow().as_ref().and_then(|t| t.cold.clone());
        if let Some(cold) = cold
            && cold.has_ready_delivery()
        {
            let now_us = cx.now.as_micros();
            let _ = cx.with_cold_delivery_budget(|budget| cold.deliver_ready(budget, now_us));
        }
    }
}

impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> CellPlane for ServerPlane<O, F> {
    fn on_completion(&mut self, cx: &mut LoopCx<'_>, c: Completion) {
        match c.result {
            CompletionResult::Accepted { fd } => {
                // ADR-0128: a tier whose kernel does not spread the
                // listener group rotates accepts across the fabric.
                if !self.try_handoff(fd) {
                    self.admit_accepted(cx, fd);
                }
            }
            CompletionResult::Recv { buf, len } => {
                let key = Self::key_of(c.token);
                if len == 0 {
                    cx.pool.release(buf);
                    self.end_of_stream(cx, key);
                } else {
                    self.inbox.push((key, buf, len));
                }
            }
            CompletionResult::RecvDropped => {
                self.shared.recv_dropped.set(self.shared.recv_dropped.get() + 1);
            }
            CompletionResult::Sent { buf } => {
                cx.pool.release(buf);
                if c.token.slot() == CONN_SLOT_CAP {
                    // The refusal frame left: close the refused socket.
                    self.close_refused(cx, c.token);
                    return;
                }
                // A send in flight when its slot closed returns its buffer
                // alone: a closing or draining slot holds no send. A send that
                // completed stores `timeout`'s clock.
                let key = Self::key_of(c.token);
                let now = cx.now;
                self.shared.with_conn(key, |conn| {
                    if let Some(link) = conn.link_mut() {
                        link.send_completed(now);
                    }
                });
                // Canary: once a reply has left an active slot whose pump is
                // parked on an empty queue, the pump is woken to drop both
                // owners, the socket left open.
                #[cfg(inf_canary_conn_owner_lost)]
                if let Some(Some(pump)) = self.shared.with_conn(key, |conn| {
                    let sent = match conn.slot() {
                        ConnSlot::Active { link, .. } => link.out_is_empty(),
                        ConnSlot::Flushing { .. }
                        | ConnSlot::Closing { .. }
                        | ConnSlot::Draining { .. } => false,
                    };
                    let idle = sent && conn.queue.is_empty() && !conn.owner_lost;
                    conn.owner_lost |= idle;
                    if idle { conn.take_parked_pump() } else { None }
                }) {
                    let _ = cx.executor.wake(pump);
                }
            }
            // Its slot is no connection's, and would name whichever has it.
            CompletionResult::Closed if c.token.class() == TokenClass::TierClose => {
                unreachable!("no op of the plane closes a tier file")
            }
            CompletionResult::Closed => self.on_closed(cx, Self::key_of(c.token)),
            CompletionResult::Error { buf, errno } => {
                if let Some(buf) = buf {
                    cx.pool.release(buf);
                }
                // Tier-flush op failures (M4.5-S31, ADR-0084 D4) are the
                // round's to classify at the next MAINTAIN — ENOSPC
                // latches admission and retries; a failed barrier is
                // fatal there (fail-stop). Never connection housekeeping.
                if matches!(c.token.class(), TokenClass::TierFlushWrite | TokenClass::TierFlushSync)
                {
                    let mut tier = self.shared.tier.borrow_mut();
                    let tier = tier.as_mut().expect("tier-flush completion implies tier state");
                    tier.on_flush_completion(c.token, Some(errno));
                    return;
                }
                // Log-op failures are fail-stop territory, never
                // connection housekeeping. A zero-fill write failing is
                // the same class: the device refused a log write.
                if matches!(
                    c.token.class(),
                    TokenClass::LogWrite | TokenClass::Fsync | TokenClass::ZeroFillWrite
                ) {
                    let mut durable = self.shared.durable.borrow_mut();
                    let cell = durable.as_mut().expect("log completion without durable plane");
                    // `-> !`: the empty match pins the divergence here, so
                    // the housekeeping tail below is unreachable by
                    // construction (L13 style row) — a log token never
                    // reaches the connection arms.
                    match cell.on_log_error(c.token, errno) {}
                }
                // Checkpoint-op failures abort the checkpoint, never the
                // process (ADR-0221 D10: the old checkpoint + log stay valid);
                // the token is not a connection.
                if matches!(c.token.class(), TokenClass::CkptWrite | TokenClass::CkptSync) {
                    let mut durable = self.shared.durable.borrow_mut();
                    let cell = durable.as_mut().expect("ckpt completion without durable plane");
                    cell.on_ckpt_error(errno);
                    return;
                }
                // MANIFEST-swap barrier failure: old recovery unit kept
                // (M2-S11, the checkpoint-abort class — ADR-0221 D15).
                if c.token.class() == TokenClass::ManifestSync {
                    let mut durable = self.shared.durable.borrow_mut();
                    let cell = durable.as_mut().expect("manifest completion without durable plane");
                    cell.on_manifest_error(errno);
                    return;
                }
                // Cold-read failure (M4-S26): custody must release —
                // waiters observe the typed errno and the command layer
                // answers a typed error, never a crash (operating error).
                // The receipt is recorded here; the next turn's
                // `before_execute` delivers its members (ADR-0181 R1).
                if c.token.class() == TokenClass::TierRead {
                    let tier = self.shared.tier.borrow();
                    let cold = tier
                        .as_ref()
                        .and_then(|t| t.cold.as_ref())
                        .expect("TierRead completion implies a live cold-read engine");
                    record_cold_receipt(cold, c.token, Err(errno), cx.now.as_micros());
                    return;
                }
                // Accept-path failures belong to the listener, never to a
                // connection: count them. The driver delivers one only when
                // it parks the arm, on an exhaustion or a broken-listener
                // errno (`classify_accept_errno`); a transient one never
                // surfaces. The accept-retry owner re-arms the listener a
                // retry window later, the only way back for a broken one
                // (ADR-0118 D2). Armed only from Idle: failures inside a
                // window coalesce into its one arm.
                if c.token.class() == TokenClass::Accept {
                    self.shared.accept_errors.set(self.shared.accept_errors.get() + 1);
                    // Canary: the failure re-arms the listener at once, the
                    // spin into a persistent failure the window prevents.
                    #[cfg(inf_canary_accept_retry_at_once)]
                    cx.push(IoOp::AcceptArm {
                        listener: self.listener,
                        token: CompletionToken::new(TokenClass::Accept, CONN_SLOT_CAP, 0),
                    });
                    let owner = &self.accept_retry;
                    #[cfg(not(inf_canary_accept_retry_late))]
                    let deadline = cx.now.saturating_add(ACCEPT_RETRY);
                    // Canary: the retry falls due 2 ms past its window.
                    #[cfg(inf_canary_accept_retry_late)]
                    let deadline =
                        cx.now.saturating_add(ACCEPT_RETRY).saturating_add(Nanos::from_millis(2));
                    let mut timers = cx.timers();
                    if timers.phase(owner) == OwnerPhase::Idle {
                        timers
                            .arm(owner, deadline)
                            .expect("the accept retry arms from Idle inside the clock's range");
                    }
                    return;
                }
                // The reserved slot is a refused accept (ADR-0123 D1): a
                // failed refusal send still closes its fd; nothing else
                // rides that slot.
                if c.token.slot() == CONN_SLOT_CAP {
                    if c.token.class() == TokenClass::Send {
                        self.close_refused(cx, c.token);
                    }
                    return;
                }
                // Only connection classes reach housekeeping — a class
                // this arm does not know must not tear down whichever
                // connection shares its slot/generation.
                if !matches!(
                    c.token.class(),
                    TokenClass::Recv | TokenClass::Send | TokenClass::Close
                ) {
                    return;
                }
                // `close(2)` releases the descriptor whatever it returns, so
                // a `Close`-class error is the op's terminal completion, as
                // `Closed` is; a receive or send error is the peer gone.
                let key = Self::key_of(c.token);
                if c.token.class() == TokenClass::Close {
                    self.on_closed(cx, key);
                } else {
                    self.peer_gone(cx, key);
                }
            }
            // Log + checkpoint file ops: routed by token
            // class into the durable cell — lease release on a write's
            // terminal completion; watermark advance + gated-ack wakes on
            // a log Synced; checkpoint progress on the ckpt classes.
            CompletionResult::LogWritten => {
                // Tier-flush writes (M4.5-S31): a round-counter update in
                // the tier plane — never the WAL frame lease's custody.
                if c.token.class() == TokenClass::TierFlushWrite {
                    let mut tier = self.shared.tier.borrow_mut();
                    let tier = tier.as_mut().expect("tier-flush completion implies tier state");
                    tier.on_flush_completion(c.token, None);
                    return;
                }
                let mut durable = self.shared.durable.borrow_mut();
                let cell = durable.as_mut().expect("LogWritten without durable plane");
                match c.token.class() {
                    TokenClass::CkptWrite => cell.on_ckpt_written(),
                    // ADR-0086 D4: a zero slice landed on the next
                    // segment — the rotor's cursor, never the frame lease.
                    TokenClass::ZeroFillWrite => cell.on_zero_fill_written(),
                    TokenClass::Accept
                    | TokenClass::Recv
                    | TokenClass::Send
                    | TokenClass::Close
                    | TokenClass::Wake
                    | TokenClass::LogWrite
                    | TokenClass::Fsync
                    | TokenClass::CkptSync
                    | TokenClass::ManifestSync
                    | TokenClass::TierRead
                    | TokenClass::TierFlushWrite
                    | TokenClass::TierFlushSync
                    | TokenClass::TierOpen
                    | TokenClass::TierClose
                    | TokenClass::TierCreate
                    | TokenClass::DirSync => cell.on_log_written(cx, c.token),
                }
            }
            CompletionResult::Synced => {
                // Tier-flush barriers (M4.5-S31): recorded here, applied
                // at MAINTAIN — flush watermarks never ride the WAL
                // commit ledger (ADR-0084 D1).
                if c.token.class() == TokenClass::TierFlushSync {
                    let mut tier = self.shared.tier.borrow_mut();
                    let tier = tier.as_mut().expect("tier-flush completion implies tier state");
                    tier.on_flush_completion(c.token, None);
                    return;
                }
                let mut durable = self.shared.durable.borrow_mut();
                let cell = durable.as_mut().expect("Synced without durable plane");
                if c.token.class() == TokenClass::CkptSync {
                    cell.on_ckpt_synced();
                } else if let Some(landed) = crate::ckpt::Landed::of(&c) {
                    cell.on_manifest_synced(landed);
                } else if c.token.class() == TokenClass::DirSync {
                    // Its slot is no ticket of the WAL's commit ledger.
                    unreachable!("no op of the plane is a directory's own sync")
                } else {
                    cell.on_synced(cx, c.token);
                }
            }
            CompletionResult::TierRead => {
                // M4-S26: route into the custody table — this iteration's
                // `before_execute` delivers its members, so their futures
                // run in this iteration's EXECUTE slice (ADR-0181 R1, R2).
                let tier = self.shared.tier.borrow();
                let cold = tier
                    .as_ref()
                    .and_then(|t| t.cold.as_ref())
                    .expect("TierRead completion implies a live cold-read engine");
                record_cold_receipt(cold, c.token, Ok(()), cx.now.as_micros());
            }
            // The descriptor would have no owner to close it.
            CompletionResult::TierOpened { .. } => {
                unreachable!("no op of the plane opens a tier file")
            }
        }
    }

    fn on_timer<'n>(&mut self, cx: &mut LoopCx<'_>, notice: &'n TimerNotice) -> TimerOutcome<'n> {
        match TimerRole::from_route(notice.route()) {
            Some(TimerRole::AcceptRetry) => {
                // Canary: the retry pushes no accept arm, so a listener the
                // driver parked as broken never accepts again.
                #[cfg(not(inf_canary_accept_retry_no_rearm))]
                if self.started {
                    // Idempotent on an armed listener; resumes a parked
                    // one of either class. An exhausted or broken listener
                    // whose failure persists fails again: one more count
                    // and one more window, one `accept(2)` a window.
                    cx.push(IoOp::AcceptArm {
                        listener: self.listener,
                        token: CompletionToken::new(TokenClass::Accept, CONN_SLOT_CAP, 0),
                    });
                }
                TimerOutcome::Complete
            }
            Some(TimerRole::Everysec) => self.everysec_tick(cx, notice),
            // The holds need no handler: the wake is the effect, and this
            // iteration's LOG step seals the held frame.
            Some(TimerRole::FillHold | TimerRole::GroupHold) => TimerOutcome::Complete,
            Some(TimerRole::TierRetire) => self.tier_retire_tick(cx, notice),
            Some(TimerRole::ScanPace) => self.scan_pace_tick(cx, notice),
            None => {
                debug_assert!(false, "a notice routed {} names no timer role", notice.route());
                TimerOutcome::Complete
            }
        }
    }

    fn before_execute(&mut self, cx: &mut LoopCx<'_>) {
        // ADR-0181 R2: the turn's cold delivery, before either executor
        // pass and outside `parse_execute`'s listener-startup and DEBUG
        // SLEEP returns. A cell with no cold engine pays the engine's
        // presence test under a short tier borrow; the delivery itself is
        // out of the iteration's line.
        let engine = self.shared.tier.borrow().as_ref().is_some_and(|t| t.cold.is_some());
        if engine {
            self.deliver_cold(cx);
        }
    }

    fn before_park(&mut self) -> bool {
        let vetoed = self.park_vetoed();
        // Read beside the decision, whatever made it: a park over an owed pass.
        if !vetoed && self.resume_due() {
            let node = &self.shared.node;
            node.resume_owed_parks.set(node.resume_owed_parks.get() + 1);
        }
        vetoed
    }

    fn fabric_in(&mut self, cx: &mut LoopCx<'_>) {
        if let Some(flags) = &self.park_flags {
            flags[usize::from(self.shared.cell.0)].store(false, Ordering::Relaxed);
        }
        self.shared.now.set(cx.now);
        // Ops execute *during* the drain over their borrowed ring payloads —
        // the owner side of a remote `Apply` is zero-allocation (M0-E8: the
        // owned-staging copies dominated the cross-cell profile). Only the
        // replies wait: the fabric is mutably borrowed by `drain`, so their
        // bytes land in the reusable scratch and ship the moment it ends.
        // With `--fabric-apply-prefetch` (M2.5 Phase H), applies instead stage
        // (a flat copy of each apply's arguments, whatever their size) so the
        // whole pack's store lines prefetch before any op executes — the
        // ADR-0005 pipeline on the batch the fabric naturally provides; order
        // per source pair is unchanged.
        self.reply_scratch.discard();
        self.staged_replies.clear();
        let apply_prefetch = self.shared.apply_prefetch.get();
        let shared = &self.shared;
        let scratch = &mut self.reply_scratch;
        let staged = &mut self.staged_replies;
        let stage = &mut self.apply_stage;
        let stage_bytes = &mut self.apply_stage_bytes;
        let mut orphans: u64 = 0;
        let now = cx.now;
        let wakes = &mut self.stream_wakes;
        #[cfg(feature = "doc")]
        let produced = &mut self.producer_out;
        let drained = shared.fabric.borrow_mut().drain(FABRIC_DRAIN_MAX, |from, op, returned| {
            // The two splits read the op where it lies: handed over and back,
            // each op would be copied whole at each of them.
            if route_own_op(shared, now, from, (&op, returned), wakes, &mut orphans) {
                return;
            }
            #[cfg(feature = "doc")]
            if stream_producer::route_stream_step(shared, from, &op, produced) {
                return;
            }
            if apply_prefetch {
                stage_or_handle(
                    shared,
                    now,
                    from,
                    op,
                    stage,
                    stage_bytes,
                    scratch,
                    staged,
                    &mut orphans,
                );
            } else {
                handle_fabric_op(shared, now, from, op, scratch, staged, &mut orphans);
            }
        });
        flush_apply_stage(shared, stage, stage_bytes, scratch, staged);
        // A landed result's pump wakes, and the connection it owes a step is
        // told to its cursor, once the drain has given the fabric back.
        self.stream_wakes.settle(shared, cx.executor);
        // The stall clock reads this pass's one clock reading before any
        // Prepared of the pass; a drain that spent its budget may have left
        // a `Next` in the ring, so the pass takes no stalled stream
        // (ADR-0229 D9).
        let fabric_in =
            if drained < FABRIC_DRAIN_MAX { FabricIn::Drained } else { FabricIn::Budgeted };
        shared.store.borrow_mut().reply_pass(now, fabric_in);
        wake_pairs(shared);
        // ADR-0177 D3: a verdict waiting with the `gated` task parked wakes
        // the task, even on a fabric-quiet iteration: an apply pump fills
        // its verdict in run_ready, not in this drain, and a task cannot
        // wake another (the lag is this one iteration).
        let gated_due = self.shared.gated_pump_parked.get() && self.shared.gated.waits();
        if drained == 0 && !gated_due {
            return;
        }
        if drained > 0 {
            cx.note_fabric(drained as u64);
        }

        self.ship_answers(cx, orphans);
        self.admit_adopted(cx);
        self.wake_peer_pumps(cx);
    }

    fn parse_execute(&mut self, cx: &mut LoopCx<'_>) {
        if !self.started && !self.arm_initial_listener(cx) {
            return;
        }
        self.shared.now.set(cx.now);
        // DEBUG SLEEP stall: connection processing pauses (inbox buffers
        // hold; pool pressure degrades to RecvDropped, never blocks the
        // thread); FABRIC-IN keeps serving peers. A stalled PARSE takes
        // nothing, so the take count does not move.
        if cx.now < self.shared.stall_until.get() {
            return;
        }

        let mut stage = core::mem::take(&mut self.parse_stage);
        let mut stage_bytes = core::mem::take(&mut self.parse_stage_bytes);
        let mut staging = Staging {
            enabled: self.shared.parse_prefetch.get(),
            stage: &mut stage,
            run: ReplyRun::default(),
            bytes: &mut stage_bytes,
        };
        // A resuming reader's kept bytes parse before the inbox, whose
        // entries of it were received later.
        #[cfg(not(inf_canary_resume_after_inbox))]
        if self.shared.resume_owed.replace(false) {
            self.resume_pass(cx, &mut staging);
        }
        let inbox = core::mem::take(&mut self.inbox);
        for (key, buf, len) in inbox {
            let commands = self.parse_entry(cx, key, buf, len, &mut staging);
            cx.pool.release(buf);
            cx.charge(GroupClass::Foreground, commands);
        }
        // Canary: the pass runs after the inbox, whose buffers of a resuming
        // reader were parsed before its kept bytes.
        #[cfg(inf_canary_resume_after_inbox)]
        if self.shared.resume_owed.replace(false) {
            self.resume_pass(cx, &mut staging);
        }
        debug_assert!(staging.run.is_empty(), "a run is spent with the stage it was promised for");
        debug_assert!(stage.is_empty(), "parse stage flushed before buffer release");
        self.parse_stage = stage;
        self.parse_stage_bytes = stage_bytes;
        self.shared.note_inbox_take();
    }

    fn maintain(&mut self, cx: &mut LoopCx<'_>) {
        // The executor's pass may have opened lanes: their tasks are ready for
        // the next one, which the loop does not park before.
        tasks::spawn_lanes(cx.executor, &self.shared);
        self.shared.now.set(cx.now);
        self.drive_stop();
        // ---- the scan pace's arm a park this iteration owes (ADR-0241 D6):
        // its deadline is the park's, so its fire is the one an arm in place
        // would be, the next iteration's at the earliest.
        #[cfg(feature = "query")]
        self.shared.scan.arm(&mut cx.timers());
        // ---- checkpoint-board sweep (ADR-0159 D4, A1.4): MAINTAIN's first
        // budgeted step, so nothing charged before it can starve it.
        self.maintain_ckpt_sweep(cx);
        // ---- early fabric publish (M2.5-S21): remote ops staged during
        // EXECUTE become peer-visible NOW instead of at FABRIC-OUT (step
        // 8) — the peer drains them while this cell runs MAINTAIN/LOG/
        // RESPOND, so the hop RTT overlaps local work instead of
        // following it (the request-path sibling of the M0-R1 "publish
        // replies NOW" finding; remote throughput is window/RTT-bound at
        // a connection's gate units, so RTT saved converts directly). One extra
        // Release store + doorbell per destination per iteration; step 8
        // stays for late stagers.
        if self.early_fabric_flush {
            let mut fabric = self.shared.fabric.borrow_mut();
            let published = fabric.flush();
            if published > 0 {
                cx.note_fabric(published as u64);
            }
        }
        // ---- boot recovery (M2-S15): budgeted replay steps while the
        // cell answers -LOADING; enable_durable fires on completion.
        if self.boot.is_some() {
            self.drive_recovery(cx);
        }
        // ---- node memory board (M3-S25): publish this cell's gauges on
        // a coarse cadence so every cell's INFO renders fresh node-wide
        // totals (the serving cell re-publishes its own slot at render
        // time; this keeps the *peer* slots current).
        self.maintain_boards();
        // ---- expiry slice (M1-S05): wheel ticks under the Maintenance
        // deficit budget; the `expiry_debt` lag escalates the slice (×1..16,
        // hard-capped) so storms drain on idle headroom while foreground
        // latency stays protected by the deficit scheduler.
        // One run of deaths a tick (ADR-0223 D15): the expiry slice spends it,
        // the eviction slice what is left.
        let mut deaths = self.shared.store.borrow().death_run();
        let budget = cx.budget(GroupClass::Maintenance);
        if budget > 0 {
            let escalation = (self.expiry_lag / 1024).min(15) as u32 + 1;
            let max_fires = budget.saturating_mul(escalation).min(MAX_EXPIRY_FIRES_PER_SLICE);
            let stats = self.shared.store.borrow_mut().expire_tick(
                cx.now,
                ExpiryBudget {
                    max_fires,
                    max_steps: max_fires.saturating_mul(8).max(4096),
                    max_sweep_slots: inf_store::limits::EXPIRY_SWEEP_SLOTS_PER_SLICE,
                },
                &mut deaths,
            );
            self.expiry_lag = stats.lag_ms;
            // The slice's batch: writer sub-steps.
            drain_step(&self.shared, RetainedStep::ExpirySlice, cx.now, false);
            // Fires (each one bounded group walk, whatever it reaped — the
            // unit `max_fires` budgets) and sweep reaps are foreground-
            // visible work; cursor steps and sweep slots are cheap walking
            // (ADR-0008 A1 rule 6), charged per `EXPIRY_WALK_PER_UNIT`.
            let fired = stats.fires_charged();
            let walked =
                stats.steps / EXPIRY_WALK_PER_UNIT + stats.sweep_slots / EXPIRY_WALK_PER_UNIT;
            let units = fired.min(u64::from(u32::MAX)) as u32 + walked;
            if units > 0 {
                cx.charge(GroupClass::Maintenance, units);
            }
        }
        // ---- index trees' spare chunks, ahead of the walk below so that a
        // build holds no freed memory back.
        let mut spares = TrimAllowance::tick();
        self.maintain_idx_trim(cx, &mut spares);
        // ---- index backfill (M4.5-S05, ADR-0216 D16): budgeted walk slices
        // on the Maintenance class, then readiness publication and the D7
        // catalog flip. Guarded on registry emptiness (one Vec-len load
        // when the feature is unused) and on recovery completion — replay
        // maintains nothing by default (ADR-0139 D7), so a walk over a
        // half-replayed store would go stale silently.
        self.maintain_backfill(cx);
        // ---- CLIENT KILL sweep: the registry carries each id's slab key
        // (ADR-0124 D6), so the mark maps back to the connection.
        self.maintain_kills_and_config(cx);
        // ---- eviction slice (M1-S06/S07): budgeted clock/CMS sweep toward
        // the low watermark + CMS decay. A no-op without a configured limit
        // (the cached-flag refresh keeps the write path one branch).
        let evict_budget = cx.budget(GroupClass::Maintenance);
        if evict_budget > 0 {
            let budget = EvictBudget { max_evictions: evict_budget };
            let mut store = self.shared.store.borrow_mut();
            let stats = store.evict_tick(cx.now, budget, &mut spares, &mut deaths);
            drop(store);
            let spent = u64::from(stats.spent());
            let units = (spent + stats.scanned_slots / 64).min(u64::from(u32::MAX)) as u32;
            if units > 0 {
                cx.charge(GroupClass::Maintenance, units);
            }
            drain_step(&self.shared, RetainedStep::EvictionSlice, cx.now, false);
        }
        self.shared.store.borrow_mut().death_run_end(deaths);
        // ---- the retained account (ADR-0229 D9): Queued versions freed,
        // one version to the turn's two limits, charged to Maintenance.
        release_turn(&self.shared, cx);
        // ---- durable plane: segment prealloc rides MAINTAIN (rotation
        // stays a pointer swap); durable counters flush into NodeInfo for
        // INFO's persistence section.
        self.maintain_durable(cx);
        // ---- tiered plane half (M4-S26): namespace sync, the four
        // drivers, the cold-read drain (once per iteration — S10).
        self.tier_maintain(cx);
        // ---- DDL wakes (ADR-0015 D3): two loads per MAINTAIN, the
        // catalog word and the ticket's generation; parked DDL pumps wake
        // on either's edge.
        self.maintain_control_wakes();
        self.maintain_slice_wakes();
        self.maintain_page_wakes();
        // ---- the falls owed, after the kill sweep's closes
        self.maintain_falls(cx);
        // ---- stats flush, then the connection sweep
        self.maintain_stats_flush(cx);
        self.maintain_conn_sweep(cx);
        self.maintain_conn_lap(cx);
    }

    fn seal_log(&mut self, cx: &mut LoopCx<'_>) {
        if let Some(cell) = self.shared.durable.borrow_mut().as_mut() {
            cell.seal_log(cx);
            // Here and not in MAINTAIN, which runs ahead of this step: the
            // cell may park at the iteration's end (ADR-0263 D3).
            if let Some(mark) = cell.take_unpublished_everysec_mark() {
                self.shared.node.publish_everysec_mark(mark);
            }
        }
    }

    fn respond(&mut self, cx: &mut LoopCx<'_>) {
        // Replies (including DEBUG SLEEP's own +OK) hold until a stall ends.
        if cx.now < self.shared.stall_until.get() {
            drain_step(&self.shared, RetainedStep::Iteration, cx.now, false);
            return;
        }
        self.push_mark_rearms(cx);
        // By index, never over a list of the keys: a list made and freed each iteration leaves the
        // heap's top written, where the next accept's queue is reserved (ADR-0229 D7).
        let indices = self.shared.conns.borrow().indices();
        let stall = self.shared.stall();
        for index in 0..indices {
            let Some(key) = self.shared.conns.borrow().key_at(index) else { continue };
            let close = self.shared.with_conn(key, |conn| {
                let sent = match conn.slot_parts() {
                    SlotMut::Active { link, .. }
                    | SlotMut::Open { link }
                    | SlotMut::Ended { link, .. } => Self::send_out(cx, key, link, stall),
                    SlotMut::Closing { .. } | SlotMut::Draining { .. } => {
                        // Canary: a closing slot is sent bytes from a copy of
                        // its descriptor.
                        #[cfg(inf_canary_closing_slot_sends)]
                        if let (ConnSlot::Closing { .. }, Some(fd)) = (conn.slot(), conn.closing_fd)
                        {
                            let mut link = Link::new(fd, 0, 1);
                            link.test_reply(Protocol::Resp2).simple("OK");
                            let _ = Self::send_out(cx, key, &mut link, stall);
                        }
                        return None;
                    }
                };
                // A stream's copied chunk left `out`, or a held command's
                // receivers fit: the pump goes on (ADR-0229 D8).
                if sent.is_some_and(|chunk_sent| chunk_sent || conn.made_room()) {
                    let _ = cx.executor.wake(conn.take_pump());
                }
                // A flushing slot closes once every reply it owed is sent.
                conn.flush_end(self.shared.step_at(key))
            });
            self.push_close(cx, key, close.flatten());
        }
        // What no step drained, counted unattributed.
        drain_step(&self.shared, RetainedStep::Iteration, cx.now, false);
    }

    fn fabric_out(&mut self, cx: &mut LoopCx<'_>) -> bool {
        let mut fabric = self.shared.fabric.borrow_mut();
        step_pass(&self.shared, &mut fabric);
        let published = fabric.flush();
        if published > 0 {
            cx.note_fabric(published as u64);
        }
        fabric.doorbell_pending() || fabric.staged_frames() > 0
    }
}

/// The MAINTAIN phases, one method per concern (`maintain` reads as the
/// phase list).
impl<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static> ServerPlane<O, F> {
    /// Whether the next PARSE runs an owed resume pass: no stall holds it.
    fn resume_due(&self) -> bool {
        self.shared.resume_owed.get() && self.shared.now.get() >= self.shared.stall_until.get()
    }

    /// Whether work the loop does not see keeps the cell from parking.
    fn park_vetoed(&mut self) -> bool {
        // Boot replay pending: keep polling (M2-S15) — parking would gate
        // recovery throughput on the park timeout. Throttled (test-only)
        // boots do park; the park timeout bounds their step cadence.
        if let Some(boot) = &self.boot
            && boot.cfg.recover.throttle_bytes_per_sec.is_none()
        {
            return true;
        }
        // A resume pass is owed (ADR-0229 D7): the next PARSE runs it, so the
        // cell does not park on it. Under a `DEBUG SLEEP` stall PARSE takes
        // nothing, and the pass's wake is the stall's end, as the held
        // inbox's is: vetoing there would spin the cell for the stall.
        // Canaries: the veto dropped, so the pass waits out a park; and the
        // veto under a stall too.
        let spins = cfg!(inf_canary_park_veto_while_stalled) && self.shared.resume_owed.get();
        if (self.resume_due() && !cfg!(inf_canary_park_veto_dropped)) || spins {
            let node = &self.shared.node;
            node.resume_park_vetoes.set(node.resume_park_vetoes.get() + 1);
            return true;
        }
        // The steps' pass is owed (ADR-0249 D3): the next FABRIC-OUT makes it.
        // Canary: the cell parks over it.
        let steps_owed = self.shared.fabric.borrow().steps_owed();
        if steps_owed && !cfg!(inf_canary_reply_steps_park_unvetoed) {
            return true;
        }
        // A registered checkpoint waiter keeps the cell unparked while its
        // sweep is part-way (ADR-0159 A1.4), and while its own slot
        // published since the start of its last completed sweep
        // (`interfaces-m2.md`, "Cells never fold the whole board"): the
        // cell publishes after its sweep step in a MAINTAIN, so the
        // observation that satisfies its own waiter is the next turn's. At
        // most `2 * ceil(N / 64)` unparked turns per own publication. The
        // two O(1) tests go first; the waitlist test stops at its first
        // live waiter.
        if self.ckpt_observation_owed() && !self.shared.ckpt_waiters.is_idle() {
            return true;
        }
        if self.paced_work_waits() {
            return true;
        }
        // A parked loop never holds ready cold work (ADR-0181 R2, R6):
        // members a turn's allowance left, or a drain that may issue now,
        // wait for the next turn, not for a park's timeout, park flags or
        // none.
        let tier = self.shared.tier.borrow();
        let cold = tier.as_ref().and_then(|t| t.cold.as_ref());
        if cold.is_some_and(|cold| cold.holds_ready_work()) {
            return true;
        }
        drop(tier);
        let Some(flags) = &self.park_flags else { return false };
        let me = usize::from(self.shared.cell.0);
        flags[me].store(true, Ordering::Relaxed);
        // Pairs with the producer's ring → fence → parked-flag load: either
        // this final check sees the doorbell, or the producer sees the flag
        // and wakes us. A doubly-missed wake degrades to the park timeout,
        // never a hang.
        fence(Ordering::SeqCst);
        if self.shared.fabric.borrow().doorbell_pending() {
            flags[me].store(false, Ordering::Relaxed);
            return true;
        }
        // The retirement worker's wakes pair the same way (ADR-0156 D3): it
        // publishes a result, or releases a stopping cell's lane, then
        // fences and reads the flag, so either it wakes this cell or this
        // check sees the result or the release, on the tier's part or on
        // the part this cell still holds.
        let tier = self.shared.tier.borrow_mut().as_mut().is_some_and(|t| t.retire_wake_pending());
        if tier || self.held_part.as_mut().is_some_and(|part| part.wake_pending()) {
            flags[me].store(false, Ordering::Relaxed);
            return true;
        }
        false
    }

    /// Whether work that the cell spreads over its turns waits for the next
    /// one, never for a park's end: a slice with names left and a list whose
    /// next page is this cell's own (ADR-0248 D1, D14), each woken by a
    /// MAINTAIN, a fall that is owed, which its lap makes (ADR-0196 A2), and a
    /// checkpoint's walk that stopped at its visits (ADR-0221 D11).
    fn paced_work_waits(&self) -> bool {
        let shared = &self.shared;
        let durable = shared.durable.borrow();
        let walk = durable.as_ref().is_some_and(|cell| cell.ckpt.walk_waits_for_a_turn());
        (!shared.slice_waiters.is_idle() && !cfg!(inf_canary_subs_slice_parks))
            || (!shared.page_waiters.is_idle() && !cfg!(inf_canary_live_page_parks))
            || (shared.falls.owed() > 0 && !cfg!(inf_canary_close_fall_parks))
            || (walk && !cfg!(inf_canary_ckpt_walk_slice_parks))
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  node memory board (M3-S25): publish this cell's gauges on
    /// a coarse cadence so every cell's INFO renders fresh node-wide
    /// totals (the serving cell re-publishes its own slot at render
    fn maintain_boards(&mut self) {
        self.memory_publish_in -= 1;
        if self.memory_publish_in == 0 {
            self.memory_publish_in = 64;
            let node = &self.shared.node;
            if let Some(board) = node.memory_board.borrow().as_ref() {
                let store = self.shared.store.borrow();
                #[cfg_attr(not(feature = "doc"), allow(unused_mut))]
                let mut report = store.report();
                #[cfg(feature = "doc")]
                node.add_cell_doc_memory(&mut report);
                board
                    .slot(self.shared.cell.0)
                    .publish(crate::exec::memory_gauges_of(&report, node, &store));
            }
        }
        if let Some(board) = &self.loading_board {
            let node = &self.shared.node;
            let (done, total) = board.bytes();
            node.loading_start_unix_ms.set(board.start_unix_ms());
            node.loading_loaded_bytes.set(done);
            node.loading_total_bytes.set(total);
            node.loading_cells_ready.set(board.ready_cells());
            if board.all_ready() {
                // ADR-0174 D6's node fold, once: every cell has published.
                node.recover_tier_replay.set(board.tier_replay_totals());
                node.recover_step_facts.set(board.step_facts_totals());
                node.recover_doc_replay.set(board.doc_replay_totals());
                node.loading.set(0);
                self.shared.loading.set(false);
                self.loading_board = None;
            } else {
                node.loading.set(1);
            }
        }
    }

    /// One MAINTAIN concern of `maintain`, in phase order: the spare chunks
    /// a flush or a rebuild left its index trees go back a budget at a time,
    /// a Maintenance unit an allocation freed. Not while the cell boots: the
    /// loader empties trees there and fills them again.
    #[cfg_attr(not(feature = "doc"), allow(unused_variables, reason = "the trees are doc-only"))]
    fn maintain_idx_trim(&mut self, cx: &mut LoopCx<'_>, spares: &mut TrimAllowance) {
        #[cfg(feature = "doc")]
        if self.boot.is_none() {
            let budget = cx.budget(GroupClass::Maintenance);
            let mut store = self.shared.store.borrow_mut();
            if budget > 0 && store.idx_trim_due() {
                let freed = store.idx_trim_tick(budget, spares);
                if freed > 0 {
                    cx.charge(GroupClass::Maintenance, freed);
                }
            }
        }
    }

    /// Step (1) of the tick (ADR-0227 D21 rule 1): each copy whose generation
    /// a stop mark on the board names is parked by the lowest marking cell.
    #[cfg(feature = "doc")]
    fn read_stop_marks(&self, store: &mut inf_store::Keyspace) {
        let control = self.shared.control.borrow();
        let Some(board) = control.as_ref().map(|control| control.index_board()) else { return };
        let ranks = store.idx_slot_ranks();
        // The plants: a mark is read once, as a message is delivered once;
        // the park names the reading cell.
        #[cfg(inf_canary_ddl_fan_once)]
        let seen = self.shared.idx_marks_seen.take();
        store.idx_marks_read(&ranks, |slot, generation| {
            #[cfg(inf_canary_ddl_fan_once)]
            if seen.contains(&(slot, generation)) {
                return None;
            }
            let by = board.marked_by(slot, generation)?;
            let by = if cfg!(inf_canary_ddl_cause_names_reader) { self.shared.cell.0 } else { by };
            Some(inf_foundation::CellId(by))
        });
        #[cfg(inf_canary_ddl_fan_once)]
        self.shared.idx_marks_seen.set(board.marks_standing(seen));
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  index backfill (M4.5-S05, ADR-0216 D16): budgeted walk slices
    /// on the Maintenance class, then readiness publication and the D7
    /// catalog flip. Guarded on registry emptiness (one Vec-len load
    #[cfg_attr(not(feature = "doc"), allow(unused_variables, reason = "the walk is doc-only"))]
    fn maintain_backfill(&mut self, cx: &mut LoopCx<'_>) {
        #[cfg(feature = "doc")]
        if self.boot.is_none() {
            let mut store = self.shared.store.borrow_mut();
            if !store.idx_registry().is_empty() {
                // The cell's log for this tick: a walk that ends now ends at
                // its last staged seq, and a word waits for the watermark to
                // reach it (ADR-0227 D21 rule 5).
                store.idx_note_log(self.idx_log());
                // Step (1): the board's stop marks, before the restarts and
                // the pick (ADR-0227 D21 rule 1).
                self.read_stop_marks(&mut store);
                // Step (2): its spawn borrows the store, and the program's
                // first poll too, so this borrow ends first.
                drop(store);
                self.start_idx_rebuild(cx);
                let mut store = self.shared.store.borrow_mut();
                let budget = cx.budget(GroupClass::Maintenance);
                if budget > 0 {
                    let slice = inf_store::BackfillBudget {
                        max_docs: budget
                            .saturating_mul(4)
                            .min(inf_store::limits::BACKFILL_TICK_DOCS_MAX),
                        max_steps: budget
                            .saturating_mul(32)
                            .min(inf_store::limits::BACKFILL_TICK_STEPS_MAX),
                    };
                    let stats = store.idx_backfill_tick(cx.now, slice);
                    let units = (stats.docs_scanned + stats.reaped).min(u64::from(u32::MAX)) as u32
                        + stats.steps / 64;
                    if units > 0 {
                        cx.charge(GroupClass::Maintenance, units);
                    }
                }
                if let Some(control) = self.shared.control.borrow().as_ref() {
                    let board = control.index_board();
                    let cell = self.shared.cell.0;
                    // Step (4): the row as this tick reports it (ADR-0216 D7;
                    // ADR-0227 D21 rule 1), its words and its stop marks, 0
                    // where none is reported, each stored only where it
                    // changed: it makes the D17 rank rule self-healing.
                    // The ranks are derived once for the tick's reads.
                    let ranks = store.idx_slot_ranks();
                    let mut words = [0u64; crate::control::INDEX_SLOTS];
                    let mut marks = [0u64; crate::control::INDEX_SLOTS];
                    for (slot, generation) in store.idx_ready_reports(&ranks) {
                        words[slot] = generation;
                    }
                    for (slot, generation) in store.idx_stop_reports(&ranks) {
                        marks[slot] = generation;
                    }
                    board.publish_row(cell, &words, &marks);
                    for (id, slot, generation) in store.idx_fleet_candidates(&ranks) {
                        if board.fleet_ready(slot, generation) {
                            // The ADR-0216 D7 flip: monotone, per cell,
                            // generation-exact.
                            store
                                .idx_set_catalog_state(id, inf_store::IndexState::Ready)
                                .expect("Backfilling → Ready is an ADR-0075 D3 edge");
                        }
                    }
                    // Cell 0 reports what is `Ready` here until the hint
                    // says it is durable (ADR-0216 D20): the rebuild-class
                    // hint the sidecar load reads at the next boot (D8). A
                    // full inbox ends the tick's sends; the next retries.
                    if cell == 0 {
                        for pair in store.idx_ready_unconfirmed(&ranks, |slot| board.hint(slot)) {
                            if !control.report_ready(inf_store::ReadinessDelta(pair)) {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    /// Step (2) of the tick (ADR-0216 D6; ADR-0233 D2): where the cell
    /// serves, its one `idx-rebuild` slot holds no task, it has the control
    /// plane, its retry delay is over (`now` at or past it) and some request
    /// is asked, the next one's program starts in that slot, over the
    /// control plane read here. A cell past `Serving` starts none: its
    /// requests go with the process (ADR-0231 D2's `Quiet` reads connection
    /// slots, so a stop waits for no program). A held slot asks the class
    /// for no permit, so its census row counts no pass.
    #[cfg(feature = "doc")]
    fn start_idx_rebuild(&self, cx: &mut LoopCx<'_>) {
        // The plant: a stopping cell starts programs as a serving one does.
        let stopping =
            self.stop_phase() != StopPhase::Serving && !cfg!(inf_canary_ddl_stopping_cell_starts);
        if stopping || self.shared.idx_rebuild_held.get() {
            // The plant: a start due as the slot frees waits two ticks more.
            #[cfg(inf_canary_ddl_next_starts_late)]
            if self.shared.idx_rebuild_held.get() {
                self.shared.idx_rebuild_late.set(2);
            }
            return;
        }
        if cx.now < self.shared.idx_rebuild_due.get() {
            return;
        }
        #[cfg(test)]
        tests::probe((1, 0));
        // The asked check reads before the clone: a pass with nothing asked
        // writes no count the node's cells share (L1). The loop borrows the
        // handle; only the task that outlives the pass holds a clone.
        if !self.shared.store.borrow().idx_rebuild_any_asked() {
            // The plant: a slot freed with nothing asked holds no later start.
            #[cfg(inf_canary_ddl_next_starts_late)]
            self.shared.idx_rebuild_late.set(0);
            return;
        }
        let Some(control) = self.shared.control.borrow().clone() else { return };
        #[cfg(test)]
        tests::probe((0, 1));
        // The plants: a due start waits out the hold, a tick at a time; under
        // `rebuild_late` every start is held two ticks past its first.
        #[cfg(any(inf_canary_ddl_rebuild_late, inf_canary_ddl_next_starts_late))]
        {
            let late = self.shared.idx_rebuild_late.get();
            if late > 0 {
                self.shared.idx_rebuild_late.set(late - 1);
                return;
            }
            self.shared.idx_rebuild_late.set(if cfg!(inf_canary_ddl_rebuild_late) { 2 } else { 0 });
        }
        tasks::spawn_idx_rebuild(cx.executor, &self.shared, control);
    }

    /// The cell's durable log as this tick reads it: the last staged seq and
    /// the watermark, 0 and 0 on a cell without a durable plane.
    #[cfg(feature = "doc")]
    fn idx_log(&self) -> inf_store::IdxLog {
        use crate::durable::ack_class::AckClasses;
        self.shared.durable.borrow().as_ref().map_or(inf_store::IdxLog::default(), |durable| {
            let staged = durable.staged_seq();
            // The plant: the tick hands the keyspace its last staged seq as
            // the watermark, so a word stands before its log's sync.
            let synced = if cfg!(inf_canary_ddl_log_staged_as_durable) {
                staged
            } else {
                durable.durable_seq()
            };
            inf_store::IdxLog { staged, durable: synced }
        })
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  CLIENT KILL sweep: the registry carries each id's slab key
    /// (ADR-0124 D6), so the mark maps back to the connection.
    fn maintain_kills_and_config(&mut self, cx: &mut LoopCx<'_>) {
        let kills = {
            let mut clients = self.shared.node.clients.borrow_mut();
            let ids = clients.take_kill_requests();
            ids.into_iter().filter_map(|id| clients.conn_key(id)).collect::<Vec<u64>>()
        };
        for key in kills.into_iter().map(ConnKey::unpack) {
            self.close_at_once(cx, key);
        }
        // ---- pressure config push (M1-E3, hot-per-cell within one MAINTAIN
        // round): one u64 version compare per iteration; a real push only
        // when CONFIG SET (or boot wiring) touched the store.
        let config_version = self.shared.node.config.borrow().version();
        if config_version != self.config_pushed {
            self.config_pushed = config_version;
            crate::admin::push_pressure(&mut self.shared.store.borrow_mut(), &self.shared.node);
            // The connection knobs ride the same hot-per-cell sweep
            // (M1-S11 output caps; ADR-0123 `maxclients`/`tcp-keepalive`;
            // ADR-0193 D3 `timeout`).
            self.shared.knobs.set(crate::config::conn_knobs(
                &self.shared.node.config.borrow(),
                self.shared.cells,
            ));
            // `proto-max-bulk-len` (ADR-0122 D2): the accept-time limits,
            // and every live parser of this cell — bounded by the slab,
            // once per config change, never per command.
            let limits = crate::config::parser_limits(&self.shared.node.config.borrow());
            if limits != self.shared.parser_limits.get() {
                self.shared.parser_limits.set(limits);
                // ADR-0229 D7: the pairs' `Fmax` is read where the parser
                // limits are pushed, so a pair and this cell's parsers move
                // together; frames parsed under the old bound keep their
                // size and still go out.
                self.shared.fabric.borrow_mut().set_frame_bound(limits.max_frame_bytes);
                self.shared.conns.borrow_mut().for_each_mut(|conn| {
                    if let Some(reader) = conn.slot_parts().reader() {
                        reader.set_limits(limits);
                    }
                });
            }
        }
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  durable plane: segment prealloc rides MAINTAIN (rotation stays a
    /// pointer swap); durable counters flush into NodeInfo for INFO's
    /// persistence section.
    fn maintain_durable(&mut self, cx: &mut LoopCx<'_>) {
        if let Some(cell) = self.shared.durable.borrow_mut().as_mut() {
            let write_through_wanted = self.shared.store.borrow().has_always_namespace();
            cell.maintain(cx, write_through_wanted);
            if let Some(report) = cell.boot_report(cx.now)
                && let Some(board) = self.shared.node.recovery_board.borrow().as_ref()
            {
                board.slot(self.shared.cell.0).publish_boot(report);
            }
            // Manual checkpoint requests: the larger of the all-cell word
            // and this cell's slot (two Acquire loads, ADR-0159 A1.3/A1.6),
            // edge-detected — the persisted-epoch pattern (ADR-0221 D13).
            if let Some(control) = self.shared.control.borrow().as_ref() {
                let epoch = control.ckpt_board().requested(self.shared.cell.0);
                if epoch != self.ckpt_epoch_seen {
                    self.ckpt_epoch_seen = epoch;
                    cell.request_ckpt(epoch);
                }
            }
            // ---- checkpoint slice (M2-S10, ADR-0221 D11): its own deficit
            // class — a 10 GB walk can't starve expiry, and vice versa.
            let ckpt_budget = cx.budget(GroupClass::Checkpoint);
            if ckpt_budget > 0 {
                let anchor = self.shared.wall_anchor();
                let mut tier = self.shared.tier.borrow_mut();
                let used = cell.ckpt_slice(
                    &mut self.shared.store.borrow_mut(),
                    tier.as_mut(),
                    cx,
                    ckpt_budget,
                    anchor,
                );
                drop(tier);
                if used > 0 {
                    cx.charge(GroupClass::Checkpoint, used);
                }
            }
            // ---- MANIFEST + truncation slice (M2-S11/S12, ADR-0221 D15, D16):
            // watermark-gated swap machine (barriers ride the driver),
            // bounded segment forgets (unlinks delegated to the control
            // thread), orphan GC — charged to Maintenance.
            let control = self.shared.control.borrow();
            let unix_now_ms = self.shared.wall_anchor().unix_from_internal(cx.now);
            let mut tier = self.shared.tier.borrow_mut();
            let manifest_units = cell.manifest_slice(
                cx,
                control.as_deref(),
                unix_now_ms,
                &mut self.shared.store.borrow_mut(),
                tier.as_mut(),
            );
            let seals_owed = tier.as_ref().map_or(0, |tier| tier.commit_seals_owed());
            drop(tier);
            drop(control);
            if manifest_units > 0 {
                cx.charge(GroupClass::Maintenance, manifest_units);
            }
            publish_durable_stats(&self.shared.node, cell.stats());
            let node = &self.shared.node;
            node.ckpt_commit_seals_owed.set(u64::from(seals_owed));
            let ckpt = cell.ckpt_stats();
            let unix_now_ms = self.shared.wall_anchor().unix_from_internal(cx.now);
            node.ckpt_age_s.set(if ckpt.last_unix_ms == 0 {
                0
            } else {
                unix_now_ms.saturating_sub(ckpt.last_unix_ms) / 1000
            });
            node.ckpts_completed.set(ckpt.completed);
            node.ckpt_walks_behind.set(ckpt.walks_behind);
            node.ckpt_bound_splits.set(ckpt.bound_splits);
            node.ckpt_begins_unplaced.set(ckpt.begins_unplaced);
            node.ckpt_pressure.set(ckpt.pressure);
            node.ckpt_marker_reuses.set(ckpt.marker_reuses);
            node.ckpts_aborted.set(ckpt.aborted);
            node.ckpt_last_unix_ms.set(ckpt.last_unix_ms);
            node.ckpt_last_begin_lsn.set(ckpt.last_begin_lsn);
            node.ckpt_buffer_bytes.set(ckpt.buffer_bytes);
        }
    }

    /// Whether this cell's next completed sweep can observe what its last
    /// one could not: the sweep is part-way through the board (ADR-0159
    /// A1.4), or the cell's own slot published since the start of the last
    /// completed sweep (`interfaces-m2.md`, "Cells never fold the whole
    /// board"). False on a cell with no control plane.
    fn ckpt_observation_owed(&self) -> bool {
        let sweep = self.shared.ckpt_sweep.borrow();
        // Canary: the guard without its cursor term.
        #[cfg(not(inf_canary_ckpt_park_guard_cursor_skipped))]
        if sweep.in_progress() {
            return true;
        }
        // Canary: the guard without its own-slot term.
        #[cfg(inf_canary_ckpt_park_guard_own_slot_skipped)]
        return false;
        #[cfg(not(inf_canary_ckpt_park_guard_own_slot_skipped))]
        self.shared
            .control
            .borrow()
            .as_ref()
            .is_some_and(|control| control.ckpt_board().own_unobserved(&sweep))
    }

    /// One MAINTAIN concern of `maintain`, in phase order: the
    /// checkpoint-board sweep (ADR-0159 D4, A1.4). One step of at most
    /// `CKPT_BOARD_VISITS_PER_TURN` slot visits, charged one Maintenance
    /// unit. A completed sweep publishes the observation `WAIT` and DROP
    /// pacing read, and with it the cell's `LastSave`; when any slot
    /// published since the last one, the parked `INF.CKPT WAIT` pumps
    /// re-check their target (the M2-S20 wake).
    fn maintain_ckpt_sweep(&mut self, cx: &mut LoopCx<'_>) {
        let control = self.shared.control.borrow();
        let Some(control) = control.as_ref() else { return };
        if cx.budget(GroupClass::Maintenance) == 0 {
            return;
        }
        let step = control
            .ckpt_board()
            .sweep_step(&mut self.shared.ckpt_sweep.borrow_mut(), &self.shared.node.lastsave);
        cx.charge(GroupClass::Maintenance, 1);
        match step {
            crate::control::SweepStep::InProgress | crate::control::SweepStep::Unchanged => {}
            crate::control::SweepStep::Progressed => {
                self.shared.ckpt_waiters.wake_all(0);
            }
        }
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  DDL wakes (ADR-0015 D3): two Acquire loads per MAINTAIN, the
    /// catalog word and the ticket's generation; parked DDL pumps wake on
    /// either's edge. `INFO` reads the writer's gauges itself.
    fn maintain_control_wakes(&mut self) {
        if let Some(control) = self.shared.control.borrow().as_ref() {
            let epoch = control.persisted_epoch();
            if epoch != self.shared.ddl_epoch_seen.get() {
                self.shared.ddl_epoch_seen.set(epoch);
                self.shared.ddl_waiters.wake_all(0);
            }
            // ---- DDL-ticket releases (ADR-0108 D1): the same waitlist,
            // one more edge — a program parked on the ticket retries.
            let generation = control.ddl_generation();
            if generation != self.shared.ddl_gen_seen.get() {
                self.shared.ddl_gen_seen.set(generation);
                self.shared.ddl_waiters.wake_all(0);
            }
        }
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  the slices of closes and of bare unsubscriptions (ADR-0248 D1): each
    /// woken pump takes its own in the next turn's EXECUTE, after that turn's
    /// PARSE. One, and one more for each slice's worth of names the turn
    /// gained: names end as fast as clients gain them, so those that wait
    /// never pile up.
    fn maintain_slice_wakes(&mut self) {
        // Canary: every waiting pump takes one.
        if cfg!(inf_canary_subs_slice_wakes_all) {
            self.shared.slice_waiters.wake_all(());
        }
        let gained = self.shared.names_gained.take();
        for _ in 0..=gained / crate::limits::SUBSCRIPTION_SLICE_NAMES {
            if !self.shared.slice_waiters.wake_one(()) {
                break;
            }
        }
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  the pages of names this cell's own lists read (ADR-0248 D14): one
    /// list's a turn, however many wait, taken in the next turn's EXECUTE.
    fn maintain_page_wakes(&mut self) {
        self.shared.page_waiters.wake_one(());
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  the falls owed (ADR-0196 A2): the turn's budget is paid, then one lap
    /// of the slab makes them while it has room for their names. It stops at
    /// the first it has none for, and the next lap begins there, so a fall
    /// waits at most the turns that those ahead of it in the lap cost. A turn
    /// with no debt, in which none is owed, pays one load.
    fn maintain_falls(&self, cx: &mut LoopCx<'_>) {
        let falls = &self.shared.falls;
        if !falls.pay() {
            return;
        }
        let indices = self.shared.conns.borrow().indices();
        let begin = falls.lap_begin(indices);
        for offset in 0..indices {
            if falls.owed() == 0 {
                break;
            }
            let index = (begin + offset) % indices;
            let Some(key) = self.shared.conns.borrow().key_at(index) else { continue };
            let at = self.shared.step_at(key);
            match self.shared.with_conn(key, |conn| conn.lap_fall(at)) {
                None | Some(Lapped::Passed) => {}
                Some(Lapped::Held) => {
                    falls.begin_at(index);
                    break;
                }
                Some(Lapped::Fell(close)) => self.push_close(cx, key, close),
            }
        }
        let node = &self.shared.node;
        node.close_falls_owed.set(falls.owed() as u64);
        node.close_falls_deferred.set(falls.deferred());
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  stats flush: the cell's counters and gauges `INFO` reads, copied
    /// into `NodeInfo` once a MAINTAIN, before the connection sweep.
    fn maintain_stats_flush(&mut self, cx: &mut LoopCx<'_>) {
        let node = &self.shared.node;
        node.recv_dropped.set(self.shared.recv_dropped.get());
        node.waker_foreign_ops.set(cx.executor.waker_foreign_ops());
        node.accept_errors.set(self.shared.accept_errors.get());
        node.timers_armed_max.set(u64::from(cx.timers().armed_max()));
        {
            let gate = self.shared.gate.borrow();
            node.fabric_rtt_p50_ns.set(gate.round_trips().percentile(50.0));
            node.gate_full.set(gate.full());
            node.gate_stale.set(gate.stale());
        }
        node.wait_nodes_full.set(self.shared.wait_nodes.full());
        let ps = self.shared.pubsub.borrow();
        node.pubsub_channels.set(ps.indexed_channels());
        node.pubsub_patterns.set(ps.indexed_patterns());
        node.pubsub_state_bytes.set(ps.state_bytes() as u64);
        // The cell's wire buffers, whole: its receive pool, and the producer's
        // chunk scratch and its answers held across rounds (L5: every
        // allocation in a counted domain). The gauge has this one writer.
        #[cfg(feature = "doc")]
        let scratch = self.producer_out.bytes();
        #[cfg(not(feature = "doc"))]
        let scratch = 0;
        node.wire_buffers_bytes.set((cx.pool.reserved_bytes() + scratch) as u64);
        // The cell's `INF.QL` leg frame and statement cache, reserved with
        // the plane, and its `.SCAN` counters with its parked legs' bytes.
        #[cfg(feature = "query")]
        node.query_leg_frame_bytes
            .set(self.shared.query.leg_frame.borrow().retained_bytes() as u64);
        // Canary: MAINTAIN leaves the statement cache's gauge unset.
        #[cfg(feature = "query")]
        if !cfg!(inf_canary_ql_cache_gauge_unset) {
            node.query_statement_cache_bytes.set(self.shared.query.statement_cache_bytes() as u64);
        }
        #[cfg(feature = "query")]
        node.scan.set(self.shared.scan.gauges());
        // The cell's `INF.QL` counters with its statement cache's, at once.
        #[cfg(feature = "query")]
        node.query.set(self.shared.query.counters());
        #[cfg(feature = "doc")]
        node.reply_streams_in_use.set(u64::from(self.shared.producer.streams().streams_in_use()));
        // An open alone moves what `INFO` prints of them, and most turns had none.
        let store = self.shared.store.borrow();
        let counts = store.reply_counts();
        if counts.opens_decided != node.reply_counts.get().opens_decided {
            node.reply_counts.set(*counts);
        }
        node.reply_stream_keeps.set(self.shared.fabric.borrow().keeps());
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  the lap of the connections, a slice of the slots a turn, for what no
    /// client waits on: `conn_state_bytes`, which `INFO` prints and nothing
    /// decides on. It is the sum of the last lap that ended, each connection
    /// as its visit read it.
    fn maintain_conn_lap(&mut self, cx: &mut LoopCx<'_>) {
        if let Some(bytes) = self.shared.conns.borrow_mut().lap(cx.now) {
            self.shared.node.conn_state_bytes.set(bytes as u64);
        }
    }

    /// One MAINTAIN concern of `maintain`, in phase order:
    ///  the connection sweep: `timeout`, the output caps, the Keeps due to
    /// the streams that wait, and the connection gauges.
    fn maintain_conn_sweep(&mut self, cx: &mut LoopCx<'_>) {
        let node = &self.shared.node;
        let knobs = self.shared.knobs.get();
        let now_ms = cx.now.as_millis();
        let clock = SweepClock::new(cx.now, &self.shared);
        let stall = self.shared.stall();
        let mut conns = self.shared.conns.borrow_mut();
        let mut draining = 0usize;
        let mut idle: Vec<ConnKey> = Vec::new();
        conns.for_each_keyed_mut(|key, conn| {
            conn.want_keeps(stall, |owes| {
                self.shared.fabric.borrow_mut().want_step(key.slot, owes);
            });
            // `timeout` (ADR-0193 D1, D3): only a slot the server owes
            // nothing is judged, idle since the later of its clock and the
            // stall's end; one owed past its clock is counted, never closed.
            // A closing or draining slot is not judged, so
            // `idle_disconnections` counts each close once.
            if knobs.timeout_ms != 0 {
                match conn.idleness(&clock) {
                    Idleness::Idle(since) if since.expired(&clock, knobs.timeout_ms) => {
                        idle.push(key);
                    }
                    Idleness::Serving { since_ms } if clock.past(since_ms, knobs.timeout_ms) => {
                        // Canary: the clock alone judges, the server's work unread.
                        if cfg!(inf_canary_timeout_receive_clock_only) {
                            idle.push(key);
                        } else if !cfg!(inf_canary_timeout_deferral_uncounted) {
                            // Canary: the deferral is kept, never counted.
                            let deferrals = &node.idle_sweep_deferrals_cell;
                            deferrals.set(deferrals.get() + 1);
                        }
                    }
                    Idleness::Closing
                    | Idleness::Subscribed
                    | Idleness::Serving { .. }
                    | Idleness::Idle(_) => {}
                }
            }
            // The output-buffer class follows the subscription state
            // (Redis's CLIENT_PUBSUB flag; ADR-0123 D4). Soft-cap aging
            // continues between deliveries (M1-S11): a stalled client
            // over the soft limit dies on schedule even when nothing
            // more is written to it.
            let subscribed = !conn.cx.subscriptions.is_empty();
            let caps = if subscribed { knobs.cob_pubsub } else { knobs.cob_normal };
            let id = conn.cx.id;
            // The output cap reads the two states that hold the descriptor
            // and `out`; a closing or draining slot is skipped.
            let link = match conn.slot_parts() {
                SlotMut::Active { link, .. }
                | SlotMut::Open { link }
                | SlotMut::Ended { link, .. } => link,
                SlotMut::Closing { .. } => return,
                SlotMut::Draining { .. } => {
                    draining += 1;
                    return;
                }
            };
            if link.cob_soft_since_ms != 0 || caps != (0, 0, 0) {
                enforce_output_cap(node, link, id, now_ms, caps);
            }
        });
        // The slab's draining count, which the accept's active share reads,
        // is the walk's, so `draining <= live` (ADR-0123 A1). One compare a
        // sweep.
        assert_eq!(
            draining,
            conns.draining(),
            "draining-count-drift: the slab's count is not the walk's"
        );
        self.shared.falls.judge_owed(&mut conns);
        // `active` (ADR-0123 A1): Active, Flushing and Closing slots; a
        // draining slot is the third population, read beside it.
        node.connections.set((conns.live() - draining) as u64);
        node.draining_connections.set(draining as u64);
        node.conn_queue_reserved_bytes.set((conns.live() * ConnQueue::RESERVED_BYTES) as u64);
        drop(conns);
        // Recycle-pool residency (v0.4.0-alpha RSS-attribution gauges):
        // running sums maintained at the push/pop sites, flushed here.
        node.reply_pool_bytes.set(self.shared.reply_pool_bytes.get());
        node.cmd_pool_bytes.set(self.shared.cmd_pool_bytes.get());
        let shared = Rc::clone(&self.shared);
        for key in idle {
            shared.node.idle_disconnections.set(shared.node.idle_disconnections.get() + 1);
            self.close_at_once(cx, key);
        }
    }
}

/// Flushes the durable cell's counters into `NodeInfo` for `INFO
/// persistence` (the S21 vocabulary), once per MAINTAIN.
fn publish_durable_stats(node: &NodeInfo, stats: crate::durable::DurableStats) {
    node.log_records_appended.set(stats.records_appended);
    node.log_pending_bytes.set(stats.pending_log_bytes);
    node.log_last_durable_lsn.set(stats.last_durable_lsn);
    node.log_watermark_lag.set(stats.watermark_lag_lsn);
    node.log_fsyncs_completed.set(stats.fsyncs_completed);
    node.log_acks_gated.set(stats.acks_gated);
    node.log_frames_queued.set(stats.frames_queued);
    node.log_staging_bytes.set(stats.staging_resident_bytes);
    node.manifests_published.set(stats.manifests_published);
    node.manifests_aborted.set(stats.manifests_aborted);
    node.manifest_abandoned.set(stats.manifest_abandoned);
    node.ckpt_end_syncs.set(stats.ckpt_end_syncs);
    node.ckpt_end_sync_ns_sum.set(stats.ckpt_end_sync_ns_sum);
    node.ckpt_gate_waits.set(stats.ckpt_gate_waits);
    node.ckpt_gate_wait_ns_max.set(stats.ckpt_gate_wait_ns_max);
    node.ckpt_gate_wait_ns_sum.set(stats.ckpt_gate_wait_ns_sum);
    node.ckpt_in_progress.set(stats.ckpt_in_progress);
    node.segments_truncated.set(stats.segments_truncated);
    node.fsyncs_per_sec.set(stats.fsyncs_per_sec);
    node.acks_per_sec.set(stats.acks_per_sec);
    node.fsync_p50_us.set(stats.fsync_p50_us);
    node.fsync_p99_us.set(stats.fsync_p99_us);
    node.fsync_p999_us.set(stats.fsync_p999_us);
    node.fsync_group_p50.set(stats.fsync_group_p50);
    node.fsync_group_p99.set(stats.fsync_group_p99);
    node.log_write_stall_p50_us.set(stats.write_stall_p50_us);
    node.log_write_stall_p99_us.set(stats.write_stall_p99_us);
    node.log_write_stall_p999_us.set(stats.write_stall_p999_us);
    node.log_staging_capacity.set(stats.staging_capacity_bytes);
    node.log_admission_parked.set(stats.admission_parked);
    node.log_admission_parked_total.set(stats.admission_parked_total);
    node.fsyncs_linked.set(stats.fsyncs_linked);
    node.fsyncs_seal.set(stats.fsyncs_seal);
    node.fsyncs_standalone.set(stats.fsyncs_standalone);
    node.barrier_class_fua.set(stats.barrier_class_fua);
    node.io_class_configured_fua.set(stats.io_class_configured_fua);
    node.fsyncs_fua.set(stats.fsyncs_fua);
    node.fua_p50_us.set(stats.fua_p50_us);
    node.fua_p99_us.set(stats.fua_p99_us);
    node.log_padding_bytes.set(stats.log_padding_bytes);
    node.zero_fill_bytes.set(stats.zero_fill_bytes);
    node.rotations_unzeroed.set(stats.rotations_unzeroed);
    node.rotations_upgrade.set(stats.rotations_upgrade);
    node.reopened_packed_tails.set(stats.reopened_packed_tails);
    node.barrier_class_degraded.set(stats.barrier_class_degraded);
    node.frames_in_flight.set(stats.frames_in_flight);
    node.frames_in_flight_max.set(stats.frames_in_flight_max);
    node.frame_waits_barrier.set(stats.frame_waits_barrier);
    node.frame_waits_rotation.set(stats.frame_waits_rotation);
    node.frame_waits_reorder.set(stats.frame_waits_reorder);
    node.frame_waits_space.set(stats.frame_waits_space);
    node.frame_waits_ledger.set(stats.frame_waits_ledger);
    node.frame_waits_ack_map.set(stats.frame_waits_ack_map);
    node.ledger_prealloc_deferrals.set(stats.ledger_prealloc_deferrals);
    node.frame_waits_extent.set(stats.frame_waits_extent);
    node.extent_parks.set(stats.extent_parks);
    node.turn_refused.set(stats.turn_refused);
    node.frame_waits_fill.set(stats.frame_waits_fill);
    node.fill_window_us.set(stats.fill_window_us);
    node.fill_target_bytes.set(stats.fill_target_bytes);
    node.frame_waits_group.set(stats.frame_waits_group);
    node.flush_group_window_us.set(stats.flush_group_window_us);
    node.frame_records_last.set(stats.frame_records_last);
    node.group_round_target.set(stats.group_round_target);
    node.io_provenance.set(stats.io_provenance);
    node.fsyncs_completion.set(stats.fsyncs_completion);
    node.log_segments_live.set(stats.log_segments_live);
    // M4.5-S36 (ADR-0088 D7): the device budget's ledger, the
    // checkpoint domain's bytes, the derived trigger, the figure.
    node.io_budget.set(stats.io_budget);
    node.io_budget_model_absent.set(stats.io_budget_model_absent);
    node.io_budget_write_bytes_per_s.set(stats.io_budget_write_bytes_per_s);
    node.io_budget_read_bytes_per_s.set(stats.io_budget_read_bytes_per_s);
    node.frame_waits_pace.set(stats.frame_waits_pace);
    node.log_frame_bytes.set(stats.log_frame_bytes);
    node.ckpt_bytes_total.set(stats.ckpt_bytes_total);
    node.ckpt_bytes_last.set(stats.ckpt_bytes_last);
    node.ckpt_padding_bytes.set(stats.ckpt_padding_bytes);
    node.manifest_bytes_total.set(stats.manifest_bytes_total);
    node.ckpt_interval_bytes.set(stats.ckpt_interval_bytes);
    node.ckpt_replay_bytes_per_s.set(stats.ckpt_replay_bytes_per_s);
    node.ckpt_cap_bytes.set(stats.ckpt_cap_bytes);
    node.ckpt_records_since_begin.set(stats.ckpt_records_since_begin);
    node.ckpt_io_mode_buffered.set(stats.ckpt_io_mode_buffered);
    node.ckpt_io_mode_downgrades.set(stats.ckpt_io_mode_downgrades);
    node.write_amp_milli_log_checkpoint.set(stats.write_amp_milli_log_checkpoint);
    node.write_amp_log_checkpoint_undefined.set(stats.write_amp_log_checkpoint_undefined);
    node.accounted_host_write_bytes.set(stats.accounted_host_write_bytes);
    node.write_amp_milli_accounted_host.set(stats.write_amp_milli_accounted_host);
    node.segments_recycled.set(stats.segments_recycled);
    node.recycle_misses.set(stats.recycle_misses);
    node.recycle_fallbacks.set(stats.recycle_fallbacks);
    node.recycle_pool_bytes.set(stats.recycle_pool_bytes);
    node.recycle_pool_full.set(stats.recycle_pool_full);
    node.recycle_sentinels.set(stats.recycle_sentinels);
    node.segment_rotations.set(stats.segment_rotations);
    node.segment_preallocs.set(stats.segment_preallocs);
    node.segment_inline_preallocs.set(stats.segment_inline_preallocs);
    node.segment_prealloc_failures.set(stats.segment_prealloc_failures);
    node.recycle_waits_started.set(stats.recycle_waits_started);
    node.recycle_waits_satisfied.set(stats.recycle_waits_satisfied);
    node.recycle_waits_expired.set(stats.recycle_waits_expired);
    node.recycle_wait_active_bytes_max.set(stats.recycle_wait_active_bytes_max);
}

/// Records a cold-read receipt the dispatch decided (ADR-0181 R1). A foreign
/// receipt is the host's to count; the dispatch has nothing more to do with
/// either answer.
fn record_cold_receipt(
    cold: &inf_runtime::ColdReads,
    token: inf_runtime::CompletionToken,
    result: Result<(), i32>,
    now_us: u64,
) {
    match cold.record_completion(token, result, now_us) {
        inf_runtime::ColdReceipt::Recorded | inf_runtime::ColdReceipt::Foreign => {}
    }
}

/// A drain with no event: a MAINTAIN slice's, a turn's, the iteration's
/// (ADR-0229 A2 rule 4); nothing without `test-support`.
#[inline]
fn drain_step<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    step: RetainedStep,
    now: Nanos,
    always: bool,
) {
    shared.observer.retained(&shared.store, step, shared.cell, now, always);
}

/// MAINTAIN's release turn (ADR-0229 D9), charged to Maintenance, and its
/// batch, handed even empty when the queue was not (ADR-0229 A2 rule 4).
fn release_turn<O: PlaneObserver + 'static, F: SegmentFs + Clone + 'static>(
    shared: &Shared<O, F>,
    cx: &mut LoopCx<'_>,
) {
    #[cfg(feature = "test-support")]
    let queued = shared.store.borrow().retained_queued();
    #[cfg(not(feature = "test-support"))]
    let queued = false;
    let released = shared.store.borrow_mut().release_retained_turn();
    if released.versions_freed > 0 {
        cx.charge(GroupClass::Maintenance, released.versions_freed);
    }
    // The plant (I36): the turn's frees reach the iteration's drain.
    if !cfg!(inf_canary_reply_turn_merged) {
        drain_step(shared, RetainedStep::ReleaseTurn, cx.now, queued);
    }
}

#[cfg(all(test, feature = "doc"))]
mod tests {
    //! Step (2)'s steady state (ADR-0233 D2): the loop borrows the node-shared
    //! control handle, and only the task that outlives the pass clones it.

    use core::cell::Cell;

    use inf_store::{IndexId, IndexKeyType, IndexSpec, IndexState, NsId, NsMode, NsSpec};

    use crate::plane::wire_rig::Rig;

    thread_local! {
        /// Step (2)'s passes past its delay and the control handle's clones
        /// among them, on this test's thread (the rig runs every cell on it).
        static PROBE: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
    }

    /// Step (2)'s count: a pass past its delay, or a clone of the handle.
    pub(super) fn probe((passes, clones): (u64, u64)) {
        let (p, c) = PROBE.get();
        PROBE.set((p + passes, c + clones));
    }

    /// A copy declared on cell 0 of two, nothing asked: cell 1 holds none, so
    /// it never reads `Ready` and no word reaches the writer. Past its delay at
    /// every pass, step (2) reads the asked mask and returns before the clone,
    /// so no pass writes the count every cell shares (L1). Red where the clone
    /// precedes the check: every pass clones.
    #[test]
    fn a_pass_with_nothing_asked_clones_no_control_handle() {
        let ns = NsId(21);
        let spec = NsSpec {
            id: ns,
            name: b"lane".to_vec(),
            mode: NsMode::Memory,
            fsync: None,
            policy: None,
            maxmemory: None,
            tier: None,
            path_entries_max: None,
        };
        PROBE.set((0, 0));
        let mut rig = Rig::with_control(2, &[spec]);
        let program = inf_doc::path::compile(b"$.tag").expect("a path").as_bytes().to_vec();
        let key_type = IndexKeyType::Utf8;
        let (id, generation, state) = (IndexId(1), 1, IndexState::Declared);
        let index = IndexSpec { id, generation, ns, name: b"i".to_vec(), program, key_type, state };
        rig.cells[0].plane.shared.store.borrow_mut().idx_create(index).expect("a declaration");
        rig.rounds(16);
        let (passes, clones) = PROBE.get();
        assert!(passes > 0, "VACUOUS: step (2) never passed its delay");
        assert_eq!(clones, 0, "{passes} passes with nothing asked cloned the handle");
    }
}

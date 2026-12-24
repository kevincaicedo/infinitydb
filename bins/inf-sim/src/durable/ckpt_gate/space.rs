//! A cell whose log cannot make its next segment, with a checkpoint to take.
//!
//! Only a published checkpoint's truncation frees a segment, so a frame staged
//! with none would wait for the checkpoint that waits for it. From the
//! MAINTAIN that finds no space every durable writer is refused, the geometry
//! holds what is staged, and one block is left for a begin marker (ADR-0221
//! D3). The fault is the tree's `prealloc_no_space`, armed for the rotation.
//!
//! - **a swap in flight** (`everysec` and `always`): every writer, plain,
//!   document, tiered inline, blob, shadow and delete run, answers `NOSPACE`
//!   within ten virtual seconds with nothing staged or applied; the swap ends
//!   in that time, its truncation frees a segment, and each then writes.
//!   The same of a cell that owns the keys of another cell's client: each
//!   write reaches it over the fabric.
//! - **the checkpoint refused 1, 16 and 64 times, then a cut**: a life stages
//!   one marker, however many attempts end; each life that has a block begins,
//!   and the one that has none begins nothing and refuses writes.
//! - **the discovery over a full staging buffer, a checkpoint due**: the begin
//!   waits, and follows the buffer's seal.
//! - **a document over a part-full staging buffer**, its estimate above what is
//!   left: it parks for the frame's release and asks again, the space with it.
//! - **a name a refused creation left**: the space back, the cell reopens.

use std::os::fd::RawFd;

use inf_foundation::CellId;
use inf_foundation::fault::{FaultSpec, arm, disarm};
use inf_log::fault::{CKPT_CREATE_FAIL, PREALLOC_NO_SPACE};
use inf_log::fs::SegmentFs;
use inf_log::{parse_segment_file_name, segment_file_name};
use inf_server::CkptTarget;
use inf_store::SlotRouter;

use super::*;

/// A ring of 62 KiB beside them.
const SMALL_SEGMENT_BYTES: u32 = 128 << 10;
/// What a command, a swap or a reopening may take.
const ANSWER_IN: Nanos = Nanos(10_000_000_000);
const REFUSED: &[u8] = b"-ERR durable write refused: log storage exhausted (NOSPACE)\r\n";
/// The fill that pushes the cold keys out of memory.
const FILL: usize = 4_000;
const FILL_BYTES: usize = 1 << 10;

/// Disarms the leg's points however it ends: the registry is the thread's.
struct Armed;

impl Drop for Armed {
    fn drop(&mut self) {
        disarm(PREALLOC_NO_SPACE);
        disarm(CKPT_CREATE_FAIL);
    }
}

/// A node with a plain durable namespace, `gate`, and a tiered one, `tier`.
struct Leg {
    life: Life,
    plain: MiniClient,
    tier: MiniClient,
    /// What each key ends in: the watched cell's hash tag.
    tag: String,
    _armed: Armed,
}

/// The hash tag of the last cell's keys, where the client is on another.
fn tag(cells: u16) -> String {
    if cells == 1 {
        return String::new();
    }
    let router = SlotRouter::new_contiguous(cells);
    let owned = |tag: &String| router.is_local(tag.as_bytes(), CellId(cells - 1));
    (0..10_000).map(|n| format!("{{{n}}}")).find(owned).expect("every owner is reachable")
}

/// One writer's command, each on a key of its own.
const WRITERS: [(&str, bool); 8] = [
    ("SET", false),
    ("JSON.SET", false),
    ("JSON.SET over the ring's estimate", false),
    ("tiered SET", true),
    ("blob SET", true),
    ("shadow SET", true),
    ("tiered APPEND", true),
    ("tiered DEL", true),
];

fn command(writer: &str, tag: &str) -> Argv {
    let key = |name: &str| [name, tag].concat().into_bytes();
    let text = |padding: usize| [b"{\"a\":1}".as_slice(), &vec![b' '; padding]].concat();
    match writer {
        "SET" => vec![b"SET".to_vec(), key("w:plain"), padded("w", 1, 100)],
        "JSON.SET" => vec![b"JSON.SET".to_vec(), key("w:doc"), b"$".to_vec(), text(0)],
        "JSON.SET over the ring's estimate" => {
            vec![b"JSON.SET".to_vec(), key("w:wide"), b"$".to_vec(), text(40 << 10)]
        }
        "tiered SET" => vec![b"SET".to_vec(), key("w:new"), padded("w", 2, 100)],
        "blob SET" => vec![b"SET".to_vec(), key("w:blob"), padded("w", 3, 6 << 10)],
        "shadow SET" => vec![b"SET".to_vec(), key("c:0"), padded("w", 4, 100)],
        "tiered APPEND" => vec![b"APPEND".to_vec(), key("w:app"), padded("w", 5, 100)],
        "tiered DEL" => vec![b"DEL".to_vec(), key("c:1")],
        other => panic!("no writer {other}"),
    }
}

impl Leg {
    /// `threshold` is the tiered namespace's `BLOB-THRESHOLD`.
    fn boot(shape: &Shape, observer: &TraceObserver, threshold: &[u8]) -> Leg {
        let mut life = Life::first(shape, observer);
        let mut setup = MiniClient::connect(&mut life.node, 0);
        life.ok(&mut setup, &[b"CONFIG", b"SET", b"tiered-shadow-overwrite", b"yes"]);
        let create: &[&[u8]] =
            &[b"INF.NS", b"CREATE", b"gate", b"MODE", b"durable", b"FSYNC", shape.class];
        life.ok(&mut setup, create);
        let tiered: &[&[u8]] = &[
            b"INF.NS",
            b"CREATE",
            b"tier",
            b"MODE",
            b"durable",
            b"FSYNC",
            shape.class,
            b"MEM-BUDGET",
            b"3mb",
            b"MUTABLE-FRACTION",
            b"10",
            b"MAINTAIN-SLICE",
            b"1mb",
            b"BLOB-THRESHOLD",
            threshold,
            b"TIER-IO-MODE",
            b"buffered",
        ];
        life.ok(&mut setup, tiered);
        let (plain, tier) = clients(&mut life);
        let tag = tag(shape.scenario().cells);
        let mut leg = Leg { life, plain, tier, tag, _armed: Armed };
        for at in (0..FILL).step_by(MSET_KEYS) {
            let mut argv: Argv = vec![b"MSET".to_vec()];
            for n in at..at + MSET_KEYS {
                let tag = if at == 0 { "c" } else { "f" };
                let key = format!("{tag}:{n}{}", leg.tag).into_bytes();
                argv.extend([key, padded(tag, n, FILL_BYTES)]);
            }
            assert_eq!(leg.call(true, &argv), b"+OK\r\n");
        }
        leg.life.run_for(SETTLED);
        leg.checkpoint();
        leg
    }

    /// A requested checkpoint, published.
    fn checkpoint(&mut self) {
        let published = self.life.stats().manifests_published;
        assert_eq!(self.call(false, &[b"INF.CKPT".to_vec()]), b"+OK\r\n");
        self.life.until("a checkpoint", |life| life.stats().manifests_published > published);
        self.life.run_for(SETTLED);
    }

    /// `argv`'s reply on the tiered or the plain connection, in time.
    fn call(&mut self, tiered: bool, argv: &[Vec<u8>]) -> Vec<u8> {
        let name = String::from_utf8_lossy(&argv[0]).into_owned();
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        let client = if tiered { &mut self.tier } else { &mut self.plain };
        client.send(&mut self.life.node, &argv);
        let until = self.life.clock.now().saturating_add(ANSWER_IN);
        loop {
            self.life.step();
            if let Some(reply) = client.recv(&mut self.life.node) {
                return reply;
            }
            assert!(self.life.clock.now() < until, "unanswered: {name}");
        }
    }

    fn fill(&mut self, n: usize) -> Vec<u8> {
        let key = format!("filler{}", self.tag).into_bytes();
        self.call(false, &[b"SET".to_vec(), key, padded("x", n, 2_000)])
    }

    /// Plain writes until one is refused: the rotation found no space.
    fn close(&mut self) {
        arm(PREALLOC_NO_SPACE, FaultSpec::Always);
        for n in 0..STEPS_MAX as usize {
            let reply = self.fill(n);
            if reply == REFUSED {
                return;
            }
            assert_eq!(reply, b"+OK\r\n");
        }
        panic!("VACUOUS exhaustion: no write was refused");
    }

    /// The next segment's name, left as a creation refused past its
    /// `create_new` leaves it.
    fn leave_the_next_name(&self) {
        let log = Path::new("node/shard-0/log");
        let names = self.life.disk.list_dir(log).expect("the log directory");
        let last = names.iter().filter_map(|name| parse_segment_file_name(name)).max();
        let next = log.join(segment_file_name(last.expect("a segment").next()));
        drop(self.life.disk.create_meta(&next).expect("the name"));
    }

    fn records(&self) -> u64 {
        self.life.stats().records_appended
    }

    /// Every writer is refused, nothing staged.
    fn all_refused(&mut self) {
        for (writer, tiered) in WRITERS {
            let records = self.records();
            let argv = command(writer, &self.tag);
            let reply = self.call(tiered, &argv);
            let shown = String::from_utf8_lossy(&reply).into_owned();
            assert_eq!(reply, REFUSED, "{writer} at the exhaustion answered {shown}");
            assert_eq!(self.records(), records, "{writer}: a refused write staged a record");
        }
        let absent = [(false, "w:plain"), (false, "w:wide"), (true, "w:new"), (true, "w:app")];
        for (tiered, key) in absent {
            let argv = [b"EXISTS".to_vec(), [key, &self.tag].concat().into_bytes()];
            let reply = self.call(tiered, &argv);
            assert_eq!(reply, b":0\r\n", "{key}: a refused write applied");
        }
    }

    /// Every writer is admitted, asking again while the log reopens.
    fn all_admitted(&mut self) {
        for (writer, tiered) in WRITERS {
            let until = self.life.clock.now().saturating_add(ANSWER_IN);
            let argv = command(writer, &self.tag);
            loop {
                let reply = self.call(tiered, &argv);
                if reply != REFUSED {
                    assert!(!reply.starts_with(b"-"), "{writer} reopened to {reply:?}");
                    break;
                }
                assert!(self.life.clock.now() < until, "{writer}: the cell never reopened");
            }
        }
    }

    /// Plain writes of `big`, half a segment each, until the next one's frame
    /// rotates the log: the second past a rotation is the last before the next.
    fn fill_to_a_rotation(&mut self, big: &[u8]) {
        let mut past = 0;
        while past < 2 {
            let rotations = self.life.stats().segment_rotations;
            let reply = self.call(false, &[b"SET".to_vec(), b"big".to_vec(), big.to_vec()]);
            assert_eq!(reply, b"+OK\r\n");
            self.life.run_for(SETTLED);
            past = if self.life.stats().segment_rotations > rotations { 1 } else { past + 1 };
        }
    }

    /// Sends `argv` but its last two bytes, all of it taken by the cell.
    fn held_back(&mut self, tiered: bool, argv: &[&[u8]]) -> RawFd {
        let fd = if tiered { self.tier.fd } else { self.plain.fd };
        self.held_back_on(fd, argv)
    }

    fn held_back_on(&mut self, fd: RawFd, argv: &[&[u8]]) -> RawFd {
        let bytes = super::super::encode(argv);
        let net = &self.life.node.nets[0];
        net.borrow_mut().client_send(fd, &bytes[..bytes.len() - 2]);
        self.life.until("a held command", |life| life.node.nets[0].borrow().unread(fd) == Some(0));
        fd
    }

    /// The last two bytes of the command `fd` holds back.
    fn finish(&mut self, fd: RawFd) {
        self.life.node.nets[0].borrow_mut().client_send(fd, b"\r\n");
    }

    /// The power cut and the next life, its points armed as they were.
    fn cut(self, shape: &Shape, observer: &TraceObserver) -> Leg {
        let Leg { life, tag, _armed, .. } = self;
        let mut life = life.cut_and_reboot(shape, observer, 0x9A7E_0006);
        let (plain, tier) = clients(&mut life);
        Leg { life, plain, tier, tag, _armed }
    }
}

/// A connection on each namespace.
fn clients(life: &mut Life) -> (MiniClient, MiniClient) {
    let plain = life.client();
    let mut tier = MiniClient::connect(&mut life.node, 0);
    life.ok(&mut tier, &[b"INF.NS", b"USE", b"tier"]);
    (plain, tier)
}

fn shape(seed: u64, class: &'static [u8]) -> Shape {
    // The setup's checkpoint sealed its tier file, which confirmed a page more
    // (ADR-0247 D3), so the walk's image is about 1 MiB: a second at this pace.
    Shape {
        class,
        pace: 1_000_000,
        section_bytes: 32 << 10,
        segment_bytes: SMALL_SEGMENT_BYTES,
        ..Shape::everysec(seed)
    }
}

/// Row 6, and the document of row 16: the swap in flight at the exhaustion.
fn through_exhaustion(shape: &Shape) {
    let observer = TraceObserver::default();
    let mut leg = Leg::boot(shape, &observer, b"4kb");
    let (published, truncated) = {
        let stats = leg.life.stats();
        (stats.manifests_published, stats.segments_truncated)
    };
    // Segments for the swap's truncation to free.
    for n in 0..200 {
        assert_eq!(leg.fill(n), b"+OK\r\n");
    }
    assert_eq!(leg.call(false, &[b"INF.CKPT".to_vec()]), b"+OK\r\n");
    leg.life.until("the walk", |life| life.stats().ckpt_in_progress == 1);
    leg.close();
    assert_eq!(leg.life.stats().ckpt_in_progress, 1, "VACUOUS swap: none was in flight");
    leg.all_refused();
    let until = leg.life.clock.now().saturating_add(ANSWER_IN);
    while leg.life.stats().segments_truncated == truncated {
        leg.life.step();
        assert!(
            leg.life.clock.now() < until,
            "a swap open at the exhaustion never freed a segment"
        );
    }
    assert!(leg.life.stats().manifests_published > published, "freed by the swap");
    disarm(PREALLOC_NO_SPACE);
    leg.all_admitted();
    assert_eq!(leg.life.stats().segment_inline_preallocs, 0, "a rotation met no next segment");
    leg.checkpoint();
}

#[test]
fn a_cell_out_of_log_space_refuses_every_writer_and_its_swap_reopens_it() {
    for seed in 0..CONTROL_SEEDS {
        through_exhaustion(&shape(seed, b"everysec"));
        through_exhaustion(&shape(seed, b"always"));
    }
}

/// The exhausted cell owns every key of a client of another cell, so each
/// write, plain, document and tiered, is admitted or refused where the fabric
/// takes it, under the same rule.
#[test]
fn a_cell_out_of_log_space_refuses_the_writers_of_another_cell() {
    let two = |seed, class| Shape {
        tune: |scenario| DurableScenario { cells: 2, ..scenario },
        ..shape(seed, class)
    };
    for seed in 0..CONTROL_SEEDS {
        through_exhaustion(&two(seed, b"everysec"));
        through_exhaustion(&two(seed, b"always"));
    }
}

/// The name of the segment whose creation was refused is there, and no frame
/// under it: with the space back the cell takes it and reopens.
#[test]
fn a_name_a_refused_creation_left_does_not_keep_a_cell_closed() {
    for io_mode in [SegmentIoMode::Buffered, SegmentIoMode::Direct] {
        let observer = TraceObserver::default();
        let shape = Shape { io_mode: Some(io_mode), ..shape(0, b"everysec") };
        let mut leg = Leg::boot(&shape, &observer, b"4kb");
        leg.close();
        leg.leave_the_next_name();
        let before = leg.life.stats();
        assert!(before.segment_prealloc_failures > 0, "VACUOUS left-name: none was refused");
        disarm(PREALLOC_NO_SPACE);
        leg.all_admitted();
        // The log goes on into the segment of that name.
        for n in 0..200 {
            let argv = [b"SET".to_vec(), b"filler".to_vec(), padded("x", n, 2_000)];
            assert_eq!(leg.call(false, &argv), b"+OK\r\n");
        }
        assert!(leg.life.stats().segment_rotations > before.segment_rotations, "{io_mode:?}");
        leg.checkpoint();
    }
}

/// The control: the point never armed, the same writers are admitted.
#[test]
fn the_same_writers_with_space_are_admitted() {
    let observer = TraceObserver::default();
    let shape = shape(0, b"everysec");
    let mut leg = Leg::boot(&shape, &observer, b"4kb");
    leg.all_admitted();
    assert_eq!(leg.life.stats().segment_prealloc_failures, 0);
}

/// Row 7: `refusals` refused checkpoints a life, a cut before any commit, life
/// after life until one finds no block for its marker.
fn markers(seed: u64, refusals: u64) -> bool {
    let observer = TraceObserver::default();
    let shape = shape(seed, b"always");
    let mut leg = Leg::boot(&shape, &observer, b"4kb");
    leg.close();
    for life in 0..40 {
        let (records, published) = (leg.records(), leg.life.stats().manifests_published);
        arm(CKPT_CREATE_FAIL, FaultSpec::Always);
        assert_eq!(leg.call(false, &[b"INF.CKPT".to_vec()]), b"+OK\r\n");
        let aborted = leg.life.node.plane(0).ckpt_stats_for_sim().1;
        leg.life.until("the refusals", |life| {
            life.stats().ckpt_begins_unplaced > 0
                || life.node.plane(0).ckpt_stats_for_sim().1 >= aborted + refusals
        });
        let stats = leg.life.stats();
        let staged = leg.records() - records;
        assert_eq!(leg.life.stats().manifests_published, published, "no attempt committed");
        assert_eq!(leg.call(false, &command("SET", "")), REFUSED, "life {life} at the exhaustion");
        if stats.ckpt_begins_unplaced > 0 {
            assert_eq!(staged, 0, "life {life}: a marker without a block");
            let info = leg.call(false, &[b"INFO".to_vec(), b"persistence".to_vec()]);
            assert_told(&info, &stats, &leg.life.stats(), &["ckpt_begins_unplaced"]);
            disarm(CKPT_CREATE_FAIL);
            disarm(PREALLOC_NO_SPACE);
            leg.all_admitted();
            return true;
        }
        assert_eq!(staged, 1, "life {life}: {refusals} ended attempts spent {staged} markers");
        assert!(stats.ckpt_marker_reuses >= refusals - 1, "each began at the ended one's");
        leg = leg.cut(&shape, &observer);
        leg.life.until("the exhaustion found", |life| life.stats().segment_prealloc_failures > 0);
    }
    disarm(CKPT_CREATE_FAIL);
    disarm(PREALLOC_NO_SPACE);
    leg.checkpoint();
    false
}

#[test]
fn a_closed_cell_spends_one_marker_a_life_whatever_its_attempts() {
    let mut unplaced = 0;
    for refusals in [1, 16, 64] {
        // An odd seed's segments are `Direct`: a marker's frame is a block.
        unplaced += u64::from(markers(1, refusals)) + u64::from(markers(2, refusals));
    }
    assert!(unplaced > 0, "VACUOUS markers: no life met a segment with no block left");
}

/// Row 15: a shadow write's record fills the staging buffer in the step whose
/// MAINTAIN finds no space, with a checkpoint due. Answers whether that step
/// was reached.
fn full_builder(seed: u64) -> bool {
    let observer = TraceObserver::default();
    let shape = shape(seed, b"everysec");
    let mut leg = Leg::boot(&shape, &observer, b"256kb");
    let ns = {
        let ks = leg.life.node.plane(0).keyspace();
        ks.ns_iter().find(|spec| spec.name == b"tier").expect("the namespace").id
    };
    let room = leg.life.stats().staging_capacity_bytes as usize - 44;
    let mut value = vec![b'v'; room];
    while (RecordView::StringPostImage { ns, key: b"c:0", value: &value }).encoded_len() > room {
        value.pop();
    }
    let big = padded("y", 0, room - 1_000);
    leg.fill_to_a_rotation(&big);
    arm(PREALLOC_NO_SPACE, FaultSpec::Always);
    let rotations = leg.life.stats().segment_rotations;
    // Both writes are in the cell but for their last two bytes; the second
    // one's follow a step behind, so it executes a step behind.
    let plain = leg.held_back(false, &[b"SET", b"big", &big]);
    let tier = leg.held_back(true, &[b"SET", b"c:0", &value]);
    leg.finish(plain);
    leg.life.step();
    leg.finish(tier);
    while leg.life.stats().segment_rotations == rotations {
        leg.life.step();
    }
    leg.life.node.ckpt_host.request(CkptTarget::All).expect("a host unit");
    let until = leg.life.clock.now().saturating_add(ANSWER_IN);
    let mut met = false;
    while leg.life.stats().ckpt_in_progress == 0 {
        leg.life.step();
        let stats = leg.life.stats();
        met |= stats.ckpt_begins_unplaced > 0 && stats.segment_prealloc_failures > 0;
        assert!(leg.life.clock.now() < until, "the begin never followed the seal");
    }
    let published = leg.life.stats().manifests_published;
    leg.life.until("the swap", |life| life.stats().manifests_published > published);
    met
}

/// A document of `text` bytes sent in the step that stages a record `left`
/// short of the ring, behind a frame that rotates the log; with the space
/// gone, that step's MAINTAIN finds it. Answers whether the document parked
/// behind that record, with the space as it is asked.
fn over_a_part_full_builder(seed: u64, (text, left): (usize, usize), space: bool) -> bool {
    let row = format!("seed {seed}, {text} bytes over {left} left, space {space}");
    let observer = TraceObserver::default();
    let mut leg = Leg::boot(&shape(seed, b"everysec"), &observer, b"256kb");
    let mut doc = leg.life.client();
    let room = leg.life.stats().staging_capacity_bytes as usize - 44;
    let big = padded("y", 0, room - 1_000);
    leg.fill_to_a_rotation(&big);
    if !space {
        arm(PREALLOC_NO_SPACE, FaultSpec::Always);
    }
    let part = padded("p", 0, room - left);
    let text = format!("{{\"a\":\"{}\"}}", "v".repeat(text)).into_bytes();
    let before = leg.life.stats();
    let rotates = leg.held_back(false, &[b"SET", b"big", &big]);
    let fills = leg.held_back(true, &[b"SET", b"c:0", &part]);
    let waits = leg.held_back_on(doc.fd, &[b"JSON.SET", b"part", b"$", &text]);
    leg.finish(rotates);
    leg.life.step();
    leg.finish(fills);
    leg.finish(waits);
    let mut filled = false;
    let until = leg.life.clock.now().saturating_add(ANSWER_IN);
    let reply = loop {
        leg.life.step();
        if let Some(reply) = doc.recv(&mut leg.life.node) {
            break reply;
        }
        filled |= leg.tier.recv(&mut leg.life.node).is_some();
        assert!(leg.life.clock.now() < until, "{row}: unanswered");
    };
    let stats = leg.life.stats();
    // The record was applied ahead of the document, whose writer then parked.
    let parked = filled && stats.admission_parked_total > before.admission_parked_total;
    let found = stats.segment_prealloc_failures > before.segment_prealloc_failures;
    let shown = String::from_utf8_lossy(&reply);
    assert!(reply == b"+OK\r\n" || (reply == REFUSED && found), "{row}: answered {shown}");
    if !parked || found == space {
        return false;
    }
    let (want, staged): (&[u8], _) = if space { (b"+OK\r\n", 3) } else { (REFUSED, 2) };
    assert_eq!(shown, String::from_utf8_lossy(want), "{row}");
    assert_eq!(stats.records_appended - before.records_appended, staged, "{row}: staged");
    let exists = leg.life.call(&mut doc, &[b"EXISTS", b"part"]);
    assert_eq!(exists, format!(":{}\r\n", u8::from(space)).as_bytes(), "{row}: applied");
    true
}

#[test]
fn a_document_over_a_part_full_buffer_parks_and_asks_again() {
    /// Four rows, and a boot a seed.
    const SEEDS: u64 = 4;
    // Its record is above what is left, and within it; its estimate, four
    // times its text, above what is left and under an empty ring's both times.
    for size in [(10_000, 7_000), (10_000, 30_000)] {
        for space in [true, false] {
            let parked = (0..SEEDS).filter(|&seed| over_a_part_full_builder(seed, size, space));
            let parked = parked.count();
            assert!(parked > 0, "VACUOUS part-full: {size:?}, space {space}: none parked");
        }
    }
}

#[test]
fn a_begin_waits_for_the_full_buffer_the_exhaustion_is_found_over() {
    let met = (0..SEEDS).filter(|&seed| full_builder(seed)).count();
    assert!(met > 0, "VACUOUS full-builder: no seed discovered the exhaustion over a full buffer");
}

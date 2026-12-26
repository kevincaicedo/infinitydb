//! A tiered table while a checkpoint's walk is out: what the walk costs, what
//! may move, and whether a write finds room. The walk names what stood at its
//! begin and nothing later (ADR-0260 D1), so it ends however much is written
//! under it. It holds the head at the flushed watermark it began at until it
//! does: one that begins before the mutable region is full holds the head at
//! the namespace's first byte, and a window that fills meanwhile takes no write
//! for the rest of the walk, however much of it the device has taken.

use super::*;
use std::collections::BTreeMap;

const NS: &[u8] = b"room";
pub(super) const VALUE: [u8; 1024] = [b'v'; 1024];
/// Of a 3 MiB window: half a MiB stands as the walk begins, inside the
/// mutable quarter, and the client then writes two windows more.
const BEFORE: usize = 512;
const AFTER: usize = 6 << 10;
/// A pace that ends the walk at once; one at which that half MiB takes five
/// seconds, less than the window takes to fill, and the window's bytes 32; and
/// one at which the half MiB takes the 32, as the names of 10⁸ keys do at the
/// pace of a node with no device model (ADR-0221 D11).
const SHORT: u32 = 64 << 20;
const PACE: u32 = 96 << 10;
const LONG: u32 = 16 << 10;

pub(super) fn key(n: usize) -> Vec<u8> {
    format!("k:{n:04}").into_bytes()
}

/// A node whose checkpoints stream so many bytes a second, and one client of
/// a tiered namespace with a 3 MiB budget and these `options`.
pub(super) fn room(pace: Option<u32>, options: &[&[u8]]) -> (Rig, usize) {
    let leg = ExtentWindowLeg::Burst;
    let shape = BootShape { mesh: leg.mesh(), ..BootShape::default() };
    let mut harness = ExtentWindowScenario::m4_extent_window(SEED, leg).harness();
    (harness.segment_bytes, harness.ckpt_stream_bytes_per_sec) = (16 << 20, pace);
    let mut rig = Rig::over(harness, shape, EVERYSEC, b"4kb");
    let user = rig.connect(OWNER);
    let create: [&[u8]; 9] =
        [b"INF.NS", b"CREATE", NS, b"MODE", b"durable", b"FSYNC", EVERYSEC, b"MEM-BUDGET", b"3mb"];
    assert_eq!(rig.call(user, &[&create[..], options].concat()), OK);
    assert_eq!(rig.call(user, &[b"INF.NS", b"USE", NS]), OK);
    (rig, user)
}

/// Reads the namespace's table at the owner.
pub(super) fn table<T>(rig: &Rig, read: impl FnOnce(&inf_store::TieredTable) -> T) -> T {
    let ks = rig.node().plane(OWNER).keyspace();
    let mut tables = ks.tiered_namespaces();
    read(tables.find(|(_, table)| !table.is_empty()).expect("the namespace's table").1)
}

/// One client writes 1 KiB values one after another over a device that keeps
/// up: the writes taken before the first refusal, and that refusal. With
/// a `walk` of so many bytes a second, a checkpoint begins behind the first
/// half MiB.
fn first_refusal(walk: Option<u32>) -> Option<(usize, String)> {
    let (mut rig, user) = room(walk, &[]);
    for n in 0..BEFORE {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &VALUE]), OK);
    }
    if walk.is_some() {
        assert!(rig.call(user, &[b"INF.CKPT"]).starts_with(b"+"));
        rig.until("VACUOUS: the walk's begin", |rig| {
            rig.owner(|node| node.ckpt_in_progress.get()) == 1
        });
    }
    for n in BEFORE..BEFORE + AFTER {
        let reply = rig.call(user, &[b"SET", &key(n), &VALUE]);
        if reply != OK {
            return Some((n, String::from_utf8_lossy(&reply).into_owned()));
        }
    }
    None
}

/// The controls: with no walk, and beside a short one, the same writes over the
/// same device all find room.
#[test]
fn a_device_that_keeps_up_gives_every_write_room() {
    assert_eq!(first_refusal(None), None);
    assert_eq!(first_refusal(Some(SHORT)), None);
}

/// A walk is as long as what stood at its begin: one that would not end before
/// the window's bytes were streamed too ends before the window is full. A walk
/// that named what is written under it would still be out, and hold the head.
#[test]
fn a_walk_under_writes_ends_before_they_fill_the_window() {
    assert_eq!(first_refusal(Some(PACE)), None, "the walk outlasted the window's room");
}

/// `TAIL-STALL-TIMEOUT` says that a device cannot absorb the writes (ADR-0053
/// D4). This one has absorbed them.
#[test]
#[ignore = "a checkpoint's walk holds the head where the flush stood at its begin until it ends, \
            so a window that fills meanwhile takes no write for the rest of the walk; red until \
            slice 1b"]
fn a_device_that_keeps_up_gives_every_write_room_while_a_checkpoint_walks() {
    assert_eq!(first_refusal(Some(LONG)), None);
}

/// What one checkpoint of a mostly cold table cost, and what it may.
#[derive(Debug)]
struct Cost {
    bytes: u64,
    bar: u64,
    /// Writes acknowledged while its walk was out.
    under: usize,
}

/// A table of 4 MiB in a 3 MiB budget, and a checkpoint under whose walk the
/// client makes `writes`, at most a quarter of the window: new keys and
/// rewrites of cold and of RAM ones by turns.
fn cost_of(writes: usize) -> Cost {
    const KEYS: usize = 4096;
    let (mut rig, user) = room(Some(256 << 10), &[]);
    for n in 0..KEYS {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &VALUE]), OK);
    }
    assert!(rig.call(user, &[b"INF.CKPT"]).starts_with(b"+"));
    let pin = |rig: &Rig| table(rig, |table| table.space().walk_watermark());
    rig.until("VACUOUS: the walk's begin", |rig| pin(rig).is_some());
    // No write is out as the walk begins, so the tail behind it is the cut.
    let (watermark, cut) =
        table(&rig, |table| (pin(&rig).expect("pinned").to_raw(), table.space().tail().to_raw()));
    let mut under = 0;
    while under < writes {
        let name = match under % 3 {
            0 => format!("late:{under}").into_bytes(),
            1 => key(under),
            _ => key(KEYS - 1 - under),
        };
        assert_eq!(rig.call(user, &[b"SET", &name, &VALUE]), OK);
        assert!(pin(&rig).is_some(), "VACUOUS: the walk ended after {under} writes");
        under += 1;
    }
    rig.until("the publication", |rig| rig.owner(|node| node.ckpt_bytes_last.get()) > 0);
    let bytes = rig.owner(|node| node.ckpt_bytes_last.get());
    assert!(0 < watermark && watermark < cut, "VACUOUS: W {watermark}, C {cut}");
    // A record is over a KiB, and its framing under 24 bytes.
    let bar = 24 * KEYS as u64 + (cut - watermark) + 24 * (cut - watermark).div_ceil(1024);
    rig.finish();
    Cost { bytes, bar, under }
}

/// A checkpoint costs 24 bytes a record and what of the table was in RAM alone
/// as its walk began, however much is written meanwhile (ADR-0260 D1). The
/// control is the same table under no write.
#[test]
fn a_checkpoint_costs_what_stood_at_its_begin_however_much_is_written_under_it() {
    let (control, written) = (cost_of(0), cost_of(768));
    assert_eq!((control.under, written.under), (0, 768));
    for cost in [&control, &written] {
        assert!(cost.bytes <= cost.bar, "past what stood at the begin: {control:?}, {written:?}");
    }
    eprintln!("checkpoint cost: {control:?}, {written:?}");
}

/// A chunk of compaction whose read was sent before a checkpoint's walk began
/// comes back under it: nothing is moved while the walk is out, the scan goes
/// on behind it, and a power cut behind the checkpoint loses no key
/// (ADR-0260 D8).
#[test]
fn a_compaction_read_that_spans_a_walks_begin_moves_nothing_under_it() {
    const KEYS: usize = 6000;
    // Of the cold half, three keys of five die.
    const DEAD: usize = 3000;
    let (mut rig, user) = room(Some(128 << 10), &[b"COMPACTION-DEAD-RATIO", b"100"]);
    let cut = |rig: &mut Rig| {
        rig.cut_and_boot();
        let user = rig.connect(OWNER);
        assert_eq!(rig.call(user, &[b"INF.NS", b"USE", NS]), OK);
        user
    };
    let mut model = BTreeMap::new();
    for n in 0..KEYS {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &VALUE]), OK);
        model.insert(key(n), true);
    }
    // A boot seals the files it wrote, and compaction takes a sealed one.
    let user = cut(&mut rig);
    for n in (0..DEAD).filter(|n| n % 5 < 3) {
        assert_eq!(rig.call(user, &[b"DEL", &key(n)]), b":1\r\n");
        model.insert(key(n), false);
    }
    let slices = |rig: &Rig| table(rig, |table| table.space().counters().compact_slices);
    let pinned = |rig: &Rig| table(rig, |table| table.space().walk_watermark().is_some());
    let held = |rig: &Rig| rig.node().driver(OWNER).held_reads();
    assert_eq!((slices(&rig), held(&rig)), (0, 0), "VACUOUS: compaction is off until the read");
    rig.withhold(None, Some(is_tier_file));
    let on: [&[u8]; 5] = [b"INF.NS", b"SET", NS, b"COMPACTION-DEAD-RATIO", b"50"];
    assert_eq!(rig.call(user, &on), OK);
    rig.until("VACUOUS: the chunk's read", |rig| held(rig) > 0);
    assert!(rig.call(user, &[b"INF.CKPT"]).starts_with(b"+"));
    rig.until("VACUOUS: the walk's begin", pinned);
    rig.withhold(None, None);
    rig.settle();
    assert!(held(&rig) == 0 && pinned(&rig), "VACUOUS: the chunk is not back under the walk");
    let mut under = 0;
    while pinned(&rig) {
        under += 1;
        assert_eq!(slices(&rig), 0, "a record moved under the walk");
        rig.step();
    }
    assert!(under > SETTLE_STEPS, "VACUOUS: the walk was out for {under} steps more");
    rig.until("the publication", |rig| rig.owner(|node| node.ckpt_bytes_last.get()) > 0);
    rig.until("the scan behind the walk", |rig| slices(rig) > 0);

    let user = cut(&mut rig);
    let there = [format!("${}\r\n", VALUE.len()).as_bytes(), &VALUE, b"\r\n"].concat();
    for (key, lives) in &model {
        let want: &[u8] = if *lives { &there } else { b"$-1\r\n" };
        let got = rig.call(user, &[b"GET", key]);
        assert!(got == want, "{} reads {} bytes", String::from_utf8_lossy(key), got.len());
    }
}

/// The tickets of 768 writes over cold keys with `tiered-shadow-overwrite yes`,
/// none of which is open once the writes have settled; with a `walk`, all of it
/// under a checkpoint whose reference pass alone takes six seconds.
fn tickets_of_cold_overwrites(walk: bool) -> u64 {
    const KEYS: usize = 4096;
    let (mut rig, user) = room(Some(LONG), &[]);
    let on: [&[u8]; 4] = [b"CONFIG", b"SET", b"tiered-shadow-overwrite", b"yes"];
    assert_eq!(rig.call(user, &on), OK);
    for n in 0..KEYS {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &VALUE]), OK);
    }
    let walks = |rig: &Rig| table(rig, |table| table.space().walk_watermark().is_some());
    if walk {
        assert!(rig.call(user, &[b"INF.CKPT"]).starts_with(b"+"));
        rig.until("VACUOUS: the walk's begin", walks);
    }
    for n in 0..768 {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &VALUE]), OK);
    }
    rig.settle();
    assert_eq!(walks(&rig), walk, "VACUOUS: the walk ended under the writes");
    let (created, open) =
        table(&rig, |table| (table.shadow_counters().created, table.shadow_pending()));
    assert_eq!(open, 0, "tickets stay open under the walk, of {created}");
    created
}

/// A ticket settles under a checkpoint's walk as beside none (ADR-0260 D9), so
/// a long reference pass leaves none open.
#[test]
fn a_window_of_tickets_settles_under_a_long_reference_pass() {
    for walk in [false, true] {
        assert_eq!(tickets_of_cold_overwrites(walk), 768, "VACUOUS: a write opened none");
    }
}

const REGION: &[u8] = b"region";

/// A client in a second namespace, whose 8 MiB hold what the test writes in
/// its mutable region until the fraction is lowered.
fn in_region(rig: &mut Rig) -> usize {
    let user = rig.connect(OWNER);
    let create: [&[u8]; 11] = [
        b"INF.NS",
        b"CREATE",
        REGION,
        b"MODE",
        b"durable",
        b"FSYNC",
        EVERYSEC,
        b"MEM-BUDGET",
        b"8mb",
        b"MUTABLE-FRACTION",
        b"900",
    ];
    assert_eq!(rig.call(user, &create), OK);
    assert_eq!(rig.call(user, &[b"INF.NS", b"USE", REGION]), OK);
    user
}

/// Writes the first `keys` keys, a multiple of 256, in batches.
fn write_all(rig: &mut Rig, user: usize, keys: usize, value: &[u8]) {
    for from in (0..keys).step_by(256) {
        (from..from + 256).for_each(|n| rig.send(user, &[b"SET", &key(n), value]));
        rig.drain();
        assert!(rig.replies(user).iter().all(|reply| reply == OK));
    }
}

/// The cold reads a boot makes before it serves, to tell whether a key's
/// record in RAM and its reference are one. The keys are a region of 8,192,
/// twice the pairs a boot leaves to its reconciler, that no write but one in
/// place touches; with a `checkpoint`, its marker is staged ahead of the
/// rewrites, and the region is sealed and flushed behind another table's walk
/// before its own begins.
fn boot_reads_of_a_rewritten_region(checkpoint: bool) -> u64 {
    const KEYS: usize = 8192;
    // Above two commit pages of 2 MiB, at whose first records a seal stops.
    const LEN: usize = 512;
    let (mut rig, ahead) = room(Some(LONG), &[]);
    for n in 0..BEFORE {
        assert_eq!(rig.call(ahead, &[b"SET", &key(n), &VALUE]), OK);
    }
    let user = in_region(&mut rig);
    // The region's table is the one of `KEYS` keys: its tail, how far it is
    // flushed, and the checkpoint whose walk of it began last.
    let region = |rig: &Rig| {
        let ks = rig.node().plane(OWNER).keyspace();
        let mut tables = ks.tiered_namespaces();
        let table = tables.find(|(_, table)| table.len() == KEYS).expect("the region's table").1;
        let space = table.space();
        (space.tail().to_raw(), space.flushed().to_raw(), table.walk_ckpt_id())
    };
    write_all(&mut rig, user, KEYS, &[b'0'; LEN]);
    if checkpoint {
        assert!(rig.call(ahead, &[b"INF.CKPT"]).starts_with(b"+"));
        rig.until("VACUOUS: the attempt", |rig| rig.owner(|node| node.ckpt_in_progress.get()) == 1);
    }
    let (tail, flushed, _) = region(&rig);
    write_all(&mut rig, user, KEYS, &[b'1'; LEN]);
    assert_eq!((region(&rig), flushed), ((tail, 0, None), 0), "VACUOUS: a write moved, or sealed");
    let seal: [&[u8]; 5] = [b"INF.NS", b"SET", REGION, b"MUTABLE-FRACTION", b"1"];
    assert_eq!(rig.call(user, &seal), OK);
    rig.until("VACUOUS: the region's flush", |rig| region(rig).1 > tail / 10 * 9);
    assert_eq!(region(&rig).2, None, "VACUOUS: its walk began before the region was flushed");
    if checkpoint {
        rig.until("the publication", |rig| rig.owner(|node| node.ckpt_bytes_last.get()) > 0);
        assert!(region(&rig).2.is_some(), "VACUOUS: the checkpoint did not walk the region");
    }
    rig.cut_and_boot();
    let user = rig.connect(OWNER);
    assert_eq!(rig.call(user, &[b"INF.NS", b"USE", REGION]), OK);
    let info = rig.call(user, &[b"INFO", b"everything"]);
    let info = String::from_utf8_lossy(&info).into_owned();
    let field = |name: &str| -> u64 {
        let line = info.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
        line.and_then(|value| value.trim().parse().ok()).unwrap_or_else(|| panic!("no {name}"))
    };
    let reads = field("recover_node_tier_settle_reads") + field("tiering_shadow_rebuild_reads");
    // Found by its count of keys: no key is lost, or there twice.
    let _ = region(&rig);
    for n in (0..KEYS).step_by(61) {
        assert_eq!(rig.call(user, &[b"GET", &key(n)]), bulk(&[b'1'; LEN]));
    }
    reads
}

/// A record rewritten in place behind a begin marker may be flushed before its
/// table's walk begins, and the image then names it by reference. The rewrite
/// stages its own address too (ADR-0260 D10), so a boot reads for none of them.
#[test]
fn a_boot_reads_no_record_of_a_region_rewritten_in_place_behind_the_marker() {
    let control = boot_reads_of_a_rewritten_region(false);
    let behind = boot_reads_of_a_rewritten_region(true);
    assert_eq!(behind, control, "cold reads of the boot: behind the marker, and with none");
}

/// The reference pass over a table held in RAM stages nothing, so it ends a
/// slice by the entries it visited: as many as a slice full of references
/// names, and the step that reached it (ADR-0221 D11).
#[test]
fn a_slice_of_a_walk_that_stages_nothing_is_bounded_by_its_visits() {
    const KEYS: usize = 16 << 10;
    let most = u64::from(inf_log::CkptConfig::default().slice_bytes) / 24 + 256;
    assert!(KEYS as u64 > 4 * most, "VACUOUS: {KEYS} keys, {most} a slice");
    let (mut rig, _) = room(Some(SHORT), &[]);
    let user = in_region(&mut rig);
    write_all(&mut rig, user, KEYS, &[b'0'; 64]);
    assert!(rig.call(user, &[b"INF.CKPT"]).starts_with(b"+"));
    rig.until("the publication", |rig| rig.owner(|node| node.ckpt_bytes_last.get()) > 0);
    let visits = rig.node().plane(OWNER).ckpt_slice_visits_for_sim();
    assert!(visits > 0 && visits <= most, "entries visited in one slice: {visits} of {most}");
}

/// A checkpoint names each of these cold keys by reference. Behind it every one
/// is written again, which moves its record, and every second one is deleted;
/// then the power is cut, three times, with a checkpoint in every life. A
/// reference dies at a boot by the marker of its own address, which the write
/// that moved the record staged ahead of itself, for a replayed `DEL` reads
/// nothing below the life's origin (ADR-0059 D9, ADR-0174 R3, R6).
#[test]
fn a_key_moved_off_the_place_a_checkpoint_names_is_not_read_there_again() {
    const KEYS: usize = 4096;
    const MOVED: usize = 256;
    const NEWER: [u8; 1024] = [b'w'; 1024];
    let checkpoint = |rig: &mut Rig, user: usize| {
        let published = rig.owner(|node| node.ckpt_bytes_total.get());
        assert!(rig.call(user, &[b"INF.CKPT"]).starts_with(b"+"));
        rig.until("the publication", |rig| {
            rig.owner(|node| node.ckpt_bytes_total.get()) > published
        });
    };
    let (mut rig, mut user) = room(Some(SHORT), &[]);
    for n in 0..KEYS {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &VALUE]), OK);
    }
    checkpoint(&mut rig, user);
    let head = table(&rig, |table| table.space().head().to_raw());
    assert!(head > (2 * MOVED * VALUE.len()) as u64, "VACUOUS: the keys are in RAM");
    for n in 0..MOVED {
        assert_eq!(rig.call(user, &[b"SET", &key(n), &NEWER]), OK);
        if n % 2 == 0 {
            assert_eq!(rig.call(user, &[b"DEL", &key(n)]), b":1\r\n");
        }
    }
    for boot in 1..=3 {
        rig.cut_and_boot();
        user = rig.connect(OWNER);
        assert_eq!(rig.call(user, &[b"INF.NS", b"USE", NS]), OK);
        for n in 0..MOVED {
            let want = if n % 2 == 0 { b"$-1\r\n".to_vec() } else { bulk(&NEWER) };
            let got = rig.call(user, &[b"GET", &key(n)]);
            let old = if got == bulk(&VALUE) { "its old value" } else { "another" };
            assert!(got == want, "boot {boot}: a moved key reads {old}: {n}");
        }
        checkpoint(&mut rig, user);
    }
    rig.finish();
}

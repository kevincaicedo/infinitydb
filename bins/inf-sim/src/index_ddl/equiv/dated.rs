//! The lives whose documents carry deadlines into a boot (ADR-0250): what
//! dies in a boot leaves its rows in the sections the boot loads, and what
//! was reaped before them stands again on a clock set back.
//!
//! Each door such a life goes through is counted from the files the cut left,
//! read before the boot, and from what the wheel reaped while the boot read
//! its images: never from the reconciliation's own word, but for the way
//! back, which is its act.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use inf_foundation::rng::{Entropy, SplitMix64};
use inf_foundation::time::{Clock, Nanos};
use inf_log::ckpt::{IckReaderConfig, ick_file_name, read_ick_hybrid};
use inf_log::fs::sim::SimDisk;
use inf_log::{
    IckIdxSidecarStep, ReaderConfig, RecordView, SegmentReader, read_manifest, scan_log_dir_from,
};
use inf_store::{IndexKeyBuf, IndexKeyType, IndexReplay, IndexScalar, NsId, index_key_encode};

use super::stage::{
    EDGE_STEPS_MAX, WALK_STEPS_MAX, checkpoints, no_stream_open, published, waited,
};
use super::{
    Act, CELLS, Clients, Cut, DOCS, INDEXES, Life, Moving, Node, Run, argv, below, key_of, lossy,
    pipelined, storm, violation, words,
};
use crate::durable::BootShape;
use crate::harness::node_hasher;
use crate::index_ddl::DIR;

/// What the life's documents and the boot's clock are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Shape {
    /// The node is down past deadlines its files hold, and up again just
    /// before others.
    Aged,
    /// Documents reaped while the checkpoint streams, and a boot whose wall
    /// clock is before their deadlines.
    ClockBack,
}

impl Shape {
    /// One life in three of those that cut, by a mix of the seed apart from
    /// the run's draws, so every other life is the one its seed always was.
    pub(super) fn of(seed: u64) -> Option<Shape> {
        match SplitMix64::new(seed ^ 0xDA7E_D0C5).next_u64() % 6 {
            0 => Some(Shape::Aged),
            1 => Some(Shape::ClockBack),
            _ => None,
        }
    }
}

/// What a boot of such a life went through, on some cell.
#[derive(Clone, Copy, Debug)]
enum Door {
    /// An image past its deadline at replay's clock, and a row of it in the
    /// file.
    ImagePast,
    /// The wheel reaped a document while the images were read, and the file
    /// held a row of it.
    Wheel,
    /// A document died in the tail, a later delta of it had nothing to apply
    /// to, and the file held the row that delta made.
    MissingBase,
    /// The boot's clock is before the cut, and a document reaped before its
    /// rows were written stands again.
    ClockBehind,
    /// A dead document's key was written again: the walk took its ref's rows
    /// and put the standing document's back.
    WayBack,
}

pub(super) const DOORS: [&str; 5] =
    ["image_past", "wheel", "missing_base", "clock_behind", "way_back"];

/// Lives of a door 1,000 seeds owe.
const DOOR_LIVES_PER_1000: u64 = 20;
/// Seeds of a shard past which it is judged by that rate.
pub(super) const DOOR_SEEDS_JUDGED: u64 = 200;

/// The doors `seeds` lives met less often than they owe, each named.
pub(super) fn doors_short(met: &[u64; DOORS.len()], seeds: u64) -> Vec<String> {
    let owed = seeds * DOOR_LIVES_PER_1000 / 1_000;
    let short = DOORS.iter().zip(met).filter(|&(_, &lives)| lives < owed);
    short
        .map(|(door, lives)| format!("VACUOUS door_{door}: {lives} lives of {seeds}, owed {owed}"))
        .collect()
}

/// Documents dead before the boot, and of them those written again after the
/// checkpoint.
const PAST: usize = 8;
const WRITTEN_AGAIN: usize = 4;
/// Documents whose deadlines pass one by one from the boot's first step.
const AT_THE_BOOT: usize = 24;
/// Documents given a deadline and a patch while the checkpoint streams.
const LATE: usize = 24;
/// Milliseconds to a deadline no live step of the life reaches, one the
/// node's down time passes and one its boot meets.
const PAST_MS: usize = 3_000;
const AT_THE_BOOT_MS: usize = 4_000;
/// What a late patch adds to `$.i`: no other draw makes the sum.
const LATE_STEP: i64 = 70_000;
/// A boot's step here: a section or two, so the images take several and the
/// wheel fires between them.
const BOOT_STEP_BYTES: u64 = 16 << 10;
/// Milliseconds the wall clock is set back past the earliest deadline: more
/// than the boot and its rebuild window take, so what stands again is there
/// when its deadline is lifted.
const BACK_MARGIN_MS: u64 = 3_000;
/// Steps a boot may take to its images' end.
const IMAGE_STEPS_MAX: u32 = 4_000;

/// The life's keys, from a drawn one on: each a document of the pool.
fn keys(run: &mut Run<'_>) -> Vec<Vec<u8>> {
    let from = run.rng.next_u64() % DOCS;
    let count = (PAST + AT_THE_BOOT + LATE) as u64;
    (0..count).map(|at| key_of((from + at) % DOCS)).collect()
}

fn set(rng: &mut SplitMix64, key: &[u8]) -> Vec<Vec<u8>> {
    let (n, tag) = (below(rng, 1_000), below(rng, 9));
    // Long enough that a patch is logged as a delta.
    let document = format!(r#"{{"i":{n},"t":["g{tag}"],"blob":"{:0>400}"}}"#, n);
    argv(&[b"JSON.SET", key, b"$", document.as_bytes()])
}

fn expire(key: &[u8], after_ms: usize) -> Vec<Vec<u8>> {
    argv(&[b"PEXPIRE", key, after_ms.to_string().as_bytes()])
}

/// The replies to `commands` on one connection, none of them an error.
fn sent(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    commands: &[Vec<Vec<u8>>],
) -> Option<Vec<Vec<u8>>> {
    let replies = pipelined(run, node, &mut clients.writers[0], commands)?;
    let refused = replies.iter().find(|reply| reply.first() == Some(&b'-'));
    if let Some(reply) = refused {
        violation(run, "equiv-setup", format!("a dated document answered {:?}", lossy(reply)));
    }
    refused.is_none().then_some(replies)
}

/// The life run to its cut: the documents, a checkpoint over them, what lands
/// while it streams and after it. `None` is a red.
pub(super) fn run_to(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &mut Life,
    (shape, ns): (Shape, NsId),
) -> Option<()> {
    no_stream_open(run, node)?;
    let keys = keys(run);
    let (past, rest) = keys.split_at(PAST);
    let (at_the_boot, late) = rest.split_at(AT_THE_BOOT);
    let sets: Vec<_> = keys.iter().map(|key| set(&mut run.rng, key)).collect();
    sent(run, node, clients, &sets)?;
    let before = published(node);
    match shape {
        Shape::Aged => {
            let dated = past.iter().map(|key| expire(key, PAST_MS));
            let at = |at: usize| AT_THE_BOOT_MS + at / 2;
            let dated = dated.chain(at_the_boot.iter().enumerate().map(|(n, k)| expire(k, at(n))));
            sent(run, node, clients, &dated.collect::<Vec<_>>())?;
            clients.ddl.send(node, &[b"INF.CKPT"]);
            let streams = |node: &Node| checkpoints(node, &before).0 > 0;
            waited(run, node, EDGE_STEPS_MAX, streams)?;
            let by = LATE_STEP.to_string();
            let patched = late.iter().flat_map(|key| {
                let patch = argv(&[b"JSON.NUMINCRBY", key, b"$.i", by.as_bytes()]);
                [expire(key, PAST_MS), patch]
            });
            sent(run, node, clients, &patched.collect::<Vec<_>>())?;
        }
        Shape::ClockBack => {
            for (at, key) in keys.iter().enumerate() {
                clients.writers[0].send(node, &words(&expire(key, 1 + at / 2)));
            }
            clients.ddl.send(node, &[b"INF.CKPT"]);
        }
    }
    let all = |node: &Node| checkpoints(node, &before).1 == usize::from(CELLS);
    waited(run, node, WALK_STEPS_MAX, all)?;
    if shape == Shape::Aged {
        // Deleted first: a root set alone keeps the deadline.
        let again = past[..WRITTEN_AGAIN].iter();
        let again = again.flat_map(|key| [argv(&[b"DEL", key]), set(&mut run.rng, key)]);
        let again: Vec<_> = again.collect();
        sent(run, node, clients, &again)?;
    }
    while clients.writers[0].recv(node).is_some() {}
    let still = Moving::of(Act::None, ns, &INDEXES[0]);
    storm(run, node, clients, life, (super::stage::TAIL_COMMANDS, still, Cut::Answered))?;
    Some(())
}

/// A document's image in a cell's file.
#[derive(Default)]
struct Imaged {
    deadline_ms: Option<u64>,
}

/// A cell's files as the cut left them.
#[derive(Default)]
struct Files {
    images: BTreeMap<Vec<u8>, Imaged>,
    /// The references with a row in some section.
    held: BTreeSet<u64>,
    /// Those with the row a late patch made.
    patched: BTreeSet<u64>,
    /// The latest seal of a section.
    cut_ms: u64,
    /// What the tail says of a key: its last deadline before a delta, none
    /// as the latest time, and whether a delta follows it.
    tail: BTreeMap<Vec<u8>, (u64, bool)>,
}

impl Files {
    /// `None` where the cell has no checkpoint.
    fn read(disk: &SimDisk, cell: u16, ns: NsId) -> Option<Files> {
        let shard = Path::new(DIR).join(format!("shard-{cell}"));
        let manifest = read_manifest(disk, &shard).ok().flatten()?;
        let mut files = Files::default();
        let mut sections = Files::default();
        let path = shard.join("ckpt").join(ick_file_name(manifest.ckpt_id));
        read_ick_hybrid(
            disk,
            &path,
            IckReaderConfig::default(),
            |record| {
                if let RecordView::DocFull { ns: of, key, .. } = record
                    && of == ns
                {
                    files.images.insert(key.to_vec(), Imaged::default());
                }
                if let RecordView::ExpireAt { ns: of, at_unix_ms, key } = record
                    && of == ns
                    && let Some(image) = files.images.get_mut(key)
                {
                    image.deadline_ms = Some(at_unix_ms);
                }
                Ok::<(), String>(())
            },
            |_| Ok(()),
            |_| Ok(()),
            |_| Ok(()),
            |step| {
                if let IckIdxSidecarStep::Section(section) = step {
                    sections.cut_ms = sections.cut_ms.max(section.cut_unix_ms.unwrap_or(0));
                    for (key, entry_ref) in section.iter() {
                        sections.held.insert(entry_ref);
                        if late_row(section.fixed8, key) {
                            sections.patched.insert(entry_ref);
                        }
                    }
                }
                Ok(())
            },
        )
        .ok()?;
        (files.held, files.patched) = (sections.held, sections.patched);
        files.cut_ms = sections.cut_ms;
        files.read_tail(disk, &shard.join("log"), &manifest, ns)?;
        Some(files)
    }

    fn read_tail(
        &mut self,
        disk: &SimDisk,
        log_dir: &Path,
        manifest: &inf_log::Manifest,
        ns: NsId,
    ) -> Option<()> {
        let scan = scan_log_dir_from(disk, log_dir, manifest.floor()).ok()?.scan;
        for &segment in scan.segments() {
            let mut reader =
                SegmentReader::open(disk, log_dir, segment, ReaderConfig::default()).ok()?;
            while let Ok(Some(frame)) = reader.next_frame() {
                for record in frame.records() {
                    let Ok((lsn, record)) = record else { return Some(()) };
                    if lsn >= manifest.begin_lsn {
                        self.note(&record, ns);
                    }
                }
            }
        }
        Some(())
    }

    fn note(&mut self, record: &RecordView<'_>, ns: NsId) {
        if let RecordView::DocDelta { ns: of, key, .. } = *record
            && of == ns
            && let Some(late) = self.tail.get_mut(key)
        {
            late.1 = true;
        }
        let dated = if let RecordView::ExpireAt { ns: of, at_unix_ms, key } = *record {
            Some((of, key, at_unix_ms))
        } else if let RecordView::DocFull { ns: of, key, .. } | RecordView::Delete { ns: of, key } =
            *record
        {
            Some((of, key, u64::MAX))
        } else {
            None
        };
        if let Some((of, key, at_ms)) = dated
            && of == ns
            && self.tail.get(key).is_none_or(|late| !late.1)
        {
            self.tail.insert(key.to_vec(), (at_ms, false));
        }
    }

    /// The dated documents that stand at `replay_ms` with no row in a section.
    fn rowless(&self, seed: u64, replay_ms: u64) -> impl Iterator<Item = &Vec<u8>> {
        let hasher = node_hasher(seed);
        let stands = move |image: &Imaged| image.deadline_ms.is_some_and(|at| at >= replay_ms);
        let rowless = self.images.iter().filter(move |(_, image)| stands(image));
        rowless.map(|(key, _)| key).filter(move |key| !self.held.contains(&hasher.hash(key)))
    }

    /// The deadlines of the images, in order.
    fn deadlines(&self) -> impl Iterator<Item = u64> {
        self.images.values().filter_map(|image| image.deadline_ms)
    }
}

/// Whether `key` is the `$.i` row a late patch made: the sum is past every
/// other draw's.
fn late_row(fixed8: bool, key: &[u8]) -> bool {
    let encoded = |n: i64| {
        let mut bytes = IndexKeyBuf::new();
        index_key_encode(IndexKeyType::I64, IndexScalar::I64(n), &mut bytes).expect("an i64");
        bytes.as_bytes().to_vec()
    };
    let (least, most) = (encoded(LATE_STEP), encoded(LATE_STEP + 1_000));
    fixed8 && (least.as_slice()..most.as_slice()).contains(&key)
}

/// The boot of such a life, its images read: the node its rebuild window
/// goes on with, and the keys whose documents no section holds a row of,
/// where a cell's clock is behind the cut. The doors its cells went through
/// are the life's.
pub(super) fn boot(
    run: &mut Run<'_>,
    life: &mut Life,
    (shape, ns): (Shape, NsId),
) -> Option<(Node, Vec<Vec<u8>>)> {
    let files: Vec<_> = (0..CELLS).map(|cell| Files::read(&run.disk, cell, ns)).collect();
    let down_ms = run.clock.now().as_millis();
    let deadlines = || files.iter().flatten().flat_map(Files::deadlines);
    // The clock the boot's replay judges by, in the wall's milliseconds.
    let replay_ms = match shape {
        Shape::Aged => {
            // One step before the first of the deadlines the boot is to meet:
            // the others were given before the cut, and are past by then.
            let met = down_ms + PAST_MS as u64;
            let first = deadlines().filter(|&at| at > met).min().unwrap_or(met);
            run.clock.set(Nanos::from_millis(first.max(down_ms + 1) - 1));
            first.max(down_ms + 1) - 1
        }
        Shape::ClockBack => {
            deadlines().min().unwrap_or(down_ms).min(down_ms).saturating_sub(BACK_MARGIN_MS)
        }
    };
    let wall_back_ms = run.clock.now().as_millis() - replay_ms;
    run.boot_shape =
        BootShape { step_bytes: Some(BOOT_STEP_BYTES), wall_back_ms, ..BootShape::default() };
    let node = run.start("equiv-boot");
    run.boot_shape = BootShape::default();
    let mut node = node?;
    let reaped = images_read(run, &mut node, ns)?;
    let (mut doors, mut rowless) = ([false; DOORS.len()], Vec::new());
    for (files, reaped) in files.iter().zip(reaped) {
        let Some(files) = files else { continue };
        if replay_ms < files.cut_ms {
            rowless.extend(files.rowless(run.scenario.seed, replay_ms).cloned());
        }
        for (door, met) in through(run.scenario.seed, files, replay_ms, reaped) {
            doors[door as usize] |= met;
        }
    }
    doors.iter().zip(&mut life.tally.doors).for_each(|(&met, lives)| *lives += u64::from(met));
    Some((node, rowless))
}

/// The boot's steps until every cell has read its images; the documents the
/// wheel reaped on each by then.
fn images_read(run: &mut Run<'_>, node: &mut Node, ns: NsId) -> Option<[u64; CELLS as usize]> {
    let mut reaped = [0; CELLS as usize];
    let mut begun = [false; CELLS as usize];
    for _ in 0..IMAGE_STEPS_MAX {
        let mut reading = false;
        for cell in 0..usize::from(CELLS) {
            let ks = node.plane(cell).keyspace();
            let images = ks.idx_replay_for_tests(ns) == IndexReplay::Images;
            begun[cell] |= images;
            reading |= images || !begun[cell];
            if images && let Some(store) = ks.ns_store(ns) {
                reaped[cell] = store.stats().expired_active;
            }
        }
        if !reading || node.ready() {
            return Some(reaped);
        }
        if !run.step(node) {
            return None;
        }
    }
    violation(run, "equiv-stall", "a boot reads its images for ever".to_owned());
    None
}

/// The doors one cell's boot went through, but the two its end tells
/// ([`booted`]).
fn through(seed: u64, files: &Files, replay_ms: u64, reaped: u64) -> [(Door, bool); 3] {
    let hasher = node_hasher(seed);
    let holds = |key: &[u8]| files.held.contains(&hasher.hash(key));
    let dated = || files.images.iter().filter_map(|(key, at)| Some((key, at.deadline_ms?)));
    let image_past = dated().any(|(key, at)| at < replay_ms && holds(key));
    // Reaped by the wheel, and more of them than hold no row.
    let bare = files.rowless(seed, replay_ms).count() as u64;
    let missing_base = files.tail.iter().any(|(key, &(at, patched))| {
        let undated = files.images.get(key).is_some_and(|image| image.deadline_ms.is_none());
        undated && patched && at < replay_ms && files.patched.contains(&hasher.hash(key))
    });
    [(Door::ImagePast, image_past), (Door::Wheel, reaped > bare), (Door::MissingBase, missing_base)]
}

/// The last two doors, read once every cell has booted. On a clock set back
/// the documents that stand again are kept, so the checks read their rows:
/// the door is met where one of `rowless` is among them.
pub(super) fn booted(
    run: &mut Run<'_>,
    node: &mut Node,
    clients: &mut Clients,
    life: &mut Life,
    (shape, rowless): (Shape, &[Vec<u8>]),
) -> Option<()> {
    let back = |cell| node.plane(cell).keyspace().idx_sidecar_info().rows_put_back > 0;
    let met = (0..usize::from(CELLS)).any(back);
    life.tally.doors[Door::WayBack as usize] += u64::from(met);
    if shape == Shape::ClockBack {
        let keys: Vec<_> = (0..DOCS).map(key_of).collect();
        let kept: Vec<_> = keys.iter().map(|key| argv(&[b"PERSIST", key])).collect();
        let replies = sent(run, node, clients, &kept)?;
        let mut stood = keys.iter().zip(&replies).filter(|(_, reply)| *reply == b":1\r\n");
        let met = stood.any(|(key, _)| rowless.contains(key));
        life.tally.doors[Door::ClockBehind as usize] += u64::from(met);
    }
    Some(())
}

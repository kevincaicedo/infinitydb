//! The tiered leg: a cold blob's reference against its extent after the cut.
//!
//! A tiered namespace's image is several passes over a live table: the
//! references to cold records first, the images of those in memory, then,
//! last, the extents the cold references' blobs sit in (ADR-0057 D3,
//! ADR-0061 D6). A blob deleted or overwritten between its reference and
//! its extent's entry is in the first and not in the last; the tail's
//! record makes the two agree. A tail that ends below the last pass leaves
//! a live reference whose extent nothing lists, and the boot unlinks it.
//! The oracle reads every blob key over the wire after the reboot against
//! the client's history at the surviving log's end.

use std::cell::RefCell;

use super::*;

/// Blobs loaded and cold before the checkpoint begins.
const BLOBS: usize = 700;
/// A blob's bytes, above the namespace's `BLOB-THRESHOLD`.
const BLOB_BYTES: usize = 5 << 10;
/// The inline keys loaded after the blobs: their bytes push every blob's
/// record out of the mutable region.
const FILL: usize = 3_000;
const FILL_BYTES: usize = 1 << 10;
/// An overwriting value's bytes: inline.
const SMALL_BYTES: usize = 64;

/// The seeds the red row sweeps: a run loads 4 MiB.
const RED_SEEDS: u64 = 24;

/// Deletes and overwrites blobs, each once.
struct BlobStorm {
    rng: SplitMix64,
    history: Vec<Record>,
    /// The blob keys no storm command has named.
    left: Vec<Vec<u8>>,
    /// The base image's blob addresses: each cold when it was walked.
    cold: BTreeSet<u64>,
}

impl Load for BlobStorm {
    fn next(&mut self, _life: &Life) -> Argv {
        assert!(!self.left.is_empty(), "the storm ran out of blobs");
        let at = usize::try_from(self.rng.next_below(self.left.len() as u64)).expect("an index");
        let key = self.left.swap_remove(at);
        if self.rng.next_below(2) == 0 {
            self.history.push(Record { key: key.clone(), value: None });
            return vec![b"DEL".to_vec(), key];
        }
        let value = padded("s", self.history.len(), SMALL_BYTES);
        self.history.push(Record { key: key.clone(), value: Some(value.clone()) });
        vec![b"SET".to_vec(), key, value]
    }

    /// Cold blobs the image references and lists no extent of, by a storm
    /// record the log durable now does not hold.
    fn captured(&self, life: &Life, log: &Log) -> usize {
        let durable = below(&log.read(&life.disk), life.stats().last_durable_lsn);
        let held = refs(&life.disk, &log.watched());
        let ks = life.node.plane(0).keyspace();
        let hashes = self.history[durable..].iter().map(|record| ks.hasher().hash(&record.key));
        hashes
            .filter_map(|hash| held.cold.get(&hash))
            .filter(|addr| self.cold.contains(addr) && !held.blobs.contains(addr))
            .count()
    }
}

fn padded(tag: &str, n: usize, bytes: usize) -> Vec<u8> {
    let mut value = format!("{tag}{n}").into_bytes();
    value.resize(bytes, b'.');
    value
}

/// What a tiered image references: cold records, each hash's address, and
/// the addresses whose extents it lists.
#[derive(Default)]
struct Refs {
    cold: BTreeMap<u64, u64>,
    blobs: BTreeSet<u64>,
}

fn refs(disk: &SimDisk, path: &Path) -> Refs {
    let out = RefCell::new(Refs::default());
    read_ick_hybrid(
        disk,
        path,
        IckReaderConfig::default(),
        |_| Ok::<(), String>(()),
        |section| {
            out.borrow_mut().cold.extend(section.iter());
            Ok(())
        },
        |_| Ok(()),
        |section| {
            out.borrow_mut().blobs.extend(section.iter().map(|entry| entry.addr));
            Ok(())
        },
        |_| Err("an index-sidecar section in this image".to_owned()),
    )
    .expect("a finished image reads");
    out.into_inner()
}

/// The tiered namespace with its blobs cold and the base checkpoint
/// published, all of it durable.
fn loaded(shape: &Shape, observer: &TraceObserver) -> (Life, MiniClient, BlobStorm, Log) {
    let mut life = Life::first(shape, observer);
    let mut setup = MiniClient::connect(&mut life.node, 0);
    let create: &[&[u8]] = &[
        b"INF.NS",
        b"CREATE",
        b"gate",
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
        b"4kb",
        b"TIER-IO-MODE",
        b"buffered",
    ];
    life.ok(&mut setup, create);
    let mut client = life.client();
    let mut history = Vec::new();
    for at in (0..BLOBS + FILL).step_by(MSET_KEYS) {
        let mut argv: Argv = vec![b"MSET".to_vec()];
        for n in at..at + MSET_KEYS {
            let (tag, bytes) = if n < BLOBS { ("b", BLOB_BYTES) } else { ("f", FILL_BYTES) };
            let (key, value) = (format!("{tag}:{n}").into_bytes(), padded(tag, n, bytes));
            argv.extend([key.clone(), value.clone()]);
            history.push(Record { key, value: Some(value) });
        }
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        life.ok(&mut client, &argv);
    }
    let log = life.base_checkpoint(&mut client);
    let base = log.shard.join("ckpt").join(ick_file_name(WATCHED_CKPT - 1));
    let held = refs(&life.disk, &base);
    let cold = held.blobs;
    assert!(cold.len() > BLOBS / 2, "VACUOUS blobs-in-memory: {} blobs are cold", cold.len());
    let left = (0..BLOBS).map(|n| format!("b:{n}").into_bytes()).collect();
    let rng = SplitMix64::new(shape.seed ^ 0x9A7E_0002);
    (life, client, BlobStorm { rng, history, left, cold }, log)
}

/// Every blob key over the wire against the history at the surviving log's
/// end.
fn run(shape: &Shape) -> Run {
    let observer = TraceObserver::default();
    let (life, mut client, mut storm, log) = loaded(shape, &observer);
    let (mut life, written, mut run) =
        through_cut(shape, &observer, life, &mut client, &mut storm, &log);
    let shape_of = |record: &Record| (record.key.clone(), record.value.is_some());
    assert!(
        written.iter().map(shape_of).eq(storm.history[..written.len()].iter().map(shape_of)),
        "the log holds the client's history, record for record"
    );
    let want = state_at(&storm.history, run.resume);
    let mut client = life.client();
    for n in 0..BLOBS {
        let key = format!("b:{n}").into_bytes();
        let reply = life.call(&mut client, &[b"GET", &key]);
        let got = match reply.first() {
            Some(b'$') if reply.starts_with(b"$-1") => None,
            Some(b'$') => {
                let head = reply.iter().position(|&b| b == b'\n').expect("a bulk's header") + 1;
                Some(reply[head..reply.len() - 2].to_vec())
            }
            _ => {
                let held = want.get(&key).map_or("absent".into(), |v| label(v));
                let reply = String::from_utf8_lossy(&reply).trim().to_owned();
                run.failed.push(format!("extent-unlinked: {} is {held}: {reply}", label(&key)));
                continue;
            }
        };
        if want.get(&key) != got.as_ref() {
            run.differ.push(Differ { want: want.get(&key).cloned(), key, got });
        }
    }
    run
}

fn shape(seed: u64) -> Shape {
    let pace = 1_000_000 + u32::try_from(seed % 5).expect("small") * 150_000;
    Shape { pace, section_bytes: 32 << 10, ..Shape::everysec(seed) }
}

/// An `everysec` cell, the power cut at the swap's commit: a blob the log's
/// prefix holds is readable.
#[test]
#[ignore = "the swap waits for the begin marker's durability alone, so under everysec it names \
            extent entries a deletion the log has not synced left out, and a power cut before the \
            next tick boots a cold reference whose extent the sweep unlinks; red until the swap \
            waits for the log through the walk's last emission"]
fn everysec_a_cold_blob_keeps_its_extent() {
    sweep(RED_SEEDS, shape, run);
}

/// The control: cut once the log covers the commit, the tail drops every
/// reference whose extent the image does not list, over engaged seeds.
#[test]
fn a_cold_blob_the_durable_log_covers_keeps_its_extent() {
    sweep(1, |seed| Shape { cut: Cut::OnceCovered, ..shape(seed) }, run);
}

//! The sidecar leg: an index against its table after the cut.
//!
//! The sidecar's leaves are emitted after every record image of the
//! namespace and read the live trees, so a document written between its
//! image and its index's leaf is in the leaf and not in the image. The
//! tail's catch-up makes the two agree (ADR-0078); a tail that ends below
//! the leaf leaves a loaded, `Ready` index whose pairs name rows the table
//! does not hold and miss rows it does. The oracle reads each servable
//! index's tree against the pairs derived from the recovered documents.

use inf_doc::path::compile;
use inf_log::ckpt::IckIdxSidecarStep;
use inf_store::{IndexId, IndexKeyType, IndexSpec, IndexState};

use super::*;
use crate::backfill::{cell_tree, cell_truth};

/// Documents loaded and made durable before the checkpoint begins.
const DOCS: u64 = 240;
/// One index a key scheme, so both leaf encodings ride the file.
const INDEXES: &[(u32, &str, IndexKeyType)] =
    &[(1, "$.price", IndexKeyType::F64), (TAG_INDEX, "$.tag", IndexKeyType::Utf8)];

/// The index whose pairs carry their write's number.
const TAG_INDEX: u32 = 2;
/// The preload's write numbers start here, above every storm's.
const PRELOADED: u64 = 1_000_000;

/// Sets whole documents at prices and tags of their own: the storm's `n`th
/// write is the log's `n`th record past `begin`.
struct DocStorm {
    rng: SplitMix64,
    sent: u64,
    /// The log's records below the watched checkpoint's begin marker.
    begin: usize,
}

impl Load for DocStorm {
    fn next(&mut self, _life: &Life) -> Argv {
        self.sent += 1;
        set(self.rng.next_below(DOCS), self.sent)
    }

    /// Tag pairs of the finished sidecar whose write the log durable now
    /// does not hold: the leaves are the walk's last emission.
    fn captured(&self, life: &Life, log: &Log) -> usize {
        let durable = below(&log.read(&life.disk), life.stats().last_durable_lsn);
        tag_writes(&life.disk, &log.watched())
            .into_iter()
            .filter(|&write| write < PRELOADED)
            .filter(|&write| self.begin + usize::try_from(write).expect("small") > durable)
            .count()
    }
}

/// The write number of every tag pair `path`'s sidecar holds: the digits of
/// its string, in the pair's typed key.
fn tag_writes(disk: &SimDisk, path: &Path) -> Vec<u64> {
    let mut writes = Vec::new();
    read_ick_hybrid(
        disk,
        path,
        IckReaderConfig::default(),
        |_| Ok::<(), String>(()),
        |_| Ok(()),
        |_| Ok(()),
        |_| Ok(()),
        |step| {
            let IckIdxSidecarStep::Section(section) = step else {
                return Err("a damaged sidecar section".to_owned());
            };
            if section.index_id == TAG_INDEX {
                writes.extend(section.iter().map(|(key, _)| {
                    let digits = key.iter().filter(|b| b.is_ascii_digit());
                    digits.fold(0, |n, &b| n * 10 + u64::from(b - b'0'))
                }));
            }
            Ok(())
        },
    )
    .expect("a finished image reads");
    writes
}

/// The `JSON.SET` that leaves document `doc` at its `write`th state.
fn set(doc: u64, write: u64) -> Argv {
    let body = format!(r#"{{"price":{}.5,"tag":"t{write}","pad":"{:0>64}"}}"#, write, doc);
    vec![b"JSON.SET".to_vec(), format!("d:{doc}").into_bytes(), b"$".to_vec(), body.into_bytes()]
}

/// The node with its documents loaded, its indexes `Ready` and the base
/// checkpoint published, all of it durable. A declaration reaches the live
/// registries through a boot's seeding, so the load ends with one reboot.
fn loaded(shape: &Shape, observer: &TraceObserver) -> (Life, MiniClient, DocStorm, Log) {
    let mut life = Life::first(shape, observer);
    let mut setup = MiniClient::connect(&mut life.node, 0);
    let create: &[&[u8]] =
        &[b"INF.NS", b"CREATE", b"gate", b"MODE", b"durable", b"FSYNC", shape.class];
    life.ok(&mut setup, create);
    let mut client = life.client();
    for doc in 0..DOCS {
        let argv = set(doc, PRELOADED + doc);
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        life.ok(&mut client, &argv);
    }
    let ns = life.ns();
    let mut catalog =
        life.node.plane(0).keyspace().export_catalog(life.node.control.next_ns_id(), 3, 3);
    for &(id, path, key_type) in INDEXES {
        catalog.index.entries.push(IndexSpec {
            id: IndexId(id),
            generation: u64::from(id),
            ns,
            name: format!("by-{id}").into_bytes(),
            program: compile(path.as_bytes()).expect("valid index path").as_bytes().to_vec(),
            key_type,
            state: IndexState::Declared,
        });
    }
    life.node.control.request_persist(catalog);
    life.run_for(SETTLED);
    let mut life = life.cut_and_reboot(shape, observer, 0x9A7E_0005);
    life.until("the indexes' backfill", |life| {
        let ks = life.node.plane(0).keyspace();
        INDEXES.iter().all(|&(id, ..)| {
            let state = ks.idx_registry().get_by_id(IndexId(id)).map(|spec| spec.state);
            state == Some(IndexState::Ready)
        })
    });
    let mut client = life.client();
    let log = life.base_checkpoint(&mut client);
    let begin = log.read(&life.disk).len();
    let storm = DocStorm { rng: SplitMix64::new(shape.seed ^ 0x9A7E_0002), sent: 0, begin };
    (life, client, storm, log)
}

/// The recovered documents against the log's prefix, and each servable
/// index against the documents.
fn run(shape: &Shape) -> Run {
    let observer = TraceObserver::default();
    let (life, mut client, mut storm, log) = loaded(shape, &observer);
    let (life, history, run) = through_cut(shape, &observer, life, &mut client, &mut storm, &log);
    let ends: Vec<usize> = (0..=history.len()).collect();
    let mut run = judge(run, &history, &ends, &life.state(log.ns));
    let ks = life.node.plane(0).keyspace();
    let loaded = ks.idx_sidecar_info().loaded;
    if usize::try_from(loaded).ok() != Some(INDEXES.len()) {
        run.failed.push(format!("VACUOUS sidecar-unloaded: {loaded} indexes loaded at the boot"));
    }
    for &(id, path, key_type) in INDEXES {
        let spec = ks.idx_registry().get_by_id(IndexId(id)).expect("the declaration");
        if ks.idx_registry().validate_binding(log.ns, IndexId(id), spec.generation).is_err() {
            continue;
        }
        let program = compile(path.as_bytes()).expect("valid index path");
        let truth = cell_truth(&ks, log.ns, &program, key_type, life.clock.now());
        let tree = cell_tree(&ks, log.ns, IndexId(id));
        let (missed, phantom) = (truth.difference(&tree).count(), tree.difference(&truth).count());
        if missed + phantom > 0 {
            run.failed.push(format!(
                "ready-index-off-its-table: index {id} misses {missed} rows' pairs and holds \
                 {phantom} of no row, of {}",
                truth.len()
            ));
        }
    }
    drop(ks);
    run
}

/// The run's index clauses alone: the documents' own prefix is the string
/// leg's subject.
fn indexes(shape: &Shape) -> Run {
    Run { differ: Vec::new(), ..run(shape) }
}

fn shape(seed: u64) -> Shape {
    Shape {
        pace: 20_000 + u32::try_from(seed % 5).expect("small") * 6_000,
        ..Shape::everysec(seed)
    }
}

/// An `everysec` cell, the power cut at the swap's commit: an index the boot
/// loads from its sidecar and serves is its table's.
#[test]
#[ignore = "the swap waits for the begin marker's durability alone, so under everysec it names \
            sidecar leaves holding writes the log has not synced, and a power cut before the next \
            tick boots a Ready index that misses its table's rows; red until the swap waits for \
            the log through the walk's last emission"]
fn everysec_a_loaded_index_is_its_tables() {
    sweep(SEEDS, shape, indexes);
}

/// The control: cut once the log covers the commit, the tail's catch-up
/// makes every loaded index its table's, over engaged seeds.
#[test]
fn an_index_the_durable_log_catches_up_is_its_tables() {
    sweep(CONTROL_SEEDS, |seed| Shape { cut: Cut::OnceCovered, ..shape(seed) }, run);
}

//! The plane builds the keyspace it serves from its seed, on the census it
//! builds first (ADR-0189 D4, ADR-0163 D2).

use super::*;
use inf_fabric::{Mesh, MeshConfig};
use inf_store::{NsCatalog, NsError, NsSpec, StoreConfig, TierSpec};

/// A memory namespace's spec under `name`.
fn memory(id: u32, name: &[u8]) -> NsSpec {
    NsSpec {
        id: NsId(id),
        name: name.to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    }
}

fn plane_of(
    seed: KeyspaceSeed,
    node: &Rc<NodeInfo>,
    admission: crate::ClientAdmission,
) -> Result<(ServerPlane, ServeMark, TimerSet, inf_runtime::CellExecutor), PlaneBuildError> {
    let fabric = Mesh::new(2, MeshConfig::default()).into_iter().nth(1).expect("cell 1");
    let node = Rc::clone(node);
    ServerPlane::new(CellId(1), 2, -1, seed, fabric, node, admission, NoopObserver, false)
}

/// The seed of a node whose `META` holds `catalog`.
pub(super) fn cataloged(catalog: &NsCatalog) -> KeyspaceSeed {
    let (fs, dir) = (inf_log::fs::mem::MemFs::new(), std::path::Path::new("/node"));
    inf_log::fs::SegmentFs::create_dir_all(&fs, dir).expect("the data directory");
    #[allow(clippy::disallowed_methods, reason = "test-only: a fixture's own META")]
    inf_log::meta::write_meta(&fs, dir, &catalog.encode()).expect("META");
    let catalog = inf_store::DurableCatalog::open(&fs, dir).expect("META opens");
    KeyspaceSeed::Cataloged { cfg: StoreConfig::default(), catalog }
}

/// A seed the keyspace's build refuses builds no plane: a catalog with two
/// entries of one name is the seeding's refusal, `PlaneBuildError::Seed`,
/// printed as the boot error printed it, and the node is left unwritten (no
/// census attached, its cell and cell count untouched), so nothing of the
/// refused build is served. The same catalog less the second entry builds.
#[test]
fn a_refused_seed_builds_no_plane_and_leaves_the_node_unwritten() {
    let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
    let node = Rc::new(node);
    // The refused build consumes an admission of its own: the one plane
    // that builds holds the node's.
    let (_, spare) = NodeInfo::try_default().expect("fixture cache allocation");
    let mut catalog = NsCatalog::empty();
    (catalog.next_id, catalog.entries) = (18, vec![memory(16, b"twice"), memory(17, b"twice")]);
    let seed = cataloged(&catalog);
    let refused = plane_of(seed, &node, spare).err().expect("a duplicate name refuses the seed");
    assert_eq!(refused, PlaneBuildError::Seed(NsError::Exists));
    assert_eq!(refused.to_string(), "Exists", "the seed's refusal prints its own text");
    assert!(node.cap_census.borrow().is_none(), "no census attached to the node");
    assert_eq!((node.cell.get(), node.cells.get()), (0, 0), "the node unwritten");
    catalog.entries.pop();
    let seed = cataloged(&catalog);
    let (plane, _serve_mark, _timer_set, _executor) =
        plane_of(seed, &node, admission).expect("one entry builds");
    assert!(plane.shared.store.borrow().ns_get(b"twice").is_some(), "the seed's namespace");
    assert_eq!((node.cell.get(), node.cells.get()), (1, 2));
}

/// The seeded keyspace's tables register on the plane's census: a tiered
/// spec in an uncataloged seed leaves the table's capped holders' rows, its
/// seal marks' and its hole marks', on the census the plane attaches to its
/// node and its loop marks.
#[test]
fn a_seeded_tiered_table_registers_on_the_planes_census() {
    let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
    let node = Rc::new(node);
    let tiered = NsSpec {
        mode: NsMode::Durable,
        fsync: Some(inf_log::FsyncClass::Always),
        tier: Some(TierSpec::for_budget(4 << 20)),
        ..memory(16, b"tiered")
    };
    let seed = KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: vec![tiered] };
    let (plane, serve_mark, _timer_set, _executor) =
        plane_of(seed, &node, admission).expect("the plane");
    assert!(plane.shared.store.borrow().tiered_store(NsId(16)).is_some(), "the seeded table");
    let attached = node.cap_census.borrow().clone().expect("the plane's census attached");
    assert!(Rc::ptr_eq(&attached, serve_mark.census()), "the census the loop marks");
    for cap in [inf_store::limits::SEAL_MARKS, inf_store::limits::HOLE_MARKS] {
        assert!(attached.row(cap.name()).is_some(), "the table's `{}` row", cap.name());
    }
}

/// The plane's keyspace takes the server's stream limits at assembly: S
/// owner records on the plane's census, resident before the cell serves
/// (ADR-0229 D9).
#[test]
fn the_planes_keyspace_takes_the_servers_stream_slots() {
    let (node, admission) = NodeInfo::try_default().expect("fixture cache allocation");
    let seed = KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() };
    let (plane, _serve_mark, _timer_set, _executor) =
        plane_of(seed, &Rc::new(node), admission).expect("the plane");
    let row = plane.cap_census().row("reply-stream-owners").expect("the records' row");
    assert_eq!(row.entries_max, crate::limits::REPLY_STREAMS_PER_CELL_MAX);
}

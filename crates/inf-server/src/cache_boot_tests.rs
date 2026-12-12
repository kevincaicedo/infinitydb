//! Observe actual plane submissions with delayed and refused cache constructors.

use super::*;
use core::num::NonZeroU16;
use inf_alloc::{BufferPool, CountingAllocator};
use inf_fabric::{Mesh, MeshConfig};
use inf_foundation::time::VirtualClock;
use inf_runtime::{BackendDriver, Capabilities, CellLoop, LoopConfig, SubmitStats, Wait};
use inf_store::StoreConfig;
use std::rc::Rc;

#[global_allocator]
static ALLOC: CountingAllocator = CountingAllocator::new();

#[derive(Default)]
struct AcceptObserver {
    arms: u64,
}

impl BackendDriver for AcceptObserver {
    fn push(&mut self, op: IoOp) {
        if let IoOp::AcceptArm { .. } = op {
            self.arms += 1;
        }
    }

    fn submit_and_reap(
        &mut self,
        _: &mut BufferPool,
        _: Wait,
        _: &mut Vec<Completion>,
    ) -> std::io::Result<usize> {
        Ok(0)
    }

    fn register_pool(&mut self, _: &mut BufferPool) -> std::io::Result<()> {
        Ok(())
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            backend: "accept-observer",
            multishot_accept: true,
            multishot_recv: false,
            provided_buffers: false,
            fixed_buffers: false,
            single_issuer: true,
            defer_taskrun: false,
            performance_tier: false,
        }
    }

    fn submit_stats(&self) -> SubmitStats {
        SubmitStats::default()
    }
}

type TestLoop = CellLoop<AcceptObserver, Rc<VirtualClock>>;

fn submit_two_iterations(reactor: &mut TestLoop, plane: &mut impl CellPlane) {
    // Plane operations reach the driver on the following reactor iteration.
    for _ in 0..2 {
        reactor.run_iteration(plane).unwrap();
    }
}

fn permits() -> (crate::CacheBootPermit, crate::CacheBootPermit) {
    let mut group = crate::CacheBootGroup::new(NonZeroU16::new(2).unwrap());
    (group.next().unwrap(), group.next().unwrap())
}

fn plane(permit: crate::CacheBootPermit) -> (TestLoop, ServerPlane) {
    plane_on(permit, Rc::new(VirtualClock::default()))
}

/// The cell on `clock`, which the test steps.
fn plane_on(permit: crate::CacheBootPermit, clock: Rc<VirtualClock>) -> (TestLoop, ServerPlane) {
    let (node, admission) = NodeInfo::try_default().unwrap();
    let node = node.into_boot_group(permit);
    let fabric = Mesh::new(
        2,
        MeshConfig {
            ring_capacity: 8,
            data_credits: 3,
            progress_credits: inf_fabric::limits::PROGRESS_CREDITS_PER_RING,
        },
    )
    .into_iter()
    .next()
    .unwrap();
    let (plane, serve_mark, timer_set, executor) = ServerPlane::new(
        CellId(0),
        2,
        7,
        KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() },
        fabric,
        node,
        admission,
        NoopObserver,
        false,
    )
    .expect("the server's timer owners fit their cap");
    let reactor = CellLoop::new(
        AcceptObserver::default(),
        clock,
        BufferPool::new(4, 4096),
        LoopConfig::default(),
        serve_mark,
        timer_set,
        executor,
    );
    (reactor, plane)
}

/// What a peer's plane build returns: the plane and the owners its loop would take.
type PeerBuilt = (ServerPlane, ServeMark, TimerSet, CellExecutor);

/// The peer, cell 1: `node`'s plane, built from `seed`.
fn peer_plane(
    node: Rc<NodeInfo>,
    admission: crate::ClientAdmission,
    seed: KeyspaceSeed,
) -> Result<PeerBuilt, PlaneBuildError> {
    let fabric = Mesh::new(
        2,
        MeshConfig {
            ring_capacity: 8,
            data_credits: 3,
            progress_credits: inf_fabric::limits::PROGRESS_CREDITS_PER_RING,
        },
    )
    .into_iter()
    .nth(1)
    .unwrap();
    ServerPlane::new(CellId(1), 2, -1, seed, fabric, node, admission, NoopObserver, false)
}

fn empty_seed() -> KeyspaceSeed {
    KeyspaceSeed::Uncataloged { cfg: StoreConfig::default(), specs: Vec::new() }
}

/// A peer arrives once its plane is built, not once its node is: a peer
/// whose caches exist and whose plane does not arms no listener (ADR-0149
/// D1).
#[test]
fn delayed_cache_never_arms_a_peer_listener() {
    let (first, second) = permits();
    let (mut reactor, mut plane) = plane(first);
    for _ in 0..16 {
        reactor.run_iteration(&mut plane).unwrap();
        assert_eq!(reactor.driver().arms, 0, "peer cache is still pending");
        assert!(plane.take_boot_error().is_none());
    }
    let (node, admission) = NodeInfo::try_default().unwrap();
    let node = node.into_boot_group(second);
    for _ in 0..4 {
        reactor.run_iteration(&mut plane).unwrap();
    }
    assert_eq!(reactor.driver().arms, 0, "the peer's node exists, its plane does not");
    assert!(plane.take_boot_error().is_none());
    let _peer = peer_plane(node, admission, empty_seed()).expect("the peer's plane builds");
    for _ in 0..4 {
        reactor.run_iteration(&mut plane).unwrap();
    }
    assert_eq!(reactor.driver().arms, 1, "the ready group must arm exactly once");
}

/// The two refusals of a peer's plane build the test plants: its fabric
/// gate's holders past their key field, refused before any owner is built
/// (`C` = 2^19 + 1 connection slots of 32 units at two cells), and a seed
/// whose catalog names one namespace twice, refused after the executor and
/// the wait nodes are built.
fn refused_builds() -> [(&'static str, crate::ConfigStore, KeyspaceSeed, PlaneBuildError); 2] {
    let cells = inf_foundation::CellCount::new(2).expect("two cells");
    let capacity = crate::config::BootCapacity::new((1 << 20) + 2, cells).expect("C fits");
    let holders = crate::ConfigStore::default().with_boot_capacity(capacity);
    let twice = |id| inf_store::NsSpec {
        id: NsId(id),
        name: b"twice".to_vec(),
        mode: NsMode::Memory,
        fsync: None,
        policy: None,
        maxmemory: None,
        tier: None,
        path_entries_max: None,
    };
    let mut catalog = inf_store::NsCatalog::empty();
    catalog.entries = vec![twice(16), twice(17)];
    let seed = KeyspaceSeed::Cataloged { cfg: StoreConfig::default(), catalog };
    [
        (
            "gate holders",
            holders,
            empty_seed(),
            PlaneBuildError::Gate(inf_foundation::bounded::CapError::Layout),
        ),
        (
            "seed",
            crate::ConfigStore::default(),
            seed,
            PlaneBuildError::Seed(inf_store::NsError::Exists),
        ),
    ]
}

/// A peer whose caches were built and whose plane's build is refused fails
/// the group at the refusal: its arrival drops with the build, so this cell
/// arms no listener and its loop reads the peer's failure (ADR-0149 D1). The
/// trigger is each refusal of `refused_builds`; with the arrival completed
/// beside the caches, the group reads ready and this cell arms its listener.
#[test]
fn a_refused_peer_plane_never_arms_a_listener() {
    use crate::cache_boot::CacheBootStatus;

    for (what, config, seed, expected) in refused_builds() {
        let (first, second) = permits();
        let group = first.reader();
        let (mut reactor, mut plane) = plane(first);
        let (node, admission) = NodeInfo::try_new(config, inf_foundation::KeyHasher::default())
            .expect("fixture cache allocation");
        let node = node.into_boot_group(second);
        let refused = peer_plane(node, admission, seed).err().expect("the peer's build refused");
        assert_eq!(refused, expected, "{what}: the planted refusal");
        assert_eq!(group.status(), CacheBootStatus::Failed, "{what}: the group must fail");
        submit_two_iterations(&mut reactor, &mut plane);
        assert_eq!(reactor.driver().arms, 0, "{what}: a refused peer plane must prevent accepts");
        let error = plane.take_boot_error().expect("the peer's refusal must reach boot");
        assert!(error.to_string().contains("cache or plane build"), "{what}: {error}");
    }
}

/// The seed of P1's node secret, in the source so a red replays.
#[cfg(feature = "doc")]
const PAIRED_SEED: u64 = 0x5062_0000_0000_00D2;

/// ADR-0239 D2.3: a plane builds only over a node whose path cache derived
/// its key from the keyspace's secret. Matched, the falsifier's control: a
/// node of the keyspace's seeded secret builds its plane, and its cache's
/// key is that secret's derivation under the cache's domain, neither the
/// secret itself nor the statement cache's derivation. Mismatched: a node of
/// the fixed test secret beside the same keyspace is refused, typed; its
/// group fails and no listener arms. Oracle: `KeyHasher::identity`. Red
/// when the plane skips the compare.
#[cfg(feature = "doc")]
#[test]
fn the_path_cache_key_is_the_node_secret_derived() {
    use crate::cache_boot::CacheBootStatus;
    use inf_foundation::KeyHasher;
    let secret = KeyHasher::from_seed(PAIRED_SEED);
    let seeded = || KeyspaceSeed::Uncataloged {
        cfg: StoreConfig { hasher: secret, ..StoreConfig::default() },
        specs: Vec::new(),
    };
    let derived = |hasher: KeyHasher| hasher.derive(inf_doc::DOC_PATH_CACHE_DOMAIN).identity();

    let (node, admission) =
        NodeInfo::try_new(crate::ConfigStore::default(), secret).expect("fixture cache allocation");
    let node = Rc::new(node);
    let matched = peer_plane(Rc::clone(&node), admission, seeded());
    assert!(matched.is_ok(), "the matched node's plane is refused: {:?}", matched.err());
    let cache = node.path_cache.borrow().key_identity();
    assert_eq!(cache, derived(secret), "the cache's key is the secret's derivation");
    assert_ne!(cache, secret.identity(), "the cache's key is the placing key");
    let statement = secret.derive(b"infinitydb/ql-statement-cache/v1").identity();
    assert_ne!(cache, statement, "the cache's key is the statement cache's");

    let (first, second) = permits();
    let group = first.reader();
    let (mut reactor, mut plane) = plane(first);
    let (node, admission) = NodeInfo::try_new(crate::ConfigStore::default(), KeyHasher::default())
        .expect("fixture cache allocation");
    let node = node.into_boot_group(second);
    let refused = peer_plane(node, admission, seeded())
        .err()
        .expect("a node keyed under another secret built its plane");
    let mismatch =
        crate::PathCacheKeyMismatch { cache: derived(KeyHasher::default()), keyspace: cache };
    assert_eq!(refused, PlaneBuildError::PathCacheKey(mismatch), "the typed refusal");
    assert_eq!(group.status(), CacheBootStatus::Failed, "the group must fail");
    submit_two_iterations(&mut reactor, &mut plane);
    assert_eq!(reactor.driver().arms, 0, "a refused peer plane must prevent accepts");
    let error = plane.take_boot_error().expect("the peer's refusal must reach boot");
    assert!(error.to_string().contains("cache or plane build"), "{error}");
}

/// The seed of the statement cache's node secret, in the source so a red
/// replays.
#[cfg(feature = "query")]
const STATEMENT_SEED: u64 = 0x0238_0000_0000_00D1;

/// ADR-0238 D5.1, P1: a plane's statement cache keys under its keyspace's
/// secret, derived under the cache's own domain: a node of a seeded secret,
/// never the fixed test key, builds its plane, and the cell cache's key is
/// that secret's derivation, neither the secret itself nor the path cache's.
/// Oracle: `KeyHasher::identity`, a PRF of the key. Red when the cell's
/// cache is built with the fixed test secret.
#[cfg(feature = "query")]
#[test]
fn the_statement_cache_hashes_with_the_node_secret() {
    use inf_foundation::KeyHasher;
    let secret = KeyHasher::from_seed(STATEMENT_SEED);
    let seed = KeyspaceSeed::Uncataloged {
        cfg: StoreConfig { hasher: secret, ..StoreConfig::default() },
        specs: Vec::new(),
    };
    let (node, admission) =
        NodeInfo::try_new(crate::ConfigStore::default(), secret).expect("fixture cache allocation");
    let (plane, ..) = peer_plane(Rc::new(node), admission, seed).expect("the plane builds");
    let cache = plane.shared.query.statement_key_identity();
    let derived = secret.derive(inf_query::partiql::QL_STATEMENT_CACHE_DOMAIN).identity();
    assert_eq!(cache, derived, "the cell cache's key is not the node secret's derivation");
    assert_ne!(cache, secret.identity(), "the cache's key is the placing key");
    let path = secret.derive(inf_doc::DOC_PATH_CACHE_DOMAIN).identity();
    assert_ne!(cache, path, "the cache's key is the path cache's");
}

#[cfg(feature = "doc")]
#[test]
fn cache_refusal_never_arms_a_peer_listener() {
    for skip in 0..2 {
        let (first, second) = permits();
        let (mut reactor, mut plane) = plane(first);
        let config = crate::ConfigStore::default();
        let guard = ALLOC.refuse_after(skip).unwrap();
        let result = NodeInfo::try_new(config, inf_foundation::KeyHasher::default())
            .map(|(node, _)| node.into_boot_group(second));
        let triggered = guard.was_triggered();
        drop(guard);
        assert!(triggered, "cache reservation was not reached");
        assert!(result.is_err(), "cache refusal must prevent group admission");
        submit_two_iterations(&mut reactor, &mut plane);
        assert_eq!(reactor.driver().arms, 0, "failed peer cache must prevent accepts");
        let error = plane.take_boot_error().expect("peer cache failure must reach boot");
        assert!(error.to_string().contains("cache or plane build"));
    }
}

/// The plane, with a listener's accept failure fed to it at the next
/// PARSE: the real path that arms the accept-retry owner. A notice cannot
/// be forged, so the retry's delivery is the loop's, after the clock steps.
struct RetryTimer<'a> {
    plane: &'a mut ServerPlane,
    fail_accept: bool,
    delivered: u32,
}

impl CellPlane for RetryTimer<'_> {
    fn on_completion(&mut self, cx: &mut LoopCx<'_>, completion: Completion) {
        self.plane.on_completion(cx, completion);
    }

    fn on_timer<'n>(&mut self, cx: &mut LoopCx<'_>, notice: &'n TimerNotice) -> TimerOutcome<'n> {
        self.delivered += 1;
        self.plane.on_timer(cx, notice)
    }

    fn parse_execute(&mut self, cx: &mut LoopCx<'_>) {
        if core::mem::take(&mut self.fail_accept) {
            // `EMFILE`: the accept arm parked on an exhaustion failure.
            let token = CompletionToken::new(TokenClass::Accept, CONN_SLOT_CAP, 0);
            let failed = CompletionResult::Error { buf: None, errno: 24 };
            self.plane.on_completion(cx, Completion { token, result: failed });
        }
        self.plane.parse_execute(cx);
    }

    fn respond(&mut self, cx: &mut LoopCx<'_>) {
        self.plane.respond(cx);
    }
}

/// An accept failure arms the retry, the clock steps past its window, and
/// the loop delivers it: the retry pushes no accept arm while its group is
/// pending, nor once a peer's cache construction failed.
fn retry_admits_nothing(reactor: &mut TestLoop, plane: &mut ServerPlane, clock: &VirtualClock) {
    let mut retry = RetryTimer { plane, fail_accept: true, delivered: 0 };
    submit_two_iterations(reactor, &mut retry);
    assert_eq!(reactor.armed_timers(), 1, "the accept failure armed the retry");
    clock.advance(ACCEPT_RETRY + Nanos::from_millis(1));
    submit_two_iterations(reactor, &mut retry);
    assert_eq!(retry.delivered, 1, "the loop delivered the retry");
    assert_eq!(reactor.armed_timers(), 0);
}

#[test]
fn premature_retry_timer_cannot_bypass_cache_admission() {
    let (first, second) = permits();
    let clock = Rc::new(VirtualClock::default());
    let (mut reactor, mut plane) = plane_on(first, Rc::clone(&clock));
    retry_admits_nothing(&mut reactor, &mut plane, &clock);
    assert_eq!(reactor.driver().arms, 0, "retry timer cannot admit a pending group");
    drop(second);
    retry_admits_nothing(&mut reactor, &mut plane, &clock);
    assert_eq!(reactor.driver().arms, 0, "retry timer cannot admit a failed group");
}

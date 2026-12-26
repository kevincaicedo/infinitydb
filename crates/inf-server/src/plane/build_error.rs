//! Why a server plane was not built: the build's one error type.

use super::TimerAssemblyError;

/// Why [`ServerPlane::new`](super::ServerPlane::new) built no plane: what was built dropped while
/// the census assembles, and of its node only the boot arrival it owed, if
/// any, was taken, and dropped, failing its group; nothing was written.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum PlaneBuildError {
    /// The keyspace's seed was refused (ADR-0189 D4): a catalog the seeding
    /// refuses, a spec refused, or a seeded table's build refused.
    Seed(inf_store::NsError),
    /// The timer assembly was refused.
    Timers(TimerAssemblyError),
    /// A per-origin deque was refused (ADR-0177 D6): the mesh's credits
    /// past their ceiling, or the allocator.
    Parked(inf_foundation::bounded::CapError),
    /// The task classes' caps or their registration were refused
    /// (ADR-0177 D1, D2): a connection share past its ceiling.
    Tasks(inf_foundation::bounded::CapError),
    /// The executor's storage was refused (ADR-0177 D2).
    Executor(inf_runtime::ExecutorInitError),
    /// A plane-start pump found its class full at assembly: the class's
    /// cap is short of the plane's own demand.
    Assembly(inf_foundation::bounded::AssemblyFull),
    /// The fabric gate's holders were refused (ADR-0177 D4): `H` past its
    /// ceiling, or the allocator.
    Gate(inf_foundation::bounded::CapError),
    /// The pair-charge map's cap or build (ADR-0229 D7).
    PairCharges(inf_foundation::bounded::CapError),
    /// The cell's wait nodes were refused (ADR-0177 D5).
    WaitNodes(inf_foundation::bounded::CapError),
    /// A keyed wait list's keys were refused (ADR-0177 D5): the cells past
    /// their ceiling, the map's build, or a key past its cap.
    Waiters(inf_runtime::KeysRefused),
    /// The producer's stream limits were refused (ADR-0229 D9): a node of
    /// more cells than a cell's stream slots.
    ReplyStreams(inf_foundation::bounded::CapError),
    /// A connection's receivers are short of the widest command's (ADR-0249
    /// D8): a gather's at this many cells, or an `INF.QL` page's.
    ReplyReceivers(inf_foundation::bounded::CapError),
    /// The node's path cache was keyed under another secret (ADR-0239 D2.3).
    #[cfg(feature = "doc")]
    PathCacheKey(crate::PathCacheKeyMismatch),
    /// The waits of the cell's own parked `.SCAN` legs were refused
    /// (ADR-0241 D6): the census or the allocator.
    #[cfg(feature = "query")]
    ScanWaits(inf_foundation::bounded::CapError),
    /// The cell's `INF.QL` statement cache could not reserve its slab and
    /// buckets (ADR-0146 D2; ADR-0238 D5.4).
    #[cfg(feature = "query")]
    StatementCache(std::collections::TryReserveError),
}

impl core::fmt::Display for PlaneBuildError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            // A refused seed is the boot's error, and its text is the
            // refusal's `Debug`, which names the variant and its fields.
            PlaneBuildError::Seed(refused) => write!(f, "{refused:?}"),
            PlaneBuildError::Timers(refused) => write!(f, "{refused}"),
            PlaneBuildError::Parked(refused) => write!(f, "a per-origin deque: {refused}"),
            PlaneBuildError::Tasks(refused) => write!(f, "the plane's task classes: {refused}"),
            PlaneBuildError::Executor(refused) => write!(f, "{refused}"),
            PlaneBuildError::Assembly(refused) => write!(f, "{refused}"),
            PlaneBuildError::Gate(refused) => write!(f, "the fabric gate: {refused}"),
            PlaneBuildError::PairCharges(refused) => write!(f, "the pair charges: {refused}"),
            PlaneBuildError::WaitNodes(refused) => write!(f, "the wait nodes: {refused}"),
            PlaneBuildError::Waiters(refused) => write!(f, "{refused}"),
            PlaneBuildError::ReplyStreams(refused) => write!(f, "the reply streams: {refused}"),
            PlaneBuildError::ReplyReceivers(refused) => write!(f, "the reply receivers: {refused}"),
            #[cfg(feature = "doc")]
            PlaneBuildError::PathCacheKey(refused) => write!(f, "the path cache: {refused}"),
            #[cfg(feature = "query")]
            PlaneBuildError::ScanWaits(refused) => write!(f, "the scan waits: {refused}"),
            #[cfg(feature = "query")]
            PlaneBuildError::StatementCache(refused) => write!(f, "the statement cache: {refused}"),
        }
    }
}

impl std::error::Error for PlaneBuildError {}

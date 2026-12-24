//! What a durable boot is given beside its scenario.

/// What a boot is given beside its scenario.
#[derive(Clone, Copy, Debug)]
pub(crate) struct BootShape {
    pub(crate) mesh: inf_fabric::MeshConfig,
    /// A recovery step's budget, or the shipped one.
    pub(crate) step_bytes: Option<u64>,
    /// How far the boot's wall clock is behind the lives' before it.
    pub(crate) wall_back_ms: u64,
    /// The node's connection slots, or the shipped default's.
    pub(crate) maxclients: Option<u32>,
    /// A receive buffer's bytes: what one reap takes of a client's at most.
    pub(crate) receive_bytes: usize,
}

impl Default for BootShape {
    fn default() -> BootShape {
        BootShape {
            mesh: crate::harness::FROZEN_MESH,
            step_bytes: None,
            wall_back_ms: 0,
            maxclients: None,
            receive_bytes: 1024,
        }
    }
}

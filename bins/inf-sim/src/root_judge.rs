//! The oracle of a shard's root. Its first part is the step trace a run's
//! harness writes: one line a step, each the simulated disk's or the
//! harness's own, and nothing the engine reports about itself.

#[cfg(test)]
mod first_step;
pub mod trace;

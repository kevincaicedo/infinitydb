//! The oracle of a shard's root. Its first part is the step trace a run's
//! harness writes: one line a step, each the simulated disk's or the
//! harness's own, and nothing the engine reports about itself. Its second
//! is the judge's own reader and fold of the root file, which give the
//! trace its `landed` and `kept` lines.

#[cfg(test)]
mod first_step;
pub mod fold;
pub mod reader;
pub mod trace;

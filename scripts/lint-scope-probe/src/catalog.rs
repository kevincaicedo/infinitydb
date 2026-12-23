//! ADR-0189 D2: the catalog's `META` is written by the catalog writer's one
//! swap, behind its commit's cuts, so a write of it is a lint error unless its
//! site says whose it is. The write draws its lint, with its exact path, at
//! one plant here. Compile only.
use std::path::Path;

use inf_log::fs::StdSegmentFs;

pub fn written(dir: &Path, payload: &[u8]) {
    let _ = inf_log::meta::write_meta(&StdSegmentFs, dir, payload); // PLANT clippy::disallowed_methods inf_log::meta::write_meta
}

//! ADR-0221 D5: a MANIFEST is written of a covered image, so a write of one is
//! a lint error unless its site says whose it is. Each of the two `inf_log::`
//! writes draws its lint, with its exact path, at one plant here. Compile only.
use std::path::Path;

use inf_log::fs::StdSegmentFs;
use inf_log::{Manifest, UnitFixture};

pub fn envelope(m: &Manifest) -> Vec<u8> {
    inf_log::manifest_envelope(m) // PLANT clippy::disallowed_methods inf_log::manifest_envelope
}

pub fn written(shard: &Path, unit: &UnitFixture) {
    let _ = inf_log::write_unit(&StdSegmentFs, shard, unit); // PLANT clippy::disallowed_methods inf_log::write_unit
}

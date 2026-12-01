//! ADR-0222 D3: a data directory's lock ends with its last description, and a
//! hold is made by its one maker. Each of the two entries a probe can name
//! draws its lint, with its exact path, at one plant here. The seven of
//! third-party crates have none, as the probe names no third-party crate: they
//! resolve only, and the deny-list grep reads their spellings. Compile only.
use inf_runtime::OwnerHold;

#[allow(clippy::disallowed_types)]
pub fn unlocked(held: &std::fs::File) {
    let _ = held.unlock(); // PLANT clippy::disallowed_methods std::fs::File::unlock
}

pub fn made() -> OwnerHold {
    OwnerHold::raw(None) // PLANT clippy::disallowed_methods inf_runtime::OwnerHold::raw
}

pub fn shared(hold: &OwnerHold) -> OwnerHold {
    hold.clone() // CONTROL
}

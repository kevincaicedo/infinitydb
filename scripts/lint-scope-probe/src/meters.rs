//! ADR-0217 D6: a command has one entry meter, so a start of one is a lint
//! error unless its statement says whose it is. Each `EntryMeter` entry of
//! clippy.toml a caller can name draws its lint, with its exact path, at one
//! plant here; `scratch` is crate-private, so its entry resolves only.
//! Compile only.
use inf_doc::path::EntryMeter;

pub fn started() -> EntryMeter {
    EntryMeter::new() // PLANT clippy::disallowed_methods inf_doc::path::EntryMeter::new
}

pub fn limited() -> EntryMeter {
    EntryMeter::with_limit(1) // PLANT clippy::disallowed_methods inf_doc::path::EntryMeter::with_limit
}

pub fn unrefused() -> EntryMeter {
    EntryMeter::replay() // PLANT clippy::disallowed_methods inf_doc::path::EntryMeter::replay
}

pub fn lent(meter: &mut EntryMeter) -> u64 {
    meter.left() // CONTROL
}

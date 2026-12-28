//! ADR-0261 D1: a directory's descriptor is a type because a file's sync of it
//! promises none of its names, so a read of its number is a lint error unless
//! its site says whose call it is. It draws its lint, with its exact path, at
//! one plant here. Compile only.
use inf_foundation::DirFd;

pub fn numbered(dir: DirFd) -> i32 {
    dir.raw() // PLANT clippy::disallowed_methods inf_foundation::DirFd::raw
}

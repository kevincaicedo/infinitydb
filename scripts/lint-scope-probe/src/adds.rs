//! ADR-0225 D5: an object a root's `ckpt` adds is made behind the receipt of
//! what it names, so the add's constructor is a lint error unless its site
//! says whose receipt it holds. The constructor draws its lint, with its exact
//! path, at one plant here. Compile only.
use inf_log::root::{ObjectKind, ObjectName, RootAdd};

pub fn unreceipted(name: ObjectName) -> RootAdd {
    RootAdd::new(ObjectKind::Image, name) // PLANT clippy::disallowed_methods inf_log::root::RootAdd::new
}

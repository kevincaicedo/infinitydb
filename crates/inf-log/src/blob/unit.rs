//! One extent's making, from its create to its end: the states of its file, and
//! what each completion moves them to (ADR-0261 D5).
//!
//! A unit has at most one operation out (its last write and that write's linked
//! barrier are one), and a push takes the state that allows it, by value. So
//! nothing counts beside it: at [`UnitState::Free`] no operation is in flight,
//! no descriptor is open and no buffer is the kernel's.
//!
//! Beside the file stands one mark, that its name is durable: a directory's sync
//! pushed after the unit's descriptor came has ended well. [`DurableExtent`] is
//! made where both have ended, and nowhere else.

// ADR-0144 D2/D3: a decoder scope; docs/lint-scopes.tsv names its tier per lint family.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use std::os::fd::RawFd;

use super::{ExtentId, NsId, check_extent_geometry, extent_device_bytes};

/// What an extent is to be: its namespace, its id, its value's length.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct ExtentPlan {
    ns: NsId,
    extent_id: ExtentId,
    data_len: u64,
}

impl ExtentPlan {
    /// # Errors
    /// `InvalidInput` for a value length no extent file has.
    pub fn new(ns: NsId, extent_id: ExtentId, data_len: u64) -> std::io::Result<ExtentPlan> {
        check_extent_geometry(data_len)?;
        Ok(ExtentPlan { ns, extent_id, data_len })
    }

    #[must_use]
    pub fn ns(&self) -> NsId {
        self.ns
    }

    #[must_use]
    pub fn extent_id(&self) -> ExtentId {
        self.extent_id
    }

    #[must_use]
    pub fn data_len(&self) -> u64 {
        self.data_len
    }
}

/// An extent whose bytes and name are durable, its descriptor closed: what a
/// record may name (ADR-0255 D4). No code outside this module makes one, and
/// here only a unit's step to [`UnitState::Durable`] does.
#[must_use = "an extent no record names is thrown away, its file unlinked"]
#[derive(PartialEq, Eq, Debug)]
pub struct DurableExtent(ExtentPlan);

impl DurableExtent {
    #[must_use]
    pub fn ns(&self) -> NsId {
        self.0.ns
    }

    #[must_use]
    pub fn extent_id(&self) -> ExtentId {
        self.0.extent_id
    }

    #[must_use]
    pub fn data_len(&self) -> u64 {
        self.0.data_len
    }

    /// The file's size: its header and its frames.
    #[must_use]
    pub fn device_bytes(&self) -> u64 {
        extent_device_bytes(self.0.data_len)
    }
}

/// How far a name that is not durable has come.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Unnamed {
    /// No sync that could cover it was pushed yet.
    Owed,
    /// The directory's sync in flight was pushed after its descriptor came.
    Asked,
}

/// The mark beside a unit's file.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Name {
    Not(Unnamed),
    Durable,
}

/// The one operation a unit that writes has out.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum WriteOut {
    /// None: the next batch is not framed yet.
    Owed,
    /// A write with more to come.
    Body,
    /// The last write, its barrier linked behind it.
    Last,
    /// That barrier, its write ended.
    Barrier,
}

/// The one operation a unit that failed waits for, and the descriptor its close
/// takes after it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum FailingOut {
    Create,
    Write { fd: RawFd },
    Last { fd: RawFd },
    Barrier { fd: RawFd },
    Close,
}

/// Which write is pushed.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Batch {
    Body,
    /// The last one, with its linked barrier.
    Last,
}

/// One unit (ADR-0261 D5's table).
#[derive(PartialEq, Eq, Debug)]
pub enum UnitState {
    Free,
    /// Its create is out.
    Opening(ExtentPlan),
    Writing {
        extent: ExtentPlan,
        fd: RawFd,
        out: WriteOut,
        name: Name,
    },
    /// Its bytes are durable and its close is out.
    Closing {
        extent: ExtentPlan,
        name: Name,
    },
    /// Its descriptor is closed and its name not durable.
    Closed {
        extent: ExtentPlan,
        name: Unnamed,
    },
    /// The receipt: the publish step may run.
    Durable(DurableExtent),
    /// Its command has its error; its last operations end.
    Failing {
        extent: ExtentPlan,
        out: FailingOut,
    },
}

/// What a step asks of the unit's owner.
#[must_use = "an effect dropped is an operation nobody pushes, or a command nobody answers"]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum UnitEffect {
    Nothing,
    /// Frame and push the next write.
    Write {
        fd: RawFd,
    },
    /// Push the close.
    Close {
        fd: RawFd,
    },
    /// Take the receipt to the publish step.
    Publish,
    /// Answer the command its error; an operation is still out.
    Refuse,
    /// The same, and push the close.
    RefuseAndClose {
        fd: RawFd,
    },
    /// The same with nothing out: the id joins the reclaim queue, since a
    /// refused create may leave its name.
    RefuseAndThrow(ExtentId),
    /// The id joins the reclaim queue; its command was answered before.
    Throw(ExtentId),
}

/// An operation's end, or a push, that the unit's state has none for.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct UnitDefect {
    pub event: &'static str,
    pub state: &'static str,
}

impl core::fmt::Display for UnitDefect {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{} at a unit that is {}", self.event, self.state)
    }
}

/// A unit's next state and what it asks, or the unit has no such operation.
pub type UnitStep = Result<(UnitState, UnitEffect), UnitDefect>;

impl UnitState {
    /// The unit taken for `extent`, its create to be pushed.
    ///
    /// # Errors
    /// The unit is another extent's.
    pub fn open(self, extent: ExtentPlan) -> Result<UnitState, UnitDefect> {
        match self {
            UnitState::Free => Ok(UnitState::Opening(extent)),
            held @ (UnitState::Opening(_)
            | UnitState::Writing { .. }
            | UnitState::Closing { .. }
            | UnitState::Closed { .. }
            | UnitState::Durable(_)
            | UnitState::Failing { .. }) => Err(held.defect("a take")),
        }
    }

    /// The create ended in `fd`.
    ///
    /// # Errors
    /// No create is out.
    pub fn opened(self, fd: RawFd) -> UnitStep {
        match self {
            UnitState::Opening(extent) => {
                let name = Name::Not(Unnamed::Owed);
                let next = UnitState::Writing { extent, fd, out: WriteOut::Owed, name };
                Ok((next, UnitEffect::Write { fd }))
            }
            UnitState::Failing { extent, out: FailingOut::Create } => Ok(closing(extent, fd)),
            other @ (UnitState::Failing {
                out:
                    FailingOut::Write { .. }
                    | FailingOut::Last { .. }
                    | FailingOut::Barrier { .. }
                    | FailingOut::Close,
                ..
            }
            | UnitState::Free
            | UnitState::Writing { .. }
            | UnitState::Closing { .. }
            | UnitState::Closed { .. }
            | UnitState::Durable(_)) => Err(other.defect("a create's end")),
        }
    }

    /// The create failed.
    ///
    /// # Errors
    /// No create is out.
    pub fn create_failed(self) -> UnitStep {
        match self {
            UnitState::Opening(extent) => {
                Ok((UnitState::Free, UnitEffect::RefuseAndThrow(extent.extent_id)))
            }
            UnitState::Failing { extent, out: FailingOut::Create } => {
                Ok((UnitState::Free, UnitEffect::Throw(extent.extent_id)))
            }
            other @ (UnitState::Failing {
                out:
                    FailingOut::Write { .. }
                    | FailingOut::Last { .. }
                    | FailingOut::Barrier { .. }
                    | FailingOut::Close,
                ..
            }
            | UnitState::Free
            | UnitState::Writing { .. }
            | UnitState::Closing { .. }
            | UnitState::Closed { .. }
            | UnitState::Durable(_)) => Err(other.defect("a create's error")),
        }
    }

    /// The next write is pushed.
    ///
    /// # Errors
    /// The unit owes none, or has an operation out.
    pub fn push_write(self, batch: Batch) -> Result<UnitState, UnitDefect> {
        match self {
            UnitState::Writing { extent, fd, out: WriteOut::Owed, name } => {
                let out = match batch {
                    Batch::Body => WriteOut::Body,
                    Batch::Last => WriteOut::Last,
                };
                Ok(UnitState::Writing { extent, fd, out, name })
            }
            other @ (UnitState::Writing {
                out: WriteOut::Body | WriteOut::Last | WriteOut::Barrier,
                ..
            }
            | UnitState::Free
            | UnitState::Opening(_)
            | UnitState::Closing { .. }
            | UnitState::Closed { .. }
            | UnitState::Durable(_)
            | UnitState::Failing { .. }) => Err(other.defect("a write's push")),
        }
    }

    /// A write ended, landed (`Ok`) or refused. A linked pair ends in its order,
    /// the write first, and is reaped whole.
    ///
    /// # Errors
    /// No write is out.
    pub fn write_ended(self, ended: Result<(), ()>) -> UnitStep {
        match self {
            UnitState::Writing { extent, fd, out: WriteOut::Body, name } => Ok(match ended {
                Ok(()) => (
                    UnitState::Writing { extent, fd, out: WriteOut::Owed, name },
                    UnitEffect::Write { fd },
                ),
                Err(()) => (
                    UnitState::Failing { extent, out: FailingOut::Close },
                    UnitEffect::RefuseAndClose { fd },
                ),
            }),
            UnitState::Writing { extent, fd, out: WriteOut::Last, name } => Ok(match ended {
                Ok(()) => (
                    UnitState::Writing { extent, fd, out: WriteOut::Barrier, name },
                    UnitEffect::Nothing,
                ),
                // Canary: a failed write is closed with its linked barrier out.
                Err(()) if cfg!(inf_canary_extent_pair_reaped_half) => (
                    UnitState::Failing { extent, out: FailingOut::Close },
                    UnitEffect::RefuseAndClose { fd },
                ),
                Err(()) => (
                    UnitState::Failing { extent, out: FailingOut::Barrier { fd } },
                    UnitEffect::Refuse,
                ),
            }),
            UnitState::Failing { extent, out: FailingOut::Write { fd } } => Ok(closing(extent, fd)),
            UnitState::Failing { extent, out: FailingOut::Last { fd } } => Ok((
                UnitState::Failing { extent, out: FailingOut::Barrier { fd } },
                UnitEffect::Nothing,
            )),
            other @ (UnitState::Writing { out: WriteOut::Owed | WriteOut::Barrier, .. }
            | UnitState::Failing {
                out: FailingOut::Create | FailingOut::Barrier { .. } | FailingOut::Close,
                ..
            }
            | UnitState::Free
            | UnitState::Opening(_)
            | UnitState::Closing { .. }
            | UnitState::Closed { .. }
            | UnitState::Durable(_)) => Err(other.defect("a write's end")),
        }
    }

    /// The last write's barrier ended, well (`Ok`) or not.
    ///
    /// # Errors
    /// No barrier is out.
    pub fn barrier_ended(self, ended: Result<(), ()>) -> UnitStep {
        match self {
            UnitState::Writing { extent, fd, out: WriteOut::Barrier, name } => Ok(match ended {
                // Canary: the unit is taken as closed at its close's push.
                Ok(()) if cfg!(inf_canary_extent_unit_free_at_close) => {
                    let closed = UnitState::Closing { extent, name }.close_ended()?.0;
                    (closed, UnitEffect::Close { fd })
                }
                Ok(()) => (UnitState::Closing { extent, name }, UnitEffect::Close { fd }),
                Err(()) => (
                    UnitState::Failing { extent, out: FailingOut::Close },
                    UnitEffect::RefuseAndClose { fd },
                ),
            }),
            UnitState::Failing { extent, out: FailingOut::Barrier { fd } } => {
                Ok(closing(extent, fd))
            }
            other @ (UnitState::Writing {
                out: WriteOut::Owed | WriteOut::Body | WriteOut::Last,
                ..
            }
            | UnitState::Failing {
                out:
                    FailingOut::Create
                    | FailingOut::Write { .. }
                    | FailingOut::Last { .. }
                    | FailingOut::Close,
                ..
            }
            | UnitState::Free
            | UnitState::Opening(_)
            | UnitState::Closing { .. }
            | UnitState::Closed { .. }
            | UnitState::Durable(_)) => Err(other.defect("a barrier's end")),
        }
    }

    /// The close ended: `close(2)` gives the descriptor back whatever it
    /// answers, and the bytes were durable before.
    ///
    /// # Errors
    /// No close is out.
    pub fn close_ended(self) -> UnitStep {
        match self {
            UnitState::Closing { extent, name: Name::Durable } => {
                Ok((UnitState::Durable(DurableExtent(extent)), UnitEffect::Publish))
            }
            UnitState::Closing { extent, name: Name::Not(name) } => {
                Ok((UnitState::Closed { extent, name }, UnitEffect::Nothing))
            }
            UnitState::Failing { extent, out: FailingOut::Close } => {
                Ok((UnitState::Free, UnitEffect::Throw(extent.extent_id)))
            }
            other @ (UnitState::Failing {
                out:
                    FailingOut::Create
                    | FailingOut::Write { .. }
                    | FailingOut::Last { .. }
                    | FailingOut::Barrier { .. },
                ..
            }
            | UnitState::Free
            | UnitState::Opening(_)
            | UnitState::Writing { .. }
            | UnitState::Closed { .. }
            | UnitState::Durable(_)) => Err(other.defect("a close's end")),
        }
    }

    /// A sync of the unit's directory is pushed: it covers the name if the
    /// descriptor came before.
    #[must_use]
    pub fn sync_pushed(self) -> UnitState {
        const ASKED: Name = Name::Not(Unnamed::Asked);
        match self {
            UnitState::Writing { extent, fd, out, name: Name::Not(_) } => {
                UnitState::Writing { extent, fd, out, name: ASKED }
            }
            UnitState::Closing { extent, name: Name::Not(_) } => {
                UnitState::Closing { extent, name: ASKED }
            }
            UnitState::Closed { extent, name: _ } => {
                UnitState::Closed { extent, name: Unnamed::Asked }
            }
            same @ (UnitState::Writing { name: Name::Durable, .. }
            | UnitState::Closing { name: Name::Durable, .. }
            | UnitState::Free
            | UnitState::Opening(_)
            | UnitState::Durable(_)
            | UnitState::Failing { .. }) => same,
        }
    }

    /// That sync ended well: the name is durable where it was asked, and not
    /// where the descriptor came after the push.
    #[must_use = "a unit may be durable at its name's end"]
    pub fn sync_landed(self) -> (UnitState, UnitEffect) {
        const ASKED: Name = Name::Not(Unnamed::Asked);
        // Canary: the sync covers every name, one made since its push too.
        let unit = if cfg!(inf_canary_extent_name_any_sync) { self.sync_pushed() } else { self };
        match unit {
            UnitState::Writing { extent, fd, out, name: ASKED } => {
                let next = UnitState::Writing { extent, fd, out, name: Name::Durable };
                (next, UnitEffect::Nothing)
            }
            UnitState::Closing { extent, name: ASKED } => {
                (UnitState::Closing { extent, name: Name::Durable }, UnitEffect::Nothing)
            }
            UnitState::Closed { extent, name: Unnamed::Asked } => {
                (UnitState::Durable(DurableExtent(extent)), UnitEffect::Publish)
            }
            same @ (UnitState::Writing {
                name: Name::Durable | Name::Not(Unnamed::Owed), ..
            }
            | UnitState::Closing {
                name: Name::Durable | Name::Not(Unnamed::Owed), ..
            }
            | UnitState::Closed { name: Unnamed::Owed, .. }
            | UnitState::Free
            | UnitState::Opening(_)
            | UnitState::Durable(_)
            | UnitState::Failing { .. }) => (same, UnitEffect::Nothing),
        }
    }

    /// A sync of the unit's directory failed: every extent whose name is not
    /// durable ends, one opened after that push too, for no later sync proves a
    /// name that was dirty when one failed (ADR-0255 D8).
    #[must_use = "a unit may end at its directory's failure"]
    pub fn sync_refused(self) -> (UnitState, UnitEffect) {
        let failing = |extent, out| (UnitState::Failing { extent, out }, UnitEffect::Refuse);
        match self {
            UnitState::Opening(extent) => failing(extent, FailingOut::Create),
            UnitState::Writing { extent, fd, out, name: Name::Not(_) } => match out {
                WriteOut::Owed => (
                    UnitState::Failing { extent, out: FailingOut::Close },
                    UnitEffect::RefuseAndClose { fd },
                ),
                WriteOut::Body => failing(extent, FailingOut::Write { fd }),
                WriteOut::Last => failing(extent, FailingOut::Last { fd }),
                WriteOut::Barrier => failing(extent, FailingOut::Barrier { fd }),
            },
            UnitState::Closing { extent, name: Name::Not(_) } => failing(extent, FailingOut::Close),
            UnitState::Closed { extent, name: _ } => {
                (UnitState::Free, UnitEffect::RefuseAndThrow(extent.extent_id))
            }
            same @ (UnitState::Writing { name: Name::Durable, .. }
            | UnitState::Closing { name: Name::Durable, .. }
            | UnitState::Free
            | UnitState::Durable(_)
            | UnitState::Failing { .. }) => (same, UnitEffect::Nothing),
        }
    }

    /// The unit's end: the receipt, published or thrown away by its caller.
    ///
    /// # Errors
    /// The unit has no receipt.
    pub fn end(self) -> Result<(UnitState, DurableExtent), UnitDefect> {
        match self {
            UnitState::Durable(extent) => Ok((UnitState::Free, extent)),
            other @ (UnitState::Free
            | UnitState::Opening(_)
            | UnitState::Writing { .. }
            | UnitState::Closing { .. }
            | UnitState::Closed { .. }
            | UnitState::Failing { .. }) => Err(other.defect("an end")),
        }
    }

    /// The namespace whose directory the unit's file is in, `None` if free.
    #[must_use]
    pub fn ns(&self) -> Option<NsId> {
        match self {
            UnitState::Free => None,
            UnitState::Opening(extent)
            | UnitState::Writing { extent, .. }
            | UnitState::Closing { extent, .. }
            | UnitState::Closed { extent, .. }
            | UnitState::Durable(DurableExtent(extent))
            | UnitState::Failing { extent, .. } => Some(extent.ns),
        }
    }

    fn defect(&self, event: &'static str) -> UnitDefect {
        let state = match self {
            UnitState::Free => "free",
            UnitState::Opening(_) => "opening",
            UnitState::Writing { .. } => "writing",
            UnitState::Closing { .. } => "closing",
            UnitState::Closed { .. } => "closed",
            UnitState::Durable(_) => "durable",
            UnitState::Failing { .. } => "failing",
        };
        UnitDefect { event, state }
    }
}

/// A failed unit's last step: its descriptor's close.
fn closing(extent: ExtentPlan, fd: RawFd) -> (UnitState, UnitEffect) {
    (UnitState::Failing { extent, out: FailingOut::Close }, UnitEffect::Close { fd })
}

#[cfg(test)]
#[path = "unit_tests.rs"]
mod unit_tests;

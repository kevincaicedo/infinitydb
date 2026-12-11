//! The command table's two guard halves (ADR-0143 A1.3): the origin's,
//! before routing, and the owner's, before the handler. Each half is the one
//! place its order is written for a table command, and a table handler runs
//! only with both passes: [`Routed`] is built by [`OriginGuards::check`]
//! alone, [`ExecPass`] by [`ExecGuards::check`] alone. The registry's 91
//! commands keep their own lanes until they migrate (ADR-0143 A1.5); a
//! product test holds the halves to those lanes' answers.
//!
//! Each half reads facts of the cell it runs on: the origin the connection's
//! protocol, binding and subscriptions and the node's loading mark, the
//! owner the namespace it holds. A namespace another client can drop
//! between the two is read again at the owner.

use inf_store::Keyspace;
use inf_wire::{
    CmdFlags, CommandRow, Fan, InSubscriberMode, Origin, Protocol, ResolveError, Resolved, SubId,
    TypedError, WhenUnavailable, resolve,
};

use super::ApplyOrigin;
use crate::exec::{ConnCx, ConnNamespace};

#[cfg(test)]
#[path = "guard_parity_tests.rs"]
mod guard_parity_tests;

/// A fabric frame's program mark is the table's origin (ADR-0115 D2, D3):
/// one vocabulary, read where the table needs it.
impl From<ApplyOrigin> for Origin {
    fn from(origin: ApplyOrigin) -> Origin {
        match origin {
            ApplyOrigin::Client => Origin::Client,
            ApplyOrigin::Program => Origin::Program,
        }
    }
}

/// What the origin's half reads of a connection.
#[derive(Copy, Clone, Debug)]
pub(super) struct ConnState {
    pub(super) proto: Protocol,
    pub(super) ns: ConnNamespace,
    /// The connection holds a channel or a pattern.
    pub(super) subscribed: bool,
}

impl ConnState {
    pub(super) fn of(cx: &ConnCx) -> ConnState {
        let subscribed = !(cx.sub_channels.is_empty() && cx.sub_patterns.is_empty());
        ConnState { proto: cx.proto, ns: cx.ns, subscribed }
    }
}

/// What the origin's half reads of the node.
#[derive(Copy, Clone, Debug)]
pub(super) struct NodeFacts {
    /// The node is loading its data (M2-S15).
    pub(super) loading: bool,
}

/// What the owner's half reads of the namespace a command addresses, at
/// the cell that runs it.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(super) enum OwnerNs {
    /// A numbered database, or no namespace the connection could resolve.
    Unnamed,
    /// A named namespace the owner holds.
    Live,
    /// A named namespace the owner no longer holds.
    Dropped,
}

impl OwnerNs {
    /// The registry is authoritative: a namespace's store materializes on
    /// first use, so its absence proves nothing.
    pub(super) fn at(store: &Keyspace, ns: ConnNamespace) -> OwnerNs {
        match ns {
            ConnNamespace::Named(id) if store.ns_get_by_id(id).is_some() => OwnerNs::Live,
            ConnNamespace::Named(_) => OwnerNs::Dropped,
            ConnNamespace::Default | ConnNamespace::RequiredUnavailable => OwnerNs::Unnamed,
        }
    }
}

/// A half's verdict. A refusal holds no byte of argv: it names the form.
#[derive(Debug)]
pub(super) enum GuardOutcome<Pass> {
    Run(Pass),
    Refuse(TypedError<'static>),
}

/// A form the origin's half passed. It never crosses a hop: an owner
/// receives a decoded op and runs its own half.
#[derive(Debug)]
pub(super) struct Routed {
    resolved: Resolved,
}

impl Routed {
    pub(super) fn fan(&self) -> Fan {
        self.resolved.form().fan
    }

    pub(super) fn resolved(&self) -> &Resolved {
        &self.resolved
    }
}

/// A form both halves passed; its handler takes it by value.
#[derive(Debug)]
pub(super) struct ExecPass {
    resolved: Resolved,
}

impl ExecPass {
    pub(super) fn sub(&self) -> SubId {
        self.resolved.form().sub
    }

    // The not-served answer names its form; a build with the query surface
    // serves every form of the table.
    #[cfg(not(feature = "query"))]
    pub(super) fn resolved(&self) -> &Resolved {
        &self.resolved
    }
}

/// The origin's half: synchronous, allocation-free, no store read.
#[derive(Debug)]
pub(super) struct OriginGuards;

impl OriginGuards {
    /// The order: the loading node, the unavailable namespace, the
    /// RESP2 subscriber. A form's arity is settled before this runs, by
    /// [`resolve`], so a table command answers its arity error while the
    /// node loads (ADR-0143 A1).
    pub(super) fn check(
        resolved: &Resolved,
        conn: &ConnState,
        node: &NodeFacts,
    ) -> GuardOutcome<Routed> {
        let form = resolved.form();
        let unavailable = conn.ns == ConnNamespace::RequiredUnavailable
            && form.unavailable == WhenUnavailable::Refused;
        // Canary: the namespace's check before the loading node's.
        if cfg!(inf_canary_origin_guard_order) && unavailable {
            return GuardOutcome::Refuse(TypedError::Unavailable);
        }
        if node.loading && !form.flags.contains(CmdFlags::LOADING) {
            return GuardOutcome::Refuse(TypedError::Loading);
        }
        if unavailable {
            return GuardOutcome::Refuse(TypedError::Unavailable);
        }
        if conn.proto == Protocol::Resp2
            && conn.subscribed
            && form.subscriber == InSubscriberMode::Refused
        {
            return GuardOutcome::Refuse(TypedError::Subscriber(resolved.name()));
        }
        GuardOutcome::Run(Routed { resolved: *resolved })
    }
}

/// The owner's half, run where the form runs.
#[derive(Debug)]
pub(super) struct ExecGuards;

impl ExecGuards {
    /// A named namespace dropped after the origin's half passed refuses the
    /// leg: no handler runs on a namespace its owner no longer holds.
    pub(super) fn check(resolved: &Resolved, owner: &OwnerNs) -> GuardOutcome<ExecPass> {
        // Canary: the dropped namespace is not read.
        let dropped = *owner == OwnerNs::Dropped && !cfg!(inf_canary_exec_guard_skip);
        if dropped {
            return GuardOutcome::Refuse(TypedError::Dropped);
        }
        GuardOutcome::Run(ExecPass { resolved: *resolved })
    }
}

/// The origin's judgement of a client's table command, in its one order:
/// [`resolve`] (the INTERNAL fence, the form, its arity), then
/// [`OriginGuards::check`].
#[derive(Debug)]
pub(super) enum Admission<'a> {
    /// No client may name the row: the reply of a name no table holds.
    Unknown,
    /// `resolve`'s refusal; no guard ran.
    Unresolved(TypedError<'a>),
    /// The origin's half refused the form.
    Refused(TypedError<'static>),
    Routed(Routed),
}

pub(super) fn admit<'a>(
    row: &'static CommandRow,
    argv: &[&'a [u8]],
    conn: &ConnState,
    node: &NodeFacts,
) -> Admission<'a> {
    // command-predicate-allow: the table lane's entry, a connection's command
    let resolved = match resolve(row, argv, Origin::from(ApplyOrigin::Client)) {
        Ok(resolved) => resolved,
        Err(ResolveError::UnknownCommand) => return Admission::Unknown,
        Err(ResolveError::Refused(refusal)) => return Admission::Unresolved(refusal),
    };
    match OriginGuards::check(&resolved, conn, node) {
        GuardOutcome::Run(routed) => Admission::Routed(routed),
        GuardOutcome::Refuse(refusal) => Admission::Refused(refusal),
    }
}

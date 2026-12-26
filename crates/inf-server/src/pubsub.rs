//! Pub/sub (M1-E5 · S10/S11): subscription state, the Redis frame
//! vocabulary, and the per-cell registries behind fabric fan-out.
//!
//! Architecture (the milestone §3.2 frozen boundary): a channel is owned by
//! `slot(channel)`'s cell; subscriber state lives on the *subscriber's
//! connection cell*; PUBLISH routes to the owner, which fans **one fabric
//! message per subscriber-bearing cell** — never per subscriber. Pattern
//! subscriptions are held per-cell and their index *replicates* to every
//! cell on local 0→1/1→0 transitions, so any owner can target
//! pattern-bearing cells without a global table (L1). The plane drives all
//! of this (`plane.rs` pub/sub section); this module owns the pieces that
//! are plane-agnostic.
//!
//! Two layers:
//! - **Connection-state ops + frames**: SUBSCRIBE/UNSUBSCRIBE mutate the
//!   [`ConnCx`]'s [`Subscriptions`], one bounded set ordered by name
//!   (ADR-0248 D8), and write Redis-exact confirmation frames. Outside a
//!   plane (compat candidate, embedded), PUBLISH/PUBSUB degenerate to the
//!   single-connection view — self-delivery and
//!   own-subscription introspection — which is exactly the observable Redis
//!   behavior for one client on one server, so the oracle diff stays
//!   byte-exact through `execute` alone.
//! - **[`PubSubCell`]**: the per-cell registries — local subscriber lists
//!   and the reserved sets of subscriptions not yet confirmed (ADR-0248 D1),
//!   owner-side per-cell subscriber counts, the replicated pattern index —
//!   with incremental byte accounting (L5). All maps are `BTreeMap` and a
//!   name's connections an ordered set (ADR-0248 D3): iteration order is
//!   deterministic (L7 — no hasher randomness may reach output bytes), and
//!   these paths are not the GET/SET hot path.
//!
//! Recorded decision (vs the milestone sketch "WaitList used by
//! (P)SUBSCRIBE delivery"): delivery appends complete frames directly to
//! the subscriber connection's staged output — no parked futures, no
//! per-message wakeups, no allocation per delivery beyond the output bytes.
//! The `WaitList` stays the blocking-read primitive (BLPOP/XREAD, M3/M5).

use core::marker::PhantomData;
use core::ops::Bound;
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

use inf_wire::{CommandId, Protocol, Refusal, ReplyBuf, RespWriter};

use crate::exec::ConnCx;
use crate::glob::glob_match;
use crate::limits::{LIVE_PAGE_BYTES, LIVE_PAGE_NAMES};
use crate::plane::{Confirming, MessageFrame};

mod members;
mod names;

use members::{Left, Members};

#[cfg(test)]
pub(crate) use members::take_member_reads;
pub use names::Subscriptions;
pub(crate) use names::{Admitted, Standing};
#[cfg(test)]
pub(crate) use names::{SetReads, charge_for_test, lower_bound_for_test};

// ---- subscription kinds --------------------------------------------------------

/// Channel vs pattern subscription (the two Redis registries).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum SubKind {
    Channel,
    Pattern,
}

impl SubKind {
    fn confirm_verb(self) -> &'static [u8] {
        match self {
            SubKind::Channel => b"subscribe",
            SubKind::Pattern => b"psubscribe",
        }
    }

    fn unconfirm_verb(self) -> &'static [u8] {
        match self {
            SubKind::Channel => b"unsubscribe",
            SubKind::Pattern => b"punsubscribe",
        }
    }

    /// One-byte wire tag for the internal `INF.SUBD` delta op.
    pub(crate) fn wire_tag(self) -> &'static [u8] {
        match self {
            SubKind::Channel => b"c",
            SubKind::Pattern => b"p",
        }
    }

    pub(crate) fn from_wire_tag(tag: &[u8]) -> Option<SubKind> {
        match tag {
            b"c" => Some(SubKind::Channel),
            b"p" => Some(SubKind::Pattern),
            _ => None,
        }
    }
}

/// What a subscribe-family command does to its names.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum SubVerb {
    Subscribe,
    Unsubscribe,
}

/// The subscribe family, one row a command.
const SUBSCRIBE_FAMILY: [(CommandId, SubVerb, SubKind); 4] = [
    (CommandId::Subscribe, SubVerb::Subscribe, SubKind::Channel),
    (CommandId::Psubscribe, SubVerb::Subscribe, SubKind::Pattern),
    (CommandId::Unsubscribe, SubVerb::Unsubscribe, SubKind::Channel),
    (CommandId::Punsubscribe, SubVerb::Unsubscribe, SubKind::Pattern),
];

/// A subscribe-family command's row, `None` for any other command.
pub(crate) fn subscribe_family(id: CommandId) -> Option<(SubVerb, SubKind)> {
    let row = SUBSCRIBE_FAMILY.iter().find(|(command, ..)| *command == id);
    row.map(|&(_, verb, kind)| (verb, kind))
}

/// The six public pub/sub commands — the plane defers them all to the pump
/// (registries and delivery are plane state, and subscriber registration
/// must reach the owner cell before the confirmation frame is emitted).
pub(crate) fn is_plane_pubsub(id: CommandId) -> bool {
    matches!(
        id,
        CommandId::Subscribe
            | CommandId::Unsubscribe
            | CommandId::Psubscribe
            | CommandId::Punsubscribe
            | CommandId::Publish
            | CommandId::Pubsub
    )
}

// ---- RESP2 subscriber-mode restriction ------------------------------------------

/// In RESP2, a subscribed connection may only run the subscribe family,
/// PING, QUIT, and RESET (Redis `processCommand`). RESP3 lifts this.
pub(crate) fn subscriber_restricted(cx: &ConnCx) -> bool {
    cx.proto == Protocol::Resp2 && !cx.subscriptions.is_empty()
}

/// RESET is not in the InfinityDB surface yet (it resolves as an unknown
/// command before this check), so the allowed set is the subscribe family,
/// PING, and QUIT.
pub(crate) fn allowed_in_subscriber_mode(id: CommandId) -> bool {
    matches!(
        id,
        CommandId::Subscribe
            | CommandId::Unsubscribe
            | CommandId::Psubscribe
            | CommandId::Punsubscribe
            | CommandId::Ping
            | CommandId::Quit
    )
}

/// Redis 8 subscriber-context rejection, byte-exact (oracle-pinned):
/// container commands report their full name (`pubsub|channels`).
pub(crate) fn restricted_error(
    id: CommandId,
    name: &str,
    sub: Option<&[u8]>,
    w: &mut RespWriter<'_>,
) {
    let container = matches!(
        id,
        CommandId::Pubsub
            | CommandId::Config
            | CommandId::Client
            | CommandId::Object
            | CommandId::Command
    );
    let display = match sub {
        Some(sub) if container => format!(
            "{}|{}",
            name.to_ascii_lowercase(),
            String::from_utf8_lossy(sub).to_ascii_lowercase()
        ),
        _ => name.to_ascii_lowercase(),
    };
    w.error(&format!(
        "ERR Can't execute '{display}': only (P|S)SUBSCRIBE / (P|S)UNSUBSCRIBE / PING / QUIT / \
             RESET are allowed in this context"
    ));
}

/// Subscriber-mode RESP2 PING reply: a 2-element `[pong, <arg|"">]` frame
/// (Redis `pingCommand` under `CLIENT_PUBSUB`).
pub(crate) fn subscriber_ping(arg: Option<&[u8]>, proto: Protocol, out: &mut ReplyBuf) {
    let mut w = RespWriter::new(out, proto);
    w.push_header(2);
    w.bulk(b"pong");
    w.bulk(arg.unwrap_or(b""));
}

// ---- connection-state ops + confirmation frames ---------------------------------

/// Where a connection's subscriptions are held beside its context: what a
/// name is charged for, and how it stands from its command's dispatch.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum HeldOn {
    /// No plane: the context alone, which confirms a name as it gains it.
    ContextAlone,
    /// A node of so many cells: a gained name is reserved until its
    /// command's confirm step (ADR-0248 D1).
    Node { cells: u16 },
}

impl HeldOn {
    fn cells(self) -> u16 {
        match self {
            HeldOn::ContextAlone => 1,
            HeldOn::Node { cells } => cells,
        }
    }

    fn gained_as(self) -> Standing {
        match self {
            HeldOn::ContextAlone => Standing::Confirmed,
            // Canary: its names stand in the lists from their dispatch.
            HeldOn::Node { .. } if cfg!(inf_canary_push_confirm_queued) => Standing::Confirmed,
            HeldOn::Node { .. } => Standing::Reserved,
        }
    }
}

/// The most one confirmation is, in bytes beside its name's: `>3`, the longest
/// verb, a name's length of 8 digits and a count of 20, each line's end with
/// it. What a window of confirmations is reserved by, before any is written
/// (ADR-0249 D2).
pub(crate) const CONFIRMATION_BYTES_MAX: usize = b">3\r\n".len()
    + b"$12\r\npunsubscribe\r\n".len()
    + b"$16777216\r\n\r\n".len()
    + b":-9223372036854775808\r\n".len();

/// One confirmation frame, `[verb, name, count]`, `count` the channels and
/// patterns held after the op; `[verb, nil, count]` where a bare form had
/// nothing to end. At most [`CONFIRMATION_BYTES_MAX`] beside the name.
fn confirmation(
    out: &mut ReplyBuf,
    proto: Protocol,
    verb: &[u8],
    name: Option<&[u8]>,
    count: usize,
) {
    let mut w = RespWriter::new(out, proto);
    w.push_header(3);
    w.bulk(verb);
    match name {
        Some(name) => w.bulk(name),
        None => w.null(),
    }
    w.int(count as i64);
}

/// A SUBSCRIBE's or PSUBSCRIBE's names within the connection's bound, all of
/// them: a command past it is refused whole, before any name changes
/// (ADR-0248 D8).
pub(crate) fn admit_names<'n>(
    names: &'n [&'n [u8]],
    kind: SubKind,
    held_on: HeldOn,
    cx: &ConnCx,
) -> Result<Admitted<'n>, Refusal> {
    // Canary: the check is made name by name, so a refused command's first names stand.
    #[cfg(inf_canary_subs_refusal_partial)]
    let names = {
        let fits = |count: &usize| {
            cx.subscriptions.admits(kind, &names[..*count], held_on.cells()).is_ok()
        };
        let admitted = (1..=names.len()).take_while(fits).count();
        if admitted == 0 { names } else { &names[..admitted] }
    };
    cx.subscriptions.admits(kind, names, held_on.cells())
}

/// Applies a window of admitted names to the connection state and writes one
/// confirmation frame per name: the names new to the connection, a held one
/// confirmed again and moving nothing.
pub(crate) fn gain_names(
    admitted: Admitted<'_>,
    held_on: HeldOn,
    cx: &mut ConnCx,
    out: &mut ReplyBuf,
) -> Vec<Vec<u8>> {
    let kind = admitted.kind();
    let mut added = Vec::with_capacity(admitted.names().len());
    let proto = cx.proto;
    cx.subscriptions.gain(admitted, held_on.gained_as(), |name, new, count| {
        confirmation(out, proto, kind.confirm_verb(), Some(name), count);
        if new {
            added.push(name.to_vec());
        }
    });
    cx.publish_client_state();
    added
}

/// SUBSCRIBE or PSUBSCRIBE whole, in one step: the names it gained.
pub(crate) fn apply_subscribe(
    names: &[&[u8]],
    kind: SubKind,
    held_on: HeldOn,
    cx: &mut ConnCx,
    out: &mut ReplyBuf,
) -> Result<Vec<Vec<u8>>, Refusal> {
    let admitted = admit_names(names, kind, held_on, cx)?;
    Ok(gain_names(admitted, held_on, cx, out))
}

/// The subscriptions one step of an unsubscription ends.
#[derive(Copy, Clone, Debug)]
pub(crate) enum Ends<'a> {
    /// The command's names, each confirmed, held or not.
    Named(&'a [&'a [u8]]),
    /// The bare form's next ones, in the order of the names' bytes (ADR-0248
    /// D10; Redis iterates a dict here, whose order differs between two
    /// servers), this many at most. With none held, Redis emits a single
    /// `[verb, nil, count]` frame.
    First(usize),
}

impl<'a> Ends<'a> {
    /// What the command's `names` end in one step: every held name of the
    /// kind where it gives none.
    pub(crate) fn whole(names: &'a [&'a [u8]]) -> Ends<'a> {
        if names.is_empty() { Ends::First(usize::MAX) } else { Ends::Named(names) }
    }
}

/// Applies one step of UNSUBSCRIBE/PUNSUBSCRIBE: the names it ended.
pub(crate) fn apply_unsubscribe(
    ends: Ends<'_>,
    kind: SubKind,
    cx: &mut ConnCx,
    out: &mut ReplyBuf,
) -> Vec<Vec<u8>> {
    let (proto, verb) = (cx.proto, kind.unconfirm_verb());
    let subscriptions = &mut cx.subscriptions;
    let mut ended = Vec::with_capacity(match ends {
        Ends::Named(names) => names.len(),
        Ends::First(count) => count.min(subscriptions.names(kind).len()),
    });
    match ends {
        Ends::Named(names) => {
            for &name in names {
                ended.extend(subscriptions.end(kind, name));
                confirmation(out, proto, verb, Some(name), subscriptions.len());
            }
        }
        Ends::First(count) => {
            subscriptions.end_first(&[kind], count, |_, name, left| {
                confirmation(out, proto, verb, Some(&name), left);
                ended.push(name);
            });
            if ended.is_empty() {
                confirmation(out, proto, verb, None, subscriptions.len());
            }
        }
    }
    subscriptions.assert_account();
    cx.publish_client_state();
    ended
}

// ---- message frames --------------------------------------------------------------

/// The subscription a message reaches its receiver by.
#[derive(Copy, Clone, Debug)]
pub(crate) enum Matched<'p> {
    Channel,
    Pattern(&'p [u8]),
}

/// One delivery frame, a push in RESP3: `[message, channel, payload]`, or
/// `[pmessage, pattern, channel, payload]`. The frame it fills is opened for
/// a delivery target alone (ADR-0248 D1).
pub(crate) fn write_message(
    frame: MessageFrame<'_>,
    matched: Matched<'_>,
    channel: &[u8],
    payload: &[u8],
) {
    message(frame.writer(), matched, channel, payload);
}

fn message(mut w: RespWriter<'_>, matched: Matched<'_>, channel: &[u8], payload: &[u8]) {
    match matched {
        Matched::Channel => {
            w.push_header(3);
            w.bulk(b"message");
        }
        Matched::Pattern(pattern) => {
            w.push_header(4);
            w.bulk(b"pmessage");
            w.bulk(pattern);
        }
    }
    w.bulk(channel);
    w.bulk(payload);
}

// ---- exec-layer fallbacks (no plane: compat candidate, embedded) -----------------

/// The connection's names of `kind`, in order.
fn held(cx: &ConnCx, kind: SubKind) -> impl Iterator<Item = &[u8]> {
    let names = cx.subscriptions.names(kind);
    names.first(names.len()).map(|(name, _)| name)
}

/// PUBLISH without a plane: the only reachable subscriber is the publishing
/// connection itself (RESP3 — RESP2 subscribers cannot PUBLISH). The
/// receiver-count reply precedes the push frames, and channel delivery
/// precedes pattern delivery — the Redis order, oracle-pinned (Redis
/// delivers to the publishing client after its command reply).
pub(crate) fn publish_fallback(
    channel: &[u8],
    payload: &[u8],
    cx: &mut ConnCx,
    out: &mut ReplyBuf,
) {
    let on_channel = cx.subscriptions.names(SubKind::Channel).holds(channel);
    let patterns: Vec<&[u8]> =
        held(cx, SubKind::Pattern).filter(|pattern| glob_match(pattern, channel, false)).collect();
    let receivers = i64::from(on_channel) + patterns.len() as i64;
    RespWriter::new(out, cx.proto).int(receivers);
    if on_channel {
        message(RespWriter::new(out, cx.proto), Matched::Channel, channel, payload);
    }
    for pattern in patterns {
        let matched = Matched::Pattern(pattern);
        message(RespWriter::new(out, cx.proto), matched, channel, payload);
    }
}

/// PUBSUB without a plane: the single-connection view (CHANNELS = own
/// channels, NUMSUB = 0/1, NUMPAT = own pattern count) — byte-equal to a
/// one-client Redis. The plane path answers from the cell registries.
pub(crate) fn pubsub_fallback(args: &[&[u8]], cx: &mut ConnCx, out: &mut ReplyBuf) {
    let mut w = RespWriter::new(out, cx.proto);
    // The registry arity (-2) guarantees a subcommand; a guard, not `args[0]`.
    let Some(&sub) = args.first() else {
        return w.error("ERR wrong number of arguments for 'pubsub' command");
    };
    if sub.eq_ignore_ascii_case(b"CHANNELS") && args.len() <= 2 {
        let pattern = args.get(1).copied();
        let hits: Vec<&[u8]> = held(cx, SubKind::Channel)
            .filter(|c| pattern.is_none_or(|p| glob_match(p, c, false)))
            .collect();
        w.array_header(hits.len());
        for c in hits {
            w.bulk(c);
        }
    } else if sub.eq_ignore_ascii_case(b"NUMSUB") {
        w.array_header((args.len() - 1) * 2);
        for name in &args[1..] {
            w.bulk(name);
            w.int(i64::from(cx.subscriptions.names(SubKind::Channel).holds(name)));
        }
    } else if sub.eq_ignore_ascii_case(b"NUMPAT") && args.len() == 1 {
        w.int(cx.subscriptions.names(SubKind::Pattern).len() as i64);
    } else {
        pubsub_subcommand_error(sub, &mut w);
    }
}

/// Redis 8 PUBSUB unknown-subcommand format (oracle-pinned).
pub(crate) fn pubsub_subcommand_error(sub: &[u8], w: &mut RespWriter<'_>) {
    w.error(&format!(
        "ERR Unknown PUBSUB subcommand or wrong number of arguments for '{}'",
        String::from_utf8_lossy(sub)
    ));
}

// ---- per-cell registries (plane state) --------------------------------------------

/// Estimated heap cost of one routing-index entry beyond its key bytes and
/// its count a cell. The pub/sub attribution is an *estimate*, maintained
/// incrementally at mutation sites and never recomputed by walking the maps
/// on the MAINTAIN path; its constants are a counting allocator's readings,
/// and the lists and the index together are within 10 % (ADR-0248 D12).
const ENTRY_OVERHEAD: usize = 112;
/// The same for a delivery list's entry, which carries its number and its
/// first connection, and for a reserved set's, which becomes one.
const LIST_ENTRY_OVERHEAD: usize = 122;
/// The same for each further connection of an entry.
const MEMBER_OVERHEAD: usize = 16;

/// A subscription between its dispatch and its confirm step (ADR-0248 D1):
/// its connection is in the reserved set of every name it adds and a
/// delivery target of none. [`PubSubCell::reserve`] makes it and
/// [`PubSubCell::commit`], the delivery lists' one adder, spends it.
#[derive(Debug)]
#[must_use = "a reservation is committed at its command's confirm step"]
pub(crate) struct Reservation<K> {
    kind: SubKind,
    conn: K,
    names: Vec<ReservedName>,
}

#[derive(Debug)]
struct ReservedName {
    name: Vec<u8>,
    /// The cell bore the name for no other connection: its 0→1.
    first: bool,
}

impl<K: Copy> Reservation<K> {
    pub(crate) fn kind(&self) -> SubKind {
        self.kind
    }

    /// The connection the names are reserved for, which its confirm step
    /// writes to.
    pub(crate) fn conn(&self) -> K {
        self.conn
    }

    /// The names reserved, each once.
    pub(crate) fn names(&self) -> impl Iterator<Item = &[u8]> {
        self.names.iter().map(|reserved| &reserved.name[..])
    }

    /// The names this reservation took 0→1 on its cell, whose deltas are
    /// acknowledged before it commits.
    pub(crate) fn transitions(&self) -> impl Iterator<Item = &[u8]> {
        self.names.iter().filter(|reserved| reserved.first).map(|reserved| &reserved.name[..])
    }
}

/// A connection the delivery lists hold for one name: what a push is
/// written for (ADR-0248 D1). Its fields are this file's, so only the lists'
/// walk makes one, one a registration. `'w` is the walk's one call of its
/// closure, so a target is spent inside it and none outlives a suspension.
#[derive(Debug)]
pub(crate) struct PushTarget<'w, K> {
    conn: K,
    walk: PhantomData<&'w ()>,
}

impl<K: Copy> PushTarget<'_, K> {
    /// The connection the push is for.
    pub(crate) fn conn(&self) -> K {
        self.conn
    }
}

/// One cell's pub/sub registries, generic over the plane's connection key.
///
/// - `channel_names` / `pattern_names`: this cell's local subscribers (the
///   subscriber-side state): each name's delivery list and reserved set.
/// - `owned`: which cells bear each channel this cell owns, as their deltas
///   say (PUBLISH fan-out targeting): a set of cells, no count of
///   subscribers.
/// - `patterns`: the replicated pattern index — every cell holds every live
///   pattern's per-cell counts, so any owner targets pattern-bearing cells
///   locally. Pattern transitions are rare; PUBLISH is the hot direction.
#[derive(Debug)]
pub(crate) struct PubSubCell<K: Copy + Ord> {
    cells: usize,
    channel_names: LocalNames<K>,
    pattern_names: LocalNames<K>,
    owned: BTreeMap<Vec<u8>, Vec<u32>>,
    patterns: BTreeMap<Vec<u8>, Vec<u32>>,
    bytes: usize,
    meter: ListMeter,
}

/// A test's meter of what a count and a fall read of the delivery lists; nothing in any other
/// build.
#[derive(Debug, Default)]
struct ListMeter {
    #[cfg(test)]
    lookups: core::cell::Cell<usize>,
    #[cfg(test)]
    members: core::cell::Cell<usize>,
    /// Entries of the routing index a gauge walked.
    #[cfg(test)]
    index_entries: core::cell::Cell<usize>,
    /// The pages read, and the most any of them visited.
    #[cfg(test)]
    paged: core::cell::Cell<(usize, PageRun)>,
    /// What the count under way began at, and the most any count read.
    #[cfg(test)]
    began: core::cell::Cell<(usize, usize)>,
    #[cfg(test)]
    most: core::cell::Cell<CountReads>,
}

/// What one count read, or the most any of them did: lists looked up, members of them, and bytes
/// of the names past its first.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct CountReads {
    pub(crate) lookups: usize,
    pub(crate) members: usize,
    pub(crate) name_bytes: usize,
}

impl ListMeter {
    /// One list looked up by its name.
    fn lookup(&self) {
        #[cfg(test)]
        self.lookups.set(self.lookups.get() + 1);
    }

    /// `passed` members of a list read.
    fn members(&self, passed: usize) {
        #[cfg(test)]
        self.members.set(self.members.get() + passed);
        #[cfg(not(test))]
        let _ = passed;
    }

    /// One entry of the routing index read by a walk of it.
    fn index_entry(&self) {
        #[cfg(test)]
        self.index_entries.set(self.index_entries.get() + 1);
    }

    /// A page ends, `run` visited.
    fn page(&self, run: PageRun) {
        #[cfg(test)]
        {
            let (pages, most) = self.paged.get();
            let names = most.names.max(run.names);
            self.paged.set((pages + 1, PageRun { names, bytes: most.bytes.max(run.bytes) }));
        }
        #[cfg(not(test))]
        let _ = run;
    }

    /// `walk`'s answer, what it reads left out of the meter.
    #[cfg(debug_assertions)]
    fn unmetered<T>(&self, walk: impl FnOnce() -> T) -> T {
        #[cfg(test)]
        let members = self.members.get();
        let answer = walk();
        #[cfg(test)]
        self.members.set(members);
        answer
    }

    /// A count begins.
    fn begin(&self) {
        #[cfg(test)]
        self.began.set((self.lookups.get(), self.members.get()));
    }

    /// The count of `names` ends.
    fn end(&self, names: &[&[u8]]) {
        #[cfg(test)]
        {
            let (began, most) = (self.began.get(), self.most.get());
            let name_bytes = names.iter().skip(1).map(|name| name.len()).sum();
            self.most.set(CountReads {
                lookups: most.lookups.max(self.lookups.get() - began.0),
                members: most.members.max(self.members.get() - began.1),
                name_bytes: most.name_bytes.max(name_bytes),
            });
        }
        #[cfg(not(test))]
        let _ = names;
    }
}

/// What a page's walk has visited: its names, and their bytes past its first name's.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub(crate) struct PageRun {
    pub(crate) names: usize,
    pub(crate) bytes: usize,
}

impl PageRun {
    /// Visits `name` too, if the page has room for it: its first name always.
    fn takes(&mut self, name: &[u8]) -> bool {
        let bytes = if self.names == 0 { 0 } else { self.bytes + name.len() };
        let full = self.names == LIVE_PAGE_NAMES || bytes > LIVE_PAGE_BYTES;
        // Canary: a page visits every name.
        if full && !cfg!(inf_canary_live_page_whole) {
            return false;
        }
        *self = PageRun { names: self.names + 1, bytes };
        true
    }
}

/// What a list asks: the live names of a kind, of `CHANNELS`' pattern those it matches.
#[derive(Copy, Clone, Debug)]
pub(crate) struct Listing<'a> {
    pub(crate) kind: SubKind,
    pub(crate) pattern: Option<&'a [u8]>,
}

/// One page of a cell's live names, strictly ascending (ADR-0248 D14).
#[derive(Debug, Default)]
pub(crate) struct LivePage<'a> {
    pub(crate) names: Vec<&'a [u8]>,
    /// The last name visited, which the next page goes on after; `None` where the walk ended.
    pub(crate) stopped_at: Option<&'a [u8]>,
}

/// Whether a `PUBLISH` run now would count a connection: its slot's column
/// ([`Delivery::counted`](crate::plane::Delivery)), as its step or its permit
/// read it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Side {
    Counted,
    Uncounted,
}

/// A name's delivery list: its connections in the order of their keys, and
/// how many of them no `PUBLISH` counts (ADR-0248 D4). The number follows the
/// members' slots: a member joins and leaves on its slot's side, and the one
/// step that ends its count moves it across.
#[derive(Debug)]
struct NameList<K> {
    conns: Members<K>,
    uncounted: u32,
}

impl<K: Copy + Ord> NameList<K> {
    /// A list of its first member.
    fn of(conn: K, side: Side) -> NameList<K> {
        let uncounted = match side {
            Side::Counted => 0,
            Side::Uncounted => 1,
        };
        NameList { conns: Members::of(conn), uncounted }
    }

    fn join(&mut self, conn: K, side: Side) {
        let entered = self.conns.join(conn);
        debug_assert!(entered, "caller dedups via ConnCx state");
        match side {
            Side::Uncounted if entered => self.uncount(),
            Side::Uncounted | Side::Counted => {}
        }
    }

    /// Takes `conn` out, and out of the number where it stood uncounted. A
    /// number already at 0 stays there, a drift
    /// [`PubSubCell::drifted_lists`] reads.
    fn leave(&mut self, conn: K, side: Side) -> Left {
        let left = self.conns.leave(conn);
        // Canary: a member leaves as a counted one, whatever its slot.
        if left != Left::Stranger
            && side == Side::Uncounted
            && !cfg!(inf_canary_numsub_leave_ignores_side)
            && let Some(uncounted) = self.uncounted.checked_sub(1)
        {
            self.uncounted = uncounted;
        }
        left
    }

    /// The members a `PUBLISH` counts, `None` where the number is past them: a drift, and no
    /// count.
    fn receivers(&self) -> Option<u32> {
        u32::try_from(self.conns.len()).ok()?.checked_sub(self.uncounted)
    }

    /// One more member that no `PUBLISH` counts.
    fn uncount(&mut self) {
        // Its members bound it, below 2^24 connections of a cell.
        self.uncounted += 1;
    }
}

/// One kind's names on this cell, each with its connections in the order of
/// their keys: the delivery lists, and the reserved sets of the
/// subscriptions not yet confirmed. A name with no connection has no entry.
#[derive(Debug)]
struct LocalNames<K> {
    receiving: BTreeMap<Vec<u8>, NameList<K>>,
    reserved: BTreeMap<Vec<u8>, Members<K>>,
}

impl<K> LocalNames<K> {
    fn new() -> LocalNames<K> {
        LocalNames { receiving: BTreeMap::new(), reserved: BTreeMap::new() }
    }

    /// The one emptiness a transition is judged by (ADR-0248 D1): whether
    /// the cell bears `name` in its delivery list or its reserved set, so no
    /// 1→0 ships while a reservation's 0→1 stands.
    fn bears(&self, name: &[u8]) -> bool {
        self.receiving.contains_key(name) || self.reserved.contains_key(name)
    }
}

#[cfg(inf_canary_live_counts_reserved)]
impl<K> LocalNames<K> {
    /// The canary's walk: the names of `listed`, and the reserved ones as live.
    fn with_reserved<'a>(
        &'a self,
        listed: Vec<(&'a [u8], Option<u32>)>,
        after: Bound<&[u8]>,
    ) -> impl Iterator<Item = (&'a [u8], Option<u32>)> {
        let mut names: BTreeMap<&[u8], Option<u32>> = listed.into_iter().collect();
        let reserved = self.reserved.range::<[u8], _>((after, Bound::Unbounded));
        names.extend(reserved.map(|(name, _)| (&name[..], Some(1))));
        names.into_iter()
    }
}

/// Adds a connection to `name`'s entry: `first` makes it where the name has
/// none, else `join` enters it. The bytes billed.
fn enter<L>(
    names: &mut BTreeMap<Vec<u8>, L>,
    name: &[u8],
    first: impl FnOnce() -> L,
    join: impl FnOnce(&mut L),
) -> usize {
    match names.entry(name.to_vec()) {
        Entry::Vacant(entry) => {
            entry.insert(first());
            name.len() + LIST_ENTRY_OVERHEAD
        }
        Entry::Occupied(mut entry) => {
            join(entry.get_mut());
            MEMBER_OVERHEAD
        }
    }
}

/// Takes a connection out of `name`'s entry, the last one with the entry:
/// the bytes freed, `None` where it was no member.
fn withdraw<L>(
    names: &mut BTreeMap<Vec<u8>, L>,
    name: &[u8],
    leave: impl FnOnce(&mut L) -> Left,
) -> Option<usize> {
    match leave(names.get_mut(name)?) {
        Left::Stranger => None,
        Left::Others => Some(MEMBER_OVERHEAD),
        Left::Nobody => {
            names.remove(name);
            Some(name.len() + LIST_ENTRY_OVERHEAD)
        }
    }
}

impl<K: Copy + Ord> PubSubCell<K> {
    pub(crate) fn new(cells: u16) -> PubSubCell<K> {
        PubSubCell {
            cells: usize::from(cells.max(1)),
            channel_names: LocalNames::new(),
            pattern_names: LocalNames::new(),
            owned: BTreeMap::new(),
            patterns: BTreeMap::new(),
            bytes: 0,
            meter: ListMeter::default(),
        }
    }

    fn names_mut(&mut self, kind: SubKind) -> &mut LocalNames<K> {
        match kind {
            SubKind::Channel => &mut self.channel_names,
            SubKind::Pattern => &mut self.pattern_names,
        }
    }

    /// Reserves `names`, new to `conn`, at their subscription's dispatch:
    /// the connection joins each name's reserved set and is a delivery
    /// target of none until [`commit`](Self::commit).
    pub(crate) fn reserve(
        &mut self,
        kind: SubKind,
        names: Vec<Vec<u8>>,
        conn: K,
    ) -> Reservation<K> {
        let local = self.names_mut(kind);
        let mut billed = 0;
        let reserve = |name: Vec<u8>| {
            let first = !local.bears(&name);
            // Canary: a delivery target from its dispatch.
            #[cfg(inf_canary_push_confirm_queued)]
            let entered = enter(
                &mut local.receiving,
                &name,
                || NameList::of(conn, Side::Counted),
                |list| list.join(conn, Side::Counted),
            );
            #[cfg(not(inf_canary_push_confirm_queued))]
            let entered = enter(
                &mut local.reserved,
                &name,
                || Members::of(conn),
                |conns| {
                    let entered = conns.join(conn);
                    debug_assert!(entered, "caller dedups via ConnCx state");
                },
            );
            billed += entered;
            ReservedName { name, first }
        };
        let names = names.into_iter().map(reserve).collect();
        self.bytes += billed;
        Reservation { kind, conn, names }
    }

    /// The delivery lists' one adder, at the subscription's confirm step:
    /// every reserved name moves from its reserved set to its list. Only the
    /// confirm step has a permit, which says whether a `PUBLISH` counts the
    /// connection, and it writes the confirmation.
    pub(crate) fn commit(&mut self, reservation: Reservation<K>, permit: &Confirming<'_>) {
        // Canary: every member joins counted, whatever its slot.
        let side =
            if cfg!(inf_canary_numsub_commit_ignores_slot) { Side::Counted } else { permit.side() };
        let Reservation { kind, conn, names } = reservation;
        // Canary: the lists hold the names since their dispatch.
        let names = if cfg!(inf_canary_push_confirm_queued) { Vec::new() } else { names };
        for ReservedName { name, first: _ } in names {
            let local = self.names_mut(kind);
            let freed = withdraw(&mut local.reserved, &name, |conns| conns.leave(conn));
            let billed = enter(
                &mut local.receiving,
                &name,
                || NameList::of(conn, side),
                |list| list.join(conn, side),
            );
            debug_assert!(freed.is_some(), "a reservation stands until its commit");
            self.bytes = self.bytes.saturating_sub(freed.unwrap_or(0)) + billed;
        }
    }

    /// Ends a reservation whose connection left ahead of its confirm step.
    /// It is in no list yet, so no side of one moves. Returns the names that
    /// went 1→0 on this cell.
    pub(crate) fn abandon(&mut self, reservation: Reservation<K>) -> Vec<Vec<u8>> {
        let Reservation { kind, conn, names } = reservation;
        let names = names.into_iter().map(|reserved| reserved.name);
        names.filter(|name| self.release(kind, name, conn, Side::Uncounted)).collect()
    }

    /// Takes a confirmed subscription out of `name`'s list, in the confirm
    /// step that writes its `unsubscribe`, on the side its permit read from
    /// the slot. Returns true on this cell's 1→0 transition for `name`.
    pub(crate) fn leave(
        &mut self,
        kind: SubKind,
        name: &[u8],
        conn: K,
        permit: &Confirming<'_>,
    ) -> bool {
        let local = self.names_mut(kind);
        let left = withdraw(&mut local.receiving, name, |list| list.leave(conn, permit.side()));
        let Some(freed) = left else { return false };
        // Canary: a 1→0 whatever still bears the name.
        let emptied = cfg!(inf_canary_push_leave_always_empties) || !local.bears(name);
        self.bytes = self.bytes.saturating_sub(freed);
        emptied
    }

    /// The close path's removal: a confirmed subscription, on its slot's
    /// side, or a reserved one. Returns true on this cell's 1→0 transition
    /// for `name`.
    pub(crate) fn release(&mut self, kind: SubKind, name: &[u8], conn: K, side: Side) -> bool {
        let local = self.names_mut(kind);
        let received = withdraw(&mut local.receiving, name, |list| list.leave(conn, side));
        let reserved = withdraw(&mut local.reserved, name, |conns| conns.leave(conn));
        let emptied = (received.is_some() || reserved.is_some()) && !local.bears(name);
        let freed = received.unwrap_or(0) + reserved.unwrap_or(0);
        self.bytes = self.bytes.saturating_sub(freed);
        emptied
    }

    /// The step that ends `conn`'s count as a receiver: one more uncounted
    /// member in the list of each of `names`, its confirmed subscriptions of
    /// `kind`.
    pub(crate) fn uncount<'n>(
        &mut self,
        kind: SubKind,
        names: impl Iterator<Item = &'n [u8]>,
        conn: K,
    ) {
        let local = match kind {
            SubKind::Channel => &mut self.channel_names,
            SubKind::Pattern => &mut self.pattern_names,
        };
        for name in names {
            // Canary: each lookup of the pass is made 64 times.
            if cfg!(inf_canary_numsub_uncount_repeats) {
                for _ in 1..64 {
                    self.meter.lookup();
                    core::hint::black_box(local.receiving.get(core::hint::black_box(name)));
                }
            }
            self.meter.lookup();
            let Some(list) = local.receiving.get_mut(name) else { continue };
            debug_assert!(list.conns.holds(conn), "a held name's list holds its connection");
            // Canary: the list is scanned for its connection too.
            if cfg!(inf_canary_numsub_uncount_scans) {
                self.meter.members(list.conns.len());
                core::hint::black_box(list.conns.count(|held| held == conn));
            }
            list.uncount();
        }
    }

    /// The delivery lists whose number is not their members' that `counted`
    /// answers false for, read whole.
    pub(crate) fn drifted_lists(&self, mut counted: impl FnMut(K) -> bool) -> usize {
        let lists = [&self.channel_names.receiving, &self.pattern_names.receiving];
        let mut drifted = |list: &NameList<K>| {
            let uncounted = list.conns.count(|conn| !counted(conn));
            usize::try_from(list.uncounted) != Ok(uncounted)
        };
        lists.into_iter().flat_map(BTreeMap::values).filter(|list| drifted(list)).count()
    }

    /// The members of every delivery list that `stands` answers true for, and
    /// those of every reserved set.
    pub(crate) fn members(&self, mut stands: impl FnMut(K) -> bool) -> (usize, usize) {
        let kinds = [&self.channel_names, &self.pattern_names];
        let mut standing = |conns: &Members<K>| conns.count(&mut stands);
        let received = kinds.iter().flat_map(|names| names.receiving.values());
        let received = received.map(|list| standing(&list.conns)).sum();
        let reserved = kinds.iter().flat_map(|names| names.reserved.values());
        (received, reserved.map(standing).sum())
    }

    /// `channel`'s delivery list: its members, and its number.
    pub(crate) fn list(&self, channel: &[u8]) -> (usize, u32) {
        let list = self.channel_names.receiving.get(channel);
        list.map_or((0, 0), |list| (list.conns.len(), list.uncounted))
    }

    /// Whether `name`'s delivery list, and whether its reserved set, holds
    /// `conn`.
    pub(crate) fn holds(&self, kind: SubKind, name: &[u8], conn: K) -> (bool, bool) {
        let local = match kind {
            SubKind::Channel => &self.channel_names,
            SubKind::Pattern => &self.pattern_names,
        };
        let received = local.receiving.get(name).is_some_and(|list| list.conns.holds(conn));
        let reserved = local.reserved.get(name).is_some_and(|conns| conns.holds(conn));
        (received, reserved)
    }

    /// Whether a fan for `channel` meets a subscription not yet confirmed,
    /// to the channel or to a pattern matching it: the publish is ordered
    /// before it (ADR-0248 D1).
    pub(crate) fn meets_reserved(&self, channel: &[u8]) -> bool {
        let (channels, patterns) = (&self.channel_names.reserved, &self.pattern_names.reserved);
        (!channels.is_empty() && channels.contains_key(channel))
            || (!patterns.is_empty() && patterns.keys().any(|pat| glob_match(pat, channel, false)))
    }

    /// The names with a reserved entry, of both kinds.
    pub(crate) fn reserved_names(&self) -> usize {
        self.channel_names.reserved.len() + self.pattern_names.reserved.len()
    }

    /// Every delivery target of a publish to `channel`: the channel's
    /// connections, then those of each matching pattern, the patterns in the
    /// order of their bytes and the connections in that of their keys, so
    /// delivery order is deterministic (L7). A target lives for its one call
    /// of `deliver`.
    pub(crate) fn each_target(
        &self,
        channel: &[u8],
        mut deliver: impl FnMut(PushTarget<'_, K>, Matched<'_>),
    ) {
        let target = |conn| PushTarget { conn, walk: PhantomData };
        if let Some(list) = self.channel_names.receiving.get(channel) {
            list.conns.each(|conn| deliver(target(conn), Matched::Channel));
        }
        for (pattern, list) in &self.pattern_names.receiving {
            if glob_match(pattern, channel, false) {
                list.conns.each(|conn| deliver(target(conn), Matched::Pattern(pattern)));
            }
        }
    }

    /// Applies an `INF.SUBD` count delta from `cell` (or a local
    /// transition when this cell is the owner / for its own pattern slot).
    pub(crate) fn apply_delta(&mut self, kind: SubKind, name: &[u8], cell: u16, delta: i32) {
        let cells = self.cells;
        // Canary: a channel's 1→0 leaves the cell bearing no channel.
        #[cfg(inf_canary_push_unsub_drops_cell)]
        if kind == SubKind::Channel && delta < 0 {
            self.owned.values_mut().for_each(|counts| counts[usize::from(cell)] = 0);
        }
        let map = match kind {
            SubKind::Channel => &mut self.owned,
            SubKind::Pattern => &mut self.patterns,
        };
        let mut added_entry = false;
        let counts = map.entry(name.to_vec()).or_insert_with(|| {
            added_entry = true;
            vec![0u32; cells]
        });
        if added_entry {
            self.bytes += name.len() + ENTRY_OVERHEAD + 4 * cells;
        }
        let slot = counts
            .get_mut(usize::from(cell))
            .expect("subscription delta names a cell inside the mesh");
        *slot = slot.saturating_add_signed(delta);
        if counts.iter().all(|&c| c == 0) {
            map.remove(name);
            self.bytes = self.bytes.saturating_sub(name.len() + ENTRY_OVERHEAD + 4 * cells);
        }
    }

    /// PUBLISH fan-out targets at the owner: cells (excluding `this_cell`)
    /// with channel subscribers or a pattern matching `channel`.
    pub(crate) fn fan_targets(&self, channel: &[u8], this_cell: u16) -> Vec<u16> {
        let mut bearing = vec![false; self.cells];
        if let Some(counts) = self.owned.get(channel) {
            for (cell, &count) in counts.iter().enumerate() {
                bearing[cell] |= count > 0;
            }
        }
        for (pattern, counts) in &self.patterns {
            if glob_match(pattern, channel, false) {
                for (cell, &count) in counts.iter().enumerate() {
                    bearing[cell] |= count > 0;
                }
            }
        }
        bearing
            .iter()
            .enumerate()
            .filter(|&(cell, &b)| b && cell != usize::from(this_cell))
            .map(|(cell, _)| cell as u16)
            .collect()
    }

    /// How many of this cell's connections a `PUBLISH` to `channel` counts for the channel
    /// (ADR-0248 D4), `None` where the list's number is past its members.
    pub(crate) fn receivers(&self, channel: &[u8]) -> Option<u32> {
        self.meter.lookup();
        self.channel_names.receiving.get(channel).map_or(Some(0), NameList::receivers)
    }

    /// The same, read off the members' slots: the one walk of a list's connections, each of them
    /// metered.
    #[cfg(any(debug_assertions, inf_canary_numsub_walks_slots))]
    pub(crate) fn receivers_walked(
        &self,
        channel: &[u8],
        mut counted: impl FnMut(K) -> bool,
    ) -> u32 {
        let Some(list) = self.channel_names.receiving.get(channel) else { return 0 };
        self.meter.members(list.conns.len());
        list.conns.count(&mut counted) as u32
    }

    /// Whether the walk's count is `count`, a debug build's recompute: the one unmetered walk, and
    /// it answers no count.
    #[cfg(debug_assertions)]
    pub(crate) fn recounts_to(
        &self,
        channel: &[u8],
        count: u32,
        counted: impl FnMut(K) -> bool,
    ) -> bool {
        self.meter.unmetered(|| self.receivers_walked(channel, counted) == count)
    }

    /// A count of names begins: what a test's meter reads of it.
    pub(crate) fn count_begins(&self) {
        self.meter.begin();
    }

    /// The count of `names` ends.
    pub(crate) fn count_ends(&self, names: &[&[u8]]) {
        self.meter.end(names);
    }

    /// Whether `channel`'s delivery list holds `conn`.
    pub(crate) fn receives(&self, channel: &[u8], conn: K) -> bool {
        let list = self.channel_names.receiving.get(channel);
        // Canary: any connection is in a list that has a member.
        list.is_some_and(|list| cfg!(inf_canary_numsub_own_any_list) || list.conns.holds(conn))
    }

    /// What the counts and the falls have read of the delivery lists: lists looked up, and
    /// members of them.
    #[cfg(test)]
    pub(crate) fn list_reads_for_test(&self) -> (usize, usize) {
        (self.meter.lookups.get(), self.meter.members.get())
    }

    /// The entries of the routing index walks have read.
    #[cfg(test)]
    pub(crate) fn index_reads_for_test(&self) -> usize {
        self.meter.index_entries.get()
    }

    /// The pages of live names read here, and the most any of them visited.
    #[cfg(test)]
    pub(crate) fn paged_for_test(&self) -> (usize, PageRun) {
        self.meter.paged.get()
    }

    /// The most any count has read of the delivery lists.
    #[cfg(test)]
    pub(crate) fn most_read_for_test(&self) -> CountReads {
        self.meter.most.get()
    }

    /// Puts the list's number past its members, as no transition does.
    #[cfg(test)]
    pub(crate) fn overcount_for_test(&mut self, channel: &[u8]) {
        if let Some(list) = self.channel_names.receiving.get_mut(channel) {
            list.uncounted = u32::MAX;
        }
    }

    /// The canary's count: the cells the owner's structure holds bearing `channel`, 0 on every
    /// other cell.
    #[cfg(inf_canary_numsub_owner_flags)]
    pub(crate) fn owner_flags(&self, channel: &[u8]) -> u32 {
        self.owned.get(channel).map_or(0, |counts| counts.iter().sum())
    }

    /// The canary's count: the connections `channel` is reserved for.
    #[cfg(inf_canary_numsub_counts_reserved)]
    pub(crate) fn reserved_for(&self, channel: &[u8]) -> u32 {
        let reserved = self.channel_names.reserved.get(channel);
        reserved.map_or(0, |conns| u32::try_from(conns.len()).unwrap_or(u32::MAX))
    }

    /// The names `listing` asks that a connection of this cell receives, a page of them from the
    /// one after `from` on (ADR-0248 D14): a name is live by the number `NUMSUB` sums, never by
    /// the routing index. `own` is the asker, where its own `PUBLISH` alone counts it: the names it
    /// receives are live too, as [`receives`](Self::receives) says. The page is one step's work
    /// and goes on by name, so a change of the set before the next one neither repeats nor passes
    /// a name that stands. `None` where a list's number is past its members, as
    /// [`receivers`](Self::receivers).
    pub(crate) fn live_page<'a>(
        &'a self,
        listing: Listing<'_>,
        from: Option<&[u8]>,
        own: Option<K>,
    ) -> Option<LivePage<'a>> {
        let kind = listing.kind;
        let local = match kind {
            SubKind::Channel => &self.channel_names,
            SubKind::Pattern => &self.pattern_names,
        };
        // Canary: a page goes on from its name.
        let after = if cfg!(inf_canary_live_resume_inclusive) {
            from.map_or(Bound::Unbounded, Bound::Included)
        } else {
            from.map_or(Bound::Unbounded, Bound::Excluded)
        };
        let lists = local.receiving.range::<[u8], _>((after, Bound::Unbounded));
        let counts = lists.map(|(name, list)| {
            let own = own.is_some_and(|conn| list.conns.holds(conn));
            (&name[..], list.receivers().map(|count| count + u32::from(own)))
        });
        // Canary: the names the routing index holds, as their deltas say.
        #[cfg(inf_canary_live_reads_index)]
        let counts = self.indexed_after(kind, after);
        // Canary: a reserved name is live.
        #[cfg(inf_canary_live_counts_reserved)]
        let counts = local.with_reserved(counts.collect(), after);
        let mut page = LivePage::default();
        let mut run = PageRun::default();
        let mut visited = None;
        for (name, receivers) in counts {
            if !run.takes(name) {
                page.stopped_at = visited;
                break;
            }
            visited = Some(name);
            let matches = |pattern| glob_match(pattern, name, false);
            if receivers? > 0 && listing.pattern.is_none_or(matches) {
                page.names.push(name);
            }
        }
        self.meter.page(run);
        Some(page)
    }

    /// The canary's walk: the names some cell bears by the routing index.
    #[cfg(inf_canary_live_reads_index)]
    fn indexed_after<'a>(
        &'a self,
        kind: SubKind,
        after: Bound<&[u8]>,
    ) -> impl Iterator<Item = (&'a [u8], Option<u32>)> {
        let index = match kind {
            SubKind::Channel => &self.owned,
            SubKind::Pattern => &self.patterns,
        };
        let names = index.range::<[u8], _>((after, Bound::Unbounded));
        names.map(|(name, counts)| (&name[..], Some(counts.iter().sum())))
    }

    /// The entries of the routing index that are channels this cell owns (INFO
    /// `pubsub_channels`, per-cell scope like every INFO gauge): some cell bears each, by its
    /// deltas, a name in a window among them. No answer about receivers (ADR-0248 D12).
    pub(crate) fn indexed_channels(&self) -> u64 {
        self.borne(&self.owned)
    }

    /// Those that are patterns, of which every cell holds each (INFO `pubsub_patterns`).
    pub(crate) fn indexed_patterns(&self) -> u64 {
        self.borne(&self.patterns)
    }

    /// The entries of one map of the index: [`apply_delta`](Self::apply_delta)
    /// keeps one only while a cell bears its name, so MAINTAIN reads the
    /// map's length and walks no name (ADR-0248 D12).
    fn borne(&self, index: &BTreeMap<Vec<u8>, Vec<u32>>) -> u64 {
        // Canary: the gauge walks the index.
        if cfg!(inf_canary_subs_gauges_walk) {
            let borne = |counts: &&Vec<u32>| {
                self.meter.index_entry();
                counts.iter().any(|&count| count > 0)
            };
            return index.values().filter(borne).count() as u64;
        }
        index.len() as u64
    }

    /// Estimated registry bytes (L5 attribution — see the constants note).
    pub(crate) fn state_bytes(&self) -> usize {
        self.bytes
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use inf_wire::{OpenReply, ReplyStream};

    const FITS: &str = "within the bound";

    /// What a window reserves for a confirmation beside its name is the longest one: over the four
    /// verbs, both protocols, a name of each length's digits up to the longest bulk and of none,
    /// and counts to the widest text.
    #[test]
    fn a_confirmation_is_at_most_what_its_window_reserves() {
        let mut longest = 0;
        let counts = [0, 1, i64::MAX as usize, i64::MIN as usize];
        for length in [None, Some(0), Some(9), Some(10), Some(65_536), Some(16 << 20)] {
            let name = length.map(|length| vec![b'n'; length]);
            for (kind, proto) in [
                (SubKind::Channel, Protocol::Resp2),
                (SubKind::Channel, Protocol::Resp3),
                (SubKind::Pattern, Protocol::Resp2),
                (SubKind::Pattern, Protocol::Resp3),
            ] {
                for (verb, count) in [kind.confirm_verb(), kind.unconfirm_verb()]
                    .into_iter()
                    .flat_map(|verb| counts.map(|count| (verb, count)))
                {
                    let mut out = OpenReply::new(Vec::new());
                    confirmation(out.reply(), proto, verb, name.as_deref(), count);
                    longest = longest.max(out.bytes().len() - length.unwrap_or(0));
                }
            }
        }
        assert_eq!(longest, CONFIRMATION_BYTES_MAX, "confirm-bound: the longest frame");
    }

    fn cx(proto: Protocol) -> ConnCx {
        ConnCx { proto, ..ConnCx::try_default().expect("fixture cache allocation") }
    }

    fn subscribe_in(
        names: &[&[u8]],
        kind: SubKind,
        cx: &mut ConnCx,
        out: &mut ReplyStream,
    ) -> Result<Vec<Vec<u8>>, Refusal> {
        apply_subscribe(names, kind, HeldOn::ContextAlone, cx, out.open())
    }

    #[test]
    fn subscribe_frames_and_counts_are_redis_shaped() {
        let mut cx = cx(Protocol::Resp2);
        let mut out = ReplyStream::new(Vec::new());
        let changes = subscribe_in(&[b"a", b"b"], SubKind::Channel, &mut cx, &mut out);
        assert_eq!(
            out.as_bytes(),
            b"*3\r\n$9\r\nsubscribe\r\n$1\r\na\r\n:1\r\n*3\r\n$9\r\nsubscribe\r\n$1\r\nb\r\n:2\r\n"
        );
        assert_eq!(changes, Ok(vec![b"a".to_vec(), b"b".to_vec()]));
        // Re-subscribe: frame still emitted, no state change.
        let mut out = ReplyStream::new(Vec::new());
        let changes = subscribe_in(&[b"a"], SubKind::Channel, &mut cx, &mut out);
        assert_eq!(out.as_bytes(), b"*3\r\n$9\r\nsubscribe\r\n$1\r\na\r\n:2\r\n");
        assert_eq!(changes, Ok(Vec::new()));
        // Patterns join the same count.
        let mut out = ReplyStream::new(Vec::new());
        subscribe_in(&[b"n.*"], SubKind::Pattern, &mut cx, &mut out).expect(FITS);
        assert_eq!(out.as_bytes(), b"*3\r\n$10\r\npsubscribe\r\n$3\r\nn.*\r\n:3\r\n");
    }

    #[test]
    fn resp3_confirmations_are_push_frames() {
        let mut cx = cx(Protocol::Resp3);
        let mut out = ReplyStream::new(Vec::new());
        subscribe_in(&[b"a"], SubKind::Channel, &mut cx, &mut out).expect(FITS);
        assert_eq!(out.as_bytes(), b">3\r\n$9\r\nsubscribe\r\n$1\r\na\r\n:1\r\n");
    }

    #[test]
    fn unsubscribe_bare_with_nothing_emits_one_nil_frame() {
        let mut cx = cx(Protocol::Resp2);
        let mut out = ReplyStream::new(Vec::new());
        let changes = apply_unsubscribe(Ends::whole(&[]), SubKind::Channel, &mut cx, out.open());
        assert!(changes.is_empty());
        assert_eq!(out.as_bytes(), b"*3\r\n$11\r\nunsubscribe\r\n$-1\r\n:0\r\n");
    }

    #[test]
    fn unsubscribe_bare_drops_in_name_order() {
        let mut cx = cx(Protocol::Resp2);
        let mut out = ReplyStream::new(Vec::new());
        subscribe_in(&[b"z", b"a"], SubKind::Channel, &mut cx, &mut out).expect(FITS);
        let mut out = ReplyStream::new(Vec::new());
        let changes = apply_unsubscribe(Ends::whole(&[]), SubKind::Channel, &mut cx, out.open());
        assert_eq!(changes, [b"a".to_vec(), b"z".to_vec()]);
        assert!(cx.subscriptions.is_empty());
    }

    #[test]
    fn publish_fallback_replies_then_self_delivers_channel_before_pattern() {
        let mut cx = cx(Protocol::Resp3);
        let mut out = ReplyStream::new(Vec::new());
        subscribe_in(&[b"news.tech"], SubKind::Channel, &mut cx, &mut out).expect(FITS);
        subscribe_in(&[b"news.*"], SubKind::Pattern, &mut cx, &mut out).expect(FITS);
        let mut out = ReplyStream::new(Vec::new());
        publish_fallback(b"news.tech", b"hi", &mut cx, out.open());
        // Oracle-pinned order: the receiver count precedes the push frames.
        let want = b":2\r\n>3\r\n$7\r\nmessage\r\n$9\r\nnews.tech\r\n$2\r\nhi\r\n\
                     >4\r\n$8\r\npmessage\r\n$6\r\nnews.*\r\n$9\r\nnews.tech\r\n$2\r\nhi\r\n";
        assert_eq!(out.as_bytes(), &want[..]);
    }

    fn reserve(
        ps: &mut PubSubCell<u32>,
        kind: SubKind,
        name: &[u8],
        conn: u32,
    ) -> Reservation<u32> {
        ps.reserve(kind, vec![name.to_vec()], conn)
    }

    /// Reserved and committed: the transitions the reservation made.
    fn subscribe(ps: &mut PubSubCell<u32>, kind: SubKind, name: &[u8], conn: u32) -> usize {
        let reservation = reserve(ps, kind, name, conn);
        let transitions = reservation.transitions().count();
        ps.commit(reservation, &Confirming::over_no_window(Side::Counted));
        transitions
    }

    fn channel_conns(ps: &PubSubCell<u32>, channel: &[u8]) -> Vec<u32> {
        let mut conns = Vec::new();
        ps.each_target(channel, |target, matched| {
            if let Matched::Channel = matched {
                conns.push(target.conn());
            }
        });
        conns
    }

    fn pattern_conns(ps: &PubSubCell<u32>, channel: &[u8]) -> Vec<u32> {
        let mut conns = Vec::new();
        ps.each_target(channel, |target, matched| {
            if let Matched::Pattern(_) = matched {
                conns.push(target.conn());
            }
        });
        conns
    }

    /// B reserves a name C, confirmed on it, then leaves: the cell bears the name for B, so no 1→0
    /// ships until B is gone. The bytes unwind exactly.
    #[test]
    fn a_transition_is_judged_over_the_list_and_the_reserved_set() {
        const B: u32 = 1;
        const C: u32 = 2;
        for kind in [SubKind::Channel, SubKind::Pattern] {
            for committed in [false, true] {
                let mut ps: PubSubCell<u32> = PubSubCell::new(2);
                let window = reserve(&mut ps, kind, b"n", B);
                assert_eq!(window.transitions().collect::<Vec<_>>(), [b"n"], "B's 0→1");
                let held = ps.state_bytes();
                assert_eq!(subscribe(&mut ps, kind, b"n", C), 0, "the cell bears n for B");
                let permit = Confirming::over_no_window(Side::Counted);
                assert!(!ps.leave(kind, b"n", C, &permit), "no 1→0 while B's reservation stands");
                assert_eq!(ps.state_bytes(), held);
                if committed {
                    ps.commit(window, &Confirming::over_no_window(Side::Counted));
                    assert_eq!(
                        ps.state_bytes(),
                        held,
                        "a list's entry is billed as a reserved one"
                    );
                } else {
                    drop(window);
                }
                assert!(ps.release(kind, b"n", B, Side::Counted), "B's 1→0");
                assert!(!ps.release(kind, b"n", B, Side::Counted), "once");
                assert_eq!(ps.state_bytes(), 0);
            }
        }
    }

    /// A reserved connection is no receiver, and its fans are counted as met; the commit makes it
    /// one, behind the receivers already there.
    #[test]
    fn a_reserved_connection_receives_from_its_commit() {
        let mut ps: PubSubCell<u32> = PubSubCell::new(2);
        assert_eq!(subscribe(&mut ps, SubKind::Channel, b"news.a", 1), 1);
        let channel = reserve(&mut ps, SubKind::Channel, b"news.a", 2);
        assert_eq!(subscribe(&mut ps, SubKind::Channel, b"news.a", 3), 0);
        assert_eq!(channel_conns(&ps, b"news.a"), [1, 3]);
        assert!(ps.meets_reserved(b"news.a"));
        assert!(!ps.meets_reserved(b"news.b"));
        let pattern = reserve(&mut ps, SubKind::Pattern, b"news.*", 4);
        assert!(pattern_conns(&ps, b"news.b").is_empty());
        assert!(ps.meets_reserved(b"news.b"));
        assert!(!ps.meets_reserved(b"olds"));
        ps.commit(channel, &Confirming::over_no_window(Side::Counted));
        ps.commit(pattern, &Confirming::over_no_window(Side::Counted));
        assert_eq!(channel_conns(&ps, b"news.a"), [1, 2, 3], "in the order of the keys");
        assert_eq!(pattern_conns(&ps, b"news.b"), [4]);
        assert!(!ps.meets_reserved(b"news.a"), "no window is open");
    }

    /// A command's names, the parser's most and none: one reservation, and a commit of every name.
    #[test]
    fn a_reservation_covers_every_name_of_its_command() {
        for count in [0, 1, 1023] {
            let mut ps: PubSubCell<u32> = PubSubCell::new(2);
            let names: Vec<Vec<u8>> = (0..count).map(|n| format!("n{n}").into_bytes()).collect();
            let reservation = ps.reserve(SubKind::Channel, names.clone(), 1);
            assert!(reservation.transitions().eq(names.iter().map(|name| &name[..])));
            assert!(names.iter().all(|name| ps.meets_reserved(name)));
            assert!(names.iter().all(|name| channel_conns(&ps, name).is_empty()));
            ps.commit(reservation, &Confirming::over_no_window(Side::Counted));
            assert!(names.iter().all(|name| channel_conns(&ps, name) == [1]));
            assert!(names.iter().all(|name| ps.release(SubKind::Channel, name, 1, Side::Counted)));
            assert_eq!(ps.state_bytes(), 0);
        }
    }

    #[test]
    fn registry_transitions_and_targets() {
        let mut ps: PubSubCell<u32> = PubSubCell::new(4);
        // Two local subscribers: only the first flips the cell transition.
        assert_eq!(subscribe(&mut ps, SubKind::Channel, b"ch", 1), 1);
        assert_eq!(subscribe(&mut ps, SubKind::Channel, b"ch", 2), 0);
        let permit = Confirming::over_no_window(Side::Counted);
        assert!(!ps.leave(SubKind::Channel, b"ch", 1, &permit));
        assert!(ps.leave(SubKind::Channel, b"ch", 2, &permit));
        assert_eq!(ps.state_bytes(), 0, "exact unwind");
        // Owner counts drive fan targets; the owner cell itself is excluded.
        ps.apply_delta(SubKind::Channel, b"ch", 1, 1);
        ps.apply_delta(SubKind::Channel, b"ch", 3, 1);
        assert_eq!(ps.fan_targets(b"ch", 3), vec![1]);
        assert_eq!(ps.indexed_channels(), 1);
        // Pattern-bearing cells join the target set for matching channels.
        ps.apply_delta(SubKind::Pattern, b"c*", 2, 1);
        assert_eq!(ps.fan_targets(b"ch", 3), vec![1, 2]);
        assert!(ps.fan_targets(b"other", 3).is_empty());
        assert_eq!(ps.indexed_patterns(), 1);
        // Deltas unwind exactly.
        ps.apply_delta(SubKind::Channel, b"ch", 1, -1);
        ps.apply_delta(SubKind::Channel, b"ch", 3, -1);
        ps.apply_delta(SubKind::Pattern, b"c*", 2, -1);
        assert_eq!(ps.indexed_channels(), 0);
        assert_eq!(ps.indexed_patterns(), 0);
        assert_eq!(ps.state_bytes(), 0);
    }
}

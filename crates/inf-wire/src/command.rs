//! Command metadata + perfect-hash dispatch (M0-S12, schema frozen at M0
//! exit): name, arity, flags, and key spec — the slot router reads keys from
//! here, and M1+ (ACL, cluster, Lua) extend the registry without touching
//! dispatch internals.
//!
//! Dispatch is a compile-time perfect hash: case-fold the name, one
//! multiply-mix hash, one table probe, then a compare of the length and of
//! the bytes with only the letters' case ignored — no branching scans, no
//! allocation, and only a registry name resolves. The table is built in
//! `const` context and the build **fails to compile** on any bucket
//! collision, so adding a command can never silently degrade lookup into a
//! collision chain.
//!
//! A name packs into **two** little-endian u64 words (≤ 16 bytes —
//! `INCRBYFLOAT`/`PEXPIRETIME` are 11), and the table holds `BUCKETS`
//! entries. The lookup's shape: two register loads, two multiplies, one
//! probe, then the length and the care-masked bytes.

use crate::parser::ArgvRef;

use ReplyClass::{Argv, Confirmation, Documents, Enumeration, Generated, OwnResult};

pub(crate) mod table;

/// Every command in the M0+M1 surface (milestones M0-S15, M1-E1).
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
#[repr(u8)]
pub enum CommandId {
    Ping,
    Echo,
    Hello,
    Quit,
    Get,
    Set,
    Setnx,
    Setex,
    Psetex,
    Getset,
    Getdel,
    Del,
    Exists,
    Type,
    Incr,
    Decr,
    IncrBy,
    DecrBy,
    Append,
    Strlen,
    Expire,
    Pexpire,
    Ttl,
    Pttl,
    Persist,
    Info,
    Command,
    // ---- M1-S01 · string family ----
    Mget,
    Mset,
    Msetnx,
    Getrange,
    Setrange,
    Getex,
    IncrByFloat,
    Substr,
    // ---- M1-S02 · key management ----
    Rename,
    Renamenx,
    Copy,
    Touch,
    Unlink,
    Dbsize,
    Keys,
    Randomkey,
    Scan,
    Flushdb,
    Flushall,
    Object,
    Debug,
    // ---- M1-S03 · expiry completion + server introspection ----
    Expireat,
    Pexpireat,
    Expiretime,
    Pexpiretime,
    Select,
    Config,
    Client,
    Lolwut,
    // ---- M1-E5 · pub/sub ----
    Subscribe,
    Unsubscribe,
    Psubscribe,
    Punsubscribe,
    Publish,
    Pubsub,
    /// `INF.NS CREATE/LIST/INFO/DROP` — namespace registry v1 (M1-S08), the
    /// identity seam M2 durability classes attach to. An `INF.*` extension,
    /// not a Redis command.
    InfNs,
    /// `INF.CKPT [CELL k] [WAIT]` — the checkpoint operator surface
    /// (M2-S20): requests ride the control-plane epoch board; cells run
    /// checkpoints in their own MAINTAIN slices (L1); `WAIT` returns only
    /// after the new MANIFEST is durable. An `INF.*` extension.
    InfCkpt,
    /// `BGSAVE [SCHEDULE]` — maps onto `INF.CKPT` (all cells, no wait);
    /// no fork, per-cell timing (deviations documented, L8).
    Bgsave,
    /// `LASTSAVE` — unix seconds of the newest durable MANIFEST
    /// publication across cells (0 before the first; deviation noted).
    Lastsave,
    /// Internal cross-cell program op: atomically read value+TTL and delete
    /// at the owning cell. The IF form removes only matching snapshot bytes
    /// and expiry (ADR-0110). Listed in COMMAND as an INF.* extension.
    InfTake,
    /// Internal cross-cell read: value+TTL, or value+absolute expiry with
    /// ABS (the RENAME/RENAMENX/COPY snapshot, ADR-0110).
    InfPeek,
    /// Internal cross-cell put: `INF.PUT key value deadline [NX]` — the
    /// RENAME/RENAMENX destination leg. Admitted as RENAME is (WRITE, no
    /// DENYOOM); the arena's own refusal still applies (ADR-0110 A3).
    InfPut,
    // ---- M3-S11/S12 · `JSON.*` document family (ADR-0041) ----
    JsonSet,
    JsonGet,
    JsonMget,
    JsonDel,
    /// Alias of `JSON.DEL` (RedisJSON heritage).
    JsonForget,
    JsonType,
    JsonNumIncrBy,
    JsonNumMultBy,
    JsonStrAppend,
    JsonStrLen,
    JsonToggle,
    JsonClear,
    // ---- M3-S13/S14 · array + object ops, MERGE (ADR-0042) ----
    JsonArrAppend,
    JsonArrInsert,
    JsonArrIndex,
    JsonArrLen,
    JsonArrPop,
    JsonArrTrim,
    JsonObjKeys,
    JsonObjLen,
    JsonMerge,
    /// `JSON.DEBUG MEMORY key` — attributed document bytes (M3-S19,
    /// intentionally partial vs RedisJSON allocator-specific numbers).
    JsonDebug,
}

/// Command behavior flags (wire-independent bitset).
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub struct CmdFlags(u8);

impl CmdFlags {
    pub const NONE: CmdFlags = CmdFlags(0);
    pub const READONLY: CmdFlags = CmdFlags(1);
    pub const WRITE: CmdFlags = CmdFlags(1 << 1);
    pub const ADMIN: CmdFlags = CmdFlags(1 << 2);
    /// Constant-ish time; never blocks or suspends locally.
    pub const FAST: CmdFlags = CmdFlags(1 << 3);
    /// Rejected when used memory exceeds `maxmemory` and eviction cannot
    /// free below it (Redis `DENYOOM` — the M1-S07 OOM-honesty gate enters
    /// through this flag, never per-handler checks).
    pub const DENYOOM: CmdFlags = CmdFlags(1 << 4);
    /// Allowed while the node is loading (M2-S15 `-LOADING` gate).
    /// Membership mirrors Redis 8.0.5 *observed* behavior, not its docs —
    /// oracle capture `.artifacts/m2/loading-redis-capture-20260703/`:
    /// ECHO/SELECT/HELLO/pubsub/INFO/CONFIG/CLIENT/COMMAND/DEBUG/QUIT pass;
    /// **PING does not** (it answers `-LOADING` there, so it does here).
    pub const LOADING: CmdFlags = CmdFlags(1 << 5);
    /// A fabric-program primitive (ADR-0115; Redis 8's internal-command
    /// contract): unknown to every client connection, hidden from
    /// `COMMAND`, executed only by a plane program — locally, or on a
    /// fabric `Apply` carrying the program mark.
    pub const INTERNAL: CmdFlags = CmdFlags(1 << 6);
    /// A reply that may stream (ADR-0249 D5): a remote send of the row
    /// takes its connection's stream entry before the send, and the pump
    /// dispatches nothing more while the entry is out. The row's reply is
    /// its own to decide; the flag says only that a stream may answer it. A
    /// row sets it through [`CommandMeta::streamed`] alone.
    pub const STREAMED: CmdFlags = CmdFlags(1 << 7);

    #[inline]
    pub const fn contains(self, other: CmdFlags) -> bool {
        self.0 & other.0 == other.0
    }

    const fn union(self, other: CmdFlags) -> CmdFlags {
        CmdFlags(self.0 | other.0)
    }
}

impl core::ops::BitOr for CmdFlags {
    type Output = CmdFlags;
    fn bitor(self, rhs: CmdFlags) -> CmdFlags {
        self.union(rhs)
    }
}

/// Where a command's keys sit in its argv (Redis `first/last/step`
/// convention). `first == 0` ⇒ the command has no keys. `last < 0` counts
/// from the end (`-1` = final argument — variadic key lists).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct KeySpec {
    pub first: u8,
    pub last: i8,
    pub step: u8,
}

impl KeySpec {
    pub const NONE: KeySpec = KeySpec { first: 0, last: 0, step: 0 };
    /// Single key at argv[1] — the dominant shape.
    pub const ONE: KeySpec = KeySpec { first: 1, last: 1, step: 1 };
    /// Keys from argv[1] through the final argument (DEL, EXISTS, MGET).
    pub const ALL_TRAILING: KeySpec = KeySpec { first: 1, last: -1, step: 1 };
    /// Keys from argv[1] through the second-to-last argument
    /// (JSON.MGET: `key [key …] path`).
    pub const ALL_BUT_LAST: KeySpec = KeySpec { first: 1, last: -2, step: 1 };
    /// Two keys at argv[1..=2] (RENAME, COPY).
    pub const TWO: KeySpec = KeySpec { first: 1, last: 2, step: 1 };
    /// Key/value pairs from argv[1] (MSET, MSETNX): every second argument.
    pub const PAIRS: KeySpec = KeySpec { first: 1, last: -1, step: 2 };
    /// Single key at argv[2] — subcommand shapes (OBJECT ENCODING key).
    pub const SECOND: KeySpec = KeySpec { first: 2, last: 2, step: 1 };
}

/// Which argument of a string write is the value it stores, and what sizes
/// the write: its arguments alone, or the old value too, which only the key's
/// owner has (ADR-0255 D2).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ValueSpec {
    /// The command grows no key.
    None,
    /// It may grow one by what its owner computes: a number, a copy, a
    /// document. No argument is stored as a string's bytes.
    Computed,
    /// `argv[n]` is the value, whole.
    Whole(u8),
    /// Each key's value follows it, from argv[2] (`MSET`).
    EachPair,
    /// `argv[n]` joins the old value's end (`APPEND`): the value is as long
    /// as the argument at least, and its owner sizes it.
    Suffix(u8),
    /// `argv[n]` lies at the offset that `argv[n - 1]` states (`SETRANGE`):
    /// the value reaches the patch's end at least, and its owner sizes it.
    Patch(u8),
}

impl ValueSpec {
    /// Whether the arguments alone size what the write stores.
    pub const fn sized_by_arguments(self) -> bool {
        match self {
            ValueSpec::None | ValueSpec::Computed | ValueSpec::Whole(_) | ValueSpec::EachPair => {
                true
            }
            ValueSpec::Suffix(_) | ValueSpec::Patch(_) => false,
        }
    }

    /// What `argv` carries for its key position `nth` (from 0).
    pub fn carried<'a>(self, nth: usize, argv: &[&'a [u8]]) -> Carried<'a> {
        let at = match self {
            ValueSpec::Whole(at) => usize::from(at),
            ValueSpec::EachPair => nth.saturating_mul(2).saturating_add(2),
            ValueSpec::None | ValueSpec::Computed | ValueSpec::Suffix(_) | ValueSpec::Patch(_) => {
                return Carried::Derived;
            }
        };
        argv.get(at).map_or(Carried::Missing, |value| Carried::Value(value))
    }
}

/// What a command carries for one of its key positions
/// ([`ValueSpec::carried`]).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Carried<'a> {
    /// The value the key holds, whole, once the position is written.
    Value(&'a [u8]),
    /// The place beside the key is empty (`MSET a x b`): the command is
    /// refused for it before it writes any key.
    Missing,
    /// The command stores no argument whole: what the key holds after it is
    /// its owner's work, of any length.
    Derived,
}

/// Whether a command's reply or new value comes from the bytes its key holds
/// (ADR-0255 D3): such a command may read an extent, so its origin sends it as
/// a read. A write that only its owner can size ([`ValueSpec::Suffix`],
/// [`ValueSpec::Patch`]) is counted there and states nothing here.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ReadSpec {
    /// At most the record's place, length and type.
    None,
    /// The value, whole or a part.
    Value,
    /// The value where an argument from `argv[3]` on is this option word.
    WithOption(&'static [u8]),
}

impl ReadSpec {
    /// Whether the command `argv` spells needs the bytes its key holds.
    pub fn of_value(self, argv: &[&[u8]]) -> bool {
        match self {
            ReadSpec::None => false,
            ReadSpec::Value => true,
            ReadSpec::WithOption(option) => {
                argv.iter().skip(3).any(|word| word.eq_ignore_ascii_case(option))
            }
        }
    }
}

/// Declares [`FixedShape`] and [`FixedShape::ALL`] from one list, so a new
/// shape is a row of `ALL` by construction.
macro_rules! fixed_shapes {
    ($($(#[$row:meta])* $shape:ident,)+) => {
        /// The shapes of a reply whose length is bounded before its command
        /// runs. A shape names no size: each one's bound is an arm of one
        /// `match` in the server's limits (ADR-0143 A1.2). An error line is
        /// of no shape.
        #[derive(Copy, Clone, PartialEq, Eq, Debug)]
        pub enum FixedShape {
            $($(#[$row])* $shape,)+
        }

        impl FixedShape {
            /// Every shape.
            pub const ALL: &'static [FixedShape] = &[$(FixedShape::$shape,)+];
        }
    };
}

fixed_shapes! {
    /// `+OK`, or the null of a write that its condition skipped.
    Status,
    /// `:0` or `:1`.
    Count,
    /// The in-place `JSON.TOGGLE`'s one boolean, a lane's and no row's.
    Toggle,
    /// One number, as text or a native double.
    Number,
    /// Any integer, or the null of a missing key.
    Integer,
    /// A short text the server states: `HELLO`'s map is the longest.
    Notice,
}

/// What a command answers, so whether its reply is bounded before it runs
/// and what its bytes are read from (ADR-0143 A1.2). Every row of both
/// registries states one: the column has no default.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum ReplyClass {
    /// A bounded shape. Where the row's [`ReadSpec::WithOption`] names an
    /// option, the command answers the stored value under it.
    Fixed(FixedShape),
    /// One stored value, whole or a part.
    Value,
    /// Several stored values.
    Values,
    /// Documents, or what a path matches in them.
    Documents,
    /// The names of keys or channels.
    Enumeration,
    /// A write's own result: the old value, or what each match became.
    OwnResult,
    /// The command's own argument.
    Argv,
    /// A frame for each channel joined or left.
    Confirmation,
    /// Text the server makes of its own state.
    Generated,
    /// A page of a query's rows.
    Page,
}

/// Frozen command metadata schema (milestone §3.2).
#[derive(Debug)]
pub struct CommandMeta {
    pub id: CommandId,
    pub name: &'static str,
    /// Redis convention: positive = exact argv length (including the command
    /// name); negative = at least `|arity|`.
    pub arity: i8,
    pub flags: CmdFlags,
    /// The static registry row (the shape `COMMAND INFO` renders). Routing
    /// reads [`key_spec`], which overrides this row for the
    /// subcommand-scoped commands (ADR-0104).
    pub keys: KeySpec,
    /// Read by an apply's owner, and by the origin that paces blob writes
    /// (ADR-0255 D2, D3).
    pub value: ValueSpec,
    /// Read by the origin that paces reads of a value (ADR-0255 D3).
    pub reads: ReadSpec,
    /// What the command answers. [`CommandMeta::streamed`] reads it.
    pub reply: ReplyClass,
}

const RO_FAST: CmdFlags = CmdFlags::READONLY.union(CmdFlags::FAST);
const W_FAST: CmdFlags = CmdFlags::WRITE.union(CmdFlags::FAST);
/// DENYOOM membership mirrors Redis 8 per command (oracle-pinned by the
/// M1-S07 compat cases) — writes that free or only re-time memory (DEL,
/// EXPIRE, PERSIST, GETDEL, GETEX, RENAME, FLUSH*) stay allowed under OOM.
const W_OOM: CmdFlags = CmdFlags::WRITE.union(CmdFlags::DENYOOM);
/// Loading-allowed membership mirrors observed Redis 8.0.5 (M2-S15 capture
/// artifact) — notably PING is NOT loading-allowed there.
const LOADING_FAST: CmdFlags = CmdFlags::FAST.union(CmdFlags::LOADING);
const LOADING_ADMIN: CmdFlags = CmdFlags::ADMIN.union(CmdFlags::LOADING);
const LOADING_RO_FAST: CmdFlags = CmdFlags::READONLY.union(CmdFlags::FAST).union(CmdFlags::LOADING);
const W_FAST_OOM: CmdFlags = W_FAST.union(CmdFlags::DENYOOM);
const W_FAST_INTERNAL: CmdFlags = W_FAST.union(CmdFlags::INTERNAL);
const RO_FAST_INTERNAL: CmdFlags = RO_FAST.union(CmdFlags::INTERNAL);
const W_INTERNAL: CmdFlags = CmdFlags::WRITE.union(CmdFlags::INTERNAL);

const STATUS: ReplyClass = ReplyClass::Fixed(FixedShape::Status);
const COUNT: ReplyClass = ReplyClass::Fixed(FixedShape::Count);
const NUMBER: ReplyClass = ReplyClass::Fixed(FixedShape::Number);
const INTEGER: ReplyClass = ReplyClass::Fixed(FixedShape::Integer);
const NOTICE: ReplyClass = ReplyClass::Fixed(FixedShape::Notice);

/// One registry row (the array below stays readable at 91 entries).
const fn cmd(
    id: CommandId,
    name: &'static str,
    arity: i8,
    flags: CmdFlags,
    keys: KeySpec,
    reply: ReplyClass,
) -> CommandMeta {
    assert!(flags.0 & CmdFlags::STREAMED.0 == 0, "a row streams by `streamed`, which reads it");
    // The producer picks an own result or a read hold by the row's flag, and
    // what the reply is made of by its class (ADR-0249 D9): the two agree.
    let owed = match reply {
        ReplyClass::OwnResult => CmdFlags::WRITE,
        ReplyClass::Value
        | ReplyClass::Values
        | ReplyClass::Documents
        | ReplyClass::Enumeration => CmdFlags::READONLY,
        ReplyClass::Fixed(_)
        | ReplyClass::Argv
        | ReplyClass::Confirmation
        | ReplyClass::Generated
        | ReplyClass::Page => CmdFlags::NONE,
    };
    assert!(flags.contains(owed), "an own result is a write's, and what is read a read-only row's");
    // A cap may take a read hold back, so the row that bears `READONLY` has
    // applied nothing (ADR-0249 D9).
    let both = CmdFlags::READONLY.union(CmdFlags::WRITE);
    assert!(!flags.contains(both), "a row is read-only or a write, never both");
    let (value, reads) = (ValueSpec::None, ReadSpec::None);
    CommandMeta { id, name, arity, flags, keys, value, reads, reply }
}

impl CommandMeta {
    /// The row of a write that may grow a key, with its value's place.
    const fn stores(self, value: ValueSpec) -> CommandMeta {
        CommandMeta { value, ..self }
    }

    /// The row of a command that needs the bytes its key holds.
    const fn reads(self, reads: ReadSpec) -> CommandMeta {
        CommandMeta { reads, ..self }
    }

    /// The row of a command whose reply this build may stream. A fixed shape
    /// never passes a chunk, so a `Fixed` row streams the stored value its
    /// option answers, and one without such an option fails the build.
    const fn streamed(self) -> CommandMeta {
        match self.reply {
            ReplyClass::Fixed(_) => {
                let answers_a_value = matches!(self.reads, ReadSpec::WithOption(_));
                assert!(answers_a_value, "a fixed reply passes no chunk, so no stream answers it");
            }
            ReplyClass::Value
            | ReplyClass::Values
            | ReplyClass::Documents
            | ReplyClass::Enumeration
            | ReplyClass::OwnResult
            | ReplyClass::Argv
            | ReplyClass::Confirmation
            | ReplyClass::Generated
            | ReplyClass::Page => {}
        }
        CommandMeta { flags: self.flags.union(CmdFlags::STREAMED), ..self }
    }

    /// The key and the value of a write that says no more: `SET k v` with no
    /// option. Answered with a status it left the key a string of these bytes,
    /// with no deadline, whatever was there. `SETNX` and `GETSET` carry as
    /// much and answer otherwise.
    #[inline]
    pub fn plain_set<'a>(&self, argv: &[&'a [u8]]) -> Option<(&'a [u8], &'a [u8])> {
        let [_, key, value, options @ ..] = argv else { return None };
        // Canary: a write with options is taken for a plain one.
        let plain = options.is_empty() || cfg!(inf_canary_plain_set_drops_options);
        (plain && self.value == ValueSpec::Whole(2) && self.reply == STATUS).then_some((key, value))
    }
}

/// The legacy registry, closed at [`LEGACY_ROWS`] rows: a new command is a
/// row of the command table ([`table`]), which the old dispatch lanes cannot
/// name (ADR-0143 A1.5). The hash table below is derived mechanically at
/// compile time.
pub static COMMANDS: [CommandMeta; LEGACY_ROWS] = [
    cmd(CommandId::Ping, "PING", -1, CmdFlags::FAST, KeySpec::NONE, Argv),
    cmd(CommandId::Echo, "ECHO", 2, LOADING_FAST, KeySpec::NONE, Argv),
    cmd(CommandId::Hello, "HELLO", -1, LOADING_FAST, KeySpec::NONE, NOTICE),
    // QUIT: the server replies +OK and closes the connection after flushing
    // (handled in the plane, which owns the connection lifecycle).
    cmd(CommandId::Quit, "QUIT", 1, LOADING_FAST, KeySpec::NONE, STATUS),
    cmd(CommandId::Get, "GET", 2, RO_FAST, KeySpec::ONE, ReplyClass::Value).reads(ReadSpec::Value),
    cmd(CommandId::Set, "SET", -3, W_OOM, KeySpec::ONE, STATUS)
        .stores(ValueSpec::Whole(2))
        .reads(ReadSpec::WithOption(b"GET")),
    cmd(CommandId::Setnx, "SETNX", 3, W_FAST_OOM, KeySpec::ONE, COUNT).stores(ValueSpec::Whole(2)),
    cmd(CommandId::Setex, "SETEX", 4, W_OOM, KeySpec::ONE, STATUS).stores(ValueSpec::Whole(3)),
    cmd(CommandId::Psetex, "PSETEX", 4, W_OOM, KeySpec::ONE, STATUS).stores(ValueSpec::Whole(3)),
    cmd(CommandId::Getset, "GETSET", 3, W_FAST_OOM, KeySpec::ONE, OwnResult)
        .stores(ValueSpec::Whole(2))
        .reads(ReadSpec::Value),
    cmd(CommandId::Getdel, "GETDEL", 2, W_FAST, KeySpec::ONE, OwnResult).reads(ReadSpec::Value),
    cmd(CommandId::Del, "DEL", -2, CmdFlags::WRITE, KeySpec::ALL_TRAILING, INTEGER),
    cmd(CommandId::Exists, "EXISTS", -2, RO_FAST, KeySpec::ALL_TRAILING, INTEGER),
    cmd(CommandId::Type, "TYPE", 2, RO_FAST, KeySpec::ONE, NOTICE),
    cmd(CommandId::Incr, "INCR", 2, W_FAST_OOM, KeySpec::ONE, INTEGER)
        .stores(ValueSpec::Computed)
        .reads(ReadSpec::Value),
    cmd(CommandId::Decr, "DECR", 2, W_FAST_OOM, KeySpec::ONE, INTEGER)
        .stores(ValueSpec::Computed)
        .reads(ReadSpec::Value),
    cmd(CommandId::IncrBy, "INCRBY", 3, W_FAST_OOM, KeySpec::ONE, INTEGER)
        .stores(ValueSpec::Computed)
        .reads(ReadSpec::Value),
    cmd(CommandId::DecrBy, "DECRBY", 3, W_FAST_OOM, KeySpec::ONE, INTEGER)
        .stores(ValueSpec::Computed)
        .reads(ReadSpec::Value),
    cmd(CommandId::Append, "APPEND", 3, W_FAST_OOM, KeySpec::ONE, INTEGER)
        .stores(ValueSpec::Suffix(2)),
    cmd(CommandId::Strlen, "STRLEN", 2, RO_FAST, KeySpec::ONE, INTEGER),
    cmd(CommandId::Expire, "EXPIRE", -3, W_FAST, KeySpec::ONE, COUNT),
    cmd(CommandId::Pexpire, "PEXPIRE", -3, W_FAST, KeySpec::ONE, COUNT),
    cmd(CommandId::Ttl, "TTL", 2, RO_FAST, KeySpec::ONE, INTEGER),
    cmd(CommandId::Pttl, "PTTL", 2, RO_FAST, KeySpec::ONE, INTEGER),
    cmd(CommandId::Persist, "PERSIST", 2, W_FAST, KeySpec::ONE, COUNT),
    cmd(CommandId::Info, "INFO", -1, LOADING_ADMIN, KeySpec::NONE, Generated),
    cmd(CommandId::Command, "COMMAND", -1, LOADING_ADMIN, KeySpec::NONE, Generated),
    // ---- M1-S01 · string family ----
    cmd(CommandId::Mget, "MGET", -2, RO_FAST, KeySpec::ALL_TRAILING, ReplyClass::Values)
        .reads(ReadSpec::Value),
    cmd(CommandId::Mset, "MSET", -3, W_OOM, KeySpec::PAIRS, STATUS).stores(ValueSpec::EachPair),
    cmd(CommandId::Msetnx, "MSETNX", -3, W_OOM, KeySpec::PAIRS, COUNT).stores(ValueSpec::EachPair),
    cmd(CommandId::Getrange, "GETRANGE", 4, CmdFlags::READONLY, KeySpec::ONE, ReplyClass::Value)
        .reads(ReadSpec::Value),
    cmd(CommandId::Setrange, "SETRANGE", 4, W_OOM, KeySpec::ONE, INTEGER)
        .stores(ValueSpec::Patch(3)),
    cmd(CommandId::Getex, "GETEX", -2, W_FAST, KeySpec::ONE, OwnResult).reads(ReadSpec::Value),
    cmd(CommandId::IncrByFloat, "INCRBYFLOAT", 3, W_FAST_OOM, KeySpec::ONE, NUMBER)
        .stores(ValueSpec::Computed)
        .reads(ReadSpec::Value),
    cmd(CommandId::Substr, "SUBSTR", 4, CmdFlags::READONLY, KeySpec::ONE, ReplyClass::Value)
        .reads(ReadSpec::Value),
    // ---- M1-S02 · key management ----
    cmd(CommandId::Rename, "RENAME", 3, CmdFlags::WRITE, KeySpec::TWO, STATUS),
    cmd(CommandId::Renamenx, "RENAMENX", 3, W_FAST, KeySpec::TWO, COUNT),
    cmd(CommandId::Copy, "COPY", -3, W_OOM, KeySpec::TWO, COUNT).stores(ValueSpec::Computed),
    cmd(CommandId::Touch, "TOUCH", -2, RO_FAST, KeySpec::ALL_TRAILING, INTEGER),
    cmd(CommandId::Unlink, "UNLINK", -2, W_FAST, KeySpec::ALL_TRAILING, INTEGER),
    cmd(CommandId::Dbsize, "DBSIZE", 1, RO_FAST, KeySpec::NONE, INTEGER),
    cmd(CommandId::Keys, "KEYS", 2, CmdFlags::READONLY, KeySpec::NONE, Enumeration),
    cmd(CommandId::Randomkey, "RANDOMKEY", 1, CmdFlags::READONLY, KeySpec::NONE, Enumeration),
    cmd(CommandId::Scan, "SCAN", -2, CmdFlags::READONLY, KeySpec::NONE, Enumeration),
    cmd(CommandId::Flushdb, "FLUSHDB", -1, CmdFlags::WRITE, KeySpec::NONE, STATUS),
    cmd(CommandId::Flushall, "FLUSHALL", -1, CmdFlags::WRITE, KeySpec::NONE, STATUS),
    cmd(CommandId::Object, "OBJECT", -2, CmdFlags::READONLY, KeySpec::SECOND, NOTICE),
    cmd(CommandId::Debug, "DEBUG", -2, LOADING_ADMIN, KeySpec::NONE, Generated),
    // ---- M1-S03 · expiry completion + server introspection ----
    cmd(CommandId::Expireat, "EXPIREAT", -3, W_FAST, KeySpec::ONE, COUNT),
    cmd(CommandId::Pexpireat, "PEXPIREAT", -3, W_FAST, KeySpec::ONE, COUNT),
    cmd(CommandId::Expiretime, "EXPIRETIME", 2, RO_FAST, KeySpec::ONE, INTEGER),
    cmd(CommandId::Pexpiretime, "PEXPIRETIME", 2, RO_FAST, KeySpec::ONE, INTEGER),
    cmd(CommandId::Select, "SELECT", 2, LOADING_FAST, KeySpec::NONE, STATUS),
    cmd(CommandId::Config, "CONFIG", -2, LOADING_ADMIN, KeySpec::NONE, Generated),
    cmd(CommandId::Client, "CLIENT", -2, LOADING_ADMIN, KeySpec::NONE, Generated),
    cmd(CommandId::Lolwut, "LOLWUT", -1, CmdFlags::READONLY, KeySpec::NONE, NOTICE),
    // ---- M1-E5 · pub/sub (channels are not keys: no slot routing, no
    // key specs — ownership is the plane's slot(channel) mapping) ----
    cmd(CommandId::Subscribe, "SUBSCRIBE", -2, LOADING_FAST, KeySpec::NONE, Confirmation),
    cmd(CommandId::Unsubscribe, "UNSUBSCRIBE", -1, LOADING_FAST, KeySpec::NONE, Confirmation),
    cmd(CommandId::Psubscribe, "PSUBSCRIBE", -2, LOADING_FAST, KeySpec::NONE, Confirmation),
    cmd(CommandId::Punsubscribe, "PUNSUBSCRIBE", -1, LOADING_FAST, KeySpec::NONE, Confirmation),
    cmd(CommandId::Publish, "PUBLISH", 3, LOADING_FAST, KeySpec::NONE, INTEGER),
    cmd(
        CommandId::Pubsub,
        "PUBSUB",
        -2,
        CmdFlags::READONLY.union(CmdFlags::LOADING),
        KeySpec::NONE,
        Enumeration,
    ),
    // ---- M1-E4 · namespaces v1 ----
    cmd(CommandId::InfNs, "INF.NS", -2, CmdFlags::ADMIN, KeySpec::NONE, Generated),
    // ---- M2-E8 · checkpoint operator surface (M2-S20, ADR-0021 D6) ----
    cmd(CommandId::InfCkpt, "INF.CKPT", -1, CmdFlags::ADMIN, KeySpec::NONE, STATUS),
    cmd(CommandId::Bgsave, "BGSAVE", -1, CmdFlags::ADMIN, KeySpec::NONE, NOTICE),
    // LASTSAVE loading membership is docs-derived (loading+stale in the
    // Redis command table), not capture-verified like the M2-S15 set —
    // recorded deviation.
    cmd(CommandId::Lastsave, "LASTSAVE", 1, LOADING_RO_FAST, KeySpec::NONE, INTEGER),
    // ---- internal fabric-program ops (INF.* extension namespace) ----
    cmd(CommandId::InfTake, "INF.TAKE", -2, W_FAST_INTERNAL, KeySpec::ONE, OwnResult),
    cmd(CommandId::InfPeek, "INF.PEEK", -2, RO_FAST_INTERNAL, KeySpec::ONE, ReplyClass::Value),
    cmd(CommandId::InfPut, "INF.PUT", -4, W_INTERNAL, KeySpec::ONE, STATUS)
        .stores(ValueSpec::Whole(2)),
    // ---- M3-S11/S12 · `JSON.*` document family (ADR-0041 D6–D9).
    // DENYOOM membership mirrors the RedisJSON module declarations:
    // memory-growing writes deny under OOM; DEL/FORGET/CLEAR free.
    cmd(CommandId::JsonSet, "JSON.SET", -4, W_OOM, KeySpec::ONE, STATUS)
        .stores(ValueSpec::Computed),
    cmd(CommandId::JsonGet, "JSON.GET", -2, CmdFlags::READONLY, KeySpec::ONE, Documents).streamed(),
    cmd(CommandId::JsonMget, "JSON.MGET", -3, CmdFlags::READONLY, KeySpec::ALL_BUT_LAST, Documents),
    cmd(CommandId::JsonDel, "JSON.DEL", -2, CmdFlags::WRITE, KeySpec::ONE, INTEGER),
    cmd(CommandId::JsonForget, "JSON.FORGET", -2, CmdFlags::WRITE, KeySpec::ONE, INTEGER),
    cmd(CommandId::JsonType, "JSON.TYPE", -2, RO_FAST, KeySpec::ONE, Documents),
    cmd(CommandId::JsonNumIncrBy, "JSON.NUMINCRBY", 4, W_OOM, KeySpec::ONE, OwnResult)
        .stores(ValueSpec::Computed),
    cmd(CommandId::JsonNumMultBy, "JSON.NUMMULTBY", 4, W_OOM, KeySpec::ONE, OwnResult)
        .stores(ValueSpec::Computed),
    cmd(CommandId::JsonStrAppend, "JSON.STRAPPEND", -3, W_OOM, KeySpec::ONE, OwnResult)
        .stores(ValueSpec::Computed),
    cmd(CommandId::JsonStrLen, "JSON.STRLEN", -2, RO_FAST, KeySpec::ONE, Documents),
    cmd(CommandId::JsonToggle, "JSON.TOGGLE", -2, W_FAST, KeySpec::ONE, OwnResult),
    cmd(CommandId::JsonClear, "JSON.CLEAR", -2, CmdFlags::WRITE, KeySpec::ONE, INTEGER),
    // ---- M3-S13/S14 · array + object ops, MERGE (ADR-0042 D7). Same
    // DENYOOM rule: growth denies under OOM; POP/TRIM free. ARRAPPEND
    // keeps the RedisJSON optional-path quirk (argv == 3 ⇒ legacy root),
    // so its arity floor is 3 like STRAPPEND.
    cmd(CommandId::JsonArrAppend, "JSON.ARRAPPEND", -3, W_OOM, KeySpec::ONE, OwnResult)
        .stores(ValueSpec::Computed),
    cmd(CommandId::JsonArrInsert, "JSON.ARRINSERT", -5, W_OOM, KeySpec::ONE, OwnResult)
        .stores(ValueSpec::Computed),
    cmd(CommandId::JsonArrIndex, "JSON.ARRINDEX", -4, CmdFlags::READONLY, KeySpec::ONE, Documents),
    cmd(CommandId::JsonArrLen, "JSON.ARRLEN", -2, RO_FAST, KeySpec::ONE, Documents),
    cmd(CommandId::JsonArrPop, "JSON.ARRPOP", -2, CmdFlags::WRITE, KeySpec::ONE, OwnResult),
    cmd(CommandId::JsonArrTrim, "JSON.ARRTRIM", 5, CmdFlags::WRITE, KeySpec::ONE, OwnResult),
    cmd(CommandId::JsonObjKeys, "JSON.OBJKEYS", -2, CmdFlags::READONLY, KeySpec::ONE, Documents),
    cmd(CommandId::JsonObjLen, "JSON.OBJLEN", -2, RO_FAST, KeySpec::ONE, Documents),
    cmd(CommandId::JsonMerge, "JSON.MERGE", 4, W_OOM, KeySpec::ONE, STATUS)
        .stores(ValueSpec::Computed),
    cmd(CommandId::JsonDebug, "JSON.DEBUG", 3, RO_FAST, KeySpec::SECOND, INTEGER),
];

/// Rows of the legacy registry, closed until its commands move to the
/// command table (ADR-0143 A1.5). A row more fails the build.
const LEGACY_ROWS: usize = 91;

const _: () = check_legacy_rows(&COMMANDS);

/// Refuses a legacy registry of any length but the one it closed at.
pub const fn check_legacy_rows(rows: &[CommandMeta]) {
    assert!(rows.len() == LEGACY_ROWS, "the legacy registry is closed at its row count");
}

// ---- Compile-time perfect hash ---------------------------------------------

const BUCKET_BITS: u32 = 9;
const BUCKETS: usize = 1 << BUCKET_BITS;
/// Longest command name in the registry (verified in `build_table`).
const MAX_NAME_LEN: usize = 16;
/// Multiply-mix constants found offline over the registry's hash words: a
/// name's bucket is `hash_words(pack_folded(name))`, that is `(w0 ·
/// HASH_MULTIPLIER_LO ^ w1 · HASH_MULTIPLIER_HI) >> (64 − BUCKET_BITS)` over
/// `fold_for_hash`'s two words `[w0, w1]`, and the const builder below
/// proves the pair collision-free at compile time, so a new command that
/// collides fails the build. Then search odd constant pairs until the
/// builder accepts one; the tree keeps no search tool, and any accepted pair
/// serves. When no pair is found, raise `BUCKET_BITS` (ADR-0042 D7), which
/// doubles the table (`BUCKETS` entries of one `Bucket` each) and keeps one
/// probe per lookup.
const HASH_MULTIPLIER_LO: u64 = 0x4C19_0974_F5FB_1CA9;
const HASH_MULTIPLIER_HI: u64 = 0x0AD3_0175_CBB3_C0C5;
/// The hash's case fold: bit 5 cleared in every byte (`a-z` → `A-Z`), so
/// every letter case of a name probes one bucket; zero padding stays zero.
/// The fold is lossy by design (`.` and 0x0E fold equal, a space folds to
/// zero): it only chooses the bucket, and the verify in [`lookup`] is exact.
const FOLD_MASK: u64 = 0xDFDF_DFDF_DFDF_DFDF;

/// Packs a name (≤ 16 bytes) into two little-endian words, zero-padded and
/// not folded: the byte order `lookup` loads its input in.
#[inline(always)]
const fn pack_raw(name: &[u8]) -> [u64; 2] {
    let mut words = [0u64; 2];
    let mut i = 0;
    while i < name.len() {
        words[i / 8] |= (name[i] as u64) << ((i % 8) * 8);
        i += 1;
    }
    words
}

/// The verify's mask over a name's raw words: every bit of every byte but
/// bit 5 of a byte that is an ASCII letter, where its two cases differ. A
/// non-letter byte and the zero padding are compared whole.
#[inline(always)]
const fn care_mask(name: &[u8]) -> [u64; 2] {
    let mut care = [!0u64; 2];
    let mut i = 0;
    while i < name.len() {
        if name[i].is_ascii_alphabetic() {
            care[i / 8] &= !(0x20u64 << ((i % 8) * 8));
        }
        i += 1;
    }
    care
}

/// The hash's input: the raw words with bit 5 cleared in every byte and the
/// length XORed into the high word. Build and probe both reach the hash
/// through this one function, so every letter case of a name lands in its
/// bucket.
#[inline(always)]
const fn fold_for_hash(raw: [u64; 2], len: usize) -> [u64; 2] {
    [raw[0] & FOLD_MASK, (raw[1] & FOLD_MASK) ^ len as u64]
}

/// A name's hash words. The registry's names pack to distinct pairs, which
/// a collision-free multiplier pair needs and `build_table` checks; other
/// inputs may share a name's pair, and the verify refuses them.
#[inline(always)]
const fn pack_folded(name: &[u8]) -> [u64; 2] {
    fold_for_hash(pack_raw(name), name.len())
}

#[inline(always)]
const fn hash_words(words: [u64; 2]) -> usize {
    bucket_of(words, BUCKET_BITS)
}

/// The bucket of a name's hash words in a table of `2^bits` buckets, `bits`
/// in 1 to 63. Both registries' tables reach the hash through it.
#[inline(always)]
const fn bucket_of(words: [u64; 2], bits: u32) -> usize {
    ((words[0].wrapping_mul(HASH_MULTIPLIER_LO) ^ words[1].wrapping_mul(HASH_MULTIPLIER_HI))
        >> (64 - bits)) as usize
}

/// One bucket of a table: a registry name's raw words, its care mask and
/// its length, precomputed so the verify reads the probed entry alone, and
/// its row. An empty bucket has length 0, which no probed input has, and
/// no row.
#[derive(Debug)]
struct Bucket<R: 'static> {
    name: [u64; 2],
    care: [u64; 2],
    len: u8,
    row: Option<&'static R>,
}

impl<R> Bucket<R> {
    const EMPTY: Bucket<R> = Bucket { name: [0; 2], care: [0; 2], len: 0, row: None };

    /// The bucket of `name`, which a registry names `row`.
    const fn of(name: &[u8], row: &'static R) -> Bucket<R> {
        assert!(name.len() <= MAX_NAME_LEN, "command name exceeds MAX_NAME_LEN");
        // Exact: the assert above bounds the length by MAX_NAME_LEN.
        let len = name.len() as u8;
        Bucket { name: pack_raw(name), care: care_mask(name), len, row: Some(row) }
    }

    /// The verify: `Some(row)` exactly when the input of `len` bytes, whose
    /// zero-padded little-endian words are `raw`, is this bucket's name in
    /// some letter case. The length first, then the bytes: where the name
    /// has a letter, the input's byte may differ from it in the case bit
    /// alone; every other byte, the zero padding included, must be equal.
    /// An empty bucket has length 0, which no probed input has.
    #[inline(always)]
    fn resolve(&self, raw: [u64; 2], len: usize) -> Option<&'static R> {
        let differ =
            ((raw[0] ^ self.name[0]) & self.care[0]) | ((raw[1] ^ self.name[1]) & self.care[1]);
        if len != usize::from(self.len) || differ != 0 {
            return None;
        }
        self.row
    }
}

/// `bucket → Bucket`, built at compile time. Collisions fail the build.
static TABLE: [Bucket<CommandMeta>; BUCKETS] = build_table();

const fn build_table() -> [Bucket<CommandMeta>; BUCKETS] {
    let mut table = [const { Bucket::EMPTY }; BUCKETS];
    let mut i = 0;
    while i < COMMANDS.len() {
        let name = COMMANDS[i].name.as_bytes();
        let entry = Bucket::of(name, &COMMANDS[i]);
        let bucket = hash_words(pack_folded(name));
        assert!(table[bucket].row.is_none(), "perfect-hash collision — re-search the multipliers");
        table[bucket] = entry;
        i += 1;
    }
    table
}

/// Case-insensitive O(1) command lookup: `Some(row)` exactly when `name`
/// equals a registry name under ASCII case folding of letters — the same
/// length, and byte for byte equal with `a`–`z` read as `A`–`Z`. `None` for
/// anything not in the registry. One ≤ 16-byte copy, two multiplies, one
/// probe, then the length and the care-masked bytes.
#[inline]
pub fn lookup(name: &[u8]) -> Option<&'static CommandMeta> {
    let len = name.len();
    if len == 0 || len > MAX_NAME_LEN {
        return None;
    }
    let mut padded = [0u8; 16];
    // Fixed-length arms: each lowers to plain register loads. A
    // runtime-length `copy_from_slice` lowered to a memcpy call that
    // dominated the whole probe (measured on Raptor Lake, see the wire
    // bench artifact).
    match len {
        1 => padded[..1].copy_from_slice(name),
        2 => padded[..2].copy_from_slice(name),
        3 => padded[..3].copy_from_slice(name),
        4 => padded[..4].copy_from_slice(name),
        5 => padded[..5].copy_from_slice(name),
        6 => padded[..6].copy_from_slice(name),
        7 => padded[..7].copy_from_slice(name),
        8 => padded[..8].copy_from_slice(name),
        9 => padded[..9].copy_from_slice(name),
        10 => padded[..10].copy_from_slice(name),
        11 => padded[..11].copy_from_slice(name),
        12 => padded[..12].copy_from_slice(name),
        13 => padded[..13].copy_from_slice(name),
        14 => padded[..14].copy_from_slice(name),
        15 => padded[..15].copy_from_slice(name),
        _ => padded.copy_from_slice(name),
    }
    let raw = [
        u64::from_le_bytes(padded[..8].try_into().expect("8 bytes")),
        u64::from_le_bytes(padded[8..].try_into().expect("8 bytes")),
    ];
    // Nothing else that shares a name's hash words — a longer spelling whose
    // added bytes fold away, a non-letter one bit 5 off — resolves.
    TABLE[hash_words(fold_for_hash(raw, len))].resolve(raw, len)
}

// ---- Key extraction ----------------------------------------------------------

/// Iterator over the key arguments of one parsed command, driven purely by
/// the [`KeySpec`] — never per-command ad-hoc parsing.
#[derive(Debug)]
pub struct KeyIter<'v, 'a> {
    argv: &'v ArgvRef<'a>,
    next: usize,
    last: usize,
    step: usize,
}

impl<'a> Iterator for KeyIter<'_, 'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        if self.step == 0 || self.next > self.last || self.next >= self.argv.len() {
            return None;
        }
        let key = self.argv.arg(self.next);
        self.next += self.step;
        Some(key)
    }
}

/// The key spec the router reads for one parsed command: the registry row,
/// or the subcommand-scoped row for the commands whose key position
/// depends on argv[1] (ADR-0104). `subcommand` is argv[1] when present.
///
/// Exactly one command has a scoped row today. `DEBUG` copies Redis's
/// keyless table row, but Redis never routes; here `DEBUG OBJECT <key>`
/// addresses argv[2] like its sibling `OBJECT ENCODING <key>`, while
/// `SLEEP <secs>` / `JMAP` / `SET-ACTIVE-EXPIRE <0|1>` address nothing —
/// so `DEBUG SLEEP 0.5` must never route on the bytes `"0.5"`. Every
/// consumer of key positions (`extract_keys`, the plane's owner pass,
/// `COMMAND GETKEYS`) reads this function, never `meta.keys` directly:
/// review of 2026-08-30, L12-01 was two notions of a command's keys
/// disagreeing about one argv shape (the last member of C1's class).
#[inline]
#[allow(clippy::wildcard_enum_match_arm, reason = "ADR-0143: column key_spec")]
pub fn key_spec(meta: &CommandMeta, subcommand: Option<&[u8]>) -> KeySpec {
    match meta.id {
        CommandId::Debug => match subcommand {
            Some(sub) if sub.eq_ignore_ascii_case(b"OBJECT") => KeySpec::SECOND,
            _ => KeySpec::NONE,
        },
        _ => meta.keys,
    }
}

/// What a command addresses in the connection's selected keyspace (the
/// numbered database or the named namespace an `INF.NS USE` bound). The
/// plane's namespace-bound dispatch reads this to decide which commands
/// the namespace's engine arm must see and which execute the same
/// whatever the connection selected (ADR-0108; review of 2026-08-30,
/// batch-8 residual: a tiered-bound connection answered `PING`, `ECHO`,
/// `CLIENT`, `INFO`, … with "not supported on tiered namespaces" because
/// every command the string family did not name fell into the tiered
/// arm's refusal — a limitation recorded where a class was missing).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum KeyspaceScope {
    /// Nothing in the keyspace: connection or node state (`PING`, `HELLO`,
    /// `INFO`, `CLIENT`, `CONFIG GET`, `INF.NS LIST`, pub/sub, …). Such a
    /// command executes identically on every binding.
    None,
    /// The keys its [`key_spec`] names (`GET`, `MSET`, `DEBUG OBJECT`).
    Keys,
    /// The whole selected keyspace without naming a key (`DBSIZE`, `KEYS`,
    /// `SCAN`, `RANDOMKEY`, `FLUSHDB`, `FLUSHALL`): the scatter programs.
    Whole,
}

/// The [`KeyspaceScope`] of one parsed command. `subcommand` is argv[1]
/// when present (the subcommand-scoped rows read it — ADR-0104). Total
/// over the registry: a row is `Whole` by membership in the fixed scatter
/// set, `Keys` when its scoped key spec names a position, `None`
/// otherwise — so a new registry row lands in a class by construction,
/// and the plane cannot leave it to a catch-all refusal.
#[inline]
pub fn keyspace_scope(meta: &CommandMeta, subcommand: Option<&[u8]>) -> KeyspaceScope {
    if matches!(
        meta.id,
        CommandId::Dbsize
            | CommandId::Keys
            | CommandId::Scan
            | CommandId::Randomkey
            | CommandId::Flushdb
            | CommandId::Flushall
    ) {
        return KeyspaceScope::Whole;
    }
    if key_spec(meta, subcommand).first == 0 { KeyspaceScope::None } else { KeyspaceScope::Keys }
}

/// Extracts the key slices of `argv` per [`key_spec`]. Robust against
/// malformed arity (an argv shorter than the spec yields fewer keys — arity
/// validation rejects the command separately).
pub fn extract_keys<'v, 'a>(meta: &CommandMeta, argv: &'v ArgvRef<'a>) -> KeyIter<'v, 'a> {
    let spec = key_spec(meta, (argv.len() > 1).then(|| argv.arg(1)));
    if spec.first == 0 || argv.is_empty() {
        return KeyIter { argv, next: 1, last: 0, step: 0 };
    }
    let last = if spec.last >= 0 {
        spec.last as usize
    } else {
        // Counting from the end: -1 = final argument.
        argv.len().saturating_sub(spec.last.unsigned_abs() as usize)
    };
    KeyIter { argv, next: usize::from(spec.first), last, step: usize::from(spec.step) }
}

/// Arity check per the Redis convention. `argc` includes the command name.
#[inline]
pub fn arity_ok(meta: &CommandMeta, argc: usize) -> bool {
    if meta.arity >= 0 {
        argc == meta.arity as usize
    } else {
        argc >= meta.arity.unsigned_abs() as usize
    }
}

#[allow(clippy::disallowed_types, reason = "test-only: std containers in test code (ADR-0163 D2)")]
#[cfg(test)]
mod tests {
    use super::*;

    /// A row the build evaluates: its refusal is a panic here, and an error
    /// of the build in the registry.
    fn built(row: impl FnOnce() -> CommandMeta + std::panic::UnwindSafe) -> Option<CommandMeta> {
        std::panic::catch_unwind(row).ok()
    }

    fn read(flags: CmdFlags, reply: ReplyClass) -> CommandMeta {
        cmd(COMMANDS[0].id, "GET", 2, flags, KeySpec::ONE, reply)
    }

    /// A row streams by its class and its option: a fixed shape only where
    /// an option answers the stored value, any other class as it is.
    #[test]
    fn a_fixed_row_streams_for_its_option_alone() {
        let with_option = ReadSpec::WithOption(b"GET");
        for &shape in FixedShape::ALL {
            let fixed = move |reads| read(CmdFlags::FAST, ReplyClass::Fixed(shape)).reads(reads);
            assert!(built(move || fixed(ReadSpec::None).streamed()).is_none(), "{shape:?}");
            assert!(built(move || fixed(ReadSpec::Value).streamed()).is_none(), "{shape:?}");
            let row = built(move || fixed(with_option).streamed()).expect("its option's value");
            assert_eq!(row.flags, CmdFlags::FAST | CmdFlags::STREAMED);
            assert_eq!((row.reply, row.reads), (ReplyClass::Fixed(shape), with_option));
        }
        for (reply, flags) in PAST_A_CHUNK {
            let row = built(move || read(flags, reply).streamed()).expect("streams");
            assert_eq!(row.flags, flags | CmdFlags::STREAMED);
            assert_eq!(row.reply, reply);
        }
    }

    /// The classes that may pass a chunk, each with the flag it owes.
    const PAST_A_CHUNK: [(ReplyClass, CmdFlags); 9] = [
        (ReplyClass::Value, CmdFlags::READONLY),
        (ReplyClass::Values, CmdFlags::READONLY),
        (ReplyClass::Documents, CmdFlags::READONLY),
        (ReplyClass::Enumeration, CmdFlags::READONLY),
        (ReplyClass::OwnResult, CmdFlags::WRITE),
        (ReplyClass::Argv, CmdFlags::NONE),
        (ReplyClass::Confirmation, CmdFlags::NONE),
        (ReplyClass::Generated, CmdFlags::NONE),
        (ReplyClass::Page, CmdFlags::NONE),
    ];

    /// A write's own result and a read's stored bytes take their row's flag
    /// (ADR-0249 D9); a class that is neither takes any.
    #[test]
    fn a_class_and_its_rows_flag_agree() {
        for (reply, owed) in PAST_A_CHUNK {
            for flags in [CmdFlags::FAST, CmdFlags::READONLY, CmdFlags::WRITE] {
                let admitted = built(move || read(flags, reply)).is_some();
                assert_eq!(admitted, flags.contains(owed), "{reply:?} with {flags:?}");
            }
        }
    }

    /// A write that bore `READONLY` would stream under a read hold, which a
    /// cap may take once the effect is applied: no class admits the pair.
    #[test]
    fn a_row_is_never_read_only_and_a_write() {
        let both = CmdFlags::READONLY.union(CmdFlags::WRITE);
        for (reply, _) in PAST_A_CHUNK {
            assert!(built(move || read(both, reply)).is_none(), "{reply:?}");
        }
        for &shape in FixedShape::ALL {
            let fixed = ReplyClass::Fixed(shape);
            assert!(built(move || read(both, fixed)).is_none(), "{shape:?}");
        }
    }

    #[test]
    fn a_row_states_no_streamed_flag_by_hand() {
        assert!(built(|| read(CmdFlags::STREAMED, ReplyClass::Argv)).is_none());
        let both = CmdFlags::READONLY.union(CmdFlags::STREAMED);
        assert!(built(move || read(both, ReplyClass::Value)).is_none());
    }

    /// The rows this build streams, each with a producer of its own.
    #[test]
    fn json_get_is_the_one_streamed_row() {
        let streamed = COMMANDS.iter().filter(|meta| meta.flags.contains(CmdFlags::STREAMED));
        let names: Vec<&str> = streamed.map(|meta| meta.name).collect();
        assert_eq!(names, ["JSON.GET"]);
    }

    #[test]
    fn every_command_resolves_in_any_case() {
        for meta in &COMMANDS {
            let upper = meta.name.as_bytes();
            let lower = meta.name.to_ascii_lowercase();
            let mixed: Vec<u8> = upper
                .iter()
                .enumerate()
                .map(|(i, b)| if i % 2 == 0 { b.to_ascii_lowercase() } else { *b })
                .collect();
            for probe in [upper, lower.as_bytes(), &mixed] {
                let hit = lookup(probe)
                    .unwrap_or_else(|| panic!("{} failed to resolve from {probe:?}", meta.name));
                assert_eq!(hit.id, meta.id);
            }
        }
    }

    #[test]
    fn near_misses_do_not_resolve() {
        for probe in [
            &b"GETX"[..],
            b"GE",
            b"",
            b"PINGG",
            b"@ET",
            b"\x00\x00\x00",
            b"SETEXX",
            b"XCOMMAND",
            b"GETRANGEX",
            b"INCRBYFLOA",
            b"INCRBYFLOATT",
            b"PEXPIRETIMEX",
            b"INF.TAKEN",
            b"AAAAAAAAAAAAAAAAA", // 17 bytes — over MAX_NAME_LEN
            // Each shares a registry name's hash words, so it probes that
            // name's bucket and only the verify refuses it: added bytes that
            // fold to zero with a ninth byte that cancels the length change,
            // and a non-letter that differs from the name's byte in bit 5.
            b"PING    -",
            b"GET     *",
            b"SUBSCRIBF ",
            b"JSON\x0eGET",
            b"inf\x0ens",
            b"PING\0\0\0\0\r",
        ] {
            assert!(lookup(probe).is_none(), "{probe:?} must not resolve");
        }
    }

    /// The rule `lookup` serves, as the standard library states it: the
    /// registry row whose name equals the input under ASCII case folding.
    fn oracle(input: &[u8]) -> Option<CommandId> {
        COMMANDS.iter().find(|m| m.name.as_bytes().eq_ignore_ascii_case(input)).map(|m| m.id)
    }

    /// The spelling one byte longer than `name` that packs to the name's
    /// hash words. A name of at most 8 bytes is padded to 8 with `fill`
    /// (a space or NUL: both fold to zero) and followed by the byte that
    /// cancels the length change in the high word; a longer name changes
    /// its ninth byte by the length change and gains a trailing `fill`.
    fn length_twin(name: &[u8], fill: u8) -> Vec<u8> {
        let len = name.len();
        let mut twin = name.to_vec();
        if len <= 8 {
            twin.resize(8, fill);
            // The high word held the length alone; a space keeps bit 5 set.
            let cancel = u8::try_from(len ^ 9).expect("a short name") | (fill & 0x20);
            twin.push(cancel);
        } else {
            twin[8] ^= u8::try_from(len ^ (len + 1)).expect("a name is at most 16 bytes");
            twin.push(fill);
        }
        twin
    }

    /// `name` with each `.` replaced by 0x0E, which differs from it in bit 5
    /// alone; `None` for a name with no `.`.
    fn bit5_twin(name: &[u8]) -> Option<Vec<u8>> {
        name.contains(&b'.')
            .then(|| name.iter().map(|&b| if b == b'.' { 0x0E } else { b }).collect())
    }

    /// Upper, lower and alternating case, then each letter flipped alone.
    fn case_spellings(name: &[u8]) -> Vec<Vec<u8>> {
        let mut spellings = vec![
            name.to_vec(),
            name.to_ascii_lowercase(),
            name.iter()
                .enumerate()
                .map(|(i, b)| if i % 2 == 0 { b.to_ascii_lowercase() } else { *b })
                .collect(),
        ];
        for (i, b) in name.iter().enumerate().filter(|(_, b)| b.is_ascii_alphabetic()) {
            let mut flipped = name.to_vec();
            flipped[i] = b ^ 0x20;
            spellings.push(flipped);
        }
        spellings
    }

    /// Each position replaced by each substitute; then the name one byte
    /// shorter, and one byte longer by each fixed substitute.
    fn substitutions_and_lengths(name: &[u8]) -> Vec<Vec<u8>> {
        const FIXED: [u8; 5] = [0x00, 0x20, 0x0D, 0x0A, 0xFF];
        let mut spellings = Vec::new();
        for (i, &b) in name.iter().enumerate() {
            for substitute in [b ^ 0x20, 0x80 | b, b ^ 0x01].into_iter().chain(FIXED) {
                let mut changed = name.to_vec();
                changed[i] = substitute;
                spellings.push(changed);
            }
        }
        spellings.push(name[..name.len() - 1].to_vec());
        for extra in FIXED {
            let mut longer = name.to_vec();
            longer.push(extra);
            spellings.push(longer);
        }
        spellings
    }

    /// Every spelling class a lossy verify confuses, judged against the
    /// oracle: the case spellings resolve; the length twins (space and NUL
    /// fill), the bit-5 twins, the substitutions, the lengths one off, the
    /// bounds and the NUL extensions (each name and 1 to `MAX_NAME_LEN - len`
    /// NUL bytes, which share the name's raw words) resolve only where the
    /// oracle says, each judged through `lookup`. Each twin is checked
    /// to pack to its name's hash words first, so a drifted generator reads
    /// red instead of proving nothing.
    #[test]
    fn lookup_agrees_with_case_insensitive_equality_on_every_spelling_class() {
        assert_eq!(oracle(b"ping"), Some(CommandId::Ping));
        assert_eq!(oracle(b"PING    -"), None);
        let mut spellings = Vec::new();
        for meta in &COMMANDS {
            let name = meta.name.as_bytes();
            let twins = [length_twin(name, b' '), length_twin(name, 0)];
            for twin in twins.into_iter().chain(bit5_twin(name)) {
                assert_eq!(pack_folded(&twin), pack_folded(name), "{twin:?} is no twin");
                spellings.push(twin);
            }
            spellings.extend(case_spellings(name));
            spellings.extend(substitutions_and_lengths(name));
        }
        // The bounds: empty; a name padded with spaces to the longest a name
        // may be, and one byte past it; eight spaces and the byte that folds
        // the length away, whose hash words are (0, 0).
        let mut padded = b"PING".to_vec();
        padded.resize(MAX_NAME_LEN, b' ');
        let over = [padded.as_slice(), b"P"].concat();
        spellings.extend([Vec::new(), padded, over, b"        \x09".to_vec()]);
        // The NUL extensions: each name and 1 to `MAX_NAME_LEN - len` NUL
        // bytes, which share the name's raw words.
        for meta in &COMMANDS {
            let name = meta.name.as_bytes();
            for len in name.len() + 1..=MAX_NAME_LEN {
                let mut extended = name.to_vec();
                extended.resize(len, 0);
                spellings.push(extended);
            }
        }
        let wrong: Vec<&Vec<u8>> =
            spellings.iter().filter(|s| lookup(s).map(|m| m.id) != oracle(s)).collect();
        let distinct: std::collections::HashSet<&Vec<u8>> = wrong.iter().copied().collect();
        assert!(
            wrong.is_empty(),
            "{} of {} spellings disagree with the oracle ({} distinct), first {:?}",
            wrong.len(),
            spellings.len(),
            distinct.len(),
            &wrong[..wrong.len().min(4)]
        );
    }

    /// A NUL extension of a name (the name and 1 to `MAX_NAME_LEN - len`
    /// NUL bytes) has the name's raw words, so only the length tells them
    /// apart. The length is mixed into the hash and no such input probes
    /// its name's bucket in this table, so `lookup` cannot reach the case:
    /// the probe is built here, on the name's own bucket, and the verify
    /// must refuse it.
    #[test]
    fn the_verify_refuses_a_nul_extension_on_its_names_bucket() {
        for meta in &COMMANDS {
            let name = meta.name.as_bytes();
            let bucket = &TABLE[hash_words(pack_folded(name))];
            let row = bucket.resolve(pack_raw(name), name.len()).map(|m| m.id);
            assert_eq!(row, Some(meta.id), "{} resolves on its bucket", meta.name);
            for len in name.len() + 1..=MAX_NAME_LEN {
                let extension = bucket.resolve(pack_raw(name), len);
                assert!(extension.is_none(), "{} and {} NUL bytes", meta.name, len - name.len());
            }
        }
    }

    #[test]
    fn registry_ids_are_unique_and_table_is_perfect() {
        // The const builder already fails the build on collision; assert the
        // runtime view agrees and ids are distinct.
        let mut seen = std::collections::HashSet::new();
        for meta in &COMMANDS {
            assert!(seen.insert(meta.id), "duplicate id {:?}", meta.id);
            assert_eq!(lookup(meta.name.as_bytes()).expect("resolves").id, meta.id);
        }
    }

    /// ADR-0108: every registry row has exactly one keyspace scope, the
    /// `Whole` set is the scatter set and nothing else, and `None` means
    /// "no key position" — the property the plane's namespace-bound
    /// dispatch relies on. Iterates the table so a new row cannot land
    /// unclassified (review of 2026-08-30, Theme 3: assert the class,
    /// not one command).
    #[test]
    fn every_command_has_one_keyspace_scope() {
        let whole: &[CommandId] = &[
            CommandId::Dbsize,
            CommandId::Keys,
            CommandId::Scan,
            CommandId::Randomkey,
            CommandId::Flushdb,
            CommandId::Flushall,
        ];
        let mut none = 0;
        let mut keys = 0;
        for meta in &COMMANDS {
            let scope = keyspace_scope(meta, None);
            if whole.contains(&meta.id) {
                assert_eq!(scope, KeyspaceScope::Whole, "{}", meta.name);
                assert_eq!(meta.keys, KeySpec::NONE, "{} names no key position", meta.name);
                continue;
            }
            match scope {
                KeyspaceScope::Whole => panic!("{} is not a scatter program", meta.name),
                KeyspaceScope::Keys => {
                    assert_ne!(meta.keys.first, 0, "{}", meta.name);
                    keys += 1;
                }
                KeyspaceScope::None => {
                    assert_eq!(meta.keys, KeySpec::NONE, "{}", meta.name);
                    none += 1;
                }
            }
        }
        assert_eq!(none + keys + whole.len(), COMMANDS.len());
        // The subcommand-scoped row (ADR-0104): `DEBUG OBJECT` addresses a
        // key, every other `DEBUG` form addresses nothing.
        let debug = lookup(b"DEBUG").expect("registered");
        assert_eq!(keyspace_scope(debug, Some(b"OBJECT")), KeyspaceScope::Keys);
        assert_eq!(keyspace_scope(debug, Some(b"object")), KeyspaceScope::Keys);
        assert_eq!(keyspace_scope(debug, Some(b"SLEEP")), KeyspaceScope::None);
        assert_eq!(keyspace_scope(debug, None), KeyspaceScope::None);
        // The connection-level rows the batch-8 residual named.
        for name in [&b"PING"[..], b"ECHO", b"HELLO", b"QUIT", b"CLIENT", b"INFO", b"COMMAND"] {
            let meta = lookup(name).expect("registered");
            assert_eq!(keyspace_scope(meta, None), KeyspaceScope::None, "{}", meta.name);
        }
    }

    /// Every row that may refuse for memory, so may grow a key, states where the
    /// value it stores comes from (ADR-0255 D2). Each place is an argument the
    /// row's arity admits, no key's, and an owner alone sizes two of the writes.
    #[test]
    fn every_growing_write_states_the_argument_it_stores() {
        let (mut stores, mut sized_by_owner) = (0, 0);
        for meta in &COMMANDS {
            let place = match meta.value {
                ValueSpec::None | ValueSpec::Computed => {
                    let grows = meta.flags.contains(CmdFlags::DENYOOM);
                    let stated = meta.value == ValueSpec::Computed;
                    assert_eq!(grows, stated, "{} does not state what it stores", meta.name);
                    continue;
                }
                ValueSpec::EachPair => {
                    assert_eq!(meta.keys, KeySpec::PAIRS, "{}", meta.name);
                    2
                }
                ValueSpec::Whole(at) | ValueSpec::Suffix(at) | ValueSpec::Patch(at) => {
                    assert_eq!(meta.keys, KeySpec::ONE, "{}", meta.name);
                    at
                }
            };
            assert!(meta.flags.contains(CmdFlags::WRITE), "{} is no write", meta.name);
            assert!((2..meta.arity.unsigned_abs().max(3)).contains(&place), "{}", meta.name);
            stores += 1;
            sized_by_owner += u32::from(!meta.value.sized_by_arguments());
        }
        assert_eq!((stores, sized_by_owner), (10, 2));
    }

    /// One row alone is staged from its arguments, and only with no option.
    #[test]
    fn a_plain_set_is_the_set_of_a_key_and_a_value() {
        let plain = |meta: &&CommandMeta| {
            arity_ok(meta, 3) && meta.plain_set(&[b"c", b"k", b"v"]).is_some()
        };
        let plain: Vec<&CommandMeta> = COMMANDS.iter().filter(plain).collect();
        let [set] = plain[..] else { panic!("not one row: {plain:?}") };
        assert_eq!(set.name, "SET");
        assert_eq!(set.plain_set(&[b"SET", b"k", b"v"]), Some((&b"k"[..], &b"v"[..])));
        for argv in [&[&b"SET"[..], b"k", b"v", b"NX"][..], &[b"SET", b"k"], &[b"SET"], &[]] {
            assert_eq!(set.plain_set(argv), None, "{argv:?}");
        }
    }

    /// A row over a string's key that does not say it needs the value is one of
    /// these, which ask for the record's place, length or deadline, or write
    /// without the old value (ADR-0255 D3). The owner asserts the other side:
    /// what reads an extent there said so.
    #[test]
    fn a_row_that_needs_its_keys_value_states_it() {
        let silent = COMMANDS.iter().filter(|meta| {
            meta.keys != KeySpec::NONE
                && meta.reads == ReadSpec::None
                && meta.value.sized_by_arguments()
                && !meta.name.starts_with("JSON.")
        });
        let silent: Vec<&str> = silent.map(|meta| meta.name).collect();
        let whole = "SETNX SETEX PSETEX MSET MSETNX";
        let record = "DEL EXISTS TYPE STRLEN EXPIRE PEXPIRE TTL PTTL PERSIST TOUCH UNLINK OBJECT \
                      EXPIREAT PEXPIREAT EXPIRETIME PEXPIRETIME";
        // No tiered namespace serves a move (`tiered::run_command`).
        let moves = "RENAME RENAMENX COPY INF.TAKE INF.PEEK INF.PUT";
        for name in &silent {
            let known = [whole, record, moves].iter().any(|row| row.split(' ').any(|n| n == *name));
            assert!(known, "{name} does not state whether it needs its key's value");
        }
        let reads = |line: &str| {
            let argv: Vec<&[u8]> = line.split(' ').map(str::as_bytes).collect();
            let row = COMMANDS.iter().find(|meta| meta.name.as_bytes() == argv[0]);
            row.expect("a registered name").reads.of_value(&argv)
        };
        assert!(reads("GET k") && reads("INCR k") && !reads("STRLEN k"));
        assert!(reads("SET k v EX 9 get") && reads("SET k v GET") && !reads("SET k v"));
        assert!(!reads("SET GET GET") && !reads("SETNX k GET"));
    }

    #[test]
    fn pair_and_two_key_specs_extract_correct_keys() {
        use crate::parser::{ConnParser, Parsed, ParserLimits};
        type Case = (&'static [&'static [u8]], &'static [&'static [u8]]);
        let cases: &[Case] = &[
            (&[b"MSET", b"k1", b"v1", b"k2", b"v2"], &[b"k1", b"k2"]),
            (&[b"RENAME", b"src", b"dst"], &[b"src", b"dst"]),
            (&[b"COPY", b"src", b"dst", b"REPLACE"], &[b"src", b"dst"]),
            (&[b"OBJECT", b"ENCODING", b"key"], &[b"key"]),
            (&[b"OBJECT", b"HELP"], &[]),
            (&[b"MGET", b"a", b"b", b"c"], &[b"a", b"b", b"c"]),
        ];
        for (parts, want) in cases {
            let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
            for p in *parts {
                wire.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
                wire.extend_from_slice(p);
                wire.extend_from_slice(b"\r\n");
            }
            let mut parser = ConnParser::new(ParserLimits::default());
            let mut iter = parser.feed(&wire);
            let Some(Parsed::Command(argv)) = iter.next() else { panic!("one command") };
            let meta = lookup(parts[0]).expect("registered");
            let keys: Vec<&[u8]> = extract_keys(meta, &argv).collect();
            assert_eq!(&keys, want, "{}", meta.name);
        }
    }
}

//! The M0-S15 command × edge-case matrix. Each case is one command sent to
//! both engines in script order (state accumulates within a script).
//!
//! `Check` declares how the two replies are compared:
//! - `ByteExact` — the default and the point of the harness.
//! - `IntWithin(ms)` — timing-dependent integer replies (live `PTTL`).
//! - `SkipDiff` — documented deviations (`HELLO`/`INFO`/`COMMAND` payloads,
//!   record-format bounds). The candidate must still produce a *parseable*
//!   reply; the deviation list is the L8 honesty ledger, not an excuse pile.

// nextest-stall-default: the `INF.NS CREATE hot … MEM-BUDGET 64mb` row makes a
// tiered namespace that no case binds or writes (the planeless candidate
// refuses it; a real node creates it empty): no write reaches its window
// (ADR-0053 D4), so the stall bound is never read.

/// Comparison mode for one case.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Check {
    ByteExact,
    /// One command producing N frames on the connection (pub/sub
    /// confirmations per channel, self-delivery push + reply): the
    /// concatenation of all N is compared byte-exact (M1-S12).
    Frames(usize),
    /// Both replies are RESP integers within `0` ± tolerance of each other.
    IntWithin(i64),
    /// Replies differ by design; both must frame-parse.
    SkipDiff(&'static str),
    /// `*N` of bulks compared as sets — element order is engine-defined
    /// (`KEYS`: home-group order vs dict order), the set is the guarantee
    /// (review 2026-08-30, F-L19-10).
    SetEqual,
    /// A cursor walk: the case is the first page; the harness follows each
    /// engine's own cursor until `0` and compares the union of every page
    /// as a set. Cursor bytes are engine-internal; the enumerated set is
    /// the guarantee (F-L19-10).
    ScanWalk,
    /// A random draw: nil on both engines, or the candidate's bulk is a
    /// member of the oracle's `KEYS *` set and the oracle drew a bulk too
    /// (`RANDOMKEY` — F-L19-10).
    MemberOfKeys,
}

impl Check {
    /// Whether this case compares against the oracle (feeds the
    /// declared-`full` enforcement in the generated matrix — M1-S13).
    pub fn compared(self) -> bool {
        !matches!(self, Check::SkipDiff(_))
    }
}

/// One scripted command.
pub struct Case {
    pub argv: &'static [&'static str],
    pub check: Check,
}

const fn c(argv: &'static [&'static str]) -> Case {
    Case { argv, check: Check::ByteExact }
}

const fn frames(argv: &'static [&'static str], n: usize) -> Case {
    Case { argv, check: Check::Frames(n) }
}

const fn skip(argv: &'static [&'static str], why: &'static str) -> Case {
    Case { argv, check: Check::SkipDiff(why) }
}

const fn set_equal(argv: &'static [&'static str]) -> Case {
    Case { argv, check: Check::SetEqual }
}

const fn scan_walk(argv: &'static [&'static str]) -> Case {
    Case { argv, check: Check::ScanWalk }
}

const fn member_of_keys(argv: &'static [&'static str]) -> Case {
    Case { argv, check: Check::MemberOfKeys }
}

/// 130 bytes — two past the oracle's 128-byte argument/name budget, so a
/// case using it sees the truncation and not just the copy (C6).
const LONG_ARG: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\
     AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

/// The v0 script. Order matters: later cases read state earlier ones wrote.
pub static MATRIX: &[Case] = &[
    // --- PING / ECHO ---
    c(&["PING"]),
    c(&["PING", "hello world"]),
    c(&["PING", "a", "b"]),
    c(&["ECHO", "payload"]),
    c(&["ECHO"]),
    c(&["ECHO", "a", "b"]),
    c(&["ping"]), // case-insensitive dispatch
    // --- GET / SET basics ---
    c(&["GET", "missing"]),
    c(&["GET"]),
    c(&["SET", "k1", "v1"]),
    c(&["GET", "k1"]),
    c(&["SET", "k1"]),
    c(&["SET", "k1", "v2"]),
    c(&["GET", "k1"]),
    c(&["SET", "", "empty-key"]),
    c(&["GET", ""]),
    c(&["SET", "bin", "a\r\nb\x00c"]),
    c(&["GET", "bin"]),
    // --- SET NX/XX/GET/KEEPTTL ---
    c(&["SET", "k1", "nx-loses", "NX"]),
    c(&["GET", "k1"]),
    c(&["SET", "fresh", "nx-wins", "NX"]),
    c(&["GET", "fresh"]),
    c(&["SET", "fresh", "xx-wins", "XX"]),
    c(&["SET", "ghost", "xx-loses", "XX"]),
    c(&["GET", "ghost"]),
    c(&["SET", "k1", "v3", "GET"]),
    c(&["SET", "ghost2", "v", "GET"]),
    c(&["SET", "k1", "nx-get", "NX", "GET"]),
    c(&["SET", "k1", "v4", "EX", "100"]),
    c(&["TTL", "k1"]),
    c(&["SET", "k1", "v5", "KEEPTTL"]),
    c(&["TTL", "k1"]),
    c(&["SET", "k1", "v6"]),
    c(&["TTL", "k1"]),
    c(&["SET", "k1", "v", "EX", "0"]),
    c(&["SET", "k1", "v", "EX", "-5"]),
    c(&["SET", "k1", "v", "PX", "notanint"]),
    c(&["SET", "k1", "v", "EX", "10", "KEEPTTL"]),
    c(&["SET", "k1", "v", "NX", "XX"]),
    c(&["SET", "k1", "v", "BOGUSOPT"]),
    // Batch 52 (review 2026-08-30, L13): Redis's option-family rule — a
    // repeat is accepted (last value wins), only a conflict is a syntax
    // error; PERSIST is GETEX-only.
    c(&["SET", "k1", "v", "NX", "NX"]),
    c(&["SET", "k1", "v7", "XX", "XX"]),
    c(&["GET", "k1"]),
    c(&["SET", "k1", "v", "EX", "100", "EX", "200"]),
    c(&["TTL", "k1"]),
    c(&["SET", "k1", "v", "EX", "10", "PX", "20"]),
    c(&["SET", "k1", "v", "EXAT", "1", "EX", "10"]),
    c(&["SET", "k1", "v8", "KEEPTTL", "KEEPTTL"]),
    c(&["TTL", "k1"]),
    c(&["SET", "k1", "v", "KEEPTTL", "EX", "10"]),
    c(&["SET", "k1", "v", "PERSIST"]),
    c(&["SET", "k1", "v9", "GET", "GET"]),
    c(&["SET", "k1", "v6"]),
    // --- SETNX / SETEX / PSETEX ---
    c(&["SETNX", "k1", "loses"]),
    c(&["SETNX", "newnx", "wins"]),
    c(&["SETEX", "se", "100", "v"]),
    c(&["TTL", "se"]),
    c(&["SETEX", "se", "0", "v"]),
    c(&["SETEX", "se", "-1", "v"]),
    c(&["SETEX", "se", "nope", "v"]),
    c(&["PSETEX", "pse", "100000", "v"]),
    c(&["PSETEX", "pse", "0", "v"]),
    // --- GETSET / GETDEL ---
    c(&["GETSET", "k1", "swapped"]),
    c(&["GETSET", "brandnew", "v"]),
    c(&["GETDEL", "brandnew"]),
    c(&["GETDEL", "brandnew"]),
    c(&["GET", "brandnew"]),
    // --- DEL / EXISTS ---
    c(&["SET", "d1", "x"]),
    c(&["SET", "d2", "x"]),
    c(&["DEL", "d1", "d2", "d3"]),
    c(&["DEL", "d1"]),
    c(&["SET", "e1", "x"]),
    c(&["EXISTS", "e1", "e1", "nope", "e1"]),
    c(&["EXISTS", "nope"]),
    // --- TYPE ---
    c(&["TYPE", "e1"]),
    c(&["TYPE", "missingtype"]),
    // --- INCR family ---
    c(&["INCR", "ctr"]),
    c(&["INCR", "ctr"]),
    c(&["DECR", "ctr"]),
    c(&["INCRBY", "ctr", "41"]),
    c(&["DECRBY", "ctr", "2"]),
    c(&["INCRBY", "ctr", "-40"]),
    c(&["INCRBY", "ctr", "notanint"]),
    c(&["SET", "notnum", "abc"]),
    c(&["INCR", "notnum"]),
    c(&["SET", "padded", "007"]),
    c(&["INCR", "padded"]),
    c(&["SET", "big", "9223372036854775807"]),
    c(&["INCR", "big"]),
    c(&["SET", "small", "-9223372036854775808"]),
    c(&["DECR", "small"]),
    c(&["DECRBY", "ctr", "-9223372036854775808"]),
    c(&["SET", "negzero", "-0"]),
    c(&["INCR", "negzero"]),
    // --- APPEND / STRLEN ---
    c(&["APPEND", "app", "hello"]),
    c(&["APPEND", "app", " world"]),
    c(&["GET", "app"]),
    c(&["STRLEN", "app"]),
    c(&["STRLEN", "missinglen"]),
    // --- EXPIRE / PEXPIRE / TTL / PTTL / PERSIST ---
    c(&["SET", "ex1", "v"]),
    c(&["EXPIRE", "ex1", "100"]),
    c(&["TTL", "ex1"]),
    Case { argv: &["PTTL", "ex1"], check: Check::IntWithin(100) },
    c(&["EXPIRE", "missing", "100"]),
    c(&["TTL", "missing"]),
    c(&["PTTL", "missing"]),
    c(&["SET", "noex", "v"]),
    c(&["TTL", "noex"]),
    c(&["PTTL", "noex"]),
    c(&["EXPIRE", "noex", "50", "NX"]),
    c(&["EXPIRE", "noex", "100", "NX"]),
    c(&["EXPIRE", "noex", "100", "XX"]),
    c(&["EXPIRE", "noex", "50", "GT"]),
    c(&["EXPIRE", "noex", "200", "GT"]),
    c(&["EXPIRE", "noex", "300", "LT"]),
    c(&["EXPIRE", "noex", "100", "LT"]),
    c(&["SET", "fresh2", "v"]),
    c(&["EXPIRE", "fresh2", "100", "GT"]),
    c(&["TTL", "fresh2"]),
    c(&["EXPIRE", "fresh2", "100", "LT"]),
    c(&["TTL", "fresh2"]),
    c(&["SET", "fresh3", "v"]),
    c(&["EXPIRE", "fresh3", "100", "XX", "LT"]),
    c(&["TTL", "fresh3"]),
    c(&["EXPIRE", "fresh3", "100", "NX", "GT"]),
    c(&["EXPIRE", "fresh3", "100", "GT", "LT"]),
    c(&["EXPIRE", "fresh3", "100", "WAT"]),
    c(&["EXPIRE", "fresh3", "notanint"]),
    c(&["SET", "doomed", "v"]),
    c(&["EXPIRE", "doomed", "-1"]),
    c(&["EXISTS", "doomed"]),
    c(&["SET", "pdoomed", "v"]),
    c(&["PEXPIRE", "pdoomed", "0"]),
    c(&["EXISTS", "pdoomed"]),
    c(&["SET", "per", "v", "EX", "100"]),
    c(&["PERSIST", "per"]),
    c(&["TTL", "per"]),
    c(&["PERSIST", "per"]),
    c(&["PERSIST", "missing"]),
    // --- arity / unknown command shapes ---
    c(&["STRLEN"]),
    c(&["STRLEN", "a", "b"]),
    c(&["INCR"]),
    c(&["TTL"]),
    c(&["NOSUCHCOMMAND"]),
    c(&["NOSUCHCOMMAND", "arg1", "arg2"]),
    // Only a registry name resolves, in any letter case. Each of these
    // shares a name's hash words and is still unknown: added bytes that
    // fold to zero with a ninth byte that cancels the length change, and a
    // non-letter that differs from the name's byte in bit 5 alone.
    c(&["PING    -"]),
    c(&["GET     *", "twin"]),
    c(&["SUBSCRIBF "]),
    c(&["JSON\x0eGET", "twin"]),
    c(&["inf\x0ens"]),
    // --- C6 (review 2026-08-30): client bytes inside a line-framed reply ---
    // The unknown-command reply quotes the name and the arguments raw, so it
    // is where a client's own bytes can open a second RESP frame. Redis maps
    // CR/LF to spaces (`sdsmapchars`) and trims a trailing run (`sdstrim`);
    // before the fix the corpus had only clean names and could not see it.
    c(&["BAD\r\n+INJECTED", "x"]),
    c(&["NOSUCHCOMMAND", "a\r\n$3\r\nfoo"]),
    c(&["BAD\r\n"]),
    c(&["BAD\nLF", "x"]),
    c(&["BAD\rCR", "x"]),
    // …and the oracle's bounds on the reply it builds from them: the name is
    // truncated at 128 bytes and the argument tail stops once it passes 128,
    // each argument cut to what is left (`LONG_ARG` is 130 bytes).
    c(&["NOSUCHCOMMAND", LONG_ARG]),
    c(&["NOSUCHCOMMAND", LONG_ARG, LONG_ARG]),
    c(&[
        "NOSUCHCOMMAND",
        "a0",
        "a1",
        "a2",
        "a3",
        "a4",
        "a5",
        "a6",
        "a7",
        "a8",
        "a9",
        "a10",
        "a11",
        "a12",
        "a13",
        "a14",
        "a15",
        "a16",
        "a17",
        "a18",
        "a19",
        "a20",
        "a21",
        "a22",
        "a23",
        "a24",
    ]),
    c(&[LONG_ARG, "x"]),
    skip(
        &["NOSUCHCOMMAND", "a\0b"],
        "Redis truncates the message at an embedded NUL (C `%s`); InfinityDB quotes the raw bytes \
             — same framing, longer text",
    ),
    // --- introspection (documented deviations) ---
    skip(&["HELLO"], "identity fields differ by design (L8: server/version)"),
    skip(&["HELLO", "3"], "identity fields differ; proto switch verified locally"),
    skip(&["HELLO", "9"], "NOPROTO error text verified in unit tests"),
    skip(
        &["INFO"],
        "section payloads differ (InfinityDB identity/tripwires; run_id/master_replid are one \
         40-hex node identity, immutable for the process life — ADR-0124); shape client-parseable",
    ),
    skip(&["COMMAND"], "registry is the M0+M1 surface, not the full Redis set"),
    skip(&["COMMAND", "COUNT"], "registry size differs by design"),
    // ================= M1-E1 surface (M1-S01/S02/S03) =================
    // --- MGET / MSET / MSETNX ---
    c(&["MSET", "m1", "v1", "m2", "v2"]),
    c(&["MGET", "m1", "nope", "m2"]),
    c(&["MGET", "m1"]),
    c(&["MSET", "m1", "v1", "m2"]),
    c(&["MSET"]),
    c(&["MSETNX", "m1", "x", "mfresh", "y"]),
    c(&["GET", "mfresh"]),
    c(&["MSETNX", "mn1", "a", "mn2", "b"]),
    c(&["MGET", "mn1", "mn2"]),
    c(&["MSETNX", "mn3", "c", "mn3", "d"]),
    c(&["GET", "mn3"]),
    // --- GETRANGE / SUBSTR / SETRANGE ---
    c(&["SET", "gr", "Hello World"]),
    c(&["GETRANGE", "gr", "0", "4"]),
    c(&["GETRANGE", "gr", "-5", "-1"]),
    c(&["GETRANGE", "gr", "0", "-1"]),
    c(&["GETRANGE", "gr", "6", "3"]),
    c(&["GETRANGE", "gr", "99", "120"]),
    c(&["GETRANGE", "gr", "-100", "2"]),
    c(&["GETRANGE", "missing", "0", "-1"]),
    c(&["GETRANGE", "gr", "abc", "1"]),
    c(&["SUBSTR", "gr", "0", "4"]),
    c(&["SETRANGE", "sr", "5", "world"]),
    c(&["GET", "sr"]),
    c(&["SETRANGE", "sr", "0", "Hello"]),
    c(&["GET", "sr"]),
    c(&["SETRANGE", "sr", "-1", "x"]),
    c(&["SETRANGE", "srempty", "0", ""]),
    c(&["EXISTS", "srempty"]),
    c(&["STRLEN", "sr"]),
    // --- GETEX ---
    c(&["SET", "gx", "v"]),
    c(&["GETEX", "gx"]),
    c(&["TTL", "gx"]),
    c(&["GETEX", "gx", "EX", "100"]),
    c(&["TTL", "gx"]),
    c(&["GETEX", "gx", "PERSIST"]),
    c(&["TTL", "gx"]),
    c(&["GETEX", "gx", "EXAT", "1"]),
    c(&["EXISTS", "gx"]),
    c(&["GETEX", "missing", "EX", "100"]),
    c(&["SET", "gx2", "v"]),
    c(&["GETEX", "gx2", "EX", "0"]),
    c(&["GETEX", "gx2", "EX", "100", "PERSIST"]),
    c(&["GETEX", "gx2", "BOGUS"]),
    c(&["GETEX", "gx2", "PERSIST", "PERSIST"]),
    c(&["GETEX", "gx2", "EX", "100", "EX", "200"]),
    c(&["TTL", "gx2"]),
    c(&["GETEX", "gx2", "EX", "100", "PX", "5"]),
    c(&["GETEX", "gx2", "PERSIST", "EX", "10"]),
    c(&["GETEX", "gx2", "KEEPTTL"]),
    // --- INCRBYFLOAT ---
    c(&["SET", "fl", "10.5"]),
    c(&["INCRBYFLOAT", "fl", "0.1"]),
    c(&["INCRBYFLOAT", "fl", "-5"]),
    c(&["INCRBYFLOAT", "newfl", "3.5"]),
    c(&["SET", "fle", "5.0e3"]),
    c(&["INCRBYFLOAT", "fle", "200"]),
    c(&["SET", "flbad", "abc"]),
    c(&["INCRBYFLOAT", "flbad", "1"]),
    c(&["INCRBYFLOAT", "fl", "notafloat"]),
    // --- OBJECT ---
    c(&["SET", "oint", "123"]),
    c(&["OBJECT", "ENCODING", "oint"]),
    c(&["OBJECT", "REFCOUNT", "oint"]),
    c(&["SET", "oemb", "short string"]),
    c(&["OBJECT", "ENCODING", "oemb"]),
    c(&["OBJECT", "REFCOUNT", "oemb"]),
    c(&["SET", "oraw", "0123456789012345678901234567890123456789012345"]),
    c(&["OBJECT", "ENCODING", "oraw"]),
    c(&["APPEND", "oapp", "12"]),
    c(&["OBJECT", "ENCODING", "oapp"]),
    skip(
        &["OBJECT", "IDLETIME", "oint"],
        "no LRU clock until the eviction engine (M1-E3); honest 0",
    ),
    c(&["OBJECT", "FREQ", "oint"]),
    c(&["OBJECT", "ENCODING", "missing"]),
    c(&["OBJECT", "BOGUS", "oint"]),
    // --- RENAME / RENAMENX / COPY (TTL moves with the record) ---
    c(&["SET", "r1", "payload", "EX", "100"]),
    c(&["RENAME", "r1", "r2"]),
    c(&["EXISTS", "r1"]),
    c(&["GET", "r2"]),
    Case { argv: &["TTL", "r2"], check: Check::IntWithin(1) },
    c(&["RENAME", "missing", "x"]),
    c(&["SET", "rnx1", "a"]),
    c(&["SET", "rnx2", "b"]),
    c(&["RENAMENX", "rnx1", "rnx2"]),
    c(&["RENAMENX", "rnx1", "rnxfresh"]),
    c(&["GET", "rnxfresh"]),
    c(&["RENAMENX", "missing", "x"]),
    // F-L13-03 (batch 46): the same-key case answers before the store is
    // touched — `:0` for RENAMENX, `+OK` for RENAME (renameGenericCommand).
    c(&["SET", "rnself", "v"]),
    c(&["RENAMENX", "rnself", "rnself"]),
    c(&["RENAME", "rnself", "rnself"]),
    c(&["GET", "rnself"]),
    c(&["RENAMENX", "rnabsent", "rnabsent"]),
    c(&["SET", "cp1", "tocopy", "EX", "100"]),
    c(&["COPY", "cp1", "cp2"]),
    c(&["GET", "cp2"]),
    Case { argv: &["TTL", "cp2"], check: Check::IntWithin(1) },
    c(&["COPY", "cp1", "cp2"]),
    c(&["COPY", "cp1", "cp2", "REPLACE"]),
    c(&["COPY", "missing", "x"]),
    c(&["COPY", "cp1", "cp1"]),
    c(&["COPY", "cp1", "cp3", "DB", "0"]),
    // Cross-db COPY (M1-E4 namespaces v1): real now, byte-exact.
    c(&["COPY", "cp1", "cp4", "DB", "3"]),
    c(&["COPY", "cp1", "cp4", "DB", "3"]),
    c(&["COPY", "cp1", "cp4", "DB", "3", "REPLACE"]),
    c(&["COPY", "cp1", "cp1", "DB", "3"]),
    c(&["COPY", "cp1", "cp4", "DB", "99"]),
    c(&["COPY", "cp1", "cp5", "BOGUS"]),
    // --- TOUCH / UNLINK ---
    c(&["TOUCH", "cp1", "missing", "cp2"]),
    c(&["UNLINK", "cp2", "cp3", "missing"]),
    c(&["EXISTS", "cp2"]),
    // --- EXPIREAT / PEXPIREAT / EXPIRETIME / PEXPIRETIME (wall clock) ---
    c(&["SET", "ea", "v"]),
    c(&["EXPIREAT", "ea", "2208988800"]),
    c(&["EXPIRETIME", "ea"]),
    c(&["PEXPIRETIME", "ea"]),
    Case { argv: &["TTL", "ea"], check: Check::IntWithin(2) },
    c(&["EXPIREAT", "ea", "2208988801", "GT"]),
    c(&["EXPIRETIME", "ea"]),
    c(&["EXPIREAT", "ea", "1", "GT"]),
    c(&["EXPIREAT", "ea", "2208988800", "NX"]),
    c(&["SET", "eap", "v"]),
    c(&["EXPIREAT", "eap", "1"]),
    c(&["EXISTS", "eap"]),
    c(&["SET", "pea", "v"]),
    c(&["PEXPIREAT", "pea", "2208988800000"]),
    c(&["PEXPIRETIME", "pea"]),
    c(&["EXPIRETIME", "missing"]),
    c(&["SET", "noex2", "v"]),
    c(&["EXPIRETIME", "noex2"]),
    c(&["PEXPIRETIME", "noex2"]),
    c(&["EXPIREAT", "ea", "notanint"]),
    // --- SET EXAT / PXAT ---
    c(&["SET", "sx", "v", "EXAT", "2208988800"]),
    c(&["EXPIRETIME", "sx"]),
    c(&["SET", "px", "v", "PXAT", "2208988800000"]),
    c(&["PEXPIRETIME", "px"]),
    c(&["SET", "sxp", "v", "EXAT", "1"]),
    c(&["GET", "sxp"]),
    // An instant before any server's clock origin over a live key: the
    // old value answers and no key stays (ADR-0111 A1).
    c(&["SET", "sxg", "old"]),
    c(&["SET", "sxg", "v", "PXAT", "1", "GET"]),
    c(&["EXISTS", "sxg"]),
    c(&["SET", "sxn", "v", "NX", "EXAT", "1"]),
    c(&["EXISTS", "sxn"]),
    c(&["SET", "sx", "v", "EXAT", "notanint"]),
    c(&["SET", "sx", "v", "EX", "10", "EXAT", "2208988800"]),
    // --- SET/GETEX absolute deadlines ≤ 0 (review 2026-08-30, M1 / F-L13-02):
    // Redis's one gate refuses every non-positive expire value before the
    // write; a positive past deadline still applies (born expired).
    c(&["SET", "sxz", "v"]),
    c(&["SET", "sxz", "v2", "EXAT", "0"]),
    c(&["SET", "sxz", "v2", "EXAT", "-1"]),
    c(&["SET", "sxz", "v2", "PXAT", "0"]),
    c(&["SET", "sxz", "v2", "PXAT", "-1"]),
    c(&["SET", "sxz", "v2", "EXAT", "0", "GET"]),
    c(&["SET", "sxz", "v2", "XX", "EXAT", "0"]),
    c(&["SET", "sxzn", "v2", "NX", "EXAT", "0"]),
    c(&["SET", "sxz", "v2", "EXAT", "9223372036854775807"]),
    c(&["GET", "sxz"]),
    c(&["TTL", "sxz"]),
    c(&["EXISTS", "sxzn"]),
    c(&["GETEX", "sxz", "EXAT", "0"]),
    c(&["GETEX", "sxz", "PXAT", "-1"]),
    c(&["GETEX", "sxz", "EXAT", "9223372036854775807"]),
    c(&["TTL", "sxz"]),
    // GETEX looks the key up before it validates the value: nil first.
    c(&["GETEX", "gxmissing", "EXAT", "0"]),
    c(&["GETEX", "gxmissing", "EX", "0"]),
    c(&["GETEX", "gxmissing", "EX", "notanint"]),
    // Every option parses before any value is read (syntax errors first).
    c(&["SET", "sxz", "v2", "EXAT", "0", "BOGUS"]),
    c(&["SET", "sxz", "v2", "EX", "notanint", "BOGUS"]),
    c(&["GETEX", "sxz", "EXAT", "0", "BOGUS"]),
    c(&["GETEX", "gxmissing", "EX", "notanint", "BOGUS"]),
    // --- far-future deadlines (review 2026-08-30 follow-up, batch 17,
    // ADR-0111): Redis decides acceptance in i64 Unix milliseconds
    // (seconds must fit i64 ms; a relative TTL adds the wall clock and must
    // not exceed i64::MAX); every instant it represents is accepted. The
    // store keeps them by saturating into its u40-ms bound, so read-backs
    // of a saturated deadline are the recorded clamp deviation (SkipDiff).
    c(&["SET", "ff", "v", "PXAT", "9223372036854775807"]),
    c(&["EXISTS", "ff"]),
    skip(
        &["PEXPIRETIME", "ff"],
        "deadlines ≥ ~34.8 years clamp to the u40 record bound — the read-back reports the bound, \
             not Redis's i64 instant (ADR-0008, ADR-0111)",
    ),
    skip(&["PTTL", "ff"], "same u40 clamp — the remaining TTL is measured to the bound (ADR-0111)"),
    c(&["SET", "ff", "v", "EXAT", "9223372036854775"]),
    c(&["SET", "ff", "v", "EXAT", "9223372036854776"]),
    c(&["SET", "ff", "v", "PX", "9223372036854775807"]),
    c(&["SET", "ff", "v", "EX", "9223372036854775"]),
    c(&["SET", "ff", "v", "EX", "9223000000000000"]),
    c(&["SET", "ff", "v", "PX", "9223000000000000000"]),
    c(&["SETEX", "ff", "9223000000000000", "v"]),
    c(&["PSETEX", "ff", "9223000000000000000", "v"]),
    c(&["SETEX", "ff", "9223372036854775", "v"]),
    c(&["PSETEX", "ff", "9223372036854775807", "v"]),
    c(&["GETEX", "ff", "PXAT", "9223372036854775807"]),
    c(&["GETEX", "ff", "EXAT", "9223372036854775"]),
    c(&["GETEX", "ff", "EX", "9223372036854775"]),
    c(&["GETEX", "ff", "PX", "9223372036854775807"]),
    c(&["PEXPIREAT", "ff", "9223372036854775807"]),
    c(&["EXPIREAT", "ff", "9223372036854775807"]),
    c(&["EXPIREAT", "ff", "9223372036854775"]),
    c(&["EXPIRE", "ff", "9223000000000000"]),
    c(&["EXPIRE", "ff", "9223372036854775"]),
    c(&["PEXPIRE", "ff", "9223372036854775807"]),
    c(&["PEXPIRE", "ff", "9223000000000000000"]),
    c(&["EXISTS", "ff"]),
    // The lower side: seconds refuse below i64::MIN / 1000; milliseconds
    // never refuse — a pre-epoch instant deletes on apply (Redis's rule).
    c(&["EXPIRE", "ff", "-9223372036854775808"]),
    c(&["EXPIREAT", "ff", "-9223372036854775808"]),
    c(&["EXISTS", "ff"]),
    c(&["PEXPIREAT", "ff", "-9223372036854775808"]),
    c(&["EXISTS", "ff"]),
    c(&["SET", "ff", "v"]),
    c(&["EXPIREAT", "ff", "-9223372036854775"]),
    c(&["EXISTS", "ff"]),
    c(&["SET", "ff", "v"]),
    c(&["EXPIRE", "ff", "-9223372036854775"]),
    c(&["EXISTS", "ff"]),
    c(&["SET", "ff", "v"]),
    c(&["PEXPIRE", "ff", "-9223372036854775808"]),
    c(&["EXISTS", "ff"]),
    // --- KEYS / SCAN / DBSIZE / RANDOMKEY ---
    c(&["KEYS", "gr"]),
    c(&["KEYS", "rnxfre*"]),
    c(&["KEYS", "no-such-prefix:*"]),
    // F-L19-10 (review 2026-08-30): the guarantee is compared, not the
    // representation — KEYS as a set, SCAN as the set a full walk from
    // this cursor enumerates (MATCH/COUNT ride along), RANDOMKEY as a
    // draw from the oracle's live keys.
    set_equal(&["KEYS", "m*"]),
    scan_walk(&["SCAN", "0"]),
    scan_walk(&["SCAN", "0", "MATCH", "m*", "COUNT", "100"]),
    c(&["SCAN", "notacursor"]),
    c(&["SCAN", "0", "COUNT", "0"]),
    c(&["DBSIZE"]),
    member_of_keys(&["RANDOMKEY"]),
    // --- SELECT + database isolation (M1-E4 namespaces v1) ---
    c(&["SELECT", "0"]),
    c(&["SELECT", "17"]),
    c(&["SELECT", "notanint"]),
    c(&["SELECT", "3"]),
    c(&["EXISTS", "cp1"]),
    c(&["GET", "cp4"]),
    c(&["SET", "nsk", "three"]),
    c(&["GET", "nsk"]),
    c(&["DBSIZE"]),
    c(&["SELECT", "0"]),
    c(&["GET", "nsk"]),
    c(&["SELECT", "3"]),
    c(&["FLUSHDB"]),
    c(&["DBSIZE"]),
    c(&["SELECT", "0"]),
    c(&["DBSIZE"]),
    // --- CONFIG ---
    c(&["CONFIG", "GET", "maxmemory"]),
    c(&["CONFIG", "SET", "maxmemory", "100mb"]),
    c(&["CONFIG", "GET", "maxmemory"]),
    c(&["CONFIG", "SET", "maxmemory", "0"]),
    c(&["CONFIG", "GET", "maxmemory-policy"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "allkeys-lfu"]),
    c(&["CONFIG", "GET", "maxmemory-policy"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "noeviction"]),
    c(&["CONFIG", "GET", "databases"]),
    skip(&["CONFIG", "GET", "maxmemory*"], "InfinityDB returns the typed M1 key subset"),
    skip(&["CONFIG", "SET", "maxmemory-policy", "bogus"], "error detail text differs; both reject"),
    skip(&["CONFIG", "SET", "nonexistent-param", "1"], "error text shape differs slightly"),
    // Review of 2026-08-30 (H1 / ADR-0098): multi-pair CONFIG SET is
    // all-or-nothing — a failing pair rolls back the valid one (both
    // GETs must answer the pre-command value), and duplicates are
    // refused byte-exactly (oracle-measured 8.0.5).
    c(&["CONFIG", "SET", "maxmemory", "12345678", "databases", "32"]),
    c(&["CONFIG", "GET", "maxmemory"]),
    c(&["CONFIG", "SET", "maxmemory", "1mb", "MAXMEMORY", "2mb"]),
    c(&["CONFIG", "GET", "maxmemory"]),
    c(&["CONFIG", "SET", "maxmemory", "7mb", "timeout", "0"]),
    c(&["CONFIG", "GET", "maxmemory"]),
    c(&["CONFIG", "SET", "maxmemory", "0"]),
    // Batch 50 (review 2026-08-30, F-L15-10): a section name this build
    // lacks is an empty body, byte-exact (`$0`).
    c(&["INFO", "nosuchsection"]),
    // Batch 50 (F-L15-05, ADR-0123): `maxclients` is settable like Redis
    // and both engines refuse the out-of-range values (detail text
    // differs); the `normal` output-buffer class merges and echoes.
    c(&["CONFIG", "SET", "maxclients", "20000"]),
    c(&["CONFIG", "GET", "maxclients"]),
    c(&["CONFIG", "SET", "maxclients", "10000"]),
    skip(&["CONFIG", "SET", "maxclients", "0"], "error detail text differs; both reject"),
    // ADR-0123 A1: a node's connection slots are fixed at boot, so a raise
    // past `--maxclients` is refused whole, where Redis raises it.
    skip(
        &["CONFIG", "SET", "maxclients", "20001"],
        "past the boot capacity the node refuses the raise whole (ADR-0123 A1)",
    ),
    // Both engines back at one value after the deviation.
    c(&["CONFIG", "SET", "maxclients", "10000"]),
    skip(&["CONFIG", "SET", "timeout", "-1"], "error detail text differs; both reject"),
    skip(&["CONFIG", "SET", "tcp-keepalive", "-1"], "error detail text differs; both reject"),
    c(&["CONFIG", "SET", "client-output-buffer-limit", "normal 64mb 16mb 10"]),
    c(&["CONFIG", "GET", "client-output-buffer-limit"]),
    c(&["CONFIG", "SET", "client-output-buffer-limit", "normal 0 0 0"]),
    c(&["CONFIG", "REWRITE"]),
    // --- CLIENT ---
    skip(
        &["CLIENT", "ID"],
        "connection ids are engine-internal (cell<<48|seq, ≥ 1, never reused — ADR-0124 D6)",
    ),
    c(&["CLIENT", "GETNAME"]),
    c(&["CLIENT", "SETNAME", "compat-suite"]),
    c(&["CLIENT", "GETNAME"]),
    c(&["CLIENT", "SETNAME", "has space"]),
    skip(&["CLIENT", "LIST"], "addr/fd/timing fields differ; field vocabulary matches"),
    skip(&["CLIENT", "INFO"], "addr/fd/timing fields differ; field vocabulary matches"),
    c(&["CLIENT", "KILL", "ID", "99999"]),
    // --- DEBUG subset / LOLWUT ---
    skip(
        &["DEBUG", "JMAP"],
        "`DEBUG JMAP` is removed in Redis 8; InfinityDB accepts it and answers `+OK` without \
         doing anything (`DEBUG SLEEP` and `DEBUG OBJECT` are served, `DEBUG SET-ACTIVE-EXPIRE` \
         is accepted and ignored, and any other subcommand answers an error: see the `DEBUG` \
         row)",
    ),
    c(&["DEBUG", "SLEEP", "0"]),
    c(&["DEBUG", "SET-ACTIVE-EXPIRE", "1"]),
    skip(
        &["DEBUG", "OBJECT", "oint"],
        "value-address/serialized-length fields are engine-internal",
    ),
    c(&["DEBUG", "OBJECT", "missing"]),
    skip(&["LOLWUT"], "version art differs by design"),
    // --- COMMAND introspection (M1 additions) ---
    c(&["COMMAND", "GETKEYS", "GET", "k"]),
    c(&["COMMAND", "GETKEYS", "MSET", "k1", "v1", "k2", "v2"]),
    c(&["COMMAND", "GETKEYS", "PING"]),
    skip(
        &["COMMAND", "INFO", "get"],
        "flags/acl detail differs; arity+keyspec verified in inf-wire",
    ),
    skip(&["COMMAND", "DOCS", "get"], "docs payload not implemented (honest empty map)"),
    // ================= M1-E5 · pub/sub (M1-S10) =================
    // The script has run in RESP3 since the introspection HELLO 3 — drop
    // back to RESP2 so subscriber-mode restriction is actually exercised.
    skip(&["HELLO", "2"], "identity fields differ; proto switch verified locally"),
    // --- RESP2 subscriber mode: restriction + frame shapes ---
    c(&["PUBLISH", "nosubs", "hello"]),
    c(&["SUBSCRIBE", "news"]),
    c(&["GET", "k1"]), // restricted-context error, byte-exact
    c(&["SET", "k1", "v"]),
    c(&["HELLO", "3"]), // not exempt from the RESP2 subscriber restriction
    c(&["PUBSUB", "CHANNELS"]),
    c(&["PING"]),
    c(&["PING", "in-sub-mode"]),
    c(&["SUBSCRIBE", "news"]), // re-subscribe: frame emitted, count unchanged
    frames(&["SUBSCRIBE", "sports", "weather"], 2),
    c(&["UNSUBSCRIBE", "sports"]),
    frames(&["UNSUBSCRIBE", "news", "weather"], 2),
    c(&["UNSUBSCRIBE"]),          // nothing left: single nil frame
    c(&["UNSUBSCRIBE", "ghost"]), // never subscribed: frame, count unchanged
    c(&["PSUBSCRIBE", "news.*"]),
    c(&["PUNSUBSCRIBE", "news.*"]),
    c(&["PUNSUBSCRIBE"]),
    c(&["SUBSCRIBE"]), // arity errors
    c(&["PUBLISH", "lonely"]),
    c(&["PUBSUB"]),
    // --- RESP3: no restriction, push frames, self-delivery ---
    skip(&["HELLO", "3"], "identity fields differ; proto switch verified locally"),
    c(&["SUBSCRIBE", "alpha"]),
    c(&["PUBSUB", "CHANNELS"]),
    c(&["PUBSUB", "CHANNELS", "al*"]),
    c(&["PUBSUB", "CHANNELS", "none*"]),
    c(&["PUBSUB", "NUMSUB", "alpha", "ghost"]),
    c(&["PUBSUB", "NUMPAT"]),
    frames(&["PUBLISH", "alpha", "selfmsg"], 2), // push frame precedes :1
    c(&["PSUBSCRIBE", "al*"]),
    c(&["PUBSUB", "NUMPAT"]),
    frames(&["PUBLISH", "alpha", "both"], 3), // message, pmessage, :2
    c(&["SET", "ps:probe", "v"]),             // RESP3 subscribers keep the full surface
    c(&["GET", "ps:probe"]),
    c(&["UNSUBSCRIBE", "alpha"]),
    c(&["PUNSUBSCRIBE", "al*"]),
    skip(
        &["PUBSUB", "SHARDCHANNELS"],
        "sharded pub/sub (SSUBSCRIBE family) is the recorded M3 cut line",
    ),
    skip(&["HELLO", "2"], "identity fields differ; proto switch verified locally"),
    c(&["PING"]),
    c(&["DEL", "ps:probe"]),
    // --- client-output-buffer-limit (M1-S11) ---
    c(&["CONFIG", "GET", "client-output-buffer-limit"]),
    c(&["CONFIG", "SET", "client-output-buffer-limit", "pubsub 256kb 64kb 5"]),
    c(&["CONFIG", "GET", "client-output-buffer-limit"]),
    c(&[
        "CONFIG",
        "SET",
        "client-output-buffer-limit",
        "normal 0 0 0 slave 268435456 67108864 60 pubsub 33554432 8388608 60",
    ]),
    // --- FLUSHDB / FLUSHALL (terminal: wipes the scripted state) ---
    c(&["FLUSHDB", "BOGUS"]),
    c(&["FLUSHALL"]),
    c(&["DBSIZE"]),
    c(&["KEYS", "*"]),
    c(&["RANDOMKEY"]),
    c(&["MGET", "m1", "m2"]),
    c(&["FLUSHDB", "ASYNC"]),
    c(&["FLUSHDB", "SYNC"]),
    // --- OOM honesty (M1-S07): maxmemory below the baseline floor makes
    // pressure unfreeable on BOTH engines, so every DENYOOM verdict and
    // error byte is comparable per policy; reads and freeing writes stay
    // allowed. allkeys-* policies evict whatever exists on both sides
    // before the verdict (state ends empty either way).
    c(&["SET", "oomprobe", "v"]),
    c(&["CONFIG", "SET", "maxmemory", "1"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "noeviction"]),
    c(&["SET", "oomk", "v"]),
    c(&["INCR", "oomctr"]),
    c(&["APPEND", "oomk", "x"]),
    c(&["GET", "oomprobe"]),
    c(&["DEL", "missing"]),
    // A refused cross-cell MSET in RESP3: sixteen pairs span the node
    // lane's four cells (the key hash is secret-seeded; all sixteen on one
    // cell is about 4^-15 per boot), every pair's owner refuses under the
    // one-byte budget, and the client reads an owner's error bytes, never
    // `+OK`. Which owner answers is the node's (a pair on the connection's
    // own cell refuses before the fan); the bytes are Redis's.
    skip(&["HELLO", "3"], "identity fields differ; proto switch verified locally"),
    c(&[
        "MSET", "om:0", "v", "om:1", "v", "om:2", "v", "om:3", "v", "om:4", "v", "om:5", "v",
        "om:6", "v", "om:7", "v", "om:8", "v", "om:9", "v", "om:10", "v", "om:11", "v", "om:12",
        "v", "om:13", "v", "om:14", "v", "om:15", "v",
    ]),
    skip(&["HELLO", "2"], "identity fields differ; proto switch verified locally"),
    c(&["CONFIG", "SET", "maxmemory-policy", "volatile-lru"]),
    c(&["SET", "oomk", "v"]),
    c(&["GET", "oomprobe"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "volatile-random"]),
    c(&["SET", "oomk", "v"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "volatile-ttl"]),
    c(&["SET", "oomk", "v"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "volatile-lfu"]),
    c(&["SET", "oomk", "v"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "allkeys-lru"]),
    c(&["SET", "oomk", "v"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "allkeys-random"]),
    c(&["SET", "oomk", "v"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "allkeys-lfu"]),
    c(&["SET", "oomk", "v"]),
    c(&["CONFIG", "SET", "maxmemory", "0"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "noeviction"]),
    c(&["SET", "oomk", "recovered"]),
    c(&["GET", "oomk"]),
    // --- OBJECT FREQ under an LFU policy (M1-S06) ---
    c(&["CONFIG", "SET", "maxmemory-policy", "allkeys-lfu"]),
    skip(
        &["OBJECT", "FREQ", "oomk"],
        "popularity scale differs: CMS Morris estimate vs Redis log counter",
    ),
    c(&["OBJECT", "FREQ", "missing"]),
    c(&["CONFIG", "SET", "maxmemory-policy", "noeviction"]),
    c(&["OBJECT", "FREQ", "oomk"]),
    // --- INF.NS (M1-S08, InfinityDB extension — unknown to the oracle) ---
    skip(&["INF.NS", "CREATE", "cache", "EVICTION", "allkeys-lfu"], "InfinityDB extension"),
    skip(
        &["INF.NS", "CREATE", "ledger", "MODE", "durable"],
        "InfinityDB extension; durable live since M2-S08 (node tier — the \
         planeless compat candidate answers its documented no-runtime error)",
    ),
    skip(
        &["INF.NS", "USE", "cache"],
        "InfinityDB extension (M2-S08): named-namespace selection, SELECT-class \
         conn state; durable-mode deviations documented in ADR-0015",
    ),
    skip(
        &["INF.CKPT"],
        "InfinityDB extension (M2-S20): checkpoint trigger; the planeless compat candidate \
         answers its documented no-durable-plane error",
    ),
    skip(
        &["BGSAVE"],
        "maps onto INF.CKPT (M2-S20): fuzzy checkpoint, no fork, no RDB file; reply \
         byte-identical on durable nodes; the planeless candidate answers its documented \
         error (node_e2e pins the live reply)",
    ),
    skip(
        &["LASTSAVE"],
        "M2-S20: newest durable MANIFEST publication time this cell has observed (it can \
         trail the board by up to two bounded sweeps, except after a `WAIT` on the same cell — \
         ADR-0159 A1.4); 0 before the first save vs Redis's process-start time; the planeless \
         candidate answers its documented error",
    ),
    skip(&["INF.NS", "LIST"], "InfinityDB extension"),
    skip(&["INF.NS", "INFO", "cache"], "InfinityDB extension"),
    skip(&["INF.NS", "DROP", "cache"], "InfinityDB extension"),
    // --- INF.IDX (M4.5-S10, InfinityDB extension — unknown to the oracle) ---
    skip(
        &["INF.IDX", "CREATE", "by_price", "ON", "docs", "PATH", "$.price", "TYPE", "f64"],
        "InfinityDB extension (M4.5-S10, ADR-0216 D3): a table command, no Redis equivalent; \
         the program needs the node control plane, which the planeless compat candidate lacks \
         (infinityd's index_ddl test pins the live replies). `CREATE`, `DROP` and `REBUILD` \
         answer `+OK` or one error line, the same bytes in RESP2 and RESP3",
    ),
    skip(
        &["INF.IDX", "LIST"],
        "InfinityDB extension (M4.5-S10): the node's fold of every cell's rows, arrays of bulk \
         strings and integers, the same bytes in RESP2 and RESP3 (no RESP3 map). An element a \
         cell, in cell order: `[cell, rows, reclaim]`. A row is 14 names, each before its value: \
         `name`, `ns`, `id`, `generation`, `state`, `cell_state`, `entries`, `bytes`, `served`, \
         `kept`, `parked`, `parked_by`, `mark`, `waiting_log`; `name`, `state`, `cell_state` and \
         `parked` are bulk strings, the others integers. `reclaim` is `entries` and `chunks`, \
         each before its integer",
    ),
    skip(
        &["INF.IDX", "DROP", "by_price", "ON", "docs"],
        "InfinityDB extension (M4.5-S10, ADR-0216 D3, D9): the record retired, every cell's \
         tree detached into its reclaim queue and freed by MAINTAIN after the reply",
    ),
    skip(
        &["INF.IDX", "REBUILD", "by_price", "ON", "docs"],
        "InfinityDB extension (M4.5-S10, ADR-0216 D3): a new generation, every cell's tree \
         truncated in place and walked again",
    ),
    skip(
        &["INF.IDX", "CREATE", "by_price", "ON", "db0", "PATH", "$.price", "TYPE", "f64"],
        "InfinityDB boundary (M4.5-S10, ADR-0024): an index declares on a named namespace \
         only; one on a numbered database (`db0` to `db15`) is refused `ERR indexes on \
         numbered databases are not supported`, a product boundary with no expiry",
    ),
    skip(
        &["INF.IDX", "CREATE", "by_price", "ON", "cold", "PATH", "$.price", "TYPE", "f64"],
        "InfinityDB boundary (M4.5-S10, ADR-0072 D8a): no index declares on a tiered namespace \
         (`MEM-BUDGET`): the refusal is `ERR index on a tiered namespace`, before any cell or the \
         catalog holds anything",
    ),
    skip(
        &["INF.IDX", "CREATE", "by_price", "ON", "docs", "PATH", "$..price", "TYPE", "f64"],
        "InfinityDB boundary (M4.5-S10): an index path holds member steps, array indexes and \
         `[*]`; `..`, a slice, a union and a filter, which the `JSON.*` commands read, answer \
         `ERR invalid index path`",
    ),
    // --- INF.QL (M4.5-S11, InfinityDB extension — unknown to the oracle) ---
    skip(
        &["INF.QL", "SELECT * FROM docs WHERE $key = 'doc:1'"],
        "InfinityDB extension (M4.5-S11, ADR-0143 A2): `INF.QL '<statement>' [cursor]` runs \
         one statement of the PartiQL subset (`docs/partiql-subset.md`) and answers one page; a \
         word past the cursor is `ERR syntax error`. No Redis command has it, so no case \
         byte-compares; infinityd's ql_page test pins every reply below but the index \
         refusals' and `.SCAN`'s, whose own tests pin them. A leg over a namespace created with \
         `PATH-ENTRIES-MAX n` passes at most n document entries on its cell; past them the \
         statement answers as for a leg whose meter is spent (ADR-0244)",
    ),
    skip(
        &["INF.QL", "SELECT COUNT(*) FROM docs WHERE $key = 'doc:1'"],
        "InfinityDB extension (M4.5-S11, ADR-0237 D8 and A2): a `$key` point is served on its \
         key's owner: its page is the record's one pair or none, the cursor null; its `COUNT(*)` \
         is `[1, 1]` for a match, `[0, 1]` for a live record rejected or not a document, `[0, 0]` \
         absent or expired. A `FROM <ns>.SCAN` statement walks each cell's records in its \
         table's order, one cell after another, and a drain to the null cursor holds once each \
         record live throughout it; its `COUNT(*)` pages are what matched and the records the \
         walk read. A page whose owning cell already holds its most waiting scan legs is \
         `TRYAGAIN scan capacity in use`, the cursor unchanged. A document past one leg's \
         stored bytes, a point's or a stub a range or `.SCAN` page meets, is fetched alone from \
         its owner, its page that one pair, the document's bytes those `JSON.GET` answers",
    ),
    skip(
        &["INF.QL", "SELECT * FROM docs WHERE price >= 0"],
        "InfinityDB extension (M4.5-S11, ADR-0141 D4): a `SELECT *` page is a two-element \
         array, the same bytes in RESP2 and RESP3 but for the null: the cursor, then each \
         match's key and its `JSON.GET` text, in index order. The cursor, at most 1,768 \
         characters, is sent back unchanged after the statement; on the last page it is null \
         (`$-1`, RESP3 `_`). An empty page with a cursor is not the end",
    ),
    skip(
        &["INF.QL", "SELECT COUNT(*) FROM docs WHERE price >= 0"],
        "InfinityDB extension (M4.5-S11): a `SELECT COUNT(*)` page is the cursor, then this \
         page's count and what it examined (index entries; a point's one record; `.SCAN`'s \
         records), two integers; a client sums the pages",
    ),
    skip(
        &["INF.QL", "SELECT * FROM docs WHERE price >= 0", "AAAA"],
        "InfinityDB extension (M4.5-S11, ADR-0172 D1): a cursor that does not decode or is \
         another statement's is `ERR invalid cursor`, as `SCAN` answers; an index cursor whose \
         index, namespace or cell count moved is `ERR stale query, re-issue the statement`; a \
         `.SCAN` cursor whose run, namespace or table changed is `ERR scan restarted, re-issue \
         the statement`, and a `COUNT(*)` summed before it is void",
    ),
    skip(
        &["INF.QL", "SELECT * FROM docs ORDER BY price"],
        "InfinityDB extension (M4.5-S11, ADR-0172 D1): an index that cannot serve answers \
         `TRYAGAIN index capacity in use` or `ERR index limit reached`, a scan pace that is \
         full `TRYAGAIN scan capacity in use`; a refused statement is `ERR` and its \
         `docs/partiql-subset.md` §7 text",
    ),
    skip(
        &["INF.QL", "EXPLAIN", "SELECT * FROM docs WHERE price >= 0"],
        "InfinityDB extension (M4.5-S12, ADR-0143 A2): `INF.QL EXPLAIN '<statement>'` compiles \
         the statement as `INF.QL` would and runs nothing: one bulk string, the same bytes in \
         RESP2 and RESP3, of newline-ended lines (namespace id, projection, limit, the access \
         step with its index and bounds, the residual). A refused statement answers its line; a \
         word after it, the arity error",
    ),
    // --- INF.NS tiering keys (M4-S19, ADR-0062 — extension) ---
    skip(
        &["INF.NS", "CREATE", "hot", "MODE", "durable", "MEM-BUDGET", "64mb"],
        "InfinityDB extension (M4-S19, ADR-0062): MEM-BUDGET declares a durable-tiered \
         namespace; the planeless compat candidate answers its documented no-runtime error",
    ),
    skip(
        &["INF.NS", "SET", "hot", "MUTABLE-FRACTION", "300"],
        "InfinityDB extension (M4-S19, ADR-0062 D3): per-namespace hot-reload; CreateOnly \
         keys (TIER-IO-MODE, COLD-READ-QD) refuse typed",
    ),
    // --- terminal cleanup ---
    c(&["FLUSHALL"]),
];

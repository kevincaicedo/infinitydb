//! The benchmark workload catalog — the M1 string surface, the M3
//! `json` group (ADR-0025 D3: `JSON.SET`/`JSON.GET` memtier `--command`
//! lanes vs the pinned redis-stack image) and the `ql` group: `INF.QL`
//! statements over InfinityDB alone, which no other engine serves.
//!
//! Load-bearing correctness constraint: redis-benchmark's default `-t` set and
//! a naive command list would fire `lpush/sadd/hset/zadd`, none of which M1
//! implements (collections are M3); that would benchmark error replies. Every
//! workload here names string-family commands only — expressed as a memtier
//! SET:GET ratio, an arbitrary memtier `--command`, or a special memory pass —
//! except the opt-in `json` and `ql` groups, each skipped with a note on an
//! engine without its surface ([`Surface`]).

use crate::resp::QL_ITEM_REPLY_BYTES;

/// The JSON lane document: a gate-shape-like ~1 KiB minified object with a
/// depth-4 child chain for the path-read lane. A `macro_rules` literal so
/// it composes into the memtier `--command` string with `concat!`. No
/// spaces (memtier splits its command string on them) and no escapes.
macro_rules! json_doc_1k {
    () => {
        concat!(
            "{\"kind\":\"gate\",\"id\":428711,\"score\":0.815,",
            "\"child\":{\"id\":1,\"name\":\"alpha\",\"active\":true,\"score\":0.815,",
            "\"child\":{\"id\":2,\"name\":\"vector\",\"active\":false,\"score\":0.815,",
            "\"child\":{\"id\":3,\"name\":\"engine\",\"active\":true,\"score\":0.815,",
            "\"child\":{\"id\":4,\"name\":\"stream\",\"active\":true,\"score\":0.815,",
            "\"note\":\"leaf\"}}}},\"tags\":[\"optics\",\"catalog\",\"durable\"],\"pad\":\"",
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789",
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789",
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789",
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789",
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789",
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789",
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789",
            "abcdefghijklmnopqrstuvwxyz0123456789abcdefghijklmnopqrstuvwxyz0123456789",
            "abcdefghijklmnopqrstuvwxyz0123456789\"}"
        )
    };
}

/// The lane document, standalone (the JSON preload writes it per key).
pub const JSON_DOC_1K: &str = json_doc_1k!();
/// The least reply that holds a number of the document, `[1]` in its frame; a
/// key with no document answers five bytes.
const JSON_GET_REPLY_BYTES: usize = b"$3\r\n[1]\r\n".len();

/// The `ql` lanes' statements, over the documents `resp::ql_fill` stores.
/// memtier writes the key it draws over the first `__key__` of an argument,
/// before a closing quote too, and leaves a second as it stands: so a range
/// has one bound, and the server's page of 100 items ends it.
const QL_POINT: &str = "INF.QL \"SELECT * FROM docs WHERE $key = 'd:__key__'\"";
const QL_RANGE: &str = "INF.QL \"SELECT * FROM docs WHERE n >= __key__\"";
/// The least reply of a point that found its document: the page's array, no
/// cursor, and the one item. One that found nothing is an empty array.
const QL_POINT_REPLY_BYTES: usize = b"*2\r\n$-1\r\n*2\r\n".len() + QL_ITEM_REPLY_BYTES;

/// The commands a lane drives, which an engine has or has not: the lane is
/// skipped on one that has not, and the key space it needs is that surface's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Surface {
    /// String commands, every engine's.
    Strings,
    /// `JSON.*`.
    Json,
    /// `INF.QL`: InfinityDB's own, so a lane of it is absolute context and
    /// enters no comparison.
    Query,
}

impl Surface {
    /// Why the lane is skipped on an engine without the surface.
    pub fn missing(self) -> &'static str {
        match self {
            Surface::Strings => "skipped: no string surface",
            Surface::Json => "skipped: no JSON surface",
            Surface::Query => "skipped: no INF.QL surface",
        }
    }
}

/// How a workload is driven.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    /// memtier `--ratio` (SET:GET), with an optional `--expiry-range` (seconds).
    Ratio { ratio: &'static str, expiry: Option<&'static str> },
    /// memtier `--command` with `__key__`/`__data__` placeholders. memtier
    /// counts any reply as an operation, so a lane whose reply has a least
    /// size names it, and a run whose mean reply is under it is no reading.
    Command { command: &'static str, reply_bytes_min: usize },
    /// Special: bytes/key attribution via fill + DBSIZE + RSS delta (no latency).
    Memory,
}

#[derive(Clone, Copy, Debug)]
pub struct Workload {
    pub name: &'static str,
    pub kind: Kind,
    /// Populate the keyspace before the timed run (GET-heavy rows).
    pub needs_fill: bool,
    /// What the lane drives; a `Json` or `Query` lane's fill is a document
    /// preload.
    pub surface: Surface,
    /// Included when `--workload all` is selected.
    pub in_all: bool,
    /// redis-benchmark `-t` test for the cross-check, if one is apples-to-apples.
    pub redisbench_test: Option<&'static str>,
    pub about: &'static str,
}

pub fn catalog() -> &'static [Workload] {
    use Kind::{Command, Memory, Ratio};
    &[
        Workload {
            name: "set",
            kind: Ratio { ratio: "1:0", expiry: None },
            needs_fill: false,
            surface: Surface::Strings,
            in_all: true,
            redisbench_test: Some("set"),
            about: "write-only SET storm",
        },
        Workload {
            name: "mixed",
            kind: Ratio { ratio: "1:10", expiry: None },
            needs_fill: false,
            surface: Surface::Strings,
            in_all: true,
            redisbench_test: None, // redis-benchmark has no SET:GET ratio mode
            about: "canonical cache mix, 1 SET per 10 GET",
        },
        Workload {
            name: "get",
            kind: Ratio { ratio: "0:1", expiry: None },
            needs_fill: true,
            surface: Surface::Strings,
            in_all: true,
            redisbench_test: Some("get"),
            about: "read-only GET after a populate pass",
        },
        Workload {
            name: "incr",
            kind: Command { command: "INCR k:__key__", reply_bytes_min: 0 },
            needs_fill: false,
            surface: Surface::Strings,
            in_all: true,
            redisbench_test: Some("incr"),
            about: "counter INCR storm",
        },
        Workload {
            name: "mset",
            kind: Command { command: "MSET k:__key__ __data__", reply_bytes_min: 0 },
            needs_fill: false,
            surface: Surface::Strings,
            in_all: true,
            redisbench_test: None, // redis-benchmark MSET writes 10 keys/op — not comparable
            about: "MSET single-pair writes",
        },
        Workload {
            name: "ttl",
            kind: Ratio { ratio: "1:10", expiry: Some("1-5") },
            needs_fill: false,
            surface: Surface::Strings,
            in_all: true,
            redisbench_test: None, // redis-benchmark cannot attach a TTL
            about: "TTL-heavy mix (every SET carries a 1-5s expiry)",
        },
        Workload {
            name: "memory",
            kind: Memory,
            needs_fill: false,
            surface: Surface::Strings,
            in_all: true,
            redisbench_test: None,
            about: "bytes/key attribution: fill, DBSIZE, RSS delta",
        },
        Workload {
            name: "eviction",
            kind: Ratio { ratio: "1:0", expiry: None },
            needs_fill: false,
            surface: Surface::Strings,
            in_all: false, // opt-in: only meaningful with --maxmemory-mb
            redisbench_test: Some("set"),
            about: "write storm vs --maxmemory-mb (allkeys-lru); pass --maxmemory-mb",
        },
        Workload {
            name: "json-set",
            // The document rides single-quoted: memtier's arbitrary-command
            // parser treats a quoted region as one token (the JSON braces
            // otherwise fail its parse).
            kind: Command {
                command: concat!("JSON.SET k:__key__ $ '", json_doc_1k!(), "'"),
                reply_bytes_min: 0,
            },
            needs_fill: false,
            surface: Surface::Json,
            in_all: false, // opt-in via `json` (M3 surface; skipped on plain redis)
            redisbench_test: None, // redis-benchmark has no JSON tests
            about: "JSON.SET root writes, ~1 KiB gate-shape document (M3 write gate's cross-check)",
        },
        Workload {
            name: "json-get",
            kind: Command {
                command: "JSON.GET k:__key__ $.child.child.child.child.id",
                reply_bytes_min: JSON_GET_REPLY_BYTES,
            },
            needs_fill: true,
            surface: Surface::Json,
            in_all: false, // opt-in via `json`
            redisbench_test: None,
            about: "JSON.GET depth-4 path reads after a document preload (M3 read gate's \
                 cross-check)",
        },
        Workload {
            name: "ql-point",
            kind: Command { command: QL_POINT, reply_bytes_min: QL_POINT_REPLY_BYTES },
            needs_fill: true,
            surface: Surface::Query,
            in_all: false, // opt-in via `ql`: no engine to compare it with
            redisbench_test: None,
            about: "INF.QL $key point: a uniform key, so a text a statement (infinitydb alone)",
        },
        Workload {
            name: "ql-range",
            kind: Command { command: QL_RANGE, reply_bytes_min: 100 * QL_ITEM_REPLY_BYTES },
            needs_fill: true,
            surface: Surface::Query,
            in_all: false, // opt-in via `ql`
            redisbench_test: None,
            about: "INF.QL range page: 100 items from a uniform start (infinitydb alone)",
        },
    ]
}

/// Resolve a `--workload` value: a single name, `all`, or a comma list like
/// `set,get,memory`. `all` expands to every `in_all` workload. Duplicates are
/// dropped, order preserved.
pub fn select(spec: &str) -> Result<Vec<Workload>, String> {
    let mut out: Vec<Workload> = Vec::new();
    let push = |w: Workload, out: &mut Vec<Workload>| {
        if out.iter().any(|x| x.name == w.name) {
            return Err(format!("duplicate workload selection `{}`", w.name));
        }
        out.push(w);
        Ok(())
    };
    for name in spec.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if name == "all" {
            for w in catalog().iter().copied().filter(|w| w.in_all) {
                push(w, &mut out)?;
            }
            continue;
        }
        let group = match name {
            "json" => Some(Surface::Json),
            "ql" => Some(Surface::Query),
            _ => None,
        };
        if let Some(surface) = group {
            for w in catalog().iter().copied().filter(|w| w.surface == surface) {
                push(w, &mut out)?;
            }
            continue;
        }
        let w = *catalog().iter().find(|w| w.name == name).ok_or_else(|| {
            let known: Vec<&str> = catalog().iter().map(|w| w.name).collect();
            format!("unknown workload `{name}` (known: {}, all, json, ql)", known.join(", "))
        })?;
        push(w, &mut out)?;
    }
    if out.is_empty() {
        return Err("no workloads selected".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::EngineKind;

    fn names(spec: &str) -> Vec<&'static str> {
        select(spec).expect("a selection").iter().map(|w| w.name).collect()
    }

    /// A group selects its surface's lanes, and `all` none of them.
    #[test]
    fn a_group_is_its_surfaces_lanes() {
        assert_eq!(names("ql"), ["ql-point", "ql-range"]);
        assert_eq!(names("json"), ["json-set", "json-get"]);
        assert!(select("all").unwrap().iter().all(|w| w.surface == Surface::Strings));
        assert!(select("ql,ql-point").is_err(), "a lane twice");
    }

    /// `INF.QL` is InfinityDB's alone and plain Redis has no `JSON.*`.
    #[test]
    fn an_engine_serves_its_surfaces_and_no_other() {
        use EngineKind::{Dragonfly, InfinityDb, Redis, RedisStack};
        let serving = |surface| {
            [Redis, RedisStack, Dragonfly, InfinityDb].map(|kind: EngineKind| kind.serves(surface))
        };
        assert_eq!(serving(Surface::Strings), [true; 4]);
        assert_eq!(serving(Surface::Json), [false, true, true, true]);
        assert_eq!(serving(Surface::Query), [false, false, false, true]);
    }
}

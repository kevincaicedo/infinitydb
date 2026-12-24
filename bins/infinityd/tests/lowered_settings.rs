#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! A setting an operator lowers between two lives does not cost the node its
//! boot (ADR-0062 D3, D4): what was admitted under the old value is taken as
//! it was stored, or the boot makes room for it.
//!
//! Every setting the node names — each key of `CONFIG GET *` and of a
//! namespace's `INF.NS INFO`, each flag of `--help` — is lowered by a row of
//! `ROWS` or stands in `NOT_LOWERED` with the reason no boot asks it of
//! stored data, so a new setting is red here until it has one or the other.
//!
//! A row writes under the high value, lowers, and ends the node by `SIGKILL`
//! (the log's tail holds the records) and by `SIGTERM` (the stop's
//! checkpoint does); the next life boots, reads every value back twice and
//! stops. After the cut a third life reads them from that life's own
//! checkpoint.
#![cfg(target_os = "linux")]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;
#[path = "support/resp_client.rs"]
mod resp_client;

use node::{Node, NodeBinary};
use resp_client::Client;

use std::collections::{BTreeMap, BTreeSet};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// Settings no row lowers, under the reason no boot can refuse stored data
/// over them.
const NOT_LOWERED: &[(&str, &[&str])] = &[
    // The first three are asked of the node, by the registry test.
    (
        "a CREATE's alone: no INF.NS SET moves it",
        &["mode", "fsync", "eviction", "tier-io-mode", "cold-read-qd", "path-entries-max"],
    ),
    ("no CONFIG SET moves it", &["appendonly", "databases"]),
    ("none at every boot: CONFIG SET alone gives it", &["maxmemory"]),
    ("no setting", &["name", "id", "keys", "expires"]),
    (
        "a connection's",
        &[
            "client-output-buffer-limit",
            "maxclients",
            "tcp-keepalive",
            "timeout",
            "--port",
            "--accept-handoff",
            "--conn-default-ns",
        ],
    ),
    ("accepted and not acted on", &["save"]),
    ("eviction, which no durable key meets", &["maxmemory-policy", "maxmemory-samples"]),
    ("a read's", &["tiered-promote-on-read"]),
    (
        "a schedule's or a CPU's",
        &[
            "tiered-shadow-reconcile",
            "--route-local-only",
            "--early-fabric-flush",
            "--remote-first-execute",
            "--fabric-apply-prefetch",
            "--no-fabric-apply-prefetch",
            "--parse-batch-prefetch",
            "--no-parse-batch-prefetch",
            "--deasync-dispatch",
            "--no-deasync-dispatch",
            "--park-us",
            "--pin-start",
            "--pin-stride",
        ],
    ),
    (
        "a write's pace",
        &[
            "--device-write-mbps",
            "--seal-pace",
            "--recycle-wait",
            "--fill-window-us",
            "--fill-target-kib",
            "--flush-group-window-us",
        ],
    ),
    ("judges its own file: tests/device_probe.rs", &["--device-probe", "--probe-seconds"]),
    ("a stop's", &["--shutdown-checkpoint", "--shutdown-timeout-ms"]),
    ("names the data", &["--data-dir"]),
    ("prints and exits", &["--version"]),
];

/// What the boot after the lowering does.
#[derive(Copy, Clone)]
enum Boot {
    /// Serves every value.
    Serves,
    /// Refuses with a line that holds each of these — the setting, and the
    /// value that boots — and serves every value at the flags of the first
    /// life.
    Names(&'static [&'static str]),
}

/// What a row writes under the high settings.
#[derive(Copy, Clone)]
enum Load {
    /// `keys` strings of `len` bytes, then the first `over` of them again
    /// with other bytes.
    Strings { keys: u32, len: usize, over: u32 },
    /// Runs of strings, each a count and a length, in order.
    Mixed(&'static [(u32, usize)]),
    /// `keys` documents with a string of `len` bytes, each changed in place
    /// by a path, under an index.
    Documents { keys: u32, len: usize },
}

struct Row {
    /// The settings this row lowers, as the node names them.
    settings: &'static [&'static str],
    flags: &'static [&'static str],
    config: &'static [(&'static str, &'static str)],
    create: &'static [&'static str],
    load: Load,
    /// `INF.NS SET` pairs after the load.
    lower: &'static [&'static str],
    /// The flags of every later life. The `CONFIG` keys go back to their
    /// defaults by themselves.
    flags_after: &'static [&'static str],
    boot: Boot,
    /// The ends after which the boot must have made room in the RAM window.
    demotes: &'static [End],
}

const BASE: Row = Row {
    settings: &[],
    flags: &[],
    config: &[],
    create: &[],
    load: Load::Strings { keys: 3, len: 5_000, over: 0 },
    lower: &[],
    flags_after: &[],
    boot: Boot::Serves,
    demotes: &[],
};

/// 32 KiB values, more of them than a 3 MiB window holds.
const WINDOW: Load = Load::Strings { keys: 160, len: 32 << 10, over: 0 };

const THRESHOLD_ROWS: &[Row] = &[
    // The records are in RAM, their images in the log or the checkpoint.
    Row {
        settings: &["blob-threshold"],
        create: &["MEM-BUDGET", "64mb", "BLOB-THRESHOLD", "8kb"],
        lower: &["BLOB-THRESHOLD", "4kb"],
        ..BASE
    },
    // Most records are in tier files; the stop's checkpoint names them.
    Row {
        settings: &["blob-threshold"],
        create: &["MEM-BUDGET", "3mb", "BLOB-THRESHOLD", "64kb"],
        load: WINDOW,
        lower: &["BLOB-THRESHOLD", "4kb"],
        ..BASE
    },
];

const WINDOW_ROWS: &[Row] = &[
    Row {
        settings: &["mem-budget", "tail-stall-timeout"],
        create: &["MEM-BUDGET", "64mb", "BLOB-THRESHOLD", "64kb"],
        load: WINDOW,
        // nextest-clock: provokes a boot under the least stall bound, which no replay waits on
        lower: &["MEM-BUDGET", "3mb", "TAIL-STALL-TIMEOUT", "1"],
        demotes: &[End::Cut, End::Stop],
        ..BASE
    },
    Row {
        settings: &["maintain-slice"],
        create: &["MEM-BUDGET", "3mb", "MAINTAIN-SLICE", "64mb", "BLOB-THRESHOLD", "64kb"],
        load: WINDOW,
        lower: &["MAINTAIN-SLICE", "1mb"],
        // A checkpoint's images are the budget's, which this row leaves.
        demotes: &[End::Cut],
        ..BASE
    },
    Row {
        settings: &[
            "disk-budget",
            "mutable-fraction",
            "compaction-dead-ratio",
            "compaction-slice",
            "tiered-shadow-overwrite",
        ],
        config: &[("tiered-shadow-overwrite", "yes")],
        create: &[
            "MEM-BUDGET",
            "8mb",
            "BLOB-THRESHOLD",
            "64kb",
            "MUTABLE-FRACTION",
            "800",
            "COMPACTION-DEAD-RATIO",
            "100",
            "COMPACTION-SLICE",
            "64mb",
        ],
        load: Load::Strings { keys: 400, len: 32 << 10, over: 60 },
        lower: &[
            "DISK-BUDGET",
            "1mb",
            "MUTABLE-FRACTION",
            "1",
            "COMPACTION-DEAD-RATIO",
            "50",
            "COMPACTION-SLICE",
            "64kb",
        ],
        ..BASE
    },
];

const NODE_ROWS: &[Row] = &[
    Row {
        settings: &["tiered-reserved-va-limit"],
        config: &[("tiered-reserved-va-limit", "2048gb")],
        create: &["MEM-BUDGET", "300gb"],
        ..BASE
    },
    // A 20 MiB value: an extent, above the default bound of a bulk string.
    Row {
        settings: &["proto-max-bulk-len", "disk-budget"],
        config: &[("proto-max-bulk-len", "64mb")],
        create: &["MEM-BUDGET", "64mb"],
        load: Load::Strings { keys: 1, len: 20 << 20, over: 0 },
        lower: &["DISK-BUDGET", "1mb"],
        ..BASE
    },
];

const FLAG_ROWS: &[Row] = &[
    // Frames of 12 MiB in 128 MiB segments, read by a node whose staging
    // ring holds 1 MiB and whose segments hold 2.
    Row {
        settings: &[
            "--log-staging-mib",
            "--segment-bytes",
            "--barrier-class",
            "--frames-in-flight",
        ],
        flags: &[
            "--log-staging-mib",
            "32",
            "--segment-bytes",
            "134217728",
            "--barrier-class",
            "fua",
            "--frames-in-flight",
            "8",
        ],
        load: Load::Strings { keys: 2, len: 12 << 20, over: 0 },
        flags_after: &[
            "--log-staging-mib",
            "1",
            "--segment-bytes",
            "2101248",
            "--barrier-class",
            "flush",
            "--frames-in-flight",
            "1",
        ],
        ..BASE
    },
    Row {
        settings: &[
            "--buffers",
            "--buf-size",
            "--maxclients",
            "--doc-path-cache-size",
            "doc-path-cache-size",
        ],
        flags: &[
            "--buffers",
            "8192",
            "--buf-size",
            "16384",
            "--maxclients",
            "20000",
            "--doc-path-cache-size",
            "4096",
        ],
        load: Load::Documents { keys: 60, len: 8 << 10 },
        flags_after: &[
            "--buffers",
            "64",
            "--buf-size",
            "1024",
            "--maxclients",
            "10",
            "--doc-path-cache-size",
            "0",
        ],
        ..BASE
    },
    // Checkpoints retire segments into the pool the next life does not keep.
    Row {
        settings: &["--ckpt-interval-bytes", "--segment-recycle-slots", "--no-segment-recycle"],
        flags: &[
            "--ckpt-interval-bytes",
            "2097152",
            "--segment-recycle-slots",
            "8",
            "--segment-bytes",
            "2101248",
            "--log-staging-mib",
            "1",
        ],
        load: Load::Strings { keys: 160, len: 32 << 10, over: 60 },
        flags_after: &[
            "--ckpt-interval-bytes",
            "1048576",
            "--no-segment-recycle",
            "--segment-bytes",
            "2101248",
            "--log-staging-mib",
            "1",
        ],
        ..BASE
    },
    Row {
        settings: &["--cells"],
        flags: &["--cells", "2"],
        load: Load::Strings { keys: 20, len: 100, over: 0 },
        flags_after: &["--cells", "1"],
        boot: Boot::Names(&["records a 2-cell topology", "asked for 1"]),
        ..BASE
    },
];

/// 3 MiB records that are cold when the node stops, and 1.5 MiB ones in RAM:
/// both are above the lowered threshold, the first above half the 4 MiB ring
/// of the lowered budget too, which no tail placement of that life holds. A
/// value's second read offers it one.
const COLD_ROW: Row = Row {
    settings: &["mem-budget"],
    create: &["MEM-BUDGET", "12mb"],
    load: Load::Mixed(&[(2, 3 << 20), (500, 32 << 10), (2, 3 << 19)]),
    lower: &["MEM-BUDGET", "3mb", "BLOB-THRESHOLD", "1mb"],
    ..BASE
};

/// 3 MiB records, which the 64 MiB and the 128 MiB ring place and the 4 MiB
/// ring of the lowered budget does not: its half is 2 MiB (ADR-0102 D3).
const HALF_RING_ROWS: &[Row] = &[
    Row {
        settings: &["mem-budget"],
        create: &["MEM-BUDGET", "64mb"],
        load: Load::Strings { keys: 3, len: 3 << 20, over: 0 },
        lower: &["MEM-BUDGET", "3mb", "BLOB-THRESHOLD", "1mb"],
        ..BASE
    },
    Row {
        settings: &["maintain-slice"],
        create: &["MEM-BUDGET", "3mb", "MAINTAIN-SLICE", "64mb"],
        load: Load::Strings { keys: 3, len: 3 << 20, over: 0 },
        lower: &["MAINTAIN-SLICE", "1mb", "BLOB-THRESHOLD", "1mb"],
        ..BASE
    },
];

const TABLES: [&[Row]; 4] = [THRESHOLD_ROWS, WINDOW_ROWS, NODE_ROWS, FLAG_ROWS];

fn data_root(tag: &str) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let nth = NEXT.fetch_add(1, Ordering::Relaxed);
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-lowered-settings")
        .join(format!("{tag}-{}-{nth}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).expect("data root");
    root
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum End {
    Cut,
    Stop,
}

struct Server {
    child: Node,
    port: u16,
    stderr: PathBuf,
}

impl Server {
    /// The node over `dir`, recovered; or what its end printed.
    fn boot(dir: &Path, flags: &[&str]) -> Result<Server, String> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nth = NEXT.fetch_add(1, Ordering::Relaxed);
        let stderr = dir.join(format!("stderr-{}-{nth}", std::process::id()));
        // One cell and small segments, which a boot reads whole, unless a row
        // says otherwise.
        let defaults = [["--cells", "1"], ["--segment-bytes", "16777216"]];
        let unsaid = defaults.iter().filter(|pair| !flags.contains(&pair[0])).flatten();
        let child = NodeBinary::built()
            .command()
            .on_free_port()
            .args(unsaid)
            .args(["--device-probe", "off"])
            .args(["--shutdown-timeout-ms", &hang::STOP_DEADLINE_MS.to_string()])
            .args(flags)
            .arg("--data-dir")
            .arg(dir)
            .stdout(Stdio::null())
            .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
            .spawn()
            .expect("spawn infinityd");
        let mut server = Server { child, port: 0, stderr };
        let deadline = hang::Deadline::hang("the node's boot");
        loop {
            let ended = server.child.try_wait().expect("try_wait");
            let text = server.text();
            if let Some(status) = ended {
                return Err(format!("{status}: {text}"));
            }
            let port = text
                .lines()
                .find_map(|line| line.strip_prefix("infinityd: listening on "))
                .and_then(|port| port.trim().parse().ok());
            if let Some(port) = port
                && text.contains("control: recovery complete")
                && TcpStream::connect(("127.0.0.1", port)).is_ok()
            {
                server.port = port;
                return Ok(server);
            }
            deadline.check(|| format!("infinityd never came up: {text}"));
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn text(&self) -> String {
        std::fs::read_to_string(&self.stderr).unwrap_or_default()
    }

    fn end(mut self, end: End) {
        let signal = match end {
            End::Cut => "-KILL",
            End::Stop => "-TERM",
        };
        let sent = Command::new("kill")
            .args([signal, &self.child.id().to_string()])
            .status()
            .expect("kill(1)");
        assert!(sent.success(), "kill {signal} failed");
        let deadline = hang::Deadline::hang("the node's exit");
        loop {
            if let Some(status) = self.child.try_wait().expect("try_wait") {
                assert!(end == End::Cut || status.success(), "{status}: {}", self.text());
                return;
            }
            deadline.check(|| format!("still running: {}", self.text()));
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Each key with the command that reads it and the bulk string it answers.
type Model = BTreeMap<Vec<u8>, Vec<u8>>;

fn value(key: u32, life: u8, len: usize) -> Vec<u8> {
    let mut v = vec![b'a' + (key % 23) as u8 + life; len];
    v[..4].copy_from_slice(&key.to_le_bytes());
    v
}

fn write(c: &mut Client, load: Load) -> Model {
    let mut model = Model::new();
    let name = |key: u32| format!("k:{key}").into_bytes();
    match load {
        Load::Strings { keys, len, over } => {
            let first = (0..keys).map(|key| (name(key), value(key, 0, len)));
            let pairs: Vec<_> =
                first.chain((0..over).map(|k| (name(k), value(k, 1, len)))).collect();
            for some in pairs.chunks(16) {
                let sets: Vec<Vec<&[u8]>> =
                    some.iter().map(|(key, value)| vec![b"SET", &key[..], &value[..]]).collect();
                c.ok_all(&sets);
            }
            model.extend(pairs);
        }
        Load::Mixed(runs) => {
            let lens = runs.iter().flat_map(|&(keys, len)| (0..keys).map(move |_| len));
            for (key, len) in (0..).zip(lens) {
                let (key, value) = (name(key), value(key, 0, len));
                c.ok(&[b"SET", &key, &value]);
                model.insert(key, value);
            }
        }
        Load::Documents { keys, len } => {
            for key in 0..keys {
                let text = "x".repeat(len);
                let set = format!("{{\"n\":{key},\"s\":\"{text}\"}}");
                c.ok(&[b"JSON.SET", &name(key), b"$", set.as_bytes()]);
                if key == 0 {
                    c.ok(&[
                        b"INF.IDX", b"CREATE", b"by_n", b"ON", b"t", b"PATH", b"$.n", b"TYPE",
                        b"i64",
                    ]);
                }
                let added = c.call(&[b"JSON.NUMINCRBY", &name(key), b"$.n", b"1000"]);
                assert!(added.starts_with(b"$"), "{}", String::from_utf8_lossy(&added));
                let read = format!("{{\"n\":{},\"s\":\"{text}\"}}", key + 1000);
                model.insert(name(key), read.into_bytes());
            }
        }
    }
    model
}

/// Every value, and how many there are.
fn read_back(server: &Server, load: Load, model: &Model, when: &str) {
    let mut c = Client::connect(server.port);
    c.ok(&[b"INF.NS", b"USE", b"t"]);
    let read: &[u8] = match load {
        Load::Strings { .. } | Load::Mixed(_) => b"GET",
        Load::Documents { .. } => b"JSON.GET",
    };
    for (key, value) in model {
        let mut want = format!("${}\r\n", value.len()).into_bytes();
        want.extend_from_slice(value);
        want.extend_from_slice(b"\r\n");
        let got = c.call(&[read, key]);
        let head = String::from_utf8_lossy(&got[..got.len().min(120)]);
        assert!(got == want, "{when}: {} is {head}", String::from_utf8_lossy(key));
    }
    let size = String::from_utf8(c.call(&[b"DBSIZE"])).expect("utf8");
    assert_eq!(size, format!(":{}\r\n", model.len()), "{when}");
}

/// The node-wide sum of `name` over the last boot (`INFO persistence`).
fn boot_counter(server: &Server, name: &str) -> u64 {
    let info = Client::connect(server.port).call(&[b"INFO", b"persistence"]);
    let info = String::from_utf8(info).expect("utf8");
    let field = info.lines().find_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
    field.unwrap_or_else(|| panic!("no {name}: {info}")).trim().parse().expect("a count")
}

fn with<'a>(head: &[&'a [u8]], tail: &[&'a [u8]]) -> Vec<&'a [u8]> {
    [head, tail].concat()
}

fn run(row: &Row, end: End) {
    let what = format!("{:?} lowered, {end:?}", row.settings);
    let dir = data_root(row.settings[0]);
    let first = Server::boot(&dir, row.flags).unwrap_or_else(|e| panic!("{what}, before: {e}"));
    let mut c = Client::connect(first.port);
    for (key, high) in row.config {
        c.ok(&[b"CONFIG", b"SET", key.as_bytes(), high.as_bytes()]);
    }
    let mut create: Vec<&[u8]> =
        vec![b"INF.NS", b"CREATE", b"t", b"MODE", b"durable", b"FSYNC", b"always"];
    create.extend(row.create.iter().map(|arg| arg.as_bytes()));
    if row.create.contains(&"MEM-BUDGET") {
        c.ok(&with(&create, &[b"TAIL-STALL-TIMEOUT", hang::STALL_MS.to_string().as_bytes()]));
    } else {
        c.ok(&create);
    }
    c.ok(&[b"INF.NS", b"USE", b"t"]);
    let model = write(&mut c, row.load);
    if !row.lower.is_empty() {
        let mut set: Vec<&[u8]> = vec![b"INF.NS", b"SET", b"t"];
        set.extend(row.lower.iter().map(|arg| arg.as_bytes()));
        c.ok(&set);
    }
    drop(c);
    first.end(end);

    let after = match row.boot {
        Boot::Serves => row.flags_after,
        Boot::Names(parts) => {
            let refused = Server::boot(&dir, row.flags_after).err();
            let line = refused.unwrap_or_else(|| panic!("{what}: the boot serves"));
            assert!(parts.iter().all(|part| line.contains(part)), "{what}: {line}");
            row.flags
        }
    };
    let second = Server::boot(&dir, after).unwrap_or_else(|e| panic!("{what}: {e}"));
    if row.demotes.contains(&end) {
        let steps = boot_counter(&second, "recover_node_tier_demote_steps");
        assert!(steps > 0, "VACUOUS: {what}: the boot made no room");
    }
    read_back(&second, row.load, &model, &format!("{what}: second life"));
    read_back(&second, row.load, &model, &format!("{what}: second life, again"));
    second.end(End::Stop);
    if end == End::Stop {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    let third = Server::boot(&dir, after).unwrap_or_else(|e| panic!("{what}, third life: {e}"));
    read_back(&third, row.load, &model, &format!("{what}: third life"));
    third.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);
}

fn run_all(rows: &[Row]) {
    for row in rows {
        run(row, End::Cut);
        run(row, End::Stop);
    }
}

/// `BLOB-THRESHOLD` governs future writes only (ADR-0062 D3): an inline value
/// at or above the threshold a later `INF.NS SET` set is replayed, loaded and
/// read as it was stored.
#[test]
fn a_record_above_a_lowered_blob_threshold_is_taken_as_it_was_stored() {
    run_all(THRESHOLD_ROWS);
}

/// The other hot keys of a tiered namespace: a boot whose window no longer
/// holds what the log and the checkpoint name makes room.
#[test]
fn a_boot_makes_room_under_a_lowered_budget() {
    run_all(WINDOW_ROWS);
}

/// A record above half a lowered ring that no boot replays, as a tier file
/// holds it: it is read from there, and the node lives.
#[test]
fn a_cold_record_above_half_a_lowered_ring_is_read_where_it_lies() {
    run(&COLD_ROW, End::Stop);
}

#[test]
#[ignore = "red: a boot derives the ring from the lowered budget alone, so a stored inline record \
            above half of it is refused; the catalog must keep the ring's floor"]
fn a_record_above_half_a_lowered_ring_is_taken_as_it_was_stored() {
    run_all(HALF_RING_ROWS);
}

/// A `CONFIG SET` ends with its life, so each boot runs under the defaults,
/// where no operator can have raised a key: a catalog admitted under a raised
/// reserved-VA limit is a standing reservation (ADR-0062 D4).
#[test]
fn a_boot_under_the_default_config_takes_what_a_raised_key_admitted() {
    run_all(NODE_ROWS);
}

/// A flag lowered between two boots.
#[test]
fn a_boot_under_lowered_flags_takes_what_the_larger_node_wrote() {
    run_all(FLAG_ROWS);
}

/// Every setting the node names is lowered by a row or has a reason, and
/// neither list names a setting the node does not.
#[test]
fn every_setting_is_lowered_by_a_row_or_has_a_reason() {
    let dir = data_root("registry");
    let server = Server::boot(&dir, &[]).expect("boots");
    let mut c = Client::connect(server.port);
    c.ok(&[
        b"INF.NS",
        b"CREATE",
        b"t",
        b"MODE",
        b"durable",
        b"MEM-BUDGET",
        b"3mb",
        b"PATH-ENTRIES-MAX",
        b"4096",
        b"TAIL-STALL-TIMEOUT",
        hang::STALL_MS.to_string().as_bytes(),
    ]);
    let mut named: BTreeSet<String> = BTreeSet::new();
    named.extend(c.strings(&[b"CONFIG", b"GET", b"*"]).into_iter().step_by(2));
    named.extend(c.strings(&[b"INF.NS", b"INFO", b"t"]).into_iter().step_by(2));
    // What no command lowers has no row to miss: the node refuses the SET.
    for (key, low) in [
        ("MODE", "memory"),
        ("FSYNC", "everysec"),
        ("EVICTION", "allkeys-lru"),
        ("MAXMEMORY", "1mb"),
        ("TIER-IO-MODE", "buffered"),
        ("COLD-READ-QD", "1"),
        ("PATH-ENTRIES-MAX", "1"),
    ] {
        let refused = c.call(&[b"INF.NS", b"SET", b"t", key.as_bytes(), low.as_bytes()]);
        assert!(refused.starts_with(b"-"), "INF.NS SET moves {key}: give it a row");
    }
    for (key, low) in [("appendonly", "yes"), ("databases", "1"), ("doc-path-cache-size", "0")] {
        let refused = c.call(&[b"CONFIG", b"SET", key.as_bytes(), low.as_bytes()]);
        assert!(refused.starts_with(b"-"), "CONFIG SET moves {key}: give it a row");
    }
    let booted = c.strings(&[b"CONFIG", b"GET", b"maxmemory"]);
    assert_eq!(booted, ["maxmemory", "0"], "a boot has a maxmemory: give it a row");
    server.end(End::Stop);
    let _ = std::fs::remove_dir_all(&dir);

    let help = NodeBinary::built().command().arg("--help").output().expect("--help runs");
    let text = [help.stdout, help.stderr].concat();
    let text = String::from_utf8(text).expect("utf8");
    let flags = text.split(|c: char| !(c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'));
    named.extend(flags.filter(|word| word.len() > 2 && word.starts_with("--")).map(str::to_owned));
    assert!(named.len() > 60, "VACUOUS: the node names {} settings", named.len());

    let rows = TABLES.iter().flat_map(|rows| rows.iter());
    let lowered: BTreeSet<&str> = rows.flat_map(|row| row.settings.iter().copied()).collect();
    let given: Vec<&str> = NOT_LOWERED.iter().flat_map(|&(_, names)| names).copied().collect();
    let reasons: BTreeSet<&str> = given.iter().copied().collect();
    assert_eq!(reasons.len(), given.len(), "a setting has two reasons");
    let both: Vec<_> = lowered.intersection(&reasons).collect();
    assert!(both.is_empty(), "a row lowers what the reasons say cannot be: {both:?}");
    let listed: BTreeSet<String> = lowered.union(&reasons).map(|&s| s.to_owned()).collect();
    let missing: Vec<_> = named.difference(&listed).collect();
    assert!(missing.is_empty(), "no row lowers these and no reason is given: {missing:?}");
    let gone: Vec<_> = listed.difference(&named).collect();
    assert!(gone.is_empty(), "the node names none of these: {gone:?}");
}

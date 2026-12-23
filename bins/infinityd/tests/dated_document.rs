//! A document with a deadline, patched, then the node killed: every
//! acknowledged patch is there after the restart (`FSYNC always`), as the
//! same patches of an undated twin are. A document's image and its deadline
//! are two records of the log, and the patch's delta names the version the
//! image stands at (ADR-0043 D6), so a replay that counts the deadline as a
//! version drops the first patch and refuses the log at the second.
//!
//! `INF_DATED_WRITER_BIN` names another build to write every life but the
//! last: the log an earlier build wrote, read by this one. Such a build
//! dropped the first patch behind each dated image at its own restarts, so
//! what this one serves then, and says it met, is its own column (ADR-0043
//! A1.3).
//!
//! Every clock here ends a hang and decides nothing (ADR-0200 D7).
#![cfg(target_os = "linux")]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and a data directory, not cell code"
)]
#![allow(
    clippy::disallowed_types,
    reason = "test target: the node's stderr file, not cell code (ADR-0144 D5)"
)]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;
#[path = "support/resp_client.rs"]
mod resp_client;

use std::collections::BTreeMap;
use std::fs::File;
use std::net::TcpStream;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Command as Process, Stdio};
use std::time::Duration;

use inf_doc::apply::{ApplyOp, Number};
use inf_log::{
    DocLineage, FRAME_HEADER_LEN, FrameBuilder, FrameLayout, FrameStamp, Lsn, NsId, ReaderConfig,
    RecordView, SegmentId, SegmentReader, segment_file_name,
};
use node::{Node, NodeBinary};
use resp_client::Client;

const WRITER_BIN: &str = "INF_DATED_WRITER_BIN";
/// An hour in milliseconds: no boot of this test passes it.
const DEADLINE_MS: &[u8] = b"3600000";

type Command = &'static [&'static [u8]];

const SET: Command = &[b"JSON.SET", b"KEY", b"$", br#"{"qty":7,"pad":"PAD"}"#];
const EXPIRE: Command = &[b"PEXPIRE", b"KEY", DEADLINE_MS];
const CHECKPOINT: Command = &[b"INF.CKPT", b"WAIT"];
const ADD: Command = &[b"JSON.NUMINCRBY", b"KEY", b"$.qty", b"548"];
const ONE: Command = &[b"JSON.NUMINCRBY", b"KEY", b"$.qty", b"1"];
/// The life's last command: it ends by `SIGTERM` and its stop checkpoint
/// (ADR-0124 D2), not by a kill.
const STOP: Command = &[b"SIGTERM"];
const MEMBER: Command = &[b"JSON.SET", b"KEY", b"$.b", b"2"];

struct History {
    name: &'static str,
    /// One life a row; a kill ends each but one that [`STOP`]s.
    lives: &'static [&'static [Command]],
    /// `JSON.GET KEY $.qty $.b` after the last restart.
    wanted: &'static str,
    /// The dated document's where an earlier build wrote every other life,
    /// and [`MET`]'s counts.
    from_earlier: (&'static str, [u64; 4]),
}

/// What a boot says it met of an earlier build's log, in `INFO persistence`.
const MET: [&str; 4] = [
    "doc_replay_rebased_docs",
    "doc_replay_merged_docs",
    "doc_replay_unfit_deltas",
    "doc_deltas_dropped",
];

const HISTORIES: &[History] = &[
    History {
        name: "a patch after the dated document's checkpoint",
        lives: &[&[SET, EXPIRE, CHECKPOINT, ADD]],
        wanted: r#"{"$.qty":[555],"$.b":[]}"#,
        from_earlier: (r#"{"$.qty":[555],"$.b":[]}"#, [0; 4]),
    },
    History {
        name: "two patches of the log alone, the first of another length",
        lives: &[&[SET, EXPIRE, MEMBER, ONE]],
        wanted: r#"{"$.qty":[8],"$.b":[2]}"#,
        from_earlier: (r#"{"$.qty":[8],"$.b":[2]}"#, [0; 4]),
    },
    History {
        name: "a patch in each of two lives",
        lives: &[&[SET, EXPIRE, ONE], &[ONE]],
        wanted: r#"{"$.qty":[9],"$.b":[]}"#,
        from_earlier: (r#"{"$.qty":[9],"$.b":[]}"#, [0, 1, 0, 0]),
    },
    History {
        name: "a deadline, a restart, a patch",
        lives: &[&[SET, EXPIRE], &[ONE]],
        wanted: r#"{"$.qty":[8],"$.b":[]}"#,
        from_earlier: (r#"{"$.qty":[8],"$.b":[]}"#, [1, 0, 0, 0]),
    },
    // The begin marker's segment opens with the first life's frames. An
    // earlier build's second life images the document without its patch.
    History {
        name: "a checkpoint of the second life, then two patches",
        lives: &[&[SET, EXPIRE, ONE], &[CHECKPOINT, ONE, ADD]],
        wanted: r#"{"$.qty":[557],"$.b":[]}"#,
        from_earlier: (r#"{"$.qty":[556],"$.b":[]}"#, [0; 4]),
    },
    // A limit, stated (ADR-0043 A1.5): the earlier build's own boot drops the
    // patch and its stop images the document without it. The loss is for
    // good, and no log tells a later boot of it.
    History {
        name: "a patch, then a life that only stops",
        lives: &[&[SET, EXPIRE, ADD], &[STOP]],
        wanted: r#"{"$.qty":[555],"$.b":[]}"#,
        from_earlier: (r#"{"$.qty":[7],"$.b":[]}"#, [0; 4]),
    },
];

fn scratch(row: usize) -> PathBuf {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-dated-document")
        .join(format!("{row}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch");
    dir
}

/// A node over `dir`, serving; `Err` holds what it said when it refused the
/// boot.
fn boot(binary: NodeBinary, dir: &Path, life: usize) -> Result<(Node, Client), String> {
    let stderr = dir.join(format!("node.{life}.log"));
    let mut node = binary
        .command()
        .on_free_port()
        .args(["--cells", "1", "--device-probe", "off", "--data-dir"])
        .arg(dir.join("data"))
        .stdout(Stdio::null())
        .stderr(Stdio::from(File::create(&stderr).expect("stderr file")))
        .spawn()
        .expect("spawn infinityd");
    let deadline = hang::Deadline::hang("the node's boot");
    loop {
        if node.try_wait().expect("try_wait").is_some() {
            return Err(std::fs::read_to_string(&stderr).unwrap_or_default());
        }
        if TcpStream::connect(("127.0.0.1", node.port())).is_ok() {
            let mut client = Client::connect(node.port());
            // Loading ends, or the node exits with the refusal it names.
            let pinged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                client.call(&[b"DBSIZE"]);
            }));
            if pinged.is_ok() {
                return Ok((node, client));
            }
        }
        deadline.check(|| "the node neither served nor exited".to_owned());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The graceful stop, to the node's exit.
fn stop(node: &mut Node) {
    let sent = Process::new("kill").args(["-TERM", &node.id().to_string()]).status();
    assert!(sent.expect("kill(1)").success(), "kill -TERM failed");
    let deadline = hang::Deadline::hang("the node's exit after SIGTERM");
    loop {
        if let Some(status) = node.try_wait().expect("try_wait") {
            return assert!(status.success(), "the graceful stop: {status}");
        }
        deadline.check(|| "still running after SIGTERM".to_owned());
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// [`MET`]'s counts as the node says them.
fn met(client: &mut Client) -> [u64; 4] {
    let info = client.call(&[b"INFO", b"persistence"]);
    let info = String::from_utf8_lossy(&info);
    MET.map(|name| {
        let mut said = info.lines().filter_map(|line| line.strip_prefix(name)?.strip_prefix(':'));
        let line = said.next().unwrap_or_else(|| panic!("no {name}"));
        assert_eq!(said.next(), None, "{name} is said twice");
        line.trim().parse().expect("a count")
    })
}

/// Runs one history on a document and an undated twin and returns what
/// `JSON.GET` answers for each after the last kill, and [`met`]'s counts.
fn run(row: usize, history: &History) -> Result<([String; 2], [u64; 4]), String> {
    let dir = scratch(row);
    let pad = "x".repeat(200);
    for (life, commands) in history.lives.iter().enumerate() {
        let (mut node, mut client) = boot(NodeBinary::built_or(WRITER_BIN), &dir, life)?;
        if life == 0 {
            client.ok(&[b"INF.NS", b"CREATE", b"app", b"MODE", b"durable", b"FSYNC", b"always"]);
        }
        client.ok(&[b"INF.NS", b"USE", b"app"]);
        for command in commands.iter().filter(|command| **command != STOP) {
            for key in ["dated", "undated"] {
                // The twin takes no deadline, and one checkpoint is of both:
                // a second, after the first key's patch, would image it.
                if key == "undated" && [EXPIRE, CHECKPOINT].contains(command) {
                    continue;
                }
                let args: Vec<Vec<u8>> = command
                    .iter()
                    .map(|arg| {
                        let arg = std::str::from_utf8(arg).expect("utf8");
                        arg.replace("KEY", key).replace("PAD", &pad).into_bytes()
                    })
                    .collect();
                let args: Vec<&[u8]> = args.iter().map(Vec::as_slice).collect();
                let reply = client.call(&args);
                assert!(!reply.starts_with(b"-"), "{}", String::from_utf8_lossy(&reply));
            }
        }
        if commands.last() == Some(&STOP) {
            stop(&mut node);
        } else {
            node.kill().expect("SIGKILL");
        }
    }
    let (mut node, mut client) = boot(NodeBinary::built(), &dir, history.lives.len())?;
    client.ok(&[b"INF.NS", b"USE", b"app"]);
    let read = |client: &mut Client, key: &[u8]| {
        let reply = client.call(&[b"JSON.GET", key, b"$.qty", b"$.b"]);
        String::from_utf8_lossy(&reply).lines().nth(1).unwrap_or_default().to_owned()
    };
    let served = [read(&mut client, b"dated"), read(&mut client, b"undated")];
    let met = met(&mut client);
    node.kill().expect("SIGKILL");
    Ok((served, met))
}

#[test]
fn an_acknowledged_patch_of_a_dated_document_outlives_a_kill() {
    let mut wrong = Vec::new();
    let earlier = std::env::var_os(WRITER_BIN).is_some();
    for (row, history) in HISTORIES.iter().enumerate() {
        let (dated, met) = if earlier { history.from_earlier } else { (history.wanted, [0; 4]) };
        let wanted = Ok(([dated.to_owned(), history.wanted.to_owned()], met));
        let served = run(row, history);
        if served != wanted {
            wrong.push(format!("{}:\n  wanted {wanted:?}\n  served {served:?}", history.name));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Appends one frame of the next life to the killed node's log, as an earlier
/// build's node would have after its restart: `patches` are the keys, the
/// versions they name and what they add to `$.qty`.
fn append_life(dir: &Path, patches: &[(&[u8], u32, i64)]) {
    let log_dir = dir.join("data/shard-0/log");
    let config = ReaderConfig::default();
    let mut reader = SegmentReader::open(&inf_server::StdSegmentFs, &log_dir, SegmentId(0), config)
        .expect("the log's first segment");
    let mut images: BTreeMap<Vec<u8>, (DocLineage, u32)> = BTreeMap::new();
    let mut last = None;
    while let Some(frame) = reader.next_frame().expect("whole frames") {
        last = frame.stamp();
        for record in frame.records() {
            if let RecordView::DocFull { key, lineage, idoc, .. } = record.expect("a record").1 {
                images.insert(key.to_vec(), (lineage, idoc.len() as u32));
            }
        }
    }
    let (end, last) = (reader.offset(), last.expect("a stamped frame"));
    let program = inf_doc::path::compile(b"$.qty").expect("path");
    let mut frame = FrameBuilder::new();
    for &(key, base_version, by) in patches {
        let (lineage, post_len) = images[key];
        let mut operand = Vec::new();
        let op = ApplyOp::NumIncrBy(Number::I64(by));
        let opcode = inf_doc::encode_apply_op(&op, &mut operand) as u8;
        frame.append(&RecordView::DocDelta {
            ns: NsId(inf_store::FIRST_NAMED_NS_ID),
            key,
            lineage,
            base_version,
            match_count: 1,
            post_len,
            opcode,
            program: program.as_bytes(),
            operand: &operand,
        });
    }
    let first = Lsn::new(SegmentId(0), end + FRAME_HEADER_LEN as u32);
    let stamp = FrameStamp { epoch: last.epoch + 1, seq: 1, covered_lsn: u64::from(end) };
    let bytes = frame.finalize(first, stamp, FrameLayout::Packed).to_vec();
    let path = log_dir.join(segment_file_name(SegmentId(0)));
    let file = std::fs::OpenOptions::new().write(true).open(path).expect("the segment");
    file.write_all_at(&bytes, u64::from(end)).expect("the frame");
}

/// What a boot met of an earlier build's log reaches the operator: the four
/// counts in `INFO persistence`, and the cell's recovered line with the keys
/// (ADR-0043 A1.5). No other build is needed: the later life is written here.
#[test]
fn a_boot_says_what_it_met_of_an_earlier_builds_log() {
    let dir = scratch(HISTORIES.len());
    let (mut node, mut client) = boot(NodeBinary::built(), &dir, 0).expect("the first boot");
    client.ok(&[b"INF.NS", b"CREATE", b"app", b"MODE", b"durable", b"FSYNC", b"always"]);
    client.ok(&[b"INF.NS", b"USE", b"app"]);
    // Each document stands at version 1, and at 2 with its deadline; it is
    // longer than its patch, which so logs a delta and no image.
    let document = format!(r#"{{"qty":7,"pad":"{}"}}"#, "x".repeat(200));
    for key in [&b"rebased"[..], b"merged", b"dropped"] {
        client.ok(&[b"JSON.SET", key, b"$", document.as_bytes()]);
        let armed = client.call(&[b"PEXPIRE", key, DEADLINE_MS]);
        assert_eq!(armed, b":1\r\n");
    }
    client.call(&[b"JSON.NUMINCRBY", b"merged", b"$.qty", b"1"]);
    node.kill().expect("SIGKILL");
    // Its drop waits for the exit, which gives the directory's lock back.
    drop(node);
    append_life(
        &dir,
        &[
            (b"rebased", 3, 10),
            (b"merged", 3, 20),
            // A sum past 64 bits beside the patch that build had dropped.
            (b"merged", 4, i64::MAX),
            (b"dropped", 1, 40),
        ],
    );

    let (mut node, mut client) = boot(NodeBinary::built(), &dir, 1).expect("the log is healthy");
    client.ok(&[b"INF.NS", b"USE", b"app"]);
    let mut read = |key: &[u8]| {
        let reply = client.call(&[b"JSON.GET", key, b"$.qty"]);
        String::from_utf8_lossy(&reply).lines().nth(1).unwrap_or_default().to_owned()
    };
    assert_eq!([read(b"rebased"), read(b"merged"), read(b"dropped")], ["[17]", "[28]", "[7]"]);
    assert_eq!(met(&mut client), [1, 1, 1, 1]);
    let deadline = hang::Deadline::hang("the cell's recovered line");
    let line = loop {
        let said = std::fs::read_to_string(dir.join("node.1.log")).unwrap_or_default();
        if let Some(line) = said.lines().find(|line| line.contains("cell 0 recovered")) {
            break line.to_owned();
        }
        deadline.check(|| format!("no recovered line: {said}"));
        std::thread::sleep(Duration::from_millis(5));
    };
    for said in [
        "1 dated documents one version on",
        "1 with a patch that build had stopped serving",
        "1 later patches changing nothing",
        r#"first keys "rebased" "merged"; start no earlier build on this data directory again"#,
        r#"1 acknowledged document patches DROPPED (ADR-0043 A1.4), first keys "dropped""#,
    ] {
        assert!(line.contains(said), "{said:?} is not in {line:?}");
    }
    node.kill().expect("SIGKILL");
}

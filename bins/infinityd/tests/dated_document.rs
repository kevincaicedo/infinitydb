//! A document with a deadline, patched, then the node killed: every
//! acknowledged patch is there after the restart (`FSYNC always`), as the
//! same patches of an undated twin are. A document's image and its deadline
//! are two records of the log, and the patch's delta names the version the
//! image stands at (ADR-0043 D6), so a replay that counts the deadline as a
//! version drops the first patch and refuses the log at the second.
//!
//! `INF_DATED_WRITER_BIN` names another build to write every life but the
//! last: the log an earlier build wrote, read by this one.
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

use std::fs::File;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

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
const MEMBER: Command = &[b"JSON.SET", b"KEY", b"$.b", b"2"];

struct History {
    name: &'static str,
    /// One life a row; a kill ends each.
    lives: &'static [&'static [Command]],
    /// `JSON.GET KEY $.qty $.b` after the last restart.
    wanted: &'static str,
}

const HISTORIES: &[History] = &[
    History {
        name: "a patch after the dated document's checkpoint",
        lives: &[&[SET, EXPIRE, CHECKPOINT, ADD]],
        wanted: r#"{"$.qty":[555],"$.b":[]}"#,
    },
    History {
        name: "two patches of the log alone, the first of another length",
        lives: &[&[SET, EXPIRE, MEMBER, ONE]],
        wanted: r#"{"$.qty":[8],"$.b":[2]}"#,
    },
    History {
        name: "a patch in each of two lives",
        lives: &[&[SET, EXPIRE, ONE], &[ONE]],
        wanted: r#"{"$.qty":[9],"$.b":[]}"#,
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

/// Runs one history on a document and an undated twin and returns what
/// `JSON.GET` answers for each after the last kill.
fn run(row: usize, history: &History) -> Result<[String; 2], String> {
    let dir = scratch(row);
    let pad = "x".repeat(200);
    for (life, commands) in history.lives.iter().enumerate() {
        let (mut node, mut client) = boot(NodeBinary::built_or(WRITER_BIN), &dir, life)?;
        if life == 0 {
            client.ok(&[b"INF.NS", b"CREATE", b"app", b"MODE", b"durable", b"FSYNC", b"always"]);
        }
        client.ok(&[b"INF.NS", b"USE", b"app"]);
        for command in *commands {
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
        node.kill().expect("SIGKILL");
    }
    let (mut node, mut client) = boot(NodeBinary::built(), &dir, history.lives.len())?;
    client.ok(&[b"INF.NS", b"USE", b"app"]);
    let read = |client: &mut Client, key: &[u8]| {
        let reply = client.call(&[b"JSON.GET", key, b"$.qty", b"$.b"]);
        String::from_utf8_lossy(&reply).lines().nth(1).unwrap_or_default().to_owned()
    };
    let served = [read(&mut client, b"dated"), read(&mut client, b"undated")];
    node.kill().expect("SIGKILL");
    Ok(served)
}

#[test]
fn an_acknowledged_patch_of_a_dated_document_outlives_a_kill() {
    let mut wrong = Vec::new();
    for (row, history) in HISTORIES.iter().enumerate() {
        let served = run(row, history);
        if served
            .as_ref()
            .is_ok_and(|[dated, undated]| dated == history.wanted && undated == history.wanted)
        {
            continue;
        }
        wrong.push(format!(
            "{}: wanted {}, [dated, undated] {served:?}",
            history.name, history.wanted
        ));
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

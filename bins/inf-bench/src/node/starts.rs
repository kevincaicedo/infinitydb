//! Every process that the two bench tools start, by file and program (ADR-0254
//! D5): a node has one way, `launch_infinityd` from a judged
//! [`super::NodeFile`] here and `inf-compare`'s own from a file that this
//! harness judged for it. A start that is not in this table is a red, so a verb
//! that starts a node another way says so here or does not merge.
//!
//! A type holds the launcher's side. This side is a table, since no type keeps
//! `std::process::Command` out of a module, and clippy reads one list of
//! refused methods for the whole workspace, whose tests start processes
//! everywhere. The reader sees `Command::new` whatever stands before it, and
//! refuses the spellings under which it would not.

use std::path::Path;

/// File, the program of each `Command::new` in it as written, and what that is.
const STARTS: [(&str, &[&str], &str); 15] = [
    ("inf-bench/src/blobset.rs", &["\"sh\""], "a test's"),
    ("inf-bench/src/envcheck.rs", &["cmd"], "the host's git and pmset"),
    (
        "inf-bench/src/gaterun.rs",
        &[
            "&bin",
            "\"setpriv\"",
            "\"setpriv\"",
            "\"kill\"",
            "Server: path",
            "Server: bin",
            "bin",
            "Server: bin",
            "\"true\"",
            "Server: \"sh\"",
            "Server: \"sleep\"",
            "std::env::current_exe().expect(\"this binary\")",
        ],
        "the server as named (macOS) and under setpriv; a stop; NODE, by launch_infinityd; \
         dragonfly, its version, redis; tests'",
    ),
    ("inf-bench/src/gaterun/proc/tests.rs", &["\"sleep\""], "a test's"),
    ("inf-bench/src/m45rows/index_rows.rs", &["\"taskset\""], "over this harness's own threads"),
    ("inf-bench/src/m45rows/index_rows/boot.rs", &["\"kill\""], "a stop"),
    ("inf-bench/src/m45rows/s39d.rs", &["&inf"], "inf cache-evict"),
    ("inf-bench/src/m45rows/scan_storm.rs", &["\"sh\""], "a test's"),
    (
        "inf-bench/src/node.rs",
        &["self.path()", "\"getconf\"", "\"sha256sum\""],
        "the file's --version; the host's libc; a sum",
    ),
    ("inf-compare/src/affinity.rs", &["program"], "the generators, and a server's taskset"),
    (
        "inf-compare/src/engine.rs",
        &[
            "\"docker\"",
            "\"docker\"",
            "\"docker\"",
            "\"docker\"",
            "program",
            "\"ps\"",
            "\"docker\"",
            "program",
            "program",
        ],
        "containers; a version; NODE and the comparators, by spawn; whether one is on PATH",
    ),
    ("inf-compare/src/env.rs", &["path", "program", "program"], "env-check; the host's tools"),
    ("inf-compare/src/env/tests.rs", &["\"cp\""], "a test's"),
    ("inf-compare/src/main.rs", &["\"docker\""], "docker info"),
    ("inf-compare/src/node.rs", &["\"sha256sum\"", "judge"], "a sum; the judge of its NODE"),
];

/// Spellings that start a process, or name the starter, past [`programs`].
const UNSEEN: [&str; 7] = [
    "Command as ",
    "= Command;",
    "pub use std::process",
    "process::*",
    "CommandExt",
    "posix_spawn",
    "libc::exec",
];

fn sources(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a source directory") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|kind| kind == "rs") && !path.ends_with(OWN) {
            found.push(path);
        }
    }
}

/// This file, whose table holds the words that it looks for.
const OWN: &str = "node/starts.rs";

/// The program of each `Command::new` in `text`, in order: what stands between
/// its parentheses, or a line that says it is passed on as a function.
fn programs(text: &str) -> Vec<String> {
    const CALL: &str = "Command::new";
    let program = |(at, _): (usize, &str)| {
        let server = if text[..at].ends_with("Server") { "Server: " } else { "" };
        let after = text[at + CALL.len()..].trim_start();
        let Some(inside) = after.strip_prefix('(') else {
            return format!("{server}passed on");
        };
        let mut depth = 1_usize;
        let end = inside.find(|c| {
            depth = match c {
                '(' => depth + 1,
                ')' => depth - 1,
                _ => depth,
            };
            depth == 0
        });
        let inside = &inside[..end.unwrap_or(inside.len())];
        format!("{server}{}", inside.trim().trim_end_matches(','))
    };
    text.match_indices(CALL).map(program).collect()
}

fn read() -> Vec<(String, String)> {
    let bins = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("bins/");
    let mut files = Vec::new();
    for tool in ["inf-bench/src", "inf-compare/src"] {
        sources(&bins.join(tool), &mut files);
    }
    let name = |path: &Path| {
        path.strip_prefix(bins).expect("under bins/").to_string_lossy().replace('\\', "/")
    };
    files
        .iter()
        .map(|path| (name(path), std::fs::read_to_string(path).expect("a source file")))
        .collect()
}

#[test]
fn every_process_a_bench_tool_starts_is_listed() {
    let mut found: Vec<(String, Vec<String>)> = read()
        .into_iter()
        .map(|(file, text)| (file, programs(&text)))
        .filter(|(_, programs)| !programs.is_empty())
        .collect();
    found.sort();
    let listed: Vec<(String, Vec<String>)> = STARTS
        .iter()
        .map(|(file, programs, _)| {
            ((*file).to_owned(), programs.iter().map(|&program| program.to_owned()).collect())
        })
        .collect();
    assert_eq!(found, listed, "a node is started by launch_infinityd alone (ADR-0254 D5)");
}

#[test]
fn no_start_is_spelled_past_the_table() {
    for (file, text) in read() {
        for word in UNSEEN {
            assert!(!text.contains(word), "{file}: `{word}` hides a start from the table");
        }
    }
}

#[test]
fn a_start_is_read_in_every_spelling() {
    let spelled = "std::process::Command::new(bin); Command::new (\n    a.b(c),\n);\n\
                   ServerCommand::new(x)?; names.map(Command::new)";
    assert_eq!(programs(spelled), ["bin", "a.b(c)", "Server: x", "passed on"]);
}

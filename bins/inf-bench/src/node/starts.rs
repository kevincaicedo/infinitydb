//! Every process that the two bench tools start, by file (ADR-0254 D5): a node
//! has one way, `launch_infinityd` from a judged [`super::NodeBinary`] here and
//! `inf-compare`'s own from a file that this harness judged for it. A start that
//! is not in this table is a red, so a verb that starts a node another way
//! says so here or does not merge.

use std::path::Path;

/// File, its `Command::new` calls, and what they start.
const STARTS: [(&str, usize, &str); 14] = [
    ("inf-bench/src/blobset.rs", 1, "test: a shell"),
    ("inf-bench/src/envcheck.rs", 1, "the host's git and pmset"),
    (
        "inf-bench/src/gaterun.rs",
        7,
        "ServerCommand, private: NODE by launch_infinityd, and the comparators redis and \
         dragonfly; its setpriv; a kill; dragonfly's version; tests: true, this binary",
    ),
    ("inf-bench/src/gaterun/proc/tests.rs", 1, "test: sleep"),
    ("inf-bench/src/m45rows/index_rows.rs", 1, "taskset over this harness's own threads"),
    ("inf-bench/src/m45rows/index_rows/boot.rs", 1, "a kill"),
    ("inf-bench/src/m45rows/s39d.rs", 1, "inf cache-evict"),
    ("inf-bench/src/m45rows/scan_storm.rs", 1, "test: a shell"),
    ("inf-bench/src/node.rs", 3, "the file's --version, sha256sum, getconf"),
    ("inf-compare/src/affinity.rs", 1, "the generators and a wrapped server"),
    ("inf-compare/src/engine.rs", 9, "NODE and the comparators, by spawn; docker; versions"),
    ("inf-compare/src/env.rs", 3, "inf-bench env-check, versions, the host's tools"),
    ("inf-compare/src/main.rs", 1, "docker info"),
    ("inf-compare/src/node.rs", 1, "inf-bench env-check --node: the judge of its NODE"),
];

fn sources(dir: &Path, found: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("a source directory") {
        let path = entry.expect("an entry").path();
        if path.is_dir() {
            sources(&path, found);
        } else if path.extension().is_some_and(|kind| kind == "rs") {
            found.push(path);
        }
    }
}

#[test]
fn every_process_a_bench_tool_starts_is_listed() {
    let bins = Path::new(env!("CARGO_MANIFEST_DIR")).parent().expect("bins/");
    let mut files = Vec::new();
    for tool in ["inf-bench/src", "inf-compare/src"] {
        sources(&bins.join(tool), &mut files);
    }
    let call = concat!("Command", "::new(");
    let own = concat!("Server", "Command", "::new(");
    let mut read: Vec<(String, usize)> = files
        .iter()
        .map(|path| {
            let text = std::fs::read_to_string(path).expect("a source file");
            let name = path.strip_prefix(bins).expect("under bins/").to_string_lossy();
            (name.replace('\\', "/"), text.matches(call).count() - text.matches(own).count())
        })
        .filter(|(_, calls)| *calls > 0)
        .collect();
    read.sort();
    let mut listed: Vec<(String, usize)> = STARTS
        .iter()
        .filter(|(_, calls, _)| *calls > 0)
        .map(|&(name, calls, _)| (name.to_owned(), calls))
        .collect();
    listed.sort();
    assert_eq!(read, listed, "a node is started by launch_infinityd alone (ADR-0254 D5)");
}

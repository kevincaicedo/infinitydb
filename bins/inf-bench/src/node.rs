//! The files a harness starts as its nodes (ADR-0254 D5): a number that is
//! published is read on the file a user downloads.
//!
//! [`RunNodes::of`] reads a verb's flags once: whether the run binds, and
//! which files it measures. [`NodeBinary`] has no other constructor than
//! [`NodeBinary::of`], and [`crate::gaterun::launch_infinityd`] takes nothing
//! else, so no verb starts a node whose file was not judged, or is not named
//! in the report as another build than the release's.
//!
//! The `MANIFEST` guards against a mistake, not against a forger: who writes
//! both files can write what he likes.

use std::io::Read as _;
use std::path::Path;
use std::process::Command;

use crate::cli::{Flags, default_infinityd_bin};
use crate::envcheck::{Probe, ProbeResult};

/// The release's recipe, as this harness was built beside it: its pins are the
/// ones a `MANIFEST` must hold.
const RECIPE: &str = include_str!("../../../Dockerfile");

/// What a report says of a file that `scripts/release-build.sh` did not write.
const NATIVE: &str = "native build, not the release's";

/// glibc's loaders on the architectures that ship: `where` of
/// `scripts/release-build.sh` holds the programs to them.
const LOADERS: [&str; 2] = ["/lib64/ld-linux-x86-64.so.2", "/lib/ld-linux-aarch64.so.1"];

/// A `MANIFEST` is one line a file and under 10 KB; a longer file beside a node
/// is something else, and is refused unread.
const MANIFEST_BYTES_MAX: u64 = 1 << 20;

/// The files of one run and whether it binds: a report takes its tier from
/// here, so a binding one names files that were judged.
pub(crate) struct RunNodes {
    pub reference_box: bool,
    pub candidate: NodeBinary,
    pub baseline: Option<NodeBinary>,
}

impl RunNodes {
    /// The verb's `--infinityd-bin` and `--baseline-bin`, judged and printed.
    pub(crate) fn of(flags: &Flags) -> Result<RunNodes, String> {
        RunNodes::of_env(flags, in_this_process)
    }

    fn of_env(flags: &Flags, is_set: impl Fn(&str) -> bool) -> Result<RunNodes, String> {
        if flags.bool("reference-box") {
            untouched(is_set).map_err(|why| format!("--reference-box: {why}"))?;
        }
        let candidate = match flags.get("attach-port") {
            Some(port) => NodeBinary::attached(flags, port)?,
            None => {
                NodeBinary::of(flags, &flags.str_or("infinityd-bin", &default_infinityd_bin()))?
            }
        };
        let nodes = RunNodes {
            reference_box: flags.bool("reference-box"),
            candidate,
            baseline: flags
                .get("baseline-bin")
                .map(|path| NodeBinary::of(flags, path))
                .transpose()?,
        };
        println!("{}", nodes.lines());
        Ok(nodes)
    }

    /// The report head's line for each file.
    pub(crate) fn lines(&self) -> String {
        let candidate = format!("node: {}", self.candidate.label());
        match &self.baseline {
            Some(baseline) => format!("{candidate}\nbaseline node: {}", baseline.label()),
            None => candidate,
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(reference_box: bool) -> RunNodes {
        RunNodes { reference_box, candidate: NodeBinary::for_test("infinityd"), baseline: None }
    }
}

/// The one thing a node is started from. It prints as its path.
#[derive(Debug)]
pub(crate) enum NodeBinary {
    Release(ReleaseBinary),
    /// Any other build: its numbers are published nowhere.
    Native {
        path: String,
        why: String,
    },
}

impl NodeBinary {
    /// The file at `path` for the run that `flags` describe. A verb that knows
    /// no `--reference-box` never binds, and its nodes are named all the same.
    pub(crate) fn of(flags: &Flags, path: &str) -> Result<NodeBinary, String> {
        match ReleaseBinary::open(path) {
            Ok(release) => Ok(NodeBinary::Release(release)),
            Err(why) if flags.bool("reference-box") => Err(format!(
                "--reference-box starts the release's infinityd alone (ADR-0254 D5): {why}; name \
                 one by --infinityd-bin or --baseline-bin <out>/infinityd, of \
                 scripts/release-build.sh [--source <checkout>] <out>"
            )),
            Err(why) => Ok(NodeBinary::Native { path: path.to_owned(), why }),
        }
    }

    /// A node that something else started: which file it runs is not known.
    fn attached(flags: &Flags, port: &str) -> Result<NodeBinary, String> {
        if flags.bool("reference-box") {
            return Err(format!(
                "--attach-port {port} with --reference-box: this run did not start that node, so \
                 no file is judged (ADR-0254 D5)"
            ));
        }
        let why = "this run did not start it, so its file is not judged".to_owned();
        Ok(NodeBinary::Native { path: format!("the node attached at port {port}"), why })
    }

    #[cfg(test)]
    pub(crate) fn for_test(path: &str) -> NodeBinary {
        NodeBinary::Native { path: path.into(), why: "a test".into() }
    }

    pub(crate) fn path(&self) -> &str {
        match self {
            NodeBinary::Release(release) => &release.path,
            NodeBinary::Native { path, .. } => path,
        }
    }

    /// What a report says of the file, on one line.
    pub(crate) fn label(&self) -> String {
        match self {
            NodeBinary::Release(release) => release.label(),
            NodeBinary::Native { why, .. } => format!("{NATIVE} ({why})"),
        }
    }

    /// The first line of its `--version`, or why there is none.
    pub(crate) fn version(&self) -> Result<String, String> {
        let said =
            Command::new(self.path()).arg("--version").output().map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&said.stdout).lines().next().unwrap_or("").trim().to_owned())
    }
}

impl std::fmt::Display for NodeBinary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.path())
    }
}

/// An `infinityd` that `scripts/release-build.sh` wrote, by the `MANIFEST`
/// beside it: `<out>/infinityd`, or the one of an unpacked tarball.
#[derive(Debug)]
pub(crate) struct ReleaseBinary {
    path: String,
    commit: String,
    sha256: String,
    libc: String,
}

impl ReleaseBinary {
    /// The one constructor. A refusal names the line it read and the one it
    /// wants.
    pub(crate) fn open(path: &str) -> Result<ReleaseBinary, String> {
        let real = std::fs::canonicalize(path).map_err(|e| format!("{path}: {e}"))?;
        let manifest_path = real.with_file_name("MANIFEST");
        let shown = manifest_path.display();
        let manifest = manifest_text(&manifest_path)?;
        let manifest = Manifest::parse(&manifest).map_err(|why| format!("{shown}: {why}"))?;
        let path = real.to_str().ok_or_else(|| format!("{path}: its path is not UTF-8"))?;
        let sha256 = sha256(path)?;
        if real.file_name().is_none_or(|name| name != "infinityd") || sha256 != manifest.sha256 {
            return Err(format!(
                "{shown} says `{}  infinityd`; {path} wants `{sha256}  infinityd`",
                manifest.sha256
            ));
        }
        let bytes = std::fs::read(&real).map_err(|e| format!("{path}: {e}"))?;
        let loader = interpreter(&bytes).unwrap_or("none");
        if !LOADERS.contains(&loader) {
            return Err(format!(
                "{path} asks for the loader `{loader}`, not {}",
                LOADERS.join(" or ")
            ));
        }
        Ok(ReleaseBinary {
            path: path.to_owned(),
            commit: manifest.commit.to_owned(),
            sha256,
            libc: manifest.libc.to_owned(),
        })
    }

    /// The host's glibc is the one the file runs on, and sets its rate.
    fn label(&self) -> String {
        let host = Command::new("getconf").arg("GNU_LIBC_VERSION").output();
        let host = host.map(|said| String::from_utf8_lossy(&said.stdout).trim().to_owned());
        format!(
            "the release's file, commit {}, sha256 {}, linked with libc6 {}, run on {}",
            self.commit,
            self.sha256,
            self.libc,
            host.unwrap_or_else(|e| format!("a libc getconf does not name ({e})"))
        )
    }
}

/// What moves a node's numbers from outside its file: glibc's own settings, and
/// a library put before those it was linked with.
const OUTSIDE: [&str; 3] = ["GLIBC_TUNABLES", "LD_PRELOAD", "LD_LIBRARY_PATH"];

/// Whether a published number may be read on a node of this environment, where
/// `is_set` says which variables are.
fn untouched(is_set: impl Fn(&str) -> bool) -> Result<(), String> {
    let set: Vec<&str> = OUTSIDE.into_iter().filter(|name| is_set(name)).collect();
    if set.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} set: it moves a number from outside the node's file; unset it, and \
         start this program itself (`cargo run` sets LD_LIBRARY_PATH)",
        set.join(", ")
    ))
}

fn in_this_process(name: &str) -> bool {
    std::env::var_os(name).is_some()
}

/// `env-check --node <file>`: the judge of a script that starts its node
/// itself, by the same constructor.
pub(crate) struct ReleaseNode(Result<String, String>);

impl ReleaseNode {
    pub(crate) fn of(path: &str) -> ReleaseNode {
        ReleaseNode::of_env(path, in_this_process)
    }

    fn of_env(path: &str, is_set: impl Fn(&str) -> bool) -> ReleaseNode {
        let read = untouched(is_set).and_then(|()| ReleaseBinary::open(path));
        ReleaseNode(read.map(|release| release.label()))
    }
}

impl Probe for ReleaseNode {
    fn name(&self) -> &'static str {
        "release-node"
    }

    fn check(&self) -> ProbeResult {
        self.0.as_ref().map_or_else(|why| ProbeResult::Fail(why.clone()), |_| ProbeResult::Pass)
    }

    fn figure(&self) -> Option<String> {
        self.0.clone().ok()
    }
}

fn manifest_text(path: &Path) -> Result<String, String> {
    let shown = path.display();
    let file = std::fs::File::open(path)
        .map_err(|e| format!("{shown}: {e}; scripts/release-build.sh <out> writes one"))?;
    let mut text = String::new();
    let read = file.take(MANIFEST_BYTES_MAX + 1).read_to_string(&mut text);
    let read = read.map_err(|e| format!("{shown}: {e}"))?;
    if read as u64 > MANIFEST_BYTES_MAX {
        return Err(format!("{shown} is over {MANIFEST_BYTES_MAX} bytes: no release's MANIFEST"));
    }
    Ok(text)
}

/// What a clean build's `MANIFEST` says of its `infinityd`.
struct Manifest<'a> {
    commit: &'a str,
    sha256: &'a str,
    /// The C library's package and version, as linked.
    libc: &'a str,
}

impl<'a> Manifest<'a> {
    fn parse(text: &'a str) -> Result<Manifest<'a>, String> {
        let commit = only(text, "# commit ", "")?;
        for (key, sha) in [("commit", commit), ("recipe", only(text, "# recipe ", "")?)] {
            if sha.len() != 40 || !sha.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(format!(
                    "`# {key} {sha}`: wants `# {key} <40 hex digits>`, a checkout with no change"
                ));
            }
        }
        let pins: Vec<&str> = text.lines().filter_map(|line| line.strip_prefix("# pin ")).collect();
        let wanted = pins_of(RECIPE);
        if pins != wanted {
            return Err(format!(
                "its pins are `{}`; the recipe's are `{}`",
                pins.join("`, `"),
                wanted.join("`, `")
            ));
        }
        let libc = only(text, "# package libc6 ", "")?;
        let libc = libc.split(' ').next().unwrap_or(libc);
        Ok(Manifest { commit, sha256: only(text, "", "  infinityd")?, libc })
    }
}

/// What stands between `before` and `after` on the one line that has both.
fn only<'a>(text: &'a str, before: &str, after: &str) -> Result<&'a str, String> {
    let mut found = text.lines().filter_map(|line| line.strip_prefix(before)?.strip_suffix(after));
    match (found.next(), found.next()) {
        (Some(one), None) => Ok(one),
        (None, _) => Err(format!("no line `{before}…{after}`")),
        (Some(_), Some(_)) => Err(format!("more than one line `{before}…{after}`")),
    }
}

/// The pins of a `Dockerfile`, as `manifest` of `scripts/release-build.sh`
/// writes them: the images named by digest, and the archive's date.
fn pins_of(recipe: &str) -> Vec<String> {
    let image = |line: &str| {
        let (image, _) = line.strip_prefix("FROM ")?.split_once(" AS ")?;
        image.contains("@sha256:").then(|| image.to_owned())
    };
    let archive = |line: &str| {
        let (date, _) = line.split_once("APT::Snapshot \"")?.1.split_once('"')?;
        Some(format!("snapshot.ubuntu.com {date}"))
    };
    recipe.lines().filter_map(|line| image(line).or_else(|| archive(line))).collect()
}

/// The loader an ELF file of 64 bits, little-endian, asks for: the text of its
/// `PT_INTERP`. `None` for a static file, another format or a cut one.
fn interpreter(elf: &[u8]) -> Option<&str> {
    const PT_INTERP: u64 = 3;
    let number = |at: usize, width: usize| -> Option<u64> {
        let bytes = elf.get(at..at.checked_add(width)?)?;
        Some(bytes.iter().rev().fold(0, |value, &byte| value << 8 | u64::from(byte)))
    };
    let position = |at: usize| usize::try_from(number(at, 8)?).ok();
    if elf.get(..6)? != b"\x7fELF\x02\x01" {
        return None;
    }
    let (table, entry_bytes, entries) = (position(32)?, number(54, 2)?, number(56, 2)?);
    // Both counts are 16 bits wide, so the walk is bounded by the format.
    (0..entries).find_map(|index| {
        let header = table.checked_add(usize::try_from(index * entry_bytes).ok()?)?;
        if number(header, 4)? != PT_INTERP {
            return None;
        }
        let (start, length) =
            (position(header.checked_add(8)?)?, position(header.checked_add(32)?)?);
        let name = elf.get(start..start.checked_add(length)?)?;
        std::str::from_utf8(name.strip_suffix(b"\0")?).ok()
    })
}

/// The sha256 of a file's bytes, by `sha256sum`.
pub(crate) fn sha256(path: &str) -> Result<String, String> {
    let out = Command::new("sha256sum")
        .arg(path)
        .output()
        .map_err(|e| format!("sha256sum {path}: {e}"))?;
    if !out.status.success() {
        return Err(format!("sha256sum {path}: {}", out.status));
    }
    sha256_digest(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| format!("sha256sum {path} printed no digest"))
}

/// The digest `sha256sum` prints first: 64 hex digits.
pub(crate) fn sha256_digest(printed: &str) -> Option<String> {
    let digest = printed.split_whitespace().next()?;
    let hex = digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit());
    hex.then(|| digest.to_string())
}

/// A release's file is a Linux one, and so are its tests.
#[cfg(all(test, target_os = "linux"))]
mod tests;

#[cfg(test)]
mod starts;

//! The files a harness starts as its nodes (ADR-0254 D5): a number that is
//! published is read on the file a user downloads.
//!
//! [`RunNodes::of`] reads a verb's flags once: whether the run binds, and
//! which files it measures. [`NodeFile`] has no other constructor than
//! [`NodeFile::of`], and [`crate::gaterun::launch_infinityd`] takes nothing
//! else, so no verb starts a node whose file was not judged, or is not named
//! in the report as another build than the release's.
//!
//! The `MANIFEST` guards against a mistake, not against a forger: who writes
//! both files can write what he likes.

use std::fs::File;
use std::io::{Read as _, Seek as _};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::cli::{Flags, default_infinityd_bin};
use crate::envcheck::{Probe, ProbeResult};

/// The release's recipe, as this harness was built beside it: its pins are the
/// ones a `MANIFEST` must hold.
const RECIPE: &str = include_str!("../../../Dockerfile");

/// What a report says of a file that `scripts/release-build.sh` did not write.
const NATIVE: &str = "native build, not the release's";

/// glibc's loader for `arch`, one of the two that ship: `where` of
/// `scripts/release-build.sh` holds the programs to them. A box with an
/// emulator starts the other architecture's file too, and its rate is no node's.
fn loader_of(arch: &str) -> &'static str {
    match arch {
        "aarch64" => "/lib/ld-linux-aarch64.so.1",
        _ => "/lib64/ld-linux-x86-64.so.2",
    }
}

/// A `MANIFEST` is one line a file and under 10 KB; a longer file beside a node
/// is something else, and is refused unread.
const MANIFEST_BYTES_MAX: u64 = 1 << 20;

/// The files of one run and whether it binds: a report takes its tier from
/// here, so a binding one names files that were judged.
pub(crate) struct RunNodes {
    pub reference_box: bool,
    pub candidate: NodeFile,
    pub baseline: Option<NodeFile>,
    /// What this process's environment moves in each node it starts.
    environment: Option<String>,
}

impl RunNodes {
    /// The verb's `--infinityd-bin` and `--baseline-bin`, judged and printed.
    pub(crate) fn of(flags: &Flags) -> Result<RunNodes, String> {
        RunNodes::of_env(flags, &variables())
    }

    fn of_env(flags: &Flags, variables: &[String]) -> Result<RunNodes, String> {
        let environment = outside(variables);
        if let Some(why) = environment.as_ref().filter(|_| flags.bool("reference-box")) {
            return Err(format!("--reference-box: {why} (ADR-0254 D5)"));
        }
        let candidate = match flags.get("attach-port") {
            Some(port) => NodeFile::attached(flags, port)?,
            None => NodeFile::of(flags, &flags.str_or("infinityd-bin", &default_infinityd_bin()))?,
        };
        let nodes = RunNodes {
            reference_box: flags.bool("reference-box"),
            candidate,
            baseline: flags
                .get("baseline-bin")
                .map(|path| NodeFile::of(flags, path))
                .transpose()?,
            environment,
        };
        println!("{}", nodes.lines());
        Ok(nodes)
    }

    /// A report head's tier, in the words of its verb, over [`Self::lines`]: one
    /// text, so none says that it binds and leaves out what it was read on.
    pub(crate) fn tier(&self, binding: &str, dev: &str) -> String {
        let tier = if self.reference_box { binding } else { dev };
        format!("tier: {tier}\n{}", self.lines())
    }

    /// The report head's line for each file, and for an environment that moves
    /// them.
    pub(crate) fn lines(&self) -> String {
        let mut lines = format!("node: {}", self.candidate.label());
        if let Some(baseline) = &self.baseline {
            lines.push_str(&format!("\nbaseline node: {}", baseline.label()));
        }
        if let Some(moved) = &self.environment {
            lines.push_str(&format!("\nnode environment: {moved}"));
        }
        lines
    }

    #[cfg(test)]
    pub(crate) fn for_test(reference_box: bool) -> RunNodes {
        let candidate = NodeFile::for_test("infinityd");
        RunNodes { reference_box, candidate, baseline: None, environment: None }
    }
}

/// The one thing a node is started from. It prints as its path.
#[derive(Debug)]
pub(crate) enum NodeFile {
    Release(ReleaseBinary),
    /// Any other build: its numbers are published nowhere.
    Native {
        path: String,
        why: String,
    },
    /// A node that something else started: which file it runs is not known, so
    /// it is called neither the release's nor another.
    Attached {
        node: String,
    },
}

impl NodeFile {
    /// The file at `path` for the run that `flags` describe. A verb that knows
    /// no `--reference-box` never binds, and its nodes are named all the same.
    pub(crate) fn of(flags: &Flags, path: &str) -> Result<NodeFile, String> {
        match ReleaseBinary::open(path) {
            Ok(release) => Ok(NodeFile::Release(release)),
            Err(why) if flags.bool("reference-box") => Err(format!(
                "--reference-box starts the release's infinityd alone (ADR-0254 D5): {why}; name \
                 one by --infinityd-bin or --baseline-bin <out>/infinityd, of \
                 scripts/release-build.sh [--source <checkout>] <out>"
            )),
            Err(why) => Ok(NodeFile::Native { path: path.to_owned(), why }),
        }
    }

    fn attached(flags: &Flags, port: &str) -> Result<NodeFile, String> {
        if flags.bool("reference-box") {
            return Err(format!(
                "--attach-port {port} with --reference-box: this run did not start that node, so \
                 no file is judged (ADR-0254 D5)"
            ));
        }
        Ok(NodeFile::Attached { node: format!("the node attached at port {port}") })
    }

    #[cfg(test)]
    pub(crate) fn for_test(path: &str) -> NodeFile {
        NodeFile::Native { path: path.into(), why: "a test".into() }
    }

    pub(crate) fn path(&self) -> &str {
        match self {
            NodeFile::Release(release) => &release.path,
            NodeFile::Native { path, .. } => path,
            NodeFile::Attached { node } => node,
        }
    }

    /// The path that a start takes, read again before each one: a campaign
    /// starts its node many times, and a build into the same directory
    /// meanwhile would put another file under the report's label. The sum is
    /// read a moment before the kernel opens the file, not by its handle.
    pub(crate) fn to_start(&self) -> Result<&str, String> {
        match self {
            NodeFile::Release(release) => release.unchanged(),
            NodeFile::Native { path, .. } => Ok(path),
            NodeFile::Attached { node } => Err(format!("{node} has no file to start")),
        }
    }

    /// What a report says of the file, on one line.
    pub(crate) fn label(&self) -> String {
        match self {
            NodeFile::Release(release) => release.label(),
            NodeFile::Native { why, .. } => format!("{NATIVE} ({why})"),
            NodeFile::Attached { node } => {
                format!("{node}, which this run did not start: its file is not judged")
            }
        }
    }

    /// The first line of its `--version`, or why there is none.
    pub(crate) fn version(&self) -> Result<String, String> {
        let said =
            Command::new(self.path()).arg("--version").output().map_err(|e| e.to_string())?;
        Ok(String::from_utf8_lossy(&said.stdout).lines().next().unwrap_or("").trim().to_owned())
    }
}

impl std::fmt::Display for NodeFile {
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
        if real.file_name().is_none_or(|name| name != "infinityd") {
            return Err(format!(
                "{path}: a release's node is named `infinityd`, beside its MANIFEST: give the one \
                 in the script's directory, or copy both under those names"
            ));
        }
        let mut file = File::open(&real).map_err(|e| format!("{path}: {e}"))?;
        let sha256 = sha256_of(&file, path)?;
        if sha256 != manifest.sha256 {
            return Err(format!(
                "{shown} says `{}  infinityd`; {path} wants `{sha256}  infinityd`",
                manifest.sha256
            ));
        }
        let mut bytes = Vec::new();
        file.rewind()
            .and_then(|()| file.read_to_end(&mut bytes))
            .map_err(|e| format!("{path}: {e}"))?;
        let (loader, wanted) =
            (interpreter(&bytes).unwrap_or("none"), loader_of(std::env::consts::ARCH));
        if loader != wanted {
            return Err(format!(
                "{path} asks for the loader `{loader}`; a release's for this box asks for `{wanted}`"
            ));
        }
        Ok(ReleaseBinary {
            path: path.to_owned(),
            commit: manifest.commit.to_owned(),
            sha256,
            libc: manifest.libc.to_owned(),
        })
    }

    fn unchanged(&self) -> Result<&str, String> {
        let now = sha256(&self.path)?;
        if now == self.sha256 {
            return Ok(&self.path);
        }
        Err(format!(
            "{} changed since this run judged it: its sha256 was {}, and is {now}; start the run \
             again on a directory that no build writes to",
            self.path, self.sha256
        ))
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

/// What the environment changes in a node that starts under it, by the names
/// that glibc and the server read there: the loader's, the allocator's, glibc's
/// settings, and the server's own choice of its ring. By their beginnings, so
/// that a name more needs no entry here.
fn outside(variables: &[String]) -> Option<String> {
    let moves = |name: &&String| {
        ["LD_", "MALLOC_", "GLIBC_TUNABLES", "INF_URING_"].iter().any(|of| name.starts_with(of))
    };
    let mut set: Vec<&str> = variables.iter().filter(moves).map(String::as_str).collect();
    set.sort_unstable();
    (!set.is_empty()).then(|| {
        format!(
            "{} set: it moves a number from outside the node's file; unset it, and start this \
             program itself (`cargo run` sets LD_LIBRARY_PATH)",
            set.join(", ")
        )
    })
}

/// The names that this process's environment holds.
fn variables() -> Vec<String> {
    std::env::vars_os().map(|(name, _)| name.to_string_lossy().into_owned()).collect()
}

/// `env-check --node <file>`: the judge of a script that starts its node
/// itself, by the same constructor.
pub(crate) struct ReleaseNode(Result<String, String>);

impl ReleaseNode {
    pub(crate) fn of(path: &str) -> ReleaseNode {
        ReleaseNode::of_env(path, &variables())
    }

    /// The file first: a refusal of the environment alone says that the file is
    /// the release's.
    fn of_env(path: &str, variables: &[String]) -> ReleaseNode {
        let label = ReleaseBinary::open(path).map(|release| release.label());
        ReleaseNode(label.and_then(|label| match outside(variables) {
            Some(moved) => Err(format!("{label}; but {moved}")),
            None => Ok(label),
        }))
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
    let file = File::open(path)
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

/// The sha256 of a file's bytes.
pub(crate) fn sha256(path: &str) -> Result<String, String> {
    let file = File::open(path).map_err(|e| format!("{path}: {e}"))?;
    sha256_of(&file, path)
}

/// The same of an open file, which is read to its end, by `sha256sum` from its
/// standard input: given a name with a backslash it prints another form.
fn sha256_of(file: &File, shown: &str) -> Result<String, String> {
    let input = file.try_clone().map_err(|e| format!("{shown}: {e}"))?;
    let out = Command::new("sha256sum")
        .stdin(Stdio::from(input))
        .output()
        .map_err(|e| format!("sha256sum of {shown}: {e}"))?;
    if !out.status.success() {
        return Err(format!("sha256sum of {shown}: {}", out.status));
    }
    sha256_digest(&String::from_utf8_lossy(&out.stdout))
        .ok_or_else(|| format!("sha256sum of {shown} printed no digest"))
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

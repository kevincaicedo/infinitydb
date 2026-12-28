//! The file a comparison starts as InfinityDB, and what its report says of it
//! (ADR-0254 D5): a published number is read on the file a user downloads.
//!
//! This tool shares no code with the system it compares (ADR-0025), so it asks
//! the harness's one judge of such a file, `inf-bench env-check --node`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// How the judge's word begins for a file that is the release's, whatever it
/// says of the environment after it.
const RELEASE: &str = "the release's file, ";

/// A judged file, or in a run that does not bind any other build, named so.
#[derive(Clone, Debug)]
pub struct Node {
    pub path: PathBuf,
    /// One line for the report.
    pub label: String,
    /// The sum by which the judge passed it; none of a file it did not pass.
    sha256: Option<String>,
}

impl Node {
    /// The node that this run starts from `path`. A binding run takes the
    /// release's file alone; `--unsafe-env` excuses the box, not the file.
    pub fn started(path: PathBuf, judges: &[PathBuf], reference_box: bool) -> Result<Node, String> {
        let judged = judge(&path, judges);
        Node::of(path, judged, reference_box)
    }

    fn of(
        path: PathBuf,
        judged: Result<String, String>,
        reference_box: bool,
    ) -> Result<Node, String> {
        let judged = judged.and_then(|label| {
            let sum = sha256(&path)?;
            // Two readers of one path: the file they read is one.
            if !label.contains(&sum) {
                return Err(format!("{} changed while it was judged", path.display()));
            }
            Ok((label, sum))
        });
        match judged {
            Ok((label, sum)) => Ok(Node { path, label, sha256: Some(sum) }),
            Err(why) if reference_box => Err(format!(
                "--reference-box starts the release's infinityd alone (ADR-0254 D5): {why}; name \
                 one by --infinityd-bin <out>/infinityd, of scripts/release-build.sh <out>"
            )),
            Err(why) => Ok(Node::other(path, &why)),
        }
    }

    /// A node of `--attach` or `--docker`: no file here says what it runs. A
    /// binding run has none, as `affinity::placement` takes host launches alone.
    pub fn elsewhere() -> Node {
        let label = "not judged: --attach and --docker start none from a file here".into();
        Node { path: PathBuf::from("infinityd"), label, sha256: None }
    }

    fn other(path: PathBuf, why: &str) -> Node {
        let label = if why.starts_with(RELEASE) {
            why.to_owned()
        } else {
            format!("native build, not the release's ({why})")
        };
        Node { path, label, sha256: None }
    }

    /// Whether the file is still the judged one, asked before each start: a
    /// campaign starts its node once a leg, and a build into the same directory
    /// meanwhile would put another file under the report's label.
    pub fn unchanged(&self) -> Result<(), String> {
        let Some(judged) = &self.sha256 else { return Ok(()) };
        let now = sha256(&self.path)?;
        if now == *judged {
            return Ok(());
        }
        Err(format!(
            "{} changed since this run judged it: its sha256 was {judged}, and is {now}; start the \
             run again on a directory that no build writes to",
            self.path.display()
        ))
    }
}

/// The file's sum by `sha256sum`, from its standard input: given a name with a
/// backslash it prints another form.
fn sha256(path: &Path) -> Result<String, String> {
    let shown = path.display();
    let file = std::fs::File::open(path).map_err(|e| format!("{shown}: {e}"))?;
    let said = Command::new("sha256sum").stdin(Stdio::from(file)).output();
    let said = said.map_err(|e| format!("sha256sum of {shown}: {e}"))?;
    let digest = String::from_utf8_lossy(&said.stdout);
    match digest.split_whitespace().next() {
        Some(sum) if said.status.success() && sum.len() == 64 => Ok(sum.to_owned()),
        _ => Err(format!("sha256sum of {shown} printed no digest")),
    }
}

fn judge(path: &Path, judges: &[PathBuf]) -> Result<String, String> {
    let judge = judges.iter().find(|judge| judge.exists());
    let judge = judge.ok_or("no `inf-bench` beside this program to judge the file")?;
    let shown = judge.display();
    let said = Command::new(judge).args(["env-check", "--node"]).arg(path).output();
    let said = said.map_err(|e| format!("`{shown} env-check --node` failed to run: {e}"))?;
    verdict(&String::from_utf8_lossy(&said.stdout))
        .unwrap_or_else(|| Err(format!("`{shown} env-check --node` says nothing of the file")))
}

/// The row that `env-check --node` prints of the file: its name, `PASS` or
/// `FAIL`, and the label or the reason.
fn verdict(table: &str) -> Option<Result<String, String>> {
    let row = table.lines().find_map(|line| line.trim().strip_prefix("release-node "))?.trim();
    let detail = |said: &str| said.trim().to_owned();
    match row.split_once(' ')? {
        ("PASS", label) => Some(Ok(detail(label))),
        ("FAIL", why) => Some(Err(detail(why))),
        _ => None,
    }
}

#[cfg(test)]
impl Node {
    /// A node judged when its file had the sum `sha256`.
    pub fn for_test(path: PathBuf, sha256: &str) -> Node {
        Node { path, label: "a test".into(), sha256: Some(sha256.into()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_judges_row_is_read_and_nothing_else_is_a_pass() {
        let table = |tag: &str| format!("  PROBE  RESULT\n  release-node         {tag}  by x\n");
        assert_eq!(verdict(&table("PASS")), Some(Ok("by x".into())));
        assert_eq!(verdict(&table("FAIL")), Some(Err("by x".into())));
        for other in [table("SKIP"), String::new(), "  git-dirty-tree  PASS  \n".into()] {
            assert_eq!(verdict(&other), None, "{other}");
        }
    }

    #[test]
    fn a_binding_run_refuses_what_a_dev_run_names() {
        let absent = || Node::started("infinityd".into(), &[], false).expect("named").label;
        assert!(absent().starts_with("native build, not the release's (no `inf-bench`"));
        let why = Node::started("infinityd".into(), &[], true).expect_err("refused");
        assert!(why.contains("the release's infinityd alone"), "{why}");
        assert!(why.contains("--infinityd-bin <out>/infinityd"), "{why}");
    }

    #[test]
    fn a_node_of_another_place_is_called_neither_the_releases_nor_another() {
        let label = Node::elsewhere().label;
        assert!(label.starts_with("not judged: --attach and --docker"), "{label}");
        Node::elsewhere().unchanged().expect("no file to read again");
    }

    /// The judge refuses an environment for a file that is the release's: the
    /// report repeats its word and calls the file no native build.
    #[test]
    fn a_releases_file_in_a_moved_environment_is_not_called_native() {
        let why = "the release's file, commit 4; but LD_PRELOAD set";
        assert_eq!(Node::other("infinityd".into(), why).label, why);
    }

    /// The judge and this tool each open the path: its label is taken for the
    /// file that both read, and for no other.
    #[test]
    fn a_label_of_another_file_is_not_taken() {
        let path = std::env::current_exe().expect("this test's file");
        let label = |sum: &str| Ok(format!("{RELEASE}commit 4, sha256 {sum}, linked with"));
        let own = sha256(&path).expect("a digest");
        let taken = Node::of(path.clone(), label(&own), true).expect("the file it read");
        assert_eq!(taken.sha256, Some(own));
        let why = Node::of(path, label(&"4".repeat(64)), true).expect_err("another");
        assert!(why.contains("changed while it was judged"), "{why}");
    }

    #[test]
    fn a_file_changed_after_it_was_judged_is_refused() {
        let root = std::env::temp_dir().join(format!("inf-compare-later-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("a directory");
        let path = root.join("infinityd");
        std::fs::write(&path, "one").expect("a file");
        let judged = sha256(&path).expect("a digest");
        let node = Node { path: path.clone(), label: judged.clone(), sha256: Some(judged.clone()) };
        node.unchanged().expect("as judged");
        std::fs::write(&path, "two").expect("a file");
        let why = node.unchanged().expect_err("another file");
        std::fs::remove_dir_all(&root).expect("removed");
        assert!(why.contains(&format!("was {judged}, and is ")), "{why}");
    }
}

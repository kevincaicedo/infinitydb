//! The file a comparison starts as InfinityDB, and what its report says of it
//! (ADR-0254 D5): a published number is read on the file a user downloads.
//!
//! This tool shares no code with the system it compares (ADR-0025), so it asks
//! the harness's one judge of such a file, `inf-bench env-check --node`.

use std::path::{Path, PathBuf};
use std::process::Command;

/// A judged file, or in a run that does not bind any other build, named so.
#[derive(Debug)]
pub struct Node {
    pub path: PathBuf,
    /// One line for the report.
    pub label: String,
}

impl Node {
    /// The node that this run starts from `path`. A binding run takes the
    /// release's file alone; `--unsafe-env` excuses the box, not the file.
    pub fn started(path: PathBuf, judges: &[PathBuf], reference_box: bool) -> Result<Node, String> {
        match judge(&path, judges) {
            Ok(label) => Ok(Node { path, label }),
            Err(why) if reference_box => Err(format!(
                "--reference-box starts the release's infinityd alone (ADR-0254 D5): {why}; name \
                 one by --infinityd-bin <out>/infinityd, of scripts/release-build.sh <out>"
            )),
            Err(why) => Ok(Node::native(path, &why)),
        }
    }

    /// A node of `--attach` or `--docker`: no file here says what it runs. A
    /// binding run has none, as `affinity::placement` takes host launches alone.
    pub fn elsewhere() -> Node {
        Node::native(
            PathBuf::from("infinityd"),
            "--attach and --docker start none from a file here",
        )
    }

    fn native(path: PathBuf, why: &str) -> Node {
        Node { path, label: format!("native build, not the release's ({why})") }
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
        assert!(Node::elsewhere().label.contains("--attach and --docker"));
    }
}

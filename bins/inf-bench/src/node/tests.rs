//! Every refusal of a release's file on a planted one, red by its own words,
//! and the same file passed. The file is a hand-made ELF of one header, so no
//! build is needed; the pins are those of the recipe.

use super::*;

/// A directory of this test's own, removed at its end.
struct Release(std::path::PathBuf);

impl Release {
    /// A `<out>` of the script, as far as the harness reads it.
    fn new(name: &str) -> Release {
        let root = std::env::temp_dir().join(format!("inf-node-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("a directory");
        let release = Release(root);
        release.write("infinityd", &elf(here()));
        release.seal();
        release
    }

    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.0.join(name), bytes).expect("a file");
    }

    fn path(&self) -> String {
        self.0.join("infinityd").to_str().expect("UTF-8").to_owned()
    }

    /// The `MANIFEST` the script would write of the files as they are.
    fn seal(&self) {
        let pins: String = pins_of(RECIPE).iter().map(|pin| format!("# pin {pin}\n")).collect();
        let sum = sha256(&self.path()).expect("a digest");
        let text = format!(
            "# InfinityDB v1 for x86_64 Linux. Check the files: sha256sum -c MANIFEST\n\
             # commit {COMMIT}\n# recipe {RECIPE_COMMIT}\n{pins}\
             # package libc6 2.43-2ubuntu2.9 of source glibc 2.43-2ubuntu2.9\n\
             # package libgcc-s1 16-1 of source gcc-16 16-1\n\
             {}  inf\n{sum}  infinityd\n",
            "0".repeat(64)
        );
        self.write("MANIFEST", text.as_bytes());
    }

    /// The `MANIFEST` with `from` written as `to`, which it must hold.
    fn plant(&self, from: &str, to: &str) {
        let path = self.0.join("MANIFEST");
        let text = std::fs::read_to_string(&path).expect("a MANIFEST");
        assert!(text.contains(from), "{from}");
        std::fs::write(path, text.replace(from, to)).expect("a MANIFEST");
    }

    fn refusal(&self) -> String {
        ReleaseBinary::open(&self.path()).expect_err("refused")
    }
}

impl Drop for Release {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The loader that a release's file asks for on this box.
fn here() -> &'static str {
    loader_of(std::env::consts::ARCH)
}

const COMMIT: &str = "49028edeb0000000000000000000000000000001";
const RECIPE_COMMIT: &str = "49028edeb0000000000000000000000000000002";

/// An ELF file of 64 bits, little-endian: its header, a `PT_LOAD` and a
/// `PT_INTERP` that names `loader`.
fn elf(loader: &str) -> Vec<u8> {
    let mut file = vec![0u8; 64 + 2 * 56];
    file[..6].copy_from_slice(b"\x7fELF\x02\x01");
    file[32..40].copy_from_slice(&64u64.to_le_bytes());
    file[54..56].copy_from_slice(&56u16.to_le_bytes());
    file[56..58].copy_from_slice(&2u16.to_le_bytes());
    file[64..68].copy_from_slice(&1u32.to_le_bytes());
    file[120..124].copy_from_slice(&3u32.to_le_bytes());
    file[128..136].copy_from_slice(&176u64.to_le_bytes());
    file[152..160].copy_from_slice(&(loader.len() as u64 + 1).to_le_bytes());
    file.extend_from_slice(loader.as_bytes());
    file.push(0);
    file
}

#[test]
fn a_release_is_named_by_its_commit_its_sum_and_both_libcs() {
    let release = Release::new("whole");
    let node = ReleaseBinary::open(&release.path()).expect("the release's file");
    let label = node.label();
    for said in [COMMIT, &node.sha256, "libc6 2.43-2ubuntu2.9", "run on "] {
        assert!(label.contains(said), "{said}: {label}");
    }
    assert!(!label.contains(NATIVE), "{label}");
}

#[test]
fn a_build_with_no_manifest_is_refused() {
    let release = Release::new("bare");
    std::fs::remove_file(release.0.join("MANIFEST")).expect("removed");
    let why = release.refusal();
    assert!(why.contains("MANIFEST: No such file"), "{why}");
    assert!(why.contains("scripts/release-build.sh <out> writes one"), "{why}");
}

#[test]
fn a_file_changed_by_one_byte_is_refused_by_both_sums() {
    let release = Release::new("byte");
    let listed = sha256(&release.path()).expect("a digest");
    let mut bytes = elf(here());
    bytes.push(b'x');
    release.write("infinityd", &bytes);
    let why = release.refusal();
    assert!(why.contains(&format!("says `{listed}  infinityd`")), "{why}");
    let read = sha256(&release.path()).expect("a digest");
    assert!(why.contains(&format!("wants `{read}  infinityd`")), "{why}");
}

#[test]
fn a_checkout_with_changes_is_refused_as_the_source_and_as_the_recipe() {
    for (key, sha) in [("commit", COMMIT), ("recipe", RECIPE_COMMIT)] {
        let release = Release::new(key);
        release.plant(&format!("# {key} {sha}"), &format!("# {key} {sha}-dirty"));
        let why = release.refusal();
        assert!(why.contains(&format!("`# {key} {sha}-dirty`: wants `# {key} <40")), "{why}");
    }
}

#[test]
fn other_pins_than_the_recipes_are_refused() {
    for pin in pins_of(RECIPE) {
        let release = Release::new("pins");
        release.plant(&format!("# pin {pin}\n"), "");
        let why = release.refusal();
        assert!(why.contains("the recipe's are `") && why.contains(&pin), "{why}");
        release.seal();
        release.plant(&pin, "another");
        assert!(release.refusal().contains("`another`"));
    }
}

/// A commit is forty hex digits and a digest sixty-four: no letter, none short.
#[test]
fn a_name_that_is_not_in_hexadecimal_is_refused() {
    let release = Release::new("letters");
    for name in ["g".repeat(40), COMMIT[..9].to_owned(), "4".repeat(41)] {
        release.plant(COMMIT, &name);
        let why = release.refusal();
        assert!(why.contains(&format!("`# commit {name}`: wants `# commit <40 hex digits>`")));
        release.seal();
    }
    assert_eq!(sha256_digest(&"4".repeat(64)), Some("4".repeat(64)));
    for printed in ["g".repeat(64), "4".repeat(63), "4".repeat(65)] {
        assert_eq!(sha256_digest(&printed), None, "{printed}");
    }
}

/// The recipe's three: a pin that moves its line's form would leave the list
/// short, and a `MANIFEST` without it would pass.
#[test]
fn the_recipe_has_two_images_and_a_date() {
    let pins = pins_of(RECIPE);
    assert_eq!(pins.len(), 3, "{pins:?}");
    assert!(pins[0].starts_with("rust:") && pins[0].contains("@sha256:"), "{pins:?}");
    assert!(pins[1].starts_with("ubuntu:") && pins[1].contains("@sha256:"), "{pins:?}");
    assert!(pins[2].starts_with("snapshot.ubuntu.com 20"), "{pins:?}");
}

#[test]
fn a_loader_that_is_not_glibcs_is_refused() {
    let release = Release::new("musl");
    let other = if here() == loader_of("aarch64") { "x86_64" } else { "aarch64" };
    for (file, said) in [
        (elf("/lib/ld-musl-x86_64.so.1"), "`/lib/ld-musl-x86_64.so.1`"),
        (elf(loader_of(other)), &format!("`{}`", loader_of(other))),
        (b"#!/bin/sh\n".to_vec(), "`none`"),
    ] {
        release.write("infinityd", &file);
        release.seal();
        let why = release.refusal();
        assert!(why.contains(&format!("the loader {said}")), "{why}");
    }
}

#[test]
fn each_architecture_that_ships_has_its_loader() {
    assert_eq!(loader_of("x86_64"), "/lib64/ld-linux-x86-64.so.2");
    assert_eq!(loader_of("aarch64"), "/lib/ld-linux-aarch64.so.1");
}

/// A build into the campaign's directory, while it runs: the next start is
/// refused by both sums, whether the file was written over or replaced, and
/// with a manifest of its own or not.
#[test]
fn a_file_changed_after_it_was_judged_is_not_started() {
    let release = Release::new("later");
    let run = run(&["--infinityd-bin", &release.path()]).expect("a dev run");
    let judged = sha256(&release.path()).expect("a digest");
    assert_eq!(run.candidate.to_start().expect("as judged"), run.candidate.path());
    let mut other = elf(here());
    other.push(b'x');
    release.write("next", &other);
    std::fs::rename(release.0.join("next"), release.path()).expect("replaced");
    release.seal();
    let now = sha256(&release.path()).expect("a digest");
    let why = run.candidate.to_start().expect_err("another file");
    assert!(why.contains(&format!("was {judged}, and is {now}")), "{why}");
    let spawned = crate::gaterun::launch_infinityd(&run.candidate, 1, &[]).err();
    assert_eq!(spawned, Some(why));
}

/// The commit's directory may be named by a link, and a name may hold a space
/// or a backslash, which `sha256sum <name>` escapes.
#[test]
fn a_release_is_read_under_any_name_of_its_directory() {
    let release = Release::new("a b\\c");
    let link = release.0.with_extension("link");
    std::os::unix::fs::symlink(&release.0, &link).expect("a link");
    let named = ReleaseBinary::open(link.join("infinityd").to_str().expect("UTF-8"));
    std::fs::remove_file(&link).expect("removed");
    assert_eq!(named.expect("the release's file").path, release.path());
}

/// A copy under a campaign's own name has the manifest's sum, so the refusal
/// speaks of the name.
#[test]
fn a_release_under_another_name_is_refused_by_its_name() {
    let release = Release::new("renamed");
    let path = release.0.join("tip.infinityd");
    std::fs::rename(release.path(), &path).expect("renamed");
    let why = ReleaseBinary::open(path.to_str().expect("UTF-8")).expect_err("refused");
    assert!(why.contains("a release's node is named `infinityd`, beside its MANIFEST"), "{why}");
}

#[test]
fn the_loader_is_read_from_a_whole_file_alone() {
    let whole = elf(here());
    assert_eq!(interpreter(&whole), Some(here()));
    assert!((0..whole.len()).all(|cut| interpreter(&whole[..cut]).is_none()));
    for (at, width) in [(32, 8), (54, 2), (56, 2), (128, 8), (152, 8)] {
        let mut wild = whole.clone();
        wild[at..at + width].fill(0xff);
        let _ = interpreter(&wild);
    }
    // Not ELF, 32 bits, big-endian; and a file whose second entry is a load too.
    for (at, byte) in [(0, 0), (4, 1), (5, 2), (120, 1)] {
        let mut other = whole.clone();
        other[at] = byte;
        assert_eq!(interpreter(&other), None, "byte {at}");
    }
}

#[test]
fn a_manifest_that_says_a_thing_twice_or_not_is_refused() {
    let release = Release::new("lines");
    release.plant("# recipe ", "# other ");
    assert!(release.refusal().contains("no line `# recipe …`"));
    release.seal();
    release
        .plant(&format!("# commit {COMMIT}\n"), &format!("# commit {COMMIT}\n# commit {COMMIT}\n"));
    assert!(release.refusal().contains("more than one line `# commit …`"));
    release.write("MANIFEST", &vec![b'#'; MANIFEST_BYTES_MAX as usize]);
    assert!(release.refusal().contains("no line `# commit …`"));
    release.write("MANIFEST", &vec![b'#'; MANIFEST_BYTES_MAX as usize + 1]);
    assert!(release.refusal().contains("over 1048576 bytes"));
}

#[test]
fn another_program_of_the_release_is_no_node() {
    let release = Release::new("inf");
    release.write("inf", &elf(here()));
    let path = release.0.join("inf");
    let why = ReleaseBinary::open(path.to_str().expect("UTF-8")).expect_err("refused");
    assert!(why.contains("a release's node is named `infinityd`"), "{why}");
}

fn names(set: &[&str]) -> Vec<String> {
    set.iter().map(|&name| name.to_owned()).collect()
}

/// glibc's names in its loader, and the server's three: each changes what the
/// file does, and none of them is in the file.
#[test]
fn what_moves_a_number_from_outside_the_file_is_named() {
    let harmless = ["PATH", "INF_GATERUN_STDERR_DIR", "OLD_LD_PRELOAD", "CARGO_HOME"];
    assert_eq!(outside(&names(&harmless)), None);
    for name in [
        "GLIBC_TUNABLES",
        "LD_PRELOAD",
        "LD_LIBRARY_PATH",
        "LD_AUDIT",
        "LD_BIND_NOW",
        "MALLOC_ARENA_MAX",
        "MALLOC_TOP_PAD_",
        "INF_URING_FORCE_DEGRADED",
        "INF_URING_NO_DEFER_TASKRUN",
        "INF_URING_SUBMIT_PER_OP",
    ] {
        let why = outside(&names(&["PATH", name])).expect("named");
        assert!(why.starts_with(&format!("{name} set")), "{why}");
    }
    let both = outside(&names(&["MALLOC_PERTURB_", "LD_PRELOAD"])).expect("named");
    assert!(both.starts_with("LD_PRELOAD, MALLOC_PERTURB_ set"), "{both}");
}

/// A run that does not bind takes such an environment, and its report's head
/// says so under the file's own line.
#[test]
fn a_report_names_an_environment_that_moves_its_node() {
    let release = Release::new("moved");
    let args = flags(&["--infinityd-bin", &release.path()]);
    let head = |set: &[&str]| RunNodes::of_env(&args, &names(set)).expect("a dev run").lines();
    assert!(!head(&["PATH"]).contains("environment"), "{}", head(&["PATH"]));
    let moved = head(&["INF_URING_FORCE_DEGRADED"]);
    let lines: Vec<&str> = moved.lines().collect();
    assert_eq!(lines.len(), 2, "{moved}");
    assert!(lines[0].starts_with("node: the release's file, commit "), "{moved}");
    assert!(lines[1].starts_with("node environment: INF_URING_FORCE_DEGRADED set"), "{moved}");
}

/// The tier's word and the file's are one text, which every report's head takes.
#[test]
fn a_report_binds_by_its_flag_alone_and_names_its_node() {
    let head = |reference_box| RunNodes::for_test(reference_box).tier("binds", "does not");
    assert_eq!(head(true), format!("tier: binds\nnode: {NATIVE} (a test)"));
    assert_eq!(head(false), format!("tier: does not\nnode: {NATIVE} (a test)"));
}

/// Which file an attached node runs is not known: it is not called a native
/// build, since a soak's is the release's.
#[test]
fn an_attached_node_is_called_neither_the_releases_nor_another() {
    let nodes = run(&["--attach-port", "7000"]).expect("a dev run");
    let said = nodes.lines();
    assert!(said.contains("port 7000, which this run did not start"), "{said}");
    assert!(!said.contains(NATIVE) && !said.contains("the release's file"), "{said}");
    assert!(nodes.candidate.to_start().is_err());
}

/// A script's check says the release's label, or the constructor's refusal.
#[test]
fn a_scripts_check_is_the_constructors_word() {
    let release = Release::new("script");
    let probe =
        |path: &str| crate::envcheck::ProbeOutcome::of(&ReleaseNode::of_env(path, &names(&[])));
    let passed = probe(&release.path());
    assert_eq!(passed.result, ProbeResult::Pass);
    assert!(passed.detail().contains(COMMIT), "{}", passed.detail());
    let moved = ReleaseNode::of_env(&release.path(), &names(&["LD_AUDIT"]));
    let moved = crate::envcheck::ProbeOutcome::of(&moved);
    assert!(matches!(moved.result, ProbeResult::Fail(_)), "{}", moved.detail());
    assert!(moved.detail().contains("; but LD_AUDIT set"), "{}", moved.detail());
    release.plant(COMMIT, "main");
    assert!(probe(&release.path()).detail().contains("`# commit main`"));
}

fn flags(args: &[&str]) -> Flags {
    let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
    let known = ["reference-box", "infinityd-bin", "baseline-bin", "attach-port"];
    Flags::parse(&args, &["reference-box"], &known).expect("flags")
}

fn run(args: &[&str]) -> Result<RunNodes, String> {
    RunNodes::of_env(&flags(args), &names(&[]))
}

/// The candidate and the baseline both: a binding run starts no other file,
/// and a dev run says that it did.
#[test]
fn a_binding_run_takes_the_releases_file_alone() {
    let (release, other) = (Release::new("binds"), Release::new("native"));
    std::fs::remove_file(other.0.join("MANIFEST")).expect("removed");
    let (file, native) = (release.path(), other.path());
    let bound = run(&["--reference-box", "--infinityd-bin", &file, "--baseline-bin", &file]);
    let lines = bound.expect("the release's files").lines();
    assert_eq!(lines.matches("the release's file, commit").count(), 2, "{lines}");
    for args in [
        ["--infinityd-bin", &native, "--baseline-bin", &file],
        ["--infinityd-bin", &file, "--baseline-bin", &native],
    ] {
        let named = run(&args).expect("a dev run").lines();
        assert_eq!(named.matches("node: native build, not the release's (").count(), 1, "{named}");
        let why = run(&[&["--reference-box"], &args[..]].concat()).err().expect("refused");
        assert!(why.starts_with("--reference-box starts the release's infinityd alone"), "{why}");
        assert!(why.contains(&format!("{}/MANIFEST: No such file", other.0.display())), "{why}");
    }
}

#[test]
fn a_binding_run_attaches_to_no_node() {
    let why = run(&["--reference-box", "--attach-port", "7000"]).err().expect("refused");
    assert!(why.starts_with("--attach-port 7000 with --reference-box"), "{why}");
}

#[test]
fn a_binding_run_refuses_an_environment_that_moves_the_file() {
    let release = Release::new("environment");
    let args = ["--infinityd-bin", &release.path(), "--reference-box"];
    let of = |args: &[&str]| RunNodes::of_env(&flags(args), &names(&["LD_PRELOAD"]));
    of(&args[..2]).expect("a dev run");
    let why = of(&args).err().expect("refused");
    assert!(why.starts_with("--reference-box: LD_PRELOAD set"), "{why}");
}

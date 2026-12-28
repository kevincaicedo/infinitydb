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
        release.write("infinityd", &elf(LOADERS[0]));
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
    let mut bytes = elf(LOADERS[0]);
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
    for (file, said) in [
        (elf("/lib/ld-musl-x86_64.so.1"), "`/lib/ld-musl-x86_64.so.1`"),
        (b"#!/bin/sh\n".to_vec(), "`none`"),
    ] {
        release.write("infinityd", &file);
        release.seal();
        let why = release.refusal();
        assert!(why.contains(&format!("the loader {said}")), "{why}");
    }
    release.write("infinityd", &elf(LOADERS[1]));
    release.seal();
    ReleaseBinary::open(&release.path()).expect("arm64's file");
}

#[test]
fn the_loader_is_read_from_a_whole_file_alone() {
    let whole = elf(LOADERS[0]);
    assert_eq!(interpreter(&whole), Some(LOADERS[0]));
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
    release.write("inf", &elf(LOADERS[0]));
    let path = release.0.join("inf");
    let why = ReleaseBinary::open(path.to_str().expect("UTF-8")).expect_err("refused");
    assert!(why.contains("inf wants `"), "{why}");
}

#[test]
fn what_moves_a_number_from_outside_the_file_is_named() {
    assert_eq!(untouched(|_| false), Ok(()));
    for name in ["GLIBC_TUNABLES", "LD_PRELOAD", "LD_LIBRARY_PATH"] {
        let why = untouched(|asked| asked == name).expect_err("refused");
        assert!(why.starts_with(&format!("{name} set")), "{why}");
    }
}

/// A script's check says the release's label, or the constructor's refusal.
#[test]
fn a_scripts_check_is_the_constructors_word() {
    let release = Release::new("script");
    let probe =
        |path: &str| crate::envcheck::ProbeOutcome::of(&ReleaseNode::of_env(path, |_| false));
    let passed = probe(&release.path());
    assert_eq!(passed.result, ProbeResult::Pass);
    assert!(passed.detail().contains(COMMIT), "{}", passed.detail());
    release.plant(COMMIT, "main");
    assert!(probe(&release.path()).detail().contains("`# commit main`"));
}

fn flags(args: &[&str]) -> Flags {
    let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
    let known = ["reference-box", "infinityd-bin", "baseline-bin", "attach-port"];
    Flags::parse(&args, &["reference-box"], &known).expect("flags")
}

fn run(args: &[&str]) -> Result<RunNodes, String> {
    RunNodes::of_env(&flags(args), |_| false)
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
    let named = run(&["--attach-port", "7000"]).expect("a dev run").lines();
    assert!(named.contains("this run did not start it"), "{named}");
    let why = run(&["--reference-box", "--attach-port", "7000"]).err().expect("refused");
    assert!(why.starts_with("--attach-port 7000 with --reference-box"), "{why}");
}

#[test]
fn a_binding_run_refuses_an_environment_that_moves_the_file() {
    let release = Release::new("environment");
    let args = ["--infinityd-bin", &release.path(), "--reference-box"];
    let of = |args: &[&str]| RunNodes::of_env(&flags(args), |name| name == "LD_PRELOAD");
    of(&args[..2]).expect("a dev run");
    let why = of(&args).err().expect("refused");
    assert!(why.starts_with("--reference-box: LD_PRELOAD set"), "{why}");
}

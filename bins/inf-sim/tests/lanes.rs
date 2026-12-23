#![allow(
    clippy::disallowed_methods,
    reason = "test: inspect source and CI files outside simulated cells (ADR-0144 D5)"
)]
//! F-L19-03 (review 2026-08-30): every scenario the `inf-sim` binary
//! accepts runs in an automated lane, and every planted-bug canary has a
//! driver. `inf_sim::SCENARIOS` is the registry; this test binds it to
//! the CLI dispatch (`src/main.rs`), to the smoke runner
//! (`scripts/sim-smoke.sh`), to the recipe and to the PR CI job that
//! invoke the runner, and binds the workspace's `check-cfg` canary list
//! to `scripts/sim-canaries.sh`. Ten scenarios once lived only inside a
//! `just` recipe no workflow ran, and three ran nowhere at all.

use std::collections::BTreeSet;

use inf_sim::{CloseLeg, ExtentWindowLeg};

fn read(rel: &str) -> String {
    let path = format!("{}/{rel}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// A scenario name: `m<digits>…-…` or `boot-storm`.
fn is_scenario_name(s: &str) -> bool {
    if s == "boot-storm" {
        return true;
    }
    let mut chars = s.chars();
    chars.next() == Some('m')
        && chars.next().is_some_and(|c| c.is_ascii_digit())
        && s.contains('-')
        && s.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Every `"…"` literal in `main.rs` that is a whole scenario name — the
/// dispatch arms (`"m0-smoke" =>`, `scenario_name == "m4-cold"`, the
/// `matches!` list). Messages and paths never match the shape whole.
fn dispatched_in_main() -> BTreeSet<String> {
    let src = read("src/main.rs");
    let mut names = BTreeSet::new();
    let mut rest = src.as_str();
    while let Some(open) = rest.find('"') {
        let after = &rest[open + 1..];
        let Some(close) = after.find('"') else { break };
        let literal = &after[..close];
        if is_scenario_name(literal) {
            names.insert(literal.to_string());
        }
        rest = &after[close + 1..];
    }
    names
}

/// The `--scenario` rows of the smoke runner (`rows=( "name flags…" )`).
fn smoke_rows() -> Vec<String> {
    let script = read("../../scripts/sim-smoke.sh");
    let body = script.split("rows=(").nth(1).expect("rows=( … ) in sim-smoke.sh");
    let body = body.split(')').next().expect("closing paren");
    body.lines()
        .map(str::trim)
        .filter(|l| l.starts_with('"'))
        .map(|l| l.trim_matches('"').split_whitespace().next().expect("name").to_string())
        .collect()
}

#[test]
fn the_registry_is_the_cli_dispatch() {
    let registry: BTreeSet<String> =
        inf_sim::SCENARIOS.iter().map(|row| row.name.to_string()).collect();
    let dispatched = dispatched_in_main();
    assert_eq!(
        registry,
        dispatched,
        "inf_sim::SCENARIOS and the `main.rs` dispatch disagree (registry-only: {:?}; \
         dispatch-only: {:?})",
        registry.difference(&dispatched).collect::<Vec<_>>(),
        dispatched.difference(&registry).collect::<Vec<_>>()
    );
    assert_eq!(registry.len(), inf_sim::SCENARIOS.len(), "a duplicate registry entry");
}

#[test]
fn every_scenario_has_a_smoke_row_and_every_row_names_a_scenario() {
    let rows = smoke_rows();
    let registry: BTreeSet<&str> = inf_sim::SCENARIOS.iter().map(|row| row.name).collect();
    let in_rows: BTreeSet<&str> = rows.iter().map(String::as_str).collect();
    let unrun: Vec<&&str> = registry.iter().filter(|s| !in_rows.contains(**s)).collect();
    assert!(unrun.is_empty(), "scenarios with no row in scripts/sim-smoke.sh: {unrun:?}");
    let unknown: Vec<&&str> = in_rows.iter().filter(|s| !registry.contains(**s)).collect();
    assert!(unknown.is_empty(), "sim-smoke.sh rows naming no scenario: {unknown:?}");
}

/// The `--close-leg` value of every `m0-capacity` row of the smoke runner.
fn capacity_smoke_legs() -> BTreeSet<String> {
    let script = read("../../scripts/sim-smoke.sh");
    let body = script.split("rows=(").nth(1).expect("rows=( … ) in sim-smoke.sh");
    let body = body.split(')').next().expect("closing paren");
    body.lines()
        .map(|line| line.trim().trim_matches('"'))
        .filter(|row| row.split_whitespace().next() == Some("m0-capacity"))
        .filter_map(|row| row.split("--close-leg ").nth(1))
        .map(|rest| rest.split_whitespace().next().expect("a leg name").to_string())
        .collect()
}

/// The legs that break the one-lane rule, each as `<leg>: <why>`: a leg on
/// a smoke row and in `pinned` or on neither, and a pinned leg no test of
/// `source` runs.
fn one_lane_breaks(rows: &BTreeSet<String>, pinned: &[CloseLeg], source: &str) -> Vec<String> {
    let mut breaks = Vec::new();
    for leg in CloseLeg::ALL {
        let row = rows.contains(leg.name());
        let red = pinned.contains(&leg);
        if row == red {
            breaks.push(format!("{}: smoke row {row}, pinned red {red}", leg.name()));
        }
        if red && !source.contains(&format!("pinned_red(CloseLeg::{leg:?});")) {
            breaks.push(format!("{}: pinned red with no test that runs it", leg.name()));
        }
    }
    breaks
}

/// Every `m0-capacity` leg runs in exactly one lane: a smoke row, or
/// `CloseLeg::PINNED_RED` with the ignored test that runs it, so a leg can
/// be born neither unrun nor twice. A pinned test fails whatever its leg
/// reads, so an ignore removed cannot move a leg into a third lane.
#[test]
fn every_capacity_leg_has_a_smoke_row_or_a_pinned_red() {
    let rows = capacity_smoke_legs();
    let source = read("src/harness/capacity.rs");
    let breaks = one_lane_breaks(&rows, CloseLeg::PINNED_RED, &source);
    assert!(breaks.is_empty(), "m0-capacity legs outside one lane: {breaks:?}");
    let known: BTreeSet<&str> = CloseLeg::ALL.iter().map(|leg| leg.name()).collect();
    let unknown: Vec<&String> = rows.iter().filter(|leg| !known.contains(leg.as_str())).collect();
    assert!(unknown.is_empty(), "sim-smoke.sh rows naming no m0-capacity leg: {unknown:?}");
}

/// Every `m4-extent-window` leg runs in exactly one lane: a smoke row, or
/// `ExtentWindowLeg::PINNED_RED`, whose test asserts that it reads red.
#[test]
fn every_extent_window_leg_has_a_smoke_row_or_a_pinned_red() {
    let script = read("../../scripts/sim-smoke.sh");
    for leg in ExtentWindowLeg::ALL {
        let row = format!("\n  \"m4-extent-window --window-leg {} ", leg.name());
        let (smoke, red) = (script.contains(&row), ExtentWindowLeg::PINNED_RED.contains(&leg));
        assert!(smoke != red, "{}: smoke row {smoke}, pinned red {red}", leg.name());
    }
}

/// The one-lane rule's plants, each against this tree's rows, table and
/// source with one leg pinned (the table's first, or the fan leg moved into
/// it while the table is empty): a pinned leg given a smoke row, a pinned
/// leg dropped from the table, and a pinned leg whose test is gone each
/// break it, and the pinned leg in its one lane does not.
#[test]
fn the_one_lane_rule_refuses_each_plant() {
    let leg = CloseLeg::PINNED_RED.first().copied().unwrap_or(CloseLeg::Fan);
    let mut pinned = CloseLeg::PINNED_RED.to_vec();
    if pinned.is_empty() {
        pinned.push(leg);
    }
    let mut rows = capacity_smoke_legs();
    rows.remove(leg.name());
    let call = format!("pinned_red(CloseLeg::{leg:?});");
    let mut source = read("src/harness/capacity.rs");
    if !source.contains(&call) {
        source.push_str(&call);
    }
    let broke =
        |breaks: Vec<String>| breaks.iter().any(|b| b.starts_with(&format!("{}: ", leg.name())));
    assert!(!broke(one_lane_breaks(&rows, &pinned, &source)), "the control: one lane");
    let mut both = rows.clone();
    both.insert(leg.name().to_string());
    assert!(broke(one_lane_breaks(&both, &pinned, &source)), "a leg in both lanes");
    let unpinned: Vec<CloseLeg> = pinned.iter().copied().filter(|other| *other != leg).collect();
    assert!(broke(one_lane_breaks(&rows, &unpinned, &source)), "a leg in neither lane");
    let untested = source.replace(&call, "");
    assert!(broke(one_lane_breaks(&rows, &pinned, &untested)), "a pinned leg untested");
}

#[test]
fn the_recipe_and_the_pr_job_run_the_smoke_script() {
    let justfile = read("../../justfile");
    let recipe = justfile.split("\nsim-smoke:\n").nth(1).expect("a sim-smoke recipe");
    let recipe = recipe.split("\n\n").next().expect("recipe body");
    assert!(
        recipe.contains("./scripts/sim-smoke.sh"),
        "`just sim-smoke` no longer runs scripts/sim-smoke.sh:\n{recipe}"
    );
    let ci = read("../../.github/workflows/infinity-ci.yml");
    assert!(ci.contains("\n  sim-smoke:\n"), "a sim-smoke job in infinity-ci.yml");
    let job_end = ci[ci.find("\n  sim-smoke:\n").expect("job")..]
        .find("\n  fuzz-smoke:")
        .expect("the next job");
    let job_text = &ci[ci.find("\n  sim-smoke:\n").expect("job")..][..job_end];
    assert!(
        job_text.contains("run: ./scripts/sim-smoke.sh"),
        "the CI sim-smoke job no longer runs scripts/sim-smoke.sh:\n{job_text}"
    );
}

/// Every `--cfg inf_canary_*` the workspace admits (`Cargo.toml`
/// `check-cfg`) is driven by `scripts/sim-canaries.sh` — a planted bug
/// nobody plants proves nothing (the F-L19-03 addendum found
/// `inf_canary_foreign_segment` compiled in and never run).
#[test]
fn every_canary_cfg_has_a_driver() {
    let cargo = read("../../Cargo.toml");
    let cfgs: Vec<&str> =
        check_cfg_names(&cargo).into_iter().filter(|s| s.starts_with("inf_canary_")).collect();
    assert!(!cfgs.is_empty(), "no inf_canary_* cfg in Cargo.toml's check-cfg list");
    let driver = read("../../scripts/sim-canaries.sh");
    for cfg in cfgs {
        assert!(
            driver.lines().any(|l| l.trim().starts_with(&format!("\"{cfg} "))),
            "{cfg} is admitted by check-cfg but scripts/sim-canaries.sh never plants it"
        );
    }
}

/// The names `Cargo.toml`'s `check-cfg` array admits: one `'cfg(<name>)',`
/// a line, the name lowercase letters, digits and `_`, from the line that
/// ends `check-cfg = [` to the `]` that closes it. Any other line inside is
/// refused, so a name never hides on a line that holds another.
fn check_cfg_names(cargo: &str) -> Vec<&str> {
    let mut lines = cargo.lines().skip_while(|l| !l.trim_end().ends_with("check-cfg = ["));
    assert!(lines.next().is_some(), "no line of Cargo.toml ends `check-cfg = [`");
    let mut names = Vec::new();
    for line in lines {
        let line = line.trim();
        if line.starts_with(']') {
            assert!(!names.is_empty(), "the check-cfg list is empty");
            return names;
        }
        let name = line
            .strip_prefix("'cfg(")
            .and_then(|rest| rest.strip_suffix(")',"))
            .filter(|name| {
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
            })
            .unwrap_or_else(|| panic!("a check-cfg line holds one name, `'cfg(<name>)',`: {line}"));
        names.push(name);
    }
    panic!("the check-cfg list has no closing `]`");
}

/// The first two adjacent names out of byte order, a repeat included.
fn first_out_of_order<'a>(names: &[&'a str]) -> Option<(&'a str, &'a str)> {
    names.windows(2).find(|pair| pair[0] >= pair[1]).map(|pair| (pair[0], pair[1]))
}

/// The `check-cfg` list is one name a line in byte order, so two changes
/// that each admit a cfg touch different lines and merge without a
/// conflict.
#[test]
fn the_check_cfg_list_is_one_name_a_line_in_order() {
    let cargo = read("../../Cargo.toml");
    let names = check_cfg_names(&cargo);
    if let Some((before, after)) = first_out_of_order(&names) {
        panic!("check-cfg lists {before} before {after}: each name goes in its byte-order place");
    }
}

/// The order check's plants: two names swapped, and one repeated.
#[test]
fn the_check_cfg_order_check_sees_a_swap_and_a_repeat() {
    let swapped = "x = { check-cfg = [\n    'cfg(inf_b)',\n    'cfg(inf_a)',\n] }\n";
    assert_eq!(first_out_of_order(&check_cfg_names(swapped)), Some(("inf_b", "inf_a")));
    let repeated = "x = { check-cfg = [\n    'cfg(inf_a)',\n    'cfg(inf_a)',\n] }\n";
    assert_eq!(first_out_of_order(&check_cfg_names(repeated)), Some(("inf_a", "inf_a")));
    let sorted = "x = { check-cfg = [\n    'cfg(inf_a)',\n    'cfg(inf_b)',\n] }\n";
    assert_eq!(check_cfg_names(sorted), ["inf_a", "inf_b"]);
    assert_eq!(first_out_of_order(&check_cfg_names(sorted)), None);
}

/// The reader's plant: two names on one line are refused, never read as
/// one name or as none.
#[test]
#[should_panic(expected = "a check-cfg line holds one name")]
fn two_check_cfg_names_on_one_line_are_refused() {
    check_cfg_names("x = { check-cfg = [\n    'cfg(inf_a)', 'cfg(inf_b)',\n] }\n");
}

/// Every package of ours that `Cargo.toml` builds optimized in the dev profile
/// carries the two tests of `tests/build_profile.rs`, which are red when the
/// build drops debug assertions or overflow checks.
#[test]
fn every_optimized_package_checks_its_build_profile() {
    let cargo = read("../../Cargo.toml");
    let mut ours = 0;
    for name in optimized_dev_packages(&cargo) {
        let Some(dir) = ["crates", "bins", "tests"].into_iter().find(|dir| {
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../{dir}/{name}/Cargo.toml"))
                .is_file()
        }) else {
            continue;
        };
        ours += 1;
        let root = read(&format!("../../{dir}/{name}/src/lib.rs"));
        assert!(
            includes_build_profile(&root),
            "{dir}/{name} has a [profile.dev.package.{name}] opt-level and its src/lib.rs does not \
             include tests/build_profile.rs under cfg(test)"
        );
    }
    assert!(ours > 0, "VACUOUS: no package of ours has an opt-level in [profile.dev.package.*]");
}

/// The packages the dev and test profiles' package tables name, however TOML
/// spells the header: with quotes, spaces, a comment behind it or a version. A
/// spelling that sets a package outside a table of its own is refused.
fn optimized_dev_packages(cargo: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut table = String::new();
    for line in cargo.lines() {
        let bare: String =
            line.chars().take_while(|&c| c != '#').filter(|c| !" \t\"'".contains(*c)).collect();
        if bare.starts_with('[') {
            table = bare;
            let name = ["[profile.dev.package.", "[profile.test.package."]
                .iter()
                .find_map(|head| table.strip_prefix(head));
            if let Some(name) = name {
                // A package id (`path+file:///…#name`) is cut at its `#` and holds a colon.
                let name = name.strip_suffix(']').filter(|name| !name.contains(':'));
                let name = name.unwrap_or_else(|| panic!("Cargo.toml: `{line}` names no package"));
                names.push(name.split('@').next().expect("one part").to_owned());
            }
        } else if ["[profile]", "[profile.dev.package]", "[profile.test.package]"]
            .contains(&table.as_str())
        {
            assert!(bare.is_empty(), "Cargo.toml: `{line}` sets a profile outside its own table");
        } else if ["[profile.dev]", "[profile.test]"].contains(&table.as_str()) {
            assert!(!bare.starts_with("package"), "Cargo.toml: `{line}` is no table of its own");
        } else if table.is_empty() {
            assert!(!bare.starts_with("profile"), "Cargo.toml: `{line}` is no table of its own");
        }
    }
    names
}

/// The three lines, together and in this order: the tests are compiled.
fn includes_build_profile(root: &str) -> bool {
    root.contains(
        "\n#[cfg(test)]\n#[path = \"../../../tests/build_profile.rs\"]\nmod build_profile;\n",
    )
}

#[test]
fn an_optimized_package_without_the_two_tests_is_seen() {
    let table = "[profile.dev.package.inf-a]\nopt-level = 1\n[profile.dev.package.\"*\"]\n";
    assert_eq!(optimized_dev_packages(table), ["inf-a", "*"]);
    for header in [
        "[profile.dev.package.\"inf-a\"]",
        "[profile.dev.package.'inf-a'] # why",
        "[ profile.dev.package.inf-a ]",
        "[profile.\"dev\".package.\"inf-a@0.1.0\"]",
        "[profile.test.package.inf-a]",
    ] {
        assert_eq!(optimized_dev_packages(header), ["inf-a"], "{header}");
    }
    for refused in [
        "[profile.dev.package]\ninf-a = { opt-level = 1 }\n",
        "[profile.dev]\npackage.inf-a.opt-level = 1\n",
        "[profile]\ndev.package.inf-a.opt-level = 1\n",
        "profile.dev.package.inf-a.opt-level = 1\n",
        "[profile.dev.package.\"path+file:///x#inf-a\"]\n",
    ] {
        assert!(std::panic::catch_unwind(|| optimized_dev_packages(refused)).is_err(), "{refused}");
    }
    let with =
        "\n#[cfg(test)]\n#[path = \"../../../tests/build_profile.rs\"]\nmod build_profile;\n";
    assert!(includes_build_profile(with));
    assert!(!includes_build_profile(&with.replace("#[cfg(test)]\n", "")));
    assert!(!includes_build_profile(&with.replace("mod build", "// mod build")));
}

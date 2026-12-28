use super::*;

const KIB: u64 = 1024;
const MIB: u64 = 1024 * KIB;
/// The program file's pages of a boot.
const FILE: u64 = 5 * MIB;
const NAMED: u64 = NAMED_RESERVES_BYTES_CELL * EMPTY_NODE_CELLS as u64;

fn gates() -> Vec<Gate> {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/milestones/m4-gates.toml");
    crate::gates::load(path).expect("m4 gates file parses")
}

/// Three boots of one arm that rest at `rest` and hold `added` after the load.
fn arm(rest: u64, added: u64) -> [Boot; BOOTS] {
    [Boot { rest: rest + FILE, rest_own: rest, loaded: rest + FILE + added }; 3]
}

/// A baseline of 74 MiB at rest that 110 MiB of a load are added to, and a
/// build that names all it rests over it but `unnamed`, and takes `more`.
fn leg(unnamed: u64, more: u64) -> Leg {
    let tip = arm(74 * MIB + NAMED + unnamed, 110 * MIB + more);
    Leg { shape: PLAIN, base: arm(74 * MIB, 110 * MIB), plant: tip[0], tip }
}

/// `boot` with `bytes` more of what `row` reads.
fn with(row: Row, boot: Boot, bytes: u64) -> Boot {
    match row {
        Row::Load | Row::LoadExpiry | Row::LoadM0 => Boot { loaded: boot.loaded + bytes, ..boot },
        Row::Rest => Boot { rest_own: boot.rest_own + bytes, ..boot },
    }
}

/// The row's own plant over `leg`'s build, whole.
fn plant(row: Row, leg: &Leg) -> Boot {
    with(row, leg.tip[0], row.plant_bytes() as u64)
}

fn value(row: Row, leg: &Leg) -> f64 {
    let checked = check(row, &gates(), leg, &plant(row, leg));
    checked.unwrap_or_else(|why| panic!("{row:?}: {why:?}")).value_pct
}

/// Each row reads its own bytes and no other's: what the load added over the
/// baseline after it, and at rest what is left once the named bytes are off.
#[test]
fn a_row_reads_its_own_bytes_over_its_own_whole() {
    let grown = leg(2 * MIB, 3 * MIB);
    let of_load = 3.0 / 189.0 * 100.0;
    for row in [Row::Load, Row::LoadExpiry, Row::LoadM0] {
        assert!((value(row, &grown) - of_load).abs() < 1e-9, "{row:?}");
    }
    assert!((value(Row::Rest, &grown) - 2.0 / 74.0 * 100.0).abs() < 1e-9);
    let named_alone = leg(0, 0);
    for row in Row::ALL {
        assert!(value(row, &named_alone).abs() < 1e-9, "{row:?}: named bytes are no loss");
    }
}

/// A cell that writes 4 MiB nobody names at boot is red at rest, and in no
/// row of a load: the reserve that the idle bill's slack would hide.
#[test]
fn an_unnamed_reserve_is_red_at_rest_alone() {
    let gates = gates();
    let gate = |row: Row| gates.iter().find(|gate| gate.source == row.key()).expect("its row");
    let hidden = leg(16 * MIB, 0);
    assert!(!gate(Row::Rest).passes(value(Row::Rest, &hidden)));
    assert!(gate(Row::Load).passes(value(Row::Load, &hidden)));
    assert!(gate(Row::Rest).passes(value(Row::Rest, &leg(3 * MIB, 0))));
}

/// The pages of the program file that a boot finds mapped are no byte of the
/// node's: the row at rest reads the same whatever their count.
#[test]
fn the_program_files_pages_move_no_row_at_rest() {
    let mut paged = leg(2 * MIB, 0);
    for boot in &mut paged.tip {
        boot.rest += MIB;
        boot.loaded += MIB;
    }
    for row in Row::ALL {
        assert_eq!(value(row, &paged), value(row, &leg(2 * MIB, 0)), "{row:?}");
    }
}

/// One reading of one arm past the control unsets the row, on either arm; at
/// the control it stands.
#[test]
fn a_control_past_its_span_unsets_the_row() {
    for row in Row::ALL {
        for of_tip in [false, true] {
            let mut noisy = leg(0, 0);
            let whole = row.whole(&noisy.base[0]);
            let moved = |pct: f64| (whole * pct / 100.0) as u64;
            for (past, stands) in [(moved(CONTROL_PCT) - KIB, true), (moved(0.6), false)] {
                let boots = if of_tip { &mut noisy.tip } else { &mut noisy.base };
                boots[2] = with(row, boots[1], past);
                let checked = check(row, &gates(), &noisy, &plant(row, &noisy));
                assert_eq!(checked.is_ok(), stands, "{row:?}, tip {of_tip}: {checked:?}");
                if !stands {
                    assert!(matches!(checked, Err(Refusal::Spread(_))), "{checked:?}");
                }
            }
        }
    }
}

/// A plant that did not rise by nine tenths of its bytes never engaged, though
/// the row be over its bar for another reason; one that reads under the sweep's
/// bar proves no red of it; and a row the file lacks has no bar to be over.
#[test]
fn a_plant_that_proves_nothing_unsets_the_row() {
    for row in Row::ALL {
        let over = leg(40 * MIB, 40 * MIB);
        let idle = over.tip[0];
        let read = check(row, &gates(), &over, &idle);
        assert!(matches!(read, Err(Refusal::Vacuous(_))), "{row:?} without its bytes: {read:?}");
        let read = check(row, &[], &over, &plant(row, &over));
        assert!(matches!(read, Err(Refusal::Vacuous(_))), "{row:?} without its gate: {read:?}");
        // A build under the baseline by the plant's bytes: the plant rises whole and reads 0 %.
        let mut lean = leg(0, 0);
        for boot in &mut lean.base {
            *boot = with(row, *boot, row.plant_bytes() as u64);
        }
        let read = check(row, &gates(), &lean, &plant(row, &lean));
        assert!(matches!(read, Err(Refusal::Vacuous(_))), "{row:?} under the bar: {read:?}");
    }
}

/// A plant is held to the row's own bar, and no other row's: a row whose bar
/// lets its plant pass cannot go red.
#[test]
fn a_plant_must_read_over_the_rows_own_bar() {
    for row in Row::ALL {
        let loosened = |own: bool| {
            let mut gates = gates();
            for gate in gates.iter_mut().filter(|gate| (gate.source == row.key()) == own) {
                gate.threshold = 1_000.0;
            }
            check(row, &gates, &leg(0, 0), &plant(row, &leg(0, 0)))
        };
        let (own, others) = (loosened(true), loosened(false));
        assert!(matches!(own, Err(Refusal::Vacuous(_))), "{row:?}: {own:?}");
        assert!(others.is_ok(), "{row:?}: {others:?}");
    }
}

/// A plant that reads 3 % is over the loads' own bar of 1 and still proves no
/// red at the 5 % by which the exit's sweep judges.
#[test]
fn a_plant_under_the_sweeps_bar_proves_nothing() {
    for row in Row::ALL {
        let bytes = row.plant_bytes() as u64;
        let read_pct = |whole: u64| (whole + bytes) * 3 / 103;
        let mut lean = leg(0, 0);
        for boot in &mut lean.base {
            *boot = with(row, *boot, bytes - read_pct(row.whole(boot) as u64));
        }
        let read = check(row, &gates(), &lean, &plant(row, &lean));
        let Err(Refusal::Vacuous(why)) = &read else { panic!("{row:?}: {read:?}") };
        assert!(why.starts_with("plant +3.00 %"), "{row:?}: {why}");
    }
}

/// Each row reads the leg of its own load, whatever their order, and its own
/// plant; the one at rest reads the first leg's and the plant at rest. A row
/// whose leg is missing is set by no other.
#[test]
fn each_row_reads_the_leg_of_its_own_load() {
    let more = |shape: Shape| match SHAPES.iter().position(|own| *own == shape) {
        Some(at) => (at as u64 + 1) * MIB / 2,
        None => panic!("{shape:?} has no leg"),
    };
    let own = |row: Row| Leg {
        shape: row.shape(),
        plant: plant(row, &leg(MIB, more(row.shape()))),
        ..leg(MIB, more(row.shape()))
    };
    let legs = [own(Row::LoadM0), own(Row::LoadExpiry), own(Row::Load)];
    let rest_plant = plant(Row::Rest, &leg(MIB, 0));
    let mut m = Measurements::owing(crate::gates::Reader::ALL);
    publish_all(&mut m, &gates(), &legs, &rest_plant);
    assert!(m.failures().is_empty(), "{:?}", m.failures());
    for (row, of) in [(Row::Load, 0.5), (Row::LoadExpiry, 1.0), (Row::LoadM0, 1.5)] {
        assert_eq!(m.measured(row.key()), Some(of / 189.0 * 100.0), "{row:?}");
    }
    assert_eq!(m.measured(Row::Rest.key()), Some(1.0 / 74.0 * 100.0));
    let mut short = Measurements::owing(crate::gates::Reader::ALL);
    publish_all(&mut short, &gates(), &legs[1..], &rest_plant);
    assert_eq!(short.measured(Row::LoadM0.key()), None);
}

/// What a run prints for a value, a loss of none, a spread and a dead plant.
#[test]
fn a_row_is_set_or_fails_the_run() {
    let mut m = Measurements::owing(crate::gates::Reader::ALL);
    publish(&mut m, Row::Load, Ok(Checked { value_pct: 0.4, detail: "d".into() }));
    publish(&mut m, Row::Rest, Ok(Checked { value_pct: -2.0, detail: "d".into() }));
    assert_eq!(m.measured(Row::Load.key()), Some(0.4));
    assert_eq!(m.measured(Row::Rest.key()), Some(0.0), "a gain is no figure to bank");
    assert!(m.failures().is_empty());
    let told: Vec<_> = m.notes.iter().filter(|note| note.ends_with(": d")).collect();
    assert_eq!(told.len(), 2, "each value beside its detail: {told:?}");
    publish(&mut m, Row::LoadExpiry, Err(Refusal::Vacuous("w".into())));
    publish(&mut m, Row::LoadExpiry, Err(Refusal::Spread("w".into())));
    assert_eq!(m.measured(Row::LoadExpiry.key()), None);
    assert_eq!(m.failures().len(), 2);
}

/// Another count of cells is the caller's scope, a note on every box; a host
/// that proves nothing is a note on a dev run and fails one that binds.
#[test]
fn a_host_that_proves_nothing_fails_a_binding_run() {
    let always = || NoVerdictReason::Withheld("[always]".into());
    let other = admit(8, Ok(Host::fixture()));
    assert!(matches!(other, Err(Withheld::Declared(_))), "{other:?}");
    assert_eq!(admit(EMPTY_NODE_CELLS, Ok(Host::fixture())), Ok(Host::fixture()));
    let huge = admit(EMPTY_NODE_CELLS, Err(always()));
    assert_eq!(huge, Err(Withheld::Unproven(always().to_string())));
    let failed = |why: Withheld, reference_box: bool| {
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        withhold(&mut m, why, reference_box);
        assert_eq!(m.failures().len() + m.notes.len(), 1, "it is told once");
        !m.failures().is_empty()
    };
    assert!(failed(Withheld::Unproven("w".into()), true));
    assert!(!failed(Withheld::Unproven("w".into()), false));
    assert!(!failed(Withheld::Declared("w".into()), true));
}

/// A host that proves nothing boots no node, and a leg that cannot boot one
/// leaves every row unset and fails the run.
#[test]
fn a_run_that_reads_nothing_sets_nothing() {
    let absent = &crate::node::NodeFile::for_test("/nonexistent/infinityd");
    let builds = Builds { base: absent, tip: absent, cells: EMPTY_NODE_CELLS, server_extra: &[] };
    let read = |host: Result<Host, NoVerdictReason>| {
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        run_on(&mut m, &gates(), &builds, true, host);
        assert!(Row::ALL.iter().all(|row| m.measured(row.key()).is_none()), "{:?}", m.failures());
        m
    };
    let refused = read(Err(NoVerdictReason::Withheld("[always]".into())));
    assert_eq!(refused.failures().len(), 1, "{:?}", refused.failures());
    assert!(refused.failures()[0].contains("[always]"), "before any boot");
    let booted_none = read(Ok(Host::fixture()));
    assert_eq!(booted_none.failures().len(), 1, "{:?}", booted_none.failures());
    assert!(booted_none.failures()[0].contains("rows unset"), "{:?}", booted_none.failures());
    let host = Host::fixture().to_string();
    assert!(booted_none.notes.iter().any(|note| note.contains(&host)), "the host is told");
}

#[test]
fn a_node_short_of_its_keys_is_refused() {
    assert_eq!(holds(b":1000000\r\n", 1_000_000), Ok(()));
    for other in [&b":999999\r\n"[..], b":10000000\r\n", b"-LOADING\r\n", b""] {
        assert!(holds(other, 1_000_000).is_err(), "{}", String::from_utf8_lossy(other));
    }
}

/// The legs send what the rows say: a million keys or milestone 0's ten, one
/// hour from their end where they have one.
#[test]
fn a_load_is_its_rows_and_no_key_ends_inside_a_leg() {
    let now = Duration::from_secs(1_798_400_000);
    let plain = load(VALUE_BYTES, Row::Load.shape(), now);
    assert_eq!((plain.conns, plain.pipeline, plain.key_size), (64, 16, 16));
    assert_eq!((plain.value_size, plain.fill, plain.pxat_ms), (64, Some(1_000_000), None));
    let m0 = load(VALUE_BYTES, Row::LoadM0.shape(), now);
    assert_eq!((m0.value_size, m0.fill, m0.pxat_ms), (64, Some(10_000_000), None));
    let planted = load(PLANT_VALUE_BYTES, Row::LoadExpiry.shape(), now);
    assert_eq!(planted.fill, Some(1_000_000));
    assert_eq!(planted.value_size, 96);
    assert_eq!(planted.pxat_ms, Some(1_798_403_600_000), "an hour off, and a leg takes seconds");
}

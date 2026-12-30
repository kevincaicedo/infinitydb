//! Figures measured by tooling a campaign cannot host, carried into its gate
//! rows by a flag. Each names its harness and artifact in `--campaign-note`:
//! a number without provenance is not evidence.
//!
//! [`Carriers`] is built before the first server starts, and only one built
//! can bind a row, so a flag that would void the report is refused before the
//! hours it would cost.

use crate::cli::Flags;
use crate::gaterun::Measurements;

/// How a flag writes its figure.
#[derive(Copy, Clone)]
pub enum Unit {
    Plain,
    /// Whole thousandths.
    Milli,
}

/// One flag, the measurement it binds and what measures it.
#[derive(Copy, Clone)]
pub struct Carrier {
    pub flag: &'static str,
    pub key: &'static str,
    pub unit: Unit,
    pub from: &'static str,
}

/// The carriers a command line gives, each parsed, with their provenance.
pub struct Carriers {
    carried: Vec<(Carrier, f64)>,
    note: Option<String>,
}

impl Carriers {
    /// Refuses a value that is no finite number, and any value without
    /// `--campaign-note`.
    pub fn parse(flags: &Flags, table: &[Carrier]) -> Result<Carriers, String> {
        let mut carried = Vec::new();
        for carrier in table {
            let Some(raw) = flags.get(carrier.flag) else { continue };
            let value = match carrier.unit {
                Unit::Plain => raw.parse::<f64>().ok().filter(|v| v.is_finite()),
                Unit::Milli => raw.parse::<u32>().ok().map(|milli| f64::from(milli) / 1_000.0),
            };
            let value = value.ok_or_else(|| {
                let want = match carrier.unit {
                    Unit::Plain => "a finite number",
                    Unit::Milli => "a whole number of thousandths",
                };
                format!("--{}: `{raw}` is not {want}", carrier.flag)
            })?;
            carried.push((*carrier, value));
        }
        let note = flags.get("campaign-note").map(str::to_owned);
        match carried.first() {
            Some((first, _)) if note.is_none() => Err(format!(
                "--{} without --campaign-note: quote the harness and artifact the figure came \
                 from (L10)",
                first.flag
            )),
            Some(_) | None => Ok(Carriers { carried, note }),
        }
    }

    /// Binds each figure to its row, over what the campaign's own rows set,
    /// and says where it came from.
    pub(crate) fn bind(&self, m: &mut Measurements) {
        for (carrier, value) in &self.carried {
            m.set(carrier.key, *value);
            m.note(format!(
                "external gate row `{}` = {value} supplied by --{} from {} (see the campaign \
                 note)",
                carrier.key, carrier.flag, carrier.from
            ));
        }
        if let Some(note) = &self.note {
            m.note(format!("campaign: {note}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TABLE: [Carrier; 2] = [
        Carrier { flag: "plain", key: "x:plain", unit: Unit::Plain, from: "a test" },
        Carrier { flag: "milli", key: "x:milli", unit: Unit::Milli, from: "a test" },
    ];

    fn flags(args: &[&str]) -> Flags {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let known = ["plain", "milli", "campaign-note", "artifacts-root", "infinityd-bin"];
        let known = [&known[..], &["unsafe-env", "write-amp-milli", "dst-violations"]].concat();
        Flags::parse(&args, &["unsafe-env"], &known).expect("flags")
    }

    #[test]
    fn a_figure_binds_over_the_rows_with_its_note() {
        let given = flags(&["--plain", "2.5", "--milli", "1500", "--campaign-note", "run 7"]);
        let carriers = Carriers::parse(&given, &TABLE).expect("carried");
        let mut m = Measurements::owing(crate::gates::Reader::ALL);
        m.set("x:milli", 9.0);
        carriers.bind(&mut m);
        assert_eq!((m.measured("x:plain"), m.measured("x:milli")), (Some(2.5), Some(1.5)));
        assert!(m.notes.iter().any(|n| n == "campaign: run 7"), "{:?}", m.notes);
        for said in ["`x:plain` = 2.5 supplied by --plain", "`x:milli` = 1.5 supplied by --milli"] {
            assert!(m.notes.iter().any(|n| n.contains(said)), "{said}: {:?}", m.notes);
        }
    }

    #[test]
    fn a_figure_with_no_note_or_no_number_is_refused() {
        let refused = |args: &[&str]| Carriers::parse(&flags(args), &TABLE).err();
        let why = refused(&["--milli", "1500"]).expect("no note");
        assert!(why.starts_with("--milli without --campaign-note"), "{why}");
        for (flag, raw) in [("--plain", "fast"), ("--plain", "NaN"), ("--milli", "1.5")] {
            let why = refused(&[flag, raw, "--campaign-note", "n"]).expect("no number");
            assert!(why.contains(&format!("{flag}: `{raw}` is not")), "{why}");
        }
        assert!(refused(&[]).is_none(), "nothing carried needs no note");
    }

    /// Both campaigns that take carriers refuse one without its note before
    /// any server starts and before the box is read: the binary does not
    /// exist, and the artifacts directory never does.
    #[test]
    fn a_campaign_refuses_a_carrier_before_its_first_server() {
        type Campaign = fn(&Flags) -> Result<(), String>;
        let campaigns: [(&str, Campaign); 2] = [
            ("write-amp-milli", crate::m4rows::cmd_gate_run_m4),
            ("dst-violations", crate::m2rows::cmd_gate_run_m2),
        ];
        for (flag, campaign) in campaigns {
            let root = std::env::temp_dir().join(format!("inf-{flag}-{}", std::process::id()));
            let root_arg = root.to_string_lossy();
            let carrier = format!("--{flag}");
            let bin = ["--infinityd-bin", "/nonexistent/infinityd", "--unsafe-env"];
            let args = [&[carrier.as_str(), "0", "--artifacts-root", &root_arg], &bin[..]].concat();
            let why = campaign(&flags(&args)).expect_err("no note");
            assert!(why.starts_with(&format!("--{flag} without --campaign-note")), "{why}");
            assert!(!root.exists(), "a refused campaign writes nothing");
        }
    }
}

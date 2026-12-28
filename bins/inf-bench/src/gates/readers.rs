//! Who reads a gate: the one command that sets the row's source, by the words a person types
//! (ADR-0132 A1). A gates file names it on each row; a run declares its own before its first row
//! and owes those rows alone.

/// One enumeration, its commands and its list, from one table: a reader cannot be added to one of
/// the three and left out of another.
macro_rules! readers {
    ($($variant:ident = $command:literal,)+) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Reader { $($variant,)+ }

        impl Reader {
            pub const ALL: &[Reader] = &[$(Reader::$variant,)+];

            pub const fn command(self) -> &'static str {
                match self { $(Reader::$variant => $command,)+ }
            }
        }
    };
}

readers! {
    M0 = "gate-run m0",
    M1 = "gate-run m1",
    M1EmptyNode = "gate-run m1 --only-empty-node",
    M1Zipfian = "gate-run m1 --with-zipfian",
    M2 = "gate-run m2",
    M2Always = "gate-run m2 --only-always",
    M2Everysec = "gate-run m2 --only-everysec",
    M4 = "gate-run m4",
    S27 = "gate-run m4.5 --only-s27",
    S29 = "gate-run m4.5 --only-s29",
    S35 = "gate-run m4.5 --only-s35",
    S36 = "gate-run m4.5 --only-s36",
    S37Ceiling = "gate-run m4.5 --only-s37",
    S37ColdReadQd = "gate-run m4.5 --only-s37 --s37-cold-read-qd",
    S37Shadow = "gate-run m4.5 --only-s37 --s37-shadow",
    S39b = "gate-run m4.5 --only-s39b",
    S39d = "gate-run m4.5 --only-s39d",
    S40 = "gate-run m4.5 --only-s40",
    S42 = "gate-run m4.5 --only-s42",
    IndexMemory = "gate-run m4.5 --index-memory",
    IndexWrites = "gate-run m4.5 --only-s17 --parts writes",
    IndexBackfill = "gate-run m4.5 --only-s17 --parts backfill",
    IndexQueries = "gate-run m4.5 --only-s17 --parts queries",
    IndexOneCell = "gate-run m4.5 --only-s17 --parts one-cell",
    IndexBoot = "gate-run m4.5 --only-s17 --parts boot",
    Ycsb = "ycsb",
    YcsbHotSet = "ycsb --hot-set-reference",
    MixedAudit = "mixed-audit",
    Compat = "just compat",
    ClientSmoke = "just client-smoke",
    CrashMatrix = "cargo test -p crash-matrix",
    DurableSweep = "just durable-sweep",
    DocSweep = "just doc-sweep",
    TierSweep = "inf-sim --scenario m4-recovery --sweep 10000",
    ImageGates = "scripts/image-gates.sh",
    FuzzNightly = "infinity-fuzz-nightly.yml",
    ShippedSpeed = "shipped_speed.sh",
    Sweep = "sweep.py",
    Replay = "replay.py",
    ColdBoot = "s17.py boot",
    SoakUnified = "soak-unified.sh",
    M3Wire = "bench-m3-wire.sh",
    M3Rss = "bench-m3-rss.sh",
    RecoveryBrackets = "recovery-brackets.sh",
    TierStorms = "cargo bench -p inf-store --bench demotion_storm --bench compaction_storm",
    Flamegraph = "perf record",
}

impl Reader {
    /// The reader a gates file names.
    ///
    /// # Errors
    /// A name that no reader has, with those that are.
    pub fn named(command: &str) -> Result<Reader, String> {
        Self::ALL.iter().copied().find(|reader| reader.command() == command).ok_or_else(|| {
            let known: Vec<&str> = Self::ALL.iter().map(|reader| reader.command()).collect();
            format!("no reader is named {command:?} (have: {})", known.join(", "))
        })
    }
}

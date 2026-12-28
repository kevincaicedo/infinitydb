//! The life a timed boot follows, and what that boot's barriers cost
//! (ADR-0243 D6): `boot_durable_ms`, from the barriers' arm to their return,
//! by the loop's clock.

use std::time::{Duration, Instant};

use crate::gaterun::{
    GRACEFUL_STOP_DEADLINE_S, max_field, scrape_cells, spawn_infinityd, sum_field,
};
use crate::load::{LoadSpec, run_checked as run_load};
use crate::node::NodeBinary;
use crate::resp::{connect, request};

/// The `everysec` load of a busy life, log bytes a second and cell: a tenth
/// or less of an NVMe device's write rate, so a second of it is what a kill
/// leaves unsynced and not what the device could not take.
const BUSY_BYTES_PER_CELL: u64 = 50 * 1000 * 1000;
/// Busy enough to rotate no 256 MiB segment, long enough for several rounds
/// of `everysec`.
const BUSY_FOR: Duration = Duration::from_secs(4);
const VALUE_BYTES: usize = 4096;
/// Two of `everysec`'s rounds: the last write's sync has returned.
const SETTLE: Duration = Duration::from_secs(2);

/// How the life before the timed boot ended.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(super) enum LifeBefore {
    /// There was none: a fresh directory.
    None,
    /// `SIGTERM` and exit 0: the control, whose segments the disk holds
    /// whole.
    Clean,
    /// `SIGKILL` over an idle log: its last frame's sync has no stamp.
    Idle,
    /// `SIGKILL` under an `everysec` load.
    Busy,
}

impl LifeBefore {
    pub(super) fn parse(text: &str) -> Result<LifeBefore, String> {
        match text {
            "none" => Ok(LifeBefore::None),
            "clean" => Ok(LifeBefore::Clean),
            "idle" => Ok(LifeBefore::Idle),
            "busy" => Ok(LifeBefore::Busy),
            other => Err(format!("--life-before is none|clean|idle|busy, got {other}")),
        }
    }

    /// Whether a kill ended it, so that the boot has segments to sync.
    fn killed(self) -> bool {
        matches!(self, LifeBefore::Idle | LifeBefore::Busy)
    }

    /// Lives it on the directory `extra` names, and ends it.
    pub(super) fn live(self, bin: &NodeBinary, cells: u16, extra: &[&str]) -> Result<(), String> {
        if self == LifeBefore::None {
            return Ok(());
        }
        let server = spawn_infinityd(bin, cells, extra)?;
        let mut control = connect("127.0.0.1", server.port)?;
        let create: [&[u8]; 7] =
            [b"INF.NS", b"CREATE", b"boots", b"MODE", b"durable", b"FSYNC", b"everysec"];
        let reply = request(&mut control, &create)?;
        if reply.starts_with(b"-") {
            return Err(format!("the life before: {}", String::from_utf8_lossy(&reply)));
        }
        let ops = u64::from(cells) * BUSY_BYTES_PER_CELL / VALUE_BYTES as u64;
        let spec = LoadSpec {
            port: server.port,
            conns: 32,
            key_prefix: "b:".into(),
            keys: 20_000,
            value_size: VALUE_BYTES,
            setup: vec![vec![b"INF.NS".to_vec(), b"USE".to_vec(), b"boots".to_vec()]],
            get_weight: 0,
            ..LoadSpec::default()
        };
        if self == LifeBefore::Busy {
            let busy = LoadSpec { duration: BUSY_FOR, target_ops_per_sec: Some(ops), ..spec };
            std::thread::scope(|scope| {
                let load = scope.spawn(move || run_load(&busy));
                // Killed inside the load: its report is an error by then, and
                // says nothing.
                #[allow(clippy::disallowed_methods)] // bench orchestration, not cell code
                std::thread::sleep(BUSY_FOR - Duration::from_secs(1));
                drop(server);
                let _ = load.join();
            });
            return Ok(());
        }
        run_load(&LoadSpec { fill: Some(20_000), ..spec })?;
        #[allow(clippy::disallowed_methods)] // bench orchestration, not cell code
        std::thread::sleep(SETTLE);
        if self == LifeBefore::Clean {
            let deadline = Duration::from_secs(GRACEFUL_STOP_DEADLINE_S);
            server.stop_graceful(deadline).map_err(|err| format!("the life before: {err}"))?;
        }
        Ok(())
    }
}

/// The timed boots' barriers.
#[derive(Default)]
pub(super) struct Barriers {
    /// Each boot's greatest over its cells, milliseconds.
    ms: Vec<u64>,
    /// The fewest segments a boot synced again.
    fewest: Option<u64>,
}

impl Barriers {
    /// Waits for `boot_durable:1` of a node that serves, and reads the two.
    pub(super) fn read(&mut self, port: u16, cells: u16, deadline: Instant) -> Result<(), String> {
        loop {
            let infos = scrape_cells(port, cells)?;
            if sum_field(&infos, "boot_durable") == u64::from(cells) {
                self.ms.push(max_field(&infos, "boot_durable_ms"));
                let segments = max_field(&infos, "boot_run_segments");
                self.fewest = Some(self.fewest.map_or(segments, |fewest| fewest.min(segments)));
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("boot_durable:0 past the ready bound".into());
            }
            #[allow(clippy::disallowed_methods)] // bench orchestration, not cell code
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Red where a kill left no segment to sync: the leg measured nothing.
    pub(super) fn verdict(&self, before: LifeBefore) -> Result<(), String> {
        if before.killed() && self.fewest.unwrap_or(0) == 0 {
            return Err(format!("VACUOUS: after {before:?}, a boot with boot_run_segments:0"));
        }
        Ok(())
    }

    /// The report's rows.
    pub(super) fn rows(&mut self) -> String {
        self.ms.sort_unstable();
        let at = |i: usize| self.ms.get(i).copied().unwrap_or(0);
        format!(
            "| boot_durable_ms median | {} ms |\n| boot_durable_ms max | {} ms |\n\
             | boot_run_segments, fewest of a boot | {} |\n",
            at(self.ms.len() / 2),
            at(self.ms.len().saturating_sub(1)),
            self.fewest.unwrap_or(0),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_kill_leg_with_nothing_synced_is_red() {
        let none = Barriers::default();
        let empty = Barriers { ms: vec![1, 1], fewest: Some(0) };
        let one = Barriers { ms: vec![1, 9], fewest: Some(1) };
        for before in [LifeBefore::Idle, LifeBefore::Busy] {
            assert!(none.verdict(before).is_err(), "{before:?}");
            assert!(empty.verdict(before).is_err(), "{before:?}");
            assert!(one.verdict(before).is_ok(), "{before:?}");
        }
        for before in [LifeBefore::None, LifeBefore::Clean] {
            assert!(empty.verdict(before).is_ok(), "{before:?}");
        }
    }

    #[test]
    fn the_median_and_the_greatest_are_reported() {
        let mut boots = Barriers { ms: vec![9, 1, 3], fewest: Some(2) };
        let rows = boots.rows();
        assert!(rows.contains("median | 3 ms"), "{rows}");
        assert!(rows.contains("max | 9 ms"), "{rows}");
        assert!(rows.contains("fewest of a boot | 2"), "{rows}");
    }
}

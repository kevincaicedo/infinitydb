//! A sync of the boot's run that fails stops the node (ADR-0243 D2): nothing
//! was acknowledged over the segment and no extent moved, and the next boot
//! opens. The stop ends the process, so the run is a child's, and this process
//! runs the same seed again to the step before the one that stopped.

use std::process::Command;

use inf_log::fs::sim::DeviceFault;

use super::unlinks::a_blob_deleted_in_the_cache;
use super::*;

const IO_MODE: &str = "INF_BOOT_ORDER_IO_MODE";

/// The killed life's disk with one `EIO` armed on the run's segment, and the
/// next life begun. The rig and the extent the replayed `DEL` killed.
fn armed(io_mode: SegmentIoMode) -> (Rig, PathBuf) {
    let (mut rig, extent, deleted) = a_blob_deleted_in_the_cache(io_mode);
    let path = Path::new(DATA_DIR).join("shard-0/log").join(segment_file_name(deleted));
    rig.disk.inject(&path, DeviceFault::SyncEio, 1).expect("the segment's name");
    rig.begin();
    (rig, extent)
}

/// One step of the life under test, its `always` write sent once it is ready.
fn drive(rig: &mut Rig) {
    rig.step();
    let life = rig.life.as_ref().expect("a live node");
    if life.conns.is_empty() && life.node.ready() {
        rig.connect();
        rig.write(NEW);
    }
}

/// The child's run: it prints each step's number ahead of it and never
/// returns, for the failed sync ends the process inside one of them.
#[test]
#[ignore = "child body of a_failed_sync_of_the_run_stops_the_node"]
fn the_run_that_stops() {
    let direct = std::env::var(IO_MODE).as_deref() == Ok("direct");
    let (mut rig, _) = armed(if direct { SegmentIoMode::Direct } else { SegmentIoMode::Buffered });
    for _ in 0..STEPS_MAX {
        println!("step:{}", rig.steps + 1);
        drive(&mut rig);
    }
    panic!("the node ran on over a failed sync");
}

#[test]
fn a_failed_sync_of_the_run_stops_the_node() {
    for (io_mode, name) in
        [(SegmentIoMode::Buffered, "buffered"), (SegmentIoMode::Direct, "direct")]
    {
        let child = Command::new(std::env::current_exe().expect("this test binary"))
            .args(["--exact", "boot_order::failed_sync::the_run_that_stops"])
            .args(["--ignored", "--nocapture"])
            .env(IO_MODE, name)
            .output()
            .expect("the child runs");
        let (out, err) =
            (String::from_utf8_lossy(&child.stdout), String::from_utf8_lossy(&child.stderr));
        let stop = child.status.code();
        assert_eq!(stop, Some(inf_server::EXIT_DURABLE_FAILSTOP), "{name}: {out}{err}");
        assert!(err.contains("fail-stop"), "{name}: the stop names itself: {err}");
        let mut steps = out.lines().filter_map(|line| line.strip_prefix("step:"));
        let stopped: u32 = steps.next_back().expect("a step").parse().expect("a number");

        let (mut rig, extent) = armed(io_mode);
        while rig.steps + 1 < stopped {
            drive(&mut rig);
        }
        assert!(rig.record.owed.iter().all(|entry| *entry != NEW), "{name}: acknowledged");
        assert!(rig.disk.names_where(|_| true).contains(&extent), "{name}: an extent moved");
        assert_eq!(rig.disk.clear_faults(), 1, "VACUOUS: the sync failed ahead of the stop");
        rig.life = None;
        rig.boot();
        rig.connect();
        rig.write(FILL);
        rig.settle();
        rig.until("the extent unlinked", |rig| !rig.disk.names_where(|_| true).contains(&extent));
    }
}

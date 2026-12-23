#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
#![allow(
    clippy::disallowed_methods,
    reason = "test target: harness deadlines and stamps, not cell code"
)]
//! M4.5-S42 (ADR-0091 D4): the device-model lifecycle at the binary
//! level — `infinityd --device-probe auto` on a fresh data directory
//! probes, writes a schema-4 `io-properties.toml`, boots, and says so in
//! `INFO persistence`; the second boot reads the file; `off` on an
//! absent file boots the dev tier; a file carrying a foreign identity
//! refuses under `off` and re-probes (leaving `.stale`) under `auto`.
//!
//! Linux only (the direct class); the data directories live under the
//! workspace `target/` (a real filesystem — `/tmp` may be a quota-bound
//! tmpfs on the dev box, and a tmpfs probe would only ever measure the
//! refused-direct-class branch). Each `auto` boot pays the probe
//! (≈ 10 rows × 1 s + a 256 MiB pre-write), so the test runs three of
//! them and no more.
#![cfg(target_os = "linux")]

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;

use node::{Node, NodeBinary};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

/// A number no other call of this process gets, for the names of its files.
fn unique() -> u32 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

fn data_root() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../target/e2e-device-probe")
        .join(format!("{}-{}", std::process::id(), unique()));
    std::fs::create_dir_all(&root).expect("data root");
    root
}

struct Server {
    /// Held for its drop, which ends the node.
    _node: Node,
    port: u16,
}

/// Spawn `infinityd` and wait for the port (the probe makes the first
/// boot slow — a generous deadline) or for the process to exit; returns
/// the exit status and stderr on a refusal.
fn spawn(dir: &Path, extra: &[&str]) -> Result<Server, (i32, String)> {
    let stderr = dir.join(format!("stderr-{}", unique()));
    let mut child = NodeBinary::built()
        .command()
        .on_free_port()
        .args(["--cells", "1", "--data-dir"])
        .arg(dir)
        .args(["--probe-seconds", "1"])
        .args(extra)
        .stdout(Stdio::null())
        .stderr(Stdio::from(std::fs::File::create(&stderr).expect("stderr file")))
        .spawn()
        .expect("spawn infinityd");
    let port = child.port();
    let deadline = hang::Deadline::hang("the node's boot");
    loop {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return Ok(Server { _node: child, port });
        }
        if let Some(status) = child.try_wait().expect("try_wait") {
            let text = std::fs::read_to_string(&stderr).unwrap_or_default();
            return Err((status.code().unwrap_or(-1), text));
        }
        deadline.check(|| "infinityd never came up".to_owned());
        #[allow(clippy::disallowed_methods)] // test harness, not cell code
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn info_persistence(port: u16) -> String {
    let mut conn = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    conn.set_read_timeout(Some(hang::HANG)).expect("timeout");
    conn.write_all(b"*2\r\n$4\r\nINFO\r\n$11\r\npersistence\r\n").expect("write");
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let deadline = hang::Deadline::hang("one INFO reply");
    loop {
        match conn.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.extend_from_slice(&chunk[..n]);
                // A bulk string: `$len\r\n…\r\n` — done once the payload is in.
                if let Some(end) = buf.iter().position(|&b| b == b'\n')
                    && let Ok(len) = String::from_utf8_lossy(&buf[1..end - 1]).parse::<usize>()
                    && buf.len() >= end + 1 + len + 2
                {
                    break;
                }
            }
            Err(_) => break,
        }
        deadline.check(|| format!("{} bytes read", buf.len()));
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// `INFO persistence` once `key` reads `expected` (the durable stats
/// reach `NodeInfo` on the MAINTAIN slice — an INFO sent in the accept's
/// own iteration can precede the first publish); a red names the last
/// reading.
fn info_when(port: u16, key: &str, expected: &str) -> String {
    let deadline = hang::Deadline::hang("INFO persistence's first publish");
    loop {
        let info = info_persistence(port);
        if field(&info, key) == expected {
            return info;
        }
        deadline.check(|| format!("{key} is {}, not {expected}", field(&info, key)));
        #[allow(clippy::disallowed_methods)] // test harness, not cell code
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn field<'a>(info: &'a str, key: &str) -> &'a str {
    info.lines()
        .find_map(|line| line.strip_prefix(key).and_then(|rest| rest.strip_prefix(':')))
        .unwrap_or_else(|| panic!("{key} missing from INFO persistence:\n{info}"))
        .trim()
}

/// The lifecycle, end to end, on one data directory.
// nextest-long: 48 s
#[test]
fn a_fresh_data_directory_is_probed_once_and_the_model_is_identity_bound() {
    let dir = data_root();

    // 1. `off` on an absent file: the dev tier, byte-for-byte the
    //    pre-S42 boot — no file is written.
    {
        let server = spawn(&dir, &["--device-probe", "off"]).expect("off boots");
        let info = info_when(server.port, "io_properties_source", "absent");
        assert_eq!(field(&info, "io_properties_source"), "absent");
        assert_eq!(field(&info, "io_properties_schema"), "1");
        assert_eq!(field(&info, "io_properties_identity"), "unverifiable");
        assert_eq!(field(&info, "barrier_class"), "flush");
        assert_eq!(field(&info, "io_budget_model"), "absent");
        // The FLUSH class carries the ADR-0092 group hold by default
        // since campaign K (2026-08-26): 250 µs unless `--flush-group-
        // window-us 0` — the one line of the `off` tier that is not the
        // pre-S42 boot byte-for-byte.
        // nextest-clock: a configured value, no time the test measured
        assert_eq!(field(&info, "flush_group_window_us"), "250");
        assert!(!dir.join("io-properties.toml").exists(), "off never writes the file");
    }

    // 2. `auto` (the default) on the same directory: the probe runs
    //    once, before the cell, and the boot reports it.
    {
        let server = spawn(&dir, &[]).expect("auto boots");
        let info = info_when(server.port, "io_properties_source", "probed-at-boot");
        assert_eq!(field(&info, "io_properties_source"), "probed-at-boot");
        assert_eq!(field(&info, "io_properties_schema"), "4");
        assert_eq!(field(&info, "io_properties_identity"), "verified");
        let text = std::fs::read_to_string(dir.join("io-properties.toml")).expect("written");
        assert!(text.contains("probe_schema = 4\n"), "{text}");
        assert!(text.contains("read_bytes_per_s_256k_qd1 = "), "{text}");
        assert!(text.contains("fs_type = \""), "{text}");
        assert!(text.contains("fua_p50_us_512 = "), "{text}");
        // The configured class is the probe's own verdict. INFO's
        // `barrier_class` names the *active segment's* class, and a fresh
        // cell's segment 0 stays FLUSH-class until a pre-zeroed segment
        // exists (ADR-0086 D4; zero-fill waits for an `always` namespace,
        // ADR-0088 D5) — so the configured class's witness is the
        // class-derived K (ADR-0087: FUA → 3, FLUSH → 1) and the model.
        let verdict = text
            .lines()
            .find_map(|l| l.strip_prefix("barrier_class = "))
            .expect("class line")
            .trim_matches('"')
            .to_owned();
        if text.contains("fua_unsupported") {
            // The refused-direct-class branch (tmpfs and friends): flush,
            // the reason on the record, no device to budget.
            assert_eq!(verdict, "flush");
            assert_eq!(field(&info, "frames_in_flight"), "1");
        } else {
            assert_eq!(field(&info, "io_budget_model"), "probed");
            let expected_k = if verdict == "fua" { "3" } else { "1" };
            assert_eq!(field(&info, "frames_in_flight"), expected_k, "class {verdict}");
        }
    }

    // 3. The second boot reads the file — no probe. The file's bytes are
    //    the witness: a probe rewrites it whole, its `probed_at_unix_s`
    //    stamp included (`inf_probe`'s free `render` writes the stamp),
    //    and the probe runs before the cell listens, so the bytes are read
    //    once the boot is up. A boot's duration is none: it reads a device
    //    the test processes beside it share (ADR-0200 D7).
    {
        let model = dir.join("io-properties.toml");
        let probed = std::fs::read(&model).expect("the probed model");
        let server = spawn(&dir, &[]).expect("second boot");
        let after = std::fs::read(&model).expect("the model after the boot");
        assert!(after == probed, "the second boot must not probe: io-properties.toml changed");
        let info = info_when(server.port, "io_properties_source", "file");
        assert_eq!(field(&info, "io_properties_source"), "file");
        assert_eq!(field(&info, "io_properties_identity"), "verified");
    }

    // 4. A model that describes another device (a foreign uuid): `off`
    //    refuses with the reason; `auto` renames it `.stale` and probes.
    //    The foreign file also carries a logical block the frame rule
    //    refuses (8 KiB > FRAME_ALIGN) — the identity decides first
    //    (review of 2026-08-26): `off` names the device, not the block,
    //    and `auto` re-probes instead of refusing on the stale block.
    let path = dir.join("io-properties.toml");
    let original = std::fs::read_to_string(&path).expect("file");
    let rewrite = |uuid: &str, device: &str, block: &str| -> String {
        original
            .lines()
            .map(|line| {
                if line.starts_with("fs_uuid = ") {
                    format!("fs_uuid = \"{uuid}\"")
                } else if line.starts_with("device_path = ") {
                    format!("device_path = \"{device}\"")
                } else if line.starts_with("block_logical_bytes = ") {
                    format!("block_logical_bytes = {block}")
                } else {
                    line.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            + "\n"
    };
    let foreign =
        rewrite("00000000-dead-beef-0000-000000000000", "/dev/definitely-not-this-device", "8192");
    std::fs::write(&path, &foreign).expect("write foreign");
    let (code, stderr) = spawn(&dir, &["--device-probe", "off"]).err().expect("off refuses");
    assert_eq!(code, 1, "fail-stop exit code; stderr: {stderr}");
    assert!(stderr.contains("describes another device"), "{stderr}");
    assert!(
        !stderr.contains("logical block is 8192"),
        "identity decides before the block: {stderr}"
    );
    assert!(path.exists(), "a refusal leaves the file for the operator");
    let (own_uuid, own_device) = {
        let line = |prefix: &str| {
            original
                .lines()
                .find_map(|l| l.strip_prefix(prefix))
                .map(|v| v.trim_matches('"').to_owned())
                .expect("identity line")
        };
        (line("fs_uuid = "), line("device_path = "))
    };
    {
        let server = spawn(&dir, &[]).expect("auto re-probes past a stale block size");
        let info = info_when(server.port, "io_properties_source", "re-probed");
        assert_eq!(field(&info, "io_properties_source"), "re-probed");
        assert_eq!(field(&info, "io_properties_identity"), "verified");
        // The configured class beside the active segment's (the
        // campaign-L finding): `io_class_configured` is the verdict,
        // `barrier_class` may still say `flush` before the upgrade.
        let fresh = std::fs::read_to_string(&path).expect("re-probed file");
        let verdict = fresh
            .lines()
            .find_map(|l| l.strip_prefix("barrier_class = "))
            .expect("class line")
            .trim_matches('"')
            .to_owned();
        assert_eq!(field(&info, "io_class_configured"), verdict);
        assert!(dir.join("io-properties.toml.stale").exists(), "the stale model is kept");
        assert!(!fresh.contains("dead-beef"), "the foreign identity is gone: {fresh}");
        // ADR-0088's third amendment uses the directly measured one-reader
        // row at one cell. The former min(qd1, qd4) oracle fails whenever
        // the measured four-reader aggregate happens to be below qd1.
        if !fresh.contains("fua_unsupported") {
            let row = |key: &str| -> u64 {
                fresh
                    .lines()
                    .find_map(|l| l.strip_prefix(key))
                    .and_then(|v| v.parse().ok())
                    .unwrap_or_else(|| panic!("{key} row: {fresh}"))
            };
            let qd4 = row("read_bytes_per_s_256k = ");
            let qd1 = row("read_bytes_per_s_256k_qd1 = ");
            assert!(qd4 > 0, "the probe measures the four-reader row: {fresh}");
            assert!(qd1 > 0, "the probe measures the one-reader row: {fresh}");
            let per_cell: u64 = field(&info, "ckpt_replay_bytes_per_s").parse().expect("u64");
            assert_eq!(per_cell, qd1, "one cell: the replay term is the measured qd1 row");
        }
    }

    // 5. A model that describes *this* device but names a logical block
    //    larger than the frame alignment: the block-size rule refuses it
    //    under both modes (never a re-probe — the identity is right).
    let wide = rewrite(&own_uuid, &own_device, "8192");
    std::fs::write(&path, &wide).expect("write wide");
    for mode in ["off", "auto"] {
        let (code, stderr) =
            spawn(&dir, &["--device-probe", mode]).err().expect("a wide block refuses");
        assert_eq!(code, 1, "{mode}: fail-stop exit code; stderr: {stderr}");
        assert!(stderr.contains("logical block is 8192"), "{mode}: {stderr}");
        assert!(!stderr.contains("describes another device"), "{mode}: {stderr}");
    }

    let _ = std::fs::remove_dir_all(dir.parent().expect("root"));
}

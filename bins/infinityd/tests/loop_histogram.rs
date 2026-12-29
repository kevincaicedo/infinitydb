#![allow(
    clippy::disallowed_types,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! Exercise the shipping snapshot producer through the benchmark's real scraper.
#![cfg(any(target_os = "linux", target_os = "macos"))]
#![allow(dead_code)]
#![allow(clippy::disallowed_methods, reason = "native process harness uses wall-clock deadlines")]

#[path = "../../inf-bench/src/loop_histogram.rs"]
mod loop_histogram;
#[path = "../../inf-bench/src/gaterun/loop_scrape.rs"]
mod loop_scrape;
#[path = "../../inf-bench/src/resp.rs"]
mod resp;

#[path = "support/hang.rs"]
mod hang;
#[path = "support/node.rs"]
mod node;

use node::{Node, NodeBinary};
#[cfg(target_os = "linux")]
use std::io::{Read, Write};
#[cfg(target_os = "linux")]
use std::net::TcpStream;
use std::path::PathBuf;
#[cfg(target_os = "linux")]
use std::process::Command;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

struct Server {
    child: Node,
    root: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn spawn(cells: u16) -> (Server, u16) {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let unique = NEXT.fetch_add(1, Ordering::Relaxed);
    let root =
        std::env::temp_dir().join(format!("inf-loop-snapshot-{}-{unique}", std::process::id()));
    std::fs::create_dir(&root).unwrap();
    let stderr = root.join("stderr");
    let child = NodeBinary::built()
        .command()
        .on_free_port()
        .args(["--cells", &cells.to_string(), "--device-probe", "off"])
        .arg("--data-dir")
        .arg(&root)
        .stdout(Stdio::null())
        .stderr(std::fs::File::create(&stderr).unwrap())
        .spawn()
        .unwrap();
    let port = child.port();
    let mut server = Server { child, root };
    let deadline = hang::Deadline::hang("the node's boot");
    loop {
        assert!(
            server.child.try_wait().unwrap().is_none(),
            "{}",
            std::fs::read_to_string(&stderr).unwrap()
        );
        if let Ok(mut stream) = resp::connect("127.0.0.1", port) {
            let info =
                resp::parse_info(&resp::request(&mut stream, &[b"INFO", b"server"]).unwrap());
            assert_eq!(info["process_id"], server.child.id().to_string());
            return (server, port);
        }
        deadline.check(|| "server never became ready".to_owned());
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn native_four_cell_windows_have_fresh_coherent_buckets_and_counters() {
    let (_server, port) = spawn(4);
    let mut client = resp::connect("127.0.0.1", port).unwrap();
    let info = resp::request(&mut client, &[b"INFO"]).unwrap();
    assert!(!String::from_utf8_lossy(&info).contains("loop_histogram_"));
    let mut scraper = loop_scrape::LoopScraper::connect(port, 4).unwrap();
    for _ in 0..2 {
        let before = scraper.fresh().unwrap();
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(move || {
                    let mut client = resp::connect("127.0.0.1", port).unwrap();
                    for _ in 0..128 {
                        assert_eq!(resp::request(&mut client, &[b"PING"]).unwrap(), b"+PONG\r\n");
                    }
                });
            }
        });
        let after = scraper.fresh().unwrap();
        let window = loop_histogram::LoadWindow::between(&before, &after).unwrap();
        assert_eq!(window.cells.len(), 4);
        assert!(window.cells.iter().all(|cell| cell.samples > 0));
        assert!(window.sqes_per_submit.is_finite());
        assert!(window.sqes_per_submit > 0.0);
    }
}

/// The loop's lifetime count of entries that submit, of a node of one cell. The first `INFO` asks
/// for a snapshot and the second reads it, so the count is as of the first.
#[cfg(target_os = "linux")]
fn submits(scrape: &mut TcpStream) -> u64 {
    let mut read = || resp::parse_info(&resp::request(scrape, &[b"INFO", b"loophist"]).unwrap());
    read();
    read()["loop_histogram_submits"].parse().unwrap()
}

/// Sends the node a signal, and waits until its threads all stand, or run, by it.
#[cfg(target_os = "linux")]
fn signal(server: &Server, signal: &str) {
    let pid = server.child.id().to_string();
    assert!(Command::new("kill").args([signal, &pid]).status().unwrap().success());
    let stopped = signal == "-STOP";
    let deadline = hang::Deadline::hang("the signal's threads");
    let stands = |stat: String| stat.rsplit(") ").next().is_some_and(|s| s.starts_with('T'));
    while !std::fs::read_dir(format!("/proc/{pid}/task")).unwrap().all(|task| {
        let stat = std::fs::read_to_string(task.unwrap().path().join("stat"));
        stat.is_ok_and(|stat| stands(stat) == stopped)
    }) {
        deadline.check(|| format!("{signal}: the threads never followed"));
        std::thread::yield_now();
    }
}

/// 400 clients whose requests stand ready together are answered from a few entries that submit
/// (ADR-0276 D2): the kernel finishes 20 receives in an entry, or 40 in one that submits, and a
/// turn that stopped there would send their replies in ten submits and more. A stopped process
/// reads nothing, so the requests reach the node's own loop at one reap once it runs again.
#[test]
#[cfg(target_os = "linux")]
fn four_hundred_ready_requests_are_answered_in_a_few_submits() {
    const CLIENTS: usize = 400;
    const SUBMITS_MOST: u64 = 6;
    /// The shortest request: a turn's 1,024 received bytes are 170 of these and 51 `GET`s, so 400
    /// take three turns and not seven.
    const SHORT: &[u8] = b"PING\r\n";
    let (server, port) = spawn(1);
    let mut scrape = resp::connect("127.0.0.1", port).unwrap();
    let mut clients: Vec<TcpStream> =
        (0..CLIENTS).map(|_| resp::connect("127.0.0.1", port).unwrap()).collect();
    for client in &mut clients {
        assert_eq!(resp::request(client, &[b"PING"]).unwrap(), b"+PONG\r\n");
    }
    // The scrape's own entries, and a stop's, over a window with no request in it.
    let mut window = |clients: &mut [TcpStream]| {
        let before = submits(&mut scrape);
        signal(&server, "-STOP");
        for client in &mut *clients {
            client.write_all(SHORT).unwrap();
        }
        signal(&server, "-CONT");
        for client in clients {
            let mut reply = [0; 7];
            client.read_exact(&mut reply).unwrap();
            assert_eq!(&reply, b"+PONG\r\n");
        }
        submits(&mut scrape) - before
    };
    let own = window(&mut []);
    let submitted = window(&mut clients).saturating_sub(own);
    assert!(submitted > 0, "VACUOUS: no entry that submits sent the replies");
    assert!(
        submitted <= SUBMITS_MOST,
        "{CLIENTS} ready requests took {submitted} submits of at most {SUBMITS_MOST}"
    );
}

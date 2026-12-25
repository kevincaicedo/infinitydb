#![allow(
    clippy::disallowed_methods,
    reason = "test-only: filesystem fixtures outside cell code (ADR-0144 D5)"
)]
//! Oracle absence must fail even when libtest captures the skip message, and
//! a pinned oracle is taken as a spawned one starts.

use std::io::Write;
use std::net::TcpStream;
use std::process::Command;

use compat::harness::{oracle, parse_bulk_array, read_frames, spawn_redis, take_pinned};
use compat::resp::encode_command;

#[test]
fn missing_oracle_cannot_pass() {
    let output =
        child_command().env("PATH", "/nonexistent-inf-compat-oracle").output().expect("run child");
    assert!(!output.status.success(), "the missing Redis oracle silently passed");
    assert!(String::from_utf8_lossy(&output.stderr).contains("redis-server"));
}

fn child_command() -> Command {
    let mut child = Command::new(std::env::current_exe().expect("test executable"));
    child
        .args(["--exact", "oracle_requirement_child", "--nocapture"])
        .env("INF_COMPAT_ORACLE_CHILD", "1")
        .env_remove("INF_COMPAT_ORACLE_ADDR");
    child
}

#[cfg(unix)]
#[test]
fn invalid_local_oracles_cannot_pass() {
    use std::os::unix::fs::PermissionsExt;
    let directory = std::env::temp_dir().join(format!("inf-oracle-fixture-{}", std::process::id()));
    std::fs::create_dir(&directory).expect("fixture directory");
    let executable = std::env::current_exe().expect("test executable");
    let executable = executable.to_str().expect("UTF-8 path").replace('\'', "'\"'\"'");
    let stub = directory.join("redis-server");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\nexport INF_COMPAT_STUB_PORT=\"$2\"\n\
             exec '{executable}' --exact oracle_stub_child --nocapture\n"
        ),
    )
    .expect("stub launcher");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("executable");
    for version in ["8.6.2", "", compat::harness::ORACLE_VERSION] {
        let output = child_command()
            .env("PATH", &directory)
            .env("INF_COMPAT_STUB_VERSION", version)
            .output()
            .expect("run child");
        assert_eq!(
            output.status.success(),
            version == compat::harness::ORACLE_VERSION,
            "oracle version {version:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        if version != compat::harness::ORACLE_VERSION {
            assert!(String::from_utf8_lossy(&output.stderr).contains("compat requires Redis"));
        }
    }
    std::fs::write(&stub, "#!/bin/sh\nexit 17\n").expect("broken oracle");
    let output = child_command().env("PATH", &directory).output().expect("run broken oracle");
    assert!(!output.status.success(), "a broken oracle silently passed");
    assert!(String::from_utf8_lossy(&output.stderr).contains("redis-server exited"));
    std::fs::remove_dir_all(directory).expect("remove fixture");
}

#[test]
fn oracle_stub_child() {
    use std::io::{Read, Write};
    let Ok(port) = std::env::var("INF_COMPAT_STUB_PORT") else { return };
    let port = port.parse::<u16>().expect("port");
    let listener = std::net::TcpListener::bind(("127.0.0.1", port)).expect("stub listener");
    let (mut stream, _) = listener.accept().expect("oracle client");
    stream.set_read_timeout(Some(compat::harness::hang::HANG)).expect("timeout");
    let command = b"*2\r\n$4\r\nINFO\r\n$6\r\nserver\r\n";
    let mut request = vec![0; command.len()];
    stream.read_exact(&mut request).expect("INFO");
    assert_eq!(request, command);
    let version = std::env::var("INF_COMPAT_STUB_VERSION").expect("version");
    let reply = format!("# Server\r\nredis_version:{version}\r\n");
    write!(stream, "${}\r\n{reply}\r\n", reply.len()).expect("reply");
}

#[test]
fn oracle_requirement_child() {
    if std::env::var_os("INF_COMPAT_ORACLE_CHILD").is_some() {
        let _ = oracle();
    }
}

fn ask(server: &mut TcpStream, argv: &[&str]) -> Vec<u8> {
    let argv: Vec<String> = argv.iter().map(ToString::to_string).collect();
    server.write_all(&encode_command(&argv)).expect("oracle write");
    read_frames(server, &mut Vec::new(), 1)
}

/// What a test can leave in a server, a line each: its settings, a counter
/// since its start, its clients, patterns, keys, functions, scripts and users.
fn state(server: &mut TcpStream) -> Vec<String> {
    let settings = parse_bulk_array(&ask(server, &["CONFIG", "GET", "*"])).expect("pairs");
    let mut settings: Vec<String> =
        settings.chunks(2).map(|pair| String::from_utf8_lossy(&pair.concat()).into()).collect();
    settings.sort_unstable();
    let text = |reply: Vec<u8>| String::from_utf8_lossy(&reply).into_owned();
    let stats = text(ask(server, &["INFO", "stats"]));
    let closed = stats.lines().find(|line| line.starts_with("client_output_buffer_limit_disc"));
    let clients = text(ask(server, &["CLIENT", "LIST"])).matches("\nid=").count();
    let mut state = vec![
        format!("settings {}", settings.join(" ")),
        closed.expect("the counter").to_owned(),
        format!("clients {clients}"),
    ];
    for argv in [
        &["PUBSUB", "NUMPAT"][..],
        &["DBSIZE"],
        &["FUNCTION", "LIST"],
        &["SCRIPT", "EXISTS", "e0e1f9fabfc9d4800c877a703b823ac0578ff8db"],
        &["ACL", "USERS"],
    ] {
        state.push(format!("{} {}", argv.join(" "), text(ask(server, argv))));
    }
    state
}

/// Whatever a test leaves in the pinned server, also what it wrote to disk,
/// the next one takes it as it started.
#[test]
fn a_pinned_oracle_is_taken_as_it_started() {
    let (_guard, mut server) = oracle();
    let addr = server.peer_addr().expect("peer").to_string();
    let started = state(&mut server);
    let limit = "client-output-buffer-limit";
    let library = "#!lua name=left\nredis.register_function('left', function() return 1 end)";
    let mut subscriber = TcpStream::connect(&addr).expect("connect");
    ask(&mut subscriber, &["PSUBSCRIBE", "left*"]);
    let mut closed = TcpStream::connect(&addr).expect("connect");
    ask(&mut closed, &["SUBSCRIBE", "limit"]);
    let message = "m".repeat(1 << 20);
    for argv in [
        &["CONFIG", "SET", limit, "pubsub 1kb 0 0", "maxmemory-policy", "allkeys-lru"][..],
        &["PUBLISH", "limit", &message],
        &["SET", "left", "v"],
        &["FUNCTION", "LOAD", library],
        &["SCRIPT", "LOAD", "return 1"],
        &["ACL", "SETUSER", "left"],
        &["SAVE"],
        // Every client the server may hold is here already.
        &["CONFIG", "SET", "maxclients", "1"],
    ] {
        let reply = ask(&mut server, argv);
        assert!(!reply.starts_with(b"-"), "{argv:?}: {:?}", String::from_utf8_lossy(&reply));
    }
    for (was, is) in started.iter().zip(state(&mut server)) {
        assert_ne!(*was, is, "VACUOUS: nothing was left of it");
    }
    drop(server);
    drop(subscriber);
    let mut taken = take_pinned(&addr).expect("the server starts again");
    assert_eq!(state(&mut taken), started);
}

/// A pinned server that cannot be taken as a spawned one starts is refused by
/// the setting that differs.
#[test]
fn a_pinned_oracle_that_runs_otherwise_is_refused() {
    for (name, value, says) in [
        ("--maxclients", "10000", "maxclients Some(\"10000\")"),
        ("--enable-debug-command", "no", "DEBUG command not allowed"),
    ] {
        let (_guard, server) = spawn_redis(&[name, value]);
        let addr = server.peer_addr().expect("peer").to_string();
        let refused = take_pinned(&addr).expect_err("refused");
        assert!(refused.contains(says), "{name} {value}: {refused}");
    }
}

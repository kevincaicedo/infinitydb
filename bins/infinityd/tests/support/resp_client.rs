//! One RESP connection of a binary test: a command out, its whole reply in.
#![allow(dead_code, reason = "test-only: each target uses the calls it needs")]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

use super::hang;

pub fn resp(parts: &[&[u8]]) -> Vec<u8> {
    let mut wire = format!("*{}\r\n", parts.len()).into_bytes();
    for p in parts {
        wire.extend_from_slice(format!("${}\r\n", p.len()).as_bytes());
        wire.extend_from_slice(p);
        wire.extend_from_slice(b"\r\n");
    }
    wire
}

/// One connection (`INF.NS USE` is per-connection); `-LOADING` retried.
pub struct Client(TcpStream);

impl Client {
    pub fn connect(port: u16) -> Client {
        let c = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        c.set_read_timeout(Some(hang::HANG)).expect("timeout");
        Client(c)
    }

    pub fn call(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        let deadline = hang::Deadline::hang("the node's loading");
        loop {
            let reply = self.call_once(parts);
            if !reply.starts_with(b"-LOADING") {
                return reply;
            }
            deadline.check(|| "still -LOADING".to_owned());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn call_once(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        self.0.write_all(&resp(parts)).expect("write");
        self.reply(parts)
    }

    /// Sends a command whose reply the test reads later, or never.
    pub fn send(&mut self, parts: &[&[u8]]) {
        self.0.write_all(&resp(parts)).expect("write");
    }

    /// Whether a reply stands unread, asked without waiting for one.
    pub fn replied(&mut self) -> bool {
        self.0.set_nonblocking(true).expect("nonblocking");
        let read = self.0.peek(&mut [0u8; 1]);
        self.0.set_nonblocking(false).expect("blocking");
        match read {
            Ok(bytes) => {
                assert!(bytes > 0, "the node closed the connection");
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => false,
            Err(error) => panic!("the connection: {error}"),
        }
    }

    /// The whole reply of a command [`send`](Self::send) sent.
    pub fn take(&mut self) -> Vec<u8> {
        self.reply(&[b"a command sent before"])
    }

    /// The `+OK` of a command [`send`](Self::send) sent.
    pub fn take_ok(&mut self) {
        let reply = self.take();
        assert_eq!(reply, b"+OK\r\n", "{}", String::from_utf8_lossy(&reply));
    }

    /// The bulk strings of a flat array reply.
    pub fn strings(&mut self, parts: &[&[u8]]) -> Vec<String> {
        let head = String::from_utf8(self.call(parts)).expect("utf8");
        let count = head.strip_prefix('*').unwrap_or_else(|| panic!("no array: {head}"));
        (0..count.trim_end().parse().expect("a count"))
            .map(|_| {
                let item = String::from_utf8(self.reply(parts)).expect("utf8");
                item.split("\r\n").nth(1).expect("a bulk string").to_owned()
            })
            .collect()
    }

    /// One reply line, with its payload where it heads a bulk string.
    fn reply(&mut self, parts: &[&[u8]]) -> Vec<u8> {
        let mut reply = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            self.read(&mut byte, parts);
            reply.push(byte[0]);
            if reply.ends_with(b"\r\n") {
                break;
            }
        }
        if reply[0] == b'$' && !reply.starts_with(b"$-1") {
            let len: usize = std::str::from_utf8(&reply[1..reply.len() - 2])
                .expect("utf8")
                .parse()
                .expect("len");
            let mut payload = vec![0u8; len + 2];
            self.read(&mut payload, parts);
            reply.extend_from_slice(&payload);
        }
        reply
    }

    /// Fills `bytes` from the reply to `parts`; a node that never answers is
    /// red at the hang bound, by the command it left waiting.
    #[track_caller]
    fn read(&mut self, bytes: &mut [u8], parts: &[&[u8]]) {
        hang::reply(Some(parts[0]), || self.0.read_exact(bytes));
    }

    pub fn ok(&mut self, parts: &[&[u8]]) {
        let reply = self.call(parts);
        assert_eq!(reply, b"+OK\r\n", "{}", String::from_utf8_lossy(&reply));
    }

    /// The commands sent together, each acknowledged.
    pub fn ok_all(&mut self, commands: &[Vec<&[u8]>]) {
        let wire: Vec<u8> = commands.iter().flat_map(|parts| resp(parts)).collect();
        self.0.write_all(&wire).expect("write");
        for parts in commands {
            let reply = self.reply(parts);
            assert_eq!(reply, b"+OK\r\n", "{}", String::from_utf8_lossy(&reply));
        }
    }

    /// Sets `key`, acknowledged; or the node is gone and it is not.
    pub fn set_until_gone(&mut self, key: &[u8], value: &[u8]) -> bool {
        let mut reply = [0u8; 5];
        let sent = self.0.write_all(&resp(&[b"SET", key, value]));
        let set = sent.is_ok() && self.0.read_exact(&mut reply).is_ok();
        assert!(!set || &reply == b"+OK\r\n", "{}", String::from_utf8_lossy(&reply));
        set
    }

    pub fn get(&mut self, key: &[u8]) -> String {
        String::from_utf8_lossy(&self.call(&[b"GET", key])).into_owned()
    }
}

//! One RESP connection of a binary test: a command out, its whole reply in.
#![allow(dead_code, reason = "test-only: each target uses the calls it needs")]

use std::io::{ErrorKind, Read, Write};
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
    fn read(&mut self, bytes: &mut [u8], parts: &[&[u8]]) {
        if let Err(err) = self.0.read_exact(bytes) {
            let command = String::from_utf8_lossy(parts[0]);
            assert!(
                err.kind() != ErrorKind::WouldBlock,
                "no reply within {:?} to {command}",
                hang::HANG
            );
            panic!("read of {command}'s reply: {err}");
        }
    }

    pub fn ok(&mut self, parts: &[&[u8]]) {
        let reply = self.call(parts);
        assert_eq!(reply, b"+OK\r\n", "{}", String::from_utf8_lossy(&reply));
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

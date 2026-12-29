//! The harness's client of one cell: a command and its framed reply. What the
//! cell's driver read while a command was in flight is [`round_trip`]'s.

use std::os::fd::RawFd;
use std::rc::Rc;

use inf_foundation::rng::SplitMix64;
use inf_foundation::time::VirtualClock;
use inf_log::fs::sim::SimDisk;

use super::{Node, STALL_STEPS, encode};
use crate::resp::reply_len;

mod round_trip;
pub(crate) use round_trip::RoundTrip;

/// A minimal sequential client for setup/audit: send one command, pump
/// steps until its framed reply arrives (or a stall).
pub(crate) struct MiniClient {
    cell: usize,
    pub(super) fd: RawFd,
    rx: Vec<u8>,
    /// The commands sent whose replies this client has not read, oldest
    /// first. Replies come in the commands' order, so while one is owed the
    /// next reply is no later command's: a call is refused until it is read.
    owed: Vec<Vec<u8>>,
}

impl MiniClient {
    pub(crate) fn connect(node: &mut Node, cell: usize) -> MiniClient {
        let fd = node.nets[cell].borrow_mut().connect();
        MiniClient { cell, fd, rx: Vec::new(), owed: Vec::new() }
    }

    /// `argv`'s round trip; `None` is a stall after [`STALL_STEPS`] steps. The
    /// reply of a call that gave up is still owed, so the client is spent: a
    /// row that goes on opens another. A call while a reply is owed is refused by
    /// name with nothing sent: that reply would be read as this command's.
    pub(crate) fn call(
        &mut self,
        node: &mut Node,
        rng: &mut SplitMix64,
        clock: &Rc<VirtualClock>,
        disk: &SimDisk,
        step_ns_max: u64,
        argv: &[&[u8]],
    ) -> std::io::Result<Option<Vec<u8>>> {
        self.owes_nothing(argv)?;
        self.send(node, argv);
        for _ in 0..STALL_STEPS {
            node.step(rng, clock, disk, step_ns_max)?;
            if let Some(reply) = self.recv(node) {
                return Ok(Some(reply));
            }
        }
        Ok(None) // stall — the caller records the verdict
    }

    /// Whether the next reply is that of the command about to be sent.
    fn owes_nothing(&self, argv: &[&[u8]]) -> std::io::Result<()> {
        let named = |bytes: &[u8]| {
            String::from_utf8_lossy(&bytes[..bytes.len().min(64)]).escape_debug().to_string()
        };
        match self.owed.first() {
            None => Ok(()),
            Some(owed) => Err(std::io::Error::other(format!(
                "spent client: {} asked while the reply of {} is owed: open another client",
                named(&encode(argv)),
                named(owed)
            ))),
        }
    }

    /// Sends `argv` without awaiting its reply — for commands that must
    /// be in flight together with another connection's (the M4.5-S37
    /// overlapping-drain row); the caller steps the node and
    /// [`recv`](Self::recv)s.
    pub(crate) fn send(&mut self, node: &mut Node, argv: &[&[u8]]) {
        let bytes = encode(argv);
        node.nets[self.cell].borrow_mut().client_send(self.fd, &bytes);
        self.owed.push(bytes);
    }

    /// The cell the client is connected to.
    pub(crate) fn cell(&self) -> usize {
        self.cell
    }

    /// Whether the server closed its side.
    pub(crate) fn closed(&self, node: &Node) -> bool {
        node.nets[self.cell].borrow().closed(self.fd)
    }

    /// Closes the client's socket with any reply unread: a disconnect.
    pub(crate) fn close(self, node: &mut Node) {
        node.nets[self.cell].borrow_mut().client_close(self.fd);
    }

    /// One framed reply if it has arrived (no stepping).
    pub(crate) fn recv(&mut self, node: &mut Node) -> Option<Vec<u8>> {
        let bytes = node.nets[self.cell].borrow_mut().client_recv(self.fd);
        self.rx.extend_from_slice(&bytes);
        self.framed()
    }

    /// The first reply whose bytes have all arrived, no longer owed. A push
    /// answers no command.
    fn framed(&mut self) -> Option<Vec<u8>> {
        let n = reply_len(&self.rx)?;
        let reply: Vec<u8> = self.rx.drain(..n).collect();
        if !self.owed.is_empty() && reply[0] != b'>' {
            self.owed.remove(0);
        }
        Some(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::super::park::Quiet;
    use super::*;

    const SET: &[&[u8]] = &[b"SET", b"k", b"v"];

    /// A reply is the oldest owed command's; a push is no command's.
    #[test]
    fn a_reply_is_the_oldest_owed_commands() {
        let owed = vec![encode(SET), encode(&[b"DEL", b"k"])];
        let rx = b">1\r\n+hot\r\n+OK\r\n".to_vec();
        let mut client = MiniClient { cell: 0, fd: 0, rx, owed };
        assert_eq!(client.framed().as_deref(), Some(&b">1\r\n+hot\r\n"[..]));
        assert_eq!(client.owed.len(), 2, "a push pays for no command");
        assert_eq!(client.framed().as_deref(), Some(&b"+OK\r\n"[..]));
        assert_eq!(client.owed, [encode(&[b"DEL", b"k"])]);
        assert_eq!(client.framed(), None, "no reply, none paid for");
        assert_eq!(client.owed.len(), 1);
    }

    /// A client whose command got no reply is asked nothing more, by either
    /// call: the late reply would read as the new command's.
    #[test]
    fn a_client_that_is_owed_a_reply_is_spent() {
        let mut quiet = Quiet::boot(1, 0, 0);
        let mut rng = SplitMix64::new(1);
        let mut client = MiniClient::connect(&mut quiet.node, 0);
        let Quiet { node, clock, disk, step_ns_max, .. } = &mut quiet;
        let mut ask = |client: &mut MiniClient, node: &mut Node| {
            let call = client.call(node, &mut rng, clock, disk, *step_ns_max, &[b"PING"]);
            let trip = client.round_trip(node, &mut rng, clock, disk, *step_ns_max, &[b"PING"], 0);
            [call, trip.map(|trip| trip.map(|trip| trip.reply))]
        };
        for reply in ask(&mut client, node) {
            assert_eq!(reply.expect("asked").as_deref(), Some(&b"+PONG\r\n"[..]));
        }
        client.send(node, SET);
        for refused in ask(&mut client, node) {
            let named = refused.expect_err("the SET's reply is owed").to_string();
            assert!(named.contains("spent client") && named.contains("SET"), "{named}");
        }
        assert_eq!(client.owed, [encode(SET)], "a refused command is not sent");
    }
}

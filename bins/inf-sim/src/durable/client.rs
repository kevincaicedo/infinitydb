//! The harness's client of one cell: a command and its framed reply, and what
//! the cell's driver read while the command was in flight.

use std::os::fd::RawFd;
use std::rc::Rc;

use inf_foundation::rng::SplitMix64;
use inf_foundation::time::VirtualClock;
use inf_log::fs::sim::SimDisk;

use super::{Node, STALL_STEPS, encode};
use crate::resp::reply_len;

/// A minimal sequential client for setup/audit: send one command, pump
/// steps until its framed reply arrives (or a stall).
pub(crate) struct MiniClient {
    cell: usize,
    pub(super) fd: RawFd,
    rx: Vec<u8>,
}

/// One command's reply and the tier reads its cell's sim driver took while
/// the command was in flight ([`MiniClient::round_trip`]). Each reading is
/// the cell's: the driver's count carries no owner, so the verdict that
/// reads one says when it may stand for the command's (ADR-0208 D1). It holds
/// no step count: a round trip's steps are the net's chunking of the command
/// and the reply's own, never work the product did.
#[derive(Debug)]
pub(crate) struct RoundTrip {
    pub(crate) reply: Vec<u8>,
    /// Reads taken from the send through the step after which the cell held
    /// every byte of the command. That step's driver entry ran before the
    /// cell parsed the command, so none of these reads is the command's.
    pub(crate) cell_reads_before: u64,
    /// Reads taken after that step, through the step whose end found the
    /// reply framed.
    pub(crate) cell_reads: u64,
    /// The steps among those in which the driver took a read or more, so at
    /// most `cell_reads`.
    pub(crate) cell_read_steps: u64,
}

/// Where a pumped command stands at its cell, read after each step.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Arrival {
    /// Bytes of the command are still in the client's queue to the cell.
    Sent,
    /// The cell has taken every byte of it.
    Whole,
}

/// A round trip's tier-read terms ([`RoundTrip`]'s), as its steps fold them.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
struct StepReads {
    cell_reads_before: u64,
    cell_reads: u64,
    cell_read_steps: u64,
}

impl Arrival {
    /// One step folded into a round trip's terms, by where the command stood
    /// when the step began: `took` is the step's tier reads at the cell and
    /// `whole` whether the cell held every byte of the command at its end.
    /// A step begun with bytes unsent ran its driver entry before the cell
    /// parsed the command, so its reads are before the command's, the step
    /// that delivered the last byte's included; from the next step on, the
    /// reads are the command's and a step with any is one read step.
    fn fold(self, terms: &mut StepReads, took: u64, whole: bool) -> Arrival {
        match self {
            Arrival::Sent => {
                terms.cell_reads_before += took;
                if whole { Arrival::Whole } else { Arrival::Sent }
            }
            Arrival::Whole => {
                if took > 0 {
                    terms.cell_reads += took;
                    terms.cell_read_steps += 1;
                }
                Arrival::Whole
            }
        }
    }
}

impl MiniClient {
    pub(crate) fn connect(node: &mut Node, cell: usize) -> MiniClient {
        let fd = node.nets[cell].borrow_mut().connect();
        MiniClient { cell, fd, rx: Vec::new() }
    }

    pub(crate) fn call(
        &mut self,
        node: &mut Node,
        rng: &mut SplitMix64,
        clock: &Rc<VirtualClock>,
        disk: &SimDisk,
        step_ns_max: u64,
        argv: &[&[u8]],
    ) -> std::io::Result<Option<Vec<u8>>> {
        node.nets[self.cell].borrow_mut().client_send(self.fd, &encode(argv));
        for _ in 0..STALL_STEPS {
            node.step(rng, clock, disk, step_ns_max)?;
            let bytes = node.nets[self.cell].borrow_mut().client_recv(self.fd);
            self.rx.extend_from_slice(&bytes);
            if let Some(n) = reply_len(&self.rx) {
                let reply: Vec<u8> = self.rx.drain(..n).collect();
                return Ok(Some(reply));
            }
        }
        Ok(None) // stall — the caller records the verdict
    }

    /// [`call`](Self::call)'s round trip, read as it runs: it sends `argv`
    /// and steps the node to its framed reply, and after each step reads the
    /// tier reads the cell's driver took in it and this connection's bytes
    /// the cell has not taken. It takes no draw and sends nothing beyond
    /// `argv`, so a run's trace is `call`'s. A verdict reads the reply and the
    /// [`RoundTrip`]'s readings, never the steps: they count the net's chunks
    /// of the command and the reply's own, so they stay here as the hang
    /// bound. `None` is a stall after [`STALL_STEPS`] steps, as `call`'s.
    pub(crate) fn round_trip(
        &mut self,
        node: &mut Node,
        rng: &mut SplitMix64,
        clock: &Rc<VirtualClock>,
        disk: &SimDisk,
        step_ns_max: u64,
        argv: &[&[u8]],
    ) -> std::io::Result<Option<RoundTrip>> {
        node.nets[self.cell].borrow_mut().client_send(self.fd, &encode(argv));
        let mut arrival = Arrival::Sent;
        let mut taken = node.cell_tier_reads(self.cell);
        let mut terms = StepReads::default();
        for _ in 0..STALL_STEPS {
            node.step(rng, clock, disk, step_ns_max)?;
            let now = node.cell_tier_reads(self.cell);
            let took = now - taken;
            taken = now;
            let whole = node.nets[self.cell].borrow().unread(self.fd) == Some(0);
            arrival = arrival.fold(&mut terms, took, whole);
            let bytes = node.nets[self.cell].borrow_mut().client_recv(self.fd);
            self.rx.extend_from_slice(&bytes);
            if let Some(n) = reply_len(&self.rx) {
                assert!(
                    matches!(arrival, Arrival::Whole),
                    "a reply framed before its cell took the whole command: a cell answers \
                     only bytes it has taken"
                );
                let reply: Vec<u8> = self.rx.drain(..n).collect();
                let StepReads { cell_reads_before, cell_reads, cell_read_steps } = terms;
                return Ok(Some(RoundTrip {
                    reply,
                    cell_reads_before,
                    cell_reads,
                    cell_read_steps,
                }));
            }
        }
        Ok(None)
    }

    /// Sends `argv` without awaiting its reply — for commands that must
    /// be in flight together with another connection's (the M4.5-S37
    /// overlapping-drain row); the caller steps the node and
    /// [`recv`](Self::recv)s.
    pub(crate) fn send(&mut self, node: &mut Node, argv: &[&[u8]]) {
        node.nets[self.cell].borrow_mut().client_send(self.fd, &encode(argv));
    }

    /// The cell the client is connected to.
    pub(crate) fn cell(&self) -> usize {
        self.cell
    }

    /// Closes the client's socket with any reply unread: a disconnect.
    pub(crate) fn close(self, node: &mut Node) {
        node.nets[self.cell].borrow_mut().client_close(self.fd);
    }

    /// One framed reply if it has arrived (no stepping).
    pub(crate) fn recv(&mut self, node: &mut Node) -> Option<Vec<u8>> {
        let bytes = node.nets[self.cell].borrow_mut().client_recv(self.fd);
        self.rx.extend_from_slice(&bytes);
        let n = reply_len(&self.rx)?;
        Some(self.rx.drain(..n).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::{Arrival, StepReads};

    /// The pump's step fold, its table: where the command stood at a step's
    /// start places the step's reads. Reads of a step begun with bytes unsent
    /// are before the command's, the delivering step's too; after it each
    /// read is the command's and a step with any counts one read step.
    #[test]
    fn a_steps_reads_land_by_where_the_command_stood() {
        use Arrival::{Sent, Whole};
        // (stood, took, whole at the end, then stood, before, reads, read steps)
        let rows = [
            (Sent, 0, false, Sent, 0, 0, 0),
            (Sent, 3, false, Sent, 3, 0, 0),
            (Sent, 0, true, Whole, 0, 0, 0),
            (Sent, 3, true, Whole, 3, 0, 0),
            (Whole, 0, true, Whole, 0, 0, 0),
            (Whole, 1, true, Whole, 0, 1, 1),
            (Whole, 5, true, Whole, 0, 5, 1),
        ];
        for (stood, took, whole, then, before, reads, read_steps) in rows {
            let mut terms = StepReads::default();
            let row = format!("{stood:?} took {took} whole {whole}");
            assert_eq!(stood.fold(&mut terms, took, whole), then, "{row}");
            let expected = StepReads {
                cell_reads_before: before,
                cell_reads: reads,
                cell_read_steps: read_steps,
            };
            assert_eq!(terms, expected, "{row}");
        }
    }
}

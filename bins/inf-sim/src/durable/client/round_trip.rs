//! One command's round trip, its cell's tier reads placed by where the command
//! stood when each step began (ADR-0208 D1): what the `SCAN` batching oracle
//! judges a page by.

use std::rc::Rc;

use inf_foundation::rng::SplitMix64;
use inf_foundation::time::VirtualClock;
use inf_log::fs::sim::SimDisk;

use super::MiniClient;
use crate::durable::{Node, STALL_STEPS, encode};
use crate::resp::reply_len;

/// One command's reply and the tier reads its cell's sim driver took while
/// the command was in flight ([`MiniClient::round_trip`]). Each reading is
/// the cell's: the driver's count carries no owner, so the verdict that
/// reads one says when it may stand for the command's (ADR-0208 D1). Its steps
/// stand in no verdict: they are the net's chunking of the command and the
/// reply's own, never work the product did.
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
    /// The steps from the send through the one whose end found the reply
    /// framed.
    pub(crate) steps: u64,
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
    /// [`call`](Self::call)'s round trip, read as it runs: it sends `argv`
    /// and steps the node to its framed reply, and after each step reads the
    /// tier reads the cell's driver took in it and this connection's bytes
    /// the cell has not taken. It takes no draw and sends nothing beyond
    /// `argv`, so a run's trace is `call`'s; with `held_steps` its last byte
    /// is sent only that many steps in. A verdict reads the reply and the
    /// [`RoundTrip`]'s reads, never its steps: they count the net's chunks of
    /// the command, the hold and the reply's own, so they are the hang bound
    /// and the witness that no verdict counts them. `None` is a stall after
    /// [`STALL_STEPS`] steps, as `call`'s.
    #[allow(clippy::too_many_arguments)] // one call site's plumbing, like MiniClient::call
    pub(crate) fn round_trip(
        &mut self,
        node: &mut Node,
        rng: &mut SplitMix64,
        clock: &Rc<VirtualClock>,
        disk: &SimDisk,
        step_ns_max: u64,
        argv: &[&[u8]],
        held_steps: u64,
    ) -> std::io::Result<Option<RoundTrip>> {
        let bytes = encode(argv);
        let (sent, held) = bytes.split_at(bytes.len() - usize::from(held_steps > 0));
        node.nets[self.cell].borrow_mut().client_send(self.fd, sent);
        let mut arrival = Arrival::Sent;
        let mut taken = node.cell_tier_reads(self.cell);
        let mut terms = StepReads::default();
        for steps in 1..=STALL_STEPS {
            if steps == held_steps {
                node.nets[self.cell].borrow_mut().client_send(self.fd, held);
            }
            node.step(rng, clock, disk, step_ns_max)?;
            let now = node.cell_tier_reads(self.cell);
            let took = now - taken;
            taken = now;
            let whole =
                steps >= held_steps && node.nets[self.cell].borrow().unread(self.fd) == Some(0);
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
                    steps,
                }));
            }
        }
        Ok(None)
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

//! The indexed rows' own driver: `load.rs`'s commands are the string and
//! document verbs over one value, and these rows move four fields of a
//! seeded document.
//!
//! A leg is a closed loop of writes: its connections are placed evenly over
//! the cells before its clock starts, each runs its own share of the op
//! stream, and a completed op is one `+OK` that arrived inside the window.
//! Anything else a server answers is an error, never an operation.

use std::collections::VecDeque;
use std::io::{Read as _, Write as _};
use std::net::TcpStream;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use crate::blobset::generator_cpu_ticks;
use crate::finehist::FineHistogram;
use crate::gaterun::CLOCK_TICKS_PER_S;
use crate::index_corpus::{Corpus, INDEXED, WriteClass, WriteMix, WriteStream, Written};
use crate::load::split::{CellSplit, Placement, Split, connect_split};
use crate::resp::{reply_len, request_bounded};

use super::scan_storm::HANG;

/// Requests in flight on one connection.
pub(super) const PIPELINE: usize = 16;
/// Connections of a fill.
const FILL_CONNECTIONS: usize = 32;
/// The ops of one slot of the write stream. A leg owns its slot, so no leg
/// stores what its namespace already holds; one that would run past the slot
/// stops there and is refused.
pub(super) const SLOT_OPS: u64 = 1 << 24;
/// The one reply of a write that stored its value.
const STORED: &[u8] = b"+OK\r\n";

/// One closed-loop leg of the write stream.
pub(super) struct WriteLoad<'a> {
    pub(super) port: u16,
    pub(super) cells: NonZeroUsize,
    pub(super) namespace: &'a str,
    pub(super) connections: usize,
    pub(super) warmup: Duration,
    pub(super) duration: Duration,
    pub(super) stream: &'a WriteStream,
    pub(super) mix: WriteMix,
    /// The leg's slot of the op stream, [`SLOT_OPS`] ops long.
    pub(super) slot: u64,
}

/// The writes a leg had acknowledged, its warm-up's included: what the
/// node's counters are read against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Acked {
    pub(super) documents: u64,
    /// Path writes to an indexed field, by the field.
    pub(super) indexed: [u64; INDEXED],
    pub(super) unindexed: u64,
}

impl Acked {
    fn count(&mut self, written: Written) {
        match written.class {
            WriteClass::Document => self.documents += 1,
            WriteClass::IndexedPath => self.indexed[written.field] += 1,
            WriteClass::UnindexedPath => self.unindexed += 1,
        }
    }

    fn add(&mut self, other: &Acked) {
        self.documents += other.documents;
        self.unindexed += other.unindexed;
        for (sum, more) in self.indexed.iter_mut().zip(other.indexed) {
            *sum += more;
        }
    }
}

/// One histogram a class, reached by the class alone.
pub(super) struct ClassLatency([FineHistogram; WriteClass::ALL.len()]);

impl ClassLatency {
    pub(super) fn new() -> ClassLatency {
        ClassLatency(WriteClass::ALL.map(|_| FineHistogram::new()))
    }

    pub(super) fn of(&self, class: WriteClass) -> &FineHistogram {
        &self.0[class as usize]
    }

    fn of_mut(&mut self, class: WriteClass) -> &mut FineHistogram {
        &mut self.0[class as usize]
    }
}

/// What a leg read, on the client's side.
pub(super) struct WriteReport {
    pub(super) mix: WriteMix,
    /// Writes acknowledged inside the window, a second.
    pub(super) ops_per_s: f64,
    pub(super) acked: Acked,
    /// Send to reply, in microseconds, of the window's writes.
    pub(super) latency: ClassLatency,
    pub(super) errors: u64,
    pub(super) first_error: Option<String>,
    /// A connection reached the end of the leg's slot.
    pub(super) past_slot: bool,
    pub(super) split: Split,
    /// This process's CPU over the leg, in cores.
    pub(super) generator_cores: f64,
}

/// One connection's share of a leg.
struct Share {
    acked: Acked,
    completed: u64,
    latency: ClassLatency,
    errors: u64,
    first_error: Option<String>,
    past_slot: bool,
}

/// The instants a completed op counts between.
#[derive(Clone, Copy)]
struct Window {
    from: Instant,
    to: Instant,
}

impl WriteLoad<'_> {
    pub(super) fn run(&self) -> Result<WriteReport, String> {
        let (mut streams, split) = placed(self.port, self.connections, self.cells, self.namespace)?;
        let ticks_before = generator_cpu_ticks()?;
        let started = Instant::now();
        let from = started + self.warmup;
        let window = Window { from, to: from + self.duration };
        let shares: Vec<Result<Share, String>> = std::thread::scope(|scope| {
            let threads: Vec<_> = streams
                .iter_mut()
                .enumerate()
                .map(|(at, stream)| scope.spawn(move || self.share(at as u64, stream, window)))
                .collect();
            threads.into_iter().map(|thread| thread.join().expect("a leg's connection")).collect()
        });
        let elapsed_s = started.elapsed().as_secs_f64();
        let ticks = generator_cpu_ticks()?.saturating_sub(ticks_before);
        let mut report = WriteReport {
            mix: self.mix,
            ops_per_s: 0.0,
            acked: Acked::default(),
            latency: ClassLatency::new(),
            errors: 0,
            first_error: None,
            past_slot: false,
            split,
            generator_cores: ticks as f64 / CLOCK_TICKS_PER_S as f64 / elapsed_s,
        };
        let mut completed = 0;
        for share in shares {
            let share = share?;
            completed += share.completed;
            report.acked.add(&share.acked);
            for class in WriteClass::ALL {
                report.latency.of_mut(class).merge(share.latency.of(class));
            }
            report.errors += share.errors;
            report.first_error = report.first_error.or(share.first_error);
            report.past_slot |= share.past_slot;
        }
        report.ops_per_s = completed as f64 / self.duration.as_secs_f64();
        Ok(report)
    }

    /// Connection `at` of the leg: every `connections`-th op of the slot.
    fn share(&self, at: u64, stream: &mut TcpStream, window: Window) -> Result<Share, String> {
        let mut share = Share {
            acked: Acked::default(),
            completed: 0,
            latency: ClassLatency::new(),
            errors: 0,
            first_error: None,
            past_slot: false,
        };
        let mut scratch = Vec::new();
        let mut op = at;
        let mut past_slot = false;
        let next = |tx: &mut Vec<u8>| {
            if Instant::now() >= window.to {
                return None;
            }
            if op >= SLOT_OPS {
                past_slot = true;
                return None;
            }
            let position = self.slot * SLOT_OPS + op;
            op += self.connections as u64;
            Some(self.stream.push_write(&self.mix, position, &mut scratch, tx))
        };
        closed_loop(stream, next, |written, sent, done, reply| {
            if reply != STORED {
                share.errors += 1;
                share.first_error.get_or_insert_with(|| quoted(reply));
                return;
            }
            share.acked.count(written);
            if done >= window.from && done < window.to {
                share.completed += 1;
                let micros = done.duration_since(sent).as_micros() as u64;
                share.latency.of_mut(written.class).record(micros);
            }
        })?;
        share.past_slot = past_slot;
        Ok(share)
    }
}

/// Stores `documents` documents of `corpus` in `namespace`, each once.
pub(super) fn fill(
    port: u16,
    cells: NonZeroUsize,
    namespace: &str,
    corpus: &Corpus,
    documents: u64,
) -> Result<(), String> {
    let (mut streams, _) = placed(port, FILL_CONNECTIONS, cells, namespace)?;
    std::thread::scope(|scope| {
        let threads: Vec<_> = streams
            .iter_mut()
            .zip(0u64..)
            .map(|(stream, at)| {
                scope.spawn(move || {
                    let mut indexes = (at..documents).step_by(FILL_CONNECTIONS);
                    let mut scratch = Vec::new();
                    let mut refused = None;
                    let next = |tx: &mut Vec<u8>| {
                        indexes.next().map(|index| corpus.push_fill(index, &mut scratch, tx))
                    };
                    closed_loop(stream, next, |(), _, _, reply| {
                        if reply != STORED {
                            refused.get_or_insert_with(|| quoted(reply));
                        }
                    })?;
                    refused.map_or(Ok(()), |reply| Err(format!("{namespace}'s fill: {reply}")))
                })
            })
            .collect();
        threads.into_iter().try_for_each(|thread| thread.join().expect("a fill's connection"))
    })
}

/// `connections` connections, each cell's share on it, all in `namespace`.
fn placed(
    port: u16,
    connections: usize,
    cells: NonZeroUsize,
    namespace: &str,
) -> Result<(Vec<TcpStream>, Split), String> {
    let split = CellSplit { cells, placement: Placement::Balance };
    let mut placed = connect_split("127.0.0.1", port, connections, split)
        .map_err(|e| format!("placing the connections over the cells: {e}"))?;
    for stream in &mut placed.streams {
        stream
            .set_read_timeout(Some(HANG))
            .and_then(|()| stream.set_write_timeout(Some(HANG)))
            .map_err(|e| format!("a connection's hang bound: {e}"))?;
        let reply = request_bounded(stream, &[b"INF.NS", b"USE", namespace.as_bytes()], 1_024)?;
        if reply != STORED {
            return Err(format!("INF.NS USE {namespace}: {}", quoted(&reply)));
        }
    }
    Ok((placed.streams, placed.split))
}

/// Drives one connection with [`PIPELINE`] requests in flight. `next` appends
/// a request and says what it is, or ends the sending; `answered` meets each
/// reply in order, with the instants its request left and its bytes arrived.
fn closed_loop<T>(
    stream: &mut TcpStream,
    mut next: impl FnMut(&mut Vec<u8>) -> Option<T>,
    mut answered: impl FnMut(T, Instant, Instant, &[u8]),
) -> Result<(), String> {
    let mut in_flight: VecDeque<(T, Instant)> = VecDeque::with_capacity(PIPELINE);
    let mut batch: Vec<T> = Vec::with_capacity(PIPELINE);
    let (mut tx, mut rx) = (Vec::with_capacity(32 * 1_024), Vec::with_capacity(4 * 1_024));
    let mut chunk = [0u8; 4 * 1_024];
    let mut sending = true;
    loop {
        while sending && in_flight.len() + batch.len() < PIPELINE {
            match next(&mut tx) {
                Some(request) => batch.push(request),
                None => sending = false,
            }
        }
        if !batch.is_empty() {
            let sent = Instant::now();
            stream.write_all(&tx).map_err(|e| format!("write: {e}"))?;
            in_flight.extend(batch.drain(..).map(|request| (request, sent)));
            tx.clear();
        }
        if in_flight.is_empty() {
            return Ok(());
        }
        let received = stream.read(&mut chunk).map_err(|e| format!("read: {e}"))?;
        if received == 0 {
            return Err("the server closed a connection under load".into());
        }
        let done = Instant::now();
        rx.extend_from_slice(&chunk[..received]);
        let mut at = 0;
        while let Some(length) = reply_len(&rx[at..]) {
            let (request, sent) = in_flight.pop_front().ok_or("a reply without a request")?;
            answered(request, sent, done, &rx[at..at + length]);
            at += length;
        }
        rx.drain(..at);
    }
}

fn quoted(reply: &[u8]) -> String {
    String::from_utf8_lossy(&reply[..reply.len().min(120)]).trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A server that answers each command with the next of `replies`, and
    /// `+OK` after them.
    fn answering(replies: &'static [&'static [u8]]) -> (TcpStream, std::thread::JoinHandle<usize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let (mut rx, mut chunk, mut answered) = (Vec::new(), [0u8; 4_096], 0);
            loop {
                let received = stream.read(&mut chunk).expect("read");
                if received == 0 {
                    return answered;
                }
                rx.extend_from_slice(&chunk[..received]);
                let mut at = 0;
                while let Some(length) = reply_len(&rx[at..]) {
                    let reply = replies.get(answered).copied().unwrap_or(STORED);
                    stream.write_all(reply).expect("reply");
                    answered += 1;
                    at += length;
                }
                rx.drain(..at);
            }
        });
        (TcpStream::connect(address).expect("connect"), server)
    }

    fn load(stream: &WriteStream, slot: u64) -> WriteLoad<'_> {
        WriteLoad {
            port: 0,
            cells: NonZeroUsize::MIN,
            namespace: "docs",
            connections: 1 << 20,
            warmup: Duration::ZERO,
            duration: Duration::ZERO,
            stream,
            mix: WriteMix::DOCUMENTS,
            slot,
        }
    }

    /// A connection stops at its slot's end and says so: every op was sent
    /// once, a refusal and a nil are errors, and neither is an operation.
    #[test]
    fn a_leg_past_its_slot_and_a_refused_write_are_named() {
        let stream = WriteStream::new(crate::index_corpus::SEED, 10);
        let (mut connection, server) = answering(&[b"-BUSY retry\r\n", b"$-1\r\n"]);
        let from = Instant::now();
        let window = Window { from, to: from + HANG };
        let share = load(&stream, 3).share(0, &mut connection, window).expect("a leg");
        drop(connection);
        let ops = SLOT_OPS >> 20;
        assert_eq!(server.join().expect("server") as u64, ops);
        assert!(share.past_slot, "the slot ended under the leg");
        assert_eq!(share.errors, 2);
        assert_eq!(share.first_error.as_deref(), Some("-BUSY retry"));
        assert_eq!(share.acked, Acked { documents: ops - 2, ..Acked::default() });
        assert_eq!(share.completed, ops - 2);
        assert_eq!(share.latency.of(WriteClass::Document).count(), ops - 2);
        assert_eq!(share.latency.of(WriteClass::IndexedPath).count(), 0);
    }

    /// A warm-up's writes move the node's counters, so they are acknowledged
    /// ones; they are no part of the rate.
    #[test]
    fn a_write_before_the_window_is_acknowledged_and_not_counted() {
        let stream = WriteStream::new(crate::index_corpus::SEED, 10);
        let (mut connection, server) = answering(&[]);
        let from = Instant::now() + HANG;
        let window = Window { from, to: from + HANG };
        let share = load(&stream, 0).share(0, &mut connection, window).expect("a leg");
        drop(connection);
        assert_eq!(server.join().expect("server") as u64, share.acked.documents);
        assert_eq!((share.acked.documents, share.completed), (SLOT_OPS >> 20, 0));
        assert_eq!(share.latency.of(WriteClass::Document).count(), 0);
    }
}

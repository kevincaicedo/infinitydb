//! Native pipelined RESP load generator (M0-S18): N blocking connections on
//! N threads, fixed pipeline depth, seeded SET/GET mix, per-command latency
//! into merged `FineHistogram`s (256 sub-buckets/octave ≈ 0.4 % — the
//! 2026-08-22 instrument; before it the kernel's 3 % `LogHistogram`). Also
//! the deterministic fill mode (each connection SETs a partitioned key
//! range exactly once) for the RSS gate.

use std::collections::VecDeque;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;
use std::num::{NonZeroU64, NonZeroUsize};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::finehist::FineHistogram;
use inf_foundation::rng::{Entropy, SplitMix64};

use crate::cli::Flags;
use crate::resp::{connect, encode_command, reply_len};

#[cfg(test)]
#[path = "load/refusals.rs"]
mod refusals;

#[path = "load/split.rs"]
pub mod split;

use split::{CellSplit, Placement, Split, connect_split};

#[derive(Clone, Debug)]
pub struct LoadSpec {
    pub host: String,
    pub port: u16,
    pub conns: usize,
    pub pipeline: usize,
    pub duration: Duration,
    /// SET weight out of `set_weight + get_weight` (mix "1:10" ⇒ 1, 10).
    pub set_weight: u64,
    pub get_weight: u64,
    pub keys: u64,
    pub key_prefix: String,
    pub key_size: usize,
    pub value_size: usize,
    pub seed: u64,
    /// Stats reset after this ramp (cold connects + first batches excluded).
    pub warmup: Duration,
    /// Fill mode: SET exactly this many keys (partitioned), ignore duration.
    pub fill: Option<u64>,
    /// Fill mode's first key index: the range is `fill_from ..
    /// fill_from + fill` (M4.5-S37 ticketed-`DEL` row: a fresh key
    /// window per SET/DEL cycle).
    pub fill_from: u64,
    /// Fill mode's command — `SET` (every pre-S37 row) or `DEL` (the
    /// ticketed-`DEL` row: each key of the window deleted exactly once).
    pub fill_op: FillOp,
    /// M1 TTL-heavy rows: every SET carries `PX <seeded uniform in range>`.
    pub ttl_range_ms: Option<(u64, u64)>,
    /// M1 expiry-storm fill: every SET carries `PXAT <abs unix ms>` — the
    /// whole fill expires at one instant (the 1M-same-second storm shape).
    pub pxat_ms: Option<u64>,
    /// Commands each connection sends (and awaits, error-checked) before
    /// the load starts — connection state like `INF.NS USE` (M2-S12 durable
    /// rows). Never counted or timed.
    pub setup: Vec<Vec<Vec<u8>>>,
    /// M4.5-S36 (ADR-0088 D7): an **offered rate** instead of the closed
    /// loop — every connection sends on a fixed schedule
    /// (`conns / target` seconds apart) up to `pipeline` in flight, and
    /// latency is measured from the *intended* send instant, so a late
    /// wake-up counts as queueing (coordinated omission is not hidden).
    /// A slot that comes due while the connection's pipeline is full is
    /// **skipped, never sent late** (M4.5-S40 review, 2026-08-25: the
    /// first implementation caught up after a stall — a burst above the
    /// offered rate whose latencies were stamped from slots long past);
    /// the report counts `offered` / `sent` / `skipped_pipeline_full`
    /// and the achieved rate against the target is its disclosure.
    /// `None`, zero targets and fill mode select closed-loop pacing.
    pub target_ops_per_sec: Option<u64>,
    /// Connections placed over the node's cells ([`split`]), made one at a
    /// time before the clock starts, so the connect phase is untimed, and
    /// reported as [`LoadReport::split`]. `None` (every gate-run row)
    /// connects each connection on its own thread as the load starts,
    /// wherever the kernel puts it.
    pub cell_split: Option<CellSplit>,
    /// The document verbs instead of the string ones: each write is
    /// `JSON.SET key $ <value>`, the value a JSON string of `value_size`
    /// bytes, and each read `JSON.GET key`.
    pub json: bool,
    /// An open loop around an episode of unknown length: the leg ends when
    /// this is raised, at `duration` at the latest, and
    /// [`LoadReport::samples`] keeps every slot, so the caller reads the
    /// ones inside its episode.
    pub episode: Option<Arc<AtomicBool>>,
}

/// One slot of an open loop kept whole.
#[derive(Clone, Copy, Debug)]
pub struct Sample {
    /// When the schedule asked for it.
    pub intended: Instant,
    /// From there to its reply; of a slot a full pipeline skipped, to the
    /// reply that freed the pipeline: the least it would have waited.
    pub micros: u64,
}

/// The command fill mode sends per key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FillOp {
    Set,
    Del,
}

/// Effective scheduling policy, retained even when a leg has no samples.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LoadMode {
    #[default]
    ClosedLoop,
    OpenLoop {
        target_ops_per_sec: NonZeroU64,
    },
}

impl LoadSpec {
    fn mode(&self) -> LoadMode {
        match self.target_ops_per_sec.and_then(NonZeroU64::new) {
            Some(target_ops_per_sec) if self.fill.is_none() => {
                LoadMode::OpenLoop { target_ops_per_sec }
            }
            _ => LoadMode::ClosedLoop,
        }
    }
}

impl Default for LoadSpec {
    fn default() -> LoadSpec {
        LoadSpec {
            host: "127.0.0.1".into(),
            port: 6379,
            conns: 64,
            pipeline: 16,
            duration: Duration::from_secs(10),
            set_weight: 1,
            get_weight: 10,
            keys: 1_000_000,
            key_prefix: "key:".into(),
            key_size: 16,
            value_size: 64,
            seed: 0xC0FFEE,
            warmup: Duration::from_secs(1),
            fill: None,
            fill_from: 0,
            fill_op: FillOp::Set,
            ttl_range_ms: None,
            pxat_ms: None,
            setup: Vec::new(),
            target_ops_per_sec: None,
            cell_split: None,
            json: false,
            episode: None,
        }
    }
}

/// Distinct error-reply texts retained per report. Bounded so a
/// pathological server cannot balloon a soak leg's memory; 8 distinct
/// strings has always been enough to name every refusal class in play
/// (the 20260807 soak had exactly one across 31 M errors).
const ERROR_SAMPLE_CAP: usize = 8;

#[derive(Clone, Debug, Default)]
pub struct LoadReport {
    pub mode: LoadMode,
    /// Successful measured replies; refusals never contribute to throughput.
    pub ops: u64,
    pub errors: u64,
    pub warmup_errors: u64,
    pub error_p50_us: u64,
    pub error_p99_us: u64,
    pub error_p999_us: u64,
    pub error_max_us: u64,
    /// The subset of `errors` that are `-BUSY` typed retryable refusals
    /// (admission backpressure). A leg with only BUSY refusals is a
    /// different fact than one with `-ERR`s — the 20260807 soak's 31 M
    /// unclassified errors took a post-hoc repro to diagnose.
    pub busy_retryable: u64,
    /// RESP nil replies (`$-1`) — client-side GET misses (M4-S20: the
    /// cache-leg hit-rate proxy that no INFO scrape can mix up across
    /// concurrently loaded namespaces).
    pub nils: u64,
    /// First few distinct error-reply lines observed (capped).
    pub error_samples: Vec<String>,
    pub elapsed_s: f64,
    pub ops_per_sec: f64,
    pub p50_us: u64,
    pub p99_us: u64,
    pub p999_us: u64,
    pub p9999_us: u64,
    pub max_us: u64,
    /// Exact mean of the leg's latencies — disclosed beside the
    /// percentiles (never a gate input on its own).
    pub mean_us: f64,
    /// M4.5-S40 (stall attribution): the `max_us` sample's three
    /// instants in seconds after warmup — its *intended* send (the slot,
    /// what the latency is measured from), its *actual* send, and its
    /// completion — so a server-side timeline is read over the interval
    /// the request was really outstanding, not a window around one
    /// stamp; and the per-second maxima over the leg (index = whole
    /// seconds after the warmup, by actual send), so an isolated event
    /// is seen as one.
    pub max_intended_at_s: f64,
    pub max_sent_at_s: f64,
    pub max_done_at_s: f64,
    pub max_per_second: Vec<u64>,
    /// Offered-rate accounting inside the measured window (0 on a closed
    /// loop): schedule slots offered = `sent + skipped_pipeline_full`;
    /// a skipped slot is one that came due while the connection's
    /// pipeline was full (the request was never sent — the achieved rate
    /// falls by it, no later request carries its wait).
    pub offered: u64,
    pub sent: u64,
    pub skipped_pipeline_full: u64,
    /// The connections each cell held, under [`LoadSpec::cell_split`].
    pub split: Option<Split>,
    /// Every slot of a leg with an [`LoadSpec::episode`], its warm-up's too.
    pub samples: Vec<Sample>,
}

/// One in-flight request's instants: the schedule slot it was sent for
/// (latency counts from here) and when it actually left. Equal on a
/// closed loop.
#[derive(Copy, Clone, Debug)]
pub(crate) struct SentAt {
    pub(crate) intended: Instant,
    pub(crate) sent: Instant,
}

/// Whole schedule slots in `[from, now]` — the slots a full pipeline let
/// pass; at least one when `now >= from`.
pub(crate) fn slots_elapsed(from: Instant, now: Instant, interval: Duration) -> u64 {
    debug_assert!(now >= from);
    (now.duration_since(from).as_nanos() / interval.as_nanos().max(1)) as u64 + 1
}

/// How many of `count` consecutive slots starting at `first` fall at or
/// after `window_start` — the skipped slots inside the measured window.
pub(crate) fn slots_in_window(
    first: Instant,
    interval: Duration,
    count: u64,
    window_start: Instant,
) -> u64 {
    if first >= window_start {
        return count;
    }
    let before = window_start.duration_since(first).as_nanos().div_ceil(interval.as_nanos().max(1));
    count.saturating_sub(before as u64)
}

struct ConnResult {
    ops: u64,
    errors: u64,
    warmup_errors: u64,
    busy: u64,
    nils: u64,
    error_samples: Vec<String>,
    hist_us: FineHistogram,
    error_hist_us: FineHistogram,
    max_us: u64,
    max_intended_at_s: f64,
    max_sent_at_s: f64,
    max_done_at_s: f64,
    max_per_second: Vec<u64>,
    sent: u64,
    skipped_pipeline_full: u64,
    samples: Option<Vec<Sample>>,
}

/// A write of `key`: `SET`, or `JSON.SET key $ value` under the document verbs.
fn write_command(json: bool, key: &[u8], value: &[u8]) -> Vec<u8> {
    if json {
        encode_command(&[b"JSON.SET", key, b"$", value])
    } else {
        encode_command(&[b"SET", key, value])
    }
}

/// A read of `key`: `GET`, or `JSON.GET key` under the document verbs.
fn read_command(json: bool, key: &[u8]) -> Vec<u8> {
    if json { encode_command(&[b"JSON.GET", key]) } else { encode_command(&[b"GET", key]) }
}

pub(crate) fn make_key(spec: &LoadSpec, index: u64) -> Vec<u8> {
    let digits = spec.key_size.saturating_sub(spec.key_prefix.len()).max(1);
    format!("{}{:0digits$}", spec.key_prefix, index, digits = digits).into_bytes()
}

fn run_conn(
    spec: &LoadSpec,
    conn_index: usize,
    placed: Option<TcpStream>,
    warmup_end: Instant,
    deadline: Instant,
) -> Result<ConnResult, String> {
    let mut stream = match placed {
        Some(stream) => stream,
        None => connect(&spec.host, spec.port)?,
    };
    for command in &spec.setup {
        let argv: Vec<&[u8]> = command.iter().map(Vec::as_slice).collect();
        let reply = crate::resp::request(&mut stream, &argv)?;
        if reply.starts_with(b"-") {
            return Err(format!(
                "setup command {:?} failed: {}",
                String::from_utf8_lossy(&command[0]),
                String::from_utf8_lossy(&reply)
            ));
        }
    }
    let mut rng = SplitMix64::new(spec.seed ^ (0xB0A7 + conn_index as u64));
    let value = if spec.json {
        let mut quoted = vec![b'x'; spec.value_size.max(2)];
        let last = quoted.len() - 1;
        (quoted[0], quoted[last]) = (b'"', b'"');
        quoted
    } else {
        vec![0xABu8; spec.value_size]
    };
    let samples = spec.episode.is_some().then(Vec::new);
    let mut result = ConnResult { samples, ..ConnResult::new(spec.duration) };

    // Fill mode: a partitioned range, exactly once, pipelined.
    let mut fill_range = spec.fill.map(|total| {
        let per = total / spec.conns as u64;
        let start = per * conn_index as u64;
        let end = if conn_index == spec.conns - 1 { total } else { start + per };
        spec.fill_from + start..spec.fill_from + end
    });

    let mut inflight: VecDeque<SentAt> = VecDeque::with_capacity(spec.pipeline);
    let mut rx: Vec<u8> = Vec::with_capacity(64 * 1024);
    let mut rx_at = 0usize;
    let mut tx: Vec<u8> = Vec::with_capacity(16 * 1024);
    let mut chunk = [0u8; 64 * 1024];
    let mut done_sending = false;
    // Offered-rate schedule (ADR-0088 D7): this connection's share of
    // the target, staggered by index so the fleet does not send in
    // lockstep; `None` = closed loop.
    let pace = match spec.mode() {
        LoadMode::ClosedLoop => None,
        LoadMode::OpenLoop { target_ops_per_sec } => {
            let per_conn = target_ops_per_sec.get() as f64 / spec.conns.max(1) as f64;
            Some(Duration::from_secs_f64(1.0 / per_conn))
        }
    };
    let mut next_send_at = pace.map_or(Instant::now(), |interval| {
        Instant::now() + interval.mul_f64(conn_index as f64 / spec.conns.max(1) as f64)
    });
    // Set when the sender stopped on a full pipeline: every slot that
    // comes due before a reply frees it is skipped, never sent late
    // (the contract — a catch-up burst exceeds the offered rate and
    // stamps the skipped slots' wait onto requests sent afterwards).
    let mut blocked_full = false;

    loop {
        // Top up the pipeline.
        tx.clear();
        while inflight.len() < spec.pipeline && !done_sending {
            if let Some(interval) = pace
                && fill_range.is_none()
            {
                let now = Instant::now();
                let over = spec.episode.as_ref().is_some_and(|over| over.load(Relaxed));
                if over || now >= deadline {
                    done_sending = true;
                    break;
                }
                if blocked_full {
                    blocked_full = false;
                    if now >= next_send_at {
                        let missed = slots_elapsed(next_send_at, now, interval);
                        result.skipped_pipeline_full +=
                            slots_in_window(next_send_at, interval, missed, warmup_end);
                        result.keep_skipped(next_send_at, interval, missed, now);
                        next_send_at += Duration::from_nanos(interval.as_nanos() as u64 * missed);
                    }
                }
                if now < next_send_at {
                    if inflight.is_empty() {
                        // Nothing to wait on: idle until the slot.
                        #[allow(clippy::disallowed_methods)] // bench pacing, not cell code
                        std::thread::sleep(next_send_at - now);
                    } else {
                        break; // replies first; the slot is still ahead
                    }
                }
                let key = make_key(spec, rng.next_u64() % spec.keys);
                let total = spec.set_weight + spec.get_weight;
                if rng.next_u64() % total < spec.set_weight {
                    tx.extend_from_slice(&write_command(spec.json, &key, &value));
                } else {
                    tx.extend_from_slice(&read_command(spec.json, &key));
                }
                // Latency from the *intended* instant (a late wake-up
                // is queueing and counts); the actual instant rides
                // beside it for the timeline a maximum is read against.
                let intended = next_send_at;
                inflight.push_back(SentAt { intended, sent: Instant::now() });
                if intended >= warmup_end {
                    result.sent += 1;
                }
                next_send_at += interval;
                continue;
            }
            match &mut fill_range {
                Some(range) => match range.next() {
                    Some(i) => {
                        let key = make_key(spec, i);
                        if spec.fill_op == FillOp::Del {
                            tx.extend_from_slice(&encode_command(&[b"DEL", &key]));
                        } else if let Some(at) = spec.pxat_ms {
                            let at = at.to_string();
                            tx.extend_from_slice(&encode_command(&[
                                b"SET",
                                &key,
                                &value,
                                b"PXAT",
                                at.as_bytes(),
                            ]));
                        } else {
                            tx.extend_from_slice(&write_command(spec.json, &key, &value));
                        }
                    }
                    None => {
                        done_sending = true;
                        break;
                    }
                },
                None => {
                    if Instant::now() >= deadline {
                        done_sending = true;
                        break;
                    }
                    let key = make_key(spec, rng.next_u64() % spec.keys);
                    let total = spec.set_weight + spec.get_weight;
                    if rng.next_u64() % total < spec.set_weight {
                        if let Some((lo, hi)) = spec.ttl_range_ms {
                            let px = (lo + rng.next_u64() % (hi - lo).max(1)).to_string();
                            tx.extend_from_slice(&encode_command(&[
                                b"SET",
                                &key,
                                &value,
                                b"PX",
                                px.as_bytes(),
                            ]));
                        } else {
                            tx.extend_from_slice(&write_command(spec.json, &key, &value));
                        }
                    } else {
                        tx.extend_from_slice(&read_command(spec.json, &key));
                    }
                }
            }
            let now = Instant::now();
            inflight.push_back(SentAt { intended: now, sent: now });
        }
        if !tx.is_empty() {
            stream.write_all(&tx).map_err(|e| format!("write: {e}"))?;
        }
        if inflight.is_empty() {
            break; // deadline passed and everything drained
        }

        // Read replies; record latency per completed frame. On the
        // offered schedule a pipeline with room reads only until its
        // next slot is due (a reply is not what the schedule waits
        // for); a full pipeline reads until a reply frees a slot, and
        // the slots that come due meanwhile are skipped above.
        let full = inflight.len() >= spec.pipeline;
        blocked_full = full && pace.is_some() && !done_sending;
        let wait = if full || done_sending || pace.is_none() {
            None
        } else {
            Some(
                next_send_at
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_micros(1)),
            )
        };
        stream.set_read_timeout(wait).map_err(|e| format!("read timeout: {e}"))?;
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e)
                if wait.is_some()
                    && matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                continue; // the slot is due; send, then read again
            }
            Err(e) => return Err(format!("read: {e}")),
        };
        if n == 0 {
            return Err("server closed connection under load".into());
        }
        rx.extend_from_slice(&chunk[..n]);
        while let Some(end) = reply_len(&rx[rx_at..]) {
            let sent = inflight.pop_front().ok_or("reply without a request")?;
            result.record_reply(&rx[rx_at..rx_at + end], sent, warmup_end, Instant::now());
            rx_at += end;
            if inflight.is_empty() {
                break;
            }
        }
        if rx_at > 0 {
            rx.drain(..rx_at);
            rx_at = 0;
        }
    }
    Ok(result)
}

impl ConnResult {
    /// The result of a connection that has read nothing of `duration`.
    fn new(duration: Duration) -> ConnResult {
        ConnResult {
            ops: 0,
            errors: 0,
            warmup_errors: 0,
            busy: 0,
            nils: 0,
            error_samples: Vec::new(),
            hist_us: FineHistogram::new(),
            error_hist_us: FineHistogram::new(),
            max_us: 0,
            max_intended_at_s: 0.0,
            max_sent_at_s: 0.0,
            max_done_at_s: 0.0,
            max_per_second: vec![0; duration.as_secs() as usize + 2],
            sent: 0,
            skipped_pipeline_full: 0,
            samples: None,
        }
    }

    fn keep_skipped(&mut self, first: Instant, interval: Duration, count: u64, freed: Instant) {
        let Some(samples) = &mut self.samples else { return };
        let slots = std::iter::successors(Some(first), |slot| Some(*slot + interval));
        samples.extend(slots.take(count as usize).map(|intended| Sample {
            intended,
            micros: freed.saturating_duration_since(intended).as_micros() as u64,
        }));
    }

    fn record_reply(&mut self, reply: &[u8], at: SentAt, warmup_end: Instant, done: Instant) {
        let error = reply.first() == Some(&b'-');
        if let Some(samples) = self.samples.as_mut().filter(|_| !error) {
            let micros = done.duration_since(at.intended).as_micros() as u64;
            samples.push(Sample { intended: at.intended, micros });
        }
        if error && self.error_samples.len() < ERROR_SAMPLE_CAP {
            let text = String::from_utf8_lossy(reply).trim_end().to_string();
            if !self.error_samples.contains(&text) {
                self.error_samples.push(text);
            }
        }
        if at.intended < warmup_end {
            self.warmup_errors += u64::from(error);
            return;
        }
        let micros = done.duration_since(at.intended).as_micros() as u64;
        if error {
            self.errors += 1;
            self.busy += u64::from(reply.starts_with(b"-BUSY ") || reply == b"-BUSY\r\n");
            self.error_hist_us.record(micros);
            return;
        }
        self.ops += 1;
        self.hist_us.record(micros);
        self.nils += u64::from(reply == b"$-1\r\n");
        let since = at.sent.duration_since(warmup_end);
        if micros > self.max_us {
            self.max_us = micros;
            self.max_intended_at_s = at.intended.duration_since(warmup_end).as_secs_f64();
            self.max_sent_at_s = since.as_secs_f64();
            self.max_done_at_s = done.duration_since(warmup_end).as_secs_f64();
        }
        if let Some(slot) = self.max_per_second.get_mut(since.as_secs() as usize) {
            *slot = (*slot).max(micros);
        }
    }
}

impl LoadReport {
    /// `-BUSY` replies, percent of every reply the leg measured.
    pub(crate) fn refused_pct(&self) -> f64 {
        self.busy_retryable as f64 * 100.0 / (self.ops + self.errors).max(1) as f64
    }

    pub(crate) fn require_no_errors(&self) -> Result<(), String> {
        if self.errors == 0 && self.warmup_errors == 0 {
            return Ok(());
        }
        let first = self.error_samples.first().map(String::as_str).unwrap_or("none sampled");
        Err(format!(
            "{} error replies under load ({} BUSY-retryable; {} warmup errors; \
             first sample: {first})",
            self.errors, self.busy_retryable, self.warmup_errors
        ))
    }
}

/// Gate legs, including fills, cannot consume refused work (ADR-0137).
pub(crate) fn run_checked(spec: &LoadSpec) -> Result<LoadReport, String> {
    spec.connections()?.run_checked()
}

/// Runs the load and merges per-connection results.
pub fn run(spec: &LoadSpec) -> Result<LoadReport, String> {
    spec.connections()?.run()
}

/// A load's connections before its clock starts: under
/// [`LoadSpec::cell_split`] every one made and placed over the cells, else
/// none yet, each connecting on its own thread as the load starts. A caller
/// that times the load from outside reads its clock after these, so the
/// placement falls outside its window as it falls outside the report's.
pub(crate) struct Connections<'a> {
    spec: &'a LoadSpec,
    /// One entry a connection: its placed stream, or `None` to connect.
    streams: Vec<Option<TcpStream>>,
    split: Option<Split>,
}

impl LoadSpec {
    /// This load's connections, placed when it asks; see [`Connections`].
    pub(crate) fn connections(&self) -> Result<Connections<'_>, String> {
        let Some(cell_split) = self.cell_split else {
            let streams = (0..self.conns).map(|_| None).collect();
            return Ok(Connections { spec: self, streams, split: None });
        };
        let placed = connect_split(&self.host, self.port, self.conns, cell_split)
            .map_err(|e| format!("placing the connections over the cells: {e}"))?;
        let streams = placed.streams.into_iter().map(Some).collect();
        Ok(Connections { spec: self, streams, split: Some(placed.split) })
    }
}

impl Connections<'_> {
    /// [`Connections::run`], refusing a load that met an error reply.
    pub(crate) fn run_checked(self) -> Result<LoadReport, String> {
        let report = self.run()?;
        report.require_no_errors()?;
        Ok(report)
    }

    /// Runs the load on these connections and merges per-connection results.
    pub(crate) fn run(self) -> Result<LoadReport, String> {
        let Connections { spec, streams, split } = self;
        Ok(merge(spec, split, run_streams(spec, streams)?))
    }
}

/// Every connection's thread, from one clock: the warm-up, then the window.
fn run_streams(
    spec: &LoadSpec,
    streams: Vec<Option<TcpStream>>,
) -> Result<(Duration, Vec<ConnResult>), String> {
    let started = Instant::now();
    let warmup = if spec.fill.is_some() { Duration::ZERO } else { spec.warmup };
    let warmup_end = started + warmup;
    let deadline = warmup_end + spec.duration;
    let results: Vec<Result<ConnResult, String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = streams
            .into_iter()
            .enumerate()
            .map(|(i, stream)| scope.spawn(move || run_conn(spec, i, stream, warmup_end, deadline)))
            .collect();
        handles.into_iter().map(|h| h.join().expect("load conn thread")).collect()
    });
    let elapsed = started.elapsed().saturating_sub(warmup);
    Ok((elapsed, results.into_iter().collect::<Result<_, _>>()?))
}

/// The connections' results as one report over the window's `elapsed`.
fn merge(
    spec: &LoadSpec,
    split: Option<Split>,
    (elapsed, conns): (Duration, Vec<ConnResult>),
) -> LoadReport {
    let mut report = LoadReport {
        mode: spec.mode(),
        elapsed_s: elapsed.as_secs_f64(),
        split,
        ..Default::default()
    };
    let mut hist = FineHistogram::new();
    let mut error_hist = FineHistogram::new();
    for conn in conns {
        report.ops += conn.ops;
        report.errors += conn.errors;
        report.warmup_errors += conn.warmup_errors;
        error_hist.merge(&conn.error_hist_us);
        report.busy_retryable += conn.busy;
        report.nils += conn.nils;
        for sample in conn.error_samples {
            if report.error_samples.len() < ERROR_SAMPLE_CAP
                && !report.error_samples.contains(&sample)
            {
                report.error_samples.push(sample);
            }
        }
        hist.merge(&conn.hist_us);
        report.samples.extend(conn.samples.into_iter().flatten());
        report.sent += conn.sent;
        report.skipped_pipeline_full += conn.skipped_pipeline_full;
        if conn.max_us > report.max_us || report.max_per_second.is_empty() {
            report.max_us = conn.max_us;
            report.max_intended_at_s = conn.max_intended_at_s;
            report.max_sent_at_s = conn.max_sent_at_s;
            report.max_done_at_s = conn.max_done_at_s;
        }
        if report.max_per_second.len() < conn.max_per_second.len() {
            report.max_per_second.resize(conn.max_per_second.len(), 0);
        }
        for (slot, m) in report.max_per_second.iter_mut().zip(&conn.max_per_second) {
            *slot = (*slot).max(*m);
        }
    }
    report.offered = report.sent + report.skipped_pipeline_full;
    report.ops_per_sec = report.ops as f64 / report.elapsed_s;
    report.error_p50_us = error_hist.percentile(50.0);
    report.error_p99_us = error_hist.percentile(99.0);
    report.error_p999_us = error_hist.percentile(99.9);
    report.error_max_us = error_hist.max();
    report.p50_us = hist.percentile(50.0);
    report.p99_us = hist.percentile(99.0);
    report.p999_us = hist.percentile(99.9);
    report.p9999_us = hist.percentile(99.99);
    report.max_us = hist.max();
    report.mean_us = hist.mean();
    report
}

pub fn render(report: &LoadReport) -> String {
    let mode = match report.mode {
        LoadMode::ClosedLoop => "closed-loop",
        LoadMode::OpenLoop { .. } => "open-loop",
    };
    let mut out = format!(
        "mode = {mode}\nops = {}\nerrors = {}\nbusy_retryable = {}\n\
         elapsed_s = {:.3}\nops_per_sec = {:.0}\n\
         p50_us = {}\np99_us = {}\np999_us = {}\np9999_us = {}\nmax_us = {}\n",
        report.ops,
        report.errors,
        report.busy_retryable,
        report.elapsed_s,
        report.ops_per_sec,
        report.p50_us,
        report.p99_us,
        report.p999_us,
        report.p9999_us,
        report.max_us
    );
    out.push_str(&format!(
        "replies = {}\nwarmup_errors = {}\nlatency_population = successful-replies\n\
         error_p50_us = {}\nerror_p99_us = {}\nerror_p999_us = {}\nerror_max_us = {}\n",
        report.ops + report.errors,
        report.warmup_errors,
        report.error_p50_us,
        report.error_p99_us,
        report.error_p999_us,
        report.error_max_us
    ));
    if let LoadMode::OpenLoop { target_ops_per_sec } = report.mode {
        out.push_str(&format!(
            "target_ops_per_sec = {target_ops_per_sec}\n\
             offered = {}\nsent = {}\nskipped_pipeline_full = {}\n",
            report.offered, report.sent, report.skipped_pipeline_full
        ));
    }
    for sample in &report.error_samples {
        out.push_str(&format!("error_sample = {sample}\n"));
    }
    if let Some(split) = &report.split {
        out.push_str(&format!("split = {}\n", split_line(split)));
    }
    out
}

/// A split and the rule's word on it: `32/32 even`, or `24/40 VOID: …`
/// naming the first cell off its share.
pub fn split_line(split: &Split) -> String {
    match split.uneven() {
        None => format!("{split} even"),
        Some(uneven) => format!("{split} VOID: {uneven}"),
    }
}

/// `--cells N` places the connections over the node's `N` cells, balanced;
/// `--no-balance` with it keeps each where the kernel puts it.
fn cell_split_flags(flags: &Flags) -> Result<Option<CellSplit>, String> {
    let placement = if flags.bool("no-balance") { Placement::Observe } else { Placement::Balance };
    let Some(cells) = flags.get("cells") else {
        if placement == Placement::Observe {
            return Err("--no-balance needs --cells".into());
        }
        return Ok(None);
    };
    let cells: usize = cells.parse().map_err(|e| format!("--cells: {e}"))?;
    let cells = NonZeroUsize::new(cells).ok_or("--cells is at least 1")?;
    Ok(Some(CellSplit { cells, placement }))
}

/// `inf-bench load`'s flags: the ones that take no value, then every one.
const LOAD_FLAGS: (&[&str], &[&str]) = (
    &["no-balance"],
    &[
        "host",
        "port",
        "conns",
        "pipeline",
        "duration",
        "mix",
        "keys",
        "key-prefix",
        "key-size",
        "value-size",
        "seed",
        "fill",
        "out",
        // M2-S22: one space-separated command every connection sends
        // (error-checked, untimed) before the load — e.g.
        // `--setup "INF.NS USE soak_es"` for durable-namespace legs.
        "setup",
        "cells",
        "no-balance",
    ],
);

/// `inf-bench load` CLI.
pub fn cmd_load(args: &[String]) -> Result<(), String> {
    let flags = Flags::parse(args, LOAD_FLAGS.0, LOAD_FLAGS.1)?;
    let mut spec = LoadSpec { cell_split: cell_split_flags(&flags)?, ..LoadSpec::default() };
    spec.host = flags.str_or("host", &spec.host);
    if let Some(v) = flags.get("port") {
        spec.port = v.parse().map_err(|e| format!("--port: {e}"))?;
    }
    if let Some(v) = flags.get("conns") {
        spec.conns = v.parse().map_err(|e| format!("--conns: {e}"))?;
    }
    if let Some(v) = flags.get("pipeline") {
        spec.pipeline = v.parse().map_err(|e| format!("--pipeline: {e}"))?;
    }
    if let Some(v) = flags.get("duration") {
        spec.duration = Duration::from_secs(v.parse().map_err(|e| format!("--duration: {e}"))?);
    }
    if let Some(v) = flags.get("mix") {
        let (set, get) = v.split_once(':').ok_or("--mix wants SET:GET, e.g. 1:10")?;
        spec.set_weight = set.parse().map_err(|e| format!("--mix: {e}"))?;
        spec.get_weight = get.parse().map_err(|e| format!("--mix: {e}"))?;
    }
    if let Some(v) = flags.get("keys") {
        spec.keys = v.parse().map_err(|e| format!("--keys: {e}"))?;
    }
    spec.key_prefix = flags.str_or("key-prefix", &spec.key_prefix);
    if let Some(v) = flags.get("key-size") {
        spec.key_size = v.parse().map_err(|e| format!("--key-size: {e}"))?;
    }
    if let Some(v) = flags.get("value-size") {
        spec.value_size = v.parse().map_err(|e| format!("--value-size: {e}"))?;
    }
    if let Some(v) = flags.get("seed") {
        spec.seed = v.parse().map_err(|e| format!("--seed: {e}"))?;
    }
    if let Some(v) = flags.get("fill") {
        spec.fill = Some(v.parse().map_err(|e| format!("--fill: {e}"))?);
    }
    if let Some(v) = flags.get("setup") {
        let cmd: Vec<Vec<u8>> = v.split_whitespace().map(|w| w.as_bytes().to_vec()).collect();
        if cmd.is_empty() {
            return Err("--setup: empty command".into());
        }
        spec.setup = vec![cmd];
    }

    let report = run(&spec)?;
    let rendered = render(&report);
    print!("{rendered}");
    if let Some(path) = flags.get("out") {
        std::fs::write(path, rendered).map_err(|e| format!("--out {path}: {e}"))?;
    }
    report.require_no_errors()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_always_disclose_closed_loop() {
        let output = render(&LoadReport::default());
        assert!(output.lines().any(|line| line == "mode = closed-loop"), "{output}");
        assert!(!output.contains("target_ops_per_sec"));
    }

    #[test]
    fn reports_disclose_open_loop_target_and_accounting() {
        for (sent, skipped) in [(0, 0), (7, 0), (7, 3)] {
            let report = LoadReport {
                mode: LoadMode::OpenLoop { target_ops_per_sec: NonZeroU64::new(12_345).unwrap() },
                offered: sent + skipped,
                sent,
                skipped_pipeline_full: skipped,
                ..Default::default()
            };
            let output = render(&report);
            for expected in [
                "mode = open-loop".to_owned(),
                "target_ops_per_sec = 12345".to_owned(),
                format!("offered = {}", sent + skipped),
                format!("sent = {sent}"),
                format!("skipped_pipeline_full = {skipped}"),
            ] {
                assert!(
                    output.lines().any(|line| line == expected),
                    "missing {expected}: {output}"
                );
            }
        }
    }

    /// A slot of an episode is one sample: a reply's wait from its slot, a
    /// skipped slot's until the pipeline was free, and no error's.
    #[test]
    fn an_episode_keeps_every_slot_and_its_wait() {
        let (from, ms) = (Instant::now(), Duration::from_millis);
        let of = |samples: Option<Vec<Sample>>| ConnResult { samples, ..ConnResult::new(ms(0)) };
        let slot = |at| SentAt { intended: from + ms(at), sent: from + ms(at) };
        let (mut first, mut second) = (of(Some(Vec::new())), of(Some(Vec::new())));
        first.record_reply(b"+OK\r\n", slot(1), from, from + ms(4));
        first.keep_skipped(from + ms(2), ms(3), 2, from + ms(9));
        first.record_reply(b"-BUSY\r\n", slot(8), from, from + ms(9));
        second.record_reply(b"$1\r\nx\r\n", slot(3), from, from + ms(5));
        let mut without = of(None);
        without.record_reply(b"+OK\r\n", slot(1), from, from + ms(4));
        without.keep_skipped(from, ms(1), 2, from + ms(9));
        let report = merge(&LoadSpec::default(), None, (ms(1), vec![first, second, without]));
        let read: Vec<(Duration, u64)> =
            report.samples.iter().map(|one| (one.intended - from, one.micros)).collect();
        assert_eq!(read, [(ms(1), 3_000), (ms(2), 7_000), (ms(5), 4_000), (ms(3), 2_000)]);
    }

    /// The slots that come due while a reply is out are samples too: none is
    /// missing between the two requests a held pipeline let through.
    #[test]
    fn an_episode_keeps_the_slots_a_held_reply_skips() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("address").port();
        let over = Arc::new(AtomicBool::new(false));
        let raise = Arc::clone(&over);
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut chunk = [0; 4_096];
            for last in [false, true] {
                assert!(stream.read(&mut chunk).expect("a request") > 0);
                #[allow(clippy::disallowed_methods)] // the stub's own thread
                std::thread::sleep(Duration::from_millis(20));
                raise.store(last, Relaxed);
                stream.write_all(b"+OK\r\n").expect("a reply");
            }
        });
        let spec = LoadSpec {
            port,
            conns: 1,
            pipeline: 1,
            set_weight: 1,
            get_weight: 0,
            warmup: Duration::ZERO,
            target_ops_per_sec: Some(1_000),
            duration: Duration::from_secs(3_600),
            episode: Some(over),
            ..LoadSpec::default()
        };
        let mut report = run(&spec).expect("a load");
        server.join().expect("server");
        assert_eq!((report.ops, report.sent), (2, 2));
        assert_eq!(report.samples.len() as u64, 2 + report.skipped_pipeline_full);
        report.samples.sort_unstable_by_key(|one| one.intended);
        let apart = |two: &[Sample]| two[1].intended - two[0].intended;
        assert!(report.samples.len() > 2, "a slot came due under the held reply");
        assert!(report.samples.windows(2).all(|two| apart(two) == Duration::from_millis(1)));
    }

    /// An episode over before its load's first slot sends nothing, however
    /// long the load was given.
    #[test]
    fn an_episode_over_ends_its_load() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let spec = LoadSpec {
            port: listener.local_addr().expect("address").port(),
            conns: 1,
            target_ops_per_sec: Some(1),
            duration: Duration::from_secs(3_600),
            episode: Some(Arc::new(AtomicBool::new(true))),
            ..LoadSpec::default()
        };
        let report = run(&spec).expect("a load");
        assert_eq!((report.ops, report.sent, report.samples.len()), (0, 0, 0));
    }

    #[test]
    fn empty_load_legs_retain_effective_mode() {
        for (target, fill, expected) in [
            (None, None, LoadMode::ClosedLoop),
            (Some(0), None, LoadMode::ClosedLoop),
            (Some(10), Some(0), LoadMode::ClosedLoop),
            (
                Some(10),
                None,
                LoadMode::OpenLoop { target_ops_per_sec: NonZeroU64::new(10).unwrap() },
            ),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let spec = LoadSpec {
                port: listener.local_addr().unwrap().port(),
                conns: 1,
                duration: Duration::ZERO,
                warmup: Duration::ZERO,
                fill,
                target_ops_per_sec: target,
                ..Default::default()
            };
            // Empty legs establish their connection but send no requests.
            let report = run(&spec).unwrap();
            assert_eq!(report.ops, 0);
            assert_eq!(report.offered, 0);
            assert_eq!(report.mode, expected);
            assert_eq!(report.split, None, "an unplaced leg reads no split");
            assert!(!render(&report).contains("split"));
        }
    }

    /// Every row that does not ask is unplaced: each connection connects
    /// on its own thread as the load starts.
    #[test]
    fn the_default_leg_places_nothing() {
        assert_eq!(LoadSpec::default().cell_split, None);
    }

    /// A placed leg carries its split into the report and the rendered
    /// lines: even when balanced, `VOID` and the cell off its share when
    /// the kernel's skewed draw is only observed.
    #[test]
    fn a_placed_leg_reports_its_split() {
        let skewed = |index: usize| usize::from(index.is_multiple_of(4));
        for (placement, held, line) in [
            (Placement::Balance, [4, 4], "split = 4/4 even"),
            (
                Placement::Observe,
                [6, 2],
                "split = 6/2 VOID: cell 0 holds 6 connections, its share is 4",
            ),
        ] {
            let spec = LoadSpec {
                port: split::scripted_node(2, skewed),
                conns: 8,
                duration: Duration::ZERO,
                warmup: Duration::ZERO,
                cell_split: Some(CellSplit { cells: NonZeroUsize::new(2).unwrap(), placement }),
                ..Default::default()
            };
            let report = run(&spec).unwrap();
            assert_eq!(report.split, Split::new(held.to_vec()));
            assert!(
                render(&report).lines().any(|rendered| rendered == line),
                "{}",
                render(&report)
            );
        }
    }

    #[test]
    fn the_cell_flags_parse_to_a_placement() {
        let parse = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(ToString::to_string).collect();
            let flags = Flags::parse(&args, LOAD_FLAGS.0, LOAD_FLAGS.1).unwrap();
            cell_split_flags(&flags)
        };
        let two = NonZeroUsize::new(2).unwrap();
        assert_eq!(parse(&[]), Ok(None));
        let balanced = CellSplit { cells: two, placement: Placement::Balance };
        assert_eq!(parse(&["--cells", "2"]), Ok(Some(balanced)));
        let observed = CellSplit { cells: two, placement: Placement::Observe };
        assert_eq!(parse(&["--cells", "2", "--no-balance"]), Ok(Some(observed)));
        assert!(parse(&["--no-balance"]).is_err(), "no cells to observe");
        assert!(parse(&["--cells", "0"]).is_err());
    }

    /// The skip rule's arithmetic: a pipeline freed `now` skips every
    /// slot from the one that was due up to `now` (inclusive of a slot
    /// exactly at `now`), and only the slots inside the measured window
    /// are counted.
    #[test]
    fn skipped_slots_are_counted_from_the_due_slot_and_inside_the_window() {
        let interval = Duration::from_micros(320);
        let t0 = Instant::now();
        // Due 1 ms ago: slots at 0, 320, 640, 960 µs have passed — four.
        assert_eq!(slots_elapsed(t0, t0 + Duration::from_micros(1_000), interval), 4);
        // Due exactly now: one slot.
        assert_eq!(slots_elapsed(t0, t0, interval), 1);
        // Window starts at 500 µs: of the four slots, 640 and 960 are in it.
        assert_eq!(slots_in_window(t0, interval, 4, t0 + Duration::from_micros(500)), 2);
        // Window starts at the first slot or before it: all of them.
        assert_eq!(slots_in_window(t0, interval, 4, t0), 4);
        // Window starts after every slot: none.
        assert_eq!(slots_in_window(t0, interval, 4, t0 + Duration::from_secs(1)), 0);
    }
}

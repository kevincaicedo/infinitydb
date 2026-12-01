//! A tiered write above an empty staging ring is refused, never parked.
//!
//! A tiered namespace's inline values run up to its `BLOB-THRESHOLD`, which
//! its memory ring bounds and the log's staging ring does not (ADR-0102 D2),
//! so a value between the two is legal to the store and holds no frame. No
//! release ever makes room for it: the admission answers `Oversized` and the
//! client reads the refusal (ADR-0221 D3).
//!
//! Four writers meet it, each at its own whole worst case: `SET` over a key
//! that is not there, the shadow write (a plain `SET` over a cold key, whose
//! admission counts the record alone), `APPEND`, and `MSET`, whose pairs are
//! judged before the first applies. Each runs at its limit less one, at its
//! limit, one past it, and at the threshold less one.
//!
//! Oracles: every command answers within ten virtual seconds; a value at the
//! limit is applied and logged, one past it is refused with nothing applied
//! and no record staged; the connection's next command answers; and the state
//! a cut recovers is the client's model, key for key. The limits are taken
//! from the record format, never from the admission.
//!
//! Engagement: the shadow leg's admitted values each open a ticket.

use super::*;

/// Beside these segments the harness rule gives a ring of 30 KiB.
const SMALL_SEGMENT_BYTES: u32 = 64 << 10;
/// The namespace's `BLOB-THRESHOLD`, above that ring.
const THRESHOLD_BYTES: usize = 256 << 10;
/// What a command may take before it reads as unanswered.
const ANSWER_IN: Nanos = Nanos(10_000_000_000);
/// The refusal's line.
const REFUSED: &[u8] = b"-ERR write exceeds durable log staging capacity\r\n";
/// Keys a shadow write finds cold, loaded ahead of the fill.
const COLD_KEYS: usize = 8;
/// The fill that pushes them out of memory.
const FILL: usize = 4_000;
const FILL_BYTES: usize = 1 << 10;
/// The `APPEND` leg's value before it appends.
const BASE_BYTES: usize = 100;

/// One writer's command over `key`, whose stored value is then `value`.
#[derive(Clone, Copy, Debug)]
enum Writer {
    Set,
    Shadow,
    Append,
    Mset,
}

/// The node, its client and the model of the namespace.
struct Leg {
    life: Life,
    client: MiniClient,
    ns: NsId,
    model: State,
    next: usize,
}

impl Leg {
    /// `argv`'s reply, within [`ANSWER_IN`].
    fn call(&mut self, argv: &[&[u8]]) -> Vec<u8> {
        let until = self.life.clock.now().saturating_add(ANSWER_IN);
        self.client.send(&mut self.life.node, argv);
        loop {
            self.life.step();
            if let Some(reply) = self.client.recv(&mut self.life.node) {
                return reply;
            }
            let name = String::from_utf8_lossy(argv[0]).into_owned();
            let bytes = argv.last().map_or(0, |arg| arg.len());
            assert!(self.life.clock.now() < until, "unanswered: {name} of {bytes} bytes");
        }
    }

    fn set(&mut self, key: &[u8], value: &[u8]) {
        assert_eq!(self.call(&[b"SET", key, value]), b"+OK\r\n");
        self.model.insert(key.to_vec(), value.to_vec());
    }

    /// The most bytes of a value `writer` may leave at `key`: the ring's one
    /// record bound less the record's other fields and, where the write may
    /// displace a record, the four markers it may stage.
    fn limit(&self, writer: Writer, key: &[u8]) -> usize {
        let record_max = self.life.stats().staging_capacity_bytes as usize - 44;
        let marker = RecordView::ColdDisplace { ns: self.ns, old_addr: 1 };
        let markers = match writer {
            Writer::Shadow => 0,
            Writer::Set | Writer::Append | Writer::Mset => 4 * marker.encoded_len(),
        };
        let room = record_max - markers;
        let value = vec![0; room];
        let fits = |len: &usize| {
            let record = RecordView::StringPostImage { ns: self.ns, key, value: &value[..*len] };
            record.encoded_len() <= room
        };
        (0..room).rev().find(fits).expect("a value that fits")
    }

    /// Runs `writer` so that it would leave `bytes` at its key, and judges
    /// the answer against `limit`.
    fn check(&mut self, writer: Writer, past: impl Fn(usize) -> usize) {
        self.next += 1;
        let key = match writer {
            Writer::Shadow => format!("cold:{:04}", self.next % 10_000),
            Writer::Set | Writer::Append | Writer::Mset => format!("new:{:05}", self.next),
        }
        .into_bytes();
        let limit = self.limit(writer, &key);
        let bytes = past(limit);
        let value = padded("v", self.next, bytes);
        let before = self.model.get(&key).cloned();
        let beside = b"beside".to_vec();
        let aside = padded("a", self.next, 10);
        if let Writer::Append = writer {
            self.set(&key, &value[..BASE_BYTES]);
        }
        let staged = self.life.stats().records_appended;
        let refused = self.refused();
        let reply = match writer {
            Writer::Set | Writer::Shadow => self.call(&[b"SET", &key, &value]),
            Writer::Append => self.call(&[b"APPEND", &key, &value[BASE_BYTES..]]),
            Writer::Mset => self.call(&[b"MSET", &beside, &aside, &key, &value]),
        };
        let appended = self.life.stats().records_appended - staged;
        let told = format!("{writer:?} leaving {bytes} bytes, its limit {limit}");
        if bytes > limit {
            assert_eq!(reply, REFUSED, "{told}");
            assert_eq!(appended, 0, "{told}: a refused write staged a record");
            assert_eq!(self.refused() - refused, 1, "{told}: the refusal is counted once");
            if !matches!(writer, Writer::Append) {
                assert_eq!(self.model.get(&key).cloned(), before, "{told}");
            }
        } else {
            let ok = match writer {
                Writer::Append => format!(":{bytes}\r\n").into_bytes(),
                Writer::Set | Writer::Shadow | Writer::Mset => b"+OK\r\n".to_vec(),
            };
            assert_eq!(reply, ok, "{told}");
            assert!(appended > 0, "{told}: a value applied with no record");
            if let Writer::Mset = writer {
                self.model.insert(beside.clone(), aside);
            }
            self.model.insert(key.clone(), value);
        }
        assert_eq!(self.call(&[b"PING"]), b"+PONG\r\n", "{told}: the connection's next command");
        for key in [&key, &beside] {
            let want = self.model.get(key).cloned();
            assert!(self.get(key) == want, "{told}: {} reads another value", label(key));
        }
    }

    fn get(&mut self, key: &[u8]) -> Option<Vec<u8>> {
        bulk(&self.call(&[b"GET", key]))
    }

    /// Writes refused as above an empty ring.
    fn refused(&self) -> u64 {
        self.life.node.nodes[0].log_admission_oversized.get()
    }

    fn tickets(&self) -> u64 {
        let ks = self.life.node.plane(0).keyspace();
        ks.tiered_store(self.ns).expect("the tiered table").shadow_counters().created
    }
}

/// A bulk reply's value, `None` for the null one.
fn bulk(reply: &[u8]) -> Option<Vec<u8>> {
    if reply.starts_with(b"$-1") {
        return None;
    }
    assert_eq!(reply.first(), Some(&b'$'), "{:?}", String::from_utf8_lossy(reply));
    let head = reply.iter().position(|&b| b == b'\n').expect("a bulk's header") + 1;
    Some(reply[head..reply.len() - 2].to_vec())
}

/// The tiered namespace over the small ring, its cold keys out of memory and
/// the shadow path on.
fn loaded(shape: &Shape, observer: &TraceObserver) -> Leg {
    let mut life = Life::first(shape, observer);
    let mut setup = MiniClient::connect(&mut life.node, 0);
    life.ok(&mut setup, &[b"CONFIG", b"SET", b"tiered-shadow-overwrite", b"yes"]);
    let threshold = THRESHOLD_BYTES.to_string();
    let create: &[&[u8]] = &[
        b"INF.NS",
        b"CREATE",
        b"gate",
        b"MODE",
        b"durable",
        b"FSYNC",
        shape.class,
        b"MEM-BUDGET",
        b"3mb",
        b"MUTABLE-FRACTION",
        b"10",
        b"MAINTAIN-SLICE",
        b"1mb",
        b"BLOB-THRESHOLD",
        threshold.as_bytes(),
        b"TIER-IO-MODE",
        b"buffered",
    ];
    life.ok(&mut setup, create);
    let client = life.client();
    let ns = life.ns();
    let mut leg = Leg { life, client, ns, model: State::new(), next: 0 };
    for n in 0..COLD_KEYS {
        leg.set(format!("cold:{:04}", n + 1).as_bytes(), &padded("c", n, FILL_BYTES));
    }
    for at in (0..FILL).step_by(MSET_KEYS) {
        let mut argv: Argv = vec![b"MSET".to_vec()];
        for n in at..at + MSET_KEYS {
            let (key, value) = (format!("f:{n}").into_bytes(), padded("f", n, FILL_BYTES));
            leg.model.insert(key.clone(), value.clone());
            argv.extend([key, value]);
        }
        let argv: Vec<&[u8]> = argv.iter().map(Vec::as_slice).collect();
        assert_eq!(leg.call(&argv), b"+OK\r\n");
    }
    leg.life.run_for(SETTLED);
    let capacity = leg.life.stats().staging_capacity_bytes as usize;
    assert!(capacity < THRESHOLD_BYTES, "VACUOUS ring-above-threshold: {capacity} bytes");
    leg
}

/// `writer` at every crossing, then a cut and the recovered state.
fn run(shape: &Shape, writer: Writer) {
    let observer = TraceObserver::default();
    let mut leg = loaded(shape, &observer);
    let tickets = leg.tickets();
    leg.check(writer, |limit| limit - 1);
    leg.check(writer, |limit| limit);
    leg.check(writer, |limit| limit + 1);
    leg.check(writer, |_| THRESHOLD_BYTES - 1);
    let opened = leg.tickets() - tickets;
    let want = if matches!(writer, Writer::Shadow) { 2 } else { 0 };
    assert_eq!(opened, want, "VACUOUS shadow: the admitted writes opened {opened} tickets");
    leg.life.run_for(SETTLED);
    let Leg { life, model, .. } = leg;
    let mut life = life.cut_and_reboot(shape, &observer, 0x9A7E_0005);
    let mut client = life.client();
    for (key, value) in &model {
        let got = bulk(&life.call(&mut client, &[b"GET", key]));
        assert!(got.as_ref() == Some(value), "after the cut {} reads another value", label(key));
    }
}

fn sweep_writer(writer: Writer) {
    for seed in 0..CONTROL_SEEDS {
        let shape = Shape { segment_bytes: SMALL_SEGMENT_BYTES, ..Shape::everysec(seed) };
        run(&shape, writer);
        run(&Shape { class: b"always", ..shape }, writer);
    }
}

#[test]
fn a_set_above_an_empty_ring_is_refused() {
    sweep_writer(Writer::Set);
}

#[test]
fn a_shadow_write_above_an_empty_ring_is_refused() {
    sweep_writer(Writer::Shadow);
}

#[test]
fn an_append_above_an_empty_ring_is_refused() {
    sweep_writer(Writer::Append);
}

#[test]
fn an_mset_above_an_empty_ring_is_refused_before_its_first_pair() {
    sweep_writer(Writer::Mset);
}

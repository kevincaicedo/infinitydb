//! The indexed corpus: documents of 1,024 bytes with four indexed fields and
//! four unindexed twins, and the stream of writes that moves them.
//!
//! Every byte is a function of a seed and an index: a field draws from a
//! stream of its own, so adding a field moves no other's values, and an op of
//! the write stream is its position alone. A write's values come from another
//! stream than the documents', so a write moves what it touches.
//!
//! The padding is a slice of one seeded buffer at an offset the document
//! draws: a byte drawn at a time costs microseconds a document, near half the
//! generator's CPUs at the rate a node of four cells is driven.

use std::io::Write as _;

use inf_foundation::rng::{Entropy, SplitMix64};

use crate::resp::encode_command;
use crate::ycsb::Zipf;

/// The corpus's seed.
pub(crate) const SEED: u64 = 0x1DC0_2026_1221;
/// A document's length, its padding included.
pub(crate) const DOCUMENT_BYTES: usize = 1_024;
/// The indexed fields, `FIELDS`' first; the rest are their unindexed twins.
pub(crate) const INDEXED: usize = 4;

/// Distinct values of a zipf field, and its exponent: the hottest value is on
/// about 7.8 % of the documents.
const ZIPF_VALUES: u64 = 100_000;
const ZIPF_THETA: f64 = 0.99;
/// A uniform integer field's range, in bits: unique but for about two pairs
/// in 2 × 10⁶ documents.
pub(crate) const UNIFORM_BITS: u32 = 40;
/// The padding buffer: a document's offset is one of about 64,000.
const PADDING_BYTES: usize = 64 * 1_024;

/// The streams of a corpus, each XORed into its seed.
const PADDING_STREAM: u64 = 0x5AD0_0000_0000_0009;
const OFFSET_STREAM: u64 = 0x0FF5_E700_0000_000A;
const OP_STREAM: u64 = 0x0095_0000_0000_000B;
/// The write stream's values' corpus: another seed than the documents'.
const WRITTEN_STREAM: u64 = 0x3717_7E40_0000_000C;

/// A field's type and distribution.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Values {
    UniformI64,
    ZipfI64,
    /// 16 hexadecimal digits.
    UniformString,
    /// 16 hexadecimal digits, one string a rank.
    ZipfString,
}

pub(crate) struct Field {
    pub(crate) name: &'static str,
    values: Values,
    stream: u64,
}

impl Field {
    pub(crate) fn path(&self) -> String {
        format!("$.{}", self.name)
    }

    /// The word `INF.IDX CREATE … TYPE` takes.
    pub(crate) fn index_type(&self) -> &'static str {
        match self.values {
            Values::UniformI64 | Values::ZipfI64 => "i64",
            Values::UniformString | Values::ZipfString => "string",
        }
    }
}

const fn field(name: &'static str, values: Values, stream: u64) -> Field {
    Field { name, values, stream }
}

/// A document's fields in order: an index count of `n` indexes the first `n`.
pub(crate) static FIELDS: [Field; 2 * INDEXED] = [
    field("u_num", Values::UniformI64, 0xA1B4_0000_0000_0001),
    field("z_num", Values::ZipfI64, 0xB2C5_0000_0000_0002),
    field("u_str", Values::UniformString, 0xC3D6_0000_0000_0003),
    field("z_str", Values::ZipfString, 0xD4E7_0000_0000_0004),
    field("x0", Values::UniformI64, 0xE5F8_0000_0000_0005),
    field("x1", Values::ZipfI64, 0xF609_0000_0000_0006),
    field("x2", Values::UniformString, 0x071A_0000_0000_0007),
    field("x3", Values::ZipfString, 0x182B_0000_0000_0008),
];

/// Document `index`'s key.
pub(crate) fn key(index: u64) -> String {
    format!("d:{index:010}")
}

/// The documents of one seed.
pub(crate) struct Corpus {
    seed: u64,
    zipf: Zipf,
    padding: Vec<u8>,
}

impl Corpus {
    pub(crate) fn new(seed: u64) -> Corpus {
        const ALPHABET: &[u8; 32] = b"abcdefghijklmnopqrstuvwxyz012345";
        let mut rng = SplitMix64::new(seed ^ PADDING_STREAM);
        let padding =
            (0..PADDING_BYTES).map(|_| ALPHABET[(rng.next_u64() >> 59) as usize]).collect();
        Corpus { seed, zipf: Zipf::new(ZIPF_VALUES, ZIPF_THETA), padding }
    }

    /// The value of an integer field, `$.u_num` or `$.z_num`, in document
    /// `index`: what a query for it names, and what its page must hold.
    pub(crate) fn integer(&self, field: &Field, index: u64) -> i64 {
        let mut text = Vec::with_capacity(16);
        self.push_value(field, index, &mut text);
        let text = std::str::from_utf8(&text).expect("a number is ASCII");
        text.parse().expect("an integer field")
    }

    /// Appends `field`'s value in document `index`, as JSON.
    fn push_value(&self, field: &Field, index: u64, out: &mut Vec<u8>) {
        /// Odd, so one string a rank, and neighbours in rank are none in order.
        const SPREAD: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut rng = SplitMix64::new(self.seed ^ field.stream ^ index);
        let written = match field.values {
            Values::UniformI64 => write!(out, "{}", rng.next_u64() >> (64 - UNIFORM_BITS)),
            Values::ZipfI64 => write!(out, "{}", self.zipf.sample(&mut rng)),
            Values::UniformString => write!(out, "\"{:016x}\"", rng.next_u64()),
            Values::ZipfString => {
                write!(out, "\"{:016x}\"", (self.zipf.sample(&mut rng) + 1).wrapping_mul(SPREAD))
            }
        };
        written.expect("a Vec<u8> takes every write");
    }

    /// Writes document `index` over `out`.
    pub(crate) fn document(&self, index: u64, out: &mut Vec<u8>) {
        self.document_of(index, DOCUMENT_BYTES, out);
    }

    /// Writes document `index` at `bytes` long over `out`: the sizes of one
    /// document differ in its padding alone.
    pub(crate) fn document_of(&self, index: u64, bytes: usize, out: &mut Vec<u8>) {
        const CLOSE: &[u8] = b"\"}";
        out.clear();
        for (at, field) in FIELDS.iter().enumerate() {
            out.push(if at == 0 { b'{' } else { b',' });
            out.push(b'"');
            out.extend_from_slice(field.name.as_bytes());
            out.extend_from_slice(b"\":");
            self.push_value(field, index, out);
        }
        out.extend_from_slice(b",\"pad\":\"");
        let padding = bytes - out.len() - CLOSE.len();
        let offset = SplitMix64::new(self.seed ^ OFFSET_STREAM ^ index)
            .next_below((PADDING_BYTES - bytes) as u64) as usize;
        out.extend_from_slice(&self.padding[offset..offset + padding]);
        out.extend_from_slice(CLOSE);
        debug_assert_eq!(out.len(), bytes);
    }

    /// Appends the command that stores document `index` whole, `bytes` long.
    pub(crate) fn push_fill(
        &self,
        index: u64,
        bytes: usize,
        scratch: &mut Vec<u8>,
        out: &mut Vec<u8>,
    ) {
        self.document_of(index, bytes, scratch);
        push_set(index, "$", scratch, out);
    }
}

/// Integers in one of [`push_array`]'s documents.
pub(crate) const ARRAY_INTEGERS: u64 = 16_384;

/// Appends the command that stores a document whose `$.a` holds
/// [`ARRAY_INTEGERS`] integers, no two of them equal in any two documents: an
/// index over its elements owes an entry each.
pub(crate) fn push_array(index: u64, out: &mut Vec<u8>) {
    /// Odd, so a permutation of the range: neighbours in an array are none in
    /// the tree.
    const SPREAD: u64 = 0x9E37_79B1;
    const RANGE: u64 = 1 << 30;
    let mut value = Vec::with_capacity(ARRAY_INTEGERS as usize * 11);
    value.extend_from_slice(b"{\"a\":[");
    for at in 0..ARRAY_INTEGERS {
        let integer = (index * ARRAY_INTEGERS + at).wrapping_mul(SPREAD) % RANGE;
        let comma = if at == 0 { "" } else { "," };
        write!(value, "{comma}{integer}").expect("a Vec<u8> takes every write");
    }
    value.extend_from_slice(b"]}");
    push_set(index, "$", &value, out);
}

pub(crate) fn push_set(document: u64, path: &str, value: &[u8], out: &mut Vec<u8>) {
    let key = key(document);
    out.extend_from_slice(&encode_command(&[b"JSON.SET", key.as_bytes(), path.as_bytes(), value]));
}

/// The three forms of a write, in percent of the ops.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct WriteMix {
    documents: u8,
    indexed: u8,
    unindexed: u8,
}

impl WriteMix {
    /// The mix the write-overhead gates bind at. It is fixed before a reading
    /// and moved by none.
    pub(crate) const GATE: WriteMix = WriteMix::new(50, 25, 25);
    pub(crate) const DOCUMENTS: WriteMix = WriteMix::new(100, 0, 0);
    pub(crate) const INDEXED_PATHS: WriteMix = WriteMix::new(0, 100, 0);
    pub(crate) const UNINDEXED_PATHS: WriteMix = WriteMix::new(0, 0, 100);

    const fn new(documents: u8, indexed: u8, unindexed: u8) -> WriteMix {
        assert!(documents as u32 + indexed as u32 + unindexed as u32 == 100, "percent");
        WriteMix { documents, indexed, unindexed }
    }

    fn class(&self, percentile: u64) -> WriteClass {
        debug_assert!(percentile < 100);
        if percentile < u64::from(self.documents) {
            WriteClass::Document
        } else if percentile < u64::from(self.documents) + u64::from(self.indexed) {
            WriteClass::IndexedPath
        } else {
            WriteClass::UnindexedPath
        }
    }
}

/// A row's header: its mix in words. It has no other source, so a row cannot
/// print a mix its stream did not run.
pub(crate) struct RowHeader(String);

impl RowHeader {
    pub(crate) fn of(mix: &WriteMix) -> RowHeader {
        let WriteMix { documents, indexed, unindexed } = *mix;
        RowHeader(format!(
            "{documents} % whole documents, {indexed} % path writes to an indexed field, \
             {unindexed} % path writes to an unindexed field"
        ))
    }
}

impl std::fmt::Display for RowHeader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteClass {
    Document,
    IndexedPath,
    UnindexedPath,
}

impl WriteClass {
    pub(crate) const ALL: [WriteClass; 3] =
        [WriteClass::Document, WriteClass::IndexedPath, WriteClass::UnindexedPath];

    pub(crate) fn name(self) -> &'static str {
        match self {
            WriteClass::Document => "document",
            WriteClass::IndexedPath => "indexed path",
            WriteClass::UnindexedPath => "unindexed path",
        }
    }
}

/// What one write touched: its class, and the field a path write names, by
/// its place among the class's four.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Written {
    pub(crate) document: u64,
    pub(crate) class: WriteClass,
    pub(crate) field: usize,
}

/// The stream of writes: op `n` is a function of (seed, documents, mix, n).
/// It takes no index count, so every arm of a comparison sends the same ops.
pub(crate) struct WriteStream {
    seed: u64,
    documents: u64,
    values: Corpus,
}

impl WriteStream {
    pub(crate) fn new(seed: u64, documents: u64) -> WriteStream {
        assert!(documents > 0, "a write needs a document");
        WriteStream { seed, documents, values: Corpus::new(seed ^ WRITTEN_STREAM) }
    }

    /// Appends op `op` of `mix` to `out`: a document drawn uniformly, a class
    /// by the mix, a field uniformly of its four, and a fresh value from that
    /// field's distribution.
    pub(crate) fn push_write(
        &self,
        mix: &WriteMix,
        op: u64,
        scratch: &mut Vec<u8>,
        out: &mut Vec<u8>,
    ) -> Written {
        let mut rng = SplitMix64::new(self.seed ^ OP_STREAM ^ op);
        let document = rng.next_below(self.documents);
        let class = mix.class(rng.next_below(100));
        let field = rng.next_below(INDEXED as u64) as usize;
        let named = match class {
            WriteClass::Document => {
                self.values.document(op, scratch);
                push_set(document, "$", scratch, out);
                return Written { document, class, field };
            }
            WriteClass::IndexedPath => &FIELDS[field],
            WriteClass::UnindexedPath => &FIELDS[INDEXED + field],
        };
        scratch.clear();
        self.values.push_value(named, op, scratch);
        push_set(document, &named.path(), scratch, out);
        Written { document, class, field }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc_corpus::fnv1a64;

    /// The witness of 10³ documents and 10³ writes of the gate's mix.
    const WITNESS: u64 = 0xb9f6_d9fd_5ed0_9b33;

    fn witness(seed: u64) -> u64 {
        let corpus = Corpus::new(seed);
        let stream = WriteStream::new(seed, 1_000);
        let (mut scratch, mut bytes) = (Vec::new(), Vec::new());
        for index in 0..1_000 {
            corpus.push_fill(index, DOCUMENT_BYTES, &mut scratch, &mut bytes);
            assert_eq!(scratch.len(), DOCUMENT_BYTES, "document {index}");
        }
        for op in 0..1_000 {
            stream.push_write(&WriteMix::GATE, op, &mut scratch, &mut bytes);
        }
        fnv1a64(&bytes)
    }

    #[test]
    fn index_corpus_is_the_seeds_alone() {
        assert_eq!(witness(SEED), WITNESS, "the corpus's bytes moved: {:#018x}", witness(SEED));
        for bit in [0, 31, 63] {
            assert_ne!(witness(SEED ^ (1 << bit)), WITNESS, "seed bit {bit} moves nothing");
        }
    }

    /// One document's sizes hold the same fields and differ in padding.
    #[test]
    fn a_documents_sizes_differ_in_padding_alone() {
        let corpus = Corpus::new(SEED);
        let (mut whole, mut short) = (Vec::new(), Vec::new());
        for index in 0..1_000 {
            corpus.document(index, &mut whole);
            corpus.document_of(index, 200, &mut short);
            assert_eq!(short.len(), 200);
            let fields = whole.windows(8).position(|w| w == b",\"pad\":\"").expect("a padding");
            assert_eq!(whole[..fields], short[..fields]);
        }
    }

    fn integers(field: &Field) -> Vec<u64> {
        let corpus = Corpus::new(SEED);
        let mut text = Vec::new();
        (0..100_000)
            .map(|index| {
                text.clear();
                corpus.push_value(field, index, &mut text);
                std::str::from_utf8(&text).expect("digits").parse().expect("an integer")
            })
            .collect()
    }

    #[test]
    fn index_corpus_distributions_hold() {
        for field in FIELDS.iter().filter(|field| field.values == Values::UniformI64) {
            let mut buckets = [0u64; 16];
            for value in integers(field) {
                buckets[(value >> (UNIFORM_BITS - 4)) as usize] += 1;
            }
            let share = 100_000.0 / 16.0;
            for (bucket, &held) in buckets.iter().enumerate() {
                let off = (held as f64 - share).abs() / share;
                assert!(off <= 0.05, "{}: bucket {bucket} holds {held}", field.name);
            }
        }
        let zipf = Zipf::new(ZIPF_VALUES, ZIPF_THETA);
        for field in FIELDS.iter().filter(|field| field.values == Values::ZipfI64) {
            let hot = integers(field).iter().filter(|&&rank| rank < ZIPF_VALUES / 100).count();
            let off = (hot as f64 / 100_000.0 - zipf.top1_share).abs() / zipf.top1_share;
            assert!(off <= 0.02, "{}: {hot} of 10⁵ in the top 1 %", field.name);
        }
    }

    #[test]
    fn a_mix_is_in_its_header() {
        for (mix, documents, indexed, unindexed) in [
            (WriteMix::GATE, 50, 25, 25),
            (WriteMix::DOCUMENTS, 100, 0, 0),
            (WriteMix::INDEXED_PATHS, 0, 100, 0),
            (WriteMix::UNINDEXED_PATHS, 0, 0, 100),
        ] {
            assert_eq!(
                RowHeader::of(&mix).to_string(),
                format!(
                    "{documents} % whole documents, {indexed} % path writes to an indexed \
                     field, {unindexed} % path writes to an unindexed field"
                )
            );
        }
    }

    /// The stream runs the shares its header prints, and names every field.
    #[test]
    fn a_stream_runs_its_mix() {
        let stream = WriteStream::new(SEED, 1_000);
        let (mut scratch, mut out) = (Vec::new(), Vec::new());
        let mut counts = [[0u32; INDEXED]; 3];
        for op in 0..20_000 {
            out.clear();
            let written = stream.push_write(&WriteMix::GATE, op, &mut scratch, &mut out);
            counts[written.class as usize][written.field] += 1;
            let path = match written.class {
                WriteClass::Document => "\r\n$\r\n$1024\r\n{\"u_num\":".to_owned(),
                WriteClass::IndexedPath => format!("{}\r\n", FIELDS[written.field].path()),
                WriteClass::UnindexedPath => format!("$.x{}\r\n", written.field),
            };
            let text = String::from_utf8(out.clone()).expect("ASCII");
            assert!(text.contains(&path), "op {op}: {path:?} not in {text:?}");
        }
        for (class, share) in counts.iter().zip([10_000u32, 5_000, 5_000]) {
            assert!(class.iter().sum::<u32>().abs_diff(share) <= share / 20, "{counts:?}");
            assert!(class.iter().all(|&held| held.abs_diff(share / 4) <= share / 25), "{counts:?}");
        }
    }

    /// Every write of one document stores another value than the last write of
    /// its field did: a stream that repeats one makes an index's work free.
    #[test]
    fn a_write_moves_its_value() {
        let stream = WriteStream::new(SEED, 1);
        let (mut scratch, mut out) = (Vec::new(), Vec::new());
        for mix in [WriteMix::DOCUMENTS, WriteMix::INDEXED_PATHS, WriteMix::UNINDEXED_PATHS] {
            let mut last: [Vec<u8>; INDEXED] = Default::default();
            for op in 0..1_000 {
                out.clear();
                let Written { field, .. } = stream.push_write(&mix, op, &mut scratch, &mut out);
                let uniform =
                    matches!(FIELDS[field].values, Values::UniformI64 | Values::UniformString);
                // A document moves its first field; a zipf value may repeat.
                let at = if mix == WriteMix::DOCUMENTS { 0 } else { field };
                assert!(!uniform || out != last[at], "op {op} of {mix:?} repeats a value");
                last[at].clone_from(&out);
            }
        }
    }

    /// The planted build's documents hold distinct integers, none of them in
    /// two documents: an index over them owes an entry an integer.
    #[test]
    fn the_arrays_documents_share_no_integer() {
        let mut seen = std::collections::BTreeSet::new();
        for index in 0..3 {
            let mut set = Vec::new();
            push_array(index, &mut set);
            let set = String::from_utf8(set).expect("text");
            let head = encode_command(&[b"JSON.SET", key(index).as_bytes(), b"$"]);
            let head = String::from_utf8(head).expect("text").replacen("*3", "*4", 1);
            assert!(set.starts_with(&head), "one document, whole");
            let (_, body) = set.split_once("{\"a\":[").expect("the member");
            let (body, end) = body.split_once(']').expect("the array's end");
            assert_eq!(end, "}\r\n");
            let read: Vec<u64> =
                body.split(',').map(|word| word.parse().expect("an integer")).collect();
            assert_eq!(read.len() as u64, ARRAY_INTEGERS);
            seen.extend(read);
        }
        assert_eq!(seen.len() as u64, 3 * ARRAY_INTEGERS);
    }
}

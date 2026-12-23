//! A command's search for its key across cold reads.
//!
//! The index names records by hash and address, never by key, so it cannot
//! tell two cold records of one fingerprint apart: which of them
//! [`TieredTable::lookup`] offers first changes as records move in and out of
//! RAM, whosever they are. A command that slept therefore never asks "is my
//! candidate still the first?". It asks whether the record it read or chose
//! still stands, by its address, under any RAM record of the key. An address
//! is issued once in a table's life and a cold record's bytes never change,
//! so the address names the same bytes for as long as it is slotted.
//!
//! A candidate shares the key's 22-bit filter and, but for one pair in 2⁴²,
//! not its hash: it is another key's, and it is asked for in the key's probe
//! chain by address alone. The record a search settled carries the key's own
//! hash, and is asked for by the exact pair.
//!
//! The types hold the two halves of that rule outside this crate:
//! [`ColdCandidate`] compares with nothing and gives an address to plan a read
//! from alone ([`ColdCandidate::at`]), and [`KeySearch::read`], which takes the
//! key its bytes name, is the one way past it — to the key's address, or into
//! the search's exclusions.

use inf_foundation::LogicalAddr;

use super::{TieredLookup, TieredTable};

/// One key's search: the key, its hash, and the cold records read so far
/// whose bytes named another key (≈2⁻²² a slot, or a full collision). They
/// are the cold slots of one fingerprint in one probe chain, each entered at
/// most once, and stay excluded: an address is another key's for ever.
#[derive(Debug)]
pub struct KeySearch<'k> {
    key: &'k [u8],
    hash: u64,
    others: Vec<LogicalAddr>,
}

/// A cold slot of the key's fingerprint whose bytes nobody has read: where to
/// read from, and nothing about whose record it is.
#[derive(Debug)]
pub struct ColdCandidate(LogicalAddr);

/// What the index offers a search.
#[derive(Debug)]
pub enum Probed {
    /// The key's RAM record: its bytes name the key.
    Ram(LogicalAddr),
    /// The first cold record of the fingerprint not yet read.
    Cold(ColdCandidate),
    Miss,
}

/// What stands once a read of a candidate has landed.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum Standing {
    /// A RAM record of the key: it is the live one, whatever the read says.
    Ram(LogicalAddr),
    /// The candidate's record is live and the key has none in RAM: the bytes
    /// read decide whose it is.
    Slotted,
    /// The candidate's record moved or died in the wait: the bytes read are
    /// nobody's now, and nothing is learned from them.
    Gone,
}

impl ColdCandidate {
    /// The address `read` bytes into the record, to plan a read from.
    ///
    /// # Panics
    /// Panics past the 48-bit address space, which no record crosses.
    #[must_use]
    pub fn at(&self, read: usize) -> LogicalAddr {
        LogicalAddr::from_raw(self.0.to_raw() + read as u64).expect("a record ends in 48 bits")
    }
}

impl<'k> KeySearch<'k> {
    #[must_use]
    pub fn new(key: &'k [u8], hash: u64) -> KeySearch<'k> {
        KeySearch { key, hash, others: Vec::new() }
    }

    /// The next record to look at: the key's in RAM, else a cold one.
    #[must_use]
    pub fn probe(&self, table: &TieredTable) -> Probed {
        match table.lookup(self.key, self.hash, &self.others) {
            TieredLookup::Ram(addr) => Probed::Ram(addr),
            TieredLookup::Cold(addr) => Probed::Cold(ColdCandidate(addr)),
            TieredLookup::Miss => Probed::Miss,
        }
    }

    /// Whether `candidate`'s record still stands, after a read of it landed.
    #[must_use]
    pub fn standing(&self, table: &TieredTable, candidate: &ColdCandidate) -> Standing {
        if let TieredLookup::Ram(addr) = table.lookup(self.key, self.hash, &[]) {
            return Standing::Ram(addr);
        }
        #[cfg(not(inf_canary_candidate_by_key_hash))]
        let slotted = table.index.find(self.hash, |addr| addr == candidate.0).is_some();
        // Planted-bug canary (`scripts/sim-canaries.sh`): the candidate is
        // asked for by the key's hash, which it need not have.
        #[cfg(inf_canary_candidate_by_key_hash)]
        let slotted = table.contains_pair(self.hash, candidate.0);
        if slotted { Standing::Slotted } else { Standing::Gone }
    }

    /// Settles `candidate`, whose bytes name `record_key`: its address when
    /// that is the searched key, else `None`, and it is never offered again.
    #[must_use]
    pub fn read(&mut self, candidate: ColdCandidate, record_key: &[u8]) -> Option<LogicalAddr> {
        if record_key == self.key {
            return Some(candidate.0);
        }
        debug_assert!(!self.others.contains(&candidate.0), "an excluded record is not offered");
        self.others.push(candidate.0);
        None
    }

    /// Whether the index offers another record before `candidate`: planted-bug
    /// canary only (`scripts/sim-canaries.sh`), the question that is no recheck.
    #[cfg(inf_canary_retry_excludes_unread)]
    #[must_use]
    pub fn stands_behind(&self, table: &TieredTable, candidate: &ColdCandidate) -> bool {
        matches!(table.lookup(self.key, self.hash, &self.others),
            TieredLookup::Cold(first) if first != candidate.0)
    }
}

impl TieredTable {
    /// Whether the key's record still stands at `addr`, the address a search
    /// settled before the caller slept: asked in the borrow that acts on it.
    #[must_use]
    pub fn still_at(&self, key: &[u8], hash: u64, addr: LogicalAddr) -> bool {
        match self.lookup(key, hash, &[]) {
            TieredLookup::Ram(now) => now == addr,
            #[cfg(not(inf_canary_recheck_first_candidate))]
            TieredLookup::Cold(_) => self.contains_pair(hash, addr),
            // Planted-bug canary (`scripts/sim-canaries.sh`): the first slot of
            // the fingerprint is taken for the key's.
            #[cfg(inf_canary_recheck_first_candidate)]
            TieredLookup::Cold(first) => first == addr,
            TieredLookup::Miss => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use inf_foundation::KeyHasher;

    use super::*;
    use crate::address_space::AddressSpaceConfig;
    use crate::demote::DemotionConfig;
    use crate::instance::InstanceIssuer;
    use crate::tiered::shadow::{filter_collision_pairs, forced_collision_triple};

    /// Three keys of one hash, their records in the order written.
    struct Chain {
        table: TieredTable,
        keys: [[u8; 48]; 3],
        hash: u64,
        at: Vec<LogicalAddr>,
    }

    const LEN: usize = 100;

    fn table() -> TieredTable {
        let census = inf_foundation::bounded::CapCensus::new(inf_foundation::CellId(0)).0;
        TieredTable::new(
            AddressSpaceConfig {
                reserve_bytes: 1 << 16,
                page_bytes: 1 << 12,
                life_origin: LogicalAddr::ZERO,
            },
            DemotionConfig::for_budget(1 << 16, 1 << 12),
            64,
            KeyHasher::default(),
            &census,
            &mut InstanceIssuer::new(),
        )
        .expect("reservation")
    }

    /// Every record written so far leaves RAM.
    fn chill(table: &mut TieredTable) {
        let space = table.space_mut();
        let tail = space.tail();
        space.advance_ro_boundary(tail);
        space.advance_flushed(tail);
        space.advance_head(tail);
    }

    impl Chain {
        /// The first `cold` keys written and cold.
        fn new(cold: usize) -> Chain {
            let table = table();
            let keys = forced_collision_triple(5);
            let hash = table.hash_key(&keys[0]);
            let mut chain = Chain { table, keys, hash, at: Vec::new() };
            for key in 0..cold {
                chain.write(key);
            }
            chill(&mut chain.table);
            chain
        }

        fn write(&mut self, key: usize) {
            let at = self.table.insert(&self.keys[key], &[key as u8; LEN], self.hash);
            self.at.push(at.expect("fits"));
        }

        /// The key whose record stands at `at`, as a read of its bytes says.
        fn named(&self, at: LogicalAddr) -> [u8; 48] {
            self.keys[self.at.iter().position(|a| *a == at).expect("a written record")]
        }

        fn candidate(&self, search: &KeySearch<'_>) -> ColdCandidate {
            match search.probe(&self.table) {
                Probed::Cold(candidate) => candidate,
                other @ (Probed::Ram(_) | Probed::Miss) => panic!("no cold candidate: {other:?}"),
            }
        }
    }

    /// The index offers both keys the same slot; each search ends at its own
    /// key's record all the same, and a key with none at none.
    #[test]
    fn a_search_ends_at_the_record_that_names_its_key() {
        let chain = Chain::new(2);
        for (key, reads) in [(0, 1..=2), (1, 1..=2), (2, 2..=2)] {
            let mut search = KeySearch::new(&chain.keys[key], chain.hash);
            let mut found = None;
            let mut read = 0;
            while let Probed::Cold(candidate) = search.probe(&chain.table) {
                read += 1;
                let named = chain.named(candidate.at(0));
                assert_eq!(candidate.at(8).to_raw(), candidate.at(0).to_raw() + 8);
                found = search.read(candidate, &named);
                if found.is_some() {
                    break;
                }
            }
            assert_eq!(found, chain.at.get(key).copied(), "key {key}");
            assert!(reads.contains(&read), "key {key} took {read} reads");
        }
    }

    /// The record in front and the one behind both stand; neither does once
    /// it moved, died, or a RAM record of its key took its place.
    #[test]
    fn a_record_stands_until_it_moves_dies_or_is_shadowed() {
        for key in [0, 1] {
            let standing = |chain: &Chain, candidate: &ColdCandidate| {
                KeySearch::new(&chain.keys[key], chain.hash).standing(&chain.table, candidate)
            };
            let still =
                |chain: &Chain| chain.table.still_at(&chain.keys[key], chain.hash, chain.at[key]);
            let mut chain = Chain::new(2);
            let own = ColdCandidate(chain.at[key]);
            assert_eq!((standing(&chain, &own), still(&chain)), (Standing::Slotted, true), "{key}");

            // Its neighbour dies, then its own record does.
            let len = TieredTable::RECORD_HEADER_LEN + chain.keys[0].len() + LEN;
            chain.table.delete(chain.hash, chain.at[1 - key], len);
            assert_eq!((standing(&chain, &own), still(&chain)), (Standing::Slotted, true), "{key}");
            chain.table.delete(chain.hash, chain.at[key], len);
            assert_eq!((standing(&chain, &own), still(&chain)), (Standing::Gone, false), "{key}");

            // Overwritten: its record is the RAM one, and not its old address.
            let mut chain = Chain::new(2);
            let (name, old) = (chain.keys[key], chain.at[key]);
            let now = chain.table.update(&name, b"new", chain.hash, old, len, 0).expect("fits");
            assert_eq!((standing(&chain, &own), still(&chain)), (Standing::Ram(now), false));
            assert!(chain.table.still_at(&name, chain.hash, now), "the record written stands");
            // And cold again: the pair it moved to stands, never its old one.
            chill(&mut chain.table);
            assert_eq!((standing(&chain, &own), still(&chain)), (Standing::Gone, false), "{key}");
            assert!(chain.table.still_at(&name, chain.hash, now), "as it does cold");

            // A shadow write leaves the cold record slotted under its winner.
            let mut chain = Chain::new(2);
            let winner = chain.table.insert(&name, b"new", chain.hash).expect("fits");
            assert!(chain.table.contains_pair(chain.hash, chain.at[key]));
            assert_eq!((standing(&chain, &own), still(&chain)), (Standing::Ram(winner), false));
        }
    }

    /// A neighbour in RAM hides nobody's cold record: it is offered to no
    /// other key, and when it goes cold it is one more candidate to read.
    #[test]
    fn a_neighbour_going_cold_leaves_the_candidate_standing() {
        let mut chain = Chain::new(1);
        chain.write(1);
        let key = chain.keys[0];
        let mut search = KeySearch::new(&key, chain.hash);
        let candidate = chain.candidate(&search);
        assert_eq!(candidate.at(0), chain.at[0]);
        chill(&mut chain.table);
        assert_eq!(search.standing(&chain.table, &candidate), Standing::Slotted);
        assert_eq!(search.read(candidate, &chain.named(chain.at[0])), Some(chain.at[0]));
    }

    /// A neighbour that shares the filter and not the hash is offered first
    /// and stands as a candidate until it dies: it is read, named another's,
    /// and the search goes on to the key's own.
    #[test]
    fn a_candidate_of_another_hash_stands_by_its_slot() {
        let mut table = table();
        let (first, second) =
            filter_collision_pairs(&KeyHasher::default(), 5, 1).pop().expect("one pair");
        let hash = table.hash_key(&second);
        let first_hash = table.hash_key(&first);
        assert_ne!(first_hash, hash);
        let other = table.insert(&first, &[1; LEN], first_hash).expect("fits");
        let own = table.insert(&second, &[2; LEN], hash).expect("fits");
        chill(&mut table);
        let mut search = KeySearch::new(&second, hash);
        let Probed::Cold(candidate) = search.probe(&table) else { panic!("a cold candidate") };
        assert_eq!(candidate.at(0), other, "VACUOUS: the neighbour is not offered first");
        assert_eq!(search.standing(&table, &candidate), Standing::Slotted);
        assert_eq!(search.read(candidate, &first), None);
        let Probed::Cold(candidate) = search.probe(&table) else { panic!("the key's own") };
        assert_eq!(search.read(candidate, &second), Some(own));
        assert!(table.still_at(&second, hash, own));
        table.delete(first_hash, other, TieredTable::RECORD_HEADER_LEN + first.len() + LEN);
        let gone = search.standing(&table, &ColdCandidate(other));
        assert_eq!(gone, Standing::Gone, "a dead neighbour is nobody's");
        assert_eq!(search.standing(&table, &ColdCandidate(own)), Standing::Slotted);
    }
}

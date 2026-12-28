//! Typed completion tokens — the u64 that rides through the backend
//! (io_uring `user_data`, kqueue `udata`) and comes back on completions.
//!
//! Layout (frozen at M0 exit, milestone §3.2): `{class:8, slot:24, gen:32}`.
//! `slot` identifies the owning object (connection slot, listener index);
//! `gen` disambiguates slot reuse so a stale completion can never be routed
//! to a successor object (the Vortex completion-token lesson).

/// What kind of operation this token was attached to.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum TokenClass {
    Accept = 0,
    Recv = 1,
    Send = 2,
    Close = 3,
    /// Reserved for cross-thread wakeups (doorbell integration, fabric M0-E3).
    Wake = 4,
    /// Log-segment frame write (M2-S05, ADR-0013). The token layout is
    /// frozen; the class *vocabulary* is the extensible dimension.
    LogWrite = 5,
    /// fdatasync-class durability barrier (M2-S05, ADR-0013).
    Fsync = 6,
    /// Checkpoint section write on the `.ick` fd (M2-S10, ADR-0221 D10 —
    /// routing-only: the op is an ordinary `LogWrite`).
    CkptWrite = 7,
    /// Checkpoint-completion fdatasync on the `.ick` fd (M2-S10).
    CkptSync = 8,
    /// MANIFEST-swap barrier (M2-S11/S12, ADR-0221 D15 — routing-only): the
    /// staging-file fdatasync, the `.ick`/shard dir-fsyncs. The swap's
    /// fsync-class steps ride the driver so publication never stalls the
    /// loop; at most one is in flight per cell.
    ManifestSync = 9,
    /// Cold-tier positional file read (M4-S04 steel thread; hardened by
    /// M4-S08). The first consumer of the `IoGate` seam M0 built — a
    /// command suspends on this token while NVMe works (L6).
    TierRead = 10,
    /// Tier-flush data write (M4.5-S31, ADR-0084 — routing-only: the op
    /// is an ordinary `LogWrite`). A separate class from `LogWrite`
    /// because the custody chains differ: log completions release the
    /// staging frame lease; tier-flush completions advance a per-round
    /// counter in the tier plane.
    TierFlushWrite = 11,
    /// Tier-flush fdatasync barrier (M4.5-S31, ADR-0084 — routing-only:
    /// the op is an ordinary `Fdatasync`). Never enters the WAL commit
    /// ledger — flush watermarks advance at this completion, acks never
    /// wait on it (ADR-0022 D3 untouched).
    TierFlushSync = 12,
    /// Zero-fill write on a preallocated next log segment (M4.5-S34,
    /// ADR-0086 D4 — routing-only: the op is an ordinary `LogWrite` with
    /// no barrier). A separate class from `LogWrite` because its
    /// completion advances the rotor's zero cursor, never the staging
    /// frame lease's custody.
    ZeroFillWrite = 13,
    /// The open of a sealed tier file (ADR-0242 D7).
    TierOpen = 14,
    /// The close of a tier file's descriptor (ADR-0242 D7 — routing-only: the
    /// op is an ordinary `Close`).
    TierClose = 15,
    /// The exclusive create of a tier file (ADR-0255 D7).
    TierCreate = 16,
    /// A directory's full sync (ADR-0255 D7). Never enters the WAL commit
    /// ledger: it makes names durable, and no frame.
    DirSync = 17,
    /// A write of one extent's bytes (ADR-0261 D1 — routing-only: the op is an
    /// ordinary `LogWrite`). Its slot is the extent's unit, as in the next two.
    ExtentWrite = 18,
    /// The barrier linked to an extent's last write (ADR-0261 D1). Never enters
    /// the WAL commit ledger: the extent's unit waits for it, and no frame.
    ExtentSync = 19,
    /// The close of an extent's descriptor (ADR-0261 D1 — routing-only: the op
    /// is an ordinary `Close`). Not `TierClose`, whose slot is a tier handle's:
    /// a unit's number is one of the same integers.
    ExtentClose = 20,
}

impl TokenClass {
    const fn from_u8(v: u8) -> Option<TokenClass> {
        match v {
            0 => Some(TokenClass::Accept),
            1 => Some(TokenClass::Recv),
            2 => Some(TokenClass::Send),
            3 => Some(TokenClass::Close),
            4 => Some(TokenClass::Wake),
            5 => Some(TokenClass::LogWrite),
            6 => Some(TokenClass::Fsync),
            7 => Some(TokenClass::CkptWrite),
            8 => Some(TokenClass::CkptSync),
            9 => Some(TokenClass::ManifestSync),
            10 => Some(TokenClass::TierRead),
            11 => Some(TokenClass::TierFlushWrite),
            12 => Some(TokenClass::TierFlushSync),
            13 => Some(TokenClass::ZeroFillWrite),
            14 => Some(TokenClass::TierOpen),
            15 => Some(TokenClass::TierClose),
            16 => Some(TokenClass::TierCreate),
            17 => Some(TokenClass::DirSync),
            18 => Some(TokenClass::ExtentWrite),
            19 => Some(TokenClass::ExtentSync),
            20 => Some(TokenClass::ExtentClose),
            _ => None,
        }
    }
}

const SLOT_BITS: u32 = 24;
const GEN_BITS: u32 = 32;
pub const MAX_SLOT: u32 = (1 << SLOT_BITS) - 1;

/// Completion token: `{class:8, slot:24, gen:32}` packed into a u64.
#[derive(Copy, Clone, PartialEq, Eq, Hash, Debug)]
pub struct CompletionToken(u64);

impl CompletionToken {
    /// # Panics
    /// Panics if `slot >= 2^24` — slot ids are allocated by bounded slabs,
    /// so an out-of-range slot is a programming error, not load.
    #[inline]
    pub fn new(class: TokenClass, slot: u32, generation: u32) -> CompletionToken {
        assert!(slot <= MAX_SLOT, "token slot {slot} exceeds 24 bits");
        CompletionToken(
            ((class as u64) << (SLOT_BITS + GEN_BITS))
                | (u64::from(slot) << GEN_BITS)
                | u64::from(generation),
        )
    }

    #[inline]
    pub fn class(self) -> TokenClass {
        // Constructors guarantee a valid class byte; decode cannot fail here.
        TokenClass::from_u8((self.0 >> (SLOT_BITS + GEN_BITS)) as u8)
            .expect("CompletionToken with invalid class byte")
    }

    #[inline]
    pub fn slot(self) -> u32 {
        ((self.0 >> GEN_BITS) as u32) & MAX_SLOT
    }

    #[inline]
    pub fn generation(self) -> u32 {
        self.0 as u32
    }

    /// Raw value for the backend (`user_data`/`udata`).
    #[inline]
    pub fn as_u64(self) -> u64 {
        self.0
    }

    /// Decode a raw value coming back from the backend. `None` if the class
    /// byte is not a known [`TokenClass`] — backends treat that as a foreign
    /// completion and surface it as an error rather than misrouting it.
    #[inline]
    pub fn from_u64(raw: u64) -> Option<CompletionToken> {
        TokenClass::from_u8((raw >> (SLOT_BITS + GEN_BITS)) as u8).map(|_| CompletionToken(raw))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_all_fields() {
        for class in [
            TokenClass::Accept,
            TokenClass::Recv,
            TokenClass::Send,
            TokenClass::Close,
            TokenClass::Wake,
            TokenClass::LogWrite,
            TokenClass::Fsync,
            TokenClass::CkptWrite,
            TokenClass::CkptSync,
            TokenClass::ManifestSync,
            TokenClass::TierRead,
            TokenClass::TierFlushWrite,
            TokenClass::TierFlushSync,
            TokenClass::ZeroFillWrite,
            TokenClass::TierOpen,
            TokenClass::TierClose,
            TokenClass::TierCreate,
            TokenClass::DirSync,
            TokenClass::ExtentWrite,
            TokenClass::ExtentSync,
            TokenClass::ExtentClose,
        ] {
            for (slot, generation) in
                [(0, 0), (1, u32::MAX), (MAX_SLOT, 7u32), (0xAB_CDEF, 0xDEAD_BEEF)]
            {
                let t = CompletionToken::new(class, slot, generation);
                assert_eq!(t.class(), class);
                assert_eq!(t.slot(), slot);
                assert_eq!(t.generation(), generation);
                assert_eq!(CompletionToken::from_u64(t.as_u64()), Some(t));
            }
        }
    }

    #[test]
    #[should_panic(expected = "exceeds 24 bits")]
    fn oversized_slot_panics() {
        let _ = CompletionToken::new(TokenClass::Recv, MAX_SLOT + 1, 0);
    }

    #[test]
    fn unknown_class_byte_is_rejected() {
        assert_eq!(CompletionToken::from_u64(u64::MAX), None);
        let past_the_last = (TokenClass::ExtentClose as u64 + 1) << (SLOT_BITS + GEN_BITS);
        assert_eq!(CompletionToken::from_u64(past_the_last), None);
    }
}

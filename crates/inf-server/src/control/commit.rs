//! The publication of an acceptance (ADR-0189 D2, ADR-0216 D20): the one
//! place the catalog writer writes `META`. [`CatalogWriter::commit`] is the
//! one tail of its three acceptance paths (a namespace request, a
//! declaration delta, an applied readiness batch), and the swap is private
//! to this module, so a path that skips the cuts or publishes before the
//! swap does not compile. `inf_log::meta::write_meta` is a clippy
//! `disallowed-methods` entry whose one allow in production is the swap's.
//!
//! | Step | Event | Effect |
//! |---|---|---|
//! | moved | the `META` swap returns | gauges and counters, then slot and word, then every hint |
//! | moved | the swap fails | the host's fail-stop: nothing names what is not durable |

use std::path::Path;

use inf_store::ddl::{AnswerSlot, RefusalFamily, TakenEpoch, Verdict};

use super::CatalogWriter;

/// A cut's error: the writer stops at `point` as a power cut would stop it.
/// The host that drains the detached inbox boots from the disk; on the
/// control thread it is the fail-stop.
fn cut(point: &'static str) -> std::io::Error {
    std::io::Error::other(format!("fault point {point}: the catalog writer stops here"))
}

impl CatalogWriter {
    /// The publication of one acceptance: the `META` swap, then the gauges
    /// and the counters, then the slot and the word (ADR-0189 D2), then
    /// every hint (ADR-0216 D20). A cut lands at each of its three steps
    /// here and nowhere else, so every path that swaps is cut at the same
    /// three.
    ///
    /// # Errors
    /// The `META` swap failed, the host's fail-stop; or a cut fired, and
    /// the writer stops where a power cut would stop it.
    pub(super) fn commit<F: inf_log::fs::SegmentFs, R: RefusalFamily>(
        &mut self,
        taken: TakenEpoch,
        slot: Option<AnswerSlot<R>>,
        verdict: Verdict<R>,
        payload: &[u8],
        fs: &F,
        data_dir: &Path,
    ) -> std::io::Result<()> {
        if inf_foundation::fault::fire(crate::fault::CATALOG_CUT_BEFORE_SWAP) {
            return Err(cut(crate::fault::CATALOG_CUT_BEFORE_SWAP));
        }
        // ADR-0216 D11.4: a payload whose book names a named namespace the
        // shaped section lacks is one no boot decodes. The book and the
        // section are the writer's own state, so the writer stops here, before
        // the swap, rather than leave a data directory that cannot boot.
        if !cfg!(inf_canary_idx_payload_ns_unchecked) {
            let held = self.book.section().namespaces_held(&self.namespaces.entries);
            assert!(held.is_ok(), "the book names a namespace its payload lacks: {held:?}");
        }
        // Canary: the verdict is answered over a payload not yet durable.
        if cfg!(any(inf_canary_ns_answer_before_swap, inf_canary_idx_answer_before_swap)) {
            self.publish_gauges();
            let published = self.grants.publish();
            self.epochs.answer(taken, slot, verdict, published);
            return self.swap(payload, fs, data_dir);
        }
        self.swap(payload, fs, data_dir)?;
        if inf_foundation::fault::fire(crate::fault::CATALOG_CUT_AFTER_SWAP) {
            return Err(cut(crate::fault::CATALOG_CUT_AFTER_SWAP));
        }
        // Canary: only a readiness batch, the one acceptance with no slot,
        // writes the hint, so the ranks a retirement moved keep their records.
        let hints = slot.is_none() || !cfg!(inf_canary_idx_hint_patched);
        self.publish_gauges();
        self.publish_counters();
        let published = self.grants.publish();
        self.epochs.answer(taken, slot, verdict, published);
        if inf_foundation::fault::fire(crate::fault::CATALOG_CUT_AFTER_ANSWER) {
            return Err(cut(crate::fault::CATALOG_CUT_AFTER_ANSWER));
        }
        if hints {
            self.publish_hints();
        }
        Ok(())
    }

    /// The counters of the book as `META` now holds it: at the boot, and
    /// after each swap, never before one (ADR-0216 D4).
    pub(super) fn publish_counters(&self) {
        self.handle.index_counters.publish(self.book.section());
    }

    /// Canary: a refusal writes the payload it did not move.
    #[cfg(any(inf_canary_idx_refusal_writes, inf_canary_ns_refusal_writes_meta))]
    pub(super) fn write_unmoved<F: inf_log::fs::SegmentFs>(
        &self,
        fs: &F,
        data_dir: &Path,
    ) -> std::io::Result<()> {
        self.swap(&self.payload(), fs, data_dir)
    }

    /// The one `META` swap. Nothing of it is published before it returns.
    fn swap<F: inf_log::fs::SegmentFs>(
        &self,
        payload: &[u8],
        fs: &F,
        data_dir: &Path,
    ) -> std::io::Result<()> {
        // Canary: the hint names a generation whose `Ready` is not durable.
        if cfg!(inf_canary_idx_hint_before_swap) {
            self.publish_hints();
        }
        #[allow(
            clippy::disallowed_methods,
            reason = "catalog: the catalog writer's one swap, behind commit's cuts (ADR-0189 D2)"
        )]
        inf_log::meta::write_meta(fs, data_dir, payload)?;
        Ok(())
    }
}

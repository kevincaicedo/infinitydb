//! The boot's catalog behind its own barrier (ADR-0243 D2): a drop renames
//! `META`, and the name it left may be in the cache alone, so a boot that
//! swept a dropped namespace's files on its word could lose them under the
//! catalog a power cut brings back.
#![cfg_attr(
    not(test),
    deny(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_possible_wrap,
        clippy::arithmetic_side_effects
    )
)]

use std::io;
use std::path::Path;

use inf_log::fs::SegmentFs;
use inf_log::meta::{read_meta, sync_names};

use super::NsCatalog;

impl NsCatalog {
    /// The catalog `data_dir`'s `META` holds, or `None` with no `META`: a
    /// read, which says nothing of what a power cut leaves. A boot opens
    /// [`DurableCatalog`].
    ///
    /// # Errors
    /// The read's; `InvalidData` on envelope or schema corruption, never
    /// guessed around.
    pub fn read<F: SegmentFs>(fs: &F, data_dir: &Path) -> io::Result<Option<NsCatalog>> {
        let Some(payload) = read_meta(fs, data_dir)? else { return Ok(None) };
        let decoded = NsCatalog::decode(&payload);
        let invalid = |e| io::Error::new(io::ErrorKind::InvalidData, format!("{e}"));
        decoded.map(Some).map_err(invalid)
    }
}

/// The catalog a boot acts on: the one a power cut from here on leaves. Its
/// one maker is [`open`](DurableCatalog::open), so what a boot unlinks on a
/// tombstone goes behind the tombstone's barrier (ADR-0243 D2):
///
/// ```compile_fail,E0423
/// let _ = inf_store::DurableCatalog(None);
/// ```
///
/// ```compile_fail,E0308
/// let cfg = inf_store::StoreConfig::default();
/// let catalog = inf_store::NsCatalog::empty();
/// let _ = inf_store::KeyspaceSeed::Cataloged { cfg, catalog };
/// ```
#[derive(Clone, Debug)]
pub struct DurableCatalog(Option<NsCatalog>);

impl DurableCatalog {
    /// Reads `data_dir`'s `META`, then syncs the directory, a `META` there or
    /// none: a drop's rename or a first create's may be as it left them.
    ///
    /// # Errors
    /// The read's, as [`NsCatalog::read`]; the barrier's. Either refuses the
    /// boot: nothing in the directory has been touched.
    pub fn open<F: SegmentFs>(fs: &F, data_dir: &Path) -> io::Result<DurableCatalog> {
        let catalog = NsCatalog::read(fs, data_dir)?;
        // Canary: the boot trusts the name it read.
        if !cfg!(inf_canary_catalog_undurable) {
            sync_names(fs, data_dir)?;
        }
        Ok(DurableCatalog(catalog))
    }

    /// What `META` held; `None` where the directory had none.
    #[must_use]
    pub fn found(&self) -> Option<&NsCatalog> {
        self.0.as_ref()
    }

    /// What a keyspace is seeded with: `META`'s, or the empty catalog of a
    /// fresh data directory.
    #[must_use]
    pub fn into_catalog(self) -> NsCatalog {
        self.0.unwrap_or_else(NsCatalog::empty)
    }
}

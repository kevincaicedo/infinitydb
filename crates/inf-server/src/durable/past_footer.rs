//! Canary: the staging an `await` between an apply and its stage would give
//! (ADR-0221 D1's premise that the two are one poll). The `everysec` effects
//! applied while a checkpoint walks stage, in order, in the first poll after
//! its footer's push: past the end that footer read.

use inf_log::{DocLineage, FsyncClass, MutationEffect, NsId};

/// One effect held, owned: the two families the canary's targets write.
enum Held {
    Set { ns: NsId, key: Vec<u8>, value: Vec<u8> },
    Delete { ns: NsId, key: Vec<u8> },
    ExpireAt { ns: NsId, at_unix_ms: u64, key: Vec<u8> },
    DocFull { ns: NsId, key: Vec<u8>, lineage: DocLineage, version: u32, idoc: Vec<u8> },
}

/// The effects held, oldest first, and how many were staged past a footer.
#[derive(Default)]
pub(super) struct PastFooter {
    held: Vec<Held>,
    pub(super) staged: u64,
}

impl Held {
    /// `None` for a family the canary's targets do not write: staged at once.
    fn of(effect: &MutationEffect<'_>) -> Option<Held> {
        Some(match *effect {
            MutationEffect::StringSet { ns, key, value } => {
                Held::Set { ns, key: key.to_vec(), value: value.to_vec() }
            }
            MutationEffect::Delete { ns, key } => Held::Delete { ns, key: key.to_vec() },
            MutationEffect::ExpireAt { ns, at_unix_ms, key } => {
                Held::ExpireAt { ns, at_unix_ms, key: key.to_vec() }
            }
            MutationEffect::DocFull { ns, key, lineage, version, idoc } => {
                let (key, idoc) = (key.to_vec(), idoc.to_vec());
                Held::DocFull { ns, key, lineage, version, idoc }
            }
            MutationEffect::NsOp { .. }
            | MutationEffect::CkptBegin { .. }
            | MutationEffect::DocDelta { .. }
            | MutationEffect::StringSetExtent { .. }
            | MutationEffect::ColdDisplace { .. } => return None,
        })
    }

    fn effect(&self) -> MutationEffect<'_> {
        match self {
            Held::Set { ns, key, value } => MutationEffect::StringSet { ns: *ns, key, value },
            Held::Delete { ns, key } => MutationEffect::Delete { ns: *ns, key },
            Held::ExpireAt { ns, at_unix_ms, key } => {
                MutationEffect::ExpireAt { ns: *ns, at_unix_ms: *at_unix_ms, key }
            }
            Held::DocFull { ns, key, lineage, version, idoc } => {
                let (lineage, version) = (*lineage, *version);
                MutationEffect::DocFull { ns: *ns, key, lineage, version, idoc }
            }
        }
    }
}

impl<F: inf_log::fs::SegmentFs> super::DurableCell<F> {
    /// Whether `effect` is held: an `everysec` apply of a walk's.
    pub(super) fn hold_past_footer(
        &mut self,
        effect: &MutationEffect<'_>,
        class: FsyncClass,
    ) -> bool {
        if class != FsyncClass::Everysec || !self.ckpt.walks() {
            return false;
        }
        let held = Held::of(effect);
        let holds = held.is_some();
        self.past_footer.held.extend(held);
        holds
    }

    /// Stages what a walk's end left held, in order: each poll's first act.
    pub(super) fn stage_past_footer(&mut self) {
        if self.past_footer.held.is_empty() || self.ckpt.walks() {
            return;
        }
        let held = std::mem::take(&mut self.past_footer.held);
        for effect in &held {
            self.stage_now(&effect.effect(), FsyncClass::Everysec);
        }
        self.past_footer.staged += held.len() as u64;
    }
}

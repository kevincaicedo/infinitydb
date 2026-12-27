//! The `m4-recovery` sweep's shard: what its runs add up to, its engagement
//! clauses and its summary.

use inf_sim::driver::Fold;

use crate::closest_boot;

/// `m4-recovery`'s shard: the seed classes and arms that must actually occur
/// across it (ADR-0045 D4: coverage disclosed, never assumed).
#[derive(Default)]
pub(crate) struct RecoveryFold {
    refs: u64,
    images: u64,
    cuts_before: u64,
    flush_lag: u64,
    live_entries: u64,
    longer_files: u64,
    exact_files: u64,
    files_measured: u64,
    chunks_under_walk: u64,
    relocations: u64,
    files_retired: u64,
    files_unlinked: u64,
    boot_gc: u64,
    blobs: u64,
    blob_orphans: u64,
    blob_reclaims: u64,
    shadow_opened: u64,
    shadow_at_cut: u64,
    shadow_reformed: u64,
    shadow_same_key: u64,
    shadow_collision: u64,
    shadow_collide_ops: u64,
    shadow_settled_at_boot: u64,
    shadow_drain_checks: u64,
    shadow_multi_winners: u64,
    shadow_multi_dels: u64,
    shadow_twin_origin_rows: u64,
    shadow_twin_origins_covered: u64,
    shadow_held_rows: u64,
    shadow_held_reformed: u64,
    shadow_held_not_restored: u64,
    // ADR-0174 D6: the boots that demoted, the fitting boots the zero set
    // was checked on, and boot replay's counters.
    demoting_boots: u64,
    fitting_boots: u64,
    boot_replay: inf_store::ReplayCounters,
    writer_parks: u64,
    two_crash_removed: u64,
    two_crash_skipped: u64,
    // ADR-0174 D2 rule 6: the spec-variant seeds and their long records
    // (the pads are `boot_replay.pads_placed`).
    variant_seeds: u64,
    long_records: u64,
    seal_census: inf_sim::SealCensus,
}

impl Fold for RecoveryFold {
    type Report = inf_sim::RecoveryReport;

    fn absorb(&mut self, report: &Self::Report) {
        self.demoting_boots += report.demoting_boots;
        self.fitting_boots += report.fitting_boots_checked;
        self.boot_replay.absorb(report.boot_replay);
        self.writer_parks += report.writer_parks;
        self.two_crash_removed += report.two_crash_markers_removed;
        self.two_crash_skipped += report.two_crash_unit_past_window;
        self.variant_seeds += u64::from(report.spec_variant.is_some());
        self.long_records += report.long_records_written;
        self.seal_census.absorb(report.seal_census);
        self.shadow_held_rows += report.shadow_held_rows;
        self.shadow_held_reformed += report.shadow_held_reformed;
        self.shadow_held_not_restored += report.shadow_held_not_restored;
        self.shadow_multi_winners += report.shadow_multi_ticket_winners;
        self.shadow_multi_dels += report.shadow_multi_ticket_dels;
        self.shadow_twin_origin_rows += report.shadow_twin_origin_rows;
        self.shadow_twin_origins_covered += report.shadow_twin_origins_covered;
        self.shadow_opened += report.shadow_opened;
        self.shadow_at_cut += report.shadow_open_at_cut;
        self.shadow_reformed += report.shadow_reformed;
        self.shadow_same_key += report.shadow_same_key;
        self.shadow_collision += report.shadow_collision;
        self.shadow_collide_ops += report.shadow_collide_ops;
        self.shadow_settled_at_boot += report.shadow_settled_at_boot;
        self.shadow_drain_checks += report.shadow_drain_checks;
        self.refs += report.refs_emitted;
        self.images += report.images_emitted;
        self.cuts_before += report.cut_before_publish;
        self.flush_lag += report.flush_lag_lives;
        self.live_entries += report.live_entries_emitted;
        self.longer_files += report.longer_files_restored;
        self.exact_files += report.exact_files_restored;
        self.files_measured += report.files_measured;
        self.chunks_under_walk += report.chunks_under_walk;
        self.relocations += report.relocations;
        self.files_retired += report.files_retired;
        self.files_unlinked += report.files_unlinked;
        self.boot_gc += report.unlinks_left_to_boot_gc;
        self.blobs += report.blobs_written;
        self.blob_orphans += report.blob_orphans_planted;
        self.blob_reclaims += report.blob_extents_reclaimed;
    }

    fn coverage(&self) -> String {
        format!("{}{}", self.coverage_lives(), self.coverage_boots())
    }

    fn manifest_tail(&self) -> String {
        let Self {
            refs,
            images,
            cuts_before,
            flush_lag,
            live_entries,
            longer_files,
            exact_files,
            files_measured,
            chunks_under_walk,
            relocations,
            files_retired,
            files_unlinked,
            boot_gc,
            blobs,
            blob_orphans,
            blob_reclaims,
            shadow_opened,
            shadow_at_cut,
            shadow_reformed,
            shadow_same_key,
            shadow_collision,
            shadow_collide_ops,
            shadow_settled_at_boot,
            shadow_drain_checks,
            shadow_multi_winners,
            shadow_multi_dels,
            shadow_twin_origin_rows,
            shadow_twin_origins_covered,
            shadow_held_rows,
            shadow_held_reformed,
            shadow_held_not_restored,
            ..
        } = self;
        format!(
            "refs={refs} images={images} cut_before_publish={cuts_before} \
             flush_lag_lives={flush_lag} live_set_entries={live_entries} \
             longer_files_restored={longer_files} exact_files_restored={exact_files} \
             files_measured={files_measured} chunks_under_walk={chunks_under_walk} \
             relocations={relocations} \
             files_retired={files_retired} files_unlinked={files_unlinked} \
             unlinks_boot_gc={boot_gc} blobs={blobs} blob_orphans={blob_orphans} \
             blob_reclaims={blob_reclaims} \
             shadow_opened={shadow_opened} shadow_at_cut={shadow_at_cut} \
             shadow_reformed={shadow_reformed} shadow_same_key={shadow_same_key} \
             shadow_collision={shadow_collision} shadow_collide_ops={shadow_collide_ops} \
             shadow_settled_at_boot={shadow_settled_at_boot} \
             shadow_drain_checks={shadow_drain_checks} \
             shadow_multi_winners={shadow_multi_winners} \
             shadow_multi_dels={shadow_multi_dels} \
             shadow_twin_origin_rows={shadow_twin_origin_rows} \
             shadow_twin_origins_covered={shadow_twin_origins_covered} \
             shadow_held_rows={shadow_held_rows} \
             shadow_held_reformed={shadow_held_reformed} \
             shadow_held_not_restored={shadow_held_not_restored}"
        )
    }

    fn shard_end_clauses(&self) -> Vec<String> {
        Vec::new()
    }
}

impl RecoveryFold {
    fn coverage_lives(&self) -> String {
        let Self {
            refs,
            images,
            cuts_before,
            flush_lag,
            live_entries,
            longer_files,
            exact_files,
            files_measured,
            chunks_under_walk,
            relocations,
            files_retired,
            files_unlinked,
            boot_gc,
            blobs,
            blob_orphans,
            blob_reclaims,
            shadow_opened,
            shadow_at_cut,
            shadow_reformed,
            shadow_same_key,
            shadow_collision,
            shadow_collide_ops,
            shadow_settled_at_boot,
            shadow_drain_checks,
            shadow_multi_winners,
            shadow_multi_dels,
            shadow_twin_origin_rows,
            shadow_twin_origins_covered,
            shadow_held_rows,
            shadow_held_reformed,
            shadow_held_not_restored,
            ..
        } = self;
        format!(
            "{refs} refs, {images} images, \
             {cuts_before} cut-before-publish lives, {flush_lag} flush-lag lives, \
             {live_entries} live-set entries ({longer_files} restored onto a longer file, \
             {exact_files} exact beside live records), {files_measured} files measured \
             ({chunks_under_walk} chunks back under a walk), {relocations} relocations, \
             {files_retired} retired, {files_unlinked} unlinked, \
             {boot_gc} left-to-boot-gc, {blobs} blobs, {blob_orphans} orphans-planted, \
             {blob_reclaims} blob-reclaims; shadow {shadow_opened} opened, \
             {shadow_at_cut} open at a cut, {shadow_reformed} re-formed by recovery, \
             {shadow_same_key} same-key / {shadow_collision} collision verdicts; \
             {shadow_collide_ops} ops on crafted colliding pairs, \
             {shadow_settled_at_boot} slots settled at boot, {shadow_drain_checks} \
             DBSIZE-drain checks; rebuilt multi-ticket winners {shadow_multi_winners} \
             ({shadow_multi_dels} DELs drained them), twin-with-origins rows \
             {shadow_twin_origin_rows} ({shadow_twin_origins_covered} origins covered by \
             DEL markers), held-across-the-walk rows {shadow_held_rows} \
             ({shadow_held_reformed} re-formed at boot, {shadow_held_not_restored} not \
             restored by an older manifest); "
        )
    }

    fn coverage_boots(&self) -> String {
        let Self {
            demoting_boots,
            fitting_boots,
            boot_replay,
            writer_parks,
            two_crash_removed,
            two_crash_skipped,
            variant_seeds,
            long_records,
            seal_census,
            ..
        } = self;
        format!(
            "boots {demoting_boots} demoting / \
             {fitting_boots} fitting checked, boot replay {} demote steps / {} tier bytes / \
             {} settle reads / {} same-key / {} distinct / {} deletes verified / {} blob \
             releases, {writer_parks} writer parks, {two_crash_removed} two-crash refs \
             removed by a marker ({two_crash_skipped} rows skipped: unit past the raised \
             window); spec-variant seeds {variant_seeds}, {long_records} long records, {} \
             pads placed; boot files censused {} (capacity {} / gap {} / shutdown {} \
             seals), {} page pads crossed, against a summed bound of {} (closest boot: {})",
            boot_replay.demote_steps,
            boot_replay.tier_bytes,
            boot_replay.settle_reads,
            boot_replay.settled_same_key,
            boot_replay.settled_distinct,
            boot_replay.deletes_verified,
            boot_replay.blob_releases,
            boot_replay.pads_placed,
            seal_census.files,
            seal_census.capacity_seals,
            seal_census.gap_seals,
            seal_census.shutdown_seals,
            seal_census.page_pads,
            seal_census.bound,
            closest_boot(seal_census.closest)
        )
    }
}

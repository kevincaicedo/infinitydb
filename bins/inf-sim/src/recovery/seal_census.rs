//! The boot-file census of an `m4-recovery` run: every tier file a boot
//! sealed, judged by the seal that made it and counted against the
//! files-sealed bound at the span the boot flushed.

use super::*;

/// One boot-sealed tier file, as its header and footer state it.
struct BootFile {
    id: u32,
    base: u64,
    len: u64,
    reason: SealReason,
}

/// What the boot-file census read (`census_boot_files`), summed over the
/// boots: the files the boots sealed, by the seal that made each, and the
/// page pads their flushes crossed (engagement, disclosed).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct SealCensus {
    pub files: u64,
    pub capacity_seals: u64,
    pub gap_seals: u64,
    pub shutdown_seals: u64,
    pub page_pads: u64,
    /// The files-sealed bound at each boot's `D` ([`judge_file_count`]),
    /// summed, and the boot whose files were the largest share of its own
    /// bound, as `(files, bound)` — the count judged, disclosed.
    pub bound: u64,
    pub closest: Option<(u64, u64)>,
}

impl SealCensus {
    /// Adds `other` field by field (a sweep's fold of its seeds), keeping
    /// the closer of the two closest boots.
    pub fn absorb(&mut self, other: SealCensus) {
        let SealCensus {
            files,
            capacity_seals,
            gap_seals,
            shutdown_seals,
            page_pads,
            bound,
            closest,
        } = other;
        self.files += files;
        self.capacity_seals += capacity_seals;
        self.gap_seals += gap_seals;
        self.shutdown_seals += shutdown_seals;
        self.page_pads += page_pads;
        self.bound += bound;
        // Closer: the larger share of its bound, `f₁ ÷ b₁ > f₀ ÷ b₀`,
        // cross-multiplied in u128: each factor is a u64 count.
        let product = |a: u64, b: u64| u128::from(a) * u128::from(b);
        self.closest = match (self.closest, closest) {
            (Some((f0, b0)), Some((f1, b1))) if product(f1, b0) > product(f0, b1) => Some((f1, b1)),
            (ours, theirs) => ours.or(theirs),
        };
    }
}

/// The boot-file census, per boot (ADR-0174 D2 rules 5 and 6; the record's
/// §6 second row and §8's seal-reason clause). It reads the tier directory
/// and each file's header and footer, not the pipeline's catalogue or
/// counters: every tier file no manifest section names is this boot's, as
/// the boot removed the dead life's before it wrote (D4). Their count must
/// be the pipeline's `files_sealed`, each is judged by the seal that made
/// it ([`judge_boot_files`]), and the count by its bound at the span the
/// boot flushed and the longest range ([`judge_file_count`]). Returns what
/// it read.
pub(super) fn census_boot_files(
    (disk, shard): (&SimDisk, &Path),
    tier: &TierNsManifest,
    (space, longest_range): (&inf_store::AddressSpace, u64),
    counters: &ReplayCounters,
    report: &mut RecoveryReport,
    life_index: u64,
) -> SealCensus {
    let cold = shard.join("cold");
    let names = match disk.list_dir(&cold) {
        Ok(names) => names,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            report
                .violations
                .push(Clause::here(), format!("life {life_index}: tier directory unreadable: {e}"));
            return SealCensus::default();
        }
    };
    let mut census = SealCensus::default();
    let mut files: Vec<BootFile> = Vec::new();
    for name in names {
        let Some(id) = parse_tier_file_name(&name) else { continue };
        if tier.files.iter().any(|m| m.id == id) {
            continue;
        }
        census.files += 1;
        match probe_tier_file(disk, &cold.join(&name)) {
            Ok((header, Some(footer))) => files.push(BootFile {
                id,
                base: header.identity.base.to_raw(),
                len: footer.data_len,
                reason: footer.reason,
            }),
            Ok((_, None)) => report.violations.push(
                Clause::here(),
                format!("life {life_index}: boot file {id} is not sealed after the hand-over"),
            ),
            Err(e) => {
                report.violations.push(
                    Clause::here(),
                    format!("life {life_index}: boot file {id} unreadable: {e}"),
                );
            }
        }
    }
    let gap = judge_boot_files(&mut files, space, &mut census, report, life_index);
    judge_file_count(space, (longest_range, gap), &mut census, report, life_index);
    if census.files != counters.files_sealed {
        report.violations.push(
            Clause::here(),
            format!(
                "life {life_index}: FILES-SEALED VIOLATION: the tier directory holds {} boot \
             files, the boot pipeline counted {} sealed",
                census.files, counters.files_sealed
            ),
        );
    }
    report.trace_hash = hash64(
        &[census.files.to_le_bytes(), census.page_pads.to_le_bytes()].concat(),
        report.trace_hash,
    );
    census
}

/// Judges a boot's sealed files in address order, each by the seal that
/// made it ([`judge_boot_file`]), and counts the page pads among the gaps:
/// a gap that does not end at a ring top. A ring-top hole or pad ends at
/// one, a page pad at a page boundary below it, and neither follows the
/// other (D2 rule 6's proof), so the count is exact for the pads the flush
/// crossed; a pad still in RAM at the hand-over sealed nothing. The gap
/// seals are at most the gap term, ⌈D ÷ ring⌉ + page pads for `D` the span
/// the boot flushed: one per ring top crossed, one per page pad. Returns
/// the gap term.
fn judge_boot_files(
    files: &mut [BootFile],
    space: &inf_store::AddressSpace,
    census: &mut SealCensus,
    report: &mut RecoveryReport,
    life_index: u64,
) -> u64 {
    files.sort_unstable_by_key(|f| f.base);
    let origin = space.life_origin().to_raw();
    let flushed = space.flushed().to_raw();
    let ring = space.ring_bytes();
    let mut end = origin;
    // Bound: one visit per boot file, then the gap that may end the span.
    for (i, file) in files.iter().enumerate() {
        if file.base < end {
            report.violations.push(
                Clause::here(),
                format!(
                    "life {life_index}: boot file {} at {} overlaps the range ending at {end}",
                    file.id, file.base
                ),
            );
        } else if file.base > end && !(file.base - origin).is_multiple_of(ring) {
            census.page_pads += 1;
        }
        end = file.base + file.len;
        judge_boot_file(file, files.get(i + 1), flushed, census, report, life_index);
    }
    if flushed > end && !(flushed - origin).is_multiple_of(ring) {
        census.page_pads += 1;
    }
    let gap = (flushed - origin).div_ceil(ring) + census.page_pads;
    if census.gap_seals > gap {
        report.violations.push(
            Clause::here(),
            format!(
                "life {life_index}: FILES-SEALED VIOLATION: {} gap seals, above ⌈{} ÷ {ring}⌉ + {} \
             page pads",
                census.gap_seals,
                flushed - origin,
                census.page_pads
            ),
        );
    }
    gap
}

/// A boot's sealed files against their bound, term by term, every term at
/// one `D`: the span the boot flushed, `flushed − life origin`, holes and
/// pads included. Ring tops lie one ring apart from the life origin, so
/// the gap term needs the span; the capacity term counts record bytes,
/// which are at most `D`. Capacity seals are at most [`capacity_term`],
/// gap seals at most the gap term ([`judge_boot_files`]), and the
/// hand-over seals [`HAND_OVER_SEALS`]: the files are at most the sum.
fn judge_file_count(
    space: &inf_store::AddressSpace,
    (longest_range, gap): (u64, u64),
    census: &mut SealCensus,
    report: &mut RecoveryReport,
    life_index: u64,
) {
    let span = space.flushed().to_raw() - space.life_origin().to_raw();
    let ring = space.ring_bytes();
    let (capacity, form) = capacity_term(span, FILE_CAPACITY, longest_range);
    if census.capacity_seals > capacity {
        report.violations.push(
            Clause::here(),
            format!(
                "life {life_index}: FILES-SEALED-BOUND VIOLATION: {} capacity seals, above {form} \
             = {capacity}",
                census.capacity_seals
            ),
        );
    }
    let bound = capacity + gap + HAND_OVER_SEALS;
    if census.files > bound {
        report.violations.push(
            Clause::here(),
            format!(
                "life {life_index}: FILES-SEALED-BOUND VIOLATION: {} boot files, above {form} + \
             ⌈{span} ÷ {ring}⌉ + {} page pads + {HAND_OVER_SEALS} = {bound}",
                census.files, census.page_pads
            ),
        );
    }
    census.bound = bound;
    census.closest = (census.files > 0).then_some((census.files, bound));
}

/// The capacity term at the span `D`, the file capacity `C` and the
/// longest range `S`, with the form that binds. A capacity seal comes
/// before a range that would take a non-empty file past `C`, and that
/// range opens the next file at the sealed one's end, so the two hold more
/// than `C`; a file is in at most two such pairs: ⌊2D ÷ C⌋ at any `S`.
/// Where `S < C`, each sealed file holds more than `C − S`: ⌊D ÷ (C − S)⌋
/// as well, and the smaller binds.
fn capacity_term(span: u64, file_capacity: u64, longest_range: u64) -> (u64, String) {
    let pairs = 2 * span / file_capacity;
    if longest_range < file_capacity {
        let ranges = span / (file_capacity - longest_range);
        if ranges < pairs {
            return (ranges, format!("⌊{span} ÷ ({file_capacity} − {longest_range})⌋"));
        }
    }
    (pairs, format!("⌊2 × {span} ÷ {file_capacity}⌋"))
}

/// One boot file against its seal. The reason is one the live flush gives
/// (D2 rule 5): never the stall seal, nor the reseal of a manifested file.
/// A capacity seal comes before a range that would overflow the file, which
/// the writer puts at once in a new file at the sealed one's end
/// (`TierFlush::append_range`): so the successor starts there and the two
/// hold more than one capacity. A file sealed so may hold as little as a
/// byte when the range is a whole demote step's span, which is why each
/// seal is judged pairwise and their count by [`capacity_term`]. A gap
/// seal is followed by a gap; the shutdown seal is the hand-over's, on the
/// last file.
fn judge_boot_file(
    file: &BootFile,
    next: Option<&BootFile>,
    flushed: u64,
    census: &mut SealCensus,
    report: &mut RecoveryReport,
    life_index: u64,
) {
    let (id, end) = (file.id, file.base + file.len);
    let broken =
        match file.reason {
            SealReason::Capacity => {
                census.capacity_seals += 1;
                let overflowed =
                    next.is_some_and(|n| n.base == end && file.len + n.len > FILE_CAPACITY);
                (!overflowed).then(|| {
                format!(
                    "boot file {id} sealed at capacity with {} bytes, and no successor at {end} \
                     took a range that would overflow {FILE_CAPACITY} bytes",
                    file.len
                )
            })
            }
            SealReason::RingTopGap => {
                census.gap_seals += 1;
                let gap_follows = next.map_or(flushed > end, |n| n.base > end);
                (!gap_follows)
                    .then(|| format!("boot file {id} sealed for a gap, and none follows {end}"))
            }
            SealReason::Shutdown => {
                census.shutdown_seals += 1;
                next.map(|_| format!("boot file {id} sealed at the hand-over, below another"))
            }
            reason @ (SealReason::Recovered | SealReason::Stall) => {
                report.violations.push(Clause::here(), format!(
                "life {life_index}: SEAL-REASON VIOLATION: boot file {id} sealed {reason:?}; a \
                 boot seals only at the capacity target, before a gap and at the hand-over"
            ));
                None
            }
        };
    if let Some(broken) = broken {
        report
            .violations
            .push(Clause::here(), format!("life {life_index}: FILES-SEALED VIOLATION: {broken}"));
    }
}

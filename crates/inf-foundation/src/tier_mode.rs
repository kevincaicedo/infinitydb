//! A tier file's I/O mode, which the log's filesystem seam and the driver's
//! file operations both name: one type, below both.

/// Tier-file I/O mode (ADR-0054): `Buffered` rides the kernel page cache;
/// `Direct` bypasses it (`O_DIRECT`) for deterministic memory accounting
/// (L5 — page-cache bytes holding tier contents belong to no allocation
/// domain). A per-*file* decision fixed at creation: the cold-read fd is
/// the writer's fd, and mixing modes on one file is the `open(2)`
/// coherence hazard the per-file shape removes structurally. Durability
/// is mode-independent: `O_DIRECT` bypasses the page cache, not the
/// device write cache — the fdatasync barrier stands either way (D7).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum TierIoMode {
    /// Kernel page cache (the pre-S09 behavior; the config fallback).
    Buffered,
    /// `O_DIRECT`, verified at open — never a silent fallback (D3).
    Direct,
}

impl TierIoMode {
    /// The mode a namespace gets without `TIER-IO-MODE`: `Direct` on Linux
    /// (ADR-0054 D5), `Buffered` on the kqueue/macOS dev tier, which has no
    /// `O_DIRECT` (D6). An explicit `Direct` there still fails at file
    /// creation (D3).
    pub const PLATFORM_DEFAULT: TierIoMode =
        if cfg!(target_os = "linux") { TierIoMode::Direct } else { TierIoMode::Buffered };
}

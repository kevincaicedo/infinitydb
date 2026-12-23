//! The host's pages, and the return of whole ones to the kernel: [`release_pages`] gives back the
//! pages inside memory its caller owns and has not written. The module owns the host page's size
//! and the advice that empties one, which the region's decommit reads from here (ADR-0052 D3).

use core::mem::MaybeUninit;

/// The advice that gives a page back. Linux drops the page in the call, so the resident set falls
/// at once; elsewhere (a development host) the kernel takes it when it runs short.
#[cfg(all(not(miri), target_os = "linux"))]
pub(crate) const PAGE_RETURN_ADVICE: libc::c_int = libc::MADV_DONTNEED;
#[cfg(all(not(miri), not(target_os = "linux")))]
pub(crate) const PAGE_RETURN_ADVICE: libc::c_int = libc::MADV_FREE;

/// The host's page size, a power of two: what `mprotect` and `madvise` align to, 4 KiB on x86-64
/// and 16 KiB on Apple Silicon.
#[cfg(not(miri))]
pub(crate) fn host_page_bytes() -> usize {
    // SAFETY: sysconf has no preconditions; the result is checked.
    let sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    assert!(sz > 0, "sysconf(_SC_PAGESIZE) failed");
    let sz = sz as usize;
    assert!(sz.is_power_of_two(), "host page size {sz} not a power of two");
    sz
}

/// Gives the whole host pages inside `spare` back to the kernel: they leave the resident set, and
/// a slot's first write faults a fresh page in. A page `spare` shares with bytes outside it stays
/// as it is. One system call, or none where no page is whole.
///
/// Safe for every argument: `spare` is borrowed alone, and its type lets any bytes be written into
/// it and none be read back unwritten. The kernel zeroes the pages, keeps their bytes, or on a
/// mapped file brings the file's back; each is such a write. A kernel that refuses (locked memory)
/// leaves the pages resident, which is where they were, so there is no error to return.
#[cfg(not(miri))]
pub fn release_pages<T>(spare: &mut [MaybeUninit<T>]) {
    // Canary: the call is never made, so the pages stay resident.
    if cfg!(inf_canary_release_pages_none) {
        return;
    }
    let bytes = size_of_val(spare);
    let start = spare.as_mut_ptr().cast::<u8>();
    let (offset, len) = whole_pages(start, bytes, host_page_bytes());
    if len == 0 {
        return;
    }
    // SAFETY: `whole_pages` rounds inward, so `[start + offset, + len)` is host-page-aligned and
    // inside `spare`, which is borrowed mutably here and whose every byte may hold any value:
    // whatever the kernel leaves in the pages is a write `MaybeUninit` allows.
    let _refused =
        unsafe { libc::madvise(start.wrapping_add(offset).cast(), len, PAGE_RETURN_ADVICE) };
}

/// Miri models no `madvise`: the loan's slots are de-initialised instead, so a read of one that
/// follows is an error it reports.
#[cfg(miri)]
pub fn release_pages<T>(spare: &mut [MaybeUninit<T>]) {
    spare.fill_with(MaybeUninit::uninit);
}

/// The whole pages of `host` bytes inside the `bytes` from `start`: their first byte's offset from
/// `start` and their length, 0 where none is whole.
#[cfg(not(miri))]
fn whole_pages(start: *mut u8, bytes: usize, host: usize) -> (usize, usize) {
    let into_page = start.addr() & (host - 1);
    // Canary: the range rounds outward, over the bytes of the first and the last page that are not
    // the loan's.
    if cfg!(inf_canary_release_pages_outward) {
        let len = if bytes == 0 { 0 } else { (into_page + bytes).next_multiple_of(host) };
        return (0usize.wrapping_sub(into_page), len);
    }
    let offset = start.align_offset(host);
    let inside = bytes.saturating_sub(offset);
    (offset, inside & !(host - 1))
}

#[cfg(test)]
#[allow(clippy::disallowed_types, reason = "test-only: the kernel's table of this process's pages")]
mod tests {
    use super::*;

    #[cfg(not(miri))]
    fn page_bytes() -> usize {
        host_page_bytes()
    }

    /// Miri's arm of the call reads no page, so a short one keeps the walk of every byte short.
    #[cfg(miri)]
    fn page_bytes() -> usize {
        64
    }

    /// Whether the kernel holds a page for each of the `pages` pages from `start`: bit 63 of its
    /// `/proc/self/pagemap` word (present) or bit 62 (swapped out).
    #[cfg(all(target_os = "linux", not(miri)))]
    fn held(start: *const u8, pages: usize, page: usize) -> Vec<bool> {
        use std::os::unix::fs::FileExt;
        let map = std::fs::File::open("/proc/self/pagemap").expect("this process's page map");
        let mut words = vec![0u8; pages * 8];
        map.read_exact_at(&mut words, (start.addr() / page * 8) as u64).expect("a word a page");
        words.chunks_exact(8).map(|word| word[7] & 0b1100_0000 != 0).collect()
    }

    /// A written block of seven pages lends the bytes from `begin` to `end`. The pages wholly
    /// inside the loan leave the kernel's own table of this process, the others stay, and every
    /// byte outside the loan reads as written.
    fn lend(begin: usize, end: usize) {
        const PAGES: usize = 7;
        const WRITTEN: u8 = 0xA5;
        let page = page_bytes();
        let mut block = vec![MaybeUninit::new(WRITTEN); (PAGES + 1) * page];
        let aligned = block.as_ptr().cast::<u8>().align_offset(page);
        release_pages(&mut block[aligned + begin..aligned + end]);
        // Read before the bytes below, whose reads would fault a page back in.
        #[cfg(all(target_os = "linux", not(miri)))]
        let held = held(block[aligned..].as_ptr().cast(), PAGES, page);
        for (index, byte) in block.iter().enumerate() {
            if (aligned + begin..aligned + end).contains(&index) {
                continue;
            }
            // SAFETY: `vec!` wrote every byte, and this one was never lent.
            let byte = unsafe { byte.assume_init() };
            assert_eq!(byte, WRITTEN, "neighbour-moved: byte {index} of a loan {begin}..{end}");
        }
        #[cfg(all(target_os = "linux", not(miri)))]
        for (index, held) in held.into_iter().enumerate() {
            let inside = begin <= index * page && (index + 1) * page <= end;
            assert_eq!(held, !inside, "pages-kept: page {index} of a loan {begin}..{end}");
        }
    }

    #[test]
    fn whole_pages_go_back_and_no_neighbours_byte_moves() {
        let page = page_bytes();
        let off = [0, 1, page - 1, page, page + 1];
        for begin in off {
            for end in off {
                lend(page + begin, 4 * page + end);
            }
        }
        // Under a page, inside one page and across two; and nothing at all.
        for (begin, end) in [(page + 1, 2 * page - 1), (page + 8, 2 * page + 8), (page, page)] {
            lend(begin, end);
        }
        release_pages::<u64>(&mut []);
        release_pages(&mut [MaybeUninit::<()>::uninit(); 4]);
    }
}

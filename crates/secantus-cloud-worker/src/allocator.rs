//! mimalloc, but for a large block, which has pages of its own that the
//! kernel can move.
//!
//! A `Vec` of a million rows that grows is, in any other allocator, a new
//! block of twice the size beside the old one, copied: for a moment a worker
//! needs three times the memory of the rows it holds. That took one past its
//! limit between two looks at what it uses (`secantus_core::process_memory`,
//! which is told of every block, to look when it matters),
//! and the kernel then ended it and every connection with it. `mremap` grows
//! the block where it is, or moves its page tables; nothing is copied, and
//! the new half takes no memory until it is written.

use std::alloc::{GlobalAlloc, Layout};
use std::ptr::null_mut;

use mimalloc::MiMalloc;
use secantus_core::process_memory::took;

/// A block of this size or more has its own pages. Smaller ones are copied:
/// a system call and fresh pages would cost more.
const LARGE: usize = 8 << 20;

/// A zeroed block C asks for of this size or more is not written to make it
/// so. WiredTiger asks for one of 46 KB for each table it opens, and writes one
/// page in ten of it: the counters of 23 sessions.
const ZEROED: usize = 32 << 10;

pub struct Allocator;

/// C's allocation functions, for WiredTiger: glibc's keep most of what evicted
/// pages leave. mimalloc's `override` feature defines C++'s as well, which
/// the compressors' archive already has.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
mod c {
    use std::ffi::{c_int, c_void};

    macro_rules! mimalloc_as {
        ($($mi:ident $c:ident($($a:ident: $t:ty),*) $(-> $r:ty)?;)*) => {
            extern "C" { $(fn $mi($($a: $t),*) $(-> $r)?;)* }
            $(
                /// # Safety
                /// As C's.
                #[no_mangle]
                unsafe extern "C" fn $c($($a: $t),*) $(-> $r)? {
                    // SAFETY: the caller's.
                    unsafe { $mi($($a),*) }
                }
            )*
        };
    }

    /// # Safety
    /// As C's.
    #[no_mangle]
    unsafe extern "C" fn calloc(count: usize, size: usize) -> *mut c_void {
        extern "C" {
            fn mi_calloc(count: usize, size: usize) -> *mut c_void;
            fn mi_malloc(size: usize) -> *mut c_void;
        }
        // SAFETY: the caller's; the block is of that many bytes.
        unsafe {
            match count.checked_mul(size) {
                Some(bytes) if bytes >= super::ZEROED => {
                    let block = mi_malloc(bytes);
                    super::zero(block.cast(), bytes);
                    block
                }
                _ => mi_calloc(count, size),
            }
        }
    }

    // All else that glibc's manual asks of a replacement.
    mimalloc_as! {
        mi_malloc malloc(size: usize) -> *mut c_void;
        mi_realloc realloc(p: *mut c_void, size: usize) -> *mut c_void;
        mi_free free(p: *mut c_void);
        mi_malloc_usable_size malloc_usable_size(p: *const c_void) -> usize;
        mi_posix_memalign posix_memalign(p: *mut *mut c_void, align: usize, size: usize) -> c_int;
        mi_aligned_alloc aligned_alloc(align: usize, size: usize) -> *mut c_void;
        mi_memalign memalign(align: usize, size: usize) -> *mut c_void;
        mi_valloc valloc(size: usize) -> *mut c_void;
        mi_pvalloc pvalloc(size: usize) -> *mut c_void;
    }
}

/// Freed memory goes back to the host after about a fifth of a second, not
/// ten: a commit or an eviction frees tens of MB that the next one takes
/// from elsewhere, and a worker's limit counts both. Measured 2026-12-29
/// with a 256 MB cache, on three `COPY` loads of 370 MB of rows, the most the
/// process held: 630 MB, 850 with mimalloc's own delay and 780 with glibc's
/// allocator for WiredTiger.
pub(crate) fn give_back_soon() {
    extern "C" {
        fn mi_option_set(option: std::ffi::c_int, value: std::ffi::c_long);
    }
    /// `mi_option_purge_delay`, in milliseconds; an arena takes ten times it.
    const PURGE_DELAY: std::ffi::c_int = 15;
    // SAFETY: an option may be set at any time.
    unsafe { mi_option_set(PURGE_DELAY, 20) };
}

/// Make `size` bytes at `block` zero, if it is not null. The whole pages
/// among them are given up, and are zero, and take memory, when they are next
/// touched. In a copy of a prepared process most of what the allocator has to
/// give is memory that process wrote: writing it would first copy it.
///
/// # Safety
/// `block` is null or of `size` bytes, from the allocator, and nobody else's.
unsafe fn zero(block: *mut u8, size: usize) {
    if block.is_null() {
        return;
    }
    #[cfg(target_os = "linux")]
    {
        const PAGE: usize = 4096;
        let head = block.align_offset(PAGE).min(size);
        let pages = (size - head) / PAGE * PAGE;
        // SAFETY: whole pages of this block, private memory with no file
        // behind it, which reads as zero once given up.
        let given_up = pages > 0
            && unsafe { libc::madvise(block.add(head).cast(), pages, libc::MADV_DONTNEED) } == 0;
        if given_up {
            // SAFETY: what is left of the block at either end.
            unsafe {
                block.write_bytes(0, head);
                block.add(head + pages).write_bytes(0, size - head - pages);
            }
            return;
        }
    }
    // SAFETY: the caller's.
    unsafe { block.write_bytes(0, size) };
}

/// Whether a block of this size is one of ours to map. The caller gives the
/// same size back when it frees the block, so nothing need be remembered.
fn large(size: usize, align: usize) -> bool {
    // No page is smaller than this, and nothing asks for a greater alignment
    // of so large a block.
    cfg!(target_os = "linux") && size >= LARGE && align <= 4096
}

#[cfg(target_os = "linux")]
unsafe fn map(size: usize) -> *mut u8 {
    let block = unsafe {
        libc::mmap(
            null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    };
    if block == libc::MAP_FAILED {
        null_mut()
    } else {
        block.cast()
    }
}

#[cfg(target_os = "linux")]
unsafe fn remap(block: *mut u8, old: usize, new: usize) -> *mut u8 {
    let moved = unsafe { libc::mremap(block.cast(), old, new, libc::MREMAP_MAYMOVE) };
    if moved == libc::MAP_FAILED {
        null_mut()
    } else {
        moved.cast()
    }
}

#[cfg(target_os = "linux")]
unsafe fn unmap(block: *mut u8, size: usize) {
    // It fails only for an address that is not a block's.
    let done = unsafe { libc::munmap(block.cast(), size) };
    debug_assert_eq!(done, 0);
}

#[cfg(not(target_os = "linux"))]
unsafe fn map(_: usize) -> *mut u8 {
    unreachable!("no block is large here")
}
#[cfg(not(target_os = "linux"))]
unsafe fn remap(_: *mut u8, _: usize, _: usize) -> *mut u8 {
    unreachable!("no block is large here")
}
#[cfg(not(target_os = "linux"))]
unsafe fn unmap(_: *mut u8, _: usize) {
    unreachable!("no block is large here")
}

// SAFETY: a block's size says which allocator has it, and its owner gives the
// size back with it. The kernel's pages are zeroed and aligned to 4096.
unsafe impl GlobalAlloc for Allocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        took(layout.size());
        if large(layout.size(), layout.align()) {
            unsafe { map(layout.size()) }
        } else {
            unsafe { MiMalloc.alloc(layout) }
        }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        took(layout.size());
        if large(layout.size(), layout.align()) {
            unsafe { map(layout.size()) }
        } else {
            unsafe { MiMalloc.alloc_zeroed(layout) }
        }
    }

    unsafe fn dealloc(&self, block: *mut u8, layout: Layout) {
        if large(layout.size(), layout.align()) {
            unsafe { unmap(block, layout.size()) }
        } else {
            unsafe { MiMalloc.dealloc(block, layout) }
        }
    }

    unsafe fn realloc(&self, block: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let old = layout.size();
        took(size.saturating_sub(old));
        match (large(old, layout.align()), large(size, layout.align())) {
            (true, true) => unsafe { remap(block, old, size) },
            (false, false) => unsafe { MiMalloc.realloc(block, layout, size) },
            // From one allocator to the other.
            _ => unsafe {
                let to = Layout::from_size_align_unchecked(size, layout.align());
                let moved = self.alloc(to);
                if !moved.is_null() {
                    std::ptr::copy_nonoverlapping(block, moved, old.min(size));
                    self.dealloc(block, layout);
                }
                moved
            },
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    fn check(block: *const u8, len: usize) {
        // SAFETY: `len` bytes of it were written.
        let bytes = unsafe { std::slice::from_raw_parts(block, len) };
        assert!(bytes.iter().enumerate().all(|(i, b)| *b == i as u8));
    }

    #[test]
    fn a_block_keeps_its_bytes_as_it_grows_and_shrinks_over_the_line() {
        let a = Allocator;
        let of = |size| Layout::from_size_align(size, 16).unwrap();
        unsafe {
            let mut size = 1000;
            let mut block = a.alloc(of(size));
            (0..size).for_each(|i| *block.add(i) = i as u8);
            for next in [
                LARGE - 1,
                LARGE,
                LARGE + 1,
                5 * LARGE,
                64 * LARGE + 3,
                LARGE,
                LARGE - 1,
                3 * LARGE,
                2000,
            ] {
                block = a.realloc(block, of(size), next);
                assert!(!block.is_null());
                check(block, size.min(next));
                (0..next).for_each(|i| *block.add(i) = i as u8);
                size = next;
            }
            a.dealloc(block, of(size));
            let zero = a.alloc_zeroed(of(LARGE));
            assert!((0..LARGE).all(|i| *zero.add(i) == 0));
            a.dealloc(zero, of(LARGE));
        }
    }

    /// Written over and asked for again.
    #[test]
    fn a_zeroed_block_is_zero_and_takes_no_memory_until_it_is_written() {
        let resident = || {
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            statm.split(' ').nth(1).unwrap().parse::<usize>().unwrap() * 4096
        };
        for size in [ZEROED - 1, ZEROED, ZEROED + 1, 50_000, 300_000, LARGE - 1] {
            for _ in 0..3 {
                unsafe {
                    let blocks: Vec<_> = (0..20)
                        .map(|_| libc::calloc(size, 1).cast::<u8>())
                        .collect();
                    for block in &blocks {
                        let bytes = std::slice::from_raw_parts_mut(*block, size);
                        assert!(bytes.iter().all(|b| *b == 0));
                        bytes.fill(0xff);
                    }
                    blocks.into_iter().for_each(|b| libc::free(b.cast()));
                }
            }
        }
        unsafe {
            assert!(libc::calloc(usize::MAX / 2, 3).is_null());
            let before = resident();
            let blocks: Vec<_> = (0..1000).map(|_| libc::calloc(50_000, 1)).collect();
            assert!(resident() < before + (25 << 20));
            blocks.into_iter().for_each(|b| libc::free(b));
        }
    }

    /// WiredTiger allocates with C's functions.
    #[test]
    fn what_c_code_frees_goes_back_to_the_host() {
        extern "C" {
            fn mi_option_get(option: std::ffi::c_int) -> std::ffi::c_long;
            fn mi_is_in_heap_region(p: *const libc::c_void) -> bool;
        }
        let resident = || {
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            statm.split(' ').nth(1).unwrap().parse::<usize>().unwrap() >> 8
        };
        unsafe {
            assert_eq!(mi_option_get(15), 1000, "mimalloc's options moved");
            give_back_soon();
            assert_eq!(mi_option_get(15), 20);
            let pages: Vec<usize> = (0..8000)
                .map(|_| {
                    let p = libc::malloc(32 << 10);
                    assert!(mi_is_in_heap_region(p));
                    p.cast::<u8>().write_bytes(1, 32 << 10);
                    p as usize
                })
                .collect();
            let full = resident();
            // Another thread frees them, as eviction does.
            std::thread::spawn(move || pages.iter().for_each(|p| libc::free(*p as *mut _)))
                .join()
                .unwrap();
            crate::give_freed_memory_back();
            assert!(resident() + 200 < full, "{} of {full} MB", resident());
        }
    }

    #[test]
    fn a_large_block_that_grows_takes_no_memory_until_it_is_written() {
        let resident = || {
            let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
            let pages: usize = statm.split(' ').nth(1).unwrap().parse().unwrap();
            pages * 4096
        };
        let a = Allocator;
        let half = Layout::from_size_align(256 << 20, 16).unwrap();
        unsafe {
            let block = a.alloc(half);
            block.write_bytes(1, half.size());
            let before = resident();
            let block = a.realloc(block, half, 2 * half.size());
            assert!(resident() < before + (64 << 20));
            assert_eq!(*block.add(half.size() - 1), 1);
            a.dealloc(block, Layout::from_size_align(2 * half.size(), 16).unwrap());
        }
    }
}

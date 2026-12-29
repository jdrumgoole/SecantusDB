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

pub struct Allocator;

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

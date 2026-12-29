//! The memory of a graph being built: the heap's as long as it has some
//! left, then a file's, which the system writes out and reads back as it
//! needs to. Nothing in it is freed before all of it is.

use std::alloc::{alloc, dealloc, handle_alloc_error, Layout};
use std::fs::File;
use std::io;
use std::ptr::NonNull;
use std::sync::Mutex;

use memmap2::{MmapMut, MmapOptions};

/// The memory asked of the heap at once, and of the file.
const HEAP_BLOCK: usize = 256 << 10;
const FILE_BLOCK: usize = 32 << 20;
/// What everything in it is aligned to.
const ALIGN: usize = 8;

enum Block {
    Heap(NonNull<u8>, Layout),
    /// Held for its memory alone.
    #[allow(dead_code)]
    File(MmapMut),
}

#[derive(Default)]
struct State {
    /// What is left of the last block.
    at: usize,
    left: usize,
    blocks: Vec<Block>,
    file: Option<File>,
    /// Bytes of `file` in use.
    len: u64,
}

#[derive(Default)]
pub(crate) struct Arena(Mutex<State>);

// SAFETY: the blocks are only owned here; who shares what lies in them is
// the caller's.
unsafe impl Send for Arena {}
unsafe impl Sync for Arena {}

impl Arena {
    /// From here on, take memory from `file`, which is empty.
    pub(crate) fn go_on_in(&mut self, file: File) {
        let state = self.0.get_mut().unwrap_or_else(|e| e.into_inner());
        (state.file, state.at, state.left) = (Some(file), 0, 0);
    }

    /// `size` bytes, aligned to [`ALIGN`], as long as the arena lives. Only a
    /// file has none left.
    pub(crate) fn take(&self, size: usize) -> io::Result<NonNull<u8>> {
        let size = size.next_multiple_of(ALIGN);
        let mut state = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.left < size {
            state.grow(size)?;
        }
        let at = state.at;
        state.at += size;
        state.left -= size;
        NonNull::new(at as *mut u8).ok_or_else(|| io::ErrorKind::OutOfMemory.into())
    }
}

impl State {
    fn grow(&mut self, size: usize) -> io::Result<()> {
        let Some(file) = &self.file else {
            let layout =
                Layout::from_size_align(size.max(HEAP_BLOCK), ALIGN).map_err(io::Error::other)?;
            // SAFETY: the size is not 0.
            let Some(block) = NonNull::new(unsafe { alloc(layout) }) else {
                handle_alloc_error(layout)
            };
            (self.at, self.left) = (block.as_ptr() as usize, layout.size());
            self.blocks.push(Block::Heap(block, layout));
            return Ok(());
        };
        let len = size.next_multiple_of(FILE_BLOCK);
        reserve(file, self.len, len as u64)?;
        // SAFETY: the file is this arena's alone and does not shrink.
        let mut map = unsafe { MmapOptions::new().offset(self.len).len(len).map_mut(file)? };
        // A walk goes from node to node anywhere in the file: what lies
        // around one is not worth reading.
        #[cfg(unix)]
        map.advise(memmap2::Advice::Random)?;
        self.len += len as u64;
        (self.at, self.left) = (map.as_mut_ptr() as usize, len);
        self.blocks.push(Block::File(map));
        Ok(())
    }
}

/// Make `file` really have `len` bytes from `at` on. A write to a mapped page
/// the disk has no room for would end the process.
#[cfg(target_os = "linux")]
fn reserve(file: &File, at: u64, len: u64) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let to = |n: u64| libc::off_t::try_from(n).map_err(io::Error::other);
    // SAFETY: the descriptor is open.
    match unsafe { libc::posix_fallocate(file.as_raw_fd(), to(at)?, to(len)?) } {
        0 => Ok(()),
        e => Err(io::Error::from_raw_os_error(e)),
    }
}

#[cfg(not(target_os = "linux"))]
fn reserve(mut file: &File, at: u64, len: u64) -> io::Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    file.seek(SeekFrom::Start(at))?;
    io::copy(&mut io::Read::take(io::repeat(0), len), &mut file)?;
    file.flush()
}

impl Drop for State {
    fn drop(&mut self) {
        for block in &self.blocks {
            if let Block::Heap(block, layout) = block {
                // SAFETY: allocated with this layout, and freed once.
                unsafe { dealloc(block.as_ptr(), *layout) };
            }
        }
    }
}

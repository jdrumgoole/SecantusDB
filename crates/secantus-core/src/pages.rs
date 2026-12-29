//! A `$setWindowFields` partition's documents, read back by their places in
//! it: a slice of the ones held, or pages of them, the ones past what a
//! stage may hold in a file of the spill directory.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use bson::Document;

use crate::fallback::Fallback;

type R<T> = Result<T, Fallback>;

/// How many bytes of BSON a page takes before the next begins.
const PAGE: usize = 256 << 10;

/// How many bytes of pages are held before they go to the file.
const HELD: usize = 32 << 20;

/// How many pages are kept decoded: a window and the document answered lie
/// next to each other.
const DECODED: usize = 4;

/// The documents a stage reads by their places.
#[derive(Clone, Copy)]
pub(crate) enum Docs<'a> {
    Held(&'a [Document]),
    Paged(&'a Pages),
}

/// One of them.
pub(crate) enum Doc<'a> {
    Held(&'a Document),
    Paged(Arc<Vec<Document>>, usize),
}

impl std::ops::Deref for Doc<'_> {
    type Target = Document;

    fn deref(&self) -> &Document {
        match self {
            Doc::Held(d) => d,
            Doc::Paged(page, at) => &page[*at],
        }
    }
}

impl<'a> Docs<'a> {
    pub(crate) fn at(&self, i: usize) -> R<Doc<'a>> {
        match self {
            Docs::Held(docs) => Ok(Doc::Held(&docs[i])),
            Docs::Paged(pages) => pages.at(i),
        }
    }
}

enum Bytes {
    Held(Vec<u8>),
    /// Where the page's compressed bytes are in the file.
    Written {
        at: u64,
        len: usize,
    },
}

struct Page {
    /// The place of its first document.
    first: usize,
    bytes: Bytes,
}

/// The file the pages go to; it goes with them.
struct File {
    path: PathBuf,
    file: std::fs::File,
    len: u64,
}

impl Drop for File {
    fn drop(&mut self) {
        if let Err(e) = std::fs::remove_file(&self.path) {
            eprintln!(
                "secantus: could not remove a file of spilled documents {}: {e}",
                self.path.display()
            );
        }
    }
}

/// Documents on pages.
#[derive(Default)]
pub struct Pages {
    pages: Vec<Page>,
    len: usize,
    /// The bytes of the pages not in the file.
    held: usize,
    /// How many are held before the disk is looked at again, once it had no
    /// room for them.
    look_at: usize,
    file: RefCell<Option<File>>,
    decoded: RefCell<VecDeque<(usize, Arc<Vec<Document>>)>>,
}

fn failed(what: &str, path: &Path, e: &dyn std::fmt::Display) -> Fallback {
    Fallback::mongo(
        1,
        format!("a stage could not {what} its file {}: {e}", path.display()),
    )
}

impl Pages {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The one at `place`.
    pub fn document(&self, place: usize) -> R<Document> {
        Ok(self.at(place)?.clone())
    }

    /// Put `doc` after the last.
    pub fn push(&mut self, doc: &Document) -> R<()> {
        let full = match self.pages.last() {
            Some(Page {
                bytes: Bytes::Held(b),
                ..
            }) => b.len() >= PAGE,
            _ => true,
        };
        if full {
            self.pages.push(Page {
                first: self.len,
                bytes: Bytes::Held(Vec::new()),
            });
        }
        let Some(Page {
            bytes: Bytes::Held(bytes),
            ..
        }) = self.pages.last_mut()
        else {
            return Err(Fallback::Defer);
        };
        let before = bytes.len();
        crate::bsondoc::write(doc, bytes).map_err(|_| Fallback::Defer)?;
        let added = bytes.len() - before;
        self.held += added;
        self.len += 1;
        if (self.held > HELD.max(self.look_at) && crate::memlimit::disk_allowed())
            || crate::memlimit::spill_for_memory(self.held, added)
        {
            self.write_out()?;
        }
        Ok(())
    }

    fn write_out(&mut self) -> R<()> {
        if let Err(full) = crate::memlimit::room_to_spill() {
            // Until mongod would spill, it can be held.
            if self.held <= crate::memlimit::budgets().window_fields {
                self.look_at = self.held + (HELD >> 2);
                return Ok(());
            }
            return Err(full);
        }
        self.look_at = 0;
        let mut file = self.file.borrow_mut();
        let file = match &mut *file {
            Some(file) => file,
            none => {
                static NEXT: AtomicU64 = AtomicU64::new(0);
                let dir = crate::memlimit::spill_dir();
                std::fs::create_dir_all(&dir)
                    .map_err(|e| failed("create the directory for", &dir, &e))?;
                let path = dir.join(format!(
                    "secantus-{}-{}.pages",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ));
                let file = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map_err(|e| failed("create", &path, &e))?;
                none.insert(File { path, file, len: 0 })
            }
        };
        file.file
            .seek(SeekFrom::Start(file.len))
            .map_err(|e| failed("write", &file.path, &e))?;
        for page in &mut self.pages {
            let Bytes::Held(bytes) = &page.bytes else {
                continue;
            };
            let packed = crate::snappy::compress(bytes);
            file.file
                .write_all(&packed)
                .map_err(|e| failed("write", &file.path, &e))?;
            page.bytes = Bytes::Written {
                at: file.len,
                len: packed.len(),
            };
            file.len += packed.len() as u64;
        }
        self.held = 0;
        Ok(())
    }

    fn at(&self, i: usize) -> R<Doc<'static>> {
        let n = self.pages.partition_point(|p| p.first <= i) - 1;
        let page = &self.pages[n];
        let mut decoded = self.decoded.borrow_mut();
        if let Some((_, docs)) = decoded.iter().find(|(at, _)| *at == n) {
            return Ok(Doc::Paged(docs.clone(), i - page.first));
        }
        crate::deadline::check()?;
        let docs = Arc::new(match &page.bytes {
            Bytes::Held(bytes) => decode(bytes)?,
            Bytes::Written { at, len } => {
                let mut file = self.file.borrow_mut();
                let file = file.as_mut().ok_or(Fallback::Defer)?;
                let mut packed = vec![0; *len];
                file.file
                    .seek(SeekFrom::Start(*at))
                    .and_then(|_| file.file.read_exact(&mut packed))
                    .map_err(|e| failed("read", &file.path, &e))?;
                let bytes = snap::raw::Decoder::new()
                    .decompress_vec(&packed)
                    .map_err(|e| failed("read", &file.path, &e))?;
                decode(&bytes)?
            }
        });
        decoded.push_back((n, docs.clone()));
        if decoded.len() > DECODED {
            decoded.pop_front();
        }
        Ok(Doc::Paged(docs, i - page.first))
    }
}

fn decode(mut bytes: &[u8]) -> R<Vec<Document>> {
    let mut docs = Vec::new();
    while !bytes.is_empty() {
        let len = bytes
            .first_chunk::<4>()
            .and_then(|n| usize::try_from(i32::from_le_bytes(*n)).ok())
            .filter(|n| *n <= bytes.len())
            .ok_or(Fallback::Defer)?;
        docs.push(crate::bsondoc::from_bytes(&bytes[..len]).map_err(|_| Fallback::Defer)?);
        bytes = &bytes[len..];
    }
    Ok(docs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documents_come_back_from_pages_in_memory_and_in_the_file() {
        let dir = std::env::temp_dir().join(format!("secantus-pages-{}", std::process::id()));
        let files = || std::fs::read_dir(&dir).unwrap().count();
        crate::memlimit::set_spill_dir(Some(dir.clone()));
        let mut pages = Pages::default();
        let doc = |i: usize| bson::doc! {"i": i as i64, "s": "y".repeat(i % 7_000)};
        for i in 0..12_000 {
            pages.push(&doc(i)).unwrap();
        }
        assert_eq!(pages.len(), 12_000);
        assert_eq!(files(), 1);
        assert!(pages.held > 0);
        for i in (0..12_000).step_by(37).chain([11_999, 0, 6_999]) {
            assert_eq!(*Docs::Paged(&pages).at(i).unwrap(), doc(i));
        }
        drop(pages);
        assert_eq!(files(), 0);
        crate::memlimit::set_spill_dir(None);
        std::fs::remove_dir(&dir).unwrap();
    }
}

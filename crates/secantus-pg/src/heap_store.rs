//! A heap kept across a restart (RP-193; decided by Joe, 2026-10-24: a
//! checkpointer and a reconcile). PostgreSQL keeps a table's pages and its
//! free space map on disk; here the heap model ([`crate::heap_page`]) is
//! written to the store as it changes -- at most once a second, at the end
//! of a message cycle and outside any user transaction, which is what
//! PostgreSQL's checkpointer and background writer do with dirty pages --
//! and at a clean shutdown. The first touch after a start reads it back
//! and reconciles it with the rows, whose stored ctids are the truth: a
//! crash can lose the last second's dead tuples and free space, never a
//! live row's place.
//!
//! Reconciling reads every row. A heap the process before this one kept up to
//! its clean end needs none of it, as a table's pages need none in PostgreSQL:
//! each saved heap names the run it was saved in ([`RUN`]), an open after an
//! unclean stop ends the run, and a heap of the run still going on is the
//! table's.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use bson::{doc, Bson, Document};

use crate::heap_page::{Heap, Lp, Page, Tuple, Xmax, LINE_POINTER, PAGE_SPACE};

/// Each database's saved heaps: a document per table, by its oid.
pub(crate) const COLLECTION: &str = "__sql_heap_pages__";

/// The document of [`COLLECTION`] that names a database's run: a new name for
/// the first save after an unclean stop.
pub(crate) const RUN: &str = "run";

/// The name of the run `database`'s heaps are saved in now, if it has one.
pub(crate) fn run(
    storage: &secantus_storage::Storage,
    database: &str,
) -> secantus_storage::Result<Option<i64>> {
    let found = storage.find_matching(database, COLLECTION, &doc! { "_id": RUN })?;
    let Some(bytes) = found.first() else {
        return Ok(None);
    };
    let name = crate::decode_doc(bytes)
        .ok()
        .and_then(|d| d.get_i64("name").ok());
    Ok(name)
}

/// [`run`], one begun if there is none.
pub(crate) fn begin_run(
    storage: &secantus_storage::Storage,
    database: &str,
) -> secantus_storage::Result<i64> {
    if let Some(name) = run(storage, database)? {
        return Ok(name);
    }
    // One no saved heap has: the time, which a copied store's clock may
    // repeat only for the same heaps.
    let name = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as i64);
    let d = crate::encode_doc(&doc! { "_id": RUN, "name": name })
        .map_err(|e| secantus_storage::StorageError::Bson(e.to_string()))?;
    storage.insert(database, COLLECTION, vec![d], true)?;
    Ok(name)
}

/// The run of `database`'s saved heaps is over: a process that did not end
/// cleanly, or another program, may have written its tables since.
pub(crate) fn end_run(
    storage: &secantus_storage::Storage,
    database: &str,
) -> secantus_storage::Result<()> {
    if !storage.collection_exists(database, COLLECTION)? {
        return Ok(());
    }
    secantus_storage::without_commit_count(|| {
        storage.delete_matching(
            database,
            COLLECTION,
            &doc! { "_id": RUN },
            0,
            &secantus_core::vars::Vars::new(),
            None,
        )
    })
    .map(|_| ())
}

/// How often the end of a message cycle writes the heaps that changed.
const INTERVAL: Duration = Duration::from_secs(1);

fn i(v: impl Into<i64>) -> Bson {
    Bson::Int64(v.into())
}

/// The field of a saved heap that holds its [`pages_image`].
const PAGES: &str = "image";
/// The field that names the [`run`] a whole heap was saved in.
pub(crate) const SAVED_IN: &str = "of_run";

/// Which optional parts of a page, and of a tuple, follow it in an image.
const FULL: u8 = 1;
const ALL_VISIBLE: u8 = 2;
const PRUNE: u8 = 4;
const HEAP_ONLY: u8 = 1;
const XMIN_ABORTED: u8 = 2;
const HOT_NEXT: u8 = 4;
const DELETED: u8 = 8;
const COMMITTED: u8 = 16;

/// The pages of a heap, one after another. Every changed heap is written
/// once a second, and a table's pages are many: as BSON documents of their
/// own they took a third of a processor to write and read back.
fn pages_image(pages: &[Page]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + pages.len() * 16);
    out.extend((pages.len() as u32).to_le_bytes());
    for p in pages {
        out.extend(p.free.to_le_bytes());
        out.extend(p.nlp.to_le_bytes());
        let flag = |on: bool, f: u8| if on { f } else { 0 };
        out.push(
            flag(p.full, FULL)
                | flag(p.all_visible, ALL_VISIBLE)
                | flag(p.prune_xid.is_some(), PRUNE),
        );
        out.extend(p.prune_xid.iter().flat_map(|x| x.to_le_bytes()));
        out.extend((p.lps.len() as u16).to_le_bytes());
        for (off, lp) in &p.lps {
            out.extend(off.to_le_bytes());
            match lp {
                Lp::Unused => out.push(b'u'),
                Lp::Dead => out.push(b'd'),
                Lp::Redirect(to) => {
                    out.push(b'r');
                    out.extend(to.to_le_bytes());
                }
                Lp::Normal(t) => {
                    out.push(b'n');
                    let committed = t.xmax.as_ref().is_some_and(|x| x.committed);
                    out.push(
                        flag(t.heap_only, HEAP_ONLY)
                            | flag(t.xmin_aborted, XMIN_ABORTED)
                            | flag(t.hot_next.is_some(), HOT_NEXT)
                            | flag(t.xmax.is_some(), DELETED)
                            | flag(committed, COMMITTED),
                    );
                    out.extend(t.len.to_le_bytes());
                    out.extend(t.hot_next.iter().flat_map(|n| n.to_le_bytes()));
                    if let Some(x) = &t.xmax {
                        out.extend(x.xid.to_le_bytes());
                        // A document's own first bytes are its length.
                        let id = bson::to_vec(&doc! {"": x.id.clone()});
                        out.extend(id.unwrap_or_else(|_| vec![5, 0, 0, 0, 0]));
                    }
                }
            }
        }
    }
    out
}

/// The next `N` bytes of an image.
fn take<const N: usize>(b: &mut &[u8]) -> Option<[u8; N]> {
    let (head, rest) = b.split_first_chunk::<N>()?;
    *b = rest;
    Some(*head)
}

fn lp_from(b: &mut &[u8]) -> Option<(u16, Lp)> {
    let off = u16::from_le_bytes(take(b)?);
    let lp = match take::<1>(b)?[0] {
        b'u' => Lp::Unused,
        b'd' => Lp::Dead,
        b'r' => Lp::Redirect(u16::from_le_bytes(take(b)?)),
        b'n' => {
            let [flags] = take(b)?;
            let len = u32::from_le_bytes(take(b)?);
            let hot_next = match flags & HOT_NEXT {
                0 => None,
                _ => Some(u16::from_le_bytes(take(b)?)),
            };
            let xmax = if flags & DELETED == 0 {
                None
            } else {
                let xid = u64::from_le_bytes(take(b)?);
                let len = i32::from_le_bytes(*b.first_chunk()?);
                let (id, rest) = b.split_at_checked(usize::try_from(len).ok()?)?;
                *b = rest;
                let id = bson::from_slice::<Document>(id).ok()?;
                Some(Xmax {
                    xid,
                    id: id.get("").cloned().unwrap_or(Bson::Null),
                    committed: flags & COMMITTED != 0,
                })
            };
            Lp::Normal(Tuple {
                len,
                heap_only: flags & HEAP_ONLY != 0,
                hot_next,
                xmax,
                xmin_aborted: flags & XMIN_ABORTED != 0,
            })
        }
        _ => return None,
    };
    Some((off, lp))
}

/// The pages of an image, `None` for one that is not whole.
fn pages_from(mut b: &[u8]) -> Option<Vec<Page>> {
    let b = &mut b;
    let n = u32::from_le_bytes(take(b)?);
    let mut pages = Vec::new();
    for _ in 0..n {
        let free = u32::from_le_bytes(take(b)?);
        let nlp = u16::from_le_bytes(take(b)?);
        let [flags] = take(b)?;
        let prune_xid = match flags & PRUNE {
            0 => None,
            _ => Some(u64::from_le_bytes(take(b)?)),
        };
        let mut page = Page {
            free,
            nlp,
            full: flags & FULL != 0,
            all_visible: flags & ALL_VISIBLE != 0,
            prune_xid,
            ..Page::default()
        };
        for _ in 0..u16::from_le_bytes(take(b)?) {
            let (off, lp) = lp_from(b)?;
            page.lps.insert(off, lp);
        }
        pages.push(page);
    }
    b.is_empty().then_some(pages)
}

/// A heap as a document: its pages, the free space map, the pages a prune
/// may visit. Each backend's target block is not kept: it is PostgreSQL's
/// relcache, which a restart loses there too.
pub(crate) fn heap_doc(oid: i64, heap: &Heap) -> Document {
    doc! {
        "_id": oid.to_string(),
        "reserve": i(heap.reserve),
        "disordered": heap.disordered,
        "prunable": heap.prunable.iter().map(|b| i(*b)).collect::<Vec<_>>(),
        PAGES: bson::Binary {
            subtype: bson::spec::BinarySubtype::Generic,
            bytes: pages_image(&heap.pages),
        },
        "fsm": heap.fsm.to_doc(),
    }
}

/// The heap [`heap_doc`] wrote; `None` for a document of another layout,
/// whose table's heap is worked out from its rows.
pub(crate) fn heap_from(d: &Document) -> Option<Heap> {
    let mut heap = Heap {
        reserve: d.get_i64("reserve").unwrap_or(0).try_into().unwrap_or(0),
        disordered: d.get_bool("disordered").unwrap_or(false),
        pages: pages_from(d.get_binary_generic(PAGES).ok()?)?,
        ..Heap::default()
    };
    for b in d.get_array("prunable").map(|a| a.as_slice()).unwrap_or(&[]) {
        if let Some(b) = crate::bson_i64(b).and_then(|b| u32::try_from(b).ok()) {
            heap.prunable.insert(b);
        }
    }
    if let Ok(f) = d.get_document("fsm") {
        heap.fsm = crate::fsm::Fsm::from_doc(f);
    }
    Some(heap)
}

/// A saved heap made true to the rows, `(block, offset, length)` each live
/// one: the rows' ctids are what the store committed, the saved pages what
/// the last write knew.
///
/// - A saved tuple with an xmax whose row is still in its place had its
///   deleter roll back; one whose row is gone had it commit.
/// - A line pointer saved dead or unused where a live row now is was
///   reused after the save: it is that row's again.
/// - An ordinary place below a page's count that no row holds lost its row
///   after the save: a dead line pointer.
/// - A row past the saved pages was written after the save: its page grows.
pub(crate) fn reconcile(mut heap: Heap, rows: &[(u32, u16, u32)]) -> Heap {
    let mut live: HashMap<u32, HashMap<u16, u32>> = HashMap::new();
    for (b, o, len) in rows {
        live.entry(*b).or_default().insert(*o, *len);
        if heap.pages.len() <= *b as usize {
            heap.pages.resize(*b as usize + 1, Page::default());
            let page = &mut heap.pages[*b as usize];
            page.free = PAGE_SPACE;
        }
    }
    for (b, page) in heap.pages.iter_mut().enumerate() {
        let live = live.remove(&(b as u32)).unwrap_or_default();
        let saved_nlp = page.nlp;
        for off in 1..=saved_nlp {
            let here = live.contains_key(&off);
            match page.lps.get_mut(&off) {
                Some(Lp::Normal(t)) => match (&mut t.xmax, here) {
                    (Some(_), true) => t.xmax = None,
                    (Some(x), false) => x.committed = true,
                    (None, true) => {}
                    (None, false) => {
                        t.xmax = Some(Xmax {
                            xid: 0,
                            id: Bson::Null,
                            committed: true,
                        })
                    }
                },
                Some(_) if here => {
                    page.lps.remove(&off);
                }
                Some(_) => {}
                None if !here => {
                    page.lps.insert(off, Lp::Dead);
                }
                None => {}
            }
        }
        // Rows placed after the save: each takes its length, and the page
        // a line pointer for every slot up to the highest.
        let mut grown = 0;
        let mut top = saved_nlp;
        for (ro, len) in &live {
            if *ro > saved_nlp {
                grown += len;
                top = top.max(*ro);
            }
        }
        page.free = page
            .free
            .saturating_sub(grown + LINE_POINTER * u32::from(top - saved_nlp));
        page.nlp = top;
        for off in saved_nlp + 1..=page.nlp {
            if !live.contains_key(&off) {
                page.lps.insert(off, Lp::Dead);
            }
        }
    }
    heap.targets.clear();
    heap.inserting.clear();
    heap.inserting_by_xid.clear();
    heap
}

/// The last write of each store's heaps.
fn last_write() -> &'static Mutex<HashMap<usize, Instant>> {
    static LAST: OnceLock<Mutex<HashMap<usize, Instant>>> = OnceLock::new();
    LAST.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Is it time for `store`'s heaps to be written? (Now, when `force`.)
pub(crate) fn due(store: usize, force: bool) -> bool {
    let mut last = last_write().lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    if !force
        && last
            .get(&store)
            .is_some_and(|t| now.duration_since(*t) < INTERVAL)
    {
        return false;
    }
    last.insert(store, now);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(nlp: u16, lps: Vec<(u16, Lp)>) -> Page {
        Page {
            free: 8000,
            nlp,
            lps: lps.into_iter().collect(),
            ..Page::default()
        }
    }

    fn deleted(len: u32) -> Lp {
        Lp::Normal(Tuple {
            len,
            heap_only: false,
            hot_next: None,
            xmax: Some(Xmax {
                xid: 7,
                id: Bson::Int32(1),
                committed: false,
            }),
            xmin_aborted: false,
        })
    }

    #[test]
    fn a_saved_heap_round_trips() {
        let mut heap = Heap::default();
        let mut moved = deleted(48);
        if let Lp::Normal(t) = &mut moved {
            (t.hot_next, t.heap_only, t.xmin_aborted) = (Some(7), true, true);
            let x = t.xmax.as_mut().unwrap();
            (x.id, x.committed) = (Bson::Document(doc! {"a": 1, "b": "x"}), true);
        }
        let plain = Lp::Normal(Tuple {
            len: 32,
            heap_only: false,
            hot_next: None,
            xmax: None,
            xmin_aborted: false,
        });
        let lps = [
            Lp::Dead,
            Lp::Redirect(3),
            deleted(40),
            moved,
            plain,
            Lp::Unused,
        ];
        heap.pages.push(page(6, (1..).zip(lps).collect::<Vec<_>>()));
        heap.pages.push(Page {
            full: true,
            prune_xid: Some(u64::MAX - 1),
            ..page(0, Vec::new())
        });
        heap.pages.push(Page {
            all_visible: true,
            ..page(291, Vec::new())
        });
        heap.prunable.insert(1);
        let saved = heap_doc(16384, &heap);
        let back = heap_from(&saved).unwrap();
        assert_eq!(back.pages, heap.pages);
        assert_eq!(back.prunable, heap.prunable);
        // One cut short, or longer, is none.
        let image = pages_image(&heap.pages);
        for n in 0..image.len() {
            assert_eq!(pages_from(&image[..n]), None, "{n}");
        }
        assert_eq!(pages_from(&[&image[..], &[0]].concat()), None);
        assert!(heap_from(&doc! {"_id": "1", "pages": []}).is_none());
    }

    #[test]
    fn the_rows_settle_what_the_save_did_not_know() {
        // Saved: (0,1) deleted by a transaction still running, (0,2) dead,
        // (0,3) an ordinary tuple.
        let mut heap = Heap::default();
        heap.pages
            .push(page(3, vec![(1, deleted(40)), (2, Lp::Dead)]));
        // Since: the delete of (0,1) rolled back, (0,2) was reused, the
        // row at (0,3) was deleted, and (0,4) and (1,1) were inserted.
        let rows = [(0, 1, 40), (0, 2, 40), (0, 4, 40), (1, 1, 40)];
        let h = reconcile(heap, &rows);
        assert!(matches!(&h.pages[0].lps[&1], Lp::Normal(t) if t.xmax.is_none()));
        assert!(!h.pages[0].lps.contains_key(&2));
        assert!(matches!(h.pages[0].lps.get(&3), Some(Lp::Dead)));
        assert_eq!(h.pages[0].nlp, 4);
        assert_eq!(h.pages[0].free, 8000 - 40 - 4);
        assert_eq!(h.pages.len(), 2);
        assert_eq!(h.pages[1].nlp, 1);
    }

    #[test]
    fn a_saved_delete_whose_row_is_gone_committed() {
        let mut heap = Heap::default();
        heap.pages.push(page(1, vec![(1, deleted(40))]));
        let h = reconcile(heap, &[]);
        assert!(
            matches!(&h.pages[0].lps[&1], Lp::Normal(t) if t.xmax.as_ref().is_some_and(|x| x.committed))
        );
    }
}

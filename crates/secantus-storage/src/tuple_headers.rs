//! The PostgreSQL server's tuple headers (RP-1074; Joe, 2026-11-30).
//!
//! PostgreSQL keeps a row version's `xmin`, `xmax`, `cmin`/`cmax` and `ctid`
//! in the tuple's header, beside its data. A collection's record is the BSON
//! document and nothing else, in mongod's model, so a SQL row's header is in
//! a table of its own, [`HEADERS_TABLE`], which mongod ignores as it does
//! the other `secantus_*` tables. It is keyed by the collection's ident and
//! the row's RecordId, and is as logged as the data tables are.
//!
//! The executor sees one row: [`crate::DocCursor`], the one way to a
//! collection's records, takes the header off each row the PostgreSQL server
//! writes and puts it back on each row that server reads, as the four
//! `__sys_*` fields. Both tables are written in the record's transaction.
//!
//! The MongoDB server reads the record alone. A record it writes loses its
//! header: the row is no longer the version the header describes, and reads
//! in SQL as one with no `ctid`.
//!
//! A replay of the oplog, at open or into a restore's new store
//! ([`Replaying`]), reads whole rows, because an update's entry holds only
//! the fields that changed. It writes them as the PostgreSQL server does,
//! the header beside the record ([`Split`]), when the collection is a table
//! of that server's catalog; four fields of these names in any other
//! collection are a MongoDB client's own.
//!
//! An entry does say, though, whose header it writes. The PostgreSQL server
//! logs each statement as one transaction, and every row version it writes
//! takes a header in it: an insert's document holds one, and an update is
//! followed by an op that sets the new `xmin` and `ctid`. So an update in
//! an entry with no op on that row's header was the MongoDB server's, and
//! the row is no longer the version its header describes: the replay
//! applies it to the record as stored ([`EntryScope`], [`Unmerged`]), and
//! the header goes, as it does when that write is first made (RP-2125).

use std::cell::{Cell, RefCell};
use std::collections::HashSet;

/// Rows of one oplog entry, as `(ns, _id)` with the `_id` encoded.
type HeaderRows = HashSet<(String, Vec<u8>)>;

use bson::raw::RawBsonRef;
use secantus_wt::{Cursor, Session, WtError};

use crate::{Result, StorageError};

/// See the module.
pub(crate) const HEADERS_TABLE: &str = "table:secantus_pg_tuple_headers";
pub(crate) const HEADERS_CFG: &str = "key_format=u,value_format=u,prefix_compression=true";

/// A connection flag ([`secantus_wt::Connection::set_flags`]): the store may
/// hold headers, so a record's write must keep its header in step.
pub(crate) const KEEP: u32 = 1;
/// A connection flag: this is the PostgreSQL server's store, whose rows are
/// read and written with their headers.
pub(crate) const SQL: u32 = 2;
/// A connection flag: the store's writes are timestamped.
pub(crate) const TIMESTAMPED: u32 = 4;

/// The fields a header is read and written as, in the order
/// `secantus-pg`'s `heap::stamp` writes them.
const FIELDS: [&str; 4] = ["__sys_xmin", "__sys_cid", "__sys_xmax", "__sys_ctid"];
const PREFIX: &str = "__sys_";

/// `t_xmin`, `t_cid`, `t_xmax` (4 bytes each) and `t_ctid`: the block (4)
/// and the offset (2), little-endian.
const HEADER_LEN: usize = 18;
pub(crate) type Header = [u8; HEADER_LEN];

/// The bytes the four fields take in a document: each a type byte, its name
/// and NUL, and an int64.
const FIELDS_LEN: usize =
    4 * (1 + 1 + 8) + FIELDS[0].len() + FIELDS[1].len() + FIELDS[2].len() + FIELDS[3].len();

thread_local! {
    static REPLAYING: Cell<bool> = const { Cell::new(false) };
    /// The rows written are a SQL table's: see [`Split`].
    static SPLIT: Cell<bool> = const { Cell::new(false) };
    /// Rows are read as they are stored, with no header merged in.
    static UNMERGED: Cell<bool> = const { Cell::new(false) };
    /// The rows, as `(ns, _id)`, whose header the oplog entry being replayed
    /// writes; `None` outside one.
    static ENTRY_HEADERS: RefCell<Option<HeaderRows>> =
        const { RefCell::new(None) };
}

/// While it lives, the ops of one oplog entry are being replayed: see the
/// module.
pub(crate) struct EntryScope(Option<HeaderRows>);

impl EntryScope {
    /// `ops`, one entry's operations as [`crate::oplog_entry::unwind`] gives
    /// them.
    pub(crate) fn begin(ops: &[bson::Document]) -> Self {
        let mut rows = HashSet::new();
        for op in ops {
            let (Ok(ns), Ok(o)) = (op.get_str("ns"), op.get_document("o")) else {
                continue;
            };
            let id = match op.get_str("op") {
                Ok("i") => o.get("_id"),
                Ok("u") => op.get_document("o2").ok().and_then(|o2| o2.get("_id")),
                _ => None,
            };
            if let Some(id) = id.filter(|_| writes_header(o)) {
                rows.insert((ns.to_string(), id_key(id)));
            }
        }
        EntryScope(ENTRY_HEADERS.with(|e| e.borrow_mut().replace(rows)))
    }
}

impl Drop for EntryScope {
    fn drop(&mut self) {
        let outer = self.0.take();
        ENTRY_HEADERS.with(|e| *e.borrow_mut() = outer);
    }
}

/// Whether an op's `o` -- a document, a replacement, or a `$v: 2` diff in
/// either of the forms the oplog holds (mongod's `u` / `i` / `d`, or
/// `updatedFields` / `removedFields`) -- writes or removes a header field.
/// A header's fields are the row's own, so only a name at the top of the
/// document is one: not a value, and not a name inside a value (#3850).
fn writes_header(o: &bson::Document) -> bool {
    let names = |d: &bson::Document| d.keys().any(|k| FIELDS.contains(&k.as_str()));
    let diff = match o.get("diff") {
        Some(bson::Bson::Document(diff)) if o.get_i32("$v") == Ok(2) => diff,
        _ => return names(o),
    };
    ["u", "i", "d", "updatedFields"]
        .iter()
        .any(|part| diff.get_document(part).is_ok_and(names))
        || diff.get_array("removedFields").is_ok_and(|removed| {
            removed
                .iter()
                .any(|p| p.as_str().is_some_and(|p| FIELDS.contains(&p)))
        })
}

fn id_key(id: &bson::Bson) -> Vec<u8> {
    let mut d = bson::Document::new();
    d.insert("", id.clone());
    // An empty key, if one value could not be encoded, would only make
    // every `_id` compare equal, which keeps every header, as before.
    secantus_core::bsondoc::to_vec(&d).unwrap_or_default()
}

/// Whether the entry being replayed leaves the header of row `id` in `ns`
/// as it was: true outside an entry, and when the entry writes it.
pub(crate) fn entry_keeps_header(ns: &str, id: &bson::Bson) -> bool {
    ENTRY_HEADERS.with(|e| {
        e.borrow()
            .as_ref()
            .is_none_or(|rows| rows.contains(&(ns.to_string(), id_key(id))))
    })
}

/// While it lives, this thread reads rows as they are stored: see the
/// module.
pub(crate) struct Unmerged(bool);

impl Unmerged {
    pub(crate) fn begin() -> Self {
        Unmerged(UNMERGED.with(|u| u.replace(true)))
    }
}

impl Drop for Unmerged {
    fn drop(&mut self) {
        UNMERGED.with(|u| u.set(self.0));
    }
}

/// While it lives, the rows this thread writes are a SQL table's, whose
/// headers are kept beside them whichever server the store is open as: see
/// the module.
pub(crate) struct Split(bool);

impl Split {
    pub(crate) fn begin() -> Self {
        Split(SPLIT.with(|s| s.replace(true)))
    }
}

impl Drop for Split {
    fn drop(&mut self) {
        SPLIT.with(|s| s.set(self.0));
    }
}

/// Whether `blob` holds a header to be kept beside it.
pub(crate) fn has_header(blob: &[u8]) -> bool {
    header_of(blob).is_some()
}

/// While it lives, this thread replays the oplog into the store: see the
/// module.
pub(crate) struct Replaying(bool);

impl Replaying {
    pub(crate) fn begin() -> Self {
        Replaying(REPLAYING.with(|r| r.replace(true)))
    }
}

impl Drop for Replaying {
    fn drop(&mut self) {
        REPLAYING.with(|r| r.set(self.0));
    }
}

/// `values` (in [`FIELDS`]' order) as a header, when each fits its place.
fn pack(values: [i64; 4]) -> Option<Header> {
    let [xmin, cid, xmax, ctid] = values;
    let block = u32::try_from(ctid >> 16).ok()?;
    let mut h = [0u8; HEADER_LEN];
    h[0..4].copy_from_slice(&u32::try_from(xmin).ok()?.to_le_bytes());
    h[4..8].copy_from_slice(&u32::try_from(cid).ok()?.to_le_bytes());
    h[8..12].copy_from_slice(&u32::try_from(xmax).ok()?.to_le_bytes());
    h[12..16].copy_from_slice(&block.to_le_bytes());
    h[16..18].copy_from_slice(&((ctid & 0xFFFF) as u16).to_le_bytes());
    Some(h)
}

/// [`pack`]'s values back.
fn unpack(h: &Header) -> [i64; 4] {
    let at = |i: usize| i64::from(u32::from_le_bytes([h[i], h[i + 1], h[i + 2], h[i + 3]]));
    let offset = i64::from(u16::from_le_bytes([h[16], h[17]]));
    [at(0), at(4), at(8), (at(12) << 16) | offset]
}

/// The header `blob`'s fields make, when it holds all four exactly once,
/// each an integer its place holds; and the bytes they take. `None` leaves
/// the document as it is (a catalog row's `__sys_xmin` and `__sys_cid`
/// alone, say), so nothing is ever lost by taking a header off.
fn header_of(blob: &[u8]) -> Option<(Header, usize)> {
    let raw = bson::RawDocument::from_bytes(blob).ok()?;
    let mut values: [Option<i64>; 4] = [None; 4];
    let mut len = 0;
    for item in raw {
        let (key, value) = item.ok()?;
        if !key.starts_with(PREFIX) {
            continue;
        }
        let Some(i) = FIELDS.iter().position(|f| *f == key) else {
            continue;
        };
        let (v, width) = match value {
            RawBsonRef::Int64(v) => (v, 8),
            RawBsonRef::Int32(v) => (i64::from(v), 4),
            _ => return None,
        };
        if values[i].replace(v).is_some() {
            return None;
        }
        len += 1 + key.len() + 1 + width;
    }
    let values = [values[0]?, values[1]?, values[2]?, values[3]?];
    Some((pack(values)?, len))
}

/// `blob` without its header's fields, and the header; `None` when it has
/// none to take off ([`header_of`]).
pub(crate) fn split(blob: &[u8]) -> Result<Option<(Vec<u8>, Header)>> {
    let Some((header, _)) = header_of(blob) else {
        return Ok(None);
    };
    let bad = |e: bson::raw::Error| StorageError::Bson(e.to_string());
    let mut out = bson::RawDocumentBuf::new();
    for item in bson::RawDocument::from_bytes(blob).map_err(bad)? {
        let (key, value) = item.map_err(bad)?;
        if !FIELDS.contains(&key) {
            out.append(key, value.to_raw_bson());
        }
    }
    Ok(Some((out.into_bytes(), header)))
}

/// `body` with `header`'s fields at its end.
pub(crate) fn merge(body: &[u8], header: &Header) -> Vec<u8> {
    let len = body.len() + FIELDS_LEN;
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(&(len as i32).to_le_bytes());
    // Between the length and the closing NUL: the elements.
    out.extend_from_slice(body.get(4..body.len() - 1).unwrap_or_default());
    for (name, value) in FIELDS.iter().zip(unpack(header)) {
        out.push(0x12);
        out.extend_from_slice(name.as_bytes());
        out.push(0);
        out.extend_from_slice(&value.to_le_bytes());
    }
    out.push(0);
    out
}

/// The first bytes of every key of `ident`'s headers. An ident holds no NUL.
fn key_prefix(ident: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(ident.len() + 9);
    k.extend_from_slice(ident.as_bytes());
    k.push(0);
    k
}

/// `prefix` and `rid`, so that keys sort as RecordIds do.
fn key(prefix: &[u8], rid: i64) -> Vec<u8> {
    let mut k = prefix.to_vec();
    k.extend_from_slice(&key_end(rid));
    k
}

/// What `rid` ends its key with.
fn key_end(rid: i64) -> [u8; 8] {
    ((rid as u64) ^ (1 << 63)).to_be_bytes()
}

/// One collection's headers, beside a cursor on its records.
pub(crate) struct Headers {
    cur: Cursor,
    prefix: Vec<u8>,
    /// Rows are read with their headers.
    merge: bool,
    /// A row's header is taken off as it is written.
    split: bool,
    /// The header cursor is on a row. It must not outlive the record
    /// cursor's position: outside a transaction a positioned cursor keeps
    /// its session's snapshot, and the next read would see that one.
    placed: Cell<bool>,
    /// The header of the value last set, to be written with it.
    set: RefCell<Option<Header>>,
}

impl Headers {
    /// The headers of the collection `coll` kept in `ident`, when a cursor on
    /// its records has any to follow. A clustered collection (RecordIds that
    /// are not int64) and a server catalog (`__` names) have none.
    pub(crate) fn open(
        session: &Session,
        coll: &str,
        ident: &str,
        clustered: bool,
    ) -> std::result::Result<Option<Headers>, WtError> {
        let flags = session.flags();
        if flags & KEEP == 0 || clustered || coll.starts_with("__") {
            return Ok(None);
        }
        let replaying = REPLAYING.with(Cell::get);
        let cur = match session.open_cursor(HEADERS_TABLE, None) {
            Ok(c) => c,
            // A checkpoint taken before the table held anything.
            Err(e) if e.is_missing_table() && session.reads_checkpoint() => return Ok(None),
            Err(e) => return Err(e),
        };
        Ok(Some(Headers {
            cur,
            prefix: key_prefix(ident),
            merge: !UNMERGED.with(Cell::get) && (replaying || flags & SQL != 0),
            split: SPLIT.with(Cell::get) || (!replaying && flags & SQL != 0),
            placed: Cell::new(false),
            set: RefCell::new(None),
        }))
    }

    /// Whether rows are read with their headers.
    pub(crate) fn merges(&self) -> bool {
        self.merge
    }

    /// Let go of the header cursor's position.
    pub(crate) fn release(&self) -> std::result::Result<(), WtError> {
        if self.placed.replace(false) {
            self.cur.reset()?;
        }
        Ok(())
    }

    /// The header of the record `rid`, if it has one. A scan's next record
    /// has the next header, so a placed cursor steps before it searches.
    pub(crate) fn read(&self, rid: i64) -> std::result::Result<Option<Header>, WtError> {
        if self.placed.get() {
            let found = self.cur.next()?
                && self.cur.with_key_u(|k| {
                    k.strip_prefix(self.prefix.as_slice()) == Some(key_end(rid).as_slice())
                })?;
            if found {
                return self.value().map(Some);
            }
            self.placed.set(false);
            self.cur.reset()?;
        }
        self.cur.set_key_u(&key(&self.prefix, rid));
        match self.cur.search() {
            Ok(()) => {
                self.placed.set(true);
                self.value().map(Some)
            }
            Err(e) if e.is_not_found() => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn value(&self) -> std::result::Result<Header, WtError> {
        self.cur
            .with_value_u(|v| Header::try_from(v))?
            .map_err(|_| WtError {
                code: -1,
                message: format!("{HEADERS_TABLE} holds a row that is not a tuple header"),
            })
    }

    /// `blob` as it is to be stored, its header kept for [`Self::write`];
    /// `None` to store it as it is.
    pub(crate) fn take(&self, blob: &[u8]) -> Result<Option<Vec<u8>>> {
        let (body, header) = match self.split.then(|| split(blob)).transpose()?.flatten() {
            Some((body, header)) => (Some(body), Some(header)),
            None => (None, None),
        };
        *self.set.borrow_mut() = header;
        Ok(body)
    }

    /// The record `rid` was written with the value last given to
    /// [`Self::take`]: write its header, or drop the one it had.
    pub(crate) fn write(&self, rid: i64) -> std::result::Result<(), WtError> {
        match self.set.borrow_mut().take() {
            Some(header) => {
                self.release()?;
                self.cur.set_key_u(&key(&self.prefix, rid));
                self.cur.set_value_u(&header);
                self.cur.insert()
            }
            None => self.remove(rid),
        }
    }

    /// The record `rid` is gone, or no longer what its header describes.
    pub(crate) fn remove(&self, rid: i64) -> std::result::Result<(), WtError> {
        self.release()?;
        self.cur.set_key_u(&key(&self.prefix, rid));
        match self.cur.remove() {
            Err(e) if e.is_not_found() => Ok(()),
            other => other,
        }
    }

    /// The bytes `blob`, a row as this cursor reads or is given it, takes in
    /// the collection's table.
    pub(crate) fn stored_len(&self, blob: &[u8]) -> usize {
        match self.merge.then(|| header_of(blob)).flatten() {
            Some((_, fields)) => blob.len() - fields,
            None => blob.len(),
        }
    }
}

/// Whether the store holds any header.
pub(crate) fn any(session: &Session) -> Result<bool> {
    Ok(session.open_cursor(HEADERS_TABLE, None)?.next()?)
}

/// How many headers the store holds.
pub(crate) fn count(session: &Session) -> Result<usize> {
    let cur = session.open_cursor(HEADERS_TABLE, None)?;
    let mut n = 0;
    while cur.next()? {
        n += 1;
    }
    Ok(n)
}

/// Drop the headers of the collection table `ident`, which has been dropped.
pub(crate) fn drop_of(session: &Session, ident: &str) -> Result<()> {
    if session.flags() & KEEP == 0 || !ident.starts_with("collection-") {
        return Ok(());
    }
    crate::begin_untimestamped(session, session.flags() & TIMESTAMPED != 0)?;
    let dropped = (|| -> Result<()> {
        let prefix = key_prefix(ident);
        let start = session.open_cursor(HEADERS_TABLE, None)?;
        let stop = session.open_cursor(HEADERS_TABLE, None)?;
        start.set_key_u(&key(&prefix, i64::MIN));
        stop.set_key_u(&key(&prefix, i64::MAX));
        session.truncate_range(&start, &stop)?;
        Ok(())
    })();
    match dropped {
        Ok(()) => crate::commit_untimestamped(session),
        Err(e) => {
            session.rollback_transaction(None)?;
            Err(e)
        }
    }
}

/// The collection tables the store holds headers of: one seek each.
pub(crate) fn idents(session: &Session) -> Result<Vec<String>> {
    let cur = session.open_cursor(HEADERS_TABLE, None)?;
    let mut out = Vec::new();
    let mut more = cur.next()?;
    while more {
        let k = cur.get_key_u()?;
        let ident = k
            .iter()
            .position(|b| *b == 0)
            .and_then(|end| std::str::from_utf8(&k[..end]).ok())
            .ok_or_else(|| {
                StorageError::Internal(format!("{HEADERS_TABLE} holds a key with no ident"))
            })?
            .to_string();
        // Past every key of this ident: its separator is a NUL.
        let mut past = ident.clone().into_bytes();
        past.push(1);
        out.push(ident);
        cur.reset()?;
        cur.set_key_u(&past);
        more = match cur.search_near() {
            Ok(cmp) if cmp < 0 => cur.next()?,
            Ok(_) => true,
            Err(e) if e.is_not_found() => false,
            Err(e) => return Err(e.into()),
        };
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(xmin: i64, ctid: i64) -> bson::Document {
        bson::doc! {
            "_id": 1, "name": "bolt", "nested": {"__sys_xmin": 9_i64}, "__sys_xmin": xmin,
            "__sys_cid": 3_i64, "__sys_xmax": 0_i64, "__sys_ctid": ctid, "qty": 40,
        }
    }

    /// The fields come off and go back with every value, to the largest a
    /// header holds; a nested field of the same name stays.
    #[test]
    fn a_header_comes_off_and_goes_back() {
        for (xmin, ctid) in [
            (724, 1),
            (i64::from(u32::MAX), (0xFFFF_FFFE_i64 << 16) | 291),
        ] {
            let blob = bson::to_vec(&row(xmin, ctid)).unwrap();
            let (body, header) = split(&blob).unwrap().expect("a header");
            let bare = bson::doc! {
                "_id": 1, "name": "bolt", "nested": {"__sys_xmin": 9_i64}, "qty": 40,
            };
            assert_eq!(body, bson::to_vec(&bare).unwrap());
            assert_eq!(body.len(), blob.len() - header_of(&blob).unwrap().1);
            let mut whole = bare;
            whole.extend(bson::doc! {
                "__sys_xmin": xmin, "__sys_cid": 3_i64, "__sys_xmax": 0_i64, "__sys_ctid": ctid,
            });
            assert_eq!(merge(&body, &header), bson::to_vec(&whole).unwrap());
        }
        let empty = bson::to_vec(&bson::Document::new()).unwrap();
        let merged = merge(&empty, &pack([1, 2, 3, 4]).unwrap());
        let read = secantus_core::bsondoc::from_bytes(&merged).unwrap();
        assert_eq!(read.get_i64("__sys_ctid"), Ok(4));
        assert_eq!(read.len(), 4);
    }

    /// A document that a header could not give back exactly is left alone.
    #[test]
    fn a_document_a_header_cannot_hold_is_left_alone() {
        let mut partial = row(1, 1);
        partial.remove("__sys_xmax");
        let mut text = row(1, 1);
        text.insert("__sys_cid", "mine");
        for doc in [
            partial,
            text,
            row(-1, 1),
            row(1 << 32, 1),
            row(1, -1),
            row(1, 1 << 48),
        ] {
            assert_eq!(split(&bson::to_vec(&doc).unwrap()).unwrap(), None, "{doc}");
        }
    }

    /// Keys of one collection sort as its RecordIds do.
    #[test]
    fn keys_sort_as_record_ids() {
        let p = key_prefix("collection-x");
        let keys: Vec<_> = [i64::MIN, -1, 0, 1, 255, 256, i64::MAX]
            .iter()
            .map(|r| key(&p, *r))
            .collect();
        assert!(keys.windows(2).all(|w| w[0] < w[1]));
    }
}

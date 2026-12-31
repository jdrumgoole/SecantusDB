//! The order of a read mongod answers from a geo index.
//!
//! A `$geoWithin` or `$geoIntersects` on a field with a `2d` or `2dsphere`
//! index is an index scan of the query's covering, and a hint to a geo
//! index a scan of all of it; either way the documents come in the order of
//! the index's keys ([`secantus_core::geoindex::scan_order`]). A `$near` is
//! a ring search ([`secantus_core::geoindex::near`]). The keys,
//! coverings and the search are transcriptions of mongod's own, so the
//! order is mongod's; this module only decides which index mongod reads,
//! and with what bounds on its other fields.
//!
//! Which index, when several could serve, is a fixed preference measured
//! against mongod 8.2.11 (whose multi-planner decides by trial): a
//! `$geoWithin` reads the `2dsphere` index before a `2d` one, a `$near` the
//! `2d` index before a `2dsphere` one. A query another (non-geo) index
//! could serve is left to the planner, as are a compound geo index's
//! trailing fields under anything but an equality.

use super::bounds::{render_bounds, sort_key, Interval};
use crate::near::Found;
use crate::storage::{RecordId, Storage, StorageError};
use bson::{Bson, Document};
use secantus_core::geoindex::{near_order, FieldBounds, GeoIndex, Measure};

type Rows = Vec<(RecordId, Vec<u8>)>;

/// The largest collection a `$near` replays mongod's search over (the
/// search reads every index entry for its density estimate).
const NEAR_COLLECTION: usize = 2000;

fn refuse(code: i32, message: impl Into<String>) -> StorageError {
    StorageError::WriteError {
        code,
        errmsg: message.into(),
        exec: false,
    }
}

/// Whether each field of `index` is multikey: an array in some document
/// has made it so (the catalog's record, which outlives the array).
pub(crate) fn multikey_fields(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    index: &GeoIndex,
) -> Result<Vec<bool>, StorageError> {
    let paths = storage.index_multikey_paths(db, coll, &index.name)?;
    Ok((0..index.fields.len())
        .map(|at| paths.get(at).is_some_and(|p| !p.is_empty()))
        .collect())
}

/// The collection's visible geo indexes, in catalog order.
fn geo_indexes(storage: &dyn Storage, db: &str, coll: &str) -> Result<Vec<GeoIndex>, StorageError> {
    Ok(storage
        .list_indexes(db, coll)?
        .iter()
        .filter(|spec| !spec.get_bool("hidden").unwrap_or(false))
        .filter_map(GeoIndex::from_spec)
        .collect())
}

/// The index spec a hint names, if any.
fn hinted_spec(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    hint: &Bson,
) -> Result<Option<Document>, StorageError> {
    let specs = storage.list_indexes(db, coll)?;
    Ok(match hint {
        Bson::String(name) => specs.into_iter().find(|s| s.get_str("name") == Ok(name)),
        Bson::Document(key) if !key.is_empty() && !key.contains_key("$natural") => specs
            .into_iter()
            .find(|s| s.get_document("key").is_ok_and(|k| k == key)),
        _ => None,
    })
}

/// A hint to a geo index: the index, or `None` for any other hint.
pub(crate) fn hinted_geo(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    hint: Option<&Bson>,
) -> Result<Option<GeoIndex>, StorageError> {
    let Some(hint) = hint else { return Ok(None) };
    Ok(hinted_spec(storage, db, coll, hint)?.and_then(|s| GeoIndex::from_spec(&s)))
}

/// A hint to a text index: how it reads a document, and its key pattern.
pub(crate) fn hinted_text(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    hint: Option<&Bson>,
) -> Result<Option<(secantus_core::fts::TextSpec, Document)>, StorageError> {
    let Some(hint) = hint else { return Ok(None) };
    Ok(hinted_spec(storage, db, coll, hint)?.and_then(|s| {
        let key = s.get_document("key").ok()?;
        let spec = secantus_core::fts::is_text_key(key)
            .then(|| secantus_core::fts::TextSpec::parse(key, &s))??;
        Some((spec, key.clone()))
    }))
}

/// A hint to a hashed index that holds an entry for every document (not
/// sparse, not partial; a document missing the field is keyed on the hash
/// of null). The store reads such an index its own way and declines it, so
/// the matched set is asked for unhinted, which is the same set, and the
/// plan's scan orders it (RM-770).
pub(crate) fn hinted_whole_hashed(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    hint: Option<&Bson>,
) -> Result<bool, StorageError> {
    let Some(hint) = hint else { return Ok(false) };
    Ok(hinted_spec(storage, db, coll, hint)?.is_some_and(|s| {
        s.get_document("key")
            .is_ok_and(|k| k.values().any(secantus_core::hashed::is_hashed_spec))
            && !secantus_core::index_keys::spec_flag(&s, "sparse")
            && s.get_document("partialFilterExpression")
                .map_or(true, |d| d.is_empty())
    }))
}

/// mongod's refusals of a `$near` under a hint (measured, 8.2.11): a
/// `$natural` hint is 2, a hint naming no index is 2 with the query, and a
/// hint to an index that cannot answer the `$near` is 291.
pub(crate) fn check_near_hint(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    hint: Option<&Bson>,
    near: &Found,
    unplannable: impl Fn(&str) -> String,
) -> Result<Option<GeoIndex>, StorageError> {
    let Some(hint) = hint else { return Ok(None) };
    match hint {
        Bson::Document(d) if d.is_empty() => return Ok(None),
        Bson::Document(d) if d.contains_key("$natural") => {
            return Err(refuse(
                2,
                "geoNear expression not allowed with $natural hint",
            ))
        }
        _ => {}
    }
    let Some(spec) = hinted_spec(storage, db, coll, hint)? else {
        return Err(refuse(
            2,
            unplannable("hint provided does not correspond to an existing index"),
        ));
    };
    let index = GeoIndex::from_spec(&spec).filter(|ix| {
        ix.geo_field() == near.field
            && if ix.is_sphere() {
                near.near.spherical
            } else {
                !near.near.geojson
            }
    });
    match index {
        Some(ix) => Ok(Some(ix)),
        None => Err(refuse(
            291,
            unplannable("unable to find index for $geoNear query"),
        )),
    }
}

/// The filter's top-level clauses: its own, and those of a top-level
/// `$and`, as `(field, value)`.
fn clauses(filter: &Document) -> Vec<(&str, &Bson)> {
    let mut out = Vec::new();
    for (k, v) in filter {
        match (k.as_str(), v) {
            ("$and", Bson::Array(list)) => {
                for c in list {
                    if let Bson::Document(d) = c {
                        out.extend(clauses(d));
                    }
                }
            }
            (k, v) => out.push((k, v)),
        }
    }
    out
}

/// What the query makes of one field of a geo index, with its values kept:
/// explain prints them, and a scan reads their keys ([`Trailing::keys`]).
#[derive(Clone, Debug)]
pub(crate) enum Trailing {
    /// Every key: no predicate bounds the field (or it is the geo one).
    Full,
    /// One value (an equality).
    Point(Bson),
    /// The intervals of a range predicate.
    Ranges(Vec<Interval>),
}

impl Trailing {
    /// The bounds as the byte-sortable keys a scan compares.
    fn keys(&self) -> Option<FieldBounds> {
        Some(match self {
            Trailing::Full => FieldBounds::Full,
            Trailing::Point(v) => {
                FieldBounds::Point(secantus_core::sortkey::encode_value(v, None).ok()?)
            }
            Trailing::Ranges(list) => FieldBounds::Ranges(
                list.iter()
                    .map(|i| (sort_key(&i.lo), i.lo_incl, sort_key(&i.hi), i.hi_incl))
                    .collect(),
            ),
        })
    }

    /// The bounds as mongod prints them. `descending`: the index holds the
    /// field's keys from high to low.
    pub(crate) fn render(&self, descending: bool) -> Vec<Bson> {
        match self {
            Trailing::Full => render_bounds(&[Interval::all()], descending),
            Trailing::Point(v) => render_bounds(&[Interval::point(v.clone())], descending),
            Trailing::Ranges(list) => render_bounds(list, descending),
        }
    }
}

/// [`trailing_intervals`] as the keys a scan compares.
pub(crate) fn trailing_bounds(
    index: &GeoIndex,
    filter: &Document,
    multikey: &[bool],
) -> Option<Vec<FieldBounds>> {
    trailing_keys(&trailing_intervals(index, filter, multikey)?)
}

/// Each field's bounds as the keys a scan compares.
pub(crate) fn trailing_keys(bounds: &[Trailing]) -> Option<Vec<FieldBounds>> {
    bounds.iter().map(Trailing::keys).collect()
}

/// The bounds of the index's non-geo fields from the filter: one value
/// under an equality, all of them with no predicate. `None` when a field
/// has another predicate, whose bounds this does not build. `multikey`
/// says, per field of the index, whether an array has made it multikey: its
/// bounds are those of ONE predicate, the first of the query in canonical
/// order, since two of them may be met by different elements of an array
/// (measured 8.2.11: `{t: {$gte: 1, $lte: 2}}` over a multikey `t` scans
/// `[-inf, 2]`, and a document holding `[3, 0]` is returned).
pub(crate) fn trailing_intervals(
    index: &GeoIndex,
    filter: &Document,
    multikey: &[bool],
) -> Option<Vec<Trailing>> {
    // A `2d` index bounds no field but the geo one: it holds the values of
    // an array as one, which a bound would miss, and mongod filters its
    // entries by the predicate instead (measured 8.2.12).
    if !index.is_sphere() {
        return Some(vec![Trailing::Full; index.fields.len()]);
    }
    let cl = clauses(filter);
    let mut out = Vec::with_capacity(index.fields.len());
    for (at, field) in index.fields.iter().enumerate() {
        if at == index.geo_at {
            out.push(Trailing::Full);
            continue;
        }
        let kept: Vec<Bson> = cl
            .iter()
            .filter(|(k, _)| k == field)
            .filter_map(|(_, v)| without_negations(v))
            .collect();
        let preds: Vec<&Bson> = kept.iter().collect();
        if multikey.get(at).copied().unwrap_or(false) && !preds.is_empty() {
            out.push(multikey_bounds(field, &preds)?);
            continue;
        }
        let bound = match preds.as_slice() {
            [] => Trailing::Full,
            // A range on the field bounds it too (measured 8.2.11:
            // `{loc: "2dsphere", k: 1}` with `k: {$gte: "a"}` scans
            // `["a", {})`).
            [Bson::Document(d)]
                if d.keys().any(|k| k.starts_with('$')) && !d.contains_key("$eq") =>
            {
                range_bounds(d, false)?
            }
            [v] => equality_bounds(v, false)?,
            // Several clauses on the field: what they all allow.
            several => {
                let mut all = Vec::with_capacity(several.len());
                for v in several {
                    all.push(match v {
                        Bson::Document(d) if d.keys().any(|k| k.starts_with('$')) => (*d).clone(),
                        Bson::RegularExpression(_) => return None,
                        other => bson::doc! { "$eq": (*other).clone() },
                    });
                }
                ranges_of(all.iter().flatten(), false)?
            }
        };
        out.push(bound);
    }
    Some(out)
}

/// A predicate without its negations, which bound no field of a geo index
/// (measured 8.2.11): `None` when nothing is left.
fn without_negations(pred: &Bson) -> Option<Bson> {
    let Bson::Document(d) = pred else {
        return Some(pred.clone());
    };
    if !d.keys().any(|k| k.starts_with('$')) {
        return Some(pred.clone());
    }
    let left: Document = d
        .iter()
        .filter(|(op, _)| !matches!(op.as_str(), "$ne" | "$nin" | "$not"))
        .map(|(op, arg)| (op.clone(), arg.clone()))
        .collect();
    (!left.is_empty()).then_some(Bson::Document(left))
}

/// The bounds of an equality on a trailing field, never to a regex.
fn equality_bounds(v: &Bson, multikey: bool) -> Option<Trailing> {
    let value = match v {
        Bson::Document(d) if d.keys().any(|k| k.starts_with('$')) => {
            if d.len() == 1 {
                d.get("$eq")?
            } else {
                return None;
            }
        }
        other => other,
    };
    match value {
        Bson::RegularExpression(_) => return None,
        // Not always one value of the index: the planner's intervals.
        Bson::Array(_) | Bson::Document(_) | Bson::Null => {
            return range_bounds(&bson::doc! { "$eq": value.clone() }, multikey);
        }
        _ => {}
    }
    // A value with no key bounds nothing.
    secantus_core::sortkey::encode_value(value, None).ok()?;
    Some(Trailing::Point(value.clone()))
}

/// The bounds of a multikey trailing field: those of the first predicate of
/// the query, in canonical order, that bounds it (`plan.rs` takes one the
/// same way).
fn multikey_bounds(field: &str, preds: &[&Bson]) -> Option<Trailing> {
    // Each operator is a predicate of its own once canonical.
    let mut each: Vec<Bson> = Vec::new();
    for pred in preds {
        match pred {
            Bson::Document(d) if d.keys().any(|k| k.starts_with('$')) => {
                each.extend(d.iter().map(|(op, arg)| {
                    Bson::Document(bson::doc! { field: bson::doc! { op.clone(): arg.clone() } })
                }));
            }
            other => each.push(Bson::Document(bson::doc! { field: (*other).clone() })),
        }
    }
    let canonical = secantus_core::canonical_match(&Bson::Document(bson::doc! { "$and": each }));
    let ordered: Vec<Bson> = clauses(&canonical)
        .into_iter()
        .filter(|(k, _)| *k == field)
        .map(|(_, v)| v.clone())
        .collect();
    for pred in &ordered {
        let found = match pred {
            Bson::Document(d) if d.keys().any(|k| k.starts_with('$')) && !d.contains_key("$eq") => {
                range_bounds(d, true)
            }
            v => equality_bounds(v, true),
        };
        if found.is_some() {
            return found;
        }
    }
    None
}

/// The bounds a trailing field's operators make, each operator's
/// intervals intersected: `None` for one the bounds do not cover.
fn range_bounds(pred: &Document, multikey: bool) -> Option<Trailing> {
    ranges_of(pred, multikey)
}

/// [`range_bounds`] of the operators of one or more predicates.
fn ranges_of<'a>(
    operators: impl IntoIterator<Item = (&'a String, &'a Bson)>,
    multikey: bool,
) -> Option<Trailing> {
    let ctx = super::bounds::Ctx {
        multikey,
        sparse: false,
        collated: false,
        plain_strings: true,
        keys_only: false,
    };
    let mut list: Option<Vec<Interval>> = None;
    for (op, arg) in operators {
        let (part, _) = super::bounds::leaf_bounds(&bson::doc! { op.clone(): arg.clone() }, ctx)?;
        list = Some(match list {
            None => part,
            Some(have) => super::bounds::intersect(&have, &part),
        });
    }
    Some(Trailing::Ranges(list?))
}

/// The geo predicate the filter puts on the index's field, as the bounds
/// of a scan of it.
fn predicate_bounds(index: &GeoIndex, filter: &Document) -> Option<FieldBounds> {
    clauses(filter).into_iter().find_map(|(field, v)| {
        if field != index.geo_field() {
            return None;
        }
        let Bson::Document(cond) = v else { return None };
        cond.iter().find_map(|(op, arg)| match op.as_str() {
            "$geoWithin" | "$within" => index.predicate_bounds("$geoWithin", arg),
            "$geoIntersects" => index.predicate_bounds("$geoIntersects", arg),
            _ => None,
        })
    })
}

/// Whether the filter has a geo predicate on `field` at all.
fn has_geo_predicate(filter: &Document, field: &str) -> bool {
    clauses(filter).into_iter().any(|(f, v)| {
        f == field
            && matches!(v, Bson::Document(d)
                if d.keys().any(|k| matches!(k.as_str(), "$geoWithin" | "$within" | "$geoIntersects")))
    })
}

/// A scan of a geo index: the index and the bounds of each of its fields.
pub(crate) struct Scan {
    index: GeoIndex,
    bounds: Vec<FieldBounds>,
    /// A scan of the whole index (a hint with no geo predicate to bound it):
    /// a document the index does not hold is not returned.
    selects: bool,
}

/// The geo index scan mongod answers this read with, if it is one.
/// `hinted` is a hint's geo index; `elsewhere` whether the read goes
/// another way (the planner found a non-geo index to read, or a hint names
/// one, or the collection).
pub(crate) fn scan(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    hinted: Option<GeoIndex>,
    elsewhere: bool,
) -> Result<Option<Scan>, StorageError> {
    if let Some(index) = hinted {
        let multikey = multikey_fields(storage, db, coll, &index)?;
        let Some(mut bounds) = trailing_bounds(&index, filter, &multikey) else {
            return Ok(None);
        };
        let geo = predicate_bounds(&index, filter);
        let selects = geo.is_none();
        bounds[index.geo_at] = geo.unwrap_or(FieldBounds::Full);
        return Ok(Some(Scan {
            index,
            bounds,
            selects,
        }));
    }
    if elsewhere {
        return Ok(None);
    }
    let mut candidates: Vec<GeoIndex> = geo_indexes(storage, db, coll)?
        .into_iter()
        .filter(|ix| ix.geo_at == 0 && has_geo_predicate(filter, ix.geo_field()))
        .collect();
    // The `2dsphere` index first, as mongod's trial picks it.
    candidates.sort_by_key(|ix| !ix.is_sphere());
    for index in candidates {
        let Some(geo) = predicate_bounds(&index, filter) else {
            continue;
        };
        let multikey = multikey_fields(storage, db, coll, &index)?;
        let Some(mut bounds) = trailing_bounds(&index, filter, &multikey) else {
            return Ok(None);
        };
        bounds[index.geo_at] = geo;
        return Ok(Some(Scan {
            index,
            bounds,
            selects: false,
        }));
    }
    Ok(None)
}

fn decode(blob: &[u8]) -> Option<Document> {
    secantus_core::bsondoc::from_bytes(blob).ok()
}

impl Scan {
    /// The name of the geo index the scan reads.
    pub(crate) fn index_name(&self) -> &str {
        &self.index.name
    }

    /// `rows` (in insertion order) in the scan's order. A document the scan
    /// does not reach comes after the rest, unless the scan is of the whole
    /// index, which does not hold it.
    pub(crate) fn order(&self, rows: Rows) -> Option<Rows> {
        let mut keys = Vec::with_capacity(rows.len());
        for (_, blob) in &rows {
            keys.push(self.index.keys(&decode(blob)?));
        }
        let order =
            secantus_core::geoindex::scan_order(&keys, &self.bounds, &self.index.descending);
        Some(arrange(rows, order, !self.selects))
    }
}

/// `rows` in `order` (indexes into it), then, when `keep_rest`, the rows
/// it leaves out, in their own order.
fn arrange(rows: Rows, order: Vec<usize>, keep_rest: bool) -> Rows {
    let mut slots: Vec<Option<(RecordId, Vec<u8>)>> = rows.into_iter().map(Some).collect();
    let mut out: Rows = order
        .into_iter()
        .filter_map(|i| slots.get_mut(i).and_then(Option::take))
        .collect();
    if keep_rest {
        out.extend(slots.into_iter().flatten());
    }
    out
}

/// The index a `$near` (or `$geoNear`) on `field` reads when no hint names
/// one: the `2d` index before a `2dsphere` one, as mongod's trial picks.
pub(crate) fn near_index(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    field: &str,
    near: &secantus_core::geoshape::Near,
) -> Result<Option<GeoIndex>, StorageError> {
    let mut usable: Vec<GeoIndex> = geo_indexes(storage, db, coll)?
        .into_iter()
        .filter(|ix| {
            ix.geo_field() == field
                && if ix.is_sphere() {
                    near.spherical
                } else {
                    !near.geojson
                }
        })
        .collect();
    usable.sort_by_key(|ix| ix.is_sphere());
    Ok(usable.into_iter().next())
}

/// The predicates of `filter` the ring scans of a `2d` index test their
/// entries by; a `2dsphere` index's scans have bounds instead, and those of
/// an index some document has several entries in (`several`) test nothing.
pub(crate) fn on_entries(
    index: &GeoIndex,
    filter: &Document,
    several: bool,
) -> Vec<(String, Document)> {
    if several || index.is_sphere() || index.fields.len() < 2 {
        return Vec::new();
    }
    super::plan::decided_on_flat_entries(&index.fields, index.geo_at, filter)
}

/// The documents of the collection a `$near` search reads, decoded. `None`
/// past [`NEAR_COLLECTION`] documents.
fn collection(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
) -> Result<Option<Vec<(RecordId, Document)>>, StorageError> {
    let Some(all) = storage.collection_at_most(db, coll, NEAR_COLLECTION)? else {
        return Ok(None);
    };
    Ok(all
        .into_iter()
        .map(|(rid, blob)| decode(&blob).map(|d| (rid, d)))
        .collect())
}

/// What a `$near` read through `index` searches with, read as the
/// cursor asks: how it measures each document and the bounds of the
/// index's other fields. `None` when the search is not replayed here (as
/// [`near_rows`] declines it).
pub(crate) fn near_search(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    index: &GeoIndex,
    near: &secantus_core::geoshape::Near,
) -> Result<Option<(Measure, Vec<FieldBounds>)>, StorageError> {
    let multikey = multikey_fields(storage, db, coll, index)?;
    let Some(base) = trailing_bounds(index, filter, &multikey) else {
        return Ok(None);
    };
    if storage
        .collection_count_at_most(db, coll, NEAR_COLLECTION)?
        .is_none()
    {
        return Ok(None);
    }
    let several = multikey[index.geo_at];
    Ok(Measure::new(index, near, on_entries(index, filter, several)).map(|m| (m, base)))
}

/// `rows` (the documents a `$near` matched) in mongod's order, or `Err`
/// with them untouched when the search is not replayed here.
pub(crate) fn near_rows(
    storage: &dyn Storage,
    db: &str,
    coll: &str,
    filter: &Document,
    index: &GeoIndex,
    near: &Found,
    rows: Rows,
) -> Result<Result<Rows, Rows>, StorageError> {
    let multikey = multikey_fields(storage, db, coll, index)?;
    let Some(base) = trailing_bounds(index, filter, &multikey) else {
        return Ok(Err(rows));
    };
    let Some(all) = collection(storage, db, coll)? else {
        return Ok(Err(rows));
    };
    // The rest of the query is a filter over what the near stage returns
    // (the matched rows); the stage itself fetches every document its rings
    // reach, inside the bounds of the index's other fields.
    let docs: Vec<Document> = all.iter().map(|(_, d)| d.clone()).collect();
    let several = multikey[index.geo_at];
    let on_entries = on_entries(index, filter, several);
    let Some(order) = near_order(index, &base, &near.near, &docs, on_entries) else {
        return Ok(Err(rows));
    };
    let place: std::collections::HashMap<RecordId, usize> = order
        .iter()
        .enumerate()
        .map(|(at, &i)| (all[i].0.clone(), at))
        .collect();
    let (mut placed, rest_rows): (Rows, Rows) = rows
        .into_iter()
        .partition(|(rid, _)| place.contains_key(rid));
    placed.sort_by_key(|(rid, _)| place[rid]);
    if rest_rows.is_empty() {
        return Ok(Ok(placed));
    }
    // Rows the search did not return: kept, after the rest, nearest first.
    let rest_rows = near.nearest_first(rest_rows);
    placed.extend(rest_rows);
    Ok(Ok(placed))
}

/// The order `$geoNear` returns `docs` (the collection, in insertion
/// order) in: indexes into `docs`, or `None` when the search is not
/// replayed here. Its `query` is a filter over the search's output, apart
/// from an equality on a compound index's other field, which bounds it.
pub(crate) fn geo_near_order(
    index: &GeoIndex,
    multikey: &[bool],
    near: &secantus_core::geoshape::Near,
    query: Option<&Document>,
    docs: &[Document],
) -> Option<Vec<usize>> {
    if docs.len() > NEAR_COLLECTION {
        return None;
    }
    let empty = Document::new();
    let query = query.unwrap_or(&empty);
    let base = trailing_bounds(index, query, multikey)?;
    near_order(
        index,
        &base,
        near,
        docs,
        on_entries(index, query, multikey[index.geo_at]),
    )
}

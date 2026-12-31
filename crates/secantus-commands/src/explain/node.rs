//! The plan tree `explain` reports, and how each stage is printed.

use super::bounds::{render_bounds_under, render_key_pattern, Interval};
use bson::{doc, Bson, Document};
use secantus_core::collation::Collation;
use std::sync::Arc;

/// A count as mongod sends it: an int32 while it fits.
pub(crate) fn num(n: i64) -> Bson {
    match i32::try_from(n) {
        Ok(small) => Bson::Int32(small),
        Err(_) => Bson::Int64(n),
    }
}

/// What the planner knows about one index.
#[derive(Clone, Debug)]
pub(crate) struct IndexInfo {
    pub name: String,
    pub key: Document,
    pub unique: bool,
    pub sparse: bool,
    pub partial: Option<Document>,
    /// Per key field, the path components that hold arrays.
    pub multikey_paths: Vec<Vec<String>>,
    /// A `2d` index some document has more than one entry in: multikey, with
    /// no paths to name.
    pub several_points: bool,
    pub version: i32,
    pub collation: Option<Collation>,
    /// Every key value is `1` or `-1` (no text, geo, hashed or wildcard key).
    pub plain: bool,
    /// A `2d` or `2dsphere` index as mongod keys it, its ring search reads.
    pub geo: Option<secantus_core::geoindex::GeoIndex>,
    /// A wildcard index; see [`Wildcard`].
    pub wildcard: Option<Arc<Wildcard>>,
    /// The entry is one term's keys in a text index, which a `$text` scans.
    pub text: Option<Arc<TextKeys>>,
    /// A text index as the catalog holds it, which a query without a `$text`
    /// reads only when hinted, and then whole.
    pub whole_text: Option<Arc<secantus_core::fts::TextSpec>>,
    /// A text index a document has two terms or more in: it has no paths.
    pub text_multikey: bool,
    /// The entry stands for the collection's clustered key (the table is
    /// keyed by `_id`, so no index of its own): the name the collection
    /// was created with, which a hint names. mongod's planner reads it as
    /// a bounded collection scan, never as an index.
    pub clustered: Option<String>,
}

/// One term's keys in a text index.
#[derive(Clone, Debug)]
pub(crate) struct TextKeys {
    /// The `$text`'s argument, its index in it (`secantus_core::fts::Clause`).
    pub argument: Document,
    pub term: String,
    /// The fields ahead of the text's, each with the value the query gives.
    pub prefix: Vec<(String, Bson)>,
}

impl TextKeys {
    /// The score of the document's key for the term, `None` when it has none
    /// among the ones scanned.
    pub fn score_of(&self, doc: &Document) -> Option<f64> {
        let clause = secantus_core::fts::Clause::read(&self.argument)?;
        let term = secantus_core::fts::key_term(&self.term);
        let wanted: Vec<Vec<u8>> = self
            .prefix
            .iter()
            .map(|(_, value)| super::bounds::sort_key(value))
            .collect();
        let at = wanted.len();
        clause.spec.keys(doc).ok()?.into_iter().find_map(|key| {
            let found = key.get(at) == Some(&term)
                && key
                    .iter()
                    .zip(&wanted)
                    .all(|(held, value)| super::bounds::sort_key(held) == *value);
            key.get(at + 1).and_then(Bson::as_f64).filter(|_| found)
        })
    }
}

/// What a TEXT_MATCH stage prints of its search.
#[derive(Clone, Debug)]
pub(crate) struct TextSearch {
    pub index: String,
    pub prefix: Document,
    pub argument: Document,
}

impl TextSearch {
    /// The search as mongod parsed it (`parsedTextQuery`).
    fn parsed(&self) -> Document {
        let Some(clause) = secantus_core::fts::Clause::read(&self.argument) else {
            return Document::new();
        };
        let q = &clause.query;
        let terms = |set: &std::collections::BTreeSet<String>| -> Vec<Bson> {
            set.iter().cloned().map(Bson::String).collect()
        };
        let list = |of: &[String]| -> Vec<Bson> { of.iter().cloned().map(Bson::String).collect() };
        bson::doc! {
            "terms": terms(&q.terms),
            "negatedTerms": terms(&q.negated_terms),
            "phrases": list(&q.phrases),
            "negatedPhrases": list(&q.negated_phrases),
        }
    }
}

/// `node`'s documents with the score of the search below it, which a stage
/// above reads as [`crate::text::SCORE`]. `None`: no search is below it.
pub(crate) fn scored_by(node: &Node) -> Option<std::rc::Rc<secantus_core::fts::Clause>> {
    match node {
        Node::TextMatch { search, .. } => secantus_core::fts::Clause::read(&search.argument),
        Node::Fetch { input, .. }
        | Node::Sort { input, .. }
        | Node::Projection { input, .. }
        | Node::Skip(_, input)
        | Node::Limit(_, input)
        | Node::SortKeyGenerator(input)
        | Node::Subplan(input) => scored_by(input),
        Node::Or(inputs) => inputs.iter().find_map(scored_by),
        _ => None,
    }
}

/// What the planner knows of a wildcard index, which it plans one path at
/// a time: mongod expands the index into an entry per queried path, keyed
/// `{$_path: 1, <path>: 1}` (`expandWildcardIndexEntry`).
#[derive(Clone, Debug)]
pub(crate) struct Wildcard {
    /// The paths the index keys.
    pub projection: secantus_core::wildcard::Projection,
    /// Every dotted path some document holds an array at (the paths of its
    /// multikey metadata keys).
    pub arrays: std::collections::BTreeSet<String>,
    /// For the entry of one queried path: that path.
    pub path: Option<String>,
    /// The entry mongod expands the index to for a query, for one path or
    /// for none; not the index itself.
    pub expanded: bool,
    /// For the entry of a compound index that names no path (`{y: 1,
    /// $_path: 1}`): where the keys it reads hold the value under
    /// `$_path`, a slot the entry does not print and bounds in full, and its
    /// direction.
    pub value_at: Option<(usize, i64)>,
}

impl IndexInfo {
    /// A wildcard index itself, not yet expanded to a path.
    pub fn is_wildcard_base(&self) -> bool {
        self.wildcard.as_ref().is_some_and(|w| !w.expanded)
    }

    /// A `2d` index: mongod tracks no multikey paths for it.
    pub fn is_two_d(&self) -> bool {
        self.key.values().any(|v| v.as_str() == Some("2d"))
    }

    pub fn is_text(&self) -> bool {
        self.text.is_some() || self.whole_text.is_some()
    }

    pub fn is_multikey(&self) -> bool {
        self.several_points
            || self.text_multikey
            || self.multikey_paths.iter().any(|p| !p.is_empty())
    }

    pub fn fields(&self) -> Vec<(&str, i64)> {
        self.key
            .iter()
            .map(|(k, v)| (k.as_str(), crate::util::as_i64(v).unwrap_or(1)))
            .collect()
    }

    /// Whether key field `pos` is hashed: its keys are the hashes of its
    /// values, which no range, and no sort, can be read from.
    pub fn is_hashed(&self, pos: usize) -> bool {
        self.key
            .values()
            .nth(pos)
            .is_some_and(secantus_core::hashed::is_hashed_spec)
    }

    /// Whether the index has a hashed field.
    pub fn has_hashed(&self) -> bool {
        self.key.values().any(secantus_core::hashed::is_hashed_spec)
    }

    pub fn position(&self, field: &str) -> Option<usize> {
        self.key.keys().position(|k| k == field)
    }

    /// mongod's `IndexScanNode::hasField` for one key field: the index
    /// holds `field` and no component of its path holds an array, so its
    /// keys are its values (mongod 8.2.11 covers `a` from `a_1_c_1` when
    /// only `c` holds arrays, `multiKeyPaths: {a: [], c: ["c"]}`).
    pub fn holds_value(&self, field: &str) -> bool {
        self.position(field).is_some_and(|i| {
            // A hashed field's key is its hash, not its value.
            !self.is_hashed(i)
                && !self.is_text()
                && self.multikey_paths.get(i).is_none_or(|p| p.is_empty())
        })
    }

    /// The flags every index-scanning stage carries, in mongod's order.
    /// `distinct`: a DISTINCT_SCAN states its fetching before the version.
    fn describe(&self, out: &mut Document, distinct: Option<bool>) {
        out.insert("keyPattern", self.key.clone());
        out.insert("indexName", self.name.clone());
        if let Some(c) = &self.collation {
            out.insert("collation", c.spec().clone());
        }
        out.insert("isMultiKey", self.is_multikey());
        // The `_id` index cannot be multikey, and mongod prints no paths for
        // it, nor for an index with a hashed field (it tracks none).
        if self.name != "_id_" && !self.has_hashed() && !self.is_two_d() && !self.is_text() {
            let mut paths = Document::new();
            for (field, parts) in self.key.keys().zip(&self.multikey_paths) {
                paths.insert(
                    field.clone(),
                    parts.iter().cloned().map(Bson::String).collect::<Vec<_>>(),
                );
            }
            out.insert("multiKeyPaths", paths);
        }
        out.insert("isUnique", self.unique);
        out.insert("isSparse", self.sparse);
        out.insert("isPartial", self.partial.is_some());
        if let Some(fetching) = distinct {
            out.insert("isShardFiltering", false);
            out.insert("isFetching", fetching);
        }
        out.insert("indexVersion", self.version);
    }
}

/// One index scan: the index, the bounds per key field, the direction.
#[derive(Clone, Debug)]
pub(crate) struct IxScan {
    pub index: Arc<IndexInfo>,
    /// Ascending intervals per key field, whatever the field's direction.
    pub bounds: Vec<Vec<Interval>>,
    pub backward: bool,
    /// A predicate rechecked against the key.
    pub filter: Option<Document>,
    /// `min` / `max` were given: mongod prints no bounds.
    pub no_bounds: bool,
    /// A walk of the whole index that mongod builds outside its access
    /// planner (`QueryPlannerAccess::scanWholeIndex`): the scan a sort is
    /// read in, or a hinted index with no predicate on its leading field.
    /// Its planning makes no interrupt check for it (RM-360).
    pub whole: bool,
    /// The scans mongod's access planner built to make this one: more than
    /// one when `collapseEquivalentScans` joined branches that read the
    /// same index between the same bounds (RM-1102's count of planning
    /// checks).
    pub built: usize,
}

impl IxScan {
    pub fn full(index: Arc<IndexInfo>) -> Self {
        let n = index.key.len();
        IxScan {
            index,
            bounds: vec![vec![Interval::all()]; n],
            backward: false,
            filter: None,
            no_bounds: false,
            whole: false,
            built: 1,
        }
    }

    fn bounds_doc(&self) -> Document {
        let mut out = Document::new();
        if self.no_bounds {
            return out;
        }
        for ((field, dir), list) in self.index.fields().into_iter().zip(&self.bounds) {
            out.insert(
                field,
                render_bounds_under(
                    list,
                    (dir < 0) != self.backward,
                    self.index.collation.as_ref(),
                ),
            );
        }
        out
    }

    fn direction(&self) -> &'static str {
        if self.backward {
            "backward"
        } else {
            "forward"
        }
    }

    /// The first and last key of a scan of one run of keys, for
    /// `COUNT_SCAN` (`IndexBoundsBuilder::isSingleInterval`): fields bounded
    /// by a point, then at most one by a range, then none bounded. A field
    /// after an exclusive end takes the value that leaves out every key
    /// holding that end (measured 8.2.11, 2026-12-01). `None` for any other
    /// scan.
    pub fn single_range(&self) -> Option<(Document, bool, Document, bool)> {
        let (mut start, mut end) = (Document::new(), Document::new());
        let (mut start_incl, mut end_incl) = (true, true);
        let mut ranged = false;
        for ((field, dir), list) in self.index.fields().into_iter().zip(&self.bounds) {
            let [one] = list.as_slice() else { return None };
            let (lo, lo_incl, hi, hi_incl) = if dir < 0 {
                (&one.hi, one.hi_incl, &one.lo, one.lo_incl)
            } else {
                (&one.lo, one.lo_incl, &one.hi, one.hi_incl)
            };
            if ranged {
                if !one.is_all() {
                    return None;
                }
                start.insert(field, if start_incl { lo } else { hi }.clone());
                end.insert(field, if end_incl { hi } else { lo }.clone());
                continue;
            }
            ranged = !one.is_point();
            start.insert(field, lo.clone());
            end.insert(field, hi.clone());
            start_incl = lo_incl;
            end_incl = hi_incl;
        }
        Some((start, start_incl, end, end_incl))
    }
}

/// The `_id` range of a scan of a clustered collection, whose RecordIds are
/// the `_id`s (mongod's `CollectionScanNode::minRecord` / `maxRecord`).
/// The ends are as `explain` prints them.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct RidRange {
    pub min: Bson,
    pub min_incl: bool,
    pub max: Bson,
    pub max_incl: bool,
    /// The clustered collection's collation, when the query reads under it:
    /// its RecordIds are then the `_id`s' collation keys, and so are the ends
    /// mongod prints and scans between (measured 8.2.11, RM-1037).
    pub keyed: KeyedBy,
}

/// The collation a clustered scan's RecordIds are keyed under.
#[derive(Clone, Default)]
pub(crate) struct KeyedBy(pub Option<Box<Collation>>);

impl PartialEq for KeyedBy {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same(b),
            _ => false,
        }
    }
}

impl std::fmt::Debug for KeyedBy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "collated"
        } else {
            "simple"
        })
    }
}

impl KeyedBy {
    /// `v` as the RecordIds order it: its collation key, or itself.
    pub fn key(&self, v: &Bson) -> Bson {
        match &self.0 {
            // The string bracket's start, the empty string, is printed and
            // scanned from as it is (measured 8.2.11: `{_id: {$lt: "C"}}`
            // is `minRecord: ""`).
            Some(_) if matches!(v, Bson::String(s) if s.is_empty()) => v.clone(),
            Some(c) => secantus_core::collation::comparison_key(v, c),
            None => v.clone(),
        }
    }
}

/// What a scan of `local.oplog.rs` does that no other collection's does
/// (measured 8.2.11, 2026-12-01, RM-1048).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct OplogScan {
    /// Where the filter's `ts` comparisons start and stop a forward scan
    /// (`secantus_core::oplog_scan`). The scan still runs the whole filter.
    pub min: Option<i64>,
    pub max: Option<i64>,
    /// Its first work waits for the writes in flight to be visible, which
    /// it counts as a yield: a forward scan's that is not tailable.
    pub waits: bool,
}

/// What a stage tests each document by. Shared, since a query is planned as
/// up to 64 candidates that are each copied on their way to a trial, and the
/// filter can be most of a 16 MB message.
pub(crate) type Filter = Option<Arc<Document>>;

/// A stage of the plan.
#[derive(Clone, Debug)]
pub(crate) enum Node {
    CollScan {
        filter: Filter,
        backward: bool,
        /// A scan of the oplog.
        oplog: Option<OplogScan>,
        /// A clustered collection's scan between two `_id`s: mongod names
        /// it CLUSTERED_IXSCAN.
        range: Option<RidRange>,
    },
    IxScan(IxScan),
    Fetch {
        filter: Filter,
        input: Box<Node>,
    },
    Or(Vec<Node>),
    /// An intersection of scans that each return their documents in
    /// RecordId order.
    AndSorted(Vec<Node>),
    SortMerge {
        pattern: Document,
        /// Each result is tested for a duplicate (`MergeSortNode::dedup`):
        /// always for an `$or`'s branches, and for the scans one exploded
        /// into only when its index is multikey.
        dedup: bool,
        inputs: Vec<Node>,
    },
    Sort {
        pattern: Document,
        limit: Option<i64>,
        /// Sorting index keys below the fetch: mongod calls the type `default`.
        on_keys: bool,
        /// The sort keeps each member's metadata beside its document (its
        /// RecordId, a `$meta` value the projection reads): mongod's
        /// `canUseSimpleSort` refuses its `simple` sort, which discards them,
        /// and the type is `default` (RM-472).
        keeps_metadata: bool,
        input: Box<Node>,
    },
    Skip(i64, Box<Node>),
    Limit(i64, Box<Node>),
    Projection {
        name: &'static str,
        spec: Document,
        input: Box<Node>,
    },
    ReturnKey(Box<Node>),
    /// Computes each document's sort key for a later stage that reads it
    /// (`{$meta: "sortKey"}`, a `$rank`), where the plan has no sort of its
    /// own to keep one (`analyzeDataAccess`, RM-428).
    SortKeyGenerator(Box<Node>),
    Subplan(Box<Node>),
    /// A `$near`'s ring search of a geo index: GEO_NEAR_2D, or
    /// GEO_NEAR_2DSPHERE when `sphere` (RM-578). It returns documents.
    GeoNear {
        index: Arc<IndexInfo>,
        sphere: bool,
        /// The `$near` clause, which the search answers.
        clause: Document,
        /// The predicates a `2d` ring's IXSCAN decides on its keys, as
        /// mongod lists them as the scan's `filter` (RM-780).
        scan_filter: Option<Document>,
        /// Each index field's bounds, as the planner built them from the
        /// predicates it absorbed (the geo field's entry is unused). The
        /// search scans these, so it applies every predicate the plan
        /// drops from its FETCH filter (RM-1056).
        bounds: Vec<Vec<super::bounds::Interval>>,
    },
    /// A `$text`'s search: what is left to look for in each document the
    /// index's entries found (`TEXT_MATCH`).
    TextMatch {
        search: Arc<TextSearch>,
        input: Box<Node>,
    },
    /// The terms' scans, each document's score added up over them
    /// (`TEXT_OR`): it returns documents, once every scan has ended.
    TextOr(Vec<Node>),
    Eof(&'static str),
    /// A point lookup through a unique index: `path == value`.
    Express {
        index: Arc<IndexInfo>,
        value: Bson,
    },
    IdHack(Bson),
    /// An update or delete of one document by `_id`.
    ExpressWrite {
        index: Arc<IndexInfo>,
        value: Bson,
        delete: bool,
    },
    Count(Box<Node>),
    CountScan(IxScan),
    FastCount,
    /// The scan, and how many leading key fields make a distinct value.
    /// The scan, how many leading fields make a value, and whether it
    /// fetches each document (a `$group` taking `$first` of another field).
    DistinctScan(IxScan, usize, bool),
    Update(Box<Node>),
    Delete {
        batched: bool,
        input: Box<Node>,
    },
}

/// What running a stage counted. Mirrors the `Node` tree.
#[derive(Clone, Debug, Default)]
pub(crate) struct Stats {
    pub n_returned: i64,
    pub keys: i64,
    pub docs: i64,
    /// Stage-specific counters, appended after the plan's own fields.
    pub extra: Document,
    pub children: Vec<Stats>,
    /// mongod's per-stage accounting of `work()` calls, kept where a stage
    /// was stepped one work at a time (a plan's trial).
    pub work: Option<WorkCounts>,
}

/// `PlanStage::CommonStats`'s work accounting, and an index scan's seeks
/// and duplicate checks.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct WorkCounts {
    pub works: i64,
    pub advanced: i64,
    pub need_time: i64,
    /// Works that waited (`NEED_YIELD`): only a scan of the oplog's first.
    pub need_yield: i64,
    pub eof: bool,
    pub seeks: i64,
    pub dups_tested: i64,
    pub dups_dropped: i64,
    /// `saveState` and `restoreState`: the yields the stage went through.
    pub saved: i64,
    pub restored: i64,
    /// `executionTimeMillisEstimate`: the time spent in the stage's works,
    /// on a coarse clock as mongod's fast clock source times them.
    pub millis: i64,
}

impl Stats {
    /// Keys and documents examined by this stage and everything under it.
    pub fn totals(&self) -> (i64, i64) {
        let (mut k, mut d) = (self.keys, self.docs);
        for c in &self.children {
            let (ck, cd) = c.totals();
            k += ck;
            d += cd;
        }
        (k, d)
    }
}

fn child(stats: Option<&Stats>, i: usize) -> Option<&Stats> {
    stats.and_then(|s| s.children.get(i))
}

/// `filter` as a stage prints it: the predicates mongod derives of an
/// `$expr` are taken out of every `$and` under it, below an `$or` too but
/// not below a `$nor`, and an `$and` one leaves with one clause stays an
/// `$and` (measured 8.2.11, 2026-12-29).
pub(crate) fn without_twins(filter: &Document) -> Document {
    let mut out = filter.clone();
    for (key, value) in out.iter_mut() {
        if let ("$and" | "$or", Bson::Array(children)) = (key.as_str(), value) {
            if key == "$and" {
                let kept = |c: &Bson| !c.as_document().is_some_and(super::plan::is_expr_twin);
                if children.iter().any(kept) {
                    children.retain(kept);
                }
            }
            for child in children {
                if let Bson::Document(d) = child {
                    *d = without_twins(d);
                }
            }
        }
    }
    out
}

impl Node {
    /// The plan under its projection, skip and limit.
    pub(crate) fn without_paging(&self) -> &Node {
        let mut node = self;
        loop {
            node = match node {
                Node::Projection { input, .. } | Node::Skip(_, input) | Node::Limit(_, input) => {
                    input
                }
                _ => return node,
            };
        }
    }

    pub fn fetch(filter: Filter, input: Node) -> Node {
        Node::Fetch {
            filter,
            input: Box::new(input),
        }
    }

    /// The stage as `explain` prints it; with `stats`, as `executionStages`.
    pub fn to_doc(&self, stats: Option<&Stats>) -> Document {
        let mut out = Document::new();
        let work = stats.and_then(|s| s.work);
        let counted = |out: &mut Document| {
            if let Some(s) = stats {
                out.insert("nReturned", num(s.n_returned));
            }
            if let Some(w) = work {
                out.insert("executionTimeMillisEstimate", num(w.millis));
                out.insert("works", num(w.works));
                out.insert("advanced", num(w.advanced));
                out.insert("needTime", num(w.need_time));
                out.insert("needYield", num(w.need_yield));
                out.insert("saveState", num(w.saved));
                out.insert("restoreState", num(w.restored));
                // A stage whose run failed on a document says so before
                // its `isEOF` (RM-898).
                if let Some(failed) = stats.and_then(|s| s.extra.get("failed")) {
                    out.insert("failed", failed.clone());
                }
                out.insert("isEOF", i32::from(w.eof));
            }
        };
        let extra = |out: &mut Document| {
            if let Some(s) = stats {
                for (k, v) in &s.extra {
                    if k == "failed" && work.is_some() {
                        continue;
                    }
                    out.insert(k.clone(), v.clone());
                }
            }
        };
        let input_of = |out: &mut Document, input: &Node| {
            out.insert("inputStage", input.to_doc(child(stats, 0)));
        };
        let inputs_of = |out: &mut Document, inputs: &[Node]| {
            let list: Vec<Bson> = inputs
                .iter()
                .enumerate()
                .map(|(i, n)| Bson::Document(n.to_doc(child(stats, i))))
                .collect();
            out.insert("inputStages", list);
        };
        match self {
            Node::CollScan {
                filter,
                backward,
                range,
                oplog,
            } => {
                out.insert(
                    "stage",
                    if range.is_some() {
                        "CLUSTERED_IXSCAN"
                    } else {
                        "COLLSCAN"
                    },
                );
                if let Some(f) = filter {
                    out.insert("filter", without_twins(f));
                }
                counted(&mut out);
                out.insert("direction", if *backward { "backward" } else { "forward" });
                if let Some(r) = range {
                    // An end `min` / `max` left open is not printed. A
                    // range that is MinKey (MaxKey) at both ends was given
                    // that value, and prints it (RM-949). A range from code
                    // with scope to an exclusive MaxKey is that type's
                    // bracket, and prints its end (RM-1091).
                    if r.min != Bson::MinKey || r.max == Bson::MinKey {
                        out.insert("minRecord", r.keyed.key(&r.min));
                    }
                    if r.max != Bson::MaxKey
                        || r.min == Bson::MaxKey
                        || (!r.max_incl && matches!(r.min, Bson::JavaScriptCodeWithScope(_)))
                    {
                        out.insert("maxRecord", r.keyed.key(&r.max));
                    }
                }
                if let Some(scan) = oplog {
                    if let Some(min) = scan.min {
                        out.insert("minRecord", Bson::Int64(min));
                    }
                    if let Some(max) = scan.max {
                        out.insert("maxRecord", Bson::Int64(max));
                    }
                }
                if let Some(s) = stats {
                    out.insert("docsExamined", num(s.docs));
                }
            }
            Node::IxScan(ix) => {
                out.insert("stage", "IXSCAN");
                if let Some(f) = &ix.filter {
                    out.insert("filter", without_twins(f));
                }
                counted(&mut out);
                ix.index.describe(&mut out, None);
                out.insert("direction", ix.direction());
                out.insert("indexBounds", ix.bounds_doc());
                if let Some(s) = stats {
                    out.insert("keysExamined", num(s.keys));
                }
                if let Some(w) = work {
                    out.insert("seeks", num(w.seeks));
                    out.insert("dupsTested", num(w.dups_tested));
                    out.insert("dupsDropped", num(w.dups_dropped));
                }
            }
            Node::Fetch { filter, input } => {
                out.insert("stage", "FETCH");
                if let Some(f) = filter {
                    out.insert("filter", without_twins(f));
                }
                counted(&mut out);
                if let Some(s) = stats {
                    out.insert("docsExamined", num(s.docs));
                }
                if work.is_some() {
                    let held = stats.and_then(|s| s.extra.get(super::exec::HELD));
                    out.insert(
                        super::exec::HELD,
                        held.cloned().unwrap_or(bson::Bson::Int32(0)),
                    );
                }
                input_of(&mut out, input);
            }
            Node::Or(inputs) => {
                out.insert("stage", "OR");
                counted(&mut out);
                extra(&mut out);
                inputs_of(&mut out, inputs);
            }
            Node::AndSorted(inputs) => {
                out.insert("stage", "AND_SORTED");
                counted(&mut out);
                extra(&mut out);
                inputs_of(&mut out, inputs);
            }
            Node::SortMerge {
                pattern, inputs, ..
            } => {
                out.insert("stage", "SORT_MERGE");
                counted(&mut out);
                out.insert("sortPattern", pattern.clone());
                extra(&mut out);
                inputs_of(&mut out, inputs);
            }
            Node::Sort {
                pattern,
                limit,
                on_keys,
                keeps_metadata,
                input,
            } => {
                out.insert("stage", "SORT");
                counted(&mut out);
                out.insert("sortPattern", pattern.clone());
                out.insert("memLimit", mem_limit());
                if let Some(n) = limit {
                    out.insert("limitAmount", num(*n));
                }
                out.insert(
                    "type",
                    if *on_keys || *keeps_metadata {
                        "default"
                    } else {
                        "simple"
                    },
                );
                extra(&mut out);
                input_of(&mut out, input);
            }
            Node::Skip(n, input) => {
                out.insert("stage", "SKIP");
                counted(&mut out);
                out.insert("skipAmount", num(*n));
                input_of(&mut out, input);
            }
            Node::Limit(n, input) => {
                out.insert("stage", "LIMIT");
                counted(&mut out);
                out.insert("limitAmount", num(*n));
                input_of(&mut out, input);
            }
            Node::Projection { name, spec, input } => {
                out.insert("stage", *name);
                counted(&mut out);
                out.insert("transformBy", spec.clone());
                input_of(&mut out, input);
            }
            Node::ReturnKey(input) => {
                out.insert("stage", "RETURN_KEY");
                counted(&mut out);
                input_of(&mut out, input);
            }
            Node::SortKeyGenerator(input) => {
                out.insert("stage", "SORT_KEY_GENERATOR");
                counted(&mut out);
                input_of(&mut out, input);
            }
            Node::Subplan(input) => {
                out.insert("stage", "SUBPLAN");
                counted(&mut out);
                input_of(&mut out, input);
            }
            Node::GeoNear { index, sphere, .. } => {
                out.insert(
                    "stage",
                    if *sphere {
                        "GEO_NEAR_2DSPHERE"
                    } else {
                        "GEO_NEAR_2D"
                    },
                );
                counted(&mut out);
                out.insert("keyPattern", index.key.clone());
                out.insert("indexName", index.name.clone());
                out.insert("indexVersion", index.version);
                extra(&mut out);
            }
            Node::Eof(kind) => {
                out.insert("stage", "EOF");
                counted(&mut out);
                out.insert("type", *kind);
            }
            Node::Express { index, .. } if index.clustered.is_some() => {
                out.insert("stage", "EXPRESS_CLUSTERED_IXSCAN");
                if let Some(s) = stats {
                    out.insert("keysExamined", num(s.keys));
                    out.insert("docsExamined", num(s.docs));
                    out.insert("nReturned", num(s.n_returned));
                }
            }
            Node::Express { index, .. } => {
                out.insert("stage", "EXPRESS_IXSCAN");
                out.insert("keyPattern", render_key_pattern(&index.key));
                out.insert("indexName", index.name.clone());
                if let Some(s) = stats {
                    out.insert("keysExamined", num(s.keys));
                    out.insert("docsExamined", num(s.docs));
                    out.insert("nReturned", num(s.n_returned));
                }
            }
            Node::IdHack(_) => {
                out.insert("stage", "IDHACK");
                counted(&mut out);
                if let Some(s) = stats {
                    out.insert("keysExamined", num(s.keys));
                    out.insert("docsExamined", num(s.docs));
                }
            }
            Node::TextMatch { search, input } => {
                out.insert("stage", "TEXT_MATCH");
                counted(&mut out);
                out.insert("indexPrefix", search.prefix.clone());
                out.insert("indexName", search.index.clone());
                out.insert("parsedTextQuery", search.parsed());
                out.insert("textIndexVersion", 3_i32);
                extra(&mut out);
                input_of(&mut out, input);
            }
            Node::TextOr(inputs) => {
                out.insert("stage", "TEXT_OR");
                counted(&mut out);
                if let Some(s) = stats {
                    out.insert("docsExamined", num(s.docs));
                }
                extra(&mut out);
                match inputs.as_slice() {
                    [one] => input_of(&mut out, one),
                    _ => inputs_of(&mut out, inputs),
                }
            }
            Node::ExpressWrite { index, delete, .. } => {
                out.insert(
                    "stage",
                    if *delete {
                        "EXPRESS_DELETE"
                    } else {
                        "EXPRESS_UPDATE"
                    },
                );
                // A clustered collection has no index to name.
                if index.clustered.is_none() {
                    out.insert("keyPattern", render_key_pattern(&index.key));
                    out.insert("indexName", index.name.clone());
                }
                if let Some(s) = stats {
                    out.insert("keysExamined", num(s.keys));
                    out.insert("docsExamined", num(s.docs));
                    out.insert("nReturned", num(s.n_returned));
                }
                extra(&mut out);
            }
            Node::Count(input) => {
                out.insert("stage", "COUNT");
                counted(&mut out);
                extra(&mut out);
                input_of(&mut out, input);
            }
            Node::CountScan(ix) => {
                out.insert("stage", "COUNT_SCAN");
                counted(&mut out);
                if let Some(s) = stats {
                    out.insert("keysExamined", num(s.keys));
                }
                ix.index.describe(&mut out, None);
                let (start, start_incl, end, end_incl) = ix.single_range().unwrap_or_default();
                out.insert(
                    "indexBounds",
                    doc! {
                        "startKey": start,
                        "startKeyInclusive": start_incl,
                        "endKey": end,
                        "endKeyInclusive": end_incl,
                    },
                );
            }
            Node::FastCount => {
                out.insert("stage", "RECORD_STORE_FAST_COUNT");
                counted(&mut out);
                extra(&mut out);
            }
            Node::DistinctScan(ix, _, fetching) => {
                out.insert("stage", "DISTINCT_SCAN");
                counted(&mut out);
                ix.index.describe(&mut out, Some(*fetching));
                out.insert("direction", ix.direction());
                out.insert("indexBounds", ix.bounds_doc());
                if let Some(s) = stats {
                    out.insert("keysExamined", num(s.keys));
                }
                extra(&mut out);
            }
            Node::Update(input) => {
                out.insert("stage", "UPDATE");
                counted(&mut out);
                extra(&mut out);
                input_of(&mut out, input);
            }
            Node::Delete { batched, input } => {
                out.insert("stage", if *batched { "BATCHED_DELETE" } else { "DELETE" });
                counted(&mut out);
                extra(&mut out);
                input_of(&mut out, input);
            }
        }
        out
    }
}

/// The `memLimit` of a sort: the budget in force (RM-315).
pub(super) fn mem_limit() -> i32 {
    i32::try_from(secantus_core::memlimit::budgets().sort).unwrap_or(i32::MAX)
}

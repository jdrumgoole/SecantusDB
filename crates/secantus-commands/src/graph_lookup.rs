//! `$graphLookup` as mongod 8.2 runs it (`DocumentSourceGraphLookUp`): for
//! each input document a search a depth at a time. Each depth asks the
//! collection, in one query, for the documents whose `connectToField` has a
//! value of the frontier, except the values a cache kept from an earlier
//! query has; what is found and was not before joins the answer, and its
//! `connectFromField` values are the next frontier. Measured on 8.2.11,
//! 2026-12-29:
//!
//! - without a `maxDepth` the search ends when nothing new is found, however
//!   deep that is;
//! - only a value that is there is matched: `null` finds an explicit null and
//!   not a missing field, and a missing `startWith` finds nothing;
//! - the cache has what a query found under those of its `connectToField`
//!   values that were asked for, by equality. So a regular expression, which
//!   the first query matches strings with, finds only the regular
//!   expressions equal to it from then on;
//! - documents are told apart by their `_id`, whatever the collation;
//! - past its memory budget the stage spills, or is refused (292) where it
//!   may not; and past another the array it makes is refused (8442700),
//!   unless an `$unwind` behind the stage takes the documents one by one.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use bson::{doc, Bson, Document};
use secantus_core::collation::Collation;
use secantus_core::expressions::Field;
use secantus_core::fallback::Fallback;
use secantus_core::pulled::{gkey, GKey, Pages};
use secantus_core::vars::Vars;
use secantus_core::{all_values_at_path, memlimit};

use crate::aggregate::{bad_value, budget_error, running_error, set_field_path, JoinIndex};
use crate::storage::Storage;
use crate::CommandError;

type R<T> = Result<T, CommandError>;

/// The stage's argument.
struct Spec<'a> {
    from: &'a str,
    start_with: &'a Bson,
    connect_from: &'a str,
    connect_to: &'a str,
    as_field: &'a str,
    max_depth: Option<i64>,
    depth_field: Option<&'a str>,
    restrict: Option<&'a Document>,
}

impl<'a> Spec<'a> {
    fn of(spec: Option<&'a Bson>) -> R<Spec<'a>> {
        let spec = spec
            .and_then(Bson::as_document)
            .ok_or_else(|| bad_value("$graphLookup requires a document spec"))?;
        let text = |field| {
            spec.get_str(field)
                .map_err(|_| bad_value(format!("$graphLookup requires '{field}' as a string")))
        };
        Ok(Spec {
            from: text("from")?,
            start_with: spec
                .get("startWith")
                .ok_or_else(|| bad_value("$graphLookup requires 'startWith'"))?,
            connect_from: text("connectFromField")?,
            connect_to: text("connectToField")?,
            as_field: text("as")?,
            max_depth: spec
                .get("maxDepth")
                .and_then(secantus_core::hashed::whole_number),
            depth_field: spec.get_str("depthField").ok(),
            restrict: spec
                .get_document("restrictSearchWithMatch")
                .ok()
                .filter(|r| !r.is_empty()),
        })
    }

    /// The query for the documents that have one of `values`.
    fn filter(&self, values: Vec<Bson>) -> Document {
        let wanted = doc! { self.connect_to: { "$in": values, "$exists": true } };
        match self.restrict {
            Some(restrict) => doc! { "$and": [wanted, restrict.clone()] },
            None => wanted,
        }
    }
}

/// What is held of a search's answer before the rest goes to pages, which
/// spill.
const HELD: usize = 4 << 20;

/// What a search found, nearest first.
#[derive(Default)]
pub(crate) struct Found {
    head: Vec<Document>,
    rest: Pages,
    /// What the documents come to, as mongod reckons them.
    size: usize,
    given: usize,
}

impl Found {
    fn push(&mut self, doc: Document) -> R<()> {
        self.size += memlimit::document_size(&doc);
        if self.size <= HELD {
            self.head.push(doc);
            return Ok(());
        }
        self.rest.push(&doc).map_err(budget_error)
    }

    fn len(&self) -> usize {
        self.head.len() + self.rest.len()
    }

    /// How many [`Found::next`] has given.
    pub(crate) fn given(&self) -> usize {
        self.given
    }

    /// The next few of them.
    pub(crate) fn next(&mut self) -> R<Vec<Document>> {
        let mut out = Vec::new();
        let mut bytes = 0;
        while self.given < self.len() && bytes < HELD {
            let doc = match self.head.get_mut(self.given) {
                Some(doc) => std::mem::take(doc),
                None => {
                    let at = self.given - self.head.len();
                    self.rest.document(at).map_err(budget_error)?
                }
            };
            bytes += memlimit::bson_len(&doc);
            self.given += 1;
            out.push(doc);
        }
        Ok(out)
    }
}

/// A set of values in the order they came.
#[derive(Default)]
struct Frontier {
    values: Vec<(GKey, Bson)>,
    keys: HashSet<GKey>,
    size: usize,
}

impl Frontier {
    fn add(&mut self, value: &Bson) -> R<()> {
        let key = gkey(value).map_err(unkeyed)?;
        if self.keys.insert(key.clone()) {
            self.size += memlimit::index_key_len(std::slice::from_ref(value));
            self.values.push((key, value.clone()));
        }
        Ok(())
    }
}

fn unkeyed(f: Fallback) -> CommandError {
    match f.as_mongo() {
        Some(_) => budget_error(f),
        None => bad_value("$graphLookup cannot compare a value of this type"),
    }
}

/// One input document's search.
struct Walk {
    seen: HashSet<GKey>,
    found: Found,
    next: Frontier,
    depth: i64,
}

/// A collection that is held, and where it has each `connectToField` value.
type Pool = (Rc<Vec<Document>>, Option<Rc<JoinIndex>>);

/// The stage, with what it keeps between input documents.
pub(crate) struct Searches<'a> {
    storage: &'a dyn Storage,
    db: &'a str,
    vars: &'a Vars,
    collation: Option<&'a Collation>,
    spec: Spec<'a>,
    /// The collection is too large to be held.
    large: bool,
    /// The collection, once a search has needed it whole.
    pool: Option<Pool>,
    /// An index of it leads with the field searched.
    leading: bool,
    cache: HashMap<GKey, Vec<Rc<Document>>>,
    cached: usize,
}

impl<'a> Searches<'a> {
    pub(crate) fn of(
        spec: Option<&'a Bson>,
        db: &'a str,
        vars: &'a Vars,
        storage: &'a dyn Storage,
        collation: Option<&'a Collation>,
    ) -> R<Searches<'a>> {
        let spec = Spec::of(spec)?;
        let large = crate::aggregate::too_large_to_pool(storage, db, spec.from)?;
        let leading = crate::aggregate::foreign_field_has_leading_index(
            storage,
            db,
            spec.from,
            spec.connect_to,
        )?;
        Ok(Searches {
            storage,
            db,
            vars,
            collation,
            spec,
            large,
            pool: None,
            leading,
            cache: HashMap::new(),
            cached: 0,
        })
    }

    pub(crate) fn as_field(&self) -> &str {
        self.spec.as_field
    }

    fn start(&self, doc: &Document) -> R<Option<Bson>> {
        secantus_core::expressions::evaluate_field(doc, self.spec.start_with, self.vars)
            .map(|v| match v {
                Field::Value(v) => Some(v),
                Field::Missing => None,
            })
            .map_err(|f| running_error(crate::ts_store::match_error(f)))
    }

    /// The query of the first depth, refused where the server has no index
    /// for it and may not scan.
    pub(crate) fn check_scan(&self, doc: &Document) -> R<()> {
        let values = match self.start(doc)? {
            Some(Bson::Array(values)) => values,
            Some(value) => vec![value],
            None => vec![Bson::Null],
        };
        crate::notablescan::check_foreign(
            self.storage,
            self.db,
            &crate::notablescan::Read {
                coll: self.spec.from,
                filter: &self.spec.filter(values),
                sort: None,
                hint: None,
                collation: None,
                shown: Default::default(),
            },
        )
    }

    /// The search `doc` starts.
    pub(crate) fn search(&mut self, doc: &Document) -> R<Found> {
        let _comparing = secantus_core::collation::activate(self.collation);
        let budget = memlimit::budgets().graph;
        let mut walk = Walk {
            seen: HashSet::new(),
            found: Found::default(),
            next: Frontier::default(),
            depth: 0,
        };
        // A value that is not there is asked for and matches none.
        let mut missing = false;
        match self.start(doc)? {
            Some(Bson::Array(values)) => values.iter().try_for_each(|v| walk.next.add(v))?,
            Some(value) => walk.next.add(&value)?,
            None => missing = true,
        }
        while (missing || !walk.next.values.is_empty())
            && self.spec.max_depth.is_none_or(|most| walk.depth <= most)
        {
            secantus_core::deadline::check_now()?;
            let frontier = std::mem::take(&mut walk.next);
            let mut asked = HashMap::new();
            for (key, value) in frontier.values {
                match self.cache.get(&key) {
                    Some(docs) => {
                        for doc in docs.clone() {
                            self.visit(&doc, &mut walk)?;
                        }
                    }
                    None => {
                        asked.insert(key, value);
                    }
                }
            }
            if missing || !asked.is_empty() {
                // mongod counts an access of `from` for each query.
                drop(crate::topstats::read(self.db, self.spec.from));
                self.note_search(&asked);
                self.ask(&asked, &mut walk)?;
            }
            missing = false;
            walk.depth += 1;
            let used = walk.found.size + walk.next.size;
            if used > budget {
                if memlimit::disk_allowed() {
                    memlimit::note_graph_over();
                    continue;
                }
                return Err(budget_error(Fallback::mongo(
                    292,
                    "Exceeded memory limit and can't spill to disk. Set allowDiskUse: true to \
                     allow spilling",
                )));
            }
        }
        Ok(walk.found)
    }

    /// `restrict` is one clause of each search's `$and`, and a constant
    /// expression of it that fails does so before the first.
    fn check_restriction(&self) -> R<()> {
        let Some(restrict) = self.spec.restrict else {
            return Ok(());
        };
        let clause = doc! { "$and": [restrict.clone()] };
        let fault =
            secantus_core::expr_rewrite::constant_expr_error_in_filter_with(&clause, self.vars);
        let Some((code, msg)) = fault else {
            return Ok(());
        };
        let msg = crate::aggregate::wrap_pipeline_error(msg, true, None);
        Err(running_error(CommandError::new(
            code,
            crate::util::error_code_name(code),
            msg,
        )))
    }

    /// The query mongod makes for the values `asked` for. A search for no
    /// value is one that no document can match, and reads none.
    fn query(&self, asked: &HashMap<GKey, Bson>) -> Document {
        let field = self.spec.connect_to;
        let values: Vec<Bson> = asked.values().cloned().collect();
        // A regular expression matches strings (measured 8.2.11, 2027-01-01).
        let as_listed = (values.iter()).any(|v| matches!(v, Bson::RegularExpression(_)));
        let wanted = match values.is_empty() || as_listed {
            true => doc! { field: { "$in": values } },
            false => crate::aggregate::equal_to_any(field, values),
        };
        match self.spec.restrict {
            Some(restrict) => doc! { "$and": [wanted, restrict.clone()] },
            None => wanted,
        }
    }

    /// Count the indexes the query for `asked` reads (one use for each
    /// search, measured 8.2.11, 2027-01-01) and what it finds in the plan
    /// cache.
    fn note_search(&self, asked: &HashMap<GKey, Bson>) {
        let (from, filter) = (self.spec.from, self.query(asked));
        crate::explain::plan_cache::note_search(self.storage, self.db, from, &filter);
        if crate::foreign_reads::is_modelled() {
            return;
        }
        crate::aggregate::count_foreign_query(
            self.storage,
            self.db,
            from,
            &filter,
            None,
            self.vars,
            self.collation,
            crate::explain::order::Uses::Joined,
        );
    }

    /// Query for the documents that have one of the values `asked` for.
    fn ask(&mut self, asked: &HashMap<GKey, Bson>, walk: &mut Walk) -> R<()> {
        if asked.is_empty() {
            return Ok(());
        }
        let values = || asked.values().cloned().collect::<Vec<Bson>>();
        if self.large {
            let mut found = crate::pipe::Nested::open(
                self.storage,
                (self.db, self.spec.from),
                &self.spec.filter(values()),
                &[],
                self.vars,
                self.collation,
            )?
            .counting(true);
            while let Some(docs) = found.next(self.storage)? {
                for doc in docs {
                    self.take(Rc::new(doc), asked, walk)?;
                }
            }
            return Ok(());
        }
        // Those its plan reads through an index, in the plan's order.
        let query = self.query(asked);
        let stages = [Bson::Document(doc! { "$match": query.clone() })];
        let read = crate::foreign_reads::read(
            self.storage,
            self.db,
            self.spec.from,
            &stages,
            self.vars,
            self.collation,
            false,
        )
        .map_err(running_error)?;
        if let Some(restrict) = self.spec.restrict.filter(|_| !self.leading) {
            if read.rows.as_ref().is_none_or(Vec::is_empty) {
                let (db, from) = (self.db, self.spec.from);
                crate::foreign_reads::ruled_out(self.storage, db, from, &query, restrict);
            }
        }
        if let Some(rows) = read.rows {
            for doc in rows {
                // A null is not joined with a field that is not there.
                if secantus_core::has_path(&doc, self.spec.connect_to) {
                    self.take(Rc::new(doc), asked, walk)?;
                }
            }
            return Ok(());
        }
        let (held, index) = match &self.pool {
            Some(pool) => pool.clone(),
            None => {
                let (db, from) = (self.db, self.spec.from);
                let held = crate::aggregate::pool_of(self.storage, db, from, None)?;
                let to = self.spec.connect_to;
                let index = JoinIndex::of((db, from), &held, to, usize::MAX, self.collation);
                self.pool.insert((held, index)).clone()
            }
        };
        let filter = self.spec.filter(values());
        let in_sets = secantus_core::query::InSets::prepare(&filter);
        let _in_sets = secantus_core::query::InSetsGuard::install(&in_sets);
        let matches = |doc: &Document, filter: &Document| {
            secantus_core::query::matches(doc, filter, self.vars, self.collation)
                .map_err(|f| running_error(crate::ts_store::match_error(f)))
        };
        // Those at the places of an index have the value: the others are
        // compared.
        let places = index.as_ref().and_then(|index| index.all(asked.values()));
        let mut found = Vec::new();
        match places {
            Some((sure, others)) => {
                let nothing = Document::new();
                let restrict = self.spec.restrict.unwrap_or(&nothing);
                for at in sure {
                    // A missing value is among the nulls.
                    let doc = &held[at as usize];
                    if secantus_core::has_path(doc, self.spec.connect_to) && matches(doc, restrict)?
                    {
                        found.push(at);
                    }
                }
                for &at in others {
                    if matches(&held[at as usize], &filter)? {
                        found.push(at);
                    }
                }
                found.sort_unstable();
                found.dedup();
            }
            None => {
                for (at, doc) in (0u32..).zip(held.iter()) {
                    if matches(doc, &filter)? {
                        found.push(at);
                    }
                }
            }
        }
        for at in found {
            self.take(Rc::new(held[at as usize].clone()), asked, walk)?;
        }
        Ok(())
    }

    /// A document a query found: one of the answer, and of the cache under
    /// each value of it that was `asked` for.
    fn take(&mut self, doc: Rc<Document>, asked: &HashMap<GKey, Bson>, walk: &mut Walk) -> R<()> {
        self.visit(&doc, walk)?;
        let size = memlimit::document_size(&doc);
        // mongod's cache gives way to the search's own documents; it only
        // saves queries, so past a small part of the budget it takes no more.
        if self.cached + size > memlimit::budgets().graph / 4 {
            // One that has some of a value's documents would answer for all.
            if self.cached > 0 {
                self.cache.clear();
                self.cached = 0;
            }
            return Ok(());
        }
        let mut under = HashSet::new();
        for value in all_values_at_path(&doc, self.spec.connect_to) {
            let key = gkey(value).map_err(unkeyed)?;
            if asked.contains_key(&key) && under.insert(key.clone()) {
                self.cache.entry(key).or_default().push(doc.clone());
            }
        }
        if !under.is_empty() {
            self.cached += size;
        }
        Ok(())
    }

    fn visit(&self, doc: &Document, walk: &mut Walk) -> R<()> {
        let Some(id) = doc.get("_id") else {
            return Err(budget_error(Fallback::mongo(
                40271,
                format!(
                    "Documents in the '{}.{}' namespace must contain an _id for de-duplication \
                     in $graphLookup",
                    self.db, self.spec.from
                ),
            )));
        };
        let id = {
            let _bytes = secantus_core::collation::activate(None);
            gkey(id).map_err(unkeyed)?
        };
        if !walk.seen.insert(id) {
            return Ok(());
        }
        secantus_core::deadline::check_memory()?;
        for value in all_values_at_path(doc, self.spec.connect_from) {
            walk.next.add(value)?;
        }
        let mut doc = doc.clone();
        if let Some(field) = self.spec.depth_field {
            set_field_path(&mut doc, field, Bson::Int64(walk.depth));
        }
        walk.found.push(doc)
    }
}

/// The stage over `docs`.
pub(crate) fn apply(
    spec: Option<&Bson>,
    docs: Vec<Document>,
    db: &str,
    vars: &Vars,
    storage: &dyn Storage,
    collation: Option<&Collation>,
) -> R<Vec<Document>> {
    let Some(first) = docs.first() else {
        return Ok(docs);
    };
    let mut searches = Searches::of(spec, db, vars, storage, collation)?;
    searches.check_scan(first)?;
    searches.check_restriction()?;
    let most = memlimit::budgets().graph_document;
    let mut out = Vec::with_capacity(docs.len());
    for mut doc in docs {
        let mut found = searches.search(&doc)?;
        // Where an `$unwind` can take them apart, they are not put together.
        let held = found.size + found.len() * 256;
        memlimit::made(held).map_err(budget_error)?;
        if found.size > most {
            return Err(budget_error(Fallback::mongo(
                8442700,
                format!(
                    "Total size of the output document exceeds {most} bytes. Consider using \
                     $unwind to split the output."
                ),
            )));
        }
        crate::aggregate::add_joined(held);
        let mut all = Vec::with_capacity(found.len());
        while found.given < found.len() {
            all.extend(found.next()?.into_iter().map(Bson::Document));
        }
        set_field_path(&mut doc, searches.as_field(), Bson::Array(all));
        out.push(doc);
    }
    Ok(out)
}

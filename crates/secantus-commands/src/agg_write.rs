//! `$out` and `$merge`: the pipeline's documents written as they come, in
//! mongod's batches.

use bson::{doc, Bson, Document};

use secantus_core::collation::Collation;
use secantus_core::deadline::MaxTimeMsExpired;
use secantus_core::vars::Vars;

use crate::aggregate::{
    bad_value, enforce_validator, insert_or_fail, is_internal_db, merge_fail_rounds, merge_spec,
    merge_validate_on, out_target, stage_name, target_validator, wrap_pipeline_error,
    write_error_of, MergeSpec, WhenMatched, MERGE_BATCH,
};
use crate::argtypes;
use crate::storage::Storage;
use crate::util::{command_error, encode_docs, ReplyOk};
use crate::CommandError;

/// What the documents of one write come to at most
/// (`DocumentSourceWriter`, measured 8.2.11, 2026-12-29: 2766 of 6065 bytes).
const BATCH_BYTES: usize = 16 << 20;

/// The last stage of a pipeline, which writes.
pub(crate) enum Writer<'a> {
    Out(Box<Out<'a>>),
    Merge(Box<Merge<'a>>),
}

/// Where a pipeline that writes runs.
#[derive(Clone, Copy)]
pub(crate) struct Place<'a> {
    pub db: &'a str,
    pub coll: Option<&'a str>,
    pub vars: &'a Vars,
    pub storage: &'a dyn Storage,
    pub collation: Option<&'a Collation>,
    /// `bypassDocumentValidation`
    pub bypass: bool,
}

impl<'a> Writer<'a> {
    /// The writer `stage` is, its target ready; `None` when it writes
    /// nothing. mongod prepares the target before it asks the pipeline for a
    /// document (measured 8.2.11, 2026-12-29: a capped target is refused
    /// ahead of an expression that fails).
    pub(crate) fn of(stage: &Bson, place: Place<'a>) -> Result<Option<Writer<'a>>, CommandError> {
        let spec = stage.as_document().and_then(|d| d.values().next());
        writing(place.storage, || {
            Ok(Some(match stage_name(stage) {
                "$out" => Writer::Out(Box::new(Out::begin(spec, place)?)),
                "$merge" => Writer::Merge(Box::new(Merge::begin(spec, place)?)),
                _ => return Ok(None),
            }))
        })
    }

    fn storage(&self) -> &'a dyn Storage {
        match self {
            Writer::Out(out) => out.storage,
            Writer::Merge(merge) => merge.storage,
        }
    }

    pub(crate) fn add(&mut self, docs: Vec<Document>) -> Result<(), CommandError> {
        writing(self.storage(), || {
            for doc in docs {
                match self {
                    Writer::Out(out) => out.add(doc)?,
                    Writer::Merge(merge) => merge.add(doc).map_err(interrupted_in_write)?,
                }
            }
            Ok(())
        })
    }

    /// Every document was given.
    pub(crate) fn finish(self) -> Result<(), CommandError> {
        writing(self.storage(), || match self {
            Writer::Out(mut out) => out.finish(),
            Writer::Merge(mut merge) => merge.flush().map_err(interrupted_in_write),
        })
    }
}

/// Run `f`, a part of the stage's writing. The pipeline ahead of it may read
/// at a timestamp (`readConcern: "majority"`); what it writes is written now.
fn writing<T>(
    storage: &dyn Storage,
    f: impl FnOnce() -> Result<T, CommandError>,
) -> Result<T, CommandError> {
    let mut f = Some(f);
    let mut out = None;
    storage.outside_read_at(&mut || {
        if let Some(f) = f.take() {
            out = Some(f());
        }
    });
    out.unwrap_or_else(|| {
        Err(CommandError::new(
            1,
            "InternalError",
            "the write did not run",
        ))
    })
}

/// Interrupted in a write, it is the aggregate that was: the statement's own
/// wrapper is not reported.
fn interrupted_in_write(mut e: CommandError) -> CommandError {
    if e.code == MaxTimeMsExpired::CODE {
        e.errmsg = MaxTimeMsExpired::MESSAGE.to_string();
    }
    e
}

/// mongod's `$out` checks for interrupt between its steps, so one whose time
/// ran out in a write (it waited for the cache, say) leaves the target as it
/// was.
fn between_steps() -> Result<(), CommandError> {
    use MaxTimeMsExpired as E;
    secantus_core::deadline::poll_now()
        .map_err(|_| CommandError::new(E::CODE, E::CODE_NAME, E::MESSAGE))
}

/// `$out`: the replacement is built beside the target and swapped in, so a
/// document it refuses (a duplicate `_id`, a unique index the output breaks)
/// leaves the target as it was.
pub(crate) struct Out<'a> {
    storage: &'a dyn Storage,
    /// The namespace mongod names an error of the executor's under.
    ns: String,
    db: String,
    coll: String,
    tmp: String,
    time_series: bool,
    validator: Option<Document>,
    held: Vec<Document>,
    bytes: usize,
    /// The replacement is in its place, or gone.
    settled: bool,
}

impl Drop for Out<'_> {
    fn drop(&mut self) {
        if !self.settled {
            // One that cannot be dropped goes when the store is next opened.
            if let Err(e) = writing(self.storage, || self.discard()) {
                eprintln!("$out could not drop {}.{}: {}", self.db, self.tmp, e.errmsg);
            }
        }
    }
}

impl<'a> Out<'a> {
    fn begin(spec: Option<&Bson>, place: Place<'a>) -> Result<Self, CommandError> {
        let ns = format!("{}.{}", place.db, place.coll.unwrap_or(""));
        Self::target(spec, place, ns.clone()).map_err(|e| of_executor(e, &ns))
    }

    fn target(
        spec: Option<&Bson>,
        place: Place<'a>,
        ns_of_source: String,
    ) -> Result<Self, CommandError> {
        let storage = place.storage;
        let (out_db, out_coll) = out_target(spec, place.db)?;
        // `$out` replaces the target's DOCUMENTS. Its options and indexes stay:
        // mongod builds the replacement with both and swaps it in (measured
        // 8.2.11, 2026-10-11). Until then the target was dropped and created
        // bare, so a validator and every index on it were silently lost.
        let existed = storage
            .collection_exists(&out_db, &out_coll)
            .map_err(command_error)?;
        let mut options = if existed {
            storage
                .get_collection_options(&out_db, &out_coll)
                .map_err(command_error)?
        } else {
            Document::new()
        };
        options.remove("uuid");
        if options.get_bool("capped").unwrap_or(false) {
            return Err(CommandError::new(
                17152,
                "Location17152",
                format!("namespace '{out_db}.{out_coll}' is capped so it can't be used for $out"),
            ));
        }
        let indexes: Vec<Document> = if existed {
            storage
                .list_indexes(&out_db, &out_coll)
                .map_err(command_error)?
                .into_iter()
                .filter(|ix| ix.get_str("name") != Ok("_id_"))
                .collect()
        } else {
            Vec::new()
        };
        // `{db, coll, timeseries}` writes into a time-series collection: a new
        // one with that definition, or an existing one that has it.
        let ns = format!("{out_db}.{out_coll}");
        let wanted = match spec {
            Some(Bson::Document(d)) if d.contains_key("timeseries") => {
                crate::timeseries::definition(
                    &doc! { "timeseries": d.get("timeseries").cloned() },
                    &ns,
                )?
            }
            _ => None,
        };
        let mut default_index = None;
        if wanted.is_some() && existed && !options.contains_key("timeseries") {
            return Err(CommandError::new(
                7268700,
                "Location7268700",
                "Cannot create a time-series collection from a non time-series collection or view.",
            ));
        }
        if let Some(wanted) = wanted {
            match options.get_document("timeseries") {
                Ok(found) if found == &wanted => {}
                Ok(found) => {
                    return Err(CommandError::new(
                        7406103,
                        "Location7406103",
                        format!(
                            "Time-series options inputted must match the existing time-series \
                         collection. Received: {}Found: timeseries: {}",
                            // The definition as the stage gave it, then as stored.
                            argtypes::render_stage_value(
                                spec.and_then(Bson::as_document)
                                    .and_then(|d| d.get("timeseries"))
                                    .unwrap_or(&Bson::Null)
                            ),
                            argtypes::render_stage_value(&Bson::Document(found.clone())),
                        ),
                    ));
                }
                Err(_) => {
                    options.insert("timeseries", wanted);
                    default_index =
                        crate::timeseries::Fields::of(&options).and_then(|f| f.default_index());
                }
            }
        }
        let tmp = format!("tmp.agg_out.{}", bson::Uuid::new());
        let mut out = Out {
            storage,
            ns: ns_of_source,
            db: out_db,
            coll: out_coll,
            tmp,
            time_series: options.contains_key("timeseries"),
            validator: None,
            held: Vec::new(),
            bytes: 0,
            settled: false,
        };
        // Dropped as the store is next opened, if this process ends first.
        options.insert("temp", true);
        out.create(&options, &indexes, default_index)?;
        out.validator = target_validator(storage, &out.db, &out.tmp, place.bypass)?;
        Ok(out)
    }

    /// The replacement, empty, with the target's options and indexes.
    fn create(
        &mut self,
        options: &Document,
        indexes: &[Document],
        default_index: Option<(String, Document)>,
    ) -> Result<(), CommandError> {
        let (storage, db, tmp) = (self.storage, &self.db, &self.tmp);
        storage
            .create_collection_with_options(db, tmp, options)
            .map_err(command_error)?;
        between_steps()?;
        if self.time_series {
            crate::ts_store::create_buckets(storage, db, tmp)?;
        }
        for ix in indexes {
            let (Ok(name), Ok(key)) = (ix.get_str("name"), ix.get_document("key")) else {
                continue;
            };
            storage
                .create_index(db, tmp, name, key, ix)
                .map_err(command_error)?;
        }
        if let Some((name, key)) = default_index {
            let index = doc! { "key": key.clone(), "name": name.clone() };
            storage
                .create_index(db, tmp, &name, &key, &index)
                .map_err(command_error)?;
        }
        Ok(())
    }

    fn discard(&mut self) -> Result<(), CommandError> {
        self.settled = true;
        crate::ts_store::drop_buckets(self.storage, &self.db, &self.tmp)?;
        self.storage
            .drop_collection(&self.db, &self.tmp)
            .map_err(command_error)?;
        Ok(())
    }

    fn add(&mut self, doc: Document) -> Result<(), CommandError> {
        let size = secantus_core::memlimit::bson_len(&doc);
        if !self.held.is_empty()
            && (self.bytes + size > BATCH_BYTES || self.held.len() >= MERGE_BATCH)
        {
            self.flush()?;
        }
        self.bytes += size;
        self.held.push(doc);
        Ok(())
    }

    /// Write what is held, up to the first document that is refused.
    fn flush(&mut self) -> Result<(), CommandError> {
        self.bytes = 0;
        let docs = std::mem::take(&mut self.held);
        self.write(docs).map_err(|e| of_executor(e, &self.ns))
    }

    fn write(&self, mut docs: Vec<Document>) -> Result<(), CommandError> {
        if docs.is_empty() {
            return Ok(());
        }
        // What an insert refuses about a document, `$out` refuses too.
        let refused = docs.iter().enumerate().find_map(|(i, doc)| {
            if let Some((code, errmsg)) = crate::crud::insert_document_error(doc) {
                let name = crate::util::error_code_name(code);
                return Some((i, CommandError::new(code, name, errmsg)));
            }
            let validator = self.validator.as_ref()?;
            enforce_validator(validator, doc).err().map(|e| (i, e))
        });
        if let Some((i, _)) = &refused {
            docs.truncate(*i);
        }
        if !docs.is_empty() {
            if self.time_series {
                crate::ts_store::insert_or_fail(self.storage, &self.db, &self.tmp, docs)?;
            } else {
                insert_or_fail(self.storage, &self.db, &self.tmp, encode_docs(docs)?)?;
            }
        }
        match refused {
            Some((_, e)) => Err(e),
            None => Ok(()),
        }
    }

    /// Put the replacement in the target's place.
    fn finish(&mut self) -> Result<(), CommandError> {
        self.flush()?;
        self.swap().map_err(|e| of_executor(e, &self.ns))?;
        self.settled = true;
        Ok(())
    }

    fn swap(&self) -> Result<(), CommandError> {
        if self.time_series {
            self.storage
                .finish_time_series_create(&self.db, &self.tmp)
                .map_err(command_error)?;
        }
        between_steps()?;
        // A time-series target's buckets go with it.
        if self.time_series {
            crate::ts_store::drop_buckets(self.storage, &self.db, &self.coll)?;
            self.storage
                .rename_collection(
                    &self.db,
                    &crate::ts_store::buckets_ns(&self.tmp),
                    &self.db,
                    &crate::ts_store::buckets_ns(&self.coll),
                    true,
                )
                .map_err(command_error)?;
        }
        // mongod reads its target and counts its insert into it before it puts
        // the new collection in the target's place (8.2.11), which ends the
        // record of one that was there.
        let replaces = self
            .storage
            .collection_exists(&self.db, &self.coll)
            .map_err(command_error)?;
        drop(crate::topstats::read(&self.db, &self.coll));
        drop(crate::topstats::access(
            &self.db,
            &self.coll,
            ("insert", Some("readLock")),
        ));
        let (renamed, why) = self
            .storage
            .rename_collection(&self.db, &self.tmp, &self.db, &self.coll, true)
            .map_err(command_error)?;
        if !renamed {
            return Err(CommandError::new(
                8,
                "UnknownError",
                format!(
                    "$out could not replace {}.{}: {}",
                    self.db,
                    self.coll,
                    why.unwrap_or_default()
                ),
            ));
        }
        if replaces {
            crate::topstats::dropped(&self.db, &self.coll);
        }
        Ok(())
    }
}

/// `e` as mongod reports it: an error of the `$out`'s own, met as the
/// pipeline of `ns` runs, is the executor's.
fn of_executor(mut e: CommandError, ns: &str) -> CommandError {
    if matches!(
        e.code,
        15 | 121 | 166 | 7406103 | 7268700 | 11000 | 17152 | 20 | 52 | 53
    ) && !e.errmsg.starts_with("Collection names cannot start")
        // A measurement with no time field is the executor's error on
        // mongod 8.2.11 (RM-718).
        || (e.code == 2 && e.errmsg.starts_with("time-series insert failed"))
    {
        e.errmsg = wrap_pipeline_error(e.errmsg, false, Some(ns));
    }
    e
}

/// `$merge` — write the pipeline's documents into the target collection.
///
/// mongod writes them with the commands a client would use, and this does
/// the same, so the stage stores what those commands store (measured 8.2.11,
/// 2026-10-13). For a document and the `on` fields' values `q`:
///
/// | `whenMatched`  | the write                                         |
/// | -------------- | ------------------------------------------------- |
/// | `merge`        | `update {q, u: {$set: doc}}`                      |
/// | `replace`      | `update {q, u: doc}`                              |
/// | `keepExisting` | `update {q, u: {$setOnInsert: doc}, upsert: true}` |
/// | a pipeline     | `update {q, u: pipeline, c: {new: doc}}`          |
/// | `fail`         | `insert doc`                                      |
///
/// `whenNotMatched: "insert"` makes the update an upsert. So `merge` sets
/// each top-level field WHOLE (a sub-document is replaced, not merged into),
/// a field name with a dot in it is a path, and new fields land in the
/// order `$set` gives them. This used to merge sub-documents field by field
/// and stored a different document.
///
/// The writes of a batch are all attempted and the first failure is what the
/// stage reports, as an unordered batch: the documents after a refused one
/// are still written. It used to check every document against the target's
/// validator first and write none, and to stop at the first refused write.
pub(crate) struct Merge<'a> {
    storage: &'a dyn Storage,
    vars: &'a Vars,
    bypass: bool,
    source_ns: String,
    merge: MergeSpec,
    /// Each document with the values of its `on` fields.
    held: Vec<(Document, Document)>,
    bytes: usize,
}

impl<'a> Merge<'a> {
    fn begin(spec: Option<&Bson>, place: Place<'a>) -> Result<Self, CommandError> {
        let Place {
            db,
            coll,
            vars,
            storage,
            collation,
            bypass,
        } = place;
        let merge = merge_spec(spec, db)?;
        // mongod checks the target's namespace as it parses the stage, so these
        // refuse a pipeline that produces no document (measured 8.2.11).
        if merge.coll.starts_with("system.") {
            return Err(CommandError::new(
                31319,
                "Location31319",
                format!("Cannot $merge to special collection: {}", merge.coll),
            ));
        }
        if is_internal_db(&merge.db) {
            return Err(CommandError::new(
                31320,
                "Location31320",
                format!("Cannot $merge to internal database: {}", merge.db),
            ));
        }
        // A `let` that names a variable nobody defined.
        if let Some(bindings) = &merge.let_vars {
            let bound: Vec<String> = vars.keys().cloned().collect();
            for expr in bindings.values() {
                if let Some((code, errmsg)) = argtypes::expression_problem(expr, &bound) {
                    return Err(CommandError::new(
                        code,
                        crate::util::error_code_name(code),
                        errmsg,
                    ));
                }
            }
        }
        let source_ns = format!("{db}.{}", coll.unwrap_or(""));
        // `$merge` writes to a collection, and mongod presents a time-series
        // collection as a view.
        if storage
            .get_collection_options(&merge.db, &merge.coll)
            .is_ok_and(|o| o.contains_key("timeseries"))
        {
            let e = crate::timeseries::is_a_view(&format!("{}.{}", merge.db, merge.coll));
            return Err(during(e, &source_ns));
        }
        // mongod requires a unique index covering a non-`_id` `on` so the match is
        // guaranteed to hit at most one target doc.
        merge_validate_on(storage, &merge.db, &merge.coll, &merge.on, collation)?;
        if merge.coll.starts_with('.') {
            return Err(CommandError::new(
                73,
                "InvalidNamespace",
                format!("Collection names cannot start with '.': {}", merge.coll),
            ));
        }
        Ok(Merge {
            storage,
            vars,
            bypass,
            source_ns,
            merge,
            held: Vec::new(),
            bytes: 0,
        })
    }

    fn during(&self, e: CommandError) -> CommandError {
        during(e, &self.source_ns)
    }

    fn add(&mut self, mut doc: Document) -> Result<(), CommandError> {
        let merge = &self.merge;
        if merge.on.iter().any(|f| f == "_id") && !doc.contains_key("_id") {
            let mut with_id = doc! { "_id": secantus_core::oid::new() };
            with_id.extend(doc);
            doc = with_id;
        }
        let mut q = Document::new();
        for field in &merge.on {
            let value = match secantus_core::get_path(&doc, field) {
                Some(Bson::Array(_)) => {
                    return Err(self.during(CommandError::new(
                        51185,
                        "Location51185",
                        format!("$merge write error: 'on' field '{field}' is an array"),
                    )))
                }
                Some(v) => v.clone(),
                None => Bson::Null,
            };
            q.insert(field.clone(), value);
        }
        // What the write command holds of it (measured 8.2.11, 2026-12-29).
        let held = match &merge.matched {
            WhenMatched::Pipeline(stages) => {
                let stages = stages.iter().filter_map(Bson::as_document);
                stages.map(secantus_core::memlimit::bson_len).sum::<usize>() + 23
            }
            WhenMatched::Mode(mode) => match mode.as_str() {
                "merge" => 11,
                "keepExisting" => 19,
                _ => 0,
            },
        };
        let size = secantus_core::memlimit::bson_len(&doc) + held;
        if !self.held.is_empty()
            && (self.bytes + size > BATCH_BYTES || self.held.len() >= MERGE_BATCH)
        {
            self.flush()?;
        }
        self.bytes += size;
        self.held.push((q, doc));
        Ok(())
    }

    /// Write what is held, as one batch.
    fn flush(&mut self) -> Result<(), CommandError> {
        self.bytes = 0;
        let writes = std::mem::take(&mut self.held);
        if writes.is_empty() {
            return Ok(());
        }
        let (merge, storage) = (&self.merge, self.storage);
        // The names a write refuses are refused when the first document is
        // written, so a pipeline that produces none says nothing about them.
        if merge.coll.contains('$') {
            return Err(self.during(CommandError::new(
                73,
                "InvalidNamespace",
                format!("Invalid collection name: {}", merge.coll),
            )));
        }
        if let Some(e) = crate::admin::invalid_write_namespace(&merge.db, &merge.coll) {
            return Err(self.during(e));
        }

        // Writing into a target that is not there creates it: two write rounds
        // more on mongod 8.2.11, as an insert that creates its collection takes.
        if !storage
            .collection_exists(&merge.db, &merge.coll)
            .unwrap_or(true)
        {
            drop(crate::lock_manager::write_rounds(&merge.db, &merge.coll, 2));
        }
        let upsert = merge.not_matched == "insert";
        let mut first: Option<CommandError> = None;
        let note = |e: CommandError, first: &mut Option<CommandError>| {
            if first.is_none() {
                *first = Some(e);
            }
        };
        if matches!(&merge.matched, WhenMatched::Mode(m) if m == "fail") {
            let validator = target_validator(storage, &merge.db, &merge.coll, self.bypass)?;
            // Plain inserts, unordered: what is already there is the failure.
            for chunk in writes.chunks(MERGE_BATCH) {
                let mut encoded = Vec::with_capacity(chunk.len());
                for (_, doc) in chunk {
                    if let Some((code, errmsg)) = crate::crud::insert_document_error(doc) {
                        note(
                            CommandError::new(code, crate::util::error_code_name(code), errmsg),
                            &mut first,
                        );
                        continue;
                    }
                    if let Some(Err(e)) = validator.as_ref().map(|v| enforce_validator(v, doc)) {
                        note(e, &mut first);
                        continue;
                    }
                    encoded.extend(encode_docs(vec![doc.clone()])?);
                }
                if encoded.is_empty() {
                    continue;
                }
                let batch = encoded.len();
                let round = crate::lock_manager::write_rounds(&merge.db, &merge.coll, 1);
                let _access =
                    crate::topstats::access(&merge.db, &merge.coll, crate::topstats::INSERT);
                let (_, errors) = storage
                    .insert(&merge.db, &merge.coll, encoded, false)
                    .map_err(command_error)?;
                drop(round);
                let failed: Vec<usize> = errors
                    .iter()
                    .filter_map(|e| usize::try_from(crate::util::as_i64_field(e, "index")).ok())
                    .collect();
                drop(crate::lock_manager::write_rounds(
                    &merge.db,
                    &merge.coll,
                    merge_fail_rounds(batch, &failed).saturating_sub(1),
                ));
                if let Some(error) = errors.into_iter().next() {
                    let mut e = write_error_of(&error);
                    if e.code == 11000 {
                        e.errmsg = format!(
                        "$merge with whenMatched: fail found an existing document with the same \
                         values for the 'on' fields :: caused by :: {}",
                        e.errmsg
                    );
                    }
                    note(e, &mut first);
                }
                if first.is_some() {
                    break;
                }
            }
            return match first {
                Some(e) => Err(self.during(e)),
                None => Ok(()),
            };
        }

        // The variables a `whenMatched` pipeline sees beside `$$new`: the
        // command's own, and the stage's `let`, read from each source document.
        let statement = |q: &Document, doc: &Document| -> Result<Document, CommandError> {
            let mut st = doc! { "q": q.clone() };
            match &merge.matched {
                WhenMatched::Pipeline(pipeline) => {
                    let mut constants = self.vars.clone();
                    if let Some(bindings) = &merge.let_vars {
                        for (name, expr) in bindings {
                            let value =
                                secantus_core::expressions::evaluate_field(doc, expr, self.vars)
                                    .map_err(|_| {
                                        bad_value("$merge could not evaluate a 'let' variable")
                                    })?;
                            constants.insert(name.clone(), value);
                        }
                    }
                    constants.insert("new", doc.clone());
                    st.insert("u", pipeline.clone());
                    // The update's `c` is a document, which has no MISSING: a
                    // variable bound to it is left out, and reads as undefined
                    // there, as mongod's does (probed 8.2.11).
                    st.insert("c", constants.values());
                    st.insert("upsert", upsert);
                    st.insert("upsertSupplied", upsert);
                }
                WhenMatched::Mode(mode) => match mode.as_str() {
                    "replace" => {
                        st.insert("u", doc.clone());
                        st.insert("upsert", upsert);
                    }
                    "keepExisting" => {
                        st.insert("u", doc! { "$setOnInsert": doc.clone() });
                        st.insert("upsert", true);
                    }
                    _ => {
                        st.insert("u", doc! { "$set": doc.clone() });
                        st.insert("upsert", upsert);
                    }
                },
            }
            st.insert("multi", false);
            Ok(st)
        };
        // `whenNotMatched: "fail"` needs each statement's own count, so those go
        // one to a command.
        let per_command = if merge.not_matched == "fail" {
            1
        } else {
            MERGE_BATCH
        };
        for chunk in writes.chunks(per_command) {
            let mut statements: Vec<Bson> = Vec::with_capacity(chunk.len());
            for (q, doc) in chunk {
                statements.push(Bson::Document(statement(q, doc)?));
            }
            let mut command = doc! {
                "update": merge.coll.clone(),
                "updates": statements,
                "ordered": false,
            };
            if self.bypass {
                command.insert("bypassDocumentValidation", true);
            }
            // A write round per document, as mongod takes them.
            let _rounds = crate::lock_manager::write_rounds(&merge.db, &merge.coll, chunk.len());
            // Counted when the `$merge` was parsed.
            let written = crate::operator_counters::quietly(|| {
                crate::crud::update_in(&command, &merge.db, storage, false, false, None, Err(false))
            });
            let reply = match written {
                Ok(reply) => reply,
                Err(e) => return Err(self.during(e)),
            };
            if reply.ok_number().unwrap_or(0.0) != 1.0 {
                return Err(self.during(write_error_of(&reply)));
            }
            if let Some(error) = reply
                .get_array("writeErrors")
                .ok()
                .and_then(|errors| errors.first())
                .and_then(Bson::as_document)
            {
                let mut e = write_error_of(error);
                let prefix = match e.code {
                    11000 => "$merge failed due to a DuplicateKey error :: caused by :: ",
                    66 => {
                        "$merge failed to update the matching document, did you attempt to modify \
                     the _id or the shard key? :: caused by :: "
                    }
                    _ => "",
                };
                e.errmsg = format!("{prefix}{}", e.errmsg);
                note(e, &mut first);
            } else if merge.not_matched == "fail" && crate::util::as_i64_field(&reply, "n") == 0 {
                note(
                CommandError::new(
                    13113,
                    "MergeStageNoMatchingDocument",
                    "$merge could not find a matching document in the target collection for at \
                     least one document in the source collection",
                ),
                &mut first,
            );
            }
            if first.is_some() && per_command > 1 {
                break;
            }
        }
        match first {
            Some(e) => Err(self.during(e)),
            None => Ok(()),
        }
    }
}

/// A write's error, met as the pipeline of `ns` runs.
fn during(mut e: CommandError, ns: &str) -> CommandError {
    e.errmsg = wrap_pipeline_error(e.errmsg, false, Some(ns));
    e
}

/// Drop the replacements an `$out` left behind when its process was killed,
/// as the store is opened (measured 8.2.11, 2026-12-29: mongod drops every
/// collection its catalog has as `temp`). How many there were.
pub fn drop_temporary(storage: &dyn Storage) -> Result<usize, CommandError> {
    let mut dropped = 0;
    for db in storage.list_databases().map_err(command_error)? {
        for coll in storage.list_collections(&db).map_err(command_error)? {
            let options = storage
                .get_collection_options(&db, &coll)
                .map_err(command_error)?;
            if options.get_bool("temp").unwrap_or(false) {
                crate::ts_store::drop_buckets(storage, &db, &coll)?;
                storage.drop_collection(&db, &coll).map_err(command_error)?;
                dropped += 1;
            }
        }
    }
    Ok(dropped)
}

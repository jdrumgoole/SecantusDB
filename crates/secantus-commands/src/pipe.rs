//! A pipeline over an input too large to hold, run as mongod runs its own:
//! each stage pulls a few documents at a time from the one ahead of it, and a
//! blocking one holds what its memory budget allows and spills the rest.
//!
//! A pipeline starts in the readers that hold its whole input
//! ([`crate::agg_stream`], [`crate::aggregate`]), which work out from it
//! every count mongod reports of the run, and comes here once it has read
//! [`LARGE`](crate::explain::stream::LARGE) bytes: the documents read so far, and the read that goes on.

use std::collections::{BTreeSet, VecDeque};
use std::ops::Range;

use bson::{Bson, Document};
use secantus_core::aggregate as engine;
use secantus_core::collation::Collation;
use secantus_core::docstore::Stored;
use secantus_core::fallback::Fallback;
use secantus_core::pulled::{Grouping, Groups, Row, Sort, Sorting};
use secantus_core::sorter::Sorted;
use secantus_core::vars::Vars;

use crate::cursors::{StreamCursor, StreamedBatch};
use crate::explain::stream::{projects_once, Projected, Stream};
use crate::storage::Storage;
use crate::CommandError;

type R<T> = Result<T, CommandError>;

/// How many bytes of documents pass from one stage to the next at a time.
const CHUNK: usize = 1 << 20;

/// What the documents a stage makes of one chunk may come to before it is
/// given fewer (an `$unwind`, a `$lookup`).
const MADE_AT_ONCE: usize = 4 << 20;

/// What a pipeline runs as, whichever batch asks.
pub(crate) struct Env {
    pub db: String,
    pub coll: String,
    /// The namespace its errors name.
    pub ns: String,
    pub vars: Vars,
    pub collation: Option<Collation>,
    pub command: Document,
    pub budgets: secantus_core::memlimit::Budgets,
}

/// The documents ahead of the pipeline's first stage, some at a time; `None`
/// once there are no more.
pub(crate) type Source<'a> = &'a mut dyn FnMut(&dyn Storage) -> R<Option<Vec<Vec<u8>>>>;

/// Documents on their way from one stage to the next.
enum Chunk {
    /// As they were read, or as a sort took them.
    Raw(Vec<Vec<u8>>),
    /// Each with its storage, when the stages that made them kept it.
    Docs(Vec<Document>, Option<Vec<Stored>>),
}

/// Some of the pipeline's stages, run together.
struct Op {
    /// Their places in [`Pipe::stages`].
    at: Range<usize>,
    /// The slot-based engine runs them.
    sbe: bool,
    /// The top-level fields the pipeline reads from here on of a document it
    /// takes; `None`: all.
    reads: Option<BTreeSet<String>>,
    kind: Kind,
}

enum Kind {
    /// Stages that take a document at a time and need no other.
    Each {
        /// How many documents of [`Self::Each::held`] the next run takes,
        /// when a stage makes several of one.
        take: Option<usize>,
        held: VecDeque<Document>,
        /// A sort after them counts the storage they leave.
        keep: bool,
    },
    /// A `$skip` or a `$limit`.
    Page {
        skip: usize,
        limit: Option<usize>,
    },
    Sort {
        leading: Option<(bool, bool)>,
        /// What runs below it in the query layer's plan.
        project: Option<Projected>,
        sorted: Option<Box<(Sort, Sorted)>>,
    },
    Group {
        groups: Option<Box<Groups>>,
        keep: bool,
    },
    Count {
        field: String,
        done: bool,
    },
    /// A `$unionWith`: the documents it is given, then those of its own
    /// pipeline.
    Union {
        opened: Option<Union>,
    },
    /// Stages that are given their whole input.
    Whole {
        leading: Option<(bool, bool)>,
        out: Option<VecDeque<Document>>,
    },
}

/// A pipeline that pulls.
pub(crate) struct Pipe {
    env: Env,
    stages: Vec<Bson>,
    ops: Vec<Op>,
    /// Encoded, and not yet in a batch.
    ready: VecDeque<Vec<u8>>,
    ended: bool,
}

fn name_of(stage: &Bson) -> &str {
    stage
        .as_document()
        .and_then(|d| d.keys().next())
        .map_or("", String::as_str)
}

fn spec_of(stage: &Bson) -> &Bson {
    stage
        .as_document()
        .and_then(|d| d.values().next())
        .unwrap_or(&Bson::Null)
}

/// Whether a stage's answer for a document needs no other document.
fn takes_each(stage: &Bson) -> bool {
    engine::is_per_document(stage)
        || matches!(
            name_of(stage),
            "$lookup"
                | "$graphLookup"
                | "$_secantusSortKey"
                | "$_secantusScore"
                | "$_secantusSetMetadata"
        )
        || name_of(stage) == engine::INHIBIT_OPTIMIZATION
}

/// Whether a stage can make several documents of one.
fn multiplies(stage: &Bson) -> bool {
    matches!(name_of(stage), "$unwind" | "$lookup" | "$graphLookup")
}

/// The pipeline with the stages mongod makes of others written out:
/// `$sortByCount` is a `$group` and a `$sort`, `$sample` a `$sort` by a
/// random key that keeps its first.
fn desugared(stages: &[Bson]) -> Vec<Bson> {
    let mut out = Vec::with_capacity(stages.len());
    for stage in stages {
        match (name_of(stage), spec_of(stage)) {
            ("$sortByCount", by) if !matches!(by, Bson::String(s) if !s.starts_with('$')) => {
                out.push(Bson::Document(
                    bson::doc! {"$group": {"_id": by.clone(), "count": {"$sum": 1}}},
                ));
                out.push(Bson::Document(bson::doc! {"$sort": {"count": -1}}));
            }
            ("$sample", Bson::Document(spec)) if spec.len() == 1 => {
                let size = spec.get("size").and_then(crate::aggregate::sample_size);
                let Some(size) = size.filter(|n| *n > 0) else {
                    out.push(stage.clone());
                    continue;
                };
                out.push(Bson::Document(
                    bson::doc! {"$sort": {"$rand": {"$meta": "randVal"}}},
                ));
                out.push(Bson::Document(bson::doc! {"$limit": size}));
            }
            _ => out.push(stage.clone()),
        }
    }
    out
}

impl Pipe {
    /// The pipeline of `stages`, their engine markers among them
    /// ([`secantus_core::sbe::mark`]). `leading`: what the query layer does
    /// for a leading `$sort` or window ([`engine::leading_sort`]).
    /// `project`: the projection that layer runs below a leading sort.
    pub(crate) fn new(
        env: Env,
        stages: &[Bson],
        leading: Option<(bool, bool)>,
        mut project: Option<Projected>,
    ) -> Pipe {
        let stages = desugared(stages);
        let mut ops: Vec<Op> = Vec::new();
        let mut sbe = false;
        let mut at = 0;
        while at < stages.len() {
            let stage = &stages[at];
            let name = name_of(stage);
            if name == secantus_core::sbe::ENGINE_STAGE {
                sbe = matches!(spec_of(stage), Bson::Boolean(true));
                at += 1;
                continue;
            }
            let run =
                |from: usize| from + stages[from..].iter().take_while(|s| takes_each(s)).count();
            let mut end = at + 1;
            let keep = |end: usize| {
                stages[end..]
                    .iter()
                    .find(|s| !matches!(name_of(s), "$skip" | "$limit"))
                    .is_some_and(|s| name_of(s) == "$sort")
            };
            let paging = |name: &str| {
                spec_of(stage)
                    .as_document()
                    .is_none()
                    .then(|| engine::paging_count(stage, name))
                    .flatten()
            };
            let kind = match name {
                _ if takes_each(stage) => {
                    end = run(at);
                    Kind::Each {
                        take: stages[at..end].iter().any(multiplies).then_some(1),
                        held: VecDeque::new(),
                        keep: keep(end),
                    }
                }
                "$sort" => Kind::Sort {
                    leading,
                    project: project.take(),
                    sorted: None,
                },
                "$group" => Kind::Group {
                    groups: None,
                    keep: !sbe && keep(end),
                },
                "$unionWith" => Kind::Union { opened: None },
                "$count" if spec_of(stage).as_str().is_some() => Kind::Count {
                    field: spec_of(stage).as_str().unwrap_or_default().to_string(),
                    done: false,
                },
                "$skip" if paging("$skip").is_some() => Kind::Page {
                    skip: paging("$skip").unwrap_or(0),
                    limit: None,
                },
                "$limit" if paging("$limit").is_some_and(|n| n > 0) => Kind::Page {
                    skip: 0,
                    limit: paging("$limit"),
                },
                _ => {
                    end = run(at + 1);
                    Kind::Whole { leading, out: None }
                }
            };
            ops.push(Op {
                at: at..end,
                sbe,
                reads: secantus_core::pipeline_prefix_fields(&stages[at..]),
                kind,
            });
            at = end;
        }
        Pipe {
            env,
            stages,
            ops,
            ready: VecDeque::new(),
            ended: false,
        }
    }

    /// Whether a `$sort` of it ran.
    pub(crate) fn sorted(&self) -> bool {
        self.ops.iter().any(|op| {
            matches!(
                &op.kind,
                Kind::Sort {
                    sorted: Some(_),
                    ..
                }
            )
        })
    }

    /// The next documents, for a pipeline inside a stage of another, which
    /// runs as that one does.
    fn next_nested(&mut self, storage: &dyn Storage, source: Source) -> R<Option<Chunk>> {
        let _engine = secantus_core::sbe::enter(false);
        Cx {
            env: &self.env,
            stages: &self.stages,
            storage,
            source,
        }
        .pull(&mut self.ops)
    }

    /// Up to `want` documents (0: as many as fit) within `max_bytes`, and
    /// whether the pipeline was asked past its last.
    pub(crate) fn next_batch(
        &mut self,
        storage: &dyn Storage,
        source: Source,
        want: usize,
        max_bytes: usize,
    ) -> R<(Vec<Vec<u8>>, bool)> {
        let _active = secantus_core::collation::activate(self.env.collation.as_ref());
        let _command = crate::aggregate::InCommand::enter(&self.env.ns);
        let _engine = secantus_core::sbe::enter(false);
        let _disk_use = secantus_core::memlimit::allow_disk_use(
            self.env.command.get_bool("allowDiskUse").unwrap_or(true),
        );
        let _budgets = secantus_core::memlimit::with_budgets(self.env.budgets);
        let _spill = secantus_core::spill_table::with_tables(storage.spill_tables());
        let _constant_vars = secantus_core::expr_rewrite::constant_vars(&self.env.vars);
        let _pools = self
            .stages
            .iter()
            .any(|s| name_of(s) == "$lookup")
            .then(crate::aggregate::keep_pools);
        // The run's calls and works are not modelled, only its answers and
        // its spills.
        secantus_core::deadline::yields_unmodelled();
        let (mut out, mut bytes) = (Vec::new(), 0);
        loop {
            while let Some(blob) = self.ready.pop_front() {
                if !out.is_empty() && bytes + blob.len() > max_bytes {
                    self.ready.push_front(blob);
                    return Ok((out, false));
                }
                bytes += blob.len();
                out.push(blob);
                if want > 0 && out.len() >= want {
                    return Ok((out, false));
                }
            }
            if self.ended {
                return Ok((out, true));
            }
            let mut cx = Cx {
                env: &self.env,
                stages: &self.stages,
                storage,
                source,
            };
            match cx.pull(&mut self.ops)? {
                None => self.ended = true,
                Some(Chunk::Raw(blobs)) => self.ready.extend(blobs),
                Some(Chunk::Docs(docs, _)) => {
                    for d in docs {
                        self.ready.push_back(cx.encoded(&d)?);
                    }
                }
            }
        }
    }
}

struct Cx<'a, 's> {
    env: &'a Env,
    stages: &'a [Bson],
    storage: &'a dyn Storage,
    source: Source<'s>,
}

impl Cx<'_, '_> {
    /// The next documents the last of `ops` makes; `None` once it has made
    /// its last.
    fn pull(&mut self, ops: &mut [Op]) -> R<Option<Chunk>> {
        secantus_core::deadline::check_now()?;
        let Some((op, ahead)) = ops.split_last_mut() else {
            return Ok((self.source)(self.storage)?.map(Chunk::Raw));
        };
        let _engine = secantus_core::sbe::enter(op.sbe);
        let at = op.at.clone();
        match &mut op.kind {
            Kind::Each { take, held, keep } => loop {
                let (docs, stores) = if held.is_empty() {
                    let Some(chunk) = self.pull(ahead)? else {
                        return Ok(None);
                    };
                    self.decoded(chunk, op.reads.as_ref())?
                } else {
                    (std::mem::take(held).into(), None)
                };
                let (docs, stores) = match take {
                    Some(n) if docs.len() > *n => {
                        let mut docs = VecDeque::from(docs);
                        *held = docs.split_off(*n);
                        (docs.into(), None)
                    }
                    _ => (docs, stores),
                };
                let ran = docs.len();
                let (docs, stores) = self.run(docs, stores, at.clone(), *keep)?;
                if let Some(n) = take {
                    let made: usize = docs.iter().map(secantus_core::memlimit::bson_len).sum();
                    let each = made / ran.max(1);
                    *n = (MADE_AT_ONCE / each.max(1)).clamp(1, ran.max(1) * 2);
                }
                if !docs.is_empty() {
                    return Ok(Some(Chunk::Docs(docs, stores)));
                }
            },
            Kind::Page { skip, limit } => loop {
                if *limit == Some(0) {
                    return Ok(None);
                }
                let Some(chunk) = self.pull(ahead)? else {
                    return Ok(None);
                };
                let page = |len: usize, skip: &mut usize, limit: &mut Option<usize>| {
                    let from = (*skip).min(len);
                    *skip -= from;
                    let to = limit.map_or(len, |l| len.min(from.saturating_add(l)));
                    if let Some(l) = limit {
                        *l -= to - from;
                    }
                    from..to
                };
                match chunk {
                    Chunk::Raw(mut blobs) => {
                        let part = page(blobs.len(), skip, limit);
                        blobs.truncate(part.end);
                        blobs.drain(..part.start);
                        if !blobs.is_empty() {
                            return Ok(Some(Chunk::Raw(blobs)));
                        }
                    }
                    Chunk::Docs(mut docs, mut stores) => {
                        let part = page(docs.len(), skip, limit);
                        docs.truncate(part.end);
                        docs.drain(..part.start);
                        if let Some(st) = stores.as_mut() {
                            st.truncate(part.end);
                            st.drain(..part.start);
                        }
                        if !docs.is_empty() {
                            return Ok(Some(Chunk::Docs(docs, stores)));
                        }
                    }
                }
            },
            Kind::Sort {
                leading,
                project,
                sorted,
            } => {
                if sorted.is_none() {
                    // Of the query's plan, or a stage of the pipeline's own.
                    let planned = leading.is_some();
                    let of_plan = |f| match planned {
                        true => secantus_core::sorter::plan_refused(f),
                        false => f,
                    };
                    let Some(sort) = Sort::of_stage(self.stages, at.start, *leading, op.sbe)
                        .map_err(|f| self.fault(of_plan(f)))?
                    else {
                        // An index gave the order.
                        return self.pull(ahead);
                    };
                    let cmp = |a: &[Bson], b: &[Bson]| sort.compare(a, b);
                    let mut sorting = Sorting::new(&sort, &cmp);
                    while let Some(chunk) = self.pull(ahead)? {
                        match (chunk, project.as_deref()) {
                            (Chunk::Raw(blobs), Some((spec, query))) if sort.takes_raw() => {
                                let whole = projects_once(spec);
                                for blob in blobs {
                                    let doc = crate::util::decode_doc(&blob)?;
                                    let held = secantus_core::projection::apply_projection(
                                        &doc,
                                        spec,
                                        query.as_ref(),
                                    )
                                    .and_then(|held| {
                                        sorting.add_projected(&doc, blob, &held, whole)
                                    });
                                    held.map_err(|f| self.fault(of_plan(f)))?;
                                }
                            }
                            (Chunk::Raw(blobs), _) if sort.takes_raw() => blobs
                                .into_iter()
                                .try_for_each(|b| sorting.add_raw(b))
                                .map_err(|f| self.fault(of_plan(f)))?,
                            (chunk, _) => {
                                let (docs, stores) = self.decoded(chunk, op.reads.as_ref())?;
                                sorting
                                    .add(docs, stores)
                                    .map_err(|f| self.fault(of_plan(f)))?;
                            }
                        }
                    }
                    let done = sorting.finish().map_err(|f| self.fault(of_plan(f)))?;
                    *sorted = Some(Box::new((sort, done)));
                }
                let Some(sorted) = sorted else {
                    return Ok(None);
                };
                let (sort, sorted) = sorted.as_mut();
                let (mut blobs, mut docs, mut bytes) = (Vec::new(), Vec::new(), 0);
                while bytes < CHUNK {
                    match sort.next(sorted).map_err(|f| self.fault(f))? {
                        None => break,
                        Some(Row::Raw(blob) | Row::Read(blob, _)) => {
                            bytes += blob.len();
                            blobs.push(blob);
                        }
                        Some(Row::Doc(doc)) => {
                            bytes += secantus_core::memlimit::bson_len(&doc);
                            docs.push(doc);
                        }
                    }
                }
                Ok(match (blobs.is_empty(), docs.is_empty()) {
                    (true, true) => None,
                    (false, _) => Some(Chunk::Raw(blobs)),
                    (true, false) => Some(Chunk::Docs(docs, None)),
                })
            }
            Kind::Group { groups, keep } => {
                let stage = &self.stages[at.start];
                if groups.is_none() {
                    let mut grouping = Grouping::large(spec_of(stage), &self.env.vars)
                        .map_err(|f| self.fault(f))?;
                    while let Some(chunk) = self.pull(ahead)? {
                        let (docs, stores) = self.decoded(chunk, op.reads.as_ref())?;
                        let mut stores = stores.map(Vec::into_iter);
                        for doc in docs {
                            let mut store = stores.as_mut().and_then(Iterator::next);
                            grouping.add(&doc, store.as_mut()).map_err(|f| {
                                self.named(f, || vec![doc.clone()], std::slice::from_ref(stage))
                            })?;
                        }
                    }
                    let done = grouping.finish().map_err(|f| self.fault(f))?;
                    *groups = Some(Box::new(done));
                }
                let Some(groups) = groups else {
                    return Ok(None);
                };
                let (mut docs, mut bytes) = (Vec::new(), 0);
                while bytes < CHUNK {
                    let Some(doc) = groups.next_group().map_err(|f| self.fault(f))? else {
                        break;
                    };
                    bytes += secantus_core::memlimit::bson_len(&doc);
                    docs.push(doc);
                }
                let stores =
                    keep.then(|| secantus_core::pulled::group_stores(spec_of(stage), &docs));
                Ok((!docs.is_empty()).then_some(Chunk::Docs(docs, stores)))
            }
            Kind::Count { field, done } => {
                if std::mem::replace(done, true) {
                    return Ok(None);
                }
                // The stage's own checks of its argument.
                self.run(Vec::new(), None, at, false)?;
                let mut n = 0i64;
                while let Some(chunk) = self.pull(ahead)? {
                    n += match chunk {
                        Chunk::Raw(blobs) => blobs.len(),
                        Chunk::Docs(docs, _) => docs.len(),
                    } as i64;
                }
                Ok((n > 0).then(|| {
                    let n = i32::try_from(n).map_or(Bson::Int64(n), Bson::Int32);
                    let mut doc = Document::new();
                    doc.insert(field.clone(), n);
                    Chunk::Docs(vec![doc], None)
                }))
            }
            Kind::Union { opened } => {
                if opened.is_none() {
                    if let Some(chunk) = self.pull(ahead)? {
                        return Ok(Some(chunk));
                    }
                }
                let env = self.env;
                let union = match opened {
                    Some(union) => union,
                    None => opened.insert(crate::aggregate::open_union(
                        Some(spec_of(&self.stages[at.start])),
                        &env.db,
                        &env.vars,
                        self.storage,
                        env.collation.as_ref(),
                    )?),
                };
                Ok(union
                    .next(self.storage)?
                    .map(|docs| Chunk::Docs(docs, None)))
            }
            Kind::Whole { leading, out } => {
                if out.is_none() {
                    let mut all = Vec::new();
                    let mut stores = Some(Vec::new());
                    while let Some(chunk) = self.pull(ahead)? {
                        let (docs, kept) = self.decoded(chunk, op.reads.as_ref())?;
                        all.extend(docs);
                        stores = stores.take().zip(kept).map(|(mut all, st)| {
                            all.extend(st);
                            all
                        });
                    }
                    let first = self.stages[..at.start]
                        .iter()
                        .all(|s| matches!(name_of(s), "$match" | secantus_core::sbe::ENGINE_STAGE));
                    let _leading = leading
                        .filter(|_| first)
                        .map(|(blocking, sbe)| engine::leading_sort(blocking, sbe));
                    let (docs, _) = self.run(all, stores, at, false)?;
                    *out = Some(docs.into());
                }
                let out = out.get_or_insert_default();
                let (mut docs, mut bytes) = (Vec::new(), 0);
                while bytes < CHUNK {
                    let Some(doc) = out.pop_front() else { break };
                    bytes += secantus_core::memlimit::bson_len(&doc);
                    docs.push(doc);
                }
                Ok((!docs.is_empty()).then_some(Chunk::Docs(docs, None)))
            }
        }
    }

    /// The documents of `chunk`, with only the fields in `reads` of each.
    fn decoded(
        &self,
        chunk: Chunk,
        reads: Option<&BTreeSet<String>>,
    ) -> R<(Vec<Document>, Option<Vec<Stored>>)> {
        Ok(match chunk {
            Chunk::Raw(blobs) => {
                let docs = match reads {
                    Some(fields) => crate::util::decode_docs_minimal(blobs, fields)?,
                    None => crate::util::decode_docs(blobs)?,
                };
                (docs, None)
            }
            Chunk::Docs(docs, stores) => (docs, stores),
        })
    }

    /// Run the stages at `at` over `docs`. `keep`: with the storage they
    /// leave each document in.
    fn run(
        &self,
        docs: Vec<Document>,
        stores: Option<Vec<Stored>>,
        at: Range<usize>,
        keep: bool,
    ) -> R<(Vec<Document>, Option<Vec<Stored>>)> {
        let env = self.env;
        let _behind = engine::behind_stages(&self.stages[..at.start]);
        let _keep = keep.then(engine::keep_left_stores);
        engine::set_left_stores(None);
        engine::carry_stores(stores);
        let docs = crate::aggregate::run_segmented_ahead(
            docs,
            &self.stages[at.clone()],
            &self.stages[at.end..],
            &env.db,
            Some(&env.coll),
            &env.vars,
            self.storage,
            env.collation.as_ref(),
            &env.command,
            None,
        )?;
        let stores = engine::take_left_stores().filter(|st| keep && st.len() == docs.len());
        Ok((docs, stores))
    }

    fn fault(&self, fault: Fallback) -> CommandError {
        self.named(fault, Vec::new, &[])
    }

    /// An engine's `fault` as mongod words it, from the documents and the
    /// stages it came of where the engine did not name it.
    fn named(
        &self,
        fault: Fallback,
        docs: impl FnOnce() -> Vec<Document>,
        stages: &[Bson],
    ) -> CommandError {
        crate::aggregate::stage_fault(
            &fault,
            docs,
            stages,
            &self.env.vars,
            self.env.collation.as_ref(),
            Some(&self.env.ns),
        )
    }

    /// `doc` as the reply holds it, unless it is too large for one.
    fn encoded(&self, doc: &Document) -> R<Vec<u8>> {
        let blob = crate::util::encode_kept(doc)?;
        if blob.len() > crate::find::BSON_OBJ_MAX_INTERNAL_SIZE {
            return Err(crate::find::oversize(
                &format!(
                    "Executor error during aggregate command on namespace: {}",
                    self.env.ns
                ),
                blob.len(),
            ));
        }
        Ok(blob)
    }
}

/// Whether the documents of `from`, or of the collection a view of that name
/// reads, come to more than `most` bytes, and [`Nested`] can read them.
pub(crate) fn outgrows(storage: &dyn Storage, db: &str, from: &str, most: usize) -> R<bool> {
    if crate::explain::checking() {
        return Ok(false);
    }
    let (base, stages) = crate::aggregate::resolve_view(storage, db, from, Vec::new())?;
    if crate::ts_store::layout_of(storage, db, &base).is_some()
        || crate::text_pipeline::searches(&stages)
    {
        return Ok(false);
    }
    let sizes = storage
        .collection_sizes(db, &base)
        .map_err(crate::util::command_error)?;
    Ok(usize::try_from(sizes.data_size).is_ok_and(|n| n > most))
}

/// Where the `$sort` is that the plan of the read under `stages` runs: the
/// first stage but for `$match`es.
pub(crate) fn plan_sort_at(stages: &[Bson]) -> Option<usize> {
    let at = stages.iter().position(|s| name_of(s) != "$match")?;
    (name_of(&stages[at]) == "$sort").then_some(at)
}

/// A pipeline inside a stage of another, over a collection too large to hold.
pub(crate) struct Nested {
    pipe: Pipe,
    read: Reading,
    /// Its query's plan is a candidate on trial.
    pub(crate) trial: bool,
}

impl Nested {
    /// `stages` over the documents of `from` (a collection or a view) that
    /// match `filter`.
    pub(crate) fn open(
        storage: &dyn Storage,
        (db, from): (&str, &str),
        filter: &Document,
        stages: &[Bson],
        vars: &Vars,
        collation: Option<&Collation>,
    ) -> R<Nested> {
        let (base, mut all) = crate::aggregate::resolve_view(storage, db, from, Vec::new())?;
        let nothing = Document::new();
        let filter = if all.is_empty() || filter.is_empty() {
            filter
        } else {
            all.push(Bson::Document(bson::doc! { "$match": filter.clone() }));
            &nothing
        };
        all.extend_from_slice(stages);
        let ns = crate::aggregate::command_namespace(db);
        // A collation decides only what a filter matches.
        let comparing = collation.filter(|_| !filter.is_empty());
        let read_error = |e| crate::util::read_error_on_namespace(e, "aggregate", &ns);
        let env = |base: String| Env {
            db: db.to_string(),
            coll: base,
            ns: ns.clone(),
            vars: vars.clone(),
            collation: collation.cloned(),
            command: Document::new(),
            budgets: secantus_core::memlimit::budgets(),
        };
        let reading = |docs: Vec<Vec<u8>>, stream: Option<Box<Stream>>| Reading {
            docs: docs.into(),
            ended: stream.is_none(),
            stream,
            sbe: false,
            ns: ns.clone(),
            keys: 0,
            examined: 0,
        };
        let none = Vars::new();
        let front = Self::sorted_front(storage, (db, &base), &all, vars, collation);
        if let Some((counted, sort_at)) = front.map_err(read_error)? {
            all.drain(..sort_at);
            // What the sort takes in: the read's documents where they
            // outgrew what is held, or the held ones, not yet sorted.
            let (docs, blocking) = match counted.sort_input {
                Some(input) if counted.rest.is_none() => (input, true),
                _ => (counted.docs, counted.unsorted),
            };
            let env = env(base);
            return Ok(Nested {
                pipe: Pipe::new(env, &all, Some((blocking, false)), counted.project),
                read: reading(docs, counted.rest),
                trial: false,
            });
        }
        let counted = crate::explain::order::find_counted(
            storage,
            &crate::explain::order::Ask {
                db,
                coll: &base,
                filter,
                sort: None,
                hint: None,
                collation: comparing,
                vars: &none,
                limit: 0,
                asked: Default::default(),
            },
            None,
            false,
            true,
        )
        .map_err(read_error)?;
        let (docs, stream) = match counted {
            Some(counted) => (counted.docs, counted.rest),
            None => (
                storage
                    .find_collated(db, &base, filter, None, None, comparing, &none)
                    .map_err(read_error)?,
                None,
            ),
        };
        Ok(Nested {
            pipe: Pipe::new(env(base), &all, None, None),
            read: reading(docs, stream),
            trial: false,
        })
    }

    /// The read of a pipeline that begins with a `$sort`, behind any
    /// `$match`es: the sort is its plan's, over whole documents. With where
    /// the `$sort` is; `None` when there is none, or no stream runs its plan.
    fn sorted_front(
        storage: &dyn Storage,
        (db, base): (&str, &str),
        all: &[Bson],
        vars: &Vars,
        collation: Option<&Collation>,
    ) -> Result<Option<(crate::explain::order::Counted, usize)>, crate::storage::StorageError> {
        let Some(at) = plan_sort_at(all) else {
            return Ok(None);
        };
        let front = crate::explain::pipeline_canonical(base, all);
        let Some(sort) = front.sort.as_ref() else {
            return Ok(None);
        };
        let limit = match front.limit {
            0 => 0,
            n => front.skip.saturating_add(n),
        };
        let counted = crate::explain::order::find_counted(
            storage,
            &crate::explain::order::Ask {
                db,
                coll: base,
                filter: &front.filter,
                sort: Some(sort),
                hint: None,
                collation,
                vars,
                limit,
                asked: crate::near::Asked {
                    skip: front.skip,
                    limit: front.limit,
                    sort: Some(sort),
                    projection: front.projection.as_ref(),
                    pipeline: true,
                    ..Default::default()
                },
            },
            front.projection.as_ref(),
            true,
            true,
        );
        match counted {
            Err(e @ crate::storage::StorageError::Planner { .. }) => Err(e),
            // What the read refuses is the pipeline's to report.
            Err(_) => Ok(None),
            Ok(counted) => Ok(counted.map(|counted| (counted, at))),
        }
    }

    fn chunk(&mut self, storage: &dyn Storage) -> R<Option<Chunk>> {
        let _trial = secantus_core::sorter::on_trial(self.trial);
        let read = &mut self.read;
        self.pipe
            .next_nested(storage, &mut |storage| read.next(storage, None))
    }

    pub(crate) fn next(&mut self, storage: &dyn Storage) -> R<Option<Vec<Document>>> {
        Ok(match self.chunk(storage)? {
            None => None,
            Some(Chunk::Docs(docs, _)) => Some(docs),
            Some(Chunk::Raw(blobs)) => Some(crate::util::decode_docs(blobs)?),
        })
    }

    /// [`Self::next`], as BSON.
    pub(crate) fn next_raw(&mut self, storage: &dyn Storage) -> R<Option<Vec<Vec<u8>>>> {
        Ok(match self.chunk(storage)? {
            None => None,
            Some(Chunk::Docs(docs, _)) => Some(crate::util::encode_docs(docs)?),
            Some(Chunk::Raw(blobs)) => Some(blobs),
        })
    }
}

/// The documents a `$unionWith` adds.
pub(crate) enum Union {
    Held(Vec<Document>),
    Nested(Box<Nested>),
}

impl Union {
    pub(crate) fn next(&mut self, storage: &dyn Storage) -> R<Option<Vec<Document>>> {
        match self {
            Union::Held(docs) => Ok((!docs.is_empty()).then(|| std::mem::take(docs))),
            Union::Nested(nested) => {
                let _sub = crate::aggregate::in_union();
                nested.next(storage)
            }
        }
    }
}

/// A cursor over a [`Pipe`] that reads its collection through the plan
/// mongod's planner chose.
pub(crate) struct PipeCursor {
    pub pipe: Pipe,
    pub read: Reading,
    pub summary: Option<String>,
    /// The collection the cursor reads was dropped, or an index its plan
    /// reads: mongod's 175 message.
    pub gone: Option<String>,
}

/// A plan's read, part of it made.
pub(crate) struct Reading {
    /// Read already, and not yet pulled.
    pub docs: VecDeque<Vec<u8>>,
    pub stream: Option<Box<Stream>>,
    pub ended: bool,
    pub sbe: bool,
    pub ns: String,
    /// What was examined since the last batch.
    pub keys: i64,
    pub examined: i64,
}

/// The next [`CHUNK`] of the documents read.
pub(crate) fn chunk_of(read: &mut VecDeque<Vec<u8>>) -> Vec<Vec<u8>> {
    let (mut out, mut bytes) = (Vec::new(), 0);
    while bytes < CHUNK {
        let Some(blob) = read.pop_front() else {
            break;
        };
        bytes += blob.len();
        out.push(blob);
    }
    out
}

impl Reading {
    fn next(&mut self, storage: &dyn Storage, gone: Option<&str>) -> R<Option<Vec<Vec<u8>>>> {
        if !self.docs.is_empty() {
            return Ok(Some(chunk_of(&mut self.docs)));
        }
        /// How much is read before the plan gives up its place.
        const READ: usize = 8 * CHUNK;
        while !self.ended {
            if let Some(reason) = gone {
                return Err(CommandError::new(175, "QueryPlanKilled", reason));
            }
            let Some(stream) = self.stream.as_mut() else {
                break;
            };
            let _engine = secantus_core::sbe::enter(self.sbe);
            let read = stream
                .next_batch(storage, 0, READ)
                .map_err(|e| crate::util::read_error_on_namespace(e, "aggregate", &self.ns))?;
            self.keys += read.keys_examined;
            self.examined += read.docs_examined;
            self.ended = read.exhausted;
            if !read.docs.is_empty() {
                self.docs = read.docs.into();
                return Ok(Some(chunk_of(&mut self.docs)));
            }
        }
        Ok(None)
    }
}

impl StreamCursor for PipeCursor {
    fn next_batch(
        &mut self,
        storage: &dyn Storage,
        want: usize,
        max_bytes: usize,
    ) -> R<StreamedBatch> {
        let (read, gone) = (&mut self.read, self.gone.as_deref());
        let (docs, exhausted) = self.pipe.next_batch(
            storage,
            &mut |storage| read.next(storage, gone),
            want,
            max_bytes,
        )?;
        Ok(StreamedBatch {
            docs,
            exhausted,
            keys_examined: std::mem::take(&mut self.read.keys),
            docs_examined: std::mem::take(&mut self.read.examined),
        })
    }

    fn plan_summary(&self) -> Option<String> {
        self.summary.clone()
    }

    fn originating_command(&self) -> Document {
        self.pipe.env.command.clone()
    }

    fn source_gone(&mut self, reason: &str) -> bool {
        self.gone = Some(reason.to_string());
        true
    }

    fn has_sort_stage(&self) -> bool {
        self.pipe.sorted()
    }

    fn locks_internally(&self) -> bool {
        true
    }
}

/// An `aggregate` whose read outgrew what is held whole.
pub(crate) struct Large<'a> {
    pub command: &'a Document,
    pub ns: &'a str,
    /// The collection or view the command names.
    pub asked: &'a str,
    /// The read, as it was planned.
    pub read: &'a crate::explain::order::Ask<'a>,
    /// What goes on with it, and what it returned so far.
    pub stream: Box<Stream>,
    pub counted: crate::explain::order::Counted,
    pub sbe: bool,
    pub stages: &'a [Bson],
    pub leading: Option<(bool, bool)>,
    pub batch_size: i64,
}

/// Run a large pipeline for its first batch, and register its cursor.
pub(crate) fn open(ctx: &mut crate::CommandContext, large: Large) -> R<Document> {
    let storage = ctx
        .storage
        .clone()
        .ok_or_else(|| CommandError::new(1, "InternalError", "no storage configured"))?;
    let (read, counted) = (large.read, large.counted);
    // The plan's first read uses its indexes once (RM-966).
    let indexes = crate::explain::order::count_index_use(
        storage.as_ref(),
        read,
        crate::explain::order::Uses::Find,
    )
    .unwrap_or_else(|| crate::explain::order::plan_indexes(storage.as_ref(), read));
    let env = Env {
        db: read.db.to_string(),
        coll: read.coll.to_string(),
        ns: large.ns.to_string(),
        vars: read.vars.clone(),
        collation: read.collation.cloned(),
        command: large.command.clone(),
        budgets: crate::aggregate::budgets_of(ctx),
    };
    let mut cursor = PipeCursor {
        pipe: Pipe::new(env, large.stages, large.leading, counted.project),
        read: Reading {
            docs: counted.docs.into(),
            stream: Some(large.stream),
            ended: false,
            sbe: large.sbe,
            ns: large.ns.to_string(),
            keys: counted.keys_examined,
            examined: counted.docs_examined,
        },
        summary: counted
            .summary
            .or_else(|| crate::explain::summary::plan_summary(large.command, ctx)),
        gone: None,
    };
    let batch = cursor.next_batch(
        storage.as_ref(),
        large.batch_size.max(0) as usize,
        crate::MAX_GETMORE_BATCH_BYTES,
    )?;
    let (summary, has_sort_stage) = (cursor.summary.clone(), cursor.has_sort_stage());
    let cursor_id = if batch.exhausted {
        0
    } else {
        let reading = !cursor.read.ended;
        let cursors = ctx.cursors()?;
        let id = cursors
            .register_stream(large.ns, Box::new(cursor))
            .map_err(|e| {
                CommandError::new(1, "InternalError", format!("cursor registry: {e:?}"))
            })?;
        if large.asked != read.coll {
            cursors.set_reads(id, &format!("{}.{}", read.db, read.coll));
        }
        if reading && !indexes.is_empty() {
            cursors.set_plan_indexes(id, indexes);
        }
        id
    };
    ctx.pending_batch = Some(crate::PendingBatch {
        batch_field: "firstBatch",
        batch: batch.docs,
    });
    ctx.exec_stats = Some(crate::ExecStats {
        keys_examined: batch.keys_examined,
        docs_examined: batch.docs_examined,
        cursor_id,
        exhausted: batch.exhausted,
        plan_summary: summary,
        has_sort_stage,
        ..Default::default()
    });
    Ok(bson::doc! {
        "cursor": { "id": Bson::Int64(cursor_id), "ns": large.ns },
        "ok": 1.0,
    })
}

//! A `$group` over its memory budget, spilled to disk and merged back, as
//! mongod 8.2 does it (RM-211).
//!
//! When the groups held in memory pass 100 MiB and the command allows disk
//! use, mongod sorts them by key, writes each group's partial accumulator
//! states to a spill file and starts again with none in memory
//! (`GroupProcessor::spill`, SBE's `HashAggStage::spill`). At the end it
//! spills what is left, merges the sorted runs key by key -- folding each
//! key's partial states together in the order they were written -- and
//! hands the groups on in KEY ORDER, where a group that never spilled comes
//! out in the hash table's order. Measured on mongod 8.2.11 (2026-10-26):
//! the same answers either way, and the key order once spilled.
//!
//! The classic engine's spill is mongod's (`GroupProcessor::spill`, RM-325):
//! a sorter file ([`crate::spill_file`]) of one record per group -- the group
//! key as a `Value`, then the accumulators' `getValue(toBeMerged)` states (no
//! value for none, the state itself for one, an array of them for more) --
//! read back into fresh accumulators by `process(state, merging)` in run
//! order, as `getNextSpilled` does. So the file is mongod's to the byte, and
//! a merged `$stdDevPop`, or `$maxN` with ties, answers what mongod's merge
//! answers.
//!
//! SBE spills its hash table to a record store of mongod's spill WiredTiger;
//! here it spills to one table of the server's spill engine
//! ([`crate::spill_table`], RM-612), each run a range of record ids read
//! back in order, or to a file when no engine is handed in. The records are
//! still this server's: a small BSON document per accumulator, read back
//! into the same state.

use crate::vars::Vars;
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use bson::{doc, Bson, Document};

use crate::fallback::Fallback;
use crate::group::{
    const_add, finalize, gkey, merging_acc, nelem_result, topn_kept, update_extreme, Acc, Capped,
    ConstSum, NElemKind, Num, TopNKind, Width,
};
use crate::summation::DoubleDoubleSum;
use crate::{decimal, memlimit, order, spill_file};

type R<T> = Result<T, Fallback>;

static NEXT_FILE: AtomicU64 = AtomicU64::new(0);

/// An I/O failure writing or reading a spill file: the query fails with it,
/// never quietly loses groups.
fn io_error(what: &str, path: &std::path::Path, e: impl std::fmt::Display) -> Fallback {
    Fallback::mongo(
        1,
        format!(
            "$group could not {what} its spill file {}: {e}",
            path.display()
        ),
    )
}

/// One sorted run of spilled groups.
struct Run {
    path: PathBuf,
    groups: usize,
}

/// The runs a `$group` has spilled. The files are removed when merged, or
/// when the group fails and this is dropped.
#[derive(Default)]
pub(crate) struct Spills {
    runs: Vec<Run>,
    /// Spilled by SBE, in this server's own format.
    sbe: bool,
    /// SBE's spill table in the server's spill engine, as mongod 8.2's
    /// `HashAggStage` spills to a record store of its spill WiredTiger
    /// (RM-612); dropped with this value.
    table: Option<Box<dyn crate::spill_table::SpillTable>>,
    /// The runs written to `table`: each its first record id and its
    /// groups.
    table_runs: Vec<(i64, usize)>,
    /// The table's size after the last spill.
    stored: i64,
}

impl Spills {
    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty() && self.table_runs.is_empty()
    }
}

impl Drop for Spills {
    fn drop(&mut self) {
        for run in self.runs.drain(..) {
            // Only reached when the group failed part way (a merged run's
            // file is removed with its error checked); the failure is
            // already the query's error.
            if let Err(e) = std::fs::remove_file(&run.path) {
                if e.kind() != std::io::ErrorKind::NotFound {
                    eprintln!(
                        "secantus: could not remove $group spill file {}: {e}",
                        run.path.display()
                    );
                }
            }
        }
    }
}

/// How a `$group`'s `_id` is grouped on (`GroupProcessorBase::setIdExpression`):
/// one expression's value, or -- for an object of fields, `{a: "$a", b:
/// "$b"}` -- each field's, the object built only when a group is output.
pub(crate) enum IdShape {
    Plain,
    Fields(Vec<String>),
}

impl IdShape {
    pub(crate) fn of(id_expr: &Bson) -> IdShape {
        match id_expr {
            Bson::Document(d) if d.keys().next().is_some_and(|k| !k.starts_with('$')) => {
                IdShape::Fields(d.keys().cloned().collect())
            }
            _ => IdShape::Plain,
        }
    }
}

/// A group key as mongod holds it: a `Value`, or for two fields or more an
/// array whose elements may be missing.
enum Key {
    One(Bson),
    Parts(Vec<Option<Bson>>),
}

impl Key {
    /// mongod's key of the group whose `_id` is `id` (`computeGroupKey`):
    /// one field's value is its value (missing is null).
    fn of(id: Bson, shape: &IdShape) -> Key {
        match (shape, id) {
            (IdShape::Fields(names), Bson::Document(mut d)) if names.len() > 1 => {
                Key::Parts(names.iter().map(|n| d.remove(n)).collect())
            }
            (IdShape::Fields(names), Bson::Document(mut d)) => {
                Key::One(d.remove(&names[0]).unwrap_or(Bson::Null))
            }
            (_, id) => Key::One(id),
        }
    }

    /// The `_id` mongod outputs for this key (`expandId`).
    fn expand(self, shape: &IdShape) -> Bson {
        match (shape, self) {
            (IdShape::Fields(names), Key::One(v)) => {
                let mut d = Document::new();
                d.insert(names[0].clone(), v);
                Bson::Document(d)
            }
            (IdShape::Fields(names), Key::Parts(parts)) => Bson::Document(
                names
                    .iter()
                    .zip(parts)
                    .filter_map(|(n, p)| p.map(|v| (n.clone(), v)))
                    .collect(),
            ),
            (IdShape::Plain, Key::One(v)) => v,
            // A plain key is never written as parts.
            (IdShape::Plain, Key::Parts(_)) => Bson::Null,
        }
    }

    fn write(&self, out: &mut Vec<u8>) -> Result<(), spill_file::Error> {
        match self {
            Key::One(v) => spill_file::write_value(v, out),
            Key::Parts(parts) => spill_file::write_parts(parts, out),
        }
    }

    fn read(at: &mut spill_file::Cursor, shape: &IdShape) -> Result<Key, spill_file::Error> {
        Ok(match shape {
            IdShape::Fields(names) if names.len() > 1 => Key::Parts(spill_file::read_parts(at)?),
            _ => Key::One(spill_file::read_value(at)?),
        })
    }
}

/// mongod's `ValueComparator` over two keys: an array compares element by
/// element, and the missing value sorts with undefined, after MinKey and
/// before everything else.
fn key_cmp(a: &Key, b: &Key) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    fn part(a: &Option<Bson>, b: &Option<Bson>) -> Ordering {
        let missing_against = |v: &Bson| match v {
            Bson::MinKey => Ordering::Greater,
            Bson::Undefined => Ordering::Equal,
            _ => Ordering::Less,
        };
        match (a, b) {
            (None, None) => Ordering::Equal,
            (None, Some(v)) => missing_against(v),
            (Some(v), None) => missing_against(v).reverse(),
            (Some(x), Some(y)) => order::cmp(x, y),
        }
    }
    match (a, b) {
        (Key::One(x), Key::One(y)) => order::cmp(x, y),
        (Key::Parts(x), Key::Parts(y)) => x
            .iter()
            .zip(y)
            .map(|(p, q)| part(p, q))
            .find(|o| o.is_ne())
            .unwrap_or_else(|| x.len().cmp(&y.len())),
        (Key::One(_), Key::Parts(_)) => Ordering::Less,
        (Key::Parts(_), Key::One(_)) => Ordering::Greater,
    }
}

fn spill_path(dir: &std::path::Path) -> PathBuf {
    dir.join(format!(
        "secantus-group-{}-{}.spill",
        std::process::id(),
        NEXT_FILE.fetch_add(1, AtomicOrdering::Relaxed)
    ))
}

/// Write the groups in memory to a new run, sorted by key.
/// `held`: mongod's estimate of the groups' memory, which it reports as the
/// spill's `spilledBytes` (the file's size is `spilledDataStorageSize`).
pub(crate) fn spill(
    ids: Vec<Bson>,
    states: Vec<Vec<Acc>>,
    spills: &mut Spills,
    held: usize,
    shape: &IdShape,
) -> R<()> {
    if ids.is_empty() {
        return Ok(());
    }
    memlimit::room_to_spill()?;
    if crate::sbe::active() {
        spills.sbe = true;
        return spill_sbe(ids, states, spills, held);
    }
    let dir = memlimit::spill_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Err(io_error("create the directory for", &dir, e));
    }
    let path = spill_path(&dir);
    let fail = |e: spill_file::Error| io_error(e.what, &path, e.detail);
    let mut groups: Vec<(Key, Vec<Acc>)> = ids
        .into_iter()
        .map(|id| Key::of(id, shape))
        .zip(states)
        .collect();
    // `std::sort` with mongod's comparator: equal keys never meet in one
    // run, so the sort's stability does not matter.
    groups.sort_by(|a, b| key_cmp(&a.0, &b.0));
    let mut out = spill_file::Writer::create(&path).map_err(fail)?;
    // Registered before anything is written, so a failure below removes it.
    spills.runs.push(Run {
        path: path.clone(),
        groups: 0,
    });
    let mut records = 0usize;
    let mut spilling = memlimit::Spilling::default();
    for (key, accs) in groups {
        let buf = out.buffer();
        key.write(buf).map_err(fail)?;
        let mut states = Vec::with_capacity(accs.len());
        for acc in accs {
            states.push(merge_state(acc)?);
        }
        match states.len() {
            0 => spill_file::write_value_or_missing(None, buf),
            1 => spill_file::write_value_or_missing(states[0].as_ref(), buf),
            _ => spill_file::write_parts(&states, buf),
        }
        .map_err(fail)?;
        out.added().map_err(fail)?;
        spilling.at(out.stored())?;
        records += 1;
    }
    let written = out.done().map_err(fail)?;
    if let Some(run) = spills.runs.last_mut() {
        run.groups = records;
    }
    memlimit::record_group_spill(records as i64, held as i64, written.stored);
    memlimit::count_sorter_file(written.chunks, written.stored);
    Ok(())
}

/// mongod's `partialSum` array: `[nonDecimalTotalType, sum, addend]`, and the
/// decimal total when the total is a decimal (`serializePartialSum`).
fn partial_sum(width: Width, total: &DoubleDoubleSum, dec: Option<&decimal::Dec>) -> R<Bson> {
    let (sum, addend, _) = total.parts();
    let tag = match width {
        Width::Int => 16,
        Width::Long => 18,
        Width::Double => 1,
    };
    let mut parts = vec![Bson::Int32(tag), Bson::Double(sum), Bson::Double(addend)];
    if let Some(d) = dec {
        parts.push(decimal::to_bson(d).ok_or(Fallback::Defer)?);
    }
    Ok(Bson::Array(parts))
}

fn num_state(n: Num) -> R<Bson> {
    match n {
        Num::Sum {
            width,
            total,
            decimal: dec,
        } => partial_sum(width, &total, dec.as_ref()),
        // `_constantSumToDoubleDoubleSummation`.
        Num::Const(c) => {
            let mut total = DoubleDoubleSum::default();
            let width = match c {
                ConstSum::Int(i) => {
                    total.add_int(i);
                    Width::Int
                }
                ConstSum::Long(i) => {
                    total.add_long(i);
                    Width::Long
                }
                ConstSum::Double(d) => {
                    total.add_double(d);
                    Width::Double
                }
            };
            partial_sum(width, &total, None)
        }
    }
}

/// An accumulator's `getValue(toBeMerged = true)`; `None` is the missing
/// value.
fn merge_state(acc: Acc) -> R<Option<Bson>> {
    Ok(Some(match acc {
        Acc::Sum(n) => num_state(n)?,
        // `$count` is `{$sum: 1}`: a constant int sum, a long past 2^31.
        Acc::Count(n) => num_state(Num::Const(
            i32::try_from(n).map_or(ConstSum::Long(n), ConstSum::Int),
        ))?,
        Acc::Avg(state) => {
            let (n, count) = state.unwrap_or((Num::zero(), 0));
            Bson::Document(doc! { "count": count, "ps": num_state(n)? })
        }
        Acc::Min(v) | Acc::Max(v) => v.unwrap_or(Bson::Null),
        // A spilled group has seen a document; its value may be missing.
        Acc::First(v) | Acc::Last(v) => return Ok(v.flatten()),
        Acc::Push(c) | Acc::AddToSet(c) | Acc::ConcatArrays(c) | Acc::SetUnion(c) => {
            Bson::Array(c.items)
        }
        Acc::MergeObjects(d) => Bson::Document(d),
        // Welford's running state, as `AccumulatorStdDev` keeps it.
        Acc::StdDev { values, .. } => {
            let (count, mean, m2) = welford(&values);
            Bson::Document(doc! { "m2": m2, "mean": mean, "count": count })
        }
        // mongod's t-digest, serialized (RM-613).
        Acc::Percentile { mut digest, .. } => doubles(digest.serialize()),
        Acc::NElem { kind, n, vals, .. } => Bson::Array(nelem_result(kind, n.unwrap_or(0), vals)?),
        // `{generatedSortKey, output}` for each item kept, in sort order: the
        // key is the one sort field's value, or an array of them.
        Acc::TopN {
            kind,
            n,
            dirs,
            items,
            ..
        } => {
            let single = dirs.len() == 1;
            let kept = topn_kept(kind, n.unwrap_or(1), &dirs, items)?;
            Bson::Array(
                kept.into_iter()
                    .map(|(mut keys, output)| {
                        let key = if single {
                            keys.pop().unwrap_or(Bson::Null)
                        } else {
                            Bson::Array(keys)
                        };
                        Bson::Document(doc! { "generatedSortKey": key, "output": output })
                    })
                    .collect(),
            )
        }
        // A `$group` with `$accumulator` fails on its first document.
        Acc::Script => return Err(Fallback::Defer),
    }))
}

/// `AccumulatorStdDev::processInternal` over `values`: (count, mean, m2).
fn welford(values: &[f64]) -> (i64, f64, f64) {
    let (mut count, mut mean, mut m2) = (0i64, 0.0f64, 0.0f64);
    for &x in values {
        count += 1;
        let delta = x - mean;
        if delta != 0.0 {
            mean += delta / count as f64;
            m2 += delta * (x - mean);
        }
    }
    (count, mean, m2)
}

/// An accumulator merging spilled states.
enum Merging {
    Acc(Acc),
    /// `$stdDevPop` / `$stdDevSamp`'s Welford state.
    StdDev {
        pop: bool,
        count: i64,
        mean: f64,
        m2: f64,
    },
}

impl Merging {
    fn new(op: &str, arg: &Bson, vars: &Vars) -> R<Merging> {
        Ok(match op {
            // A constant sum is turned into a double-double one to merge.
            "$sum" | "$count" => Merging::Acc(Acc::Sum(Num::zero())),
            "$stdDevPop" | "$stdDevSamp" => Merging::StdDev {
                pop: op == "$stdDevPop",
                count: 0,
                mean: 0.0,
                m2: 0.0,
            },
            _ => Merging::Acc(merging_acc(op, arg, vars)?),
        })
    }

    /// `process(state, merging = true)`.
    fn merge(&mut self, state: Option<Bson>) -> R<()> {
        let bad = || Fallback::mongo(1, "$group read a spilled state it did not write");
        let array = |s: Option<Bson>| match s {
            Some(Bson::Array(a)) => Ok(a),
            _ => Err(bad()),
        };
        match self {
            Merging::StdDev {
                count, mean, m2, ..
            } => {
                let Some(Bson::Document(d)) = state else {
                    return Err(bad());
                };
                let (Ok(m2_in), Ok(mean_in), Ok(count_in)) =
                    (d.get_f64("m2"), d.get_f64("mean"), d.get_i64("count"))
                else {
                    return Err(bad());
                };
                if count_in == 0 {
                    return Ok(());
                }
                let delta = mean_in - *mean;
                let new_count = count_in + *count;
                if delta != 0.0 {
                    *mean =
                        ((*count as f64 * *mean) + (count_in as f64 * mean_in)) / new_count as f64;
                    *m2 += delta * delta * (*count as f64 * count_in as f64 / new_count as f64);
                }
                *m2 += m2_in;
                *count = new_count;
            }
            Merging::Acc(acc) => match acc {
                Acc::Sum(n) => apply_partial_sum(n, &array(state)?)?,
                Acc::Avg(avg) => {
                    let Some(Bson::Document(d)) = state else {
                        return Err(bad());
                    };
                    let (Ok(ps), Ok(c)) = (d.get_array("ps"), d.get_i64("count")) else {
                        return Err(bad());
                    };
                    let (n, count) = avg.get_or_insert_with(|| (Num::zero(), 0));
                    apply_partial_sum(n, ps)?;
                    *count += c;
                }
                Acc::Min(a) => {
                    if let Some(v) = state {
                        update_extreme(a, v, std::cmp::Ordering::Less)?;
                    }
                }
                Acc::Max(a) => {
                    if let Some(v) = state {
                        update_extreme(a, v, std::cmp::Ordering::Greater)?;
                    }
                }
                Acc::First(a) => {
                    if a.is_none() {
                        *a = Some(state);
                    }
                }
                Acc::Last(a) => *a = Some(state),
                Acc::Push(c) => {
                    for v in array(state)? {
                        c.push(v)?;
                    }
                }
                Acc::AddToSet(c) => {
                    for v in array(state)? {
                        c.add(v)?;
                    }
                }
                Acc::ConcatArrays(c) => c.concat(array(state)?)?,
                Acc::SetUnion(c) => c.union(array(state)?)?,
                Acc::MergeObjects(into) => match state {
                    Some(Bson::Document(d)) => {
                        for (k, v) in d {
                            into.insert(k, v);
                        }
                    }
                    Some(Bson::Null | Bson::Undefined) | None => {}
                    Some(_) => return Err(bad()),
                },
                Acc::Percentile { digest, .. } => {
                    let f: Vec<f64> = array(state)?
                        .iter()
                        .map(Bson::as_f64)
                        .collect::<Option<_>>()
                        .ok_or_else(bad)?;
                    digest.combine(&f).ok_or_else(bad)?
                }
                Acc::NElem { vals, .. } => vals.extend(array(state)?),
                Acc::TopN { dirs, items, .. } => {
                    let single = dirs.len() == 1;
                    for item in array(state)? {
                        let Bson::Document(mut d) = item else {
                            return Err(bad());
                        };
                        let (Some(key), Some(output)) =
                            (d.remove("generatedSortKey"), d.remove("output"))
                        else {
                            return Err(bad());
                        };
                        let keys = match key {
                            Bson::Array(keys) if !single => keys,
                            key if single => vec![key],
                            _ => return Err(bad()),
                        };
                        items.push((keys, output));
                    }
                }
                Acc::Count(_) | Acc::StdDev { .. } | Acc::Script => return Err(bad()),
            },
        }
        Ok(())
    }

    /// The accumulator to finalize, and a standard deviation's answer, which
    /// replaces the placeholder's.
    fn finish(self) -> (Acc, Option<Bson>) {
        match self {
            Merging::Acc(Acc::Avg(Some((_, 0)))) => (Acc::Avg(None), None),
            Merging::Acc(acc) => (acc, None),
            Merging::StdDev { pop, count, m2, .. } => {
                let adjusted = if pop { count } else { count - 1 };
                let answer = if adjusted <= 0 {
                    Bson::Null
                } else {
                    Bson::Double((m2 / adjusted as f64).sqrt())
                };
                (
                    Acc::StdDev {
                        values: Vec::new(),
                        pop,
                    },
                    Some(answer),
                )
            }
        }
    }
}

/// `applyPartialSum`: widen the types, add the sum and then the addend as
/// doubles (not the addend of an infinite sum when it is NaN), and add the
/// decimal total when there is one.
fn apply_partial_sum(n: &mut Num, arr: &[Bson]) -> R<()> {
    let bad = || Fallback::mongo(1, "$group read a spilled sum it did not write");
    let (Some(Bson::Int32(tag)), Some(Bson::Double(sum)), Some(Bson::Double(addend))) =
        (arr.first(), arr.get(1), arr.get(2))
    else {
        return Err(bad());
    };
    let w = match tag {
        16 => Width::Int,
        18 => Width::Long,
        1 => Width::Double,
        _ => return Err(bad()),
    };
    let (width, mut total, mut dec) = match std::mem::replace(n, Num::zero()) {
        Num::Sum {
            width,
            total,
            decimal,
        } => (width, total, decimal),
        Num::Const(_) => return Err(bad()),
    };
    total.add_double(*sum);
    if sum.is_finite() || !addend.is_nan() {
        total.add_double(*addend);
    }
    if let Some(d) = arr.get(3) {
        let d = decimal::from_bson(d).ok_or_else(bad)?;
        dec = Some(match dec {
            Some(into) => decimal::add(&into, &d).ok_or(Fallback::Defer)?,
            None => decimal::add(&decimal::parse("0").ok_or(Fallback::Defer)?, &d)
                .ok_or(Fallback::Defer)?,
        });
    }
    *n = Num::Sum {
        width: width.max(w),
        total,
        decimal: dec,
    };
    Ok(())
}

/// A classic run being read back: its next record and how many are left.
struct ClassicReader {
    path: PathBuf,
    input: spill_file::Reader,
    left: usize,
    head: Option<(Key, Vec<Option<Bson>>)>,
}

impl ClassicReader {
    fn advance(&mut self, shape: &IdShape, accs: usize) -> R<()> {
        self.head = None;
        if self.left == 0 {
            return Ok(());
        }
        self.left -= 1;
        crate::deadline::check_memory()?;
        let record = self
            .input
            .record(|at| {
                let key = Key::read(at, shape)?;
                let states = match accs {
                    0 => {
                        spill_file::read_value_or_missing(at)?;
                        Vec::new()
                    }
                    1 => vec![spill_file::read_value_or_missing(at)?],
                    _ => spill_file::read_parts(at)?,
                };
                Ok((key, states))
            })
            .map_err(|e| io_error(e.what, &self.path, e.detail))?;
        if record.1.len() != accs {
            return Err(io_error(
                "read",
                &self.path,
                "a group with the wrong number of states",
            ));
        }
        self.head = Some(record);
        Ok(())
    }
}

/// An accumulator of the `$group` whose runs are merged: its output field,
/// its operator and its argument.
pub(crate) type Field = (String, String, Bson);

/// The groups of a `$group` that spilled, merged from its runs in key order
/// as they are asked for. The runs go with this value.
pub(crate) enum Merged {
    Classic(Box<ClassicMerge>),
    Sbe(Box<SbeMerge>),
}

/// `getNextSpilled`: the runs merged key by key, each key's states merged
/// into fresh accumulators in run order.
pub(crate) struct ClassicMerge {
    readers: Vec<ClassicReader>,
    /// The runs' files, removed when the last group came out, or when this
    /// is dropped.
    spills: Spills,
    accs: Vec<Field>,
    shape: IdShape,
    vars: Vars,
}

impl ClassicMerge {
    fn of(spills: Spills, accs: Vec<Field>, shape: IdShape, vars: &Vars) -> R<ClassicMerge> {
        let mut readers = Vec::with_capacity(spills.runs.len());
        for run in &spills.runs {
            let input = spill_file::Reader::open(&run.path)
                .map_err(|e| io_error(e.what, &run.path, e.detail))?;
            let mut reader = ClassicReader {
                path: run.path.clone(),
                input,
                left: run.groups,
                head: None,
            };
            reader.advance(&shape, accs.len())?;
            readers.push(reader);
        }
        Ok(ClassicMerge {
            readers,
            spills,
            accs,
            shape,
            vars: vars.clone(),
        })
    }

    fn next(&mut self) -> R<Option<Document>> {
        crate::deadline::check()?;
        let mut least: Option<usize> = None;
        for (i, r) in self.readers.iter().enumerate() {
            let Some((key, _)) = &r.head else { continue };
            if least.is_none_or(|l| {
                let (lk, _) = self.readers[l].head.as_ref().expect("a head");
                key_cmp(key, lk).is_lt()
            }) {
                least = Some(i);
            }
        }
        let Some(first) = least else {
            self.readers.clear();
            for run in std::mem::take(&mut self.spills.runs) {
                std::fs::remove_file(&run.path).map_err(|e| io_error("remove", &run.path, e))?;
            }
            return Ok(None);
        };
        let mut merging = self
            .accs
            .iter()
            .map(|(_, op, arg)| Merging::new(op, arg, &self.vars))
            .collect::<R<Vec<_>>>()?;
        let mut key: Option<Key> = None;
        for reader in self.readers.iter_mut().skip(first) {
            // The least key is the first run's head; equal keys follow it in
            // run order.
            let same = match (&reader.head, &key) {
                (Some((k, _)), Some(kept)) => key_cmp(k, kept).is_eq(),
                (Some(_), None) => true,
                (None, _) => false,
            };
            if !same {
                continue;
            }
            let (k, states) = reader.head.take().expect("a head");
            key.get_or_insert(k);
            for (m, s) in merging.iter_mut().zip(states) {
                crate::deadline::check_memory()?;
                m.merge(s)?;
            }
            reader.advance(&self.shape, self.accs.len())?;
        }
        let id = key.expect("the least head").expand(&self.shape);
        let mut answers = Vec::new();
        let mut paired = Vec::with_capacity(self.accs.len());
        for ((field, _, _), m) in self.accs.iter().zip(merging) {
            let (acc, answer) = m.finish();
            if let Some(a) = answer {
                answers.push((field.as_str(), a));
            }
            paired.push((field.as_str(), acc));
        }
        let mut d = finalize(id, paired)?;
        for (field, a) in answers {
            d.insert(field, a);
        }
        Ok(Some(d))
    }
}

impl Merged {
    /// Merge the runs into the finished groups, in key order.
    pub(crate) fn of(spills: Spills, accs: Vec<Field>, shape: IdShape, vars: &Vars) -> R<Merged> {
        if spills.sbe {
            let fields = accs.into_iter().map(|(f, _, _)| f).collect();
            return SbeMerge::of(spills, fields).map(|m| Merged::Sbe(Box::new(m)));
        }
        ClassicMerge::of(spills, accs, shape, vars).map(|m| Merged::Classic(Box::new(m)))
    }

    /// The next group; `None` after the last, with the runs removed.
    pub(crate) fn next(&mut self) -> R<Option<Document>> {
        match self {
            Merged::Classic(m) => m.next(),
            Merged::Sbe(m) => m.next(),
        }
    }
}

/// How many bytes of spilled groups one write to the spill table holds.
const WRITTEN_AT_ONCE: usize = 4 << 20;

/// SBE: write the groups as this server's own BSON records.
fn spill_sbe(ids: Vec<Bson>, states: Vec<Vec<Acc>>, spills: &mut Spills, held: usize) -> R<()> {
    let mut order: Vec<usize> = (0..ids.len()).collect();
    order.sort_by(|&a, &b| order::cmp(&ids[a], &ids[b]));
    let mut groups: Vec<Option<(Bson, Vec<Acc>)>> = ids.into_iter().zip(states).map(Some).collect();
    if spills.table.is_none() && spills.runs.is_empty() {
        if let Some(table) = crate::spill_table::create() {
            spills.table = Some(table.map_err(|e| table_error("create", e))?);
        }
    }
    if let Some(table) = spills.table.as_mut() {
        let first = spills.table_runs.last().map_or(1, |(f, n)| f + *n as i64);
        let count = order.len();
        // Written as they are encoded, so the groups' memory is given back as
        // they go and no write is larger than the engine's cache takes.
        let (mut records, mut bytes) = (Vec::new(), 0);
        let (mut written, mut spilling) = (0, memlimit::Spilling::default());
        for (at, i) in order.into_iter().enumerate() {
            let (id, accs) = groups[i].take().expect("each group is written once");
            let record = sbe_record(id, accs)?;
            bytes += record.len();
            records.push((first + at as i64, record));
            if bytes >= WRITTEN_AT_ONCE {
                written += bytes as i64;
                spilling.at(written)?;
                table
                    .insert(&records)
                    .map_err(|e| table_error("write", e))?;
                records.clear();
                bytes = 0;
            }
        }
        if !records.is_empty() {
            table
                .insert(&records)
                .map_err(|e| table_error("write", e))?;
        }
        let stored = table
            .storage_size()
            .map_err(|e| table_error("measure", e))?;
        spills.table_runs.push((first, count));
        memlimit::record_group_spill(count as i64, held as i64, stored - spills.stored);
        spills.stored = stored;
        return Ok(());
    }
    let dir = memlimit::spill_dir();
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return Err(io_error("create the directory for", &dir, e));
    }
    let path = spill_path(&dir);
    let file = File::create(&path).map_err(|e| io_error("create", &path, e))?;
    // Registered before anything is written, so a failure below removes it.
    spills.runs.push(Run {
        path: path.clone(),
        groups: 0,
    });
    let mut out = BufWriter::new(file);
    let mut bytes: i64 = 0;
    let mut records: i64 = 0;
    let mut spilling = memlimit::Spilling::default();
    for i in order {
        let (id, accs) = groups[i].take().expect("each group is written once");
        let buf = sbe_record(id, accs)?;
        out.write_all(&buf)
            .map_err(|e| io_error("write", &path, e))?;
        bytes += buf.len() as i64;
        spilling.at(bytes)?;
        records += 1;
    }
    out.flush().map_err(|e| io_error("write", &path, e))?;
    let file = out
        .into_inner()
        .map_err(|e| io_error("write", &path, e.error()))?;
    file.sync_all().map_err(|e| io_error("write", &path, e))?;
    let stored = file
        .metadata()
        .map_err(|e| io_error("measure", &path, e))?
        .len() as i64;
    if let Some(run) = spills.runs.last_mut() {
        run.groups = records as usize;
    }
    memlimit::record_group_spill(records, held as i64, stored.max(bytes));
    Ok(())
}

/// An I/O failure on SBE's spill table: the query fails with it.
fn table_error(what: &str, e: String) -> Fallback {
    Fallback::mongo(1, format!("$group could not {what} its spill table: {e}"))
}

/// One spilled SBE group as this server encodes it: `{k: key, s: [state,
/// ...]}`.
fn sbe_record(id: Bson, accs: Vec<Acc>) -> R<Vec<u8>> {
    let mut states = Vec::with_capacity(accs.len());
    for acc in accs {
        states.push(Bson::Document(acc_to_doc(acc)?));
    }
    let record = doc! { "k": id, "s": states };
    let mut buf = Vec::new();
    crate::bsondoc::write(&record, &mut buf)
        .map_err(|e| Fallback::mongo(1, format!("$group could not encode a spilled group: {e}")))?;
    Ok(buf)
}

/// How many records a run read back from the spill table reads at once, at
/// most, and how many bytes they may come to by the size of the last ones.
const TABLE_BATCH: usize = 64;
const READ_AT_ONCE: usize = 256 << 10;

/// Where a run is read back from.
enum Source {
    File(BufReader<File>),
    /// The spill table: the next record id, the records read ahead, and how
    /// many the next read takes.
    Table(i64, std::collections::VecDeque<Vec<u8>>, usize),
}

/// A run being read back: its source and the group at its head.
struct Reader {
    path: PathBuf,
    input: Source,
    left: usize,
    head: Option<(Bson, Vec<Acc>)>,
}

impl Reader {
    fn advance(&mut self, table: Option<&dyn crate::spill_table::SpillTable>) -> R<()> {
        self.head = None;
        if self.left == 0 {
            return Ok(());
        }
        self.left -= 1;
        let bytes = match &mut self.input {
            Source::File(input) => Self::read_file(input, &self.path)?,
            Source::Table(next, ahead, take) => {
                if ahead.is_empty() {
                    let table = table.expect("a table run reads from the spill table");
                    let n = (self.left + 1).min(*take);
                    ahead.extend(table.read(*next, n).map_err(|e| table_error("read", e))?);
                    let bytes: usize = ahead.iter().map(Vec::len).sum();
                    *take = (READ_AT_ONCE.saturating_mul(n) / bytes.max(1)).clamp(1, TABLE_BATCH);
                    *next += n as i64;
                }
                ahead
                    .pop_front()
                    .ok_or_else(|| table_error("read", "a short run".to_string()))?
            }
        };
        self.decode(&bytes)
    }

    fn read_file(input: &mut BufReader<File>, path: &std::path::Path) -> R<Vec<u8>> {
        // Each record is one BSON document: its length, then the rest.
        let mut len = [0u8; 4];
        input
            .read_exact(&mut len)
            .map_err(|e| io_error("read", path, e))?;
        let size = usize::try_from(i32::from_le_bytes(len))
            .ok()
            .filter(|n| *n >= 5)
            .ok_or_else(|| io_error("read", path, "a record with a bad length"))?;
        crate::deadline::check_memory_for(size)?;
        let mut bytes = vec![0u8; size];
        bytes[..4].copy_from_slice(&len);
        input
            .read_exact(&mut bytes[4..])
            .map_err(|e| io_error("read", path, e))?;
        Ok(bytes)
    }

    fn decode(&mut self, bytes: &[u8]) -> R<()> {
        // Decoded, a document takes about twice its bytes.
        crate::deadline::check_memory_for(bytes.len().saturating_mul(2))?;
        let record =
            crate::bsondoc::from_bytes(bytes).map_err(|e| io_error("read", &self.path, e))?;
        let id = record
            .get("k")
            .cloned()
            .ok_or_else(|| io_error("read", &self.path, "a group without its key"))?;
        let states = record
            .get_array("s")
            .map_err(|e| io_error("read", &self.path, e))?;
        let mut accs = Vec::with_capacity(states.len());
        for s in states {
            let Bson::Document(d) = s else {
                return Err(io_error(
                    "read",
                    &self.path,
                    "a state that is not a document",
                ));
            };
            accs.push(acc_from_doc(d)?);
        }
        self.head = Some((id, accs));
        Ok(())
    }
}

/// SBE: its runs merged, each key's states folded into the first's.
pub(crate) struct SbeMerge {
    readers: Vec<Reader>,
    spills: Spills,
    fields: Vec<String>,
}

impl SbeMerge {
    fn of(spills: Spills, fields: Vec<String>) -> R<SbeMerge> {
        let table = spills.table.as_deref();
        let mut readers = Vec::with_capacity(spills.runs.len() + spills.table_runs.len());
        for run in &spills.runs {
            let file = File::open(&run.path).map_err(|e| io_error("open", &run.path, e))?;
            let mut reader = Reader {
                path: run.path.clone(),
                input: Source::File(BufReader::new(file)),
                left: run.groups,
                head: None,
            };
            reader.advance(table)?;
            readers.push(reader);
        }
        for &(first, groups) in &spills.table_runs {
            let mut reader = Reader {
                path: PathBuf::from("the spill table"),
                input: Source::Table(first, std::collections::VecDeque::new(), 1),
                left: groups,
                head: None,
            };
            reader.advance(table)?;
            readers.push(reader);
        }
        Ok(SbeMerge {
            readers,
            spills,
            fields,
        })
    }

    fn next(&mut self) -> R<Option<Document>> {
        crate::deadline::check()?;
        // The least key at any head; equal keys merge in run order, which
        // is the order their documents arrived in.
        let mut least: Option<usize> = None;
        for (i, r) in self.readers.iter().enumerate() {
            let Some((id, _)) = &r.head else { continue };
            match least {
                None => least = Some(i),
                Some(l) => {
                    let (lid, _) = self.readers[l].head.as_ref().expect("a head");
                    if order::cmp(id, lid) == std::cmp::Ordering::Less {
                        least = Some(i);
                    }
                }
            }
        }
        let Some(first) = least else {
            self.readers.clear();
            if let Some(table) = self.spills.table.take() {
                table.drop_table().map_err(|e| table_error("drop", e))?;
            }
            for run in std::mem::take(&mut self.spills.runs) {
                std::fs::remove_file(&run.path).map_err(|e| io_error("remove", &run.path, e))?;
            }
            return Ok(None);
        };
        let key = gkey(&self.readers[first].head.as_ref().expect("a head").0)?;
        let mut merged: Option<(Bson, Vec<Acc>)> = None;
        for r in self.readers.iter_mut() {
            let same = match &r.head {
                Some((id, _)) => gkey(id)? == key,
                None => false,
            };
            if !same {
                continue;
            }
            let (id, accs) = r.head.take().expect("a head");
            merged = Some(match merged {
                None => (id, accs),
                Some((kept, mut into)) => {
                    for (acc, other) in into.iter_mut().zip(accs) {
                        crate::deadline::check_memory()?;
                        merge_acc(acc, other)?;
                    }
                    (kept, into)
                }
            });
            r.advance(self.spills.table.as_deref())?;
        }
        let (id, accs) = merged.expect("the least head merged");
        finalize(
            id,
            self.fields.iter().map(String::as_str).zip(accs).collect(),
        )
        .map(Some)
    }
}

fn width_code(w: Width) -> i32 {
    match w {
        Width::Int => 0,
        Width::Long => 1,
        Width::Double => 2,
    }
}

fn width_of(code: i32) -> R<Width> {
    Ok(match code {
        0 => Width::Int,
        1 => Width::Long,
        2 => Width::Double,
        _ => return Err(Fallback::Defer),
    })
}

fn num_to_doc(n: Num) -> R<Document> {
    Ok(match n {
        Num::Const(ConstSum::Int(i)) => doc! { "c": i },
        Num::Const(ConstSum::Long(i)) => doc! { "c": i },
        Num::Const(ConstSum::Double(d)) => doc! { "c": d },
        Num::Sum {
            width,
            total,
            decimal: dec,
        } => {
            let (s, a, x) = total.parts();
            let mut d = doc! { "w": width_code(width), "s": s, "a": a, "x": x };
            if let Some(dec) = dec {
                d.insert("d", decimal::to_bson(&dec).ok_or(Fallback::Defer)?);
            }
            d
        }
    })
}

fn num_from_doc(d: &Document) -> R<Num> {
    if let Some(c) = d.get("c") {
        return Ok(Num::Const(match c {
            Bson::Int32(i) => ConstSum::Int(*i),
            Bson::Int64(i) => ConstSum::Long(*i),
            Bson::Double(f) => ConstSum::Double(*f),
            _ => return Err(Fallback::Defer),
        }));
    }
    let f = |k: &str| d.get_f64(k).map_err(|_| Fallback::Defer);
    Ok(Num::Sum {
        width: width_of(d.get_i32("w").map_err(|_| Fallback::Defer)?)?,
        total: DoubleDoubleSum::from_parts(f("s")?, f("a")?, f("x")?),
        decimal: match d.get("d") {
            Some(b) => Some(decimal::from_bson(b).ok_or(Fallback::Defer)?),
            None => None,
        },
    })
}

fn const_bson(c: ConstSum) -> Bson {
    match c {
        ConstSum::Int(i) => Bson::Int32(i),
        ConstSum::Long(i) => Bson::Int64(i),
        ConstSum::Double(d) => Bson::Double(d),
    }
}

/// Fold partial total `other` into `into`.
fn merge_num(into: Num, other: Num) -> R<Num> {
    Ok(match (into, other) {
        (
            Num::Sum {
                width,
                mut total,
                decimal: dec,
            },
            Num::Sum {
                width: w2,
                total: t2,
                decimal: d2,
            },
        ) => {
            total.merge(&t2);
            let decimal = match (dec, d2) {
                (Some(a), Some(b)) => Some(decimal::add(&a, &b).ok_or(Fallback::Defer)?),
                (a, b) => a.or(b),
            };
            Num::Sum {
                width: width.max(w2),
                total,
                decimal,
            }
        }
        (Num::Const(a), Num::Const(b)) => {
            // Widen to the wider of the two, then add as the constant sum
            // adds a value.
            let a = match (a, b) {
                (ConstSum::Int(x), ConstSum::Long(_)) => ConstSum::Long(i64::from(x)),
                (ConstSum::Int(x), ConstSum::Double(_)) => ConstSum::Double(f64::from(x)),
                (ConstSum::Long(x), ConstSum::Double(_)) => ConstSum::Double(x as f64),
                (a, _) => a,
            };
            Num::Const(const_add(a, &const_bson(b))?)
        }
        _ => return Err(Fallback::Defer),
    })
}

fn capped_to_doc(t: &str, c: Capped) -> Document {
    doc! { "t": t, "v": c.items, "m": c.mem as i64 }
}

fn capped_from_doc(d: &Document) -> R<Capped> {
    Ok(Capped::of(
        d.get_array("v").map_err(|_| Fallback::Defer)?.clone(),
        d.get_i64("m").map_err(|_| Fallback::Defer)? as usize,
    ))
}

fn optional(t: &str, v: Option<Bson>) -> Document {
    let mut d = doc! { "t": t };
    if let Some(v) = v {
        d.insert("v", v);
    }
    d
}

fn doubles(values: Vec<f64>) -> Bson {
    Bson::Array(values.into_iter().map(Bson::Double).collect())
}

fn doubles_of(d: &Document, k: &str) -> R<Vec<f64>> {
    d.get_array(k)
        .map_err(|_| Fallback::Defer)?
        .iter()
        .map(|v| v.as_f64().ok_or(Fallback::Defer))
        .collect()
}

fn nelem_code(k: NElemKind) -> i32 {
    match k {
        NElemKind::First => 0,
        NElemKind::Last => 1,
        NElemKind::Max => 2,
        NElemKind::Min => 3,
    }
}

fn topn_code(k: TopNKind) -> i32 {
    match k {
        TopNKind::Top => 0,
        TopNKind::Bottom => 1,
        TopNKind::TopN => 2,
        TopNKind::BottomN => 3,
    }
}

fn opt_n(n: Option<usize>) -> Bson {
    n.map_or(Bson::Null, |n| Bson::Int64(n as i64))
}

fn n_of(d: &Document) -> Option<usize> {
    d.get_i64("n").ok().map(|n| n as usize)
}

/// One accumulator's partial state, as written to a spill file.
fn acc_to_doc(acc: Acc) -> R<Document> {
    Ok(match acc {
        Acc::Sum(n) => doc! { "t": "sum", "n": num_to_doc(n)? },
        Acc::Count(n) => doc! { "t": "count", "n": n },
        Acc::Avg(None) => doc! { "t": "avg" },
        Acc::Avg(Some((n, c))) => doc! { "t": "avg", "n": num_to_doc(n)?, "c": c },
        Acc::Min(v) => optional("min", v),
        Acc::Max(v) => optional("max", v),
        Acc::First(v) => optional("first", v.map(|v| v.unwrap_or(Bson::Null))),
        Acc::Last(v) => optional("last", v.map(|v| v.unwrap_or(Bson::Null))),
        Acc::Push(c) => capped_to_doc("push", c),
        Acc::AddToSet(c) => capped_to_doc("addToSet", c),
        Acc::ConcatArrays(c) => capped_to_doc("concatArrays", c),
        Acc::SetUnion(c) => capped_to_doc("setUnion", c),
        Acc::MergeObjects(d) => doc! { "t": "mergeObjects", "v": d },
        Acc::StdDev { values, pop } => doc! { "t": "stdDev", "v": doubles(values), "p": pop },
        Acc::Percentile {
            is_median,
            ps,
            values,
            ..
        } => {
            let mut d = doc! { "t": "percentile", "m": is_median, "v": doubles(values) };
            if let Some(ps) = ps {
                d.insert("ps", doubles(ps));
            }
            d
        }
        Acc::NElem { kind, n, vals, .. } => {
            doc! { "t": "nElem", "k": nelem_code(kind), "n": opt_n(n), "v": vals }
        }
        Acc::TopN {
            kind,
            n,
            dirs,
            items,
            ..
        } => {
            let items: Vec<Bson> = items
                .into_iter()
                .map(|(keys, out)| Bson::Array(vec![Bson::Array(keys), out]))
                .collect();
            doc! { "t": "topN", "k": topn_code(kind), "n": opt_n(n), "d": dirs, "v": items }
        }
        // A `$group` with `$accumulator` fails on its first document.
        Acc::Script => return Err(Fallback::Defer),
    })
}

fn acc_from_doc(d: &Document) -> R<Acc> {
    let t = d.get_str("t").map_err(|_| Fallback::Defer)?;
    let n = || d.get_document("n").map_err(|_| Fallback::Defer);
    let v = || d.get("v").cloned();
    Ok(match t {
        "sum" => Acc::Sum(num_from_doc(n()?)?),
        "count" => Acc::Count(d.get_i64("n").map_err(|_| Fallback::Defer)?),
        "avg" => match d.get_document("n") {
            Ok(num) => Acc::Avg(Some((
                num_from_doc(num)?,
                d.get_i64("c").map_err(|_| Fallback::Defer)?,
            ))),
            Err(_) => Acc::Avg(None),
        },
        "min" => Acc::Min(v()),
        "max" => Acc::Max(v()),
        "first" => Acc::First(v().map(Some)),
        "last" => Acc::Last(v().map(Some)),
        "push" => Acc::Push(capped_from_doc(d)?),
        "addToSet" => Acc::AddToSet(capped_from_doc(d)?),
        "concatArrays" => Acc::ConcatArrays(capped_from_doc(d)?),
        "setUnion" => Acc::SetUnion(capped_from_doc(d)?),
        "mergeObjects" => {
            Acc::MergeObjects(d.get_document("v").map_err(|_| Fallback::Defer)?.clone())
        }
        "stdDev" => Acc::StdDev {
            values: doubles_of(d, "v")?,
            pop: d.get_bool("p").map_err(|_| Fallback::Defer)?,
        },
        "percentile" => Acc::Percentile {
            is_median: d.get_bool("m").map_err(|_| Fallback::Defer)?,
            ps: match d.get("ps") {
                Some(_) => Some(doubles_of(d, "ps")?),
                None => None,
            },
            values: doubles_of(d, "v")?,
            digest: {
                // This server's own SBE record keeps the values: the digest is
                // fed them again in the order they were written.
                let mut digest = crate::tdigest::TDigest::new();
                for v in doubles_of(d, "v")? {
                    digest.incorporate(v);
                }
                digest
            },
        },
        "nElem" => Acc::NElem {
            kind: match d.get_i32("k").map_err(|_| Fallback::Defer)? {
                0 => NElemKind::First,
                1 => NElemKind::Last,
                2 => NElemKind::Max,
                _ => NElemKind::Min,
            },
            n: n_of(d),
            vals: d.get_array("v").map_err(|_| Fallback::Defer)?.clone(),
            mem: 0,
        },
        "topN" => Acc::TopN {
            kind: match d.get_i32("k").map_err(|_| Fallback::Defer)? {
                0 => TopNKind::Top,
                1 => TopNKind::Bottom,
                2 => TopNKind::TopN,
                _ => TopNKind::BottomN,
            },
            n: n_of(d),
            dirs: d
                .get_array("d")
                .map_err(|_| Fallback::Defer)?
                .iter()
                .map(|b| b.as_bool().ok_or(Fallback::Defer))
                .collect::<R<Vec<bool>>>()?,
            items: d
                .get_array("v")
                .map_err(|_| Fallback::Defer)?
                .iter()
                .map(|pair| match pair {
                    Bson::Array(p) if p.len() == 2 => match (&p[0], &p[1]) {
                        (Bson::Array(keys), out) => Ok((keys.clone(), out.clone())),
                        _ => Err(Fallback::Defer),
                    },
                    _ => Err(Fallback::Defer),
                })
                .collect::<R<Vec<_>>>()?,
            mem: 0,
        },
        _ => return Err(Fallback::Defer),
    })
}

/// Fold `other`, a later partial state of the same accumulator, into
/// `into` (mongod's `process(..., merging = true)`).
fn merge_acc(into: &mut Acc, other: Acc) -> R<()> {
    match (into, other) {
        (Acc::Sum(a), Acc::Sum(b)) => {
            let taken = std::mem::replace(a, Num::zero());
            *a = merge_num(taken, b)?;
        }
        (Acc::Count(a), Acc::Count(b)) => *a += b,
        (Acc::Avg(a), Acc::Avg(b)) => {
            *a = match (a.take(), b) {
                (Some((n1, c1)), Some((n2, c2))) => Some((merge_num(n1, n2)?, c1 + c2)),
                (x, y) => x.or(y),
            }
        }
        (Acc::Min(a), Acc::Min(Some(b))) => update_extreme(a, b, std::cmp::Ordering::Less)?,
        (Acc::Max(a), Acc::Max(Some(b))) => update_extreme(a, b, std::cmp::Ordering::Greater)?,
        (Acc::Min(_), Acc::Min(None)) | (Acc::Max(_), Acc::Max(None)) => {}
        (Acc::First(a), Acc::First(b)) => {
            if a.is_none() {
                *a = b;
            }
        }
        (Acc::Last(a), Acc::Last(b)) => {
            if b.is_some() {
                *a = b;
            }
        }
        (Acc::Push(a), Acc::Push(b)) => {
            for v in b.items {
                a.push(v)?;
            }
        }
        (Acc::AddToSet(a), Acc::AddToSet(b)) => {
            for v in b.items {
                a.add(v)?;
            }
        }
        (Acc::ConcatArrays(a), Acc::ConcatArrays(b)) => a.concat(b.items)?,
        (Acc::SetUnion(a), Acc::SetUnion(b)) => a.union(b.items)?,
        (Acc::MergeObjects(a), Acc::MergeObjects(b)) => {
            for (k, v) in b {
                a.insert(k, v);
            }
        }
        (Acc::StdDev { values: a, .. }, Acc::StdDev { values: b, .. }) => a.extend(b),
        (
            Acc::Percentile {
                ps, values, digest, ..
            },
            Acc::Percentile {
                ps: ps2,
                values: v2,
                digest: mut d2,
                ..
            },
        ) => {
            if ps.is_none() {
                *ps = ps2;
            }
            values.extend(v2);
            d2.serialize();
            digest.merge_digest(&d2);
        }
        (
            Acc::NElem { n, vals, .. },
            Acc::NElem {
                n: n2, vals: v2, ..
            },
        ) => {
            if n.is_none() {
                *n = n2;
            }
            vals.extend(v2);
        }
        (
            Acc::TopN { n, dirs, items, .. },
            Acc::TopN {
                n: n2,
                dirs: d2,
                items: i2,
                ..
            },
        ) => {
            if n.is_none() {
                *n = n2;
            }
            if dirs.is_empty() {
                *dirs = d2;
            }
            items.extend(i2);
        }
        _ => return Err(Fallback::Defer),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use bson::{bson, doc, Bson, Document};

    use crate::memlimit::{self, Budgets};

    /// The states mongod 8.2.11 spilled for these groups (2026-11-18).
    #[test]
    fn a_percentile_spills_mongods_tdigest() {
        let inf = f64::INFINITY;
        let cases: [(Vec<f64>, Vec<f64>); 5] = [
            (
                vec![inf, -inf, inf, 3.0, 1.0],
                vec![1.0, 2.0, 1.0, 3.0, 1.0, 1.0, 1.0, 3.0],
            ),
            (vec![], vec![0.0, 0.0, f64::MAX, f64::MIN_POSITIVE]),
            (vec![-inf], vec![1.0, 0.0, f64::MAX, f64::MIN_POSITIVE]),
            (
                vec![5.0, 5.0, 2.0],
                vec![0.0, 0.0, 2.0, 5.0, 1.0, 2.0, 1.0, 5.0, 1.0, 5.0],
            ),
            (vec![0.0], vec![0.0, 0.0, 0.0, f64::MIN_POSITIVE, 1.0, 0.0]),
        ];
        for (values, want) in cases {
            let mut digest = crate::tdigest::TDigest::new();
            for v in values {
                digest.incorporate(v);
            }
            assert_eq!(digest.serialize(), want);
            // Read back into a fresh digest, it writes the same state.
            let mut back = crate::tdigest::TDigest::new();
            back.combine(&want).unwrap();
            assert_eq!(back.serialize(), want);
        }
    }

    fn docs(n: i32) -> Vec<Document> {
        (0..n)
            .map(|i| {
                doc! {
                    "_id": i,
                    "k": (i * 7) % 23,
                    "v": f64::from(i) / 3.0,
                    "n": i64::from(i),
                    "d": Bson::Decimal128(format!("{i}.5").parse().unwrap()),
                    "s": format!("{i:04}").repeat(25),
                    "o": { format!("f{}", i % 3): i },
                }
            })
            .collect()
    }

    fn group(
        budget: usize,
        allow: bool,
        sbe: bool,
    ) -> Result<Vec<Document>, crate::fallback::Fallback> {
        let spec = bson!({
            "_id": "$k",
            "sum": {"$sum": "$v"}, "sumInt": {"$sum": "$_id"}, "one": {"$sum": 1},
            "dec": {"$sum": "$d"}, "avg": {"$avg": "$n"}, "count": {"$count": {}},
            "min": {"$min": "$s"}, "max": {"$max": "$v"},
            "first": {"$first": "$_id"}, "last": {"$last": "$_id"},
            "push": {"$push": "$_id"}, "set": {"$addToSet": "$s"},
            "merged": {"$mergeObjects": "$o"}, "sd": {"$stdDevPop": "$v"},
            "firstN": {"$firstN": {"n": 2, "input": "$_id"}},
            "top": {"$topN": {"n": 2, "sortBy": {"v": -1}, "output": "$_id"}},
            "med": {"$median": {"input": "$v", "method": "approximate"}},
            "cat": {"$concatArrays": {"$ifNull": [["$_id"], []]}},
        });
        let budgets = Budgets {
            group: budget,
            sbe_group: budget,
            ..Default::default()
        };
        let _b = memlimit::with_budgets(budgets);
        let _d = memlimit::allow_disk_use(allow);
        let _e = crate::sbe::enter(sbe);
        crate::group::group_stage(&spec, &docs(400), &crate::vars::Vars::new())
    }

    fn by_key(mut out: Vec<Document>) -> Vec<Document> {
        out.sort_by(|a, b| crate::order::cmp(a.get("_id").unwrap(), b.get("_id").unwrap()));
        out
    }

    #[test]
    fn a_spilled_group_gives_the_same_groups_in_key_order() {
        for sbe in [false, true] {
            memlimit::reset_report();
            let whole = group(memlimit::MAX_BYTES, true, sbe).unwrap();
            assert_eq!(memlimit::report(), memlimit::SpillReport::default());
            let spilled = group(20_000, true, sbe).unwrap();
            let report = memlimit::report();
            assert!(report.used_disk && report.group_spills > 1, "{report:?}");
            // Same groups, every accumulator merged to the same answer --
            // but a classic `$stdDevPop`, which mongod merges by the parallel
            // algorithm from each run's Welford state, to its last digits.
            let mut whole = by_key(whole);
            let mut merged = spilled.clone();
            if !sbe {
                for (w, m) in whole.iter_mut().zip(merged.iter_mut()) {
                    let (a, b) = (w.get_f64("sd").unwrap(), m.get_f64("sd").unwrap());
                    assert!((a - b).abs() <= a.abs() * 1e-13, "{a} {b}");
                    w.insert("sd", 0.0);
                    m.insert("sd", 0.0);
                }
            }
            assert_eq!(whole, merged, "sbe: {sbe}");
            // In key order, as mongod returns a spilled group.
            let keys: Vec<i32> = spilled.iter().map(|d| d.get_i32("_id").unwrap()).collect();
            assert_eq!(keys, (0..23).collect::<Vec<_>>());
        }
    }

    /// The records of a classic spill are mongod's (RM-325): the key as a
    /// `Value` -- a compound `_id`'s fields as an array, a missing one
    /// missing -- then each accumulator's `getValue(toBeMerged)`: a sum's
    /// `[nonDecimalTotalType, sum, addend]`, a `$push`'s array, a `$first`
    /// of a missing field the missing value.
    #[test]
    fn a_classic_spill_writes_mongods_sorter_records_and_merges_them() {
        use super::{spill, IdShape, Merged, Spills};
        use crate::group::{Acc, Capped, Num};
        use crate::spill_file;

        let _e = crate::sbe::enter(false);
        let shape = IdShape::Fields(vec!["a".into(), "b".into()]);
        let run = |n: i32, s: &str| {
            let mut push = Capped::default();
            push.push(Bson::String(s.into())).unwrap();
            vec![
                Acc::Sum(Num::zero().add(&Bson::Int32(n)).unwrap()),
                Acc::Push(push),
                Acc::First(Some(None)),
            ]
        };
        let mut spills = Spills::default();
        spill(
            vec![bson!({"b": 2})],
            vec![run(5, "x")],
            &mut spills,
            100,
            &shape,
        )
        .unwrap();
        spill(
            vec![bson!({"b": 2})],
            vec![run(3, "y")],
            &mut spills,
            100,
            &shape,
        )
        .unwrap();

        let mut input = spill_file::Reader::open(&spills.runs[0].path).unwrap();
        let (key, states) = input
            .record(|at| Ok((spill_file::read_parts(at)?, spill_file::read_parts(at)?)))
            .unwrap();
        assert_eq!(key, vec![None, Some(Bson::Int32(2))]);
        assert_eq!(
            states,
            vec![Some(bson!([16, 5.0, 0.0])), Some(bson!(["x"])), None]
        );

        let (sum, push, first) = (bson!("$a"), bson!("$s"), bson!("$zz"));
        let accs = [
            ("t", "$sum", sum),
            ("p", "$push", push),
            ("f", "$first", first),
        ]
        .map(|(field, op, arg)| (field.to_string(), op.to_string(), arg))
        .to_vec();
        let mut merged = Merged::of(spills, accs, shape, &crate::vars::Vars::new()).unwrap();
        let mut out = Vec::new();
        while let Some(d) = merged.next().unwrap() {
            out.push(d);
        }
        assert_eq!(
            out,
            vec![doc! {"_id": {"b": 2}, "t": 8, "p": ["x", "y"], "f": null}]
        );
    }

    #[test]
    fn a_group_over_budget_without_disk_is_292_in_its_engines_words() {
        let classic = group(20_000, false, false).unwrap_err();
        assert_eq!(
            classic.as_mongo(),
            Some((
                292,
                "Exceeded memory limit for $group, but didn't allow external sort. Pass \
                 allowDiskUse:true to opt in."
            ))
        );
        let sbe = group(20_000, false, true).unwrap_err();
        assert_eq!(
            sbe.as_mongo(),
            Some((
                292,
                "Exceeded memory limit for $group, but didn't allow external spilling; pass \
                 allowDiskUse:true to opt in"
            ))
        );
    }

    /// With a spill engine handed in, an SBE `$group` spills every run to
    /// ONE table of it, reads the runs back from it by record id, reports
    /// the table's size, and drops it at the end (RM-612).
    #[test]
    fn an_sbe_group_spills_to_the_spill_engine_handed_in() {
        use crate::spill_table::{SpillTable, SpillTables};
        use std::collections::BTreeMap;
        use std::sync::{Arc, Mutex};
        #[derive(Default)]
        struct Seen {
            rows: BTreeMap<i64, Vec<u8>>,
            tables: usize,
            dropped: usize,
        }
        struct Engine(Arc<Mutex<Seen>>);
        struct Table(Arc<Mutex<Seen>>);
        impl SpillTables for Engine {
            fn create(&self) -> Result<Box<dyn SpillTable>, String> {
                self.0.lock().unwrap().tables += 1;
                Ok(Box::new(Table(self.0.clone())))
            }
            fn unwritten(&self) -> Result<u64, String> {
                Ok(0)
            }
        }
        impl SpillTable for Table {
            fn insert(&mut self, records: &[(i64, Vec<u8>)]) -> Result<(), String> {
                let mut seen = self.0.lock().unwrap();
                for (id, b) in records {
                    assert!(seen.rows.insert(*id, b.clone()).is_none(), "id {id} twice");
                }
                Ok(())
            }
            fn read(&self, first: i64, count: usize) -> Result<Vec<Vec<u8>>, String> {
                let seen = self.0.lock().unwrap();
                Ok((first..first + count as i64)
                    .map(|i| seen.rows[&i].clone())
                    .collect())
            }
            fn storage_size(&self) -> Result<i64, String> {
                Ok(4096)
            }
            fn truncate(&mut self) -> Result<(), String> {
                self.0.lock().unwrap().rows.clear();
                Ok(())
            }
            fn drop_table(self: Box<Self>) -> Result<(), String> {
                self.0.lock().unwrap().dropped += 1;
                Ok(())
            }
        }
        let spec = bson!({"_id": "$_id", "p": {"$push": "$s"}, "t": {"$sum": "$n"}});
        let input: Vec<Document> = (0..300)
            .map(|i| doc! {"_id": i, "s": "x".repeat(1000), "n": i64::from(i)})
            .collect();
        let expected = {
            let _e = crate::sbe::enter(true);
            crate::group::group_stage(&spec, &input, &crate::vars::Vars::new()).unwrap()
        };
        let seen = Arc::new(Mutex::new(Seen::default()));
        let (out, report) = memlimit::captured(|| {
            let _b = memlimit::with_budgets(Budgets {
                sbe_group: 50_000,
                ..Default::default()
            });
            let _e = crate::sbe::enter(true);
            let _t = crate::spill_table::with_tables(Some(Arc::new(Engine(seen.clone()))));
            crate::group::group_stage(&spec, &input, &crate::vars::Vars::new()).unwrap()
        });
        let mut sorted = expected;
        sorted.sort_by_key(|d| d.get_i32("_id").unwrap());
        assert_eq!(out, sorted);
        let seen = seen.lock().unwrap();
        assert_eq!((seen.tables, seen.dropped), (1, 1));
        assert_eq!(
            seen.rows.keys().copied().collect::<Vec<_>>(),
            (1..=300).collect::<Vec<_>>()
        );
        assert!(report.group_spills > 1, "{report:?}");
        assert_eq!(report.group_spilled_records, 300);
        assert_eq!(report.group_spilled_data_storage_size, 4096);
    }

    #[test]
    fn a_constant_key_is_never_spilled_in_sbe() {
        let spec = bson!({"_id": null, "p": {"$push": "$s"}});
        let budgets = Budgets {
            group: 1_000,
            sbe_group: 1_000,
            ..Default::default()
        };
        let _b = memlimit::with_budgets(budgets);
        let _d = memlimit::allow_disk_use(false);
        {
            let _e = crate::sbe::enter(true);
            let out =
                crate::group::group_stage(&spec, &docs(50), &crate::vars::Vars::new()).unwrap();
            assert_eq!(out[0].get_array("p").unwrap().len(), 50);
        }
        // The classic engine counts it, and refuses.
        assert!(crate::group::group_stage(&spec, &docs(50), &crate::vars::Vars::new()).is_err());
    }

    #[test]
    fn one_array_past_its_budget_is_146_in_its_engines_words() {
        let spec = bson!({"_id": null, "p": {"$push": "$s"}});
        let budgets = Budgets {
            push: 1_000,
            ..Default::default()
        };
        let _b = memlimit::with_budgets(budgets);
        {
            // SBE: each 100-byte string is 114; the ninth would reach 1000.
            let _e = crate::sbe::enter(true);
            let e =
                crate::group::group_stage(&spec, &docs(50), &crate::vars::Vars::new()).unwrap_err();
            assert_eq!(
                e.as_mongo(),
                Some((
                    146,
                    "Used too much memory for a single array. Memory limit: 1000 bytes. The \
                     array contains 8 elements and is of size 912 bytes. The element being \
                     added has size 114 bytes."
                ))
            );
        }
        let e = crate::group::group_stage(&spec, &docs(50), &crate::vars::Vars::new()).unwrap_err();
        assert_eq!(
            e.as_mongo(),
            Some((
                146,
                "$push used too much memory and cannot spill to disk. Memory limit: 1000 bytes"
            ))
        );
    }

    #[test]
    fn a_whole_partition_window_over_budget_without_disk_is_5643011() {
        let spec = bson!({"sortBy": {"_id": 1}, "output": {"t": {"$sum": "$v"}}});
        let run = |budget: usize, allow: bool, rest: &[Bson]| {
            let budgets = Budgets {
                window_fields: budget,
                ..Default::default()
            };
            let _b = memlimit::with_budgets(budgets);
            let _d = memlimit::allow_disk_use(allow);
            let mut pipeline = vec![Bson::Document(doc! {"$setWindowFields": spec.clone()})];
            pipeline.extend_from_slice(rest);
            crate::aggregate::apply_pipeline(docs(20), &pipeline, &crate::vars::Vars::new(), None)
        };
        let e = run(1_000, false, &[]).unwrap_err();
        assert_eq!(e.as_mongo().map(|(c, _)| c), Some(5643011));
        // With disk, mongod spills the cache: it runs.
        assert_eq!(run(1_000, true, &[]).unwrap().len(), 20);
        // Only `_id` and `v` are cached when the stages after need `_id`
        // alone: 20 x (27 + 104) bytes fits in 3000.
        let out = run(
            3_000,
            false,
            &[Bson::Document(doc! {"$project": {"_id": 1}})],
        )
        .unwrap();
        assert_eq!(out.len(), 20);
        assert_eq!(out[0], doc! {"_id": 0});
    }
}

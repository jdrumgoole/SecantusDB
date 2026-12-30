//! What each stage of a plan counts, run a row at a time: a collection's
//! rows are not all held for it, as [`Stage::run`] holds them.

use super::expr::{Expr, Slot, Value};
use super::stage::{eval, eval_failing, in_range, refuses_sort, Counted, Key, Row, Stage};
use bson::{Bson, Document};
use std::collections::{BTreeMap, BTreeSet};

/// One stage of a plan with no joins, and what it has counted.
struct Op<'a> {
    stage: &'a Stage,
    /// Which of a projection's or a group's expressions a count above goes
    /// by; the others are carried along and are not worked out.
    live: Vec<usize>,
    returned: i64,
    tested: i64,
    groups: BTreeMap<Key, Vec<Value>>,
}

fn read(live: &mut BTreeSet<Slot>, e: &Expr) {
    super::gen_expression::walk(e, &mut |e| {
        if let Expr::Slot(s) = e {
            live.insert(*s);
        }
    });
}

/// The stages from the scan up, and the slots the scan fills. `None`: one of
/// them has to be run whole.
fn ops(root: &Stage) -> Option<(Vec<Op<'_>>, BTreeSet<Slot>)> {
    let mut live: BTreeSet<Slot> = BTreeSet::new();
    // Whether a group above gathers what the order of its rows decides.
    let mut ordered = false;
    let (mut out, mut at) = (Vec::new(), root);
    loop {
        let mut kept = Vec::new();
        match at {
            Stage::Scan { .. } => {}
            Stage::Filter { predicate, .. } => read(&mut live, predicate),
            Stage::Project { binds, .. } => {
                for (i, (slot, e)) in binds.iter().enumerate().rev() {
                    // A sort key is refused for parallel arrays, read or not.
                    let mut fails = false;
                    super::gen_expression::walk(e, &mut |e| {
                        fails |= matches!(e, Expr::Func("fail" | "generateSortKey", _));
                    });
                    if fails || live.contains(slot) {
                        read(&mut live, e);
                        kept.push(i);
                    }
                }
                kept.reverse();
            }
            Stage::Sort { limit: None, .. } if !ordered && !refuses_sort() => {}
            Stage::Group { keys, aggs, .. } => {
                let above = std::mem::take(&mut live);
                for (i, agg) in aggs.iter().enumerate() {
                    if above.contains(&agg.slot) {
                        kept.push(i);
                        if let Some(arg) = &agg.arg {
                            read(&mut live, arg);
                        }
                    }
                }
                ordered = !kept.is_empty();
                live.extend(keys);
            }
            _ => return None,
        }
        out.push(Op {
            stage: at,
            live: kept,
            returned: 0,
            tested: 0,
            groups: BTreeMap::new(),
        });
        match at.input() {
            Some(input) => at = input,
            None => break,
        }
    }
    out.reverse();
    Some((out, live))
}

/// `row` through `ops`, as far as it goes; `None`: an expression failed.
fn feed(ops: &mut [Op<'_>], mut row: Row) -> Option<()> {
    for op in ops {
        match op.stage {
            Stage::Filter { predicate, .. } => {
                op.tested += 1;
                if eval(predicate, &row) != Some(Bson::Boolean(true)) {
                    return Some(());
                }
            }
            Stage::Project { binds, .. } => {
                for &i in &op.live {
                    let (slot, e) = &binds[i];
                    let v = eval_failing(e, &row).ok()?;
                    row.insert(*slot, v);
                }
            }
            Stage::Group { keys, aggs, .. } => {
                let key = Key(keys.iter().map(|k| row.get(k).cloned().flatten()).collect());
                let states = op
                    .groups
                    .entry(key)
                    .or_insert_with(|| vec![None; op.live.len()]);
                for (state, &i) in states.iter_mut().zip(&op.live) {
                    let v = aggs[i].arg.as_ref().and_then(|a| eval(a, &row));
                    *state = aggs[i].func.step(state.take(), v);
                }
                return Some(());
            }
            _ => {}
        }
        op.returned += 1;
    }
    Some(())
}

/// What `root` run to its end over `docs` counts. `None` where it is to be
/// run whole: over a join or a limit, or to say where an expression failed.
pub(super) fn tally(root: &Stage, docs: &[Document]) -> Option<Counted> {
    let (mut ops, live) = ops(root)?;
    let Stage::Scan {
        record,
        record_id,
        fields,
        range,
        ..
    } = ops.first()?.stage
    else {
        return None;
    };
    let short = secantus_core::process_memory::exhausted_often;
    let inside = |d: &&Document| range.as_ref().is_none_or(|(_, _, r)| in_range(d, r));
    for (i, d) in docs.iter().filter(inside).enumerate() {
        if short() {
            // The command is refused for it, whatever this comes to.
            break;
        }
        let mut row = Row::new();
        if live.contains(record) {
            row.insert(*record, Some(Bson::Document(d.clone())));
        }
        if live.contains(record_id) {
            row.insert(*record_id, Some(Bson::Int64(i as i64 + 1)));
        }
        for (name, slot) in fields.iter().filter(|(_, slot)| live.contains(slot)) {
            row.insert(*slot, d.get(name).cloned());
        }
        feed(&mut ops, row)?;
    }
    for at in 1..ops.len() {
        let (below, above) = ops.split_at_mut(at + 1);
        let op = &mut below[at];
        let Stage::Group { keys, aggs, .. } = op.stage else {
            continue;
        };
        for (key, states) in std::mem::take(&mut op.groups) {
            if short() {
                break;
            }
            op.returned += 1;
            let mut row: Row = keys.iter().copied().zip(key.0).collect();
            row.extend(op.live.iter().map(|&i| aggs[i].slot).zip(states));
            feed(above, row)?;
        }
    }
    let mut counted: Option<Box<Counted>> = None;
    for op in ops {
        counted = Some(Box::new(Counted {
            returned: op.returned,
            tested: op.tested,
            reads: match op.stage {
                Stage::Scan { .. } => op.returned,
                _ => 0,
            },
            eof: true,
            input: counted,
            ..Counted::default()
        }));
    }
    counted.map(|c| *c)
}

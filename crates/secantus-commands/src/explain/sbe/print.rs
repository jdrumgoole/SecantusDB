//! mongod's SBE debug printer (`exec/sbe/util/debug_print.cpp`): the text
//! of `slotBasedPlan.stages` and of the expressions `executionStats` lists.
//!
//! The printer lays out a stream of tokens. Each token is followed by a
//! space, except where the printer asks for none; `if` blocks start on a
//! new line, indented one level (four spaces) deeper than the line they
//! belong to, and close with a new line back at that line's indent.

use super::expr::{BinOp, Expr};
use super::stage::{Counted, Stage};
use bson::{Bson, Document};

/// Text being laid out, and the indent of the line it is on.
struct Out {
    text: String,
    indent: usize,
    /// Nothing written since the last new line: a separator is dropped.
    fresh: bool,
}

impl Out {
    fn new() -> Self {
        Out {
            text: String::new(),
            indent: 0,
            fresh: false,
        }
    }

    /// Text whose lines start `level` indents in, as a stage at that depth
    /// of a plan prints its expressions.
    fn at(level: usize) -> Self {
        Out {
            text: String::new(),
            indent: level,
            fresh: false,
        }
    }

    fn push(&mut self, s: &str) {
        // A `,` or `)` that starts a line takes back the last column of the
        // indent, where the printer removes the space before it.
        if self.fresh && s.starts_with([',', ')']) && self.text.ends_with(' ') {
            self.text.pop();
        }
        self.text.push_str(s);
        self.fresh = false;
    }

    /// The space after a token, which a new line takes the place of.
    fn space(&mut self) {
        if !self.fresh {
            self.push(" ");
        }
    }

    /// A new line; on a line that is still fresh, that line re-indented
    /// instead, as mongod prints a nested `if` (`else if ...` ends both
    /// blocks on one line; RM-693).
    fn newline(&mut self) {
        let here = self.text.len() - self.text.rfind('\n').map_or(0, |i| i + 1);
        if self.fresh && here != self.indent * 4 {
            let start = self.text.rfind('\n').map_or(0, |i| i + 1);
            self.text.truncate(start);
        } else {
            self.text.push('\n');
        }
        for _ in 0..self.indent {
            self.text.push_str("    ");
        }
        self.fresh = true;
    }
}

/// The bytes of a string or a regex's pattern that a constant prints.
const CONSTANT_BYTES: usize = 160;

/// Whether a constant of `s` prints as text: one cut in the middle of a
/// character is not UTF-8 (mongod sends it all the same).
pub(super) fn prints_as_text(s: &str) -> bool {
    s.len() <= CONSTANT_BYTES || s.is_char_boundary(CONSTANT_BYTES)
}

/// `s` as a constant prints it, and whether it was cut: its first 160 bytes
/// (measured 8.2.11, 2026-11-30: 160 bytes print whole, 161 do not).
/// The bounds an `ixscan_generic` prints: in quotes, and cut to 160
/// characters followed by an ellipsis when longer (measured 8.2.11, RM-827:
/// a bounds string of 160 is whole, of 161 is its first 160 and `"...`).
fn shown_bounds(bounds: &str) -> String {
    const SHOWN: usize = 160;
    match bounds.char_indices().nth(SHOWN) {
        Some((at, _)) => format!("\"{}\"...", &bounds[..at]),
        None => format!("\"{bounds}\""),
    }
}

fn cut(s: &str) -> (&str, bool) {
    if s.len() <= CONSTANT_BYTES || !prints_as_text(s) {
        return (s, false);
    }
    (&s[..CONSTANT_BYTES], true)
}

/// A constant as the printer writes it.
fn constant(v: &Option<Bson>) -> String {
    match v {
        None => "Nothing".to_string(),
        Some(Bson::Null) => "null".to_string(),
        Some(Bson::Boolean(b)) => b.to_string(),
        Some(Bson::Int32(n)) => n.to_string(),
        Some(Bson::Int64(n)) => format!("{n}ll"),
        Some(Bson::Undefined) => "undefined".to_string(),
        Some(Bson::Double(d)) => format!("{}L", g17(*d)),
        // Written as it is, with no escaping (`value_printer.cpp`).
        Some(Bson::String(s)) => match cut(s) {
            (s, false) => format!("\"{s}\""),
            (s, true) => format!("\"{s}\"..."),
        },
        Some(Bson::RegularExpression(re)) => {
            let (pattern, was_cut) = cut(&re.pattern);
            let more = if was_cut { " ... " } else { "" };
            format!("/{pattern}{more}/{}", re.options)
        }
        Some(v @ (Bson::Document(_) | Bson::Array(_))) => container(v, 1),
        Some(other) => other.to_string(),
    }
}

/// How many elements or fields, and how many levels, a printed container
/// shows before `...` (`PrintOptions::kDefaultArrayObjectOrNestingMaxDepth`).
const CONTAINER_DEPTH: usize = 10;

/// A document or an array as `ValuePrinter::writeObjectToStream` and
/// `writeArrayToStream` write it (r8.2.11, `value_printer.cpp`): `{"c" : 1}`
/// and `[1, 2]`, ten elements and ten levels at most, then `...`. The
/// depth is the printer's: a container element raises it for the rest of
/// the loop, its siblings' included.
fn container(v: &Bson, mut depth: usize) -> String {
    let (open, close, items): (char, char, Vec<(Option<&str>, &Bson)>) = match v {
        Bson::Array(a) => ('[', ']', a.iter().map(|e| (None, e)).collect()),
        Bson::Document(d) => (
            '{',
            '}',
            d.iter().map(|(k, e)| (Some(k.as_str()), e)).collect(),
        ),
        _ => unreachable!("a container is printed"),
    };
    let mut out = String::from(open);
    let mut truncate = true;
    let mut iter = 0;
    if !items.is_empty() {
        let mut at = 0;
        while iter < CONTAINER_DEPTH && depth < CONTAINER_DEPTH {
            let (name, e) = items[at];
            if let Some(name) = name {
                out.push_str(&format!("\"{name}\" : "));
            }
            if matches!(e, Bson::Document(_) | Bson::Array(_)) {
                depth += 1;
            }
            out.push_str(&match e {
                Bson::Document(_) | Bson::Array(_) => container(e, depth),
                other => constant(&Some(other.clone())),
            });
            at += 1;
            if at == items.len() {
                truncate = false;
                break;
            }
            out.push_str(", ");
            iter += 1;
        }
        if truncate || depth > CONTAINER_DEPTH {
            out.push_str("...");
        }
    }
    out.push(close);
    out
}

/// A double as a `std::stringstream` at `max_digits10` (17) precision
/// writes it: C's `%.17g`.
fn g17(d: f64) -> String {
    gp(d, 17)
}

/// A double as C's `%.<prec>g` writes it.
fn gp(d: f64, prec: usize) -> String {
    if d.is_nan() {
        return "nan".into();
    }
    if d.is_infinite() {
        return if d > 0.0 { "inf".into() } else { "-inf".into() };
    }
    if d == 0.0 {
        return if d.is_sign_negative() {
            "-0".into()
        } else {
            "0".into()
        };
    }
    let sci = format!("{d:.*e}", prec - 1);
    let (mantissa, exp) = sci.split_once('e').unwrap_or((&sci, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    let trim = |t: &str| -> String {
        if t.contains('.') {
            t.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            t.to_string()
        }
    };
    if !(-4..prec as i32).contains(&exp) {
        let sign = if exp < 0 { '-' } else { '+' };
        format!("{}e{sign}{:02}", trim(mantissa), exp.abs())
    } else {
        let decimals = (prec as i32 - 1 - exp).max(0) as usize;
        trim(&format!("{d:.decimals$}"))
    }
}

fn expr(e: &Expr, out: &mut Out) {
    match e {
        Expr::Slot(s) => out.push(&format!("s{s}")),
        Expr::Local { frame, moved } => {
            if *moved {
                out.push(&format!("move(l{frame}.0)"));
            } else {
                out.push(&format!("l{frame}.0"));
            }
        }
        Expr::Const(v) => out.push(&constant(v)),
        Expr::Int64(n) => out.push(&format!("{n}ll")),
        // Its pattern whole, however long.
        Expr::Pcre(re) => out.push(&format!("PcreRegex(/{}/{})", re.pattern, re.options)),
        Expr::Func(name, args) => {
            out.push(name);
            out.push("(");
            for (i, a) in args.iter().enumerate() {
                if i > 0 {
                    out.push(", ");
                }
                expr(a, out);
            }
            out.push(")");
        }
        Expr::Bin(op, l, r) => {
            out.push("(");
            expr(l, out);
            out.space();
            out.push(op_text(*op));
            out.push(" ");
            expr(r, out);
            out.push(")");
        }
        Expr::Collated(op, slot, l, r) => {
            out.push("(");
            expr(l, out);
            out.space();
            out.push(op_text(*op));
            out.push(&format!("[s{slot}] "));
            expr(r, out);
            out.push(")");
        }
        Expr::Not(e) => {
            out.push("!(");
            expr(e, out);
            out.push(")");
        }
        Expr::If(c, t, f) => {
            out.indent += 1;
            out.newline();
            out.push("if ");
            expr(c, out);
            out.space();
            out.newline();
            out.push("then ");
            expr(t, out);
            out.space();
            out.newline();
            out.push("else ");
            expr(f, out);
            out.space();
            out.indent -= 1;
            out.newline();
        }
        Expr::Let { frame, bind, body } => {
            out.indent += 1;
            out.newline();
            out.push("let [");
            out.indent += 1;
            out.newline();
            out.push(&format!("l{frame}.0 = "));
            expr(bind, out);
            out.space();
            out.indent -= 1;
            out.newline();
            out.push("]");
            out.space();
            out.newline();
            out.push("in ");
            expr(body, out);
            out.space();
            out.indent -= 1;
            out.newline();
        }
        Expr::Lambda { frame, body } => {
            out.push(&format!("lambda(l{frame}.0) {{ "));
            expr(body, out);
            out.space();
            out.push("}");
        }
        Expr::TypeMatch(e, mask) => {
            out.push("typeMatch(");
            expr(e, out);
            // The mask is an int32: MaxKey's bit is its sign.
            out.push(&format!(", {})", *mask as i32));
        }
        Expr::ConvertInt32(e) => {
            out.push("convert ( ");
            expr(e, out);
            out.push(", int32)");
        }
        Expr::ConvertInt64(e) => {
            out.push("convert ( ");
            expr(e, out);
            out.push(", int64)");
        }
        Expr::InList(s, _) => out.push(&format!("s{s}")),
        Expr::ObjSpec { fields, open, top } => {
            let spec = obj_spec(fields, *open);
            if *top {
                out.push(&format!("MakeObjSpec({spec}, 0)"));
            } else {
                out.push(&format!("MakeObjSpec({spec})"));
            }
        }
        Expr::AddSpec { fields, added } => {
            let mut next = 0;
            let names = add_spec_fields(fields, added, "", &mut next);
            out.push(&format!("MakeObjSpec([{names}], Closed, NewObj, 0)"));
        }
        Expr::SortSpec(keys) => {
            let parts: Vec<String> = keys
                .iter()
                .map(|(f, desc)| format!("\"{f}\" : {}", if *desc { -1 } else { 1 }))
                .collect();
            out.push(&format!("SortSpec({{{}}})", parts.join(", ")));
        }
        Expr::SetSpec(names) => {
            // A dotted name is an object per component (measured 8.2.11,
            // RM-827): `z.y` is `z = MakeObj([y = Set(0)], Open, NewObj, 0)`.
            let sets: Vec<String> = names
                .iter()
                .enumerate()
                .map(|(i, n)| {
                    let mut parts = n.rsplit('.');
                    let leaf = parts.next().unwrap_or_default();
                    parts.fold(format!("{leaf} = Set({i})"), |inner, outer| {
                        format!("{outer} = MakeObj([{inner}], Open, NewObj, 0)")
                    })
                })
                .collect();
            out.push(&format!(
                "MakeObjSpec([{}], Open, NewObj, 0)",
                sets.join(", ")
            ));
        }
    }
}

/// An `InList` as the plan's environment prints it: `InList(1 "b" 2.5)`,
/// its values as the command gave them. `None` for a value this printer
/// is not known to write as mongod does.
pub(super) fn in_list(values: &[Bson]) -> Option<String> {
    let mut parts = Vec::with_capacity(values.len());
    for v in values {
        parts.push(list_value(v)?);
    }
    Some(format!("InList({})", parts.join(" ")))
}

/// One `InList` value (measured 8.2.11: `2.0 1.5 3 -0.0 1e+20 "a b"`,
/// an int64 with no suffix, a double with a point or an exponent).
pub(super) fn list_value(v: &Bson) -> Option<String> {
    Some(match v {
        // A document or an array as `BSONElement::toString(false)` writes
        // it (measured 8.2.11): `{ c: 2.0, d: [ 1, "x" ] }`.
        Bson::Document(_) | Bson::Array(_) => nested_text(v)?,
        Bson::Null => "null".to_string(),
        Bson::Boolean(b) => b.to_string(),
        Bson::Int32(n) => n.to_string(),
        Bson::Int64(n) => n.to_string(),
        Bson::Double(d) if d.is_finite() => {
            let text = g17(*d);
            // Written alike at any precision: six significant digits or
            // fewer (what was measured).
            let mantissa = text.split('e').next().unwrap_or(&text);
            let digits = mantissa
                .trim_start_matches('-')
                .replace('.', "")
                .trim_start_matches('0')
                .trim_end_matches('0')
                .len();
            if digits > 6 {
                return None;
            }
            if text.contains(['.', 'e']) {
                text
            } else {
                format!("{text}.0")
            }
        }
        Bson::String(s) if !s.contains(['"', '\\']) && !s.chars().any(char::is_control) => {
            // 160 bytes or more print as the first 150 and `...` (measured
            // 8.2.11, 2026-11-30).
            if s.len() < 160 {
                format!("\"{s}\"")
            } else {
                format!("\"{}...\"", s.get(..150)?)
            }
        }
        _ => return None,
    })
}

/// A value inside a document or an array of an `InList`, as
/// `BSONObj::toString` writes it: names unquoted, `, ` between members,
/// a double with `.0` when whole and at most sixteen digits.
fn nested_text(v: &Bson) -> Option<String> {
    Some(match v {
        Bson::Document(d) if d.is_empty() => "{}".to_string(),
        Bson::Document(d) => {
            let mut parts = Vec::with_capacity(d.len());
            for (k, e) in d {
                if k.is_empty() || k.contains(['"', '\\']) || k.chars().any(char::is_control) {
                    return None;
                }
                parts.push(format!("{k}: {}", nested_text(e)?));
            }
            format!("{{ {} }}", parts.join(", "))
        }
        Bson::Array(a) if a.is_empty() => "[]".to_string(),
        Bson::Array(a) => {
            let parts: Option<Vec<String>> = a.iter().map(nested_text).collect();
            format!("[ {} ]", parts?.join(", "))
        }
        Bson::Double(d) if d.is_finite() => {
            let text = gp(*d, 16);
            if text.contains(['.', 'e']) {
                text
            } else {
                format!("{text}.0")
            }
        }
        Bson::Null | Bson::Boolean(_) | Bson::Int32(_) | Bson::Int64(_) => list_value(v)?,
        Bson::String(s) if s.len() < 150 => list_value(v)?,
        _ => return None,
    })
}

fn op_text(op: BinOp) -> &'static str {
    match op {
        BinOp::FillEmpty => "?:",
        BinOp::Eq => "==",
        BinOp::Neq => "!=",
        BinOp::Lt => "<",
        BinOp::Lte => "<=",
        BinOp::Gt => ">",
        BinOp::Gte => ">=",
        BinOp::Div => "/",
        BinOp::LogicOr => "||",
        BinOp::LogicAnd => "&&",
        BinOp::Cmp3w => "<=>",
        BinOp::Add => "+",
        BinOp::Mul => "*",
        BinOp::Sub => "-",
    }
}

/// An expression's text, as a stage line prints it at the top.
#[cfg(test)]
pub(super) fn expression(e: &Expr) -> String {
    expression_at(e, 0)
}

/// An expression's text in a stage line `level` indents deep: its lines
/// start there, and a closing line sits one column short of the indent.
fn expression_at(e: &Expr, level: usize) -> String {
    let mut out = Out::at(level);
    expr(e, &mut out);
    if out.fresh && level > 0 {
        out.text.pop();
    }
    out.text
}

/// An expression's text as `executionStats` lists it: with the separator
/// after its last token, unless that ended a line.
pub(super) fn listed(e: &Expr) -> String {
    let mut out = Out::new();
    expr(e, &mut out);
    out.space();
    out.text
}

fn slots(list: &[u32]) -> String {
    list.iter()
        .map(|s| format!("s{s}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// One line of a stage at `level` indents.
fn push(lines: &mut Vec<String>, level: usize, text: String) {
    lines.push(format!("{}{text}", "    ".repeat(level)));
}

/// One stage's line, then the lines of the stages under it.
fn stage(st: &Stage, level: usize, lines: &mut Vec<String>) {
    match st {
        Stage::IxSeek {
            node,
            record_id,
            low,
            high,
            index,
            uuid,
            fetch,
            columns,
            keys,
        } => push(
            lines,
            level,
            format!(
                "[{node}] ixseek {} {} {} @\"{uuid}\" @\"{index}\" {} ",
                key_string(low),
                key_string(high),
                entry_slots(*record_id, *fetch, columns),
                !keys.backward,
            ),
        ),
        Stage::IxScanGeneric {
            node,
            record_id,
            bounds,
            index,
            uuid,
            fetch,
            columns,
            keys,
            ..
        } => push(
            lines,
            level,
            format!(
                "[{node}] ixscan_generic IndexBounds({}) {} @\"{uuid}\" @\"{index}\" {} ",
                shown_bounds(bounds),
                entry_slots(*record_id, *fetch, columns),
                !keys.backward,
            ),
        ),
        Stage::IxSeekBounds {
            node,
            low,
            high,
            record_id,
            fetch,
            columns,
            index,
            uuid,
            local,
        } => push(
            lines,
            level,
            format!(
                "[{node}] ixseek s{low} s{high} {} @\"{uuid}\" @\"{index}\" {} ",
                entry_slots(*record_id, *fetch, columns),
                !local.as_ref().is_some_and(|l| l.keys.backward)
            ),
        ),
        Stage::UniqueRoaring { node, slot, input } => {
            push(lines, level, format!("[{node}] unique_roaring s{slot} "));
            stage(input, level, lines);
        }
        Stage::Seek {
            node,
            seek_record_id,
            record,
            record_id,
            snapshot,
            ident,
            key,
            key_pattern,
            fields,
            uuid,
        } => {
            let fields: Vec<String> = fields.iter().map(|(n, s)| format!("s{s} = {n}")).collect();
            push(lines, level, format!(
                "[{node}] seek s{seek_record_id} s{record} s{record_id} s{snapshot} s{ident} s{key} s{key_pattern} none none [{}] @\"{uuid}\" true false ",
                fields.join(", ")
            ));
        }
        Stage::Scan {
            node,
            record,
            record_id,
            fields,
            uuid,
            range,
            forward,
        } => {
            let fields: Vec<String> = fields.iter().map(|(n, s)| format!("s{s} = {n}")).collect();
            let ends = match range {
                Some((lo, hi, _)) => format!("s{lo} s{hi}"),
                None => "none none".to_string(),
            };
            push(lines, level, format!(
                "[{node}] scan s{record} s{record_id} none none none none {ends} [{}] @\"{uuid}\" {forward} false ",
                fields.join(", ")
            ));
        }
        Stage::Filter {
            node,
            predicate,
            input,
        } => {
            push(
                lines,
                level,
                format!("[{node}] filter {{{}}} ", expression_at(predicate, level)),
            );
            stage(input, level, lines);
        }
        Stage::LimitSkip {
            node,
            limit,
            skip,
            input,
        } => {
            let slot =
                |a: &Option<(u32, i64)>| a.map_or("none".to_string(), |(s, _)| format!("s{s}"));
            match skip {
                None => push(lines, level, format!("[{node}] limit {} ", slot(limit))),
                Some(_) => push(
                    lines,
                    level,
                    format!("[{node}] limitskip {} {} ", slot(limit), slot(skip)),
                ),
            }
            stage(input, level, lines);
        }
        Stage::Project { node, binds, input } => {
            let binds: Vec<String> = binds
                .iter()
                .map(|(s, e)| format!("s{s} = {}", expression_at(e, level)))
                .collect();
            push(
                lines,
                level,
                format!("[{node}] project [{}] ", binds.join(", ")),
            );
            stage(input, level, lines);
        }
        Stage::Sort {
            node,
            keys,
            outputs,
            limit,
            limit_expr,
            input,
        } => {
            let slots_of: Vec<u32> = keys.iter().map(|(s, _)| *s).collect();
            let dirs: Vec<&str> = keys
                .iter()
                .map(|(_, d)| if *d { "desc" } else { "asc" })
                .collect();
            let mut line = format!(
                "[{node}] sort [{}] [{}] [{}] ",
                slots(&slots_of),
                dirs.join(", "),
                slots(outputs)
            );
            if let Some(e) = limit_expr {
                line.push_str(&expression_at(e, level));
            } else if let Some((s, _)) = limit {
                line.push_str(&format!("s{s} "));
            }
            push(lines, level, line);
            stage(input, level, lines);
        }
        Stage::Group {
            node,
            keys,
            aggs,
            input,
        } => {
            let mut line = format!("[{node}] group [{}] [", slots(keys));
            let accs: Vec<String> = aggs
                .iter()
                .map(|a| format!("s{} = {}", a.slot, expression_at(&a.call(), level)))
                .collect();
            line.push_str(&accs.join(", "));
            line.push_str("] ");
            if !aggs.is_empty() {
                let spills: Vec<u32> = aggs.iter().map(|a| a.spill).collect();
                let merging: Vec<String> = aggs
                    .iter()
                    .map(|a| expression_at(&a.merging, level))
                    .collect();
                line.push_str(&format!(
                    "spillSlots[{}] mergingExprs[{}] ",
                    slots(&spills),
                    merging.join(", ")
                ));
            }
            push(lines, level, line);
            stage(input, level, lines);
        }
        Stage::Coscan { node } => push(lines, level, format!("[{node}] coscan ")),
        Stage::LimitLit { node, limit, input } => {
            push(lines, level, format!("[{node}] limit {limit}ll "));
            stage(input, level, lines);
        }
        Stage::Unwind {
            node,
            input_slot,
            out,
            index,
            preserve,
            input,
        } => {
            push(
                lines,
                level,
                format!("[{node}] unwind s{out} s{index} s{input_slot} {preserve} "),
            );
            stage(input, level, lines);
        }
        Stage::Branch {
            node,
            predicate,
            then_slots,
            else_slots,
            outputs,
            then_,
            else_,
        } => {
            push(
                lines,
                level,
                format!(
                    "[{node}] branch {{{}}} [{}] ",
                    expression_at(predicate, level),
                    slots(outputs)
                ),
            );
            let mark = lines.len();
            stage(then_, level, lines);
            if let Some(first) = lines.get_mut(mark) {
                let (pad, rest) = first.split_at(level * 4);
                *first = format!("{pad}[{}] {rest}", slots(then_slots));
            }
            lines.push(" ".repeat(level * 4));
            let mark = lines.len();
            stage(else_, level, lines);
            if let Some(first) = lines.get_mut(mark) {
                let (pad, rest) = first.split_at(level * 4);
                *first = format!("{pad}[{}] {rest}", slots(else_slots));
            }
        }
        Stage::SMerge {
            node,
            desc,
            outputs,
            inputs,
        } => {
            let dirs: Vec<&str> = desc
                .iter()
                .map(|d| if *d { "desc" } else { "asc" })
                .collect();
            push(
                lines,
                level,
                format!(
                    "[{node}] smerge [{}] [{}] [",
                    slots(outputs),
                    dirs.join(", ")
                ),
            );
            let last = inputs.len().saturating_sub(1);
            for (i, input) in inputs.iter().enumerate() {
                let mark = lines.len();
                stage(&input.input, level + 1, lines);
                let pad = (level + 1) * 4;
                if let Some(first) = lines.get_mut(mark) {
                    let (blank, rest) = first.split_at(pad);
                    *first = format!(
                        "{blank}[{}] [{}] {rest}",
                        slots(&input.keys),
                        slots(&input.vals)
                    );
                }
                if i != last {
                    if let Some(end) = lines.last_mut() {
                        end.push_str(", ");
                    }
                }
            }
            lines.push(format!("{}] ", " ".repeat((level * 4).saturating_sub(1))));
        }
        Stage::Union {
            node,
            inputs,
            outputs,
        } => {
            push(
                lines,
                level,
                format!("[{node}] union [{}] ", slots(outputs)),
            );
            for (i, (slots_of, input)) in inputs.iter().enumerate() {
                push(
                    lines,
                    level + 1,
                    format!("branch{i} [{}] ", slots(slots_of)),
                );
                stage(input, level + 2, lines);
            }
        }
        Stage::Nlj {
            node,
            projects,
            correlated,
            outer,
            inner,
        }
        | Stage::IndexJoin {
            node,
            projects,
            correlated,
            outer,
            inner,
            ..
        } => {
            push(
                lines,
                level,
                format!(
                    "[{node}] nlj inner [{}] [{}] ",
                    slots(projects),
                    slots(correlated)
                ),
            );
            push(lines, level + 1, "left ".to_string());
            stage(outer, level + 2, lines);
            push(lines, level + 1, "right ".to_string());
            stage(inner, level + 2, lines);
        }
        Stage::HashLookup {
            node,
            outer_key,
            inner_key,
            inner_value,
            out,
            outer,
            inner,
            collator,
            ..
        } => {
            let collator = collator.map_or(String::new(), |c| format!("s{c} "));
            push(
                lines,
                level,
                format!("[{node}] hash_lookup [s{out} = addToArray(s{inner_value})] {collator}"),
            );
            push(lines, level + 1, format!("outer s{outer_key} "));
            stage(outer, level + 2, lines);
            push(
                lines,
                level + 1,
                format!("inner s{inner_key} s{inner_value} "),
            );
            stage(inner, level + 2, lines);
        }
    }
}

/// The environment's array of the seek intervals of an index scan
/// (RM-831): `[{"l" : KS(..), "h" : KS(..)}, ...]`. The first eight are
/// written out, the ninth is `{...}` and any more are one `...` (measured
/// 8.2.11, 2 to 20 intervals and 1,000, RM-827).
pub(super) fn seek_intervals(intervals: &[(Vec<u8>, Vec<u8>)]) -> String {
    let mut parts: Vec<String> = intervals
        .iter()
        .take(8)
        .map(|(l, h)| format!("{{\"l\" : {}, \"h\" : {}}}", key_string(l), key_string(h)))
        .collect();
    if intervals.len() > 8 {
        parts.push("{...}".to_string());
    }
    if intervals.len() > 9 {
        parts.push("...".to_string());
    }
    format!("[{}]", parts.join(", "))
}

/// A seek key as `debugPrint` prints a KeyString: `KS(` and its bytes in
/// upper-case hex, cut to 80 bytes and `...` (measured 8.2.11, in the plan
/// text, its environment and `executionStats` alike, RM-827).
fn key_string(bytes: &[u8]) -> String {
    let hex: String = bytes.iter().take(80).map(|b| format!("{b:02X}")).collect();
    let more = if bytes.len() > 80 { "..." } else { "" };
    format!("KS({hex}{more})")
}

/// A clustered collection's RecordId constant as the environment prints
/// it: `RecordId(` and the KeyString of the `_id` (no TypeBits, no end
/// byte) in lower-case hex (measured, mongod 8.2.11). `None` for an end a
/// scan leaves open, whose printing was not measured.
pub(super) fn record_id(v: &Bson) -> Option<String> {
    use secantus_core::keystring::{Builder, Ordering, Version};
    if matches!(v, Bson::MinKey | Bson::MaxKey) {
        return None;
    }
    let mut b = Builder::new(Version::V1, Ordering::all_ascending());
    b.append_bson_element(v).ok()?;
    let hex: String = b.buffer().iter().map(|b| format!("{b:02x}")).collect();
    Some(format!("RecordId({hex})"))
}

/// Whether a stage in the tree prints its inputs as indented blocks.
fn has_blocks(st: &Stage) -> bool {
    matches!(
        st,
        Stage::HashLookup { .. }
            | Stage::Nlj { .. }
            | Stage::IndexJoin { .. }
            | Stage::Branch { .. }
            | Stage::Union { .. }
    ) || st.inputs().into_iter().any(has_blocks)
}

/// `slotBasedPlan.stages`.
pub(super) fn stages(root: &Stage) -> String {
    let mut lines = Vec::new();
    stage(root, 0, &mut lines);
    // A stage with blocks under it (a join, a branch, a union) ends the
    // text with the new line that closes the last block.
    let mut text = lines.join("\n");
    if has_blocks(root) {
        text.push('\n');
    }
    text
}

/// What the scans and seeks under a join read: its `totalDocsExamined`,
/// `totalKeysExamined`, `collectionScans`, `collectionSeeks`,
/// `indexSeeks` and `indexesUsed`.
#[derive(Default)]
struct Tally {
    docs: i64,
    keys: i64,
    scans: i64,
    seeks: i64,
    index_seeks: i64,
    indexes: Vec<String>,
}

fn tally(stage: &Stage, counted: &Counted, t: &mut Tally) {
    match stage {
        Stage::Scan { .. } => {
            t.docs += counted.reads;
            t.scans += counted.opens.unwrap_or(1);
        }
        // A seek of each fetched document (RM-695).
        Stage::Seek { .. } => {
            t.docs += counted.reads;
            t.seeks += counted.reads;
        }
        Stage::IxSeek { index, .. } | Stage::IxSeekBounds { index, .. } => {
            t.keys += counted.keys;
            t.index_seeks += counted.seeks;
            t.indexes.push(index.clone());
        }
        // Its seeks past the gaps are not counted as index seeks (measured
        // 8.2.11: `indexSeeks: 1` over `seeks: 2`, RM-861).
        Stage::IxScanGeneric { index, .. } => {
            t.keys += counted.keys;
            t.index_seeks += counted.opens.unwrap_or(1);
            t.indexes.push(index.clone());
        }
        _ => {}
    }
    for (input, below) in stage.inputs().into_iter().zip(counted.children()) {
        tally(input, below, t);
    }
}

/// The scan statistics a join stage lists first.
fn join_stats(stage: &Stage, counted: &Counted, out: &mut Document) {
    let mut t = Tally::default();
    tally(stage, counted, &mut t);
    out.insert("totalDocsExamined", super::number(t.docs));
    out.insert("totalKeysExamined", super::number(t.keys));
    out.insert("collectionScans", super::number(t.scans));
    out.insert("collectionSeeks", super::number(t.seeks));
    out.insert("indexScans", 0_i32);
    out.insert("indexSeeks", super::number(t.index_seeks));
    let used: Vec<Bson> = t.indexes.into_iter().map(Bson::String).collect();
    out.insert("indexesUsed", used);
}

/// The slots an `ixseek` reads each entry into, as it prints them: the
/// key's, the record id's, the snapshot id's and the index ident's, then
/// each key field's and its place in the key.
fn entry_slots(record_id: u32, fetch: Option<(u32, u32, u32)>, columns: &[(usize, u32)]) -> String {
    let opt = |s: Option<u32>| s.map_or("none".to_string(), |s| format!("s{s}"));
    let columns: Vec<String> = columns
        .iter()
        .map(|(at, slot)| format!("s{slot} = {at}"))
        .collect();
    format!(
        "{} s{record_id} {} {} [{}]",
        opt(fetch.map(|f| f.0)),
        opt(fetch.map(|f| f.1)),
        opt(fetch.map(|f| f.2)),
        columns.join(", "),
    )
}

/// What an `ixseek`'s statistics say before its seek keys.
fn entry_stats(
    index: &str,
    record_id: u32,
    fetch: Option<(u32, u32, u32)>,
    columns: &[(usize, u32)],
    counted: &Counted,
    out: &mut Document,
) {
    out.insert("indexName", index);
    out.insert("keysExamined", super::number(counted.keys));
    out.insert("seeks", super::number(counted.seeks));
    out.insert("numReads", super::number(counted.reads));
    if let Some((key, _, _)) = fetch {
        out.insert("indexKeySlot", super::number(key as i64));
    }
    out.insert("recordIdSlot", super::number(record_id as i64));
    if let Some((_, snapshot, ident)) = fetch {
        out.insert("snapshotIdSlot", super::number(snapshot as i64));
        out.insert("indexIdentSlot", super::number(ident as i64));
    }
    let slots: Vec<Bson> = columns
        .iter()
        .map(|(_, slot)| super::number(*slot as i64))
        .collect();
    out.insert("outputSlots", slots);
    // `indexKeysToInclude`: a bitset of the key fields read into slots, an
    // index's 32 at most, the first one last.
    let included = columns.iter().fold(0_u32, |bits, (at, _)| bits | 1 << at);
    out.insert("indexKeysToInclude", format!("{included:032b}"));
}

/// The fields `executionStats` adds for each kind of stage.
pub(super) fn specific_stats(st: &Stage, counted: &Counted, out: &mut Document) {
    match st {
        Stage::IxSeek {
            record_id,
            low,
            high,
            index,
            fetch,
            columns,
            ..
        } => {
            entry_stats(index, *record_id, *fetch, columns, counted, out);
            out.insert("seekKeyLow", format!("{} ", key_string(low)));
            out.insert("seekKeyHigh", format!("{} ", key_string(high)));
        }
        Stage::IxScanGeneric {
            record_id,
            index,
            fetch,
            columns,
            ..
        } => {
            entry_stats(index, *record_id, *fetch, columns, counted, out);
            // After `numReads` (measured 8.2.11).
            let mut ordered = Document::new();
            for (k, v) in std::mem::take(out) {
                let after_reads = k == "numReads";
                ordered.insert(k, v);
                // Left out when no key's check was skipped (measured 8.2.11,
                // `{$nin: [1, 3]}`).
                if after_reads && counted.key_check_skipped > 0 {
                    ordered.insert("keyCheckSkipped", super::number(counted.key_check_skipped));
                }
            }
            *out = ordered;
        }
        Stage::IxSeekBounds {
            low,
            high,
            record_id,
            fetch,
            columns,
            index,
            ..
        } => {
            entry_stats(index, *record_id, *fetch, columns, counted, out);
            out.insert("seekKeyLow", format!("s{low} "));
            out.insert("seekKeyHigh", format!("s{high} "));
        }
        Stage::UniqueRoaring { slot, .. } => {
            out.insert("dupsTested", super::number(counted.dups_tested));
            out.insert("dupsDropped", super::number(counted.dups_dropped));
            // An int64, unlike the other stages' slots (mongod 8.2.11).
            out.insert("keySlot", Bson::Int64(i64::from(*slot)));
        }
        Stage::Seek {
            seek_record_id,
            record,
            record_id,
            snapshot,
            ident,
            key,
            key_pattern,
            fields,
            ..
        } => {
            out.insert("numReads", super::number(counted.reads));
            out.insert("recordSlot", super::number(*record as i64));
            out.insert("recordIdSlot", super::number(*record_id as i64));
            out.insert("seekRecordIdSlot", super::number(*seek_record_id as i64));
            out.insert("snapshotIdSlot", super::number(*snapshot as i64));
            out.insert("indexIdentSlot", super::number(*ident as i64));
            out.insert("indexKeySlot", super::number(*key as i64));
            out.insert("indexKeyPatternSlot", super::number(*key_pattern as i64));
            let names: Vec<Bson> = fields
                .iter()
                .map(|(n, _)| Bson::String(n.clone()))
                .collect();
            let slots: Vec<Bson> = fields.iter().map(|(_, s)| Bson::Int64(*s as i64)).collect();
            out.insert("scanFieldNames", names);
            out.insert("scanFieldSlots", slots);
        }
        Stage::Scan {
            record,
            record_id,
            fields,
            range,
            ..
        } => {
            out.insert("numReads", super::number(counted.reads));
            out.insert("recordSlot", super::number(*record as i64));
            out.insert("recordIdSlot", super::number(*record_id as i64));
            if let Some((lo, hi, _)) = range {
                out.insert("minRecordIdSlot", super::number(*lo as i64));
                out.insert("maxRecordIdSlot", super::number(*hi as i64));
            }
            let names: Vec<Bson> = fields
                .iter()
                .map(|(n, _)| Bson::String(n.clone()))
                .collect();
            let slots: Vec<Bson> = fields.iter().map(|(_, s)| Bson::Int64(*s as i64)).collect();
            out.insert("scanFieldNames", names);
            out.insert("scanFieldSlots", slots);
        }
        Stage::Filter { predicate, .. } => {
            out.insert("numTested", super::number(counted.tested));
            out.insert("filter", listed(predicate));
        }
        Stage::LimitSkip { limit, skip, .. } => {
            if let Some((_, n)) = limit {
                out.insert("limit", super::number(*n));
            }
            if let Some((_, n)) = skip {
                out.insert("skip", super::number(*n));
            }
        }
        Stage::Project { binds, .. } => {
            let mut p = Document::new();
            for (s, e) in binds {
                p.insert(s.to_string(), listed(e));
            }
            out.insert("projections", p);
        }
        Stage::Sort { keys, outputs, .. } => {
            // `SortStats`: the in-memory sort mongod runs under its default
            // 100 MiB limit, never spilling here.
            out.insert("memLimit", 104_857_600_i32);
            out.insert("totalDataSizeSorted", 0_i32);
            out.insert("usedDisk", false);
            out.insert("spills", 0_i32);
            out.insert("spilledDataStorageSize", 0_i32);
            out.insert("spilledBytes", 0_i32);
            out.insert("spilledRecords", 0_i32);
            let mut order = Document::new();
            for (s, d) in keys {
                order.insert(s.to_string(), if *d { "desc" } else { "asc" });
            }
            out.insert("orderBySlots", order);
            let outs: Vec<Bson> = outputs.iter().map(|s| Bson::Int64(*s as i64)).collect();
            out.insert("outputSlots", outs);
        }
        Stage::Coscan { .. } => {}
        Stage::LimitLit { limit, .. } => {
            // A limit that was never opened reports no amount.
            if counted.opens != Some(0) {
                out.insert("limit", super::number(*limit));
            }
        }
        Stage::Unwind {
            input_slot,
            out: out_slot,
            index,
            preserve,
            ..
        } => {
            out.insert("inputSlot", super::number(*input_slot as i64));
            out.insert("outSlot", super::number(*out_slot as i64));
            out.insert("outIndexSlot", super::number(*index as i64));
            out.insert("preserveNullAndEmptyArrays", i32::from(*preserve));
        }
        Stage::Branch {
            predicate,
            then_slots,
            else_slots,
            outputs,
            ..
        } => {
            let list =
                |v: &[u32]| -> Vec<Bson> { v.iter().map(|s| Bson::Int64(*s as i64)).collect() };
            out.insert("numTested", super::number(counted.tested));
            out.insert("thenBranchOpens", super::number(counted.then_opens));
            let closes = |i: usize| counted.kids.get(i).and_then(|k| k.closes).unwrap_or(0);
            out.insert("thenBranchCloses", super::number(closes(0)));
            out.insert("elseBranchOpens", super::number(counted.else_opens));
            out.insert("elseBranchCloses", super::number(closes(1)));
            out.insert("filter", listed(predicate));
            out.insert("thenSlots", list(then_slots));
            out.insert("elseSlots", list(else_slots));
            out.insert("outputSlots", list(outputs));
        }
        Stage::SMerge {
            desc,
            outputs,
            inputs,
            ..
        } => {
            let list =
                |v: Vec<u32>| -> Vec<Bson> { v.iter().map(|s| Bson::Int64(*s as i64)).collect() };
            let mut keys = Vec::new();
            for input in inputs {
                for (slot, d) in input.keys.iter().zip(desc) {
                    let mut one = Document::new();
                    one.insert(slot.to_string(), if *d { "desc" } else { "asc" });
                    keys.push(Bson::Document(one));
                }
            }
            out.insert("inputKeySlots", keys);
            out.insert(
                "inputValSlots",
                list(inputs.iter().flat_map(|i| i.vals.iter().copied()).collect()),
            );
            out.insert("outputSlots", list(outputs.clone()));
        }
        Stage::Union {
            inputs, outputs, ..
        } => {
            let list =
                |v: Vec<u32>| -> Vec<Bson> { v.iter().map(|s| Bson::Int64(*s as i64)).collect() };
            out.insert(
                "inputSlots",
                list(inputs.iter().flat_map(|(s, _)| s.iter().copied()).collect()),
            );
            out.insert("outputSlots", list(outputs.clone()));
        }
        Stage::Nlj {
            projects,
            correlated,
            ..
        }
        | Stage::IndexJoin {
            projects,
            correlated,
            ..
        } => {
            let list =
                |v: &[u32]| -> Vec<Bson> { v.iter().map(|s| Bson::Int64(*s as i64)).collect() };
            join_stats(st, counted, out);
            out.insert("innerOpens", super::number(counted.inner_opens));
            out.insert("innerCloses", super::number(counted.inner_closes));
            out.insert("outerProjects", list(projects));
            out.insert("outerCorrelated", list(correlated));
        }
        Stage::HashLookup { .. } => {
            join_stats(st, counted, out);
            out.insert("usedDisk", false);
            out.insert("spills", 0_i32);
            out.insert("spilledRecords", 0_i32);
            out.insert("spilledBytes", 0_i32);
            out.insert("spilledDataStorageSize", 0_i32);
        }
        Stage::Group { keys, aggs, .. } => {
            let keys: Vec<Bson> = keys.iter().map(|s| Bson::Int64(*s as i64)).collect();
            out.insert("groupBySlots", keys);
            if !aggs.is_empty() {
                let mut exprs = Document::new();
                let mut init = Document::new();
                let mut merging = Document::new();
                for a in aggs {
                    exprs.insert(a.slot.to_string(), listed(&a.call()));
                    init.insert(a.slot.to_string(), Bson::Null);
                    merging.insert(a.spill.to_string(), listed(&a.merging));
                }
                exprs.insert("initExprs", init);
                out.insert("expressions", exprs);
                out.insert("mergingExprs", merging);
            }
            out.insert("usedDisk", false);
            out.insert("spills", 0_i32);
            out.insert("spilledBytes", 0_i32);
            out.insert("spilledRecords", 0_i32);
            out.insert("spilledDataStorageSize", 0_i32);
        }
    }
}

/// A `MakeObjSpec`'s fields and shape, `[d = MakeObj([e], Closed,
/// RetNothing), y], Closed, RetNothing`, a path's inner levels nested.
fn obj_spec(fields: &[super::expr::SpecField], open: bool) -> String {
    let (shape, ret) = if open {
        ("Open", "RetInput")
    } else {
        ("Closed", "RetNothing")
    };
    let names: Vec<String> = fields.iter().map(|f| spec_field(f, open)).collect();
    format!("[{}], {shape}, {ret}", names.join(", "))
}

/// The fields of an `AddSpec` level as `MakeObjSpec::toString` prints them
/// (r8.2.11, `makeobj_spec.cpp`): an added leaf `name = Add(n)`, a level
/// below `name = MakeObj([...], Closed)` (its `NewObj` shows only on the
/// top level, with the depth). `buildMakeObjSpecImpl` numbers the args of
/// the levels below first, then this level's own, so a path's leaves come
/// before the top-level fields printed ahead of it (RM-10076). `added` names
/// the leaves by their dotted path.
fn add_spec_fields(
    fields: &[super::expr::SpecField],
    added: &[String],
    prefix: &str,
    next: &mut usize,
) -> String {
    let path = |name: &str| format!("{prefix}{name}");
    let mut text: Vec<Option<String>> = vec![None; fields.len()];
    for (i, f) in fields.iter().enumerate() {
        if let Some(sub) = &f.sub {
            let below = format!("{}.", path(&f.name));
            // A level that adds nothing is a kept path as `obj_spec` prints it.
            if !added.iter().any(|a| a.starts_with(&below)) {
                text[i] = Some(spec_field(f, false));
                continue;
            }
            let inner = add_spec_fields(sub, added, &below, next);
            text[i] = Some(format!("{} = MakeObj([{inner}], Closed)", f.name));
        }
    }
    for (i, f) in fields.iter().enumerate() {
        if f.sub.is_none() {
            text[i] = Some(match added.iter().any(|a| *a == path(&f.name)) {
                true => {
                    *next += 1;
                    format!("{} = Add({})", f.name, *next - 1)
                }
                false => f.name.clone(),
            });
        }
    }
    text.into_iter().flatten().collect::<Vec<_>>().join(", ")
}

/// One field of a spec: its name, with the next level's spec for a path.
fn spec_field(f: &super::expr::SpecField, open: bool) -> String {
    match &f.sub {
        None => f.name.clone(),
        Some(sub) => format!("{} = MakeObj({})", f.name, obj_spec(sub, open)),
    }
}

#[cfg(test)]
mod tests {
    use super::{constant, g17, list_value, shown_bounds};
    use bson::{doc, Bson};

    /// mongod 8.2.11 prints an `ixscan_generic`'s bounds whole up to 160
    /// characters and cut to 160, then `"...`, past that (RM-827).
    #[test]
    fn long_bounds_are_cut_at_160_characters() {
        assert_eq!(shown_bounds("b"), "\"b\"");
        assert_eq!(
            shown_bounds(&"x".repeat(160)),
            format!("\"{}\"", "x".repeat(160))
        );
        assert_eq!(
            shown_bounds(&"x".repeat(161)),
            format!("\"{}\"...", "x".repeat(160))
        );
    }

    /// What mongod 8.2.11 prints for a document or an array constant
    /// (`ValuePrinter`, measured 2026-12-17, RM-1087): ten members and ten
    /// levels at most, then `...`.
    #[test]
    fn containers_print_as_the_value_printer_writes_them() {
        let text = |v: Bson| constant(&Some(v));
        assert_eq!(text(Bson::Document(doc! { "c": 1 })), r#"{"c" : 1}"#);
        assert_eq!(text(Bson::Array(vec![1.into(), 2.into()])), "[1, 2]");
        assert_eq!(text(Bson::Document(doc! {})), "{}");
        assert_eq!(text(Bson::Array(vec![])), "[]");
        assert_eq!(
            text(Bson::Document(doc! { "x": {}, "y": [] })),
            r#"{"x" : {}, "y" : []}"#
        );
        assert_eq!(
            text(Bson::Array(vec![
                1.0.into(),
                2.5.into(),
                1e20.into(),
                0.1.into(),
                (-0.0).into(),
            ])),
            "[1L, 2.5L, 1e+20L, 0.10000000000000001L, -0L]"
        );
        assert_eq!(
            text(Bson::Array(vec![true.into(), Bson::Null, false.into()])),
            "[true, null, false]"
        );
        assert_eq!(
            text(Bson::Array((1..=13).map(Bson::Int32).collect())),
            "[1, 2, 3, 4, 5, 6, 7, 8, 9, 10, ...]"
        );
        let mut deep = Bson::Int32(1);
        for _ in 0..11 {
            deep = Bson::Array(vec![deep]);
        }
        assert_eq!(text(deep), "[[[[[[[[[[...]]]]]]]]]]");
    }

    /// An `InList` member is `BSONElement::toString(false)`: names bare,
    /// `, ` between members, a double with `.0` when whole.
    #[test]
    fn in_list_members_print_as_bson_elements() {
        let text = |v: Bson| list_value(&v);
        assert_eq!(
            text(Bson::Document(doc! { "c": 2.0, "d": 1.5 })).as_deref(),
            Some("{ c: 2.0, d: 1.5 }")
        );
        assert_eq!(
            text(Bson::Document(
                doc! { "c": true, "d": Bson::Null, "e": [1, 2, [3]], "f": {} }
            ))
            .as_deref(),
            Some("{ c: true, d: null, e: [ 1, 2, [ 3 ] ], f: {} }")
        );
        assert_eq!(
            text(Bson::Array(vec![1.into(), 2.5.into(), "x".into()])).as_deref(),
            Some(r#"[ 1, 2.5, "x" ]"#)
        );
        assert_eq!(
            text(Bson::Document(doc! { "c": 123_456_789.123 })).as_deref(),
            Some("{ c: 123456789.123 }")
        );
        assert_eq!(text(Bson::Array(vec![])).as_deref(), Some("[]"));
    }

    /// What mongod 8.2.11 prints for a double constant, less its `L`.
    #[test]
    fn doubles_print_at_17_digits() {
        for (d, text) in [
            (1.5, "1.5"),
            (1.0, "1"),
            (0.1, "0.10000000000000001"),
            (1e20, "1e+20"),
            (2.0, "2"),
            (-0.5, "-0.5"),
            (1e-5, "1.0000000000000001e-05"),
            (123456.0, "123456"),
        ] {
            assert_eq!(g17(d), text, "{d}");
        }
    }
}

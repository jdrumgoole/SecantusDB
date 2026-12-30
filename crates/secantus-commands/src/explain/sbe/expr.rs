//! SBE expressions (`exec/sbe/expressions/expression.h`): the slot
//! programs mongod 8.2.11's stage builders emit for a pushed-down `$group`
//! and the filter in front of it, printed as its `DebugPrinter` prints them and evaluated as its VM
//! evaluates them.
//!
//! A value is `Option<Bson>`: `None` is SBE's `Nothing` (a missing field),
//! which is not `null`.

use bson::{Bson, Document};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

/// One SBE value; `None` is `Nothing`.
pub(crate) type Value = Option<Bson>;

/// A slot id (`sN`).
pub(crate) type Slot = u32;

/// `EPrimBinary`'s operators that the builders here emit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum BinOp {
    FillEmpty,
    Eq,
    /// `!=`.
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Div,
    LogicOr,
    LogicAnd,
    /// `<=>`: the three-way comparison, an int32 -1, 0 or 1.
    Cmp3w,
    /// `+`.
    Add,
    /// `*`.
    Mul,
    /// `-`.
    Sub,
}

/// A compiled regex constant and what it prints.
#[derive(Clone)]
pub(crate) struct PcreRegex {
    pub pattern: String,
    /// The compile flags, sorted and once each; `u` is not one.
    pub options: String,
    compiled: Arc<secantus_core::query::Pcre>,
}

impl PcreRegex {
    /// `None` for a pattern that does not compile.
    pub fn new(pattern: &str, options: &str) -> Option<PcreRegex> {
        let flags: String = ['i', 'm', 's', 'x']
            .into_iter()
            .filter(|f| options.contains(*f))
            .collect();
        Some(PcreRegex {
            compiled: Arc::new(secantus_core::query::Pcre::new(pattern, &flags)?),
            pattern: pattern.to_string(),
            options: flags,
        })
    }
}

impl std::fmt::Debug for PcreRegex {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "PcreRegex(/{}/{})", self.pattern, self.options)
    }
}

/// An SBE expression.
#[derive(Clone, Debug)]
pub(crate) enum Expr {
    /// `EVariable` over a slot: `sN`.
    Slot(Slot),
    /// `EVariable` over a frame's local: `lF.I`; `moved` prints `move(...)`.
    Local { frame: u32, moved: bool },
    /// `EConstant`.
    Const(Value),
    /// A 64-bit integer constant, which prints with mongod's `ll` suffix.
    Int64(i64),
    /// A compiled regex: `PcreRegex(/pattern/flags)`, read only by the
    /// `regexMatch` it is an argument of.
    Pcre(PcreRegex),
    /// `EFunction`: `name(args, ...)`.
    Func(&'static str, Vec<Expr>),
    /// `EPrimBinary`.
    Bin(BinOp, Box<Expr>, Box<Expr>),
    /// `EPrimBinary` comparing under the collator in a slot: `(l ==[sN]
    /// r)` (RM-1087).
    Collated(BinOp, Slot, Box<Expr>, Box<Expr>),
    /// `EPrimUnary` logical not: `!(e)`.
    Not(Box<Expr>),
    /// `EIf`.
    If(Box<Expr>, Box<Expr>, Box<Expr>),
    /// `ELambda` with one argument in frame `frame`.
    Lambda { frame: u32, body: Box<Expr> },
    /// `ETypeMatch`: `typeMatch(e, mask)`.
    TypeMatch(Box<Expr>, u32),
    /// `ENumericConvert` to int32: `convert ( e, int32)`.
    ConvertInt32(Box<Expr>),
    /// `ENumericConvert` to int64: `convert ( e, int64)`.
    ConvertInt64(Box<Expr>),
    /// A slot the plan's environment binds to an `InList` (an `$in`'s
    /// values, in the order the command gave them): prints `sN`.
    InList(Slot, Vec<Bson>),
    /// `makeBsonObj`'s spec: the fields it keeps (`Closed`, the rest
    /// dropped) or drops (`Open`, the rest kept), in the projection's order;
    /// a field with a sub-spec is a path's next level (`d = MakeObj([e],
    /// ...)`). `top`: the spec prints its trailing `, 0` (the outermost
    /// spec of the record; the single-field one over a field's slot does
    /// not).
    ObjSpec {
        fields: Vec<SpecField>,
        open: bool,
        top: bool,
    },
    /// `makeBsonObj`'s spec for an `$addFields`: the fields it sets, each
    /// from the value argument of its position, over the input object
    /// (`Open`, `NewObj`; RM-542).
    SetSpec(Vec<String>),
    /// `makeBsonObj`'s spec for a projection that keeps fields and computes
    /// others (`Closed`, `NewObj`): its fields in the projection's order,
    /// and the names of the computed ones (`z = Add(0)`), each from the
    /// value argument of its position (RM-543).
    AddSpec {
        fields: Vec<SpecField>,
        added: Vec<String>,
    },
    /// The `SortSpec` constant `generateSortKey` and `generateCheapSortKey`
    /// read the sort pattern from: `SortSpec({"d.e" : 1, "d.f" : -1})`
    /// (RM-10075).
    SortSpec(Vec<(String, bool)>),
    /// `ELocalBind`: `let [lF.0 = bind] in body`.
    Let {
        frame: u32,
        bind: Box<Expr>,
        body: Box<Expr>,
    },
}

/// The mask `typeMatch` and `fillType` take for null and undefined:
/// `getBSONTypeMask(jstNULL) | getBSONTypeMask(Undefined)`.
pub(crate) const NULLISH_MASK: u32 = 1088;

impl Expr {
    /// The `InList`s the expression reads, in the order it prints them.
    pub fn in_lists(&self) -> Vec<(Slot, Vec<Bson>)> {
        let mut out = Vec::new();
        self.collect_lists(&mut out);
        out
    }

    fn collect_lists(&self, out: &mut Vec<(Slot, Vec<Bson>)>) {
        match self {
            Expr::InList(s, values) => out.push((*s, values.clone())),
            Expr::Func(_, args) => args.iter().for_each(|a| a.collect_lists(out)),
            Expr::Bin(_, l, r) | Expr::Collated(_, _, l, r) => {
                l.collect_lists(out);
                r.collect_lists(out);
            }
            Expr::If(c, t, e) => {
                c.collect_lists(out);
                t.collect_lists(out);
                e.collect_lists(out);
            }
            Expr::Let { bind, body, .. } => {
                bind.collect_lists(out);
                body.collect_lists(out);
            }
            Expr::Not(e)
            | Expr::TypeMatch(e, _)
            | Expr::ConvertInt32(e)
            | Expr::ConvertInt64(e) => e.collect_lists(out),
            Expr::Lambda { body, .. } => body.collect_lists(out),
            Expr::Slot(_)
            | Expr::Local { .. }
            | Expr::Const(_)
            | Expr::Int64(_)
            | Expr::Pcre(_)
            | Expr::ObjSpec { .. }
            | Expr::SetSpec(_)
            | Expr::SortSpec(_)
            | Expr::AddSpec { .. } => {}
        }
    }

    /// The collator's slot a collated comparison in the expression reads.
    pub fn collator(&self) -> Option<Slot> {
        match self {
            Expr::Collated(_, s, ..) => Some(*s),
            Expr::Func(_, args) => args.iter().find_map(Expr::collator),
            Expr::Bin(_, l, r) => l.collator().or_else(|| r.collator()),
            Expr::If(c, t, e) => c
                .collator()
                .or_else(|| t.collator())
                .or_else(|| e.collator()),
            Expr::Let { bind, body, .. } => bind.collator().or_else(|| body.collator()),
            Expr::Not(e)
            | Expr::TypeMatch(e, _)
            | Expr::ConvertInt32(e)
            | Expr::ConvertInt64(e) => e.collator(),
            Expr::Lambda { body, .. } => body.collator(),
            _ => None,
        }
    }

    pub fn null() -> Expr {
        Expr::Const(Some(Bson::Null))
    }

    pub fn nothing() -> Expr {
        Expr::Const(None)
    }

    pub fn func(name: &'static str, args: Vec<Expr>) -> Expr {
        Expr::Func(name, args)
    }

    pub fn bin(op: BinOp, l: Expr, r: Expr) -> Expr {
        Expr::Bin(op, Box::new(l), Box::new(r))
    }

    pub fn fill_empty(l: Expr, r: Expr) -> Expr {
        Expr::bin(BinOp::FillEmpty, l, r)
    }

    pub fn let_(frame: u32, bind: Expr, body: Expr) -> Expr {
        Expr::Let {
            frame,
            bind: Box::new(bind),
            body: Box::new(body),
        }
    }

    pub fn local(frame: u32, moved: bool) -> Expr {
        Expr::Local { frame, moved }
    }

    pub fn if_(c: Expr, t: Expr, e: Expr) -> Expr {
        Expr::If(Box::new(c), Box::new(t), Box::new(e))
    }
}

/// The frames' locals a lambda body sees while it runs.
pub(crate) struct Env<'a> {
    pub slots: &'a dyn Fn(Slot) -> Value,
    pub locals: Vec<(u32, Value)>,
    /// The first `fail(code, message)` the expression reached, which a
    /// `project` reports as its run's error (RM-898).
    pub failed: Option<(i32, String)>,
}

impl Env<'_> {
    fn local(&self, frame: u32) -> Value {
        self.locals
            .iter()
            .rev()
            .find(|(f, _)| *f == frame)
            .and_then(|(_, v)| v.clone())
    }
}

fn is_number(v: &Bson) -> bool {
    matches!(
        v,
        Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_) | Bson::Decimal128(_)
    )
}

/// `getBSONTypeMask` of a value's type.
fn type_mask(v: &Bson) -> u32 {
    code_mask(match v {
        Bson::MinKey => -1,
        other => other.element_type() as i32,
    })
}

/// `getBSONTypeMask` of a BSON type code: MinKey (-1) is the lowest bit and
/// MaxKey (127) the highest (measured 8.2.11, 2026-11-30: 1 and
/// -2147483648).
pub(super) fn code_mask(code: i32) -> u32 {
    match code {
        -1 => 1,
        127 => 1 << 31,
        n => 1 << (n as u32 & 31),
    }
}

fn truthy(v: &Value) -> Option<bool> {
    match v {
        Some(Bson::Boolean(b)) => Some(*b),
        _ => None,
    }
}

/// Numbers as SBE's arithmetic widens them: int32 + int32 that overflows is
/// int64, an int64 overflow is a double, any double makes a double.
pub(crate) fn add(a: &Bson, b: &Bson) -> Value {
    use Bson::{Decimal128, Double, Int32, Int64};
    Some(match (a, b) {
        (Int32(x), Int32(y)) => match x.checked_add(*y) {
            Some(n) => Int32(n),
            None => Int64(*x as i64 + *y as i64),
        },
        (Int32(_) | Int64(_), Int32(_) | Int64(_)) => {
            let (x, y) = (as_i64(a)?, as_i64(b)?);
            match x.checked_add(y) {
                Some(n) => Int64(n),
                None => Double(x as f64 + y as f64),
            }
        }
        (Decimal128(_), _) | (_, Decimal128(_)) => return core_add(a, b),
        _ if is_number(a) && is_number(b) => Double(as_f64(a)? + as_f64(b)?),
        _ => return None,
    })
}

/// `$add` of two values as the expression engine adds them: a decimal, or
/// a date and a number.
fn core_add(a: &Bson, b: &Bson) -> Value {
    core_binary("$add", a, b)
}

/// `op` of two values, as the expression engine computes it.
fn core_binary(op: &str, a: &Bson, b: &Bson) -> Value {
    secantus_core::expressions::evaluate(
        &Document::new(),
        &Bson::Document(bson::doc! { op: [
            { "$literal": a.clone() }, { "$literal": b.clone() }
        ] }),
        &secantus_core::vars::Vars::new(),
    )
    .ok()
}

/// `$trunc` of a decimal, as the expression engine truncates it.
fn core_trunc(v: &Bson) -> Value {
    secantus_core::expressions::evaluate(
        &Document::new(),
        &Bson::Document(bson::doc! { "$trunc": { "$literal": v.clone() } }),
        &secantus_core::vars::Vars::new(),
    )
    .ok()
}

fn as_i64(v: &Bson) -> Option<i64> {
    match v {
        Bson::Int32(n) => Some(*n as i64),
        Bson::Int64(n) => Some(*n),
        _ => None,
    }
}

pub(crate) fn as_f64(v: &Bson) -> Option<f64> {
    match v {
        Bson::Int32(n) => Some(*n as f64),
        Bson::Int64(n) => Some(*n as f64),
        Bson::Double(d) => Some(*d),
        Bson::Decimal128(d) => d.to_string().parse().ok(),
        _ => None,
    }
}

/// How SBE's comparison operators compare two values (`genericCompare`):
/// numbers with numbers, strings with strings, and otherwise only values of
/// one type; any other pair is `Nothing`, as is a NaN against a number that
/// is not one (IEEE comparison: every ordering is false).
fn sbe_compare(op: BinOp, x: &Bson, y: &Bson) -> Value {
    let comparable = (is_number(x) && is_number(y))
        || matches!(
            (x, y),
            (
                Bson::String(_) | Bson::Symbol(_),
                Bson::String(_) | Bson::Symbol(_)
            )
        )
        || x.element_type() == y.element_type();
    if !comparable {
        return None;
    }
    let nan = |v: &Bson| is_number(v) && as_f64(v).is_some_and(f64::is_nan);
    let o = match (nan(x), nan(y)) {
        (false, false) => match (x, y) {
            (Bson::String(a) | Bson::Symbol(a), Bson::String(b) | Bson::Symbol(b)) => a.cmp(b),
            _ => secantus_core::order::cmp(x, y),
        },
        (true, true) => Ordering::Equal,
        _ => return Some(Bson::Boolean(op == BinOp::Neq)),
    };
    Some(Bson::Boolean(match op {
        BinOp::Eq => o == Ordering::Equal,
        BinOp::Lt => o == Ordering::Less,
        BinOp::Lte => o != Ordering::Greater,
        BinOp::Neq => o != Ordering::Equal,
        BinOp::Gt => o == Ordering::Greater,
        BinOp::Gte => o != Ordering::Less,
        _ => return None,
    }))
}

/// `traverseF(input, lambda, compareArray)`: whether the lambda holds of
/// the input or, when the input is an array, of any of its elements (one
/// level: an element that is itself an array is handed over whole); with
/// `compareArray`, of the array itself as well.
fn traverse_f(input: Value, whole_array: bool, apply: &mut dyn FnMut(Value) -> Value) -> Value {
    let holds = |v: Value| truthy(&v) == Some(true);
    Some(Bson::Boolean(match input {
        Some(Bson::Array(items)) => {
            items.iter().any(|item| holds(apply(Some(item.clone()))))
                || (whole_array && holds(apply(Some(Bson::Array(items)))))
        }
        other => holds(apply(other)),
    }))
}

/// BSON order between two values, `Nothing` lowest.
pub(crate) fn compare(a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        (Some(x), Some(y)) => secantus_core::order::cmp(x, y),
    }
}

/// `getField`: the field of an object, `Nothing` for anything else.
fn get_field(v: &Value, name: &str) -> Value {
    match v {
        Some(Bson::Document(d)) => d.get(name).cloned(),
        _ => None,
    }
}

/// `traverseP(input, lambda, maxDepth)`: the lambda applied to the input, or
/// to each element of an array (recursing into nested arrays while depth
/// remains), with the results that are `Nothing` left out.
fn traverse_p(input: Value, depth: Option<i64>, apply: &mut dyn FnMut(Value) -> Value) -> Value {
    match input {
        Some(Bson::Array(items)) if depth.is_none_or(|d| d > 0) => {
            let next = depth.map(|d| d - 1);
            let out: Vec<Bson> = items
                .into_iter()
                .filter_map(|item| match item {
                    Bson::Array(_) if next.is_none_or(|d| d > 0) => {
                        traverse_p(Some(item), next, apply)
                    }
                    other => apply(Some(other)),
                })
                .collect();
            Some(Bson::Array(out))
        }
        other => apply(other),
    }
}

/// `makeBsonObj(SetSpec, root, values...)`: the root with each named field
/// set to its value, a Nothing value removing it (RM-542).
fn set_fields(names: &[String], args: &[Expr], env: &mut Env<'_>) -> Value {
    let mut out = match args.get(1).map(|a| a.eval(env)) {
        Some(Some(Bson::Document(d))) => d,
        _ => Document::new(),
    };
    for (name, value) in names.iter().zip(&args[2..]) {
        match value.eval(env) {
            Some(v) => set_path(&mut out, name, v),
            None => {
                out.remove(name);
            }
        }
    }
    Some(Bson::Document(out))
}

/// `makeBsonObj(AddSpec, root, values...)`: the fields of the root the spec
/// keeps, then each computed one, a Nothing value left out (RM-543).
fn add_fields(fields: &[SpecField], added: &[String], args: &[Expr], env: &mut Env<'_>) -> Value {
    let mut out = match args.get(1).map(|a| a.eval(env)) {
        Some(Some(Bson::Document(mut d))) => {
            // A computed field replaces the root's own of its name.
            for name in added {
                d.remove(name.split('.').next().unwrap_or(name));
            }
            make_obj(fields, false, d)
        }
        _ => Document::new(),
    };
    for (name, value) in added.iter().zip(args.iter().skip(2)) {
        if let Some(v) = value.eval(env) {
            set_path(&mut out, name, v);
        }
    }
    Some(Bson::Document(out))
}

/// Sets the dotted `path` of `out` to `v`: each level under the first is a
/// `MakeObj(..., Open, NewObj, 0)`, which keeps an object's other fields
/// and replaces anything else, an array too (measured 8.2.11, RM-827).
pub(super) fn set_path(out: &mut Document, path: &str, v: Bson) {
    let Some((head, rest)) = path.split_once('.') else {
        out.insert(path, v);
        return;
    };
    if let Some(Bson::Document(inner)) = out.get_mut(head) {
        set_path(inner, rest, v);
    } else {
        let mut inner = Document::new();
        set_path(&mut inner, rest, v);
        out.insert(head, inner);
    }
}

/// `newObj` / `newBsonObj`: the named values, `Nothing` ones left out.
fn new_obj(args: &[Value]) -> Value {
    let mut out = Document::new();
    for pair in args.chunks(2) {
        if let [Some(Bson::String(name)), Some(v)] = pair {
            out.insert(name.clone(), v.clone());
        }
    }
    Some(Bson::Document(out))
}

impl Expr {
    /// Run the expression.
    pub fn eval(&self, env: &mut Env<'_>) -> Value {
        match self {
            Expr::Slot(s) => (env.slots)(*s),
            Expr::Local { frame, .. } => env.local(*frame),
            Expr::Const(v) => v.clone(),
            Expr::Int64(n) => Some(Bson::Int64(*n)),
            Expr::Let { frame, bind, body } => {
                let v = bind.eval(env);
                env.locals.push((*frame, v));
                let out = body.eval(env);
                env.locals.pop();
                out
            }
            Expr::Bin(op, l, r) => {
                let a = l.eval(env);
                match op {
                    BinOp::FillEmpty => a.or_else(|| r.eval(env)),
                    BinOp::LogicOr => match truthy(&a) {
                        Some(true) => Some(Bson::Boolean(true)),
                        Some(false) => r.eval(env),
                        None => None,
                    },
                    BinOp::LogicAnd => match truthy(&a) {
                        Some(true) => r.eval(env),
                        Some(false) => Some(Bson::Boolean(false)),
                        None => None,
                    },
                    _ => {
                        let b = r.eval(env);
                        let (Some(x), Some(y)) = (a, b) else {
                            return None;
                        };
                        match op {
                            BinOp::Cmp3w => {
                                Some(Bson::Int32(match secantus_core::order::cmp(&x, &y) {
                                    Ordering::Less => -1,
                                    Ordering::Equal => 0,
                                    Ordering::Greater => 1,
                                }))
                            }
                            BinOp::Add => match (&x, &y) {
                                (Bson::Int32(p), Bson::Int32(q)) => Some(
                                    p.checked_add(*q)
                                        .map_or(Bson::Int64(*p as i64 + *q as i64), Bson::Int32),
                                ),
                                (Bson::DateTime(_), _) | (_, Bson::DateTime(_)) => core_add(&x, &y),
                                _ => add(&x, &y),
                            },
                            BinOp::Mul => core_binary("$multiply", &x, &y),
                            BinOp::Sub => core_binary("$subtract", &x, &y),
                            BinOp::Div => {
                                let (p, q) = (as_f64(&x)?, as_f64(&y)?);
                                (q != 0.0).then(|| Bson::Double(p / q))
                            }
                            _ => sbe_compare(*op, &x, &y),
                        }
                    }
                }
            }
            Expr::Not(e) => truthy(&e.eval(env)).map(|b| Bson::Boolean(!b)),
            Expr::If(c, t, e) => match truthy(&c.eval(env)) {
                Some(true) => t.eval(env),
                _ => e.eval(env),
            },
            // A lambda evaluates only where a traversal applies it.
            Expr::Lambda { .. } => None,
            Expr::TypeMatch(e, mask) => e
                .eval(env)
                .map(|v| Bson::Boolean(type_mask(&v) & mask != 0)),
            Expr::ConvertInt32(e) => match e.eval(env)? {
                Bson::Int32(n) => Some(Bson::Int32(n)),
                Bson::Int64(n) => i32::try_from(n).ok().map(Bson::Int32),
                Bson::Double(d) if d.fract() == 0.0 && d.abs() <= i32::MAX as f64 => {
                    Some(Bson::Int32(d as i32))
                }
                _ => None,
            },
            // Lossless: Nothing for a fraction, a NaN or a value outside
            // the int64 range.
            Expr::ConvertInt64(e) => match e.eval(env)? {
                Bson::Double(d) if d.fract() != 0.0 => None,
                d @ Bson::Decimal128(_) => secantus_core::decimal_to_i64_exact(&d).map(Bson::Int64),
                v => secantus_core::query::mod_int(&v)
                    .ok()
                    .flatten()
                    .map(Bson::Int64),
            },
            Expr::InList(_, values) => Some(Bson::Array(values.clone())),
            Expr::Pcre(_) => None,
            // Read only by the `makeBsonObj` it is the spec of.
            Expr::ObjSpec { .. } | Expr::SetSpec(_) | Expr::SortSpec(_) | Expr::AddSpec { .. } => {
                None
            }
            // Not run here: the collator is not modelled.
            Expr::Collated(..) => None,
            Expr::Func(name, args) => self.call(name, args, env),
        }
    }

    fn call(&self, name: &str, args: &[Expr], env: &mut Env<'_>) -> Value {
        match name {
            "getField" => {
                let v = args[0].eval(env);
                match &args[1] {
                    Expr::Const(Some(Bson::String(f))) => get_field(&v, f),
                    _ => None,
                }
            }
            "traverseP" => {
                let input = args[0].eval(env);
                let depth = match args[2].eval(env) {
                    Some(Bson::Int32(n)) => Some(n as i64),
                    Some(Bson::Int64(n)) => Some(n),
                    _ => None,
                };
                let Expr::Lambda { frame, body } = &args[1] else {
                    return None;
                };
                let mut apply = |v: Value| {
                    env.locals.push((*frame, v));
                    let out = body.eval(env);
                    env.locals.pop();
                    out
                };
                traverse_p(input, depth, &mut apply)
            }
            "traverseF" => {
                let input = args[0].eval(env);
                let whole_array = truthy(&args[2].eval(env)) == Some(true);
                let Expr::Lambda { frame, body } = &args[1] else {
                    return None;
                };
                let mut apply = |v: Value| {
                    env.locals.push((*frame, v));
                    let out = body.eval(env);
                    env.locals.pop();
                    out
                };
                traverse_f(input, whole_array, &mut apply)
            }
            "newObj" | "newBsonObj" => {
                let vals: Vec<Value> = args.iter().map(|a| a.eval(env)).collect();
                new_obj(&vals)
            }
            // `exists(v)`: whether `v` is not Nothing.
            "exists" => Some(Bson::Boolean(args[0].eval(env).is_some())),
            // `getArraySize(v)`: Nothing for a value that is not an array.
            "getArraySize" => match args[0].eval(env)? {
                Bson::Array(items) => i32::try_from(items.len()).ok().map(Bson::Int32),
                _ => None,
            },
            // `trunc(v)`: a number toward zero in its own type, Nothing for
            // anything else.
            "trunc" => match args[0].eval(env)? {
                n @ (Bson::Int32(_) | Bson::Int64(_)) => Some(n),
                Bson::Double(d) => Some(Bson::Double(d.trunc())),
                d @ Bson::Decimal128(_) => core_trunc(&d),
                _ => None,
            },
            // `regexMatch(PcreRegex, v)`: Nothing for a value that is not a
            // string (a symbol is one; measured 8.2.11, 2026-11-30).
            "regexMatch" => match (&args[0], args[1].eval(env)?) {
                (Expr::Pcre(re), Bson::String(s) | Bson::Symbol(s)) => {
                    Some(Bson::Boolean(re.compiled.is_match(&s)))
                }
                _ => None,
            },
            // `isMember(v, inList)`: `v` equals one of the list's values
            // under BSON comparison; Nothing is a member of nothing.
            "isMember" => {
                let v = args[0].eval(env);
                let list = args[1].eval(env);
                match (v, list) {
                    (Some(v), Some(Bson::Array(list))) => {
                        Some(Bson::Boolean(list.iter().any(|m| {
                            compare(&Some(m.clone()), &Some(v.clone())) == Ordering::Equal
                        })))
                    }
                    (None, Some(_)) => Some(Bson::Boolean(false)),
                    _ => None,
                }
            }
            // `makeBsonObj(spec, root)`: the root's fields, kept or dropped
            // by the spec, in the root's order; Nothing over a non-object
            // (`RetNothing`) for a closed spec, the input for an open one
            // (`RetInput`).
            "makeBsonObj" | "makeObj" => {
                if let Expr::SetSpec(names) = &args[0] {
                    return set_fields(names, args, env);
                }
                if let Expr::AddSpec { fields, added } = &args[0] {
                    return add_fields(fields, added, args, env);
                }
                let Expr::ObjSpec { fields, open, .. } = &args[0] else {
                    return None;
                };
                match args[1].eval(env) {
                    Some(Bson::Document(d)) => Some(Bson::Document(make_obj(fields, *open, d))),
                    other if *open => other,
                    _ => None,
                }
            }
            // `getSortKeyAsc(v)` / `getSortKeyDesc(v)`: the value an
            // ascending (descending) sort orders `v` by: an array's least
            // (greatest) element, an empty array's `undefined`, a missing
            // value's null.
            "getSortKeyAsc" | "getSortKeyDesc" => {
                let desc = name == "getSortKeyDesc";
                match args[0].eval(env) {
                    None => Some(Bson::Null),
                    Some(Bson::Array(items)) => {
                        let mut best: Option<Bson> = None;
                        for v in items {
                            let better = match &best {
                                None => true,
                                Some(b) => {
                                    let o = compare(&Some(v.clone()), &Some(b.clone()));
                                    if desc {
                                        o == Ordering::Greater
                                    } else {
                                        o == Ordering::Less
                                    }
                                }
                            };
                            if better {
                                best = Some(v);
                            }
                        }
                        Some(best.unwrap_or(Bson::Undefined))
                    }
                    other => other,
                }
            }
            // `generateSortKey(spec, object)` and `generateCheapSortKey`: the
            // sort key of the object, which `SortKeyGenerator` builds with
            // the B-tree key generator, so it refuses what that does: two
            // paths that meet two arrays (171) and an ambiguous array index
            // (16746). The key itself is not modelled: no row's place in a
            // sort shows in an `explain` (RM-10075).
            "generateSortKey" | "generateCheapSortKey" => {
                let (Some(Expr::SortSpec(keys)), Some(Bson::Document(d))) =
                    (args.first(), args.get(1).and_then(|a| a.eval(env)))
                else {
                    return None;
                };
                let paths: Vec<&str> = keys.iter().map(|(k, _)| k.as_str()).collect();
                let refusal = match secantus_core::key_walk_refusal(&d, &paths) {
                    // The cheap key goes through `computeSortKeyFromDocument`,
                    // which words the refusal as a sort's (code 2); the whole
                    // key is the key generator's own (171).
                    Some(secantus_core::KeyWalkRefusal::Parallel { .. })
                        if name == "generateCheapSortKey" =>
                    {
                        Some((2, secantus_core::PARALLEL_ARRAYS_MESSAGE.to_string()))
                    }
                    Some(secantus_core::KeyWalkRefusal::Parallel { found, first }) => {
                        Some((171, secantus_core::parallel_arrays_message(found, first)))
                    }
                    Some(secantus_core::KeyWalkRefusal::Ambiguous(part, items)) => {
                        Some((16746, secantus_core::ambiguous_sort_message(part, items)))
                    }
                    None => None,
                };
                if let Some(refused) = refusal {
                    if env.failed.is_none() {
                        env.failed = Some(refused);
                    }
                }
                None
            }
            // `fail(code, message)`: the error is the command's to raise
            // (a `find` on parallel arrays fails with code 2 on both
            // servers); an `executionStats` explain of it answers on
            // mongod 8.2.11 too (measured 2026-11-28), so it is Nothing.
            // A `project` reads what it raised (RM-898).
            "fail" => {
                if env.failed.is_none() {
                    let code = args.first().and_then(|a| a.eval(env));
                    let text = args.get(1).and_then(|a| a.eval(env));
                    if let (Some(Bson::Int32(code)), Some(Bson::String(text))) = (code, text) {
                        env.failed = Some((code, text));
                    }
                }
                None
            }
            "isNumber" => args[0].eval(env).map(|v| Bson::Boolean(is_number(&v))),
            // `abs(x)`: the magnitude, in the number's own type.
            "abs" => {
                let v = args[0].eval(env)?;
                secantus_core::expressions::evaluate(
                    &Document::new(),
                    &Bson::Document(bson::doc! { "$abs": { "$literal": v } }),
                    &secantus_core::vars::Vars::new(),
                )
                .ok()
            }
            // `coerceToBool(x)`: the truth value of a BSON value.
            "coerceToBool" => args[0].eval(env).map(|v| {
                Bson::Boolean(match v {
                    Bson::Boolean(b) => b,
                    Bson::Null | Bson::Undefined => false,
                    Bson::Int32(n) => n != 0,
                    Bson::Int64(n) => n != 0,
                    Bson::Double(d) => d != 0.0,
                    _ => true,
                })
            }),
            "isDate" => args[0]
                .eval(env)
                .map(|v| Bson::Boolean(matches!(v, Bson::DateTime(_)))),
            // `mod(x, y)` (`genericMod`): the remainder with the dividend's
            // sign, in the wider of the two integer types, or `fmod` when
            // either is a double; a zero integer divisor is the command's
            // error, so Nothing here. A decimal is not reproduced: Nothing.
            "mod" => match (args[0].eval(env)?, args[1].eval(env)?) {
                (Bson::Int32(a), Bson::Int32(b)) if b != 0 => Some(Bson::Int32(a.wrapping_rem(b))),
                (a @ (Bson::Int32(_) | Bson::Int64(_)), b @ (Bson::Int32(_) | Bson::Int64(_))) => {
                    let as64 = |v: &Bson| match v {
                        Bson::Int32(i) => i64::from(*i),
                        Bson::Int64(i) => *i,
                        _ => 0,
                    };
                    let (a, b) = (as64(&a), as64(&b));
                    (b != 0).then(|| Bson::Int64(a.wrapping_rem(b)))
                }
                (a, b) => {
                    let as_f = |v: &Bson| match v {
                        Bson::Int32(i) => Some(f64::from(*i)),
                        Bson::Int64(i) => Some(*i as f64),
                        Bson::Double(d) => Some(*d),
                        _ => None,
                    };
                    let (a, b) = (as_f(&a)?, as_f(&b)?);
                    (b != 0.0).then(|| Bson::Double(a % b))
                }
            },
            "isArray" => args[0]
                .eval(env)
                .map(|v| Bson::Boolean(matches!(v, Bson::Array(_)))),
            "isObject" => args[0]
                .eval(env)
                .map(|v| Bson::Boolean(matches!(v, Bson::Document(_)))),
            "isArrayEmpty" => match args[0].eval(env) {
                Some(Bson::Array(a)) => Some(Bson::Boolean(a.is_empty())),
                _ => None,
            },
            // `newArray(v, ...)`: the values that are not `Nothing`.
            "newArray" => Some(Bson::Array(
                args.iter().filter_map(|a| a.eval(env)).collect(),
            )),
            "makeOwn" => args[0].eval(env),
            // `getNonLeafSortKeyAsc(a)` / `...Desc(a)`: over the sort keys a
            // path's traversal gave for an array, the least (greatest); an
            // empty array's null (measured 8.2.11, 2026-11-29).
            "getNonLeafSortKeyAsc" | "getNonLeafSortKeyDesc" => match args[0].eval(env) {
                Some(Bson::Array(items)) => {
                    let desc = name == "getNonLeafSortKeyDesc";
                    let best = items.into_iter().reduce(|b, v| {
                        let o = compare(&Some(v.clone()), &Some(b.clone()));
                        if (desc && o == Ordering::Greater) || (!desc && o == Ordering::Less) {
                            v
                        } else {
                            b
                        }
                    });
                    Some(best.unwrap_or(Bson::Null))
                }
                other => other,
            },
            // `arrayToSet(a)`: the array's distinct values under BSON
            // comparison, in the order they first appear.
            // `collArrayToSet(collator, a)`: the same under the collator,
            // which is the active collation while the plan runs.
            "arrayToSet" | "collArrayToSet" => match args[args.len() - 1].eval(env) {
                Some(Bson::Array(items)) => {
                    let mut out: Vec<Bson> = Vec::new();
                    for v in items {
                        if !out
                            .iter()
                            .any(|o| secantus_core::order::cmp(o, &v) == Ordering::Equal)
                        {
                            out.push(v);
                        }
                    }
                    Some(Bson::Array(out))
                }
                _ => None,
            },
            // `unwindArray(a)`: the array with each element that is itself
            // an array replaced by its elements.
            "unwindArray" => match args[0].eval(env) {
                Some(Bson::Array(items)) => Some(Bson::Array(
                    items
                        .into_iter()
                        .flat_map(|v| match v {
                            Bson::Array(inner) => inner,
                            other => vec![other],
                        })
                        .collect(),
                )),
                other => other,
            },
            "fillType" => {
                let v = args[0].eval(env);
                let mask = match &args[1] {
                    Expr::Const(Some(Bson::Int32(m))) => *m as u32,
                    _ => 0,
                };
                match v {
                    Some(b) if type_mask(&b) & mask != 0 => args[2].eval(env),
                    other => other,
                }
            }
            "getElement" => match (args[0].eval(env), args[1].eval(env)) {
                (Some(Bson::Array(a)), Some(Bson::Int32(i))) => a.get(i as usize).cloned(),
                _ => None,
            },
            "doubleDoubleSumFinalize" => match args[0].eval(env) {
                Some(Bson::Array(state)) => state.first().cloned(),
                other => other,
            },
            _ => None,
        }
    }
}

/// A field of a `MakeObjSpec`: its name, and for a path's inner level the
/// spec of the next one (`MakeObj([...], Closed, RetNothing)` under an
/// inclusion, `MakeObj([...], Open, RetInput)` under an exclusion).
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SpecField {
    pub name: String,
    pub sub: Option<Vec<SpecField>>,
}

/// `makeBsonObj` over the object `d`, in `d`'s order: a closed spec keeps
/// the fields it names, an open one drops them. A field with a sub-spec
/// applies it to an object, and to each object of an array; under a
/// closed spec a scalar (an array's included) is dropped (`RetNothing`),
/// under an open one it is kept (`RetInput`).
fn make_obj(fields: &[SpecField], open: bool, d: Document) -> Document {
    let named: HashMap<&str, &SpecField> = fields.iter().map(|f| (f.name.as_str(), f)).collect();
    let mut out = Document::new();
    for (k, v) in d {
        match named.get(k.as_str()).copied() {
            None if open => {
                out.insert(k, v);
            }
            None => {}
            Some(SpecField { sub: None, .. }) => {
                if !open {
                    out.insert(k, v);
                }
            }
            Some(SpecField { sub: Some(sub), .. }) => {
                if let Some(v) = make_obj_value(sub, open, v) {
                    out.insert(k, v);
                }
            }
        }
    }
    out
}

fn make_obj_value(sub: &[SpecField], open: bool, v: Bson) -> Option<Bson> {
    match v {
        Bson::Document(d) => Some(Bson::Document(make_obj(sub, open, d))),
        Bson::Array(items) => Some(Bson::Array(
            items
                .into_iter()
                .filter_map(|i| match i {
                    Bson::Document(_) | Bson::Array(_) => make_obj_value(sub, open, i),
                    other if open => Some(other),
                    _ => None,
                })
                .collect(),
        )),
        other if open => Some(other),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{make_obj, SpecField};
    use bson::doc;

    fn path(name: &str, sub: &[&str]) -> SpecField {
        SpecField {
            name: name.into(),
            sub: Some(
                sub.iter()
                    .map(|n| SpecField {
                        name: (*n).into(),
                        sub: None,
                    })
                    .collect(),
            ),
        }
    }

    #[test]
    fn a_path_inclusion_keeps_its_level_in_objects_and_arrays() {
        let spec = [path("d", &["e"])];
        let d = doc! {"_id": 1, "d": [{"e": 1, "f": 2}, 3, {"f": 4}], "y": 5};
        assert_eq!(make_obj(&spec, false, d), doc! {"d": [{"e": 1}, {}]});
        let d = doc! {"d": 3};
        assert_eq!(make_obj(&spec, false, d), doc! {});
    }

    #[test]
    fn a_path_exclusion_drops_its_level_and_keeps_scalars() {
        let spec = [path("d", &["e"])];
        let d = doc! {"_id": 1, "d": [{"e": 1, "f": 2}, 3], "y": 5};
        assert_eq!(
            make_obj(&spec, true, d),
            doc! {"_id": 1, "d": [{"f": 2}, 3], "y": 5}
        );
    }
}

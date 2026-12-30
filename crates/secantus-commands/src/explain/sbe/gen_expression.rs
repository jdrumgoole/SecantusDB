//! The expression compiler (`sbe_stage_builder_expression.cpp`): mongod
//! 8.2.11 lowers an aggregation expression to an SBE slot program by a
//! visitor per expression class, each of which
//!
//! - takes one frame id from the builder's counter when it walks the
//!   expression (`taken`), binds every operand that is not already a slot or
//!   a constant to a local of its own, and writes its checks and its result
//!   over those locals;
//! - reads what it knows about an operand's type (`TypeSignature`) to leave
//!   out a null check, a number check or a fallback the operand cannot
//!   need; and
//! - is followed by the optimizer, which inlines a local that is read once
//!   (or is a slot or a constant) and numbers the locals that stay from the
//!   next frame id after the builder's, in the order they print.
//!
//! The visitors here are `ExpressionAdd`, `ExpressionMultiply`,
//! `ExpressionSubtract`, `ExpressionAbs`, `ExpressionCond` and
//! `ExpressionCompare`. An expression with another operator is not
//! lowered (`None`), and the caller explains the plan classic.

use super::expr::{BinOp, Expr, Slot, NULLISH_MASK};
use bson::Bson;
use std::cell::Cell;

/// `typeMatch`'s mask for every type but undefined (`~getBSONTypeMask(
/// Undefined)`, printed -65).
const UNDEFINED_NOT_MASK: u32 = !(1 << 6);
/// `getBSONTypeMask(NumberLong)`.
const LONG_MASK: u32 = 262_144;

/// A comparison operator.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Cmp {
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
}

/// An expression this compiler lowers, over top-level fields and numbers.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Node {
    Field(String),
    Const(Bson),
    Add(Vec<Node>),
    Mul(Vec<Node>),
    Sub(Box<Node>, Box<Node>),
    Abs(Box<Node>),
    /// `$cond`: its condition, then and else.
    Cond(Box<Pred>, Box<Node>, Box<Node>),
}

/// A `$cond`'s condition.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Pred {
    /// `{$gt: [<expression>, <constant>]}` and its kin.
    Compare(Cmp, Box<Node>, Bson),
    /// A field read as a boolean: `coerceToBool`.
    Truthy(String),
}

fn is_number(v: &Bson) -> bool {
    matches!(v, Bson::Int32(_) | Bson::Int64(_) | Bson::Double(_))
}

fn is_scalar_result(v: &Bson) -> bool {
    is_number(v) || matches!(v, Bson::String(s) if !s.starts_with('$') && !s.contains('`'))
}

/// A constant the compiler reads: a number, or (as a result of a `$cond`) a
/// string.
fn constant_of(v: &Bson) -> Option<Bson> {
    match v {
        Bson::Document(d) if d.len() == 1 => {
            let lit = d.get("$literal").or_else(|| d.get("$const"))?;
            is_scalar_result(lit).then(|| lit.clone())
        }
        other if is_scalar_result(other) => Some(other.clone()),
        _ => None,
    }
}

impl Node {
    /// The top-level fields the expression reads.
    pub fn fields(&self, out: &mut Vec<String>) {
        match self {
            Node::Field(f) => out.push(f.clone()),
            Node::Const(_) => {}
            Node::Add(ops) | Node::Mul(ops) => ops.iter().for_each(|o| o.fields(out)),
            Node::Sub(l, r) => {
                l.fields(out);
                r.fields(out);
            }
            Node::Abs(x) => x.fields(out),
            Node::Cond(p, a, b) => {
                match &**p {
                    Pred::Compare(_, x, _) => x.fields(out),
                    Pred::Truthy(f) => out.push(f.clone()),
                }
                a.fields(out);
                b.fields(out);
            }
        }
    }

    /// The frame ids the builder takes walking the expression: one for
    /// each arithmetic operator and each comparison.
    pub fn frames(&self) -> u32 {
        match self {
            Node::Field(_) | Node::Const(_) => 0,
            Node::Add(ops) | Node::Mul(ops) => 1 + ops.iter().map(Node::frames).sum::<u32>(),
            Node::Sub(l, r) => 1 + l.frames() + r.frames(),
            Node::Abs(x) => 1 + x.frames(),
            Node::Cond(p, a, b) => {
                let test = match &**p {
                    Pred::Compare(_, x, _) => 1 + x.frames(),
                    Pred::Truthy(_) => 0,
                };
                test + a.frames() + b.frames()
            }
        }
    }

    fn has_field(&self) -> bool {
        let mut f = Vec::new();
        self.fields(&mut f);
        !f.is_empty()
    }
}

/// An expression of an operator this compiler lowers; `None` for a plain
/// field, a constant, or anything else.
pub(super) fn operator_of(v: &Bson) -> Option<Node> {
    let d = v.as_document().filter(|d| d.len() == 1)?;
    let (name, _) = d.iter().next()?;
    if !matches!(
        name.as_str(),
        "$add" | "$multiply" | "$subtract" | "$abs" | "$cond"
    ) {
        return None;
    }
    let node = node_of(v)?;
    // An expression of constants alone is folded before SBE sees it.
    node.has_field().then_some(node)
}

/// `v` as a [`Node`].
pub(super) fn node_of(v: &Bson) -> Option<Node> {
    match v {
        Bson::String(s) if s.starts_with("$$") => None,
        Bson::String(s) if s.starts_with('$') => {
            let f = &s[1..];
            (!f.is_empty() && !f.contains('.')).then(|| Node::Field(f.to_string()))
        }
        Bson::Document(d) if d.len() == 1 => {
            let (name, args) = d.iter().next()?;
            let operands = |n: usize| -> Option<Vec<Node>> {
                let list: Vec<&Bson> = match args {
                    Bson::Array(a) => a.iter().collect(),
                    other if n == 1 => vec![other],
                    _ => return None,
                };
                (list.len() == n || (n == 0 && !list.is_empty()))
                    .then_some(())
                    .and(list.into_iter().map(numeric_node_of).collect())
            };
            match name.as_str() {
                "$add" | "$multiply" => {
                    let ops = operands(0)?;
                    if ops.len() >= 100 {
                        return None;
                    }
                    // The same operator nested is flattened by the
                    // expression optimizer.
                    let same = |o: &Node| {
                        matches!(
                            (name.as_str(), o),
                            ("$add", Node::Add(_)) | ("$multiply", Node::Mul(_))
                        )
                    };
                    if ops.iter().any(same) {
                        return None;
                    }
                    Some(if name == "$add" {
                        Node::Add(ops)
                    } else {
                        Node::Mul(ops)
                    })
                }
                "$subtract" => {
                    let mut ops = operands(2)?;
                    let r = ops.pop()?;
                    let l = ops.pop()?;
                    Some(Node::Sub(Box::new(l), Box::new(r)))
                }
                "$abs" => {
                    let mut ops = operands(1)?;
                    Some(Node::Abs(Box::new(ops.pop()?)))
                }
                "$cond" => cond_of(args),
                "$literal" | "$const" => constant_of(v).map(Node::Const),
                _ => None,
            }
        }
        other => constant_of(other).map(Node::Const),
    }
}

/// An operand of arithmetic: a number, a field or another operator.
fn numeric_node_of(v: &Bson) -> Option<Node> {
    match node_of(v)? {
        Node::Const(c) if !is_number(&c) => None,
        n => Some(n),
    }
}

fn cond_of(args: &Bson) -> Option<Node> {
    let (case, then, otherwise) = match args {
        Bson::Array(a) => match a.as_slice() {
            [c, t, e] => (c, t, e),
            _ => return None,
        },
        Bson::Document(d) if d.len() == 3 => (d.get("if")?, d.get("then")?, d.get("else")?),
        _ => return None,
    };
    Some(Node::Cond(
        Box::new(pred_of(case)?),
        Box::new(node_of(then)?),
        Box::new(node_of(otherwise)?),
    ))
}

pub(super) fn pred_of(v: &Bson) -> Option<Pred> {
    if let Bson::String(s) = v {
        let f = s
            .strip_prefix('$')
            .filter(|f| !f.is_empty() && !f.contains('.') && !f.starts_with('$'))?;
        return Some(Pred::Truthy(f.to_string()));
    }
    let d = v.as_document().filter(|d| d.len() == 1)?;
    let (op, args) = d.iter().next()?;
    let cmp = match op.as_str() {
        "$eq" => Cmp::Eq,
        "$ne" => Cmp::Ne,
        "$gt" => Cmp::Gt,
        "$gte" => Cmp::Gte,
        "$lt" => Cmp::Lt,
        "$lte" => Cmp::Lte,
        _ => return None,
    };
    let [operand, constant] = args.as_array()?.as_slice() else {
        return None;
    };
    let operand = node_of(operand).filter(|n| !matches!(n, Node::Const(_)))?;
    match node_of(constant)? {
        Node::Const(c) => Some(Pred::Compare(cmp, Box::new(operand), c)),
        _ => None,
    }
}

/// What the builder knows of a value's type (`TypeSignature`).
#[derive(Clone, Copy, Debug)]
pub(super) struct Sig {
    /// It can be Nothing (a missing field).
    pub nothing: bool,
    /// It can be null.
    pub null: bool,
    /// What is not Nothing or null is a number.
    pub number: bool,
    /// A number it holds can be an int64.
    pub long: bool,
}

impl Sig {
    const UNKNOWN: Sig = Sig {
        nothing: true,
        null: true,
        number: false,
        long: true,
    };

    fn of_const(c: &Bson) -> Sig {
        Sig {
            nothing: false,
            null: false,
            number: is_number(c),
            long: matches!(c, Bson::Int64(_)),
        }
    }

    fn join(self, o: Sig) -> Sig {
        Sig {
            nothing: self.nothing || o.nothing,
            null: self.null || o.null,
            number: self.number && o.number,
            long: self.long || o.long,
        }
    }
}

/// A generated operand: its program and what is known of it.
#[derive(Clone, Debug)]
pub(super) struct Val {
    pub expr: Expr,
    pub sig: Sig,
}

impl Val {
    /// A slot or an argument a program reads without evaluating anything.
    pub fn slot(expr: Expr) -> Val {
        Val {
            expr,
            sig: Sig::UNKNOWN,
        }
    }

    fn constant(&self) -> Option<&Bson> {
        match &self.expr {
            Expr::Const(Some(c)) => Some(c),
            _ => None,
        }
    }

    fn trivial(&self) -> bool {
        matches!(
            self.expr,
            Expr::Slot(_) | Expr::Const(_) | Expr::Local { .. }
        )
    }

    /// The operand where an operator consumes it: a local is moved.
    fn moved(&self) -> Expr {
        match &self.expr {
            Expr::Local { frame, .. } => Expr::local(*frame, true),
            other => other.clone(),
        }
    }
}

/// The locals the builder binds before the optimizer numbers them.
const TEMP_BASE: u32 = 1 << 20;

/// What a check is when the operand's type decides it.
enum Check {
    Yes,
    No,
    Dyn(Expr),
}

impl Check {
    fn expr(self) -> Expr {
        match self {
            Check::Yes => Expr::Const(Some(Bson::Boolean(true))),
            Check::No => Expr::Const(Some(Bson::Boolean(false))),
            Check::Dyn(e) => e,
        }
    }

    /// `if self then a else b`, folded when decided.
    fn then(self, a: Expr, b: Expr) -> Expr {
        match self {
            Check::Yes => a,
            Check::No => b,
            Check::Dyn(c) => Expr::if_(c, a, b),
        }
    }
}

fn is_true(e: &Expr) -> bool {
    matches!(e, Expr::Const(Some(Bson::Boolean(true))))
}

fn is_false(e: &Expr) -> bool {
    matches!(e, Expr::Const(Some(Bson::Boolean(false))))
}

/// `a && b`, folded over a constant.
fn and(a: Check, b: Check) -> Check {
    match (a, b) {
        (Check::No, _) | (_, Check::No) => Check::No,
        (Check::Yes, x) | (x, Check::Yes) => x,
        (Check::Dyn(x), Check::Dyn(y)) => Check::Dyn(Expr::bin(BinOp::LogicAnd, x, y)),
    }
}

/// `a || b`, folded over a constant.
fn or(a: Check, b: Check) -> Check {
    match (a, b) {
        (Check::Yes, _) | (_, Check::Yes) => Check::Yes,
        (Check::No, x) | (x, Check::No) => x,
        (Check::Dyn(x), Check::Dyn(y)) => Check::Dyn(Expr::bin(BinOp::LogicOr, x, y)),
    }
}

/// `isNumber(v)`.
fn number_check(v: &Val) -> Check {
    if let Some(c) = v.constant() {
        return if is_number(c) { Check::Yes } else { Check::No };
    }
    if v.sig.number && !v.sig.nothing && !v.sig.null {
        return Check::Yes;
    }
    Check::Dyn(Expr::func("isNumber", vec![v.expr.clone()]))
}

/// `isDate(v)`.
fn date_check(v: &Val) -> Check {
    if v.constant().is_some() || (v.sig.number && !v.sig.nothing) {
        return Check::No;
    }
    Check::Dyn(Expr::func("isDate", vec![v.expr.clone()]))
}

/// Whether `v` is null or missing: `typeMatch(v, 1088) ?: true`.
fn null_check(v: &Val) -> Check {
    if v.constant().is_some() || (!v.sig.nothing && !v.sig.null) {
        return Check::No;
    }
    let t = Expr::TypeMatch(Box::new(v.expr.clone()), NULLISH_MASK);
    Check::Dyn(if v.sig.nothing {
        Expr::fill_empty(t, Expr::Const(Some(Bson::Boolean(true))))
    } else {
        t
    })
}

/// `makeBooleanOpTree`: a balanced tree.
fn tree(mut leaves: Vec<Expr>, op: BinOp) -> Expr {
    if leaves.len() == 1 {
        return leaves.remove(0);
    }
    let right = leaves.split_off(leaves.len() / 2);
    Expr::bin(op, tree(leaves, op), tree(right, op))
}

fn fail(code: i32, message: &str) -> Expr {
    Expr::func(
        "fail",
        vec![
            Expr::Const(Some(Bson::Int32(code))),
            Expr::Const(Some(Bson::String(message.into()))),
        ],
    )
}

fn int(n: i32) -> Expr {
    Expr::Const(Some(Bson::Int32(n)))
}

/// The locals one visitor binds, outermost first.
type Binds = Vec<(u32, Expr)>;

/// The expression compiler's state: how fields are read and the locals
/// handed out so far.
pub(super) struct Gen<'a> {
    pub field: &'a dyn Fn(&str) -> Option<Expr>,
    temp: Cell<u32>,
}

impl<'a> Gen<'a> {
    pub fn new(field: &'a dyn Fn(&str) -> Option<Expr>) -> Gen<'a> {
        Gen {
            field,
            temp: Cell::new(TEMP_BASE),
        }
    }

    /// Binds `v` to a local unless it is a slot or a constant already.
    fn bind(&self, v: Val, binds: &mut Binds) -> Val {
        if v.trivial() {
            return v;
        }
        let frame = self.temp.get();
        self.temp.set(frame + 1);
        binds.push((frame, v.expr));
        Val {
            expr: Expr::local(frame, false),
            sig: v.sig,
        }
    }

    fn wrap(binds: Binds, body: Expr) -> Expr {
        binds
            .into_iter()
            .rev()
            .fold(body, |body, (frame, bind)| Expr::let_(frame, bind, body))
    }

    /// `generateExpression` of a node.
    pub fn node(&self, n: &Node) -> Option<Val> {
        Some(match n {
            Node::Field(f) => Val::slot((self.field)(f)?),
            Node::Const(c) => Val {
                expr: Expr::Const(Some(c.clone())),
                sig: Sig::of_const(c),
            },
            Node::Add(ops) => self.add(ops)?,
            Node::Mul(ops) => self.mul(ops)?,
            Node::Sub(l, r) => self.sub(l, r)?,
            Node::Abs(x) => self.abs(x)?,
            Node::Cond(p, a, b) => {
                let test = self.pred(p)?;
                let (a, b) = (self.node(a)?, self.node(b)?);
                Val {
                    sig: a.sig.join(b.sig),
                    expr: Expr::if_(test, a.expr, b.expr),
                }
            }
        })
    }

    fn pred(&self, p: &Pred) -> Option<Expr> {
        match p {
            Pred::Truthy(f) => Some(Expr::fill_empty(
                Expr::func("coerceToBool", vec![(self.field)(f)?]),
                Expr::Const(Some(Bson::Boolean(false))),
            )),
            Pred::Compare(cmp, operand, constant) => {
                let x = self.node(operand)?;
                Some(self.compare(*cmp, x, constant))
            }
        }
    }

    /// `ExpressionCompare` against a constant: the three-way comparison
    /// read as `op 0`, falling back (when the operand is missing, so the
    /// comparison is Nothing) to whether it exists and is not undefined
    /// against `true`; `$eq` falls back to that test alone.
    pub fn compare(&self, cmp: Cmp, x: Val, constant: &Bson) -> Expr {
        self.compare_under(cmp, x, constant, None)
    }

    /// [`Gen::compare`] under the query's collator, whose slot is `collator`.
    pub fn compare_under(&self, cmp: Cmp, x: Val, constant: &Bson, collator: Option<Slot>) -> Expr {
        let mut binds = Vec::new();
        let x = self.bind(x, &mut binds);
        let op = match cmp {
            Cmp::Eq => BinOp::Eq,
            Cmp::Ne => BinOp::Neq,
            Cmp::Gt => BinOp::Gt,
            Cmp::Gte => BinOp::Gte,
            Cmp::Lt => BinOp::Lt,
            Cmp::Lte => BinOp::Lte,
        };
        let three_way = |l: Expr, r: Expr| match collator {
            Some(c) => Expr::Collated(BinOp::Cmp3w, c, Box::new(l), Box::new(r)),
            None => Expr::bin(BinOp::Cmp3w, l, r),
        };
        let compared = Expr::bin(
            op,
            three_way(x.expr.clone(), Expr::Const(Some(constant.clone()))),
            int(0),
        );
        let body = if x.sig.nothing {
            let present = Expr::bin(
                BinOp::LogicAnd,
                Expr::func("exists", vec![x.expr.clone()]),
                Expr::TypeMatch(Box::new(x.expr.clone()), UNDEFINED_NOT_MASK),
            );
            let fallback = match cmp {
                Cmp::Eq => present,
                _ => Expr::bin(op, present, Expr::Const(Some(Bson::Boolean(true)))),
            };
            Expr::fill_empty(compared, fallback)
        } else {
            compared
        };
        Self::wrap(binds, body)
    }

    fn operands(&self, ops: &[Node], binds: &mut Binds) -> Option<Vec<Val>> {
        let mut vals = Vec::with_capacity(ops.len());
        for op in ops {
            let v = self.node(op)?;
            vals.push(self.bind(v, binds));
        }
        Some(vals)
    }

    /// `ExpressionAdd` (`visitFast`): null when an operand is null or
    /// missing, a failure for a non-number and non-date or for two dates,
    /// else the sum.
    fn add(&self, ops: &[Node]) -> Option<Val> {
        let mut binds = Vec::new();
        let vals = self.operands(ops, &mut binds)?;
        let nulls: Vec<Expr> = vals
            .iter()
            .map(null_check)
            .filter_map(|c| match c {
                Check::Dyn(e) => Some(e),
                _ => None,
            })
            .collect();
        let counted: Vec<Expr> = vals
            .iter()
            .map(|v| {
                number_check(v).then(
                    int(0),
                    date_check(v).then(
                        int(1),
                        fail(
                            7157723,
                            "only numbers and dates are allowed in an $add expression",
                        ),
                    ),
                )
            })
            .collect();
        let sum = vals
            .iter()
            .map(Val::moved)
            .reduce(|l, r| Expr::bin(BinOp::Add, l, r))?;
        let counted = counted
            .into_iter()
            .reduce(|l, r| Expr::bin(BinOp::Add, l, r))?;
        let body = Expr::if_(
            Expr::bin(BinOp::Gt, counted, int(1)),
            fail(7157722, "only one date allowed in an $add expression"),
            sum,
        );
        let body = if nulls.is_empty() {
            body
        } else {
            Expr::if_(tree(nulls, BinOp::LogicOr), Expr::null(), body)
        };
        Some(Val {
            expr: Self::wrap(binds, body),
            sig: Sig::UNKNOWN,
        })
    }

    /// `ExpressionMultiply`: null when an operand is null or missing, else
    /// the product once every operand is a number.
    fn mul(&self, ops: &[Node]) -> Option<Val> {
        let mut binds = Vec::new();
        let vals = self.operands(ops, &mut binds)?;
        let nulls: Vec<Expr> = vals
            .iter()
            .filter_map(|v| match null_check(v) {
                Check::Dyn(e) => Some(e),
                _ => None,
            })
            .collect();
        let numbers: Vec<Expr> = vals
            .iter()
            .filter_map(|v| match number_check(v) {
                Check::Dyn(e) => Some(e),
                _ => None,
            })
            .collect();
        let product = vals
            .iter()
            .map(Val::moved)
            .reduce(|l, r| Expr::bin(BinOp::Mul, l, r))?;
        let body = if numbers.is_empty() {
            product
        } else {
            Expr::if_(
                tree(numbers, BinOp::LogicAnd),
                product,
                fail(
                    7157721,
                    "only numbers are allowed in an $multiply expression",
                ),
            )
        };
        let body = if nulls.is_empty() {
            body
        } else {
            Expr::if_(tree(nulls, BinOp::LogicOr), Expr::null(), body)
        };
        Some(Val {
            expr: Self::wrap(binds, body),
            sig: Sig::UNKNOWN,
        })
    }

    /// `ExpressionSubtract`: null when an operand is null or missing; two
    /// numbers, or a date and a number or a date, subtract; else a failure.
    fn sub(&self, l: &Node, r: &Node) -> Option<Val> {
        let mut binds = Vec::new();
        let vals = self.operands(&[l.clone(), r.clone()], &mut binds)?;
        let (l, r) = (&vals[0], &vals[1]);
        let nulls: Vec<Expr> = vals
            .iter()
            .filter_map(|v| match null_check(v) {
                Check::Dyn(e) => Some(e),
                _ => None,
            })
            .collect();
        // `if isNumber(l) then isNumber(r) else (isDate(l) && (isNumber(r)
        // || isDate(r)))`.
        let valid = match number_check(l) {
            Check::Yes => number_check(r).expr(),
            Check::No => and(date_check(l), or(number_check(r), date_check(r))).expr(),
            Check::Dyn(c) => Expr::if_(
                c,
                number_check(r).expr(),
                and(date_check(l), or(number_check(r), date_check(r))).expr(),
            ),
        };
        let body = Expr::if_(
            valid.clone(),
            Expr::bin(BinOp::Sub, l.moved(), r.moved()),
            fail(
                7157720,
                "Only numbers and dates are allowed in an $subtract expression. To subtract a number from a date, the date must be the first argument.",
            ),
        );
        let body = if is_true(&valid) {
            Expr::bin(BinOp::Sub, l.moved(), r.moved())
        } else if is_false(&valid) {
            return None;
        } else {
            body
        };
        let body = if nulls.is_empty() {
            body
        } else {
            Expr::if_(tree(nulls, BinOp::LogicOr), Expr::null(), body)
        };
        Some(Val {
            expr: Self::wrap(binds, body),
            sig: Sig::UNKNOWN,
        })
    }

    /// `ExpressionAbs`: null for null or missing, a failure for a
    /// non-number and for the minimum int64, else `abs`.
    fn abs(&self, x: &Node) -> Option<Val> {
        let mut binds = Vec::new();
        let v = self.node(x)?;
        let v = self.bind(v, &mut binds);
        let abs = Expr::func("abs", vec![v.moved()]);
        let magnitude = if v.sig.long {
            Expr::if_(
                Expr::bin(
                    BinOp::LogicAnd,
                    Expr::TypeMatch(Box::new(v.expr.clone()), LONG_MASK),
                    Expr::bin(BinOp::Eq, v.expr.clone(), Expr::Int64(i64::MIN)),
                ),
                fail(7157701, "can't take $abs of long long min"),
                abs,
            )
        } else {
            abs
        };
        let numeric =
            number_check(&v).then(magnitude, fail(7157700, "$abs only supports numeric types"));
        let body = null_check(&v).then(Expr::null(), numeric);
        Some(Val {
            expr: Self::wrap(binds, body),
            sig: Sig {
                nothing: true,
                null: v.sig.null,
                number: true,
                long: true,
            },
        })
    }
}

/// Counts the reads of local `frame` in `e`.
fn uses(e: &Expr, frame: u32) -> usize {
    let mut n = 0;
    walk(e, &mut |x| {
        if matches!(x, Expr::Local { frame: f, .. } if *f == frame) {
            n += 1;
        }
    });
    n
}

pub(super) fn walk(e: &Expr, f: &mut dyn FnMut(&Expr)) {
    f(e);
    match e {
        Expr::Func(_, args) => args.iter().for_each(|a| walk(a, f)),
        Expr::Bin(_, l, r) | Expr::Collated(_, _, l, r) => {
            walk(l, f);
            walk(r, f);
        }
        Expr::If(c, t, o) => {
            walk(c, f);
            walk(t, f);
            walk(o, f);
        }
        Expr::Let { bind, body, .. } => {
            walk(bind, f);
            walk(body, f);
        }
        Expr::Not(x) | Expr::TypeMatch(x, _) | Expr::ConvertInt32(x) | Expr::ConvertInt64(x) => {
            walk(x, f)
        }
        Expr::Lambda { body, .. } => walk(body, f),
        _ => {}
    }
}

/// Rebuilds `e` with `f` applied to each node, children first.
fn map(e: Expr, f: &mut dyn FnMut(Expr) -> Expr) -> Expr {
    let m = |x: Box<Expr>, f: &mut dyn FnMut(Expr) -> Expr| Box::new(map(*x, f));
    let rebuilt = match e {
        Expr::Func(n, args) => Expr::Func(n, args.into_iter().map(|a| map(a, f)).collect()),
        Expr::Bin(op, l, r) => Expr::Bin(op, m(l, f), m(r, f)),
        Expr::Collated(op, s, l, r) => Expr::Collated(op, s, m(l, f), m(r, f)),
        Expr::If(c, t, o) => Expr::If(m(c, f), m(t, f), m(o, f)),
        Expr::Let { frame, bind, body } => Expr::Let {
            frame,
            bind: m(bind, f),
            body: m(body, f),
        },
        Expr::Not(x) => Expr::Not(m(x, f)),
        Expr::TypeMatch(x, mask) => Expr::TypeMatch(m(x, f), mask),
        Expr::ConvertInt32(x) => Expr::ConvertInt32(m(x, f)),
        Expr::ConvertInt64(x) => Expr::ConvertInt64(m(x, f)),
        Expr::Lambda { frame, body } => Expr::Lambda {
            frame,
            body: m(body, f),
        },
        other => other,
    };
    f(rebuilt)
}

/// Replaces the reads of `frame` by `with`.
fn substitute(e: Expr, frame: u32, with: &Expr) -> Expr {
    map(e, &mut |x| match x {
        Expr::Local { frame: f, .. } if f == frame => with.clone(),
        other => other,
    })
}

/// The optimizer after the builder: a local read once, or bound to a slot
/// or a constant, is inlined; the locals that stay are numbered from
/// `first` in the order they print. Returns the program and the next
/// free frame id.
pub(super) fn finalize(e: Expr, first: u32) -> (Expr, u32) {
    fn inline(e: Expr) -> Expr {
        map(e, &mut |x| match x {
            Expr::Let { frame, bind, body } => {
                let trivial = matches!(*bind, Expr::Slot(_) | Expr::Const(_));
                if trivial || uses(&body, frame) <= 1 {
                    substitute(*body, frame, &bind)
                } else {
                    Expr::Let { frame, bind, body }
                }
            }
            other => other,
        })
    }
    fn number(e: Expr, next: &mut u32) -> Expr {
        match e {
            Expr::Let { frame, bind, body } if frame >= TEMP_BASE => {
                let new = *next;
                *next += 1;
                let bind = number(*bind, next);
                let body = number(substitute_frame(*body, frame, new), next);
                Expr::Let {
                    frame: new,
                    bind: Box::new(bind),
                    body: Box::new(body),
                }
            }
            Expr::Func(n, args) => {
                Expr::Func(n, args.into_iter().map(|a| number(a, next)).collect())
            }
            Expr::Bin(op, l, r) => {
                let l = number(*l, next);
                Expr::Bin(op, Box::new(l), Box::new(number(*r, next)))
            }
            Expr::Collated(op, s, l, r) => {
                let l = number(*l, next);
                Expr::Collated(op, s, Box::new(l), Box::new(number(*r, next)))
            }
            Expr::If(c, t, o) => {
                let c = number(*c, next);
                let t = number(*t, next);
                Expr::If(Box::new(c), Box::new(t), Box::new(number(*o, next)))
            }
            Expr::Let { frame, bind, body } => {
                let bind = number(*bind, next);
                Expr::Let {
                    frame,
                    bind: Box::new(bind),
                    body: Box::new(number(*body, next)),
                }
            }
            Expr::Not(x) => Expr::Not(Box::new(number(*x, next))),
            Expr::TypeMatch(x, m) => Expr::TypeMatch(Box::new(number(*x, next)), m),
            Expr::ConvertInt32(x) => Expr::ConvertInt32(Box::new(number(*x, next))),
            Expr::ConvertInt64(x) => Expr::ConvertInt64(Box::new(number(*x, next))),
            other => other,
        }
    }
    fn substitute_frame(e: Expr, from: u32, to: u32) -> Expr {
        map(e, &mut |x| match x {
            Expr::Local { frame, moved } if frame == from => Expr::Local { frame: to, moved },
            other => other,
        })
    }
    let mut next = first;
    let out = number(inline(e), &mut next);
    (out, next)
}

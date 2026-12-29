//! `predicate_implied_by` (PostgreSQL 15 `optimizer/util/predtest.c`) over
//! EXPLAIN's printed quals: whether a scan's index quals prove one of its
//! other clauses, which `create_indexscan_plan` and
//! `create_bitmap_scan_plan` then leave out of the scan's `Filter`
//! (RP-1443).
//!
//! The quals are the texts ruleutils prints. An atom is `(x op y)` of a
//! B-tree comparison operator; an operand is a column reference or a
//! constant whose type its printed form names (`5` an `integer`, `5.5` a
//! `numeric`, `'v5'::text`). Anything else proves nothing and is proved by
//! nothing but itself, so an unknown shape stays a filter, as before.

use std::cmp::Ordering;

/// A B-tree strategy (`BTLessStrategyNumber` ...), with `<>` as
/// predtest's `COMPARE_NE`; the index into the tables below.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Strategy {
    Lt = 0,
    Le = 1,
    Eq = 2,
    Ge = 3,
    Gt = 4,
    Ne = 5,
}

impl Strategy {
    fn of(op: &str) -> Option<Self> {
        Some(match op {
            "<" => Self::Lt,
            "<=" => Self::Le,
            "=" => Self::Eq,
            ">=" => Self::Ge,
            ">" => Self::Gt,
            "<>" => Self::Ne,
            _ => return None,
        })
    }

    /// The operator with its operands swapped (`get_commutator`).
    fn commuted(self) -> Self {
        match self {
            Self::Lt => Self::Gt,
            Self::Le => Self::Ge,
            Self::Ge => Self::Le,
            Self::Gt => Self::Lt,
            s => s,
        }
    }

    /// Whether `ordering` (of the test's left operand against its right)
    /// satisfies this operator.
    fn holds(self, ordering: Ordering) -> bool {
        match self {
            Self::Lt => ordering == Ordering::Less,
            Self::Le => ordering != Ordering::Greater,
            Self::Eq => ordering == Ordering::Equal,
            Self::Ge => ordering != Ordering::Less,
            Self::Gt => ordering == Ordering::Greater,
            Self::Ne => ordering != Ordering::Equal,
        }
    }
}

use Strategy::{Eq as EQ, Ge as GE, Gt as GT, Le as LE, Lt as LT, Ne as NE};

/// `BT_implies_table`: for `x clause_op y` known true, whether `x
/// pred_op y` must be, indexed `[clause_op][pred_op]`.
const BT_IMPLIES: [[bool; 6]; 6] = [
    // LT     LE     EQ     GE     GT     NE      (the predicate)
    [true, true, false, false, false, true],   // LT
    [false, true, false, false, false, false], // LE
    [false, true, true, true, false, false],   // EQ
    [false, false, false, true, false, false], // GE
    [false, false, false, true, true, true],   // GT
    [false, false, false, false, false, true], // NE
];

/// `BT_implic_table`: knowing `x clause_op c1`, `x pred_op c2` holds when
/// `c2 test_op c1` does; indexed `[clause_op][pred_op]`, `None` where no
/// test proves it.
const BT_IMPLIC: [[Option<Strategy>; 6]; 6] = [
    // LT        LE        EQ        GE        GT        NE   (the predicate)
    [Some(GE), Some(GE), None, None, None, Some(GE)], // LT
    [Some(GT), Some(GE), None, None, None, Some(GT)], // LE
    [Some(GT), Some(GE), Some(EQ), Some(LE), Some(LT), Some(NE)], // EQ
    [None, None, None, Some(LE), Some(LT), Some(LT)], // GE
    [None, None, None, Some(LE), Some(LE), Some(LE)], // GT
    [None, None, None, None, None, Some(EQ)],         // NE
];

/// A constant as ruleutils prints it, by the B-tree operator family its
/// type belongs to: values of one family compare with each other through
/// its cross-type operators (`integer_ops`, `float_ops`), never with
/// another's.
#[derive(Debug, Clone, PartialEq)]
enum Const {
    /// `integer_ops`: `smallint`, `integer`, `bigint`.
    Int(i128),
    /// `numeric_ops`, as its decimal text (`numeric_out`'s form).
    Numeric(String),
    /// `float_ops`: `real`, `double precision`.
    Float(f64),
    /// `text_ops`, the literal's contents. Ordered by the collation, so
    /// only an equality test is decided here.
    Text(String),
}

impl Const {
    /// `ruleutils`' `get_const_expr` output: a bare integer is an
    /// `integer`, a bare decimal a `numeric`; anything else is
    /// `'literal'::type`.
    fn parse(s: &str) -> Option<Self> {
        let digits = |t: &str| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit());
        if digits(s) {
            return s.parse().ok().map(Self::Int);
        }
        if let Some((i, f)) = s.split_once('.') {
            if digits(i) && digits(f) {
                return Some(Self::Numeric(s.to_string()));
            }
        }
        let body = s.strip_prefix('\'')?;
        let close = closing_quote(body)?;
        let literal = body[..close].replace("''", "'");
        let ty = body[close + 1..].strip_prefix("::")?;
        Some(match ty {
            "smallint" | "integer" | "bigint" => Self::Int(literal.parse().ok()?),
            "numeric" => {
                let (sign, rest) = match literal.strip_prefix('-') {
                    Some(r) => ("-", r),
                    None => ("", literal.as_str()),
                };
                let (i, f) = rest.split_once('.').unwrap_or((rest, "0"));
                if !digits(i) || !digits(f) {
                    return None;
                }
                Self::Numeric(format!("{sign}{rest}"))
            }
            "real" => Self::Float(f64::from(literal.parse::<f32>().ok()?)),
            "double precision" => Self::Float(literal.parse().ok()?),
            "text" => Self::Text(literal),
            _ => return None,
        })
    }

    /// `self test_op other` evaluated, where the two are comparable.
    fn test(&self, op: Strategy, other: &Self) -> Option<bool> {
        let ordering = match (self, other) {
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Numeric(a), Self::Numeric(b)) => numeric_cmp(a, b)?,
            (Self::Float(a), Self::Float(b)) => a.partial_cmp(b)?,
            (Self::Text(a), Self::Text(b)) if matches!(op, EQ | NE) => a.cmp(b),
            _ => return None,
        };
        Some(op.holds(ordering))
    }
}

/// The byte offset of the quote closing a literal whose body starts
/// `body` (`''` is a quote inside it).
fn closing_quote(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\'' {
            if bytes.get(i + 1) == Some(&b'\'') {
                i += 2;
                continue;
            }
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Two plain decimals (`-12.50`, `3`) compared by value.
fn numeric_cmp(a: &str, b: &str) -> Option<Ordering> {
    fn split(s: &str) -> (bool, String, String) {
        let (neg, s) = match s.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, s),
        };
        let (i, f) = s.split_once('.').unwrap_or((s, ""));
        let i = i.trim_start_matches('0').to_string();
        let f = f.trim_end_matches('0').to_string();
        let zero = i.is_empty() && f.is_empty();
        (neg && !zero, i, f)
    }
    let (an, ai, af) = split(a);
    let (bn, bi, bf) = split(b);
    let magnitude = ai
        .len()
        .cmp(&bi.len())
        .then_with(|| ai.cmp(&bi))
        .then_with(|| {
            let width = af.len().max(bf.len());
            format!("{af:0<width$}").cmp(&format!("{bf:0<width$}"))
        });
    Some(match (an, bn) {
        (false, false) => magnitude,
        (true, true) => magnitude.reverse(),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
    })
}

/// A printed operand: a constant, or an expression the proof compares by
/// its text -- only a column reference (`a`, `e.a`, `"A"`), which holds no
/// function and so nothing mutable (`contain_mutable_functions`).
#[derive(Debug, Clone, PartialEq)]
enum Operand {
    Const(Const),
    Column(String),
}

impl Operand {
    fn parse(s: &str) -> Option<Self> {
        if let Some(c) = Const::parse(s) {
            return Some(Self::Const(c));
        }
        let name = |p: &str| {
            if let Some(q) = p.strip_prefix('"').and_then(|p| p.strip_suffix('"')) {
                !q.is_empty() && !q.replace("\"\"", "").contains('"')
            } else {
                p.chars()
                    .next()
                    .is_some_and(|c| c.is_alphabetic() || c == '_')
                    && p.chars()
                        .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
                    && !matches!(p, "true" | "false" | "null" | "NULL")
            }
        };
        (s.split('.').all(name)).then(|| Self::Column(s.to_string()))
    }
}

/// `(l op r)` of a B-tree comparison operator.
fn atom(text: &str) -> Option<(Operand, Strategy, Operand)> {
    let body = text.strip_prefix('(')?.strip_suffix(')')?;
    let bytes = body.as_bytes();
    let (mut depth, mut quote) = (0i32, None::<u8>);
    for i in 0..bytes.len() {
        match (quote, bytes[i]) {
            (Some(q), b) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b @ (b'\'' | b'"')) => quote = Some(b),
            (None, b'(') => depth += 1,
            (None, b')') => depth -= 1,
            (None, b' ') if depth == 0 => {
                for op in ["<=", ">=", "<>", "<", ">", "="] {
                    if let Some(r) = body[i + 1..].strip_prefix(op) {
                        if let Some(r) = r.strip_prefix(' ') {
                            let l = Operand::parse(&body[..i])?;
                            let r = Operand::parse(r)?;
                            return Some((l, Strategy::of(op)?, r));
                        }
                    }
                }
                return None;
            }
            _ => {}
        }
    }
    None
}

/// `text`'s top-level `AND` or `OR` arms (ruleutils parenthesises each),
/// with which it is; `None` for an atom.
fn bool_arms(text: &str) -> Option<(bool, Vec<&str>)> {
    let body = text.strip_prefix('(')?.strip_suffix(')')?;
    let bytes = body.as_bytes();
    let (mut depth, mut quote) = (0i32, None::<u8>);
    let (mut arms, mut start, mut and) = (Vec::new(), 0usize, None::<bool>);
    let mut i = 0;
    while i < bytes.len() {
        match (quote, bytes[i]) {
            (Some(q), b) if b == q => quote = None,
            (Some(_), _) => {}
            (None, b @ (b'\'' | b'"')) => quote = Some(b),
            (None, b'(') => depth += 1,
            (None, b')') => {
                depth -= 1;
                if depth < 0 {
                    return None;
                }
            }
            (None, b' ') if depth == 0 => {
                let sep = [(" AND ", true), (" OR ", false)]
                    .into_iter()
                    .find(|(sep, _)| body[i..].starts_with(sep));
                if let Some((sep, is_and)) = sep {
                    if and.is_some_and(|a| a != is_and) {
                        return None;
                    }
                    and = Some(is_and);
                    arms.push(&body[start..i]);
                    i += sep.len();
                    start = i;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let and = and?;
    arms.push(&body[start..]);
    arms.iter()
        .all(|a| a.starts_with('(') && a.ends_with(')'))
        .then_some((and, arms))
}

/// `operator_predicate_proof` for implication: `clause` known true proves
/// `pred`, both atoms.
fn operator_proof(pred: &str, clause: &str) -> bool {
    let (Some((pl, pop, pr)), Some((cl, cop, cr))) = (atom(pred), atom(clause)) else {
        return false;
    };
    let same = |a: &Operand, b: &Operand| matches!((a, b), (Operand::Column(x), Operand::Column(y)) if x == y);
    // The identical subexpressions: `x op1 y` and `x op2 y` are decided by
    // the operators alone (`operator_same_subexprs_proof`).
    if same(&pl, &cl) && same(&pr, &cr) {
        return BT_IMPLIES[cop as usize][pop as usize];
    }
    if same(&pl, &cr) && same(&pr, &cl) {
        return BT_IMPLIES[cop as usize][pop.commuted() as usize];
    }
    // One shared expression, the other operands both constants, put on
    // the right with the operators commuted to match.
    let (pop, pc, cop, cc) = match (&pl, &pr, &cl, &cr) {
        (x, Operand::Const(p), y, Operand::Const(c)) if same(x, y) => (pop, p, cop, c),
        (Operand::Const(p), x, Operand::Const(c), y) if same(x, y) => {
            (pop.commuted(), p, cop.commuted(), c)
        }
        (x, Operand::Const(p), Operand::Const(c), y) if same(x, y) => (pop, p, cop.commuted(), c),
        (Operand::Const(p), x, y, Operand::Const(c)) if same(x, y) => (pop.commuted(), p, cop, c),
        _ => return false,
    };
    // `pred_const test_op clause_const` (`get_btree_test_op`).
    let Some(test) = BT_IMPLIC[cop as usize][pop as usize] else {
        return false;
    };
    pc.test(test, cc) == Some(true)
}

/// `predicate_implied_by_recurse` with `clauses` the AND of a scan's index
/// quals: whether they prove `pred`.
fn implied_recurse(pred: &str, clauses: &[&str], ors: &[Vec<String>]) -> bool {
    match bool_arms(pred) {
        // Every arm of an AND predicate must be proved.
        Some((true, arms)) => arms.iter().all(|a| implied_recurse(a, clauses, ors)),
        // An OR predicate is proved by any arm.
        Some((false, arms)) => arms.iter().any(|a| implied_recurse(a, clauses, ors)),
        // An `= ANY` of a constant array is an OR of its elements'
        // equalities (`predicate_classify`), proved by any one.
        None if any_arms(pred).is_some() => any_arms(pred)
            .unwrap_or_default()
            .iter()
            .any(|a| implied_recurse(a, clauses, ors)),
        // An atom is proved by any one clause (`AND-clause => atom`), or
        // by an OR clause every arm of which proves it (`OR-clause =>
        // atom`): an OR of no arm, an empty `= ANY`, is FALSE and proves
        // anything.
        None => {
            clauses
                .iter()
                .any(|c| *c == pred || operator_proof(pred, c))
                || ors
                    .iter()
                    .any(|arms| arms.iter().all(|a| a == pred || operator_proof(pred, a)))
        }
    }
}

/// `predtest`'s `MAX_SAOP_ARRAY_SIZE`: a longer array is no OR to it.
const MAX_SAOP_ARRAY_SIZE: usize = 100;

/// `(x = ANY ('{e1,e2}'::T[]))`, a ScalarArrayOpExpr over a constant
/// array, as the OR of `(x = 'e1'::T)` ... that `predicate_classify` reads
/// it as (`CLASS_OR` through `arrayconst_startup_fn`). `None` for any
/// other text, or an array with a NULL, a quoted or a nested element, or
/// more than [`MAX_SAOP_ARRAY_SIZE`] of them.
fn any_arms(text: &str) -> Option<Vec<String>> {
    let body = text.strip_prefix('(')?.strip_suffix("))")?;
    let (column, rest) = body.split_once(" = ANY ('")?;
    Operand::parse(column).filter(|o| matches!(o, Operand::Column(_)))?;
    let (literal, ty) = rest.split_once("'::")?;
    let ty = ty.strip_suffix("[]")?;
    let inner = literal.strip_prefix('{')?.strip_suffix('}')?;
    if inner.is_empty() {
        return Some(Vec::new());
    }
    let elems: Vec<&str> = inner.split(',').collect();
    if elems.len() > MAX_SAOP_ARRAY_SIZE
        || elems.iter().any(|e| {
            e.is_empty()
                || e.eq_ignore_ascii_case("null")
                || e.contains(['"', '\\', '{', '}', '\''])
        })
    {
        return None;
    }
    Some(
        elems
            .into_iter()
            .map(|e| format!("({column} = '{e}'::{ty})"))
            .collect(),
    )
}

/// Whether the AND of `clauses` (a scan's index quals, each one an atom
/// or an AND of atoms) proves `pred` (`predicate_implied_by(list_make1(
/// clause), indexquals, false)`).
pub fn implied_by(pred: &str, clauses: &[String]) -> bool {
    fn flatten<'a>(c: &'a str, out: &mut Vec<&'a str>) {
        match bool_arms(c) {
            Some((true, arms)) => arms.into_iter().for_each(|a| flatten(a, out)),
            // An OR proves an atom only through every arm; no index qual
            // is one.
            Some((false, _)) => {}
            None => out.push(c),
        }
    }
    let mut atoms = Vec::new();
    for c in clauses {
        flatten(c, &mut atoms);
    }
    let ors: Vec<Vec<String>> = atoms.iter().filter_map(|a| any_arms(a)).collect();
    !atoms.is_empty() && implied_recurse(pred, &atoms, &ors)
}

/// `operator_predicate_proof` for implication over one expression and two
/// constants: knowing `x clause_op c1`, does `x pred_op c2` hold, where
/// `ordering` is `c2`'s order against `c1` under the operators' family
/// (`BT_implic_table`'s `c2 test_op c1`)? False where either symbol is no
/// B-tree comparison or the table has no test for the pair (an inequality
/// never implies an equality). The executor's storage filter asks this of
/// a partial index's predicate (RP-1949).
pub fn constants_imply(clause_op: &str, pred_op: &str, ordering: Ordering) -> bool {
    let (Some(c), Some(p)) = (Strategy::of(clause_op), Strategy::of(pred_op)) else {
        return false;
    };
    BT_IMPLIC[c as usize][p as usize].is_some_and(|test| test.holds(ordering))
}

/// The column a printed qual compares with a constant and the operator,
/// the column on its left (`(b <> 'v2'::text)` is `b <>`, `(600 < a)` is
/// `a >`), over a B-tree comparison operator; `None` for any other shape,
/// or a constant this proof does not read.
pub fn compared_column(text: &str) -> Option<(String, &'static str)> {
    let symbol = |s: Strategy| match s {
        LT => "<",
        LE => "<=",
        EQ => "=",
        GE => ">=",
        GT => ">",
        NE => "<>",
    };
    match atom(text)? {
        (Operand::Column(c), op, Operand::Const(_)) => Some((c, symbol(op))),
        (Operand::Const(_), op, Operand::Column(c)) => Some((c, symbol(op.commuted()))),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{compared_column, constants_imply, implied_by};
    use std::cmp::Ordering::{Equal, Greater, Less};

    #[test]
    fn two_constants_imply_by_the_table() {
        // `x > 600` implies `x > 500`: 500 is less than 600.
        assert!(constants_imply(">", ">", Less));
        assert!(constants_imply(">", ">", Equal));
        assert!(!constants_imply(">", ">", Greater));
        assert!(constants_imply(">=", ">", Less));
        assert!(!constants_imply(">=", ">", Equal));
        // `x = 'v1'` implies `x <> 'v2'`, not `x <> 'v1'`.
        assert!(constants_imply("=", "<>", Greater));
        assert!(!constants_imply("=", "<>", Equal));
        assert!(constants_imply("<", "<>", Equal));
        assert!(!constants_imply("<=", "<>", Equal));
        assert!(constants_imply("<>", "<>", Equal));
        for op in ["<", "<=", ">", ">=", "<>"] {
            assert!(!constants_imply(op, "=", Equal), "{op}");
        }
        assert!(!constants_imply("<", ">", Less));
        assert!(!constants_imply("~~", "=", Equal));
    }

    #[test]
    fn a_compared_column_is_read_from_either_side() {
        let read = |t: &str| compared_column(t).map(|(c, op)| format!("{c} {op}"));
        assert_eq!(read("(b <> 'v2'::text)").as_deref(), Some("b <>"));
        assert_eq!(read("(600 < a)").as_deref(), Some("a >"));
        assert_eq!(read("(a >= 600)").as_deref(), Some("a >="));
        assert_eq!(compared_column("(lower(b) = 'v1'::text)"), None);
        assert_eq!(compared_column("(a = b)"), None);
        assert_eq!(compared_column("(b ~~ 'v%'::text)"), None);
    }

    fn proves(clauses: &[&str], pred: &str) -> bool {
        let clauses: Vec<String> = clauses.iter().map(|c| c.to_string()).collect();
        implied_by(pred, &clauses)
    }

    #[test]
    fn an_any_of_a_constant_array_is_an_or_of_its_elements() {
        // An empty one is FALSE, which proves anything.
        assert!(proves(
            &["(b = ANY ('{}'::integer[]))"],
            "((c)::text = 'x1'::text)"
        ));
        // Each element proves the predicate, so the OR does.
        assert!(proves(&["(a = ANY ('{1,2}'::integer[]))"], "(a <> 7)"));
        assert!(proves(&["(a = ANY ('{1,2}'::integer[]))"], "(a < 3)"));
        assert!(!proves(&["(a = ANY ('{1,2}'::integer[]))"], "(a < 2)"));
        assert!(proves(
            &["(n = ANY ('{x1,x2}'::text[]))"],
            "(n <> 'x3'::text)"
        ));
        assert!(!proves(
            &["(n = ANY ('{x1,x2}'::text[]))"],
            "(n <> 'x2'::text)"
        ));
        // A NULL element is no equality here.
        assert!(!proves(&["(a = ANY ('{1,NULL}'::integer[]))"], "(a <> 7)"));
        // As a predicate, the OR is proved by any one arm.
        assert!(proves(&["(a = 1)"], "(a = ANY ('{1,2}'::integer[]))"));
        assert!(!proves(&["(a = 3)"], "(a = ANY ('{1,2}'::integer[]))"));
    }

    #[test]
    fn an_equality_proves_an_inequality_of_another_constant() {
        assert!(proves(&["(a = 5)"], "(a <> 7)"));
        assert!(proves(&["(a = 5)"], "(7 <> a)"));
        assert!(!proves(&["(a = 5)"], "(a <> 5)"));
        assert!(!proves(&["(a = 5)"], "(b <> 7)"));
    }

    #[test]
    fn ranges_prove_by_the_constants_values() {
        assert!(proves(&["(a = 5)"], "(a < 6)"));
        assert!(proves(&["(a = 5)"], "(a <= 5)"));
        assert!(!proves(&["(a = 5)"], "(a < 5)"));
        assert!(proves(&["(a > 10)"], "(a > 5)"));
        assert!(proves(&["(a > 10)"], "(a >= 10)"));
        assert!(proves(&["(a >= 10)"], "(a > 9)"));
        assert!(!proves(&["(a >= 10)"], "(a > 10)"));
        assert!(proves(&["(a < 3)"], "(a <> 3)"));
        assert!(!proves(&["(a < 3)"], "(a <> 2)"));
        assert!(proves(&["(a = 5)"], "(a > '-1'::integer)"));
        // Cross-type, one operator family.
        assert!(proves(&["(a = 5)"], "(a <> '7'::bigint)"));
    }

    #[test]
    fn values_are_compared_not_their_text() {
        assert!(proves(&["(n = 5.50)"], "(n <> 5.6)"));
        assert!(!proves(&["(n = 5.50)"], "(n <> '5.5'::numeric)"));
        assert!(proves(&["(n < '-2.5'::numeric)"], "(n < 1.0)"));
        assert!(proves(
            &["(f = '1.5'::double precision)"],
            "(f < '2'::double precision)"
        ));
        // Two families: no operator compares them.
        assert!(!proves(&["(a = 5)"], "(a <> 7.5)"));
    }

    #[test]
    fn text_is_decided_by_equality_alone() {
        assert!(proves(&["(b = 'v5'::text)"], "(b <> 'v7'::text)"));
        assert!(!proves(&["(b = 'v5'::text)"], "(b <> 'v5'::text)"));
        // An ordering of text is the collation's.
        assert!(!proves(&["(b = 'v5'::text)"], "(b < 'v7'::text)"));
    }

    #[test]
    fn the_same_two_operands_are_decided_by_the_operators() {
        assert!(proves(&["(a < e.a)"], "(a <> e.a)"));
        assert!(proves(&["(a < e.a)"], "(e.a <> a)"));
        assert!(proves(&["(a > e.a)"], "(e.a < a)"));
        assert!(!proves(&["(a <= e.a)"], "(a <> e.a)"));
    }

    #[test]
    fn boolean_predicates_recurse() {
        // Any one arm of an OR.
        assert!(proves(&["(a = 5)"], "((a <> 7) OR (b = 'v5'::text))"));
        assert!(!proves(&["(a = 5)"], "((a = 7) OR (b = 'v5'::text))"));
        // Every arm of an AND.
        assert!(proves(&["(a = 5)", "(b = 3)"], "((a <> 7) AND (b < 4))"));
        assert!(!proves(&["(a = 5)"], "((a <> 7) AND (b < 4))"));
        // An index cond printed as an AND of its quals.
        assert!(proves(&["((a = 5) AND (b = 3))"], "(b <> 4)"));
    }

    #[test]
    fn unknown_shapes_prove_nothing() {
        assert!(!proves(&["(a = 5)"], "(a ~~ 'x%'::text)"));
        assert!(!proves(
            &["(lower(b) = 'x'::text)"],
            "(lower(b) <> 'y'::text)"
        ));
        // An array that is no constant is no OR (`predicate_classify`).
        assert!(!proves(&["(a = ANY (ARRAY[b, 2]))"], "(a <> 7)"));
        assert!(!proves(&["(a = 5)"], "(a IS NOT NULL)"));
        assert!(!proves(&[], "(a <> 7)"));
    }
}

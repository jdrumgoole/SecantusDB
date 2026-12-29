//! `CREATE DOMAIN`: a base type with a NOT NULL, CHECK constraints and a
//! default.
//!
//! A domain column is stored as its BASE type (PostgreSQL sends the base
//! type's oid on the wire too) and tagged with `domain_type` in the catalog,
//! which is how the Python server records one. Every value written to it,
//! and every `x::domain` cast, is checked here: NULL against NOT NULL
//! (23502), then each CHECK in declared order with `VALUE` bound to the value
//! (23514; a NULL verdict passes, SQL's rule). Messages measured on
//! PostgreSQL 14.

use super::*;

/// One domain, as the server publishes it to the planner.
#[derive(Debug, Clone, PartialEq)]
pub struct Domain {
    pub name: String,
    pub oid: i64,
    /// The base type, as a pg type name (`int4`, `text`, ...).
    pub base: String,
    pub typmod: i32,
    pub not_null: bool,
    /// `(constraint name, expression SQL)` in declared order.
    pub checks: Vec<(String, String)>,
    /// The names of the `checks` added `NOT VALID` and not validated since
    /// (`pg_constraint.convalidated` false): the values already stored were
    /// not checked against them, though every new one is.
    pub not_valid: Vec<String>,
    /// The DEFAULT expression's SQL.
    pub default_sql: Option<String>,
    /// The collation a `COLLATE` clause named (`typcollation`); `None`
    /// takes the base type's, as `DefineDomain` does without one.
    pub collation: Option<String>,
}

thread_local! {
    static PLAN_USER_DOMAINS: std::cell::RefCell<Vec<Domain>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Install this database's domains.
///
/// A domain named after a `pg_catalog` type (`create domain int4 ...`) is
/// held as `public.int4`: the bare name is the built-in, searched first
/// (measured on 15.19), so only the qualified name reaches the domain.
pub fn set_user_domains(mut domains: Vec<Domain>) {
    // A constant cast to a domain is kept under the resolution epoch
    // (`expr_memo::folded`); a domain's constraints are part of its value.
    crate::schemas::bump_resolve_epoch();
    for d in &mut domains {
        if crate::pgtypes::shadowed_by_catalog(&d.name) {
            d.name = format!("public.{}", d.name);
        }
    }
    PLAN_USER_DOMAINS.with(|d| *d.borrow_mut() = domains);
}

/// Is any domain's key under `prefix` (`schema.`)?
pub(crate) fn any_domain_with_prefix(prefix: &str) -> bool {
    PLAN_USER_DOMAINS.with(|d| d.borrow().iter().any(|d| d.name.starts_with(prefix)))
}

/// A domain by (case-folded unless quoted) name.
pub fn user_domain(name: &str) -> Option<Domain> {
    let trimmed = name.trim();
    // As `user_enum`: a parsed name is compared as it is.
    let target = match trimmed.strip_prefix('"').and_then(|r| r.strip_suffix('"')) {
        // `"int"` is the whole key (`pgtypes::user_type_key`).
        Some(_) if crate::pgtypes::is_quoted_grammar_name(trimmed) => trimmed.to_string(),
        Some(inner) => inner.to_string(),
        None => trimmed.to_string(),
    };
    let target = match target.strip_prefix("public.") {
        Some(bare) if !crate::pgtypes::shadowed_by_catalog(bare) => bare.to_string(),
        _ => target,
    };
    PLAN_USER_DOMAINS
        .with(|d| d.borrow().iter().find(|x| x.name == target).cloned())
        .or_else(|| system_domains().iter().find(|x| x.name == target).cloned())
}

/// `information_schema`'s five domains (`information_schema.sql`), with
/// PostgreSQL 15.19's oids, constraints and defaults.
pub fn system_domains() -> &'static [Domain] {
    static DOMAINS: std::sync::OnceLock<Vec<Domain>> = std::sync::OnceLock::new();
    DOMAINS.get_or_init(|| {
        let d = |name: &str, oid, base: &str, typmod, checks: &[(&str, &str)], default: Option<&str>| {
            Domain {
                name: format!("information_schema.{name}"),
                oid,
                base: base.to_string(),
                typmod,
                not_null: false,
                checks: checks
                    .iter()
                    .map(|(n, e)| (n.to_string(), e.to_string()))
                    .collect(),
                not_valid: Vec::new(),
                default_sql: default.map(str::to_string),
                // `character_data` and `yes_or_no` are declared `COLLATE "C"`.
                collation: matches!(name, "character_data" | "yes_or_no").then(|| "C".to_string()),
            }
        };
        vec![
            d(
                "cardinal_number",
                13693,
                "int4",
                -1,
                &[("cardinal_number_domain_check", "VALUE >= 0")],
                None,
            ),
            d("character_data", 13696, "varchar", -1, &[], None),
            d("sql_identifier", 13698, "name", -1, &[], None),
            d(
                "time_stamp",
                13704,
                "timestamptz",
                2,
                &[],
                Some("CURRENT_TIMESTAMP(2)"),
            ),
            d(
                "yes_or_no",
                13706,
                "varchar",
                7,
                &[(
                    "yes_or_no_check",
                    "(VALUE)::text = ANY ((ARRAY['YES'::character varying, 'NO'::character varying])::text[])",
                )],
                None,
            ),
        ]
    })
}

/// A domain's name by its type oid.
pub fn domain_name_of_oid(oid: i64) -> Option<String> {
    PLAN_USER_DOMAINS
        .with(|d| {
            d.borrow()
                .iter()
                .find(|x| x.oid == oid)
                .map(|x| x.name.clone())
        })
        .or_else(|| {
            system_domains()
                .iter()
                .find(|x| x.oid == oid)
                .map(|x| x.name.clone())
        })
}

/// A domain's base type, for the wire.
pub fn domain_base(name: &str) -> Option<String> {
    user_domain(name).map(|d| d.base)
}

/// `getBaseTypeAndTypmod`: a domain's innermost base type, the type
/// modifier a value is coerced to on its way into the domain, and the
/// domains of the chain, outermost first. `None` when `name` is no domain.
///
/// The modifier is the INNERMOST domain's (`typtypmod`): a domain over a
/// domain cannot declare one of its own, so `dc3n` over `dc3 char(3)` is
/// `bpchar` of width 3 although its own `typtypmod` is -1 (15.19).
pub fn base_type_and_typmod(name: &str) -> Option<(String, i32, Vec<Domain>)> {
    let mut chain: Vec<Domain> = Vec::new();
    let mut base = name.to_string();
    // Bounded: a catalog cannot hold a cycle, but a bad one must not hang.
    while let Some(d) = user_domain(&base) {
        if chain.len() > 16 || d.base == base {
            break;
        }
        base = d.base.clone();
        chain.push(d);
    }
    let typmod = chain.last()?.typmod;
    Some((base, typmod, chain))
}

/// The collation a domain declared, its own or, without a COLLATE clause,
/// the one of the domain it is over (`DefineDomain` copies the base type's
/// `typcollation`); `None` when no domain in the chain declared one, and so
/// the innermost base type's collation is the domain's.
pub fn declared_collation(name: &str) -> Option<String> {
    base_type_and_typmod(name)?
        .2
        .into_iter()
        .find_map(|d| d.collation)
}

/// Check `value` against domain `name`: 23502 for a NULL the domain refuses,
/// 23514 naming the first CHECK that is false. A domain over a domain
/// answers to every domain of its chain (`check_chain`).
pub fn domain_check(name: &str, value: &Bson) -> Result<()> {
    match base_type_and_typmod(name) {
        Some((_, _, chain)) => check_chain(&chain, value),
        None => Ok(()),
    }
}

/// One `CoerceToDomain` to `chain[0]` (`base_type_and_typmod`'s chain,
/// outermost first): every domain's constraints, the innermost domain's
/// first, each error naming the domain coerced to (15.19, RP-845).
pub fn check_chain(chain: &[Domain], value: &Bson) -> Result<()> {
    let Some(outer) = chain.first() else {
        return Ok(());
    };
    for d in chain.iter().rev() {
        check_domain_as(d, value, outer)?;
    }
    Ok(())
}

thread_local! {
    /// Set while a cast that is no coercion is evaluated (`relabel`).
    static RELABELLING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Run `f` as the evaluation of a cast whose operand is already of the
/// target type: `coerce_type` returns such an expression as it is, so no
/// domain constraint is checked. A value stored before a CHECK added `NOT
/// VALID` reads back through it (15.19, RP-655). The value is still read
/// as the domain's base type at its modifier, which only restores what
/// the stored form drops (a `char(n)` domain's blanks).
pub(crate) fn relabel<T>(f: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            RELABELLING.with(|r| r.set(self.0));
        }
    }
    let _restore = Restore(RELABELLING.with(|r| r.replace(true)));
    f()
}

/// Whether a `relabel` is being evaluated.
pub(crate) fn relabelling() -> bool {
    RELABELLING.with(std::cell::Cell::get)
}

/// Whether the type names `a` and `b` name one domain (by its oid).
pub fn same_domain(a: &str, b: &str) -> bool {
    match (user_domain(a), user_domain(b)) {
        (Some(a), Some(b)) => a.oid == b.oid,
        _ => false,
    }
}

/// The domain as `domain_check_input`'s errors name it, `format_type_be`:
/// qualified only when its schema is off the search path, and each part
/// quoted as `quote_identifier` quotes it (`"Mx839"`, RP-845).
fn format_type_be(d: &Domain) -> String {
    crate::regtype_text(d.oid)
}

/// `d`'s own constraints, checked for a coercion to `coerced_to`, the
/// domain the errors name (`value for domain dd violates check constraint
/// "d_check"`, 15.19): `ExecEvalConstraintCheck` names the `CoerceToDomain`'s
/// `resulttype` by `format_type_be`.
fn check_domain_as(d: &Domain, value: &Bson, coerced_to: &Domain) -> Result<()> {
    if relabelling() {
        return Ok(());
    }
    if *value == Bson::Null && d.not_null {
        return Err(Error::Sqlstate(
            "23502",
            format!(
                "domain {} does not allow null values",
                format_type_be(coerced_to)
            ),
        ));
    }
    // Every CHECK is evaluated on NULL too; `value > 0` is NULL, which
    // passes, but `value IS NOT NULL` fails.
    for (cname, expr) in &d.checks {
        let Some(node) = check_node(&d.base, expr)? else {
            continue;
        };
        if check_fails(&d.base, expr, &node, value)? {
            return Err(Error::Sqlstate(
                "23514",
                format!(
                    "value for domain {} violates check constraint \"{cname}\"",
                    format_type_be(coerced_to)
                ),
            ));
        }
    }
    Ok(())
}

thread_local! {
    /// The verdicts of CHECKs that read nothing but their value, by base
    /// type, expression and value: `information_schema`'s columns cast to
    /// `cardinal_number` once a row each, and evaluating `VALUE >= 0` every
    /// time was a quarter of a view's time (RP-131).
    static CHECK_VERDICTS: std::cell::RefCell<std::collections::HashMap<(String, String, i64, u8), bool>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// Whether the CHECK `expr` (prepared as `node`) is false for `value`. An
/// integer, boolean or NULL value of a CHECK built only of operators,
/// casts and constants -- no function, which may be volatile, and no
/// subquery -- answers the same every time, under any session setting, and
/// is remembered.
fn check_fails(
    base: &str,
    expr: &str,
    node: &pg_query::protobuf::Node,
    value: &Bson,
) -> Result<bool> {
    let key = match value {
        Bson::Int32(v) => Some((i64::from(*v), 0u8)),
        Bson::Int64(v) => Some((*v, 1)),
        Bson::Boolean(b) => Some((i64::from(*b), 2)),
        Bson::Null => Some((0, 3)),
        _ => None,
    }
    .filter(|_| {
        !crate::expr_any(node, &|n| {
            matches!(n.node.as_ref(), Some(N::FuncCall(_) | N::SubLink(_)))
        })
    });
    let Some((v, tag)) = key else {
        return Ok(const_value(node, std::slice::from_ref(value))? == Bson::Boolean(false));
    };
    let k = (base.to_string(), expr.to_string(), v, tag);
    if let Some(hit) = CHECK_VERDICTS.with(|c| c.borrow().get(&k).copied()) {
        return Ok(hit);
    }
    let fails = const_value(node, std::slice::from_ref(value))? == Bson::Boolean(false);
    CHECK_VERDICTS.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 8192 {
            c.clear();
        }
        c.insert(k, fails);
    });
    Ok(fails)
}

/// A domain CHECK's prepared expression (`check_node`).
type CheckNode = Option<std::rc::Rc<pg_query::protobuf::Node>>;

thread_local! {
    /// Each CHECK's expression tree with `VALUE` bound to `$1`, by base type
    /// and expression text. A cast to an `information_schema` domain runs
    /// once a row, and parsing the CHECK again for each was most of an
    /// `information_schema` view's time (RP-131).
    static CHECK_NODES: std::cell::RefCell<std::collections::HashMap<(String, String), CheckNode>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// A domain CHECK's expression, `VALUE` replaced by `$1::<base>`; `None`
/// when the text is not a single expression.
fn check_node(base: &str, expr: &str) -> Result<CheckNode> {
    let key = (base.to_string(), expr.to_string());
    if let Some(hit) = CHECK_NODES.with(|c| c.borrow().get(&key).cloned()) {
        return Ok(hit);
    }
    let parsed =
        pg_query::parse(&format!("SELECT {expr}")).map_err(|e| Error::Parse(e.to_string()))?;
    let node = parsed
        .protobuf
        .stmts
        .first()
        .and_then(|s| s.stmt.as_ref())
        .and_then(|s| s.node.clone())
        .and_then(|n| match n {
            N::SelectStmt(sel) => sel.target_list.first().and_then(|t| t.node.clone()),
            _ => None,
        })
        .and_then(|n| match n {
            N::ResTarget(rt) => rt.val.map(|v| *v),
            _ => None,
        });
    let node = match node {
        Some(mut node) => {
            // `VALUE` is the value being checked, typed as the base type.
            walk_expr(&mut node, &mut |n| {
                if let Some(N::ColumnRef(c)) = n.node.as_ref() {
                    if column_ref_name(c).is_some_and(|v| v.eq_ignore_ascii_case("value"))
                        && c.fields.len() == 1
                    {
                        *n = pg_query::protobuf::Node {
                            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                                arg: Some(Box::new(pg_query::protobuf::Node {
                                    node: Some(N::ParamRef(pg_query::protobuf::ParamRef {
                                        number: 1,
                                        location: -1,
                                    })),
                                })),
                                type_name: Some(type_name_node(base)),
                                location: -1,
                            }))),
                        };
                    }
                }
                Ok(())
            })?;
            Some(std::rc::Rc::new(node))
        }
        None => None,
    };
    CHECK_NODES.with(|c| c.borrow_mut().insert(key, node.clone()));
    Ok(node)
}

/// A constraint list's pieces: NOT NULL, named CHECKs (unnamed ones take
/// `<domain>_check`, then `<domain>_check1`, ... as PostgreSQL numbers
/// them), and a DEFAULT.
type DomainConstraints = (Option<bool>, Vec<(String, String)>, Option<String>);

fn constraints_of(
    domain: &str,
    nodes: &[pg_query::protobuf::Node],
    existing: &[String],
    base: Option<&str>,
) -> Result<DomainConstraints> {
    use pg_query::protobuf::ConstrType as CT;
    let mut not_null = None;
    let mut checks: Vec<(String, String)> = Vec::new();
    let mut default = None;
    for n in nodes {
        let Some(N::Constraint(k)) = n.node.as_ref() else {
            continue;
        };
        match CT::try_from(k.contype) {
            Ok(CT::ConstrNotnull) => not_null = Some(true),
            Ok(CT::ConstrNull) => not_null = Some(false),
            Ok(CT::ConstrCheck) => {
                let raw = k
                    .raw_expr
                    .as_deref()
                    .ok_or_else(|| Error::Parse("CHECK without an expression".into()))?;
                let name = if k.conname.is_empty() {
                    // Named after `integer`, not the key `"integer"`, and
                    // after `sd`, not the key `s.sd`: `domainAddConstraint`
                    // chooses it from the domain's own name, which the
                    // schema is not part of (`sd_check`, 15.19; RP-553).
                    let (_, bare) = crate::schemas::split_key(domain);
                    let domain = crate::pgtypes::user_type_catalog_name(&bare);
                    let mut candidate = format!("{domain}_check");
                    let mut i = 0;
                    while existing.contains(&candidate)
                        || checks.iter().any(|(c, _)| *c == candidate)
                    {
                        i += 1;
                        candidate = format!("{domain}_check{i}");
                    }
                    candidate
                } else {
                    k.conname.clone()
                };
                if let Some(base) = base {
                    // `domainAddConstraint` coerces the CHECK to boolean
                    // under a parse state with no query text (RP-813).
                    let def = secantus_pgcatalog::TableDef::new(
                        "",
                        vec![secantus_pgcatalog::Column::new("value", base, false)],
                    );
                    crate::optype::check_constraint(raw, "", &def)
                        .inspect_err(|_| crate::set_error_unpositioned())?;
                }
                checks.push((name, deparse_expr(raw)?));
            }
            Ok(CT::ConstrDefault) => {
                let raw = k
                    .raw_expr
                    .as_deref()
                    .ok_or_else(|| Error::Parse("DEFAULT without an expression".into()))?;
                // `DefineDomain` cooks it as a column's (RP-881).
                crate::default_expr::analyse_unpositioned(raw)?;
                default = Some(deparse_expr(raw)?);
            }
            _ => return Err(Error::Unsupported("this domain constraint".into())),
        }
    }
    Ok((not_null, checks, default))
}

fn domain_name(parts: &[pg_query::protobuf::Node]) -> String {
    let names: Vec<String> = parts
        .iter()
        .filter_map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.clone()),
            _ => None,
        })
        .collect();
    match names.as_slice() {
        [bare] => crate::pgtypes::user_type_key(bare),
        [schema, bare] if schema == "public" => crate::pgtypes::user_type_key(bare),
        _ => names.join("."),
    }
}

/// `CREATE DOMAIN name AS type [constraints]`.
pub(crate) fn plan_create_domain(c: &pg_query::protobuf::CreateDomainStmt) -> Result<Statement> {
    // An unqualified name lands in the path's first schema
    // (`QualifiedNameGetCreationNamespace`), kept as `schema.name` as a
    // qualified one is.
    let name = match c.domainname.as_slice() {
        [only] => match (only.node.as_ref(), crate::schemas::creation_schema()?) {
            (Some(N::String(s)), schema) if schema != "public" => format!("{schema}.{}", s.sval),
            _ => domain_name(&c.domainname),
        },
        _ => domain_name(&c.domainname),
    };
    let tn = c
        .type_name
        .as_ref()
        .ok_or_else(|| Error::Parse("CREATE DOMAIN without a type".into()))?;
    let base = type_name_of(tn);
    // `DefineDomain`: the COLLATE clause's collation is looked up first
    // (42704), then refused over a base type with no collation (42804,
    // naming the base type), before any constraint is read.
    let collation = match c.coll_clause.as_deref() {
        Some(cc) => {
            let coll = collation::clause_name(cc);
            collation::resolve(&coll)?;
            if !collation::collatable(&base) {
                return Err(Error::DatatypeMismatch(format!(
                    "collations are not supported by type {}",
                    display_type(&base)
                )));
            }
            Some(coll)
        }
        None => None,
    };
    let (not_null, checks, default_sql) = constraints_of(&name, &c.constraints, &[], Some(&base))?;
    check_typmod(tn)?;
    Ok(Statement::CreateDomain(Domain {
        name,
        oid: 0,
        base,
        typmod: declared_typmod(tn),
        not_null: not_null.unwrap_or(false),
        checks,
        not_valid: Vec::new(),
        default_sql,
        collation,
    }))
}

/// What an `ALTER DOMAIN` does.
#[derive(Debug, Clone, PartialEq)]
pub enum DomainChange {
    SetDefault(Option<String>),
    NotNull(bool),
    /// `ADD CONSTRAINT name CHECK (expr) [NOT VALID]`.
    AddCheck {
        name: String,
        expr: String,
        /// `NOT VALID`: the stored values are not checked.
        not_valid: bool,
    },
    /// `VALIDATE CONSTRAINT name`.
    Validate(String),
    DropConstraint {
        name: String,
        missing_ok: bool,
    },
}

/// `ALTER DOMAIN name ...`.
pub(crate) fn plan_alter_domain(a: &pg_query::protobuf::AlterDomainStmt) -> Result<Statement> {
    let name = domain_name(&a.type_name);
    let change = match a.subtype.as_str() {
        "T" => DomainChange::SetDefault(match a.def.as_deref() {
            Some(expr) => {
                // `AlterDomainDefault` finds the domain, then cooks the
                // default as a column's (RP-881); a missing domain is the
                // executor's 42704.
                if user_domain(&name).is_some() {
                    crate::default_expr::analyse_unpositioned(expr)?;
                }
                Some(deparse_expr(expr)?)
            }
            None => None,
        }),
        "N" => DomainChange::NotNull(false),
        "O" => DomainChange::NotNull(true),
        "C" => {
            let base = user_domain(&name).map(|d| d.base);
            let existing = user_domain(&name)
                .map(|d| d.checks.into_iter().map(|(n, _)| n).collect::<Vec<_>>())
                .unwrap_or_default();
            let nodes: Vec<pg_query::protobuf::Node> =
                a.def.as_deref().cloned().into_iter().collect();
            let (_, mut checks, _) = constraints_of(&name, &nodes, &existing, base.as_deref())?;
            let (cname, expr) = checks
                .pop()
                .ok_or_else(|| Error::Unsupported("this ALTER DOMAIN constraint".into()))?;
            // `initially_valid` is `!skip_validation` (`transformConstraintAttrs`).
            let not_valid = nodes
                .iter()
                .any(|n| matches!(n.node.as_ref(), Some(N::Constraint(k)) if k.skip_validation));
            DomainChange::AddCheck {
                name: cname,
                expr,
                not_valid,
            }
        }
        "V" => DomainChange::Validate(a.name.clone()),
        "X" => DomainChange::DropConstraint {
            name: a.name.clone(),
            missing_ok: a.missing_ok,
        },
        _ => return Err(Error::Unsupported("this ALTER DOMAIN".into())),
    };
    let written = a
        .type_name
        .iter()
        .filter_map(|n| match n.node.as_ref() {
            Some(N::String(s)) => Some(s.sval.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(".");
    Ok(Statement::AlterDomain {
        name,
        written,
        change,
    })
}

/// The `SET DEFAULT` a column inheriting its domain's default takes when the
/// domain's default changes (`None`: DROP DEFAULT).
pub fn inherited_default(
    column: &str,
    pg_type: &str,
    sql: Option<&str>,
) -> Result<AlterTableAction> {
    let Some(sql) = sql else {
        return Ok(AlterTableAction::SetDefault {
            column: column.to_string(),
            value: None,
            expr: None,
            sql: None,
            from_domain: true,
        });
    };
    let raw = parse_default_sql(sql)?;
    let (value, expr) = match cooked_default_value_or_expr(&raw, pg_type, &[])? {
        DefaultSpec::Value(v) => (Some(v), None),
        DefaultSpec::Expr(e) => (None, Some(e)),
    };
    let sql = match &value {
        Some(v) => constant_default_sql(&raw, pg_type, v),
        None => ruleutils_default(&raw),
    };
    Ok(AlterTableAction::SetDefault {
        column: column.to_string(),
        value,
        expr,
        sql,
        from_domain: true,
    })
}

/// A DEFAULT's SQL as the expression node it parses to.
pub(crate) fn parse_default_sql(sql: &str) -> Result<pg_query::protobuf::Node> {
    pg_query::parse(&format!("SELECT {sql}"))
        .map_err(|e| Error::Parse(e.to_string()))?
        .protobuf
        .stmts
        .first()
        .and_then(|s| s.stmt.clone())
        .and_then(|s| match s.node {
            Some(N::SelectStmt(sel)) => sel.target_list.first().cloned(),
            _ => None,
        })
        .and_then(|t| match t.node {
            Some(N::ResTarget(rt)) => rt.val.map(|v| *v),
            _ => None,
        })
        .ok_or_else(|| Error::Parse(format!("a default of {sql}")))
}

//! Small `ALTER`s of objects whose catalogs live elsewhere: `ALTER
//! EXTENSION ... UPDATE`, `ALTER OPERATOR ... OWNER TO`, and `ALTER
//! COLLATION ... RENAME TO` / `REFRESH VERSION`. The executor checks and
//! applies them.

use super::*;

/// One of the statements.
#[derive(Debug, Clone, PartialEq)]
pub enum MiscAlter {
    /// `ALTER EXTENSION name UPDATE [TO version]`.
    ExtensionUpdate {
        name: String,
        version: Option<String>,
    },
    /// `ALTER OPERATOR name (left, right) OWNER TO role`, `left` `None`
    /// for a prefix operator.
    OperatorOwner {
        name: String,
        left: Option<String>,
        right: String,
        owner: String,
    },
    /// `ALTER COLLATION name RENAME TO new`.
    CollationRename { name: String, to: String },
    /// `ALTER COLLATION name REFRESH VERSION`.
    CollationRefresh { name: String },
}

impl MiscAlter {
    /// The command tag.
    pub fn tag(&self) -> &'static str {
        match self {
            MiscAlter::ExtensionUpdate { .. } => "ALTER EXTENSION",
            MiscAlter::OperatorOwner { .. } => "ALTER OPERATOR",
            MiscAlter::CollationRename { .. } | MiscAlter::CollationRefresh { .. } => {
                "ALTER COLLATION"
            }
        }
    }
}

/// The last part of a qualified name list: collations live in `public`.
fn last_name(items: &[pg_query::protobuf::Node]) -> String {
    string_list(items).pop().unwrap_or_default()
}

pub(crate) fn plan_extension_update(
    a: &pg_query::protobuf::AlterExtensionStmt,
) -> Result<Statement> {
    let version = a.options.iter().find_map(|o| match o.node.as_ref() {
        Some(N::DefElem(e)) if e.defname == "new_version" => {
            match e.arg.as_deref()?.node.as_ref()? {
                N::String(s) => Some(s.sval.clone()),
                _ => None,
            }
        }
        _ => None,
    });
    Ok(Statement::MiscAlter(MiscAlter::ExtensionUpdate {
        name: a.extname.clone(),
        version,
    }))
}

pub(crate) fn plan_operator_owner(a: &pg_query::protobuf::AlterOwnerStmt) -> Result<Statement> {
    let Some(N::ObjectWithArgs(o)) = a.object.as_deref().and_then(|o| o.node.as_ref()) else {
        return Err(Error::Parse("ALTER OPERATOR without an operator".into()));
    };
    let name = string_list(&o.objname).pop().unwrap_or_default();
    let types: Vec<Option<String>> = o
        .objargs
        .iter()
        .map(|n| match n.node.as_ref() {
            Some(N::TypeName(tn)) => Some(type_name_of(tn)),
            _ => None,
        })
        .collect();
    let (left, right) = match types.as_slice() {
        [l, Some(r)] => (l.clone(), r.clone()),
        [Some(r)] => (None, r.clone()),
        _ => {
            return Err(Error::Parse(
                "ALTER OPERATOR needs its argument types".into(),
            ))
        }
    };
    Ok(Statement::MiscAlter(MiscAlter::OperatorOwner {
        name,
        left,
        right,
        owner: a.newowner.as_ref().map(role_spec_name).unwrap_or_default(),
    }))
}

pub(crate) fn plan_collation_rename(r: &pg_query::protobuf::RenameStmt) -> Result<Statement> {
    let name = match r.object.as_deref().and_then(|o| o.node.as_ref()) {
        Some(N::List(l)) => last_name(&l.items),
        Some(N::String(s)) => s.sval.clone(),
        _ => return Err(Error::Parse("ALTER COLLATION without a collation".into())),
    };
    Ok(Statement::MiscAlter(MiscAlter::CollationRename {
        name,
        to: r.newname.clone(),
    }))
}

pub(crate) fn plan_collation_refresh(
    a: &pg_query::protobuf::AlterCollationStmt,
) -> Result<Statement> {
    Ok(Statement::MiscAlter(MiscAlter::CollationRefresh {
        name: last_name(&a.collname),
    }))
}

/// `CREATE / DROP / ALTER CONVERSION`.
#[derive(Debug, Clone, PartialEq)]
pub enum ConversionOp {
    /// `CREATE [DEFAULT] CONVERSION name FOR 'src' TO 'dst' FROM function`.
    Create {
        name: Vec<String>,
        for_encoding: String,
        to_encoding: String,
        function: Vec<String>,
        default: bool,
    },
    /// `DROP CONVERSION [IF EXISTS] names [CASCADE]`.
    Drop {
        names: Vec<Vec<String>>,
        if_exists: bool,
    },
    /// `ALTER CONVERSION name RENAME TO new`.
    Rename { name: Vec<String>, to: String },
    /// `ALTER CONVERSION name OWNER TO role`.
    Owner { name: Vec<String>, owner: String },
    /// `ALTER CONVERSION name SET SCHEMA s`.
    SetSchema { name: Vec<String>, schema: String },
}

impl ConversionOp {
    pub fn tag(&self) -> &'static str {
        match self {
            ConversionOp::Create { .. } => "CREATE CONVERSION",
            ConversionOp::Drop { .. } => "DROP CONVERSION",
            _ => "ALTER CONVERSION",
        }
    }
}

fn name_parts(n: Option<&pg_query::protobuf::Node>) -> Vec<String> {
    match n.and_then(|n| n.node.as_ref()) {
        Some(N::List(l)) => string_list(&l.items),
        Some(N::String(s)) => vec![s.sval.clone()],
        _ => Vec::new(),
    }
}

pub(crate) fn plan_create_conversion(
    c: &pg_query::protobuf::CreateConversionStmt,
) -> Result<Statement> {
    Ok(Statement::Conversion(ConversionOp::Create {
        name: string_list(&c.conversion_name),
        for_encoding: c.for_encoding_name.clone(),
        to_encoding: c.to_encoding_name.clone(),
        function: string_list(&c.func_name),
        default: c.def,
    }))
}

pub(crate) fn plan_drop_conversion(d: &pg_query::protobuf::DropStmt) -> Result<Statement> {
    Ok(Statement::Conversion(ConversionOp::Drop {
        names: d.objects.iter().map(|o| name_parts(Some(o))).collect(),
        if_exists: d.missing_ok,
    }))
}

pub(crate) fn plan_rename_conversion(r: &pg_query::protobuf::RenameStmt) -> Result<Statement> {
    Ok(Statement::Conversion(ConversionOp::Rename {
        name: name_parts(r.object.as_deref()),
        to: r.newname.clone(),
    }))
}

pub(crate) fn plan_conversion_owner(a: &pg_query::protobuf::AlterOwnerStmt) -> Result<Statement> {
    Ok(Statement::Conversion(ConversionOp::Owner {
        name: name_parts(a.object.as_deref()),
        owner: a.newowner.as_ref().map(role_spec_name).unwrap_or_default(),
    }))
}

pub(crate) fn plan_conversion_schema(
    a: &pg_query::protobuf::AlterObjectSchemaStmt,
) -> Result<Statement> {
    Ok(Statement::Conversion(ConversionOp::SetSchema {
        name: name_parts(a.object.as_deref()),
        schema: a.newschema.clone(),
    }))
}

/// An encoding's number and canonical name (`pg_char_to_encoding`), by
/// any of PostgreSQL's names for it.
pub fn encoding(name: &str) -> Option<(i32, &'static str)> {
    let canonical = crate::builtins_text::encoding_by_name(name)?;
    let id = crate::scalar::PG_ENCODINGS
        .iter()
        .position(|n| *n == canonical)?;
    Some((i32::try_from(id).ok()?, canonical))
}

/// An encoding's canonical name by number (`pg_encoding_to_char`).
pub fn encoding_name(id: i64) -> Option<&'static str> {
    usize::try_from(id)
        .ok()
        .and_then(|i| crate::scalar::PG_ENCODINGS.get(i))
        .copied()
}

/// `CREATE / DROP ACCESS METHOD`.
#[derive(Debug, Clone, PartialEq)]
pub enum AccessMethodOp {
    /// `CREATE ACCESS METHOD name TYPE TABLE | INDEX HANDLER function`:
    /// `kind` is `t` or `i`, as `pg_am.amtype` holds it.
    Create {
        name: String,
        kind: char,
        handler: Vec<String>,
    },
    /// `DROP ACCESS METHOD [IF EXISTS] names [CASCADE]`.
    Drop {
        names: Vec<String>,
        if_exists: bool,
        cascade: bool,
    },
}

impl AccessMethodOp {
    pub fn tag(&self) -> &'static str {
        match self {
            AccessMethodOp::Create { .. } => "CREATE ACCESS METHOD",
            AccessMethodOp::Drop { .. } => "DROP ACCESS METHOD",
        }
    }
}

pub(crate) fn plan_create_am(c: &pg_query::protobuf::CreateAmStmt) -> Result<Statement> {
    Ok(Statement::AccessMethod(AccessMethodOp::Create {
        name: c.amname.clone(),
        kind: c.amtype.chars().next().unwrap_or('t'),
        handler: string_list(&c.handler_name),
    }))
}

pub(crate) fn plan_drop_am(d: &pg_query::protobuf::DropStmt) -> Result<Statement> {
    Ok(Statement::AccessMethod(AccessMethodOp::Drop {
        names: d.objects.iter().flat_map(|o| name_parts(Some(o))).collect(),
        if_exists: d.missing_ok,
        cascade: pg_query::protobuf::DropBehavior::try_from(d.behavior)
            == Ok(pg_query::protobuf::DropBehavior::DropCascade),
    }))
}

/// The index access methods PostgreSQL itself has (`pg_am`, `amtype` `i`).
pub const BUILTIN_INDEX_AMS: [&str; 6] = ["btree", "hash", "gist", "gin", "spgist", "brin"];

thread_local! {
    /// The database's own access methods: `(name, amtype)`.
    static USER_AMS: std::cell::RefCell<Vec<(String, char, i64)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Install the database's access methods for the statements that follow.
pub fn set_user_access_methods(ams: Vec<(String, char, i64)>) {
    USER_AMS.with(|a| *a.borrow_mut() = ams);
}

/// A user access method's `amtype`.
pub(crate) fn user_access_method(name: &str) -> Option<char> {
    USER_AMS.with(|a| {
        a.borrow()
            .iter()
            .find(|(n, ..)| n == name)
            .map(|(_, k, _)| *k)
    })
}

/// The table access method `USING am` names, checked as PostgreSQL's
/// `get_table_am_oid` checks it: `None` for `heap` (and no clause), the
/// name for one of the database's own.
pub(crate) fn table_access_method(name: &str) -> Result<Option<String>> {
    if name.is_empty() || name == "heap" {
        return Ok(None);
    }
    match user_access_method(name) {
        Some('t') => Ok(Some(name.to_string())),
        Some(_) => Err(Error::Sqlstate(
            "55000",
            format!("access method \"{name}\" is not of type TABLE"),
        )),
        None if BUILTIN_INDEX_AMS.contains(&name) => Err(Error::Sqlstate(
            "55000",
            format!("access method \"{name}\" is not of type TABLE"),
        )),
        None => Err(Error::Sqlstate(
            "42704",
            format!("access method \"{name}\" does not exist"),
        )),
    }
}

/// An operator class (`pg_opclass`): one of PostgreSQL's, or a user's.
#[derive(Debug, Clone, PartialEq)]
pub struct OpClass {
    pub oid: i64,
    pub method: i64,
    pub schema: String,
    pub name: String,
    pub family: i64,
    pub intype: i64,
    pub default: bool,
}

static OPCLASSES: std::sync::OnceLock<Vec<OpClass>> = std::sync::OnceLock::new();

thread_local! {
    static USER_OPCLASSES: std::cell::RefCell<std::rc::Rc<Vec<OpClass>>> =
        std::cell::RefCell::new(std::rc::Rc::new(Vec::new()));
}

/// Install PostgreSQL's operator classes, once.
pub fn install_opclasses(load: impl FnOnce() -> Vec<OpClass>) {
    OPCLASSES.get_or_init(load);
}

/// The database's own operator classes, for the statements that follow.
pub fn set_user_opclasses(classes: Vec<OpClass>) {
    USER_OPCLASSES.with(|c| *c.borrow_mut() = std::rc::Rc::new(classes));
}

/// PostgreSQL's operator classes.
pub fn builtin_opclasses() -> &'static [OpClass] {
    OPCLASSES.get().map_or(&[], Vec::as_slice)
}

/// Every operator class: PostgreSQL's, then the database's.
pub fn all_opclasses() -> Vec<OpClass> {
    let mut all = builtin_opclasses().to_vec();
    USER_OPCLASSES.with(|c| all.extend(c.borrow().iter().cloned()));
    all
}

/// An index access method's oid.
pub fn method_oid(method: &str) -> Option<i64> {
    Some(match method {
        "btree" => 403,
        "hash" => 405,
        "gist" => 783,
        "gin" => 2742,
        "spgist" => 4000,
        "brin" => 3580,
        _ => {
            return USER_AMS.with(|a| {
                a.borrow()
                    .iter()
                    .find(|(n, k, _)| n == method && *k == 'i')
                    .map(|(.., oid)| *oid)
            })
        }
    })
}

/// The index access method whose oid is `oid`.
pub fn method_name(oid: i64) -> Option<String> {
    let builtin = ["btree", "hash", "gist", "gin", "spgist", "brin"];
    if let Some(m) = builtin.into_iter().find(|m| method_oid(m) == Some(oid)) {
        return Some(m.into());
    }
    USER_AMS.with(|a| {
        let all = a.borrow();
        let of = all.iter().find(|(_, k, o)| *k == 'i' && *o == oid);
        of.map(|(n, ..)| n.clone())
    })
}

/// The class `[schema.]name` of `method` names: in that schema, or the
/// first schema on the search path holding one (`pg_catalog` first).
pub fn find_opclass(method: &str, parts: &[String]) -> Option<OpClass> {
    let oid = method_oid(method)?;
    let all = all_opclasses();
    let of = |schema: &str, name: &str| {
        all.iter()
            .find(|o| o.method == oid && o.schema == schema && o.name == name)
            .cloned()
    };
    match parts {
        [schema, name] => of(schema, name),
        [name] => std::iter::once("pg_catalog".to_string())
            .chain(crate::schemas::search_path())
            .find_map(|s| of(&s, name)),
        _ => None,
    }
}

/// Does access method `method` have an operator class named `parts`?
pub(crate) fn opclass_exists(method: &str, parts: &[String]) -> bool {
    find_opclass(method, parts).is_some()
}

/// `GetDefaultOpClass` of `method` for a type an extension makes, whose
/// classes are among the database's.
pub(crate) fn extension_default_opclass(method: &str, pg_type: &str) -> Option<OpClass> {
    let (method, ty) = (method_oid(method)?, crate::user_casts::type_oid(pg_type)?);
    USER_OPCLASSES.with(|c| {
        c.borrow()
            .iter()
            .find(|o| o.default && o.method == method && o.intype == ty)
            .cloned()
    })
}

/// Is the class visible by its bare name (`OpclassIsVisible`)?
pub fn opclass_visible(o: &OpClass) -> bool {
    let method = o.method;
    let all = all_opclasses();
    std::iter::once("pg_catalog".to_string())
        .chain(crate::schemas::search_path())
        .find_map(|s| {
            all.iter()
                .find(|c| c.method == method && c.schema == s && c.name == o.name)
                .map(|c| c.oid)
        })
        == Some(o.oid)
}

/// `opclass` of `method` for a key of `pg_type`, as `ResolveOpClass`
/// takes an explicit class: `Some(class)` when it accepts the type (its
/// input type, `varchar` for `text`'s, or a polymorphic one the type is an
/// instance of), `None` when it does not.
pub(crate) fn explicit_opclass(method: &str, parts: &[String], pg_type: &str) -> Option<OpClass> {
    let o = find_opclass(method, parts)?;
    // A domain's key is its base type's (`getBaseType`).
    let ty = match crate::domains::user_domain(pg_type) {
        Some(d) => d.base.to_ascii_lowercase(),
        None => pg_type.trim().to_ascii_lowercase(),
    };
    let type_oid = crate::pgtypes::oid_of_name(&ty)
        .or_else(|| crate::user_enum(&ty).map(|e| e.0))
        .or_else(|| crate::user_composite_oid(&ty))
        .or_else(|| crate::user_casts::type_oid(&ty));
    let intype = o.intype;
    let accepts = Some(intype) == type_oid
        || intype == 25 && matches!(ty.as_str(), "varchar" | "character varying")
        // `cidr` is binary-coercible to `inet` (`IsBinaryCoercible`), so
        // `inet_ops` is its default class too (RP-1437).
        || intype == 869 && ty == "cidr"
        || intype == 2277 && ty.ends_with("[]")
        || intype == 3500 && crate::user_enum(&ty).is_some()
        || intype == 3831 && crate::range::is_range_type(&ty)
        || intype == 4537 && crate::range::is_multirange_type(&ty)
        || intype == 2249 && crate::user_composite(&ty).is_some();
    accepts.then_some(o)
}

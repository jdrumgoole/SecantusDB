//! The objects a DROP takes with it, as dependency.c finds and reports
//! them (RP-1420).
//!
//! `performDeletion` hands the objects named to `findDependentObjects`,
//! which walks `pg_depend` into a list of everything to delete, each entry
//! flagged by how it was reached, and then to `reportDependentObjects`,
//! which tells the client about each: `drop auto-cascades to X` at DEBUG2
//! for one reached by an automatic or internal dependency, `drop cascades
//! to X` (NOTICE) or an error for the others. This module is that walk
//! over the `pg_depend` rows this server serves, and the DEBUG2 half of
//! the report; the NOTICE and the error are still raised by each DROP's
//! own code.

use std::collections::HashMap;

use bson::{Bson, Document};
use pgwire::error::PgWireResult;

use crate::client_messages::DEBUG2;
use crate::PgHandler;

/// `ObjectAddress`: `(classId, objectId, objectSubId)`.
pub(crate) type Address = (i64, i64, i64);

const DEPFLAG_ORIGINAL: u32 = 0x0001;
const DEPFLAG_NORMAL: u32 = 0x0002;
const DEPFLAG_AUTO: u32 = 0x0004;
const DEPFLAG_INTERNAL: u32 = 0x0008;
const DEPFLAG_PARTITION: u32 = 0x0010;
const DEPFLAG_EXTENSION: u32 = 0x0020;
const DEPFLAG_REVERSE: u32 = 0x0040;
const DEPFLAG_SUBOBJECT: u32 = 0x0100;

/// One `pg_depend` row.
#[derive(Clone, Copy)]
struct Depend {
    object: Address,
    referenced: Address,
    deptype: u8,
}

/// `pg_depend`, as its two indexes are scanned: by the depending object and
/// by the referenced one. Equal keys keep the order the rows are served in.
pub(crate) struct DependRows {
    by_object: HashMap<(i64, i64), Vec<Depend>>,
    by_referenced: HashMap<(i64, i64), Vec<Depend>>,
}

impl DependRows {
    fn new(rows: impl IntoIterator<Item = Depend>) -> Self {
        let mut by_object: HashMap<(i64, i64), Vec<Depend>> = HashMap::new();
        let mut by_referenced: HashMap<(i64, i64), Vec<Depend>> = HashMap::new();
        for d in rows {
            by_object
                .entry((d.object.0, d.object.1))
                .or_default()
                .push(d);
            by_referenced
                .entry((d.referenced.0, d.referenced.1))
                .or_default()
                .push(d);
        }
        Self {
            by_object,
            by_referenced,
        }
    }
}

/// `object_address_comparator`: the oid descending, then the class and the
/// sub-object ascending.
///
/// An array type's oid here is its element's and 100,000, but it was made
/// with its element.
fn address_order(a: &Address, b: &Address) -> std::cmp::Ordering {
    let made = |o: &Address| match o.1 - 100_000 {
        element if o.0 == 1247 && element >= 16384 => (element, 1),
        _ => (o.1, 0),
    };
    made(b)
        .cmp(&made(a))
        .then(a.0.cmp(&b.0))
        .then(a.2.cmp(&b.2))
}

/// `stack_address_present_add_flags`: is `object` already being visited?
/// A sub-object is, when its whole object is.
fn stack_present(object: &Address, flags: u32, stack: &mut [(Address, u32)]) -> bool {
    for (this, this_flags) in stack.iter_mut().rev() {
        if object.0 == this.0 && object.1 == this.1 {
            if object.2 == this.2 {
                *this_flags |= flags;
                return true;
            }
            if this.2 == 0 {
                return true;
            }
        }
    }
    false
}

/// `object_address_present_add_flags`: is `object` already a target?
fn target_present(object: &Address, flags: u32, targets: &mut [(Address, u32)]) -> bool {
    let mut found = false;
    for (this, this_flags) in targets.iter_mut().rev() {
        if object.0 == this.0 && object.1 == this.1 {
            if object.2 == this.2 {
                *this_flags |= flags;
                found = true;
            } else if this.2 == 0 {
                // A column of a table already going: nothing more to drop,
                // and its flags are not the table's.
                found = true;
            } else if object.2 == 0 && flags != 0 {
                // The whole table, one of whose columns is a target: the
                // column goes with it.
                *this_flags |= flags | DEPFLAG_SUBOBJECT;
            }
        }
    }
    found
}

/// `findDependentObjects`: add `object` and everything depending on it to
/// `targets`, dependents first. An object PostgreSQL refuses to drop on
/// its own (an index its constraint owns) adds nothing: the DROP's own
/// code raises that error.
fn find_dependent_objects(
    object: Address,
    objflags: u32,
    stack: &mut Vec<(Address, u32)>,
    targets: &mut Vec<(Address, u32)>,
    depend: &DependRows,
    dependees: &mut HashMap<Address, Address>,
) {
    if stack_present(&object, objflags, stack) || target_present(&object, objflags, targets) {
        return;
    }
    // What the object itself depends on: one that is part of another's
    // implementation is dropped by dropping its owner.
    let own = depend.by_object.get(&(object.0, object.1));
    for d in own.into_iter().flatten() {
        if object.2 != 0 && d.object.2 != object.2 {
            continue;
        }
        if !matches!(d.deptype, b'i' | b'e') {
            continue;
        }
        let owner = d.referenced;
        if stack.is_empty() {
            return;
        }
        if stack_present(&owner, 0, stack) {
            continue;
        }
        // The owner is not being dropped: drop it instead, which takes
        // this object with it.
        find_dependent_objects(owner, DEPFLAG_REVERSE, stack, targets, depend, dependees);
        target_present(&object, objflags, targets);
        return;
    }
    // What depends on the object.
    let mut dependents: Vec<(Address, u32)> = Vec::new();
    let referencing = depend.by_referenced.get(&(object.0, object.1));
    for d in referencing.into_iter().flatten() {
        if object.2 != 0 && d.referenced.2 != object.2 {
            continue;
        }
        // The object's own sub-object: implicit.
        if d.object.0 == object.0 && d.object.1 == object.1 && object.2 == 0 {
            continue;
        }
        let subflags = match d.deptype {
            b'n' => DEPFLAG_NORMAL,
            b'a' | b'x' => DEPFLAG_AUTO,
            b'i' => DEPFLAG_INTERNAL,
            b'P' | b'S' => DEPFLAG_PARTITION,
            b'e' => DEPFLAG_EXTENSION,
            _ => continue,
        };
        dependents.push((d.object, subflags));
    }
    dependents.sort_by(|a, b| address_order(&a.0, &b.0));
    stack.push((object, objflags));
    for (other, subflags) in dependents {
        find_dependent_objects(other, subflags, stack, targets, depend, dependees);
    }
    let (_, flags) = stack.pop().expect("the entry pushed above");
    // `extra.dependee`: the object whose walk reached this one.
    if let Some((by, _)) = stack.last() {
        dependees.insert(object, *by);
    }
    targets.push((object, flags));
}

/// The targets of dropping `originals`, in the order `targetObjects`
/// holds them.
fn drop_targets(originals: &[Address], depend: &DependRows) -> Vec<(Address, u32)> {
    drop_targets_with_dependees(originals, depend).0
}

/// [`drop_targets`], with the object each target was reached from.
fn drop_targets_with_dependees(
    originals: &[Address],
    depend: &DependRows,
) -> (Vec<(Address, u32)>, HashMap<Address, Address>) {
    let mut targets = Vec::new();
    let mut dependees = HashMap::new();
    for o in originals {
        find_dependent_objects(
            *o,
            DEPFLAG_ORIGINAL,
            &mut Vec::new(),
            &mut targets,
            depend,
            &mut dependees,
        );
    }
    (targets, dependees)
}

/// `reportDependentObjects`' walk, last target first: the objects it
/// refuses to drop under RESTRICT (`X depends on Y`), each with the
/// object it was reached from.
fn normal_dependents(
    targets: &[(Address, u32)],
    dependees: &HashMap<Address, Address>,
) -> Vec<(Address, Address)> {
    const AUTO: u32 = DEPFLAG_AUTO | DEPFLAG_INTERNAL | DEPFLAG_PARTITION | DEPFLAG_EXTENSION;
    targets
        .iter()
        .rev()
        .filter(|(_, flags)| {
            flags & (DEPFLAG_ORIGINAL | DEPFLAG_SUBOBJECT) == 0 && flags & AUTO == 0
        })
        .filter_map(|(object, _)| Some((*object, *dependees.get(object)?)))
        .collect()
}

/// `reportDependentObjects`' walk, last target first: the objects reported
/// as `drop auto-cascades to`.
fn auto_cascades(targets: &[(Address, u32)]) -> impl Iterator<Item = Address> + '_ {
    const AUTO: u32 = DEPFLAG_AUTO | DEPFLAG_INTERNAL | DEPFLAG_PARTITION | DEPFLAG_EXTENSION;
    targets
        .iter()
        .rev()
        .filter(|(_, flags)| {
            flags & (DEPFLAG_ORIGINAL | DEPFLAG_SUBOBJECT) == 0 && flags & AUTO != 0
        })
        .map(|(object, _)| *object)
}

thread_local! {
    /// How many DROP statements are running, one inside another.
    static DELETIONS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A DROP statement in flight. One a DROP runs as part of itself (a
/// materialized view's relation, a schema's tables) is the same deletion
/// to PostgreSQL, which walks and reports once, for the objects the
/// statement names.
pub(crate) struct Deletion(bool);

impl Deletion {
    pub(crate) fn enter(stmt: &secantus_pgplan::Statement) -> Self {
        use secantus_pgplan::Statement as S;
        let drops = matches!(
            stmt,
            S::DropTable(_)
                | S::DropView { .. }
                | S::DropMatView { .. }
                | S::DropIndex { .. }
                | S::DropSequence { .. }
                | S::DropType { .. }
                | S::DropDomain { .. }
                | S::DropSchema { .. }
                | S::DropOwned { .. }
                | S::DropExtension { .. }
        );
        if drops {
            DELETIONS.with(|d| d.set(d.get() + 1));
        }
        Self(drops)
    }

    /// Is the DROP running now one the client sent, or one a function it
    /// called ran, rather than a part of another DROP?
    fn outermost() -> bool {
        DELETIONS.with(|d| d.get()) <= 1
    }
}

impl Drop for Deletion {
    fn drop(&mut self) {
        if self.0 {
            DELETIONS.with(|d| d.set(d.get() - 1));
        }
    }
}

impl PgHandler {
    fn depend_rows(&self) -> DependRows {
        let def = Self::virtual_table("pg_depend").expect("pg_depend is served");
        let field = |name: &str| def.field_of(name).expect("a pg_depend column");
        let columns = [
            field("classid"),
            field("objid"),
            field("objsubid"),
            field("refclassid"),
            field("refobjid"),
            field("refobjsubid"),
        ];
        let deptype = field("deptype");
        let int = |row: &Document, column: &str| match row.get(column) {
            Some(Bson::Int64(v)) => *v,
            Some(Bson::Int32(v)) => i64::from(*v),
            _ => 0,
        };
        let rows = self
            .virtual_rows("pg_depend", &Document::new())
            .unwrap_or_default();
        DependRows::new(rows.iter().map(|row| {
            let n = |i: usize| int(row, &columns[i]);
            Depend {
                object: (n(0), n(1), n(2)),
                referenced: (n(3), n(4), n(5)),
                deptype: row
                    .get_str(&deptype)
                    .ok()
                    .and_then(|t| t.bytes().next())
                    .unwrap_or(b'n'),
            }
        }))
    }

    /// `reportDependentObjects`' DEBUG2 lines for a DROP of `originals`:
    /// one for each object that goes with them by an automatic or internal
    /// dependency. Asked before anything is dropped, while the catalogs
    /// still describe the objects; `originals` is looked up only when the
    /// lines would reach the client.
    pub(crate) fn report_auto_cascades(
        &self,
        originals: impl FnOnce() -> Vec<Address>,
    ) -> PgWireResult<()> {
        if !Deletion::outermost() || !self.debug_reaches_client(DEBUG2) {
            return Ok(());
        }
        let originals = originals();
        let targets = drop_targets(&originals, &self.depend_rows());
        for (class, oid, sub) in auto_cascades(&targets) {
            if let Some(what) = self.describe_object(class, oid, sub)? {
                self.debug(DEBUG2, format!("drop auto-cascades to {what}"));
            }
        }
        Ok(())
    }

    /// The address of each object in `keys` (catalog keys, `schema.name`
    /// outside `public`) that `catalog` holds; one it does not hold has
    /// none.
    fn named_addresses(
        &self,
        (class, catalog, name_column, schema_column): (i64, &str, &str, &str),
        keys: &[String],
    ) -> Vec<Address> {
        let lit = secantus_pgplan::scalar::quote_literal;
        keys.iter()
            .filter_map(|key| {
                let (schema, bare) = secantus_pgplan::schemas::split_key(key);
                let rows = self
                    .run_sql_rows(
                        &format!(
                            "select o.oid::int8 from pg_catalog.{catalog} o \
                             join pg_catalog.pg_namespace n on n.oid = o.{schema_column} \
                             where o.{name_column}::text = {} and n.nspname::text = {}",
                            lit(&bare),
                            lit(&schema)
                        ),
                        &[],
                    )
                    .ok()?;
                match rows.first()?.first()? {
                    Bson::Int64(oid) => Some((class, *oid, 0)),
                    _ => None,
                }
            })
            .collect()
    }

    /// `reportDependentObjects` under RESTRICT or CASCADE for a DROP of
    /// `originals`, whose description is `what`: the objects reached by a
    /// normal dependency (a view reading a column), as `(description,
    /// address)`, last reached first. RESTRICT refuses with 2BP01 naming
    /// each; CASCADE returns them for the caller to notice and drop.
    pub(crate) fn normal_dependents_of(
        &self,
        what: &str,
        originals: &[Address],
        cascade: bool,
    ) -> PgWireResult<Vec<(String, Address)>> {
        let (targets, dependees) = drop_targets_with_dependees(originals, &self.depend_rows());
        let mut found = Vec::new();
        let mut lines = Vec::new();
        for (object, by) in normal_dependents(&targets, &dependees) {
            let Some(desc) = self.describe_object(object.0, object.1, object.2)? else {
                continue;
            };
            let on = self.describe_object(by.0, by.1, by.2)?.unwrap_or_default();
            lines.push(format!("{desc} depends on {on}"));
            found.push((desc, object));
        }
        if !cascade && !found.is_empty() {
            let mut info = pgwire::error::ErrorInfo::new(
                "ERROR".into(),
                "2BP01".into(), // dependent_objects_still_exist
                format!("cannot drop {what} because other objects depend on it"),
            );
            info.detail = Some(lines.join("\n"));
            info.hint = Some("Use DROP ... CASCADE to drop the dependent objects too.".into());
            return Err(pgwire::error::PgWireError::UserError(Box::new(info)));
        }
        Ok(found)
    }

    /// `DROP COLUMN ... CASCADE`: the views and materialized views that
    /// read column `name` of `table` (as `def` still describes it) go
    /// first, last reached first, named in a `drop cascades to` notice
    /// unless the drop is part of a DROP that names its own (RP-1739).
    pub(crate) fn drop_column_dependents(
        &self,
        table: &str,
        def: &secantus_pgcatalog::TableDef,
        name: &str,
    ) -> PgWireResult<()> {
        let Some(at) = def.columns.iter().position(|c| c.name == name) else {
            return Ok(());
        };
        let column = i64::from(def.attnum(at));
        let what = format!("column {name} of table {table}");
        let found =
            self.normal_dependents_of(&what, &self.column_addresses(table, column), true)?;
        if found.is_empty() {
            return Ok(());
        }
        if DELETIONS.with(|d| d.get()) == 0 {
            let descs: Vec<String> = found.iter().map(|(d, _)| d.clone()).collect();
            self.cascade_notice(&descs);
        }
        for (desc, (class, oid, sub)) in found {
            // A default reading a sequence the column owns (`pg_attrdef`).
            if class == 2604 {
                let sql = self.drop_statement_of(&desc, (class, oid, sub))?;
                self.internal_sql(&sql)?;
                continue;
            }
            if class != 1259 {
                continue;
            }
            let Some(row) = self
                .run_sql_rows(
                    &format!(
                        "select c.relname::text, n.nspname::text, c.relkind::text \
                     from pg_catalog.pg_class c \
                     join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
                     where c.oid = {oid}"
                    ),
                    &[],
                )?
                .into_iter()
                .next()
            else {
                continue;
            };
            let text = |i: usize| {
                row.get(i)
                    .and_then(Bson::as_str)
                    .unwrap_or_default()
                    .to_string()
            };
            let (rel, schema, kind) = (text(0), text(1), text(2));
            let key = if schema == "public" {
                rel
            } else {
                format!("{schema}.{rel}")
            };
            match kind.as_str() {
                "v" => self.delete_view(&key)?,
                "m" => self.drop_matview_relation(&key, usize::MAX)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// `ALTER COLUMN ... TYPE` refuses a column a view, a rule, a trigger's
    /// definition or a policy reads (`RememberAllDependentForRebuilding`):
    /// none of them is made again for the new type.
    pub(crate) fn refuse_retype_under_dependents(
        &self,
        table: &str,
        def: &secantus_pgcatalog::TableDef,
        name: &str,
    ) -> PgWireResult<()> {
        let Some(at) = def.columns.iter().position(|c| c.name == name) else {
            return Ok(());
        };
        // Only these can be found, and a database often has none: the whole
        // of `pg_depend` is not read to learn that.
        if self.type_catalog_docs(Self::VIEW_COLLECTION)?.is_empty()
            && self.type_catalog_docs(Self::MATVIEW_COLLECTION)?.is_empty()
            && self.rule_docs().is_empty()
            && self.trigger_docs()?.is_empty()
            && self.policy_docs().is_empty()
        {
            return Ok(());
        }
        let depend = self.depend_rows();
        for column in self.column_addresses(table, i64::from(def.attnum(at))) {
            for d in depend
                .by_referenced
                .get(&(column.0, column.1))
                .into_iter()
                .flatten()
                .filter(|d| d.referenced == column)
            {
                let used = match d.object.0 {
                    2618 => "by a view or rule",       // pg_rewrite
                    2620 => "in a trigger definition", // pg_trigger
                    3256 => "in a policy definition",  // pg_policy
                    _ => continue,
                };
                let mut info = pgwire::error::ErrorInfo::new(
                    "ERROR".into(),
                    "0A000".into(), // feature_not_supported
                    format!("cannot alter type of a column used {used}"),
                );
                let (class, oid, sub) = d.object;
                info.detail = self
                    .describe_object(class, oid, sub)?
                    .map(|object| format!("{object} depends on column \"{name}\""));
                return Err(pgwire::error::PgWireError::UserError(Box::new(info)));
            }
        }
        Ok(())
    }

    /// What depends on the extension `name` or a member of it:
    /// `performDeletion` refuses it under RESTRICT, and under CASCADE names
    /// each and drops it, what depends on another first.
    pub(crate) fn drop_extension_dependents(&self, name: &str, cascade: bool) -> PgWireResult<()> {
        const EXTENSION: i64 = 3079;
        let lit = secantus_pgplan::scalar::quote_literal;
        let rows = self.run_sql_rows(
            &format!(
                "select oid::int8 from pg_catalog.pg_extension where extname::text = {}",
                lit(name)
            ),
            &[],
        )?;
        let Some(Bson::Int64(oid)) = rows.first().and_then(|r| r.first()) else {
            return Ok(());
        };
        let found = self.normal_dependents_of(
            &format!("extension {name}"),
            &[(EXTENSION, *oid, 0)],
            cascade,
        )?;
        self.drop_found(&found)
    }

    /// `DROP SEQUENCE`: what depends on the sequence `name` (a column's
    /// default, a view) refuses the drop, or under CASCADE goes with it.
    pub(crate) fn drop_sequence_dependents(&self, name: &str, cascade: bool) -> PgWireResult<()> {
        let shown = secantus_pgplan::schemas::visible_name(name);
        let found = self.normal_dependents_of(
            &format!("sequence {shown}"),
            &[(1259, self.sequence_relid(name), 0)],
            cascade,
        )?;
        self.drop_found(&found)
    }

    /// Name each of `found` in the CASCADE's notice and drop it, what
    /// depends on another first.
    fn drop_found(&self, found: &[(String, Address)]) -> PgWireResult<()> {
        let descs: Vec<String> = found.iter().map(|(d, _)| d.clone()).collect();
        self.cascade_notice(&descs);
        // Each one's DROP is written before any runs, while the catalogs
        // still name them all.
        let drops = found
            .iter()
            .rev()
            .map(|(desc, object)| self.drop_statement_of(desc, *object))
            .collect::<PgWireResult<Vec<_>>>()?;
        for sql in drops {
            self.internal_sql(&sql)?;
        }
        Ok(())
    }

    /// The statement that drops the object at an address, described `desc`.
    fn drop_statement_of(&self, desc: &str, object: Address) -> PgWireResult<String> {
        let (class, oid, sub) = object;
        let row = |sql: String| -> PgWireResult<Vec<String>> {
            Ok(self
                .run_sql_rows(&sql, &[])?
                .into_iter()
                .next()
                .unwrap_or_default()
                .into_iter()
                .map(|v| v.as_str().unwrap_or_default().to_string())
                .collect())
        };
        // A relation's, a type's or a function's quoted, qualified name and
        // its kind; for the parts of a relation, the part's name.
        let named = match class {
            1259 => row(format!(
                "select quote_ident(n.nspname) || '.' || quote_ident(c.relname), c.relkind::text, \
                 (select quote_ident(attname) from pg_catalog.pg_attribute \
                  where attrelid = c.oid and attnum = {sub}) \
                 from pg_catalog.pg_class c \
                 join pg_catalog.pg_namespace n on n.oid = c.relnamespace where c.oid = {oid}"
            ))?,
            1247 => row(format!(
                "select quote_ident(n.nspname) || '.' || quote_ident(t.typname), t.typtype::text \
                 from pg_catalog.pg_type t \
                 join pg_catalog.pg_namespace n on n.oid = t.typnamespace where t.oid = {oid}"
            ))?,
            1255 => row(format!("select {oid}::regprocedure::text, 'f'"))?,
            2604 => row(format!(
                "select quote_ident(n.nspname) || '.' || quote_ident(c.relname), 'd', \
                 quote_ident(a.attname) from pg_catalog.pg_attrdef d \
                 join pg_catalog.pg_class c on c.oid = d.adrelid \
                 join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
                 join pg_catalog.pg_attribute a on a.attrelid = c.oid and a.attnum = d.adnum \
                 where d.oid = {oid}"
            ))?,
            2606 => row(format!(
                "select quote_ident(n.nspname) || '.' || quote_ident(r.relname), 'c', \
                 quote_ident(c.conname) from pg_catalog.pg_constraint c \
                 join pg_catalog.pg_class r on r.oid = c.conrelid \
                 join pg_catalog.pg_namespace n on n.oid = r.relnamespace where c.oid = {oid}"
            ))?,
            2605 => row(format!(
                "select format('(%s as %s)', castsource::regtype, casttarget::regtype), 'c' \
                 from pg_catalog.pg_cast where oid = {oid}"
            ))?,
            2617 => row(format!("select {oid}::regoperator::text, 'o'"))?,
            _ => Vec::new(),
        };
        let at = |i: usize| named.get(i).map_or("", String::as_str);
        let (name, part) = (at(0), at(2));
        Ok(match (class, at(1)) {
            (1259, "c") if sub > 0 => format!("ALTER TYPE {name} DROP ATTRIBUTE IF EXISTS {part}"),
            (1259, "r" | "p" | "f") if sub > 0 => {
                format!("ALTER TABLE {name} DROP COLUMN IF EXISTS {part}")
            }
            (1259, "r" | "p") => format!("DROP TABLE IF EXISTS {name}"),
            (1259, "f") => format!("DROP FOREIGN TABLE IF EXISTS {name}"),
            (1259, "v") => format!("DROP VIEW IF EXISTS {name}"),
            (1259, "m") => format!("DROP MATERIALIZED VIEW IF EXISTS {name}"),
            (1259, "i" | "I") => format!("DROP INDEX IF EXISTS {name}"),
            (1247, "d") => format!("DROP DOMAIN IF EXISTS {name}"),
            (1247, _) if !name.is_empty() => format!("DROP TYPE IF EXISTS {name}"),
            (1255, _) => format!("DROP ROUTINE IF EXISTS {name}"),
            (2604, "d") => format!("ALTER TABLE {name} ALTER COLUMN {part} DROP DEFAULT"),
            (2606, "c") => format!("ALTER TABLE {name} DROP CONSTRAINT IF EXISTS {part}"),
            (2605, "c") => format!("DROP CAST IF EXISTS {name}"),
            (2617, _) => format!("DROP OPERATOR IF EXISTS {name}"),
            _ => {
                return Err(PgHandler::user_error(
                    "0A000",
                    format!("dropping {desc} with what it depends on is not supported yet"),
                ))
            }
        })
    }

    /// The indexes over the column `name` of `table` go with it, their keys'
    /// expressions and predicates included (`DEPENDENCY_AUTO`); a
    /// constraint's index goes with its constraint.
    pub(crate) fn drop_column_indexes(
        &self,
        table: &str,
        def: &secantus_pgcatalog::TableDef,
        name: &str,
    ) -> PgWireResult<()> {
        let Some(at) = def.columns.iter().position(|c| c.name == name) else {
            return Ok(());
        };
        let column = i64::from(def.attnum(at));
        for (_, relation, _) in self.relation_addresses(&[table.to_string()]) {
            let rows = self.run_sql_rows(
                &format!(
                    "select distinct c.relname::text, n.nspname::text \
                     from pg_catalog.pg_depend d \
                     join pg_catalog.pg_class c on c.oid = d.objid and c.relkind = 'i' \
                     join pg_catalog.pg_namespace n on n.oid = c.relnamespace \
                     where d.classid = 1259 and d.refclassid = 1259 \
                       and d.refobjid = {relation} and d.refobjsubid = {column}"
                ),
                &[],
            )?;
            for row in rows {
                if let [Bson::String(index), Bson::String(schema)] = row.as_slice() {
                    let quoted = secantus_pgplan::scalar::quote_identifier;
                    self.internal_sql(&format!("DROP INDEX {}.{}", quoted(schema), quoted(index)))?;
                }
            }
        }
        Ok(())
    }

    /// The names of the indexes of `table` that go when column `name` of
    /// it (as `def` still describes it) is dropped: every index that
    /// depends on the column, directly (a key, an INCLUDE column, an
    /// expression or predicate over it) or through a constraint over it,
    /// as `findDependentObjects` reaches them (RP-1740).
    pub(crate) fn column_dependent_indexes(
        &self,
        table: &str,
        def: &secantus_pgcatalog::TableDef,
        name: &str,
    ) -> PgWireResult<Vec<String>> {
        let Some(at) = def.columns.iter().position(|c| c.name == name) else {
            return Ok(Vec::new());
        };
        let originals = self.column_addresses(table, i64::from(def.attnum(at)));
        let mut out = Vec::new();
        for ((class, oid, _), _) in drop_targets(&originals, &self.depend_rows()) {
            if class != 1259 {
                continue;
            }
            let rows = self.run_sql_rows(
                &format!(
                    "select relname::text from pg_catalog.pg_class \
                     where oid = {oid} and relkind in ('i', 'I')"
                ),
                &[],
            )?;
            if let Some(Bson::String(ix)) = rows.first().and_then(|r| r.first()) {
                if !out.contains(ix) {
                    out.push(ix.clone());
                }
            }
        }
        Ok(out)
    }

    /// The `pg_class` address of each relation in `keys`.
    pub(crate) fn relation_addresses(&self, keys: &[String]) -> Vec<Address> {
        self.named_addresses((1259, "pg_class", "relname", "relnamespace"), keys)
    }

    /// The `pg_type` address of each type in `keys`.
    pub(crate) fn type_addresses(&self, keys: &[String]) -> Vec<Address> {
        self.named_addresses((1247, "pg_type", "typname", "typnamespace"), keys)
    }

    /// The address of column number `column` of the table `key`.
    pub(crate) fn column_addresses(&self, key: &str, column: i64) -> Vec<Address> {
        self.relation_addresses(&[key.to_string()])
            .into_iter()
            .map(|(class, oid, _)| (class, oid, column))
            .collect()
    }

    /// The `pg_constraint` address of the constraint `name` of the table
    /// `key`.
    pub(crate) fn constraint_addresses(&self, key: &str, name: &str) -> Vec<Address> {
        let lit = secantus_pgplan::scalar::quote_literal;
        self.relation_addresses(&[key.to_string()])
            .into_iter()
            .filter_map(|(_, table, _)| {
                let rows = self
                    .run_sql_rows(
                        &format!(
                            "select oid::int8 from pg_catalog.pg_constraint \
                             where conrelid = {table} and conname::text = {}",
                            lit(name)
                        ),
                        &[],
                    )
                    .ok()?;
                match rows.first()?.first()? {
                    Bson::Int64(oid) => Some((2606, *oid, 0)),
                    _ => None,
                }
            })
            .collect()
    }

    /// The `pg_namespace` address of each schema in `names`.
    pub(crate) fn schema_addresses<S: AsRef<str>>(&self, names: &[S]) -> Vec<Address> {
        names
            .iter()
            .map(|name| (2615, self.namespace_oid(name.as_ref()), 0))
            .filter(|(_, oid, _)| *oid != 0)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(object: Address, referenced: Address, deptype: u8) -> Depend {
        Depend {
            object,
            referenced,
            deptype,
        }
    }

    const TABLE: Address = (1259, 100, 0);
    const ROW_TYPE: Address = (1247, 99, 0);
    const ARRAY_TYPE: Address = (1247, 98, 0);
    const SEQUENCE: Address = (1259, 90, 0);
    const DEFAULT: Address = (2604, 101, 0);
    const CONSTRAINT: Address = (2606, 103, 0);
    const INDEX: Address = (1259, 102, 0);
    const VIEW: Address = (1259, 110, 0);
    const RULE: Address = (2618, 112, 0);

    /// A table with a serial column and a primary key, and a view over it.
    fn catalog() -> DependRows {
        DependRows::new([
            row(ROW_TYPE, TABLE, b'i'),
            row(ARRAY_TYPE, ROW_TYPE, b'i'),
            row(SEQUENCE, (1259, 100, 1), b'a'),
            row(DEFAULT, (1259, 100, 1), b'a'),
            row(DEFAULT, SEQUENCE, b'n'),
            row(CONSTRAINT, (1259, 100, 1), b'a'),
            row(INDEX, CONSTRAINT, b'i'),
            row(RULE, VIEW, b'i'),
            row(RULE, (1259, 100, 1), b'n'),
        ])
    }

    #[test]
    fn a_tables_own_objects_are_reported_in_oid_order_parents_first() {
        let targets = drop_targets(&[TABLE], &catalog());
        assert_eq!(
            auto_cascades(&targets).collect::<Vec<_>>(),
            [SEQUENCE, ROW_TYPE, ARRAY_TYPE, DEFAULT, CONSTRAINT, INDEX, RULE]
        );
    }

    #[test]
    fn a_normal_dependent_is_reached_through_its_owner_and_not_auto() {
        let targets = drop_targets(&[TABLE], &catalog());
        // The rule depends on the column, and belongs to the view: the view
        // is the target, reached in reverse, and its rule goes with it.
        let view = targets.iter().find(|(o, _)| *o == VIEW).expect("the view");
        assert_eq!(view.1, DEPFLAG_REVERSE);
        assert!(!auto_cascades(&targets).any(|o| o == VIEW));
        assert!(auto_cascades(&targets).any(|o| o == RULE));
    }

    #[test]
    fn a_view_reading_a_column_is_a_normal_dependent_of_the_column() {
        let column: Address = (1259, 100, 1);
        let (targets, dependees) = drop_targets_with_dependees(&[column], &catalog());
        // The view, reached in reverse through its rule, depends on the
        // column; the rule and the sequence go with it automatically.
        assert_eq!(normal_dependents(&targets, &dependees), [(VIEW, column)]);
    }

    #[test]
    fn an_object_its_owner_implements_is_not_dropped_alone() {
        assert!(drop_targets(&[INDEX], &catalog()).is_empty());
    }

    #[test]
    fn several_originals_report_the_last_ones_first() {
        let other: Address = (1259, 200, 0);
        let other_type: Address = (1247, 199, 0);
        let depend = DependRows::new([row(ROW_TYPE, TABLE, b'i'), row(other_type, other, b'i')]);
        let targets = drop_targets(&[TABLE, other], &depend);
        assert_eq!(
            auto_cascades(&targets).collect::<Vec<_>>(),
            [other_type, ROW_TYPE]
        );
    }
}

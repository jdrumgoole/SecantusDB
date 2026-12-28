//! Which tables a statement touches, and the privilege each needs: the
//! executor checks them for a role that is neither a superuser nor the
//! table's owner, as PostgreSQL's `ExecCheckRTPerms` does.
//!
//! `sql_relations` reads them off the SQL as WRITTEN, before any view is
//! expanded and any subquery run: a view is checked as the view (its base
//! tables are the view owner's business, not the caller's), and a subquery
//! anywhere -- correlated ones included -- is checked with the rest of the
//! statement.

use super::*;

/// The built-in function calls `sql` makes, each as its name and the
/// argument types of the overload chosen (`None` when undetermined), for
/// the EXECUTE check PostgreSQL makes at every call.
pub fn builtin_calls(
    sql: &str,
    lookup: &dyn Fn(&str) -> Option<TableDef>,
) -> Vec<(String, Option<Vec<String>>)> {
    let Ok(parsed) = parse_tree(sql) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in &parsed.stmts {
        if let Some(node) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) {
            out.extend(crate::optype::builtin_calls(node, lookup));
        }
    }
    out
}

/// The columns each INSERT in `sql` fills from their DEFAULT, by target
/// table: those its column list leaves out, and those a VALUES row gives as
/// `DEFAULT`. `columns` is a table's column list, in order. PostgreSQL's
/// rewriter puts those defaults into the statement, so the functions they
/// call are checked as the statement's own (`ExecInitFunc`).
pub fn insert_defaulted_columns(
    sql: &str,
    columns: &dyn Fn(&str) -> Option<Vec<String>>,
) -> Vec<(String, Vec<String>)> {
    let Ok(parsed) = parse_tree(sql) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in &parsed.stmts {
        let Some(N::InsertStmt(i)) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) else {
            continue;
        };
        let Some(rel) = i.relation.as_ref() else {
            continue;
        };
        let table = key(rel);
        let Some(all) = columns(&table) else {
            continue;
        };
        let listed: Vec<String> = i
            .cols
            .iter()
            .filter_map(|n| match n.node.as_ref() {
                Some(N::ResTarget(r)) => Some(r.name.clone()),
                _ => None,
            })
            .collect();
        // No column list: a query fills the columns in order, and DEFAULT
        // VALUES (no query at all) fills none.
        let filled: Vec<String> = match (&listed[..], &i.select_stmt) {
            ([], None) => Vec::new(),
            ([], Some(_)) => all.clone(),
            _ => listed,
        };
        let mut defaulted: Vec<String> = all
            .iter()
            .filter(|c| !filled.contains(c))
            .cloned()
            .collect();
        if let Some(N::SelectStmt(s)) = i.select_stmt.as_ref().and_then(|n| n.node.as_ref()) {
            for row in &s.values_lists {
                let Some(N::List(items)) = row.node.as_ref() else {
                    continue;
                };
                for (k, item) in items.items.iter().enumerate() {
                    if matches!(item.node, Some(N::SetToDefault(_))) {
                        if let Some(c) = filled.get(k) {
                            if !defaulted.contains(c) {
                                defaulted.push(c.clone());
                            }
                        }
                    }
                }
            }
        }
        if !defaulted.is_empty() {
            out.push((table, defaulted));
        }
    }
    out
}

/// `(relation, privilege)` for every relation `sql` names, before view
/// expansion. The target of an INSERT / UPDATE / DELETE takes that
/// privilege (and SELECT too when the statement reads its rows to choose
/// them); every other relation it reads takes SELECT. A CTE's name is not a
/// relation, and a view's DEFINITION is not checked here: `CREATE VIEW`
/// over a table the creator cannot read succeeds, and is refused on use.
pub fn sql_relations(sql: &str) -> Vec<(String, &'static str)> {
    // Asked for every statement (the table locks, the privilege check): the
    // parse-tree walk is remembered per thread by text.
    thread_local! {
        static MEMO: std::cell::RefCell<TextMemo<Vec<(String, &'static str)>>> =
            std::cell::RefCell::new(TextMemo::new());
    }
    // The names resolved through the search path, remembered too while
    // nothing resolution reads has been installed anew on this thread
    // (`schemas::resolve_epoch`): resolving was most of this call.
    type Resolved = TextMemo<(u64, Vec<(String, &'static str)>)>;
    thread_local! {
        static RESOLVED: std::cell::RefCell<Resolved> =
            std::cell::RefCell::new(TextMemo::new());
    }
    let epoch = crate::schemas::resolve_epoch();
    if let Some(hit) = RESOLVED.with(|m| {
        m.borrow_mut()
            .get(sql)
            .filter(|(e, _)| *e == epoch)
            .map(|(_, v)| v)
    }) {
        return hit;
    }
    // The names are resolved through the search path afterwards: only the
    // parse-tree walk is a function of the text alone.
    let raw = memoised(&MEMO, sql, |sql| apart(sql, sql_relations_uncached));
    let mut out = Vec::with_capacity(raw.len());
    for (r, p) in raw {
        let (schema, name) = r.split_once('\u{1f}').unwrap_or(("", r.as_str()));
        push(&mut out, &key_parts(schema, name), p);
    }
    if crate::cancel::pending() {
        return out;
    }
    // Resolving installs nothing, so the epoch read above still holds.
    RESOLVED.with(|m| m.borrow_mut().insert(sql, (epoch, out.clone()), 512));
    out
}

/// The `pg_catalog` relations a statement names qualified, which
/// [`sql_relations`] leaves out: the privilege check asks of each whether
/// the role may use it (a few system relations are not PUBLIC's).
pub fn sql_catalog_reads(sql: &str) -> Vec<String> {
    thread_local! {
        static MEMO: std::cell::RefCell<TextMemo<Vec<String>>> =
            std::cell::RefCell::new(TextMemo::new());
    }
    memoised(&MEMO, sql, |sql| apart(sql, catalog_reads_uncached))
}

fn catalog_reads_uncached(sql: &str) -> Vec<String> {
    let Ok(parsed) = parse_tree(sql) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for (node, _, _, _) in parsed.nodes() {
        if let pg_query::NodeRef::RangeVar(r) = node {
            if r.schemaname == "pg_catalog" && !out.contains(&r.relname) {
                out.push(r.relname.clone());
            }
        }
    }
    out
}

/// A relation as written -- `schema<U+001F>name` -- for `sql_relations`'
/// memo, resolved by `key_parts` on every call.
fn raw_key(r: &pg_query::protobuf::RangeVar) -> String {
    format!("{}\u{1f}{}", r.schemaname, r.relname)
}

/// `f(sql)`, remembered in `memo` (at most `MEMO_MAX` texts; emptied when
/// full).
/// `f(sql)`, a walk of a large statement's whole parse tree (`nodes()`),
/// on a thread of its own while this one polls for a cancel: a walk of a
/// 200,000-item `IN` list was 30 to 100 ms in which no cancel was seen
/// (RP-202). A cancel answers what a cut-short parse does, nothing, which
/// `memoised` does not keep; anything else that stops the walk (a panic)
/// runs it again here, to fail as it always did.
fn apart<V: Default + Send + 'static>(sql: &str, f: fn(&str) -> V) -> V {
    const APART_BYTES: usize = 64 << 10;
    if sql.len() <= APART_BYTES {
        return f(sql);
    }
    let owned = sql.to_string();
    match crate::cancel::interruptible(8 << 20, move || Ok(f(&owned))) {
        Ok(v) => v,
        Err(_) if crate::cancel::pending() => V::default(),
        Err(_) => f(sql),
    }
}

/// A per-thread memo by statement text, with the text last answered kept
/// beside the map and compared in place: a statement run over and over
/// (an `executemany`) is answered without hashing its text (RP-014).
pub(crate) struct TextMemo<V> {
    last: Option<(String, V)>,
    map: std::collections::HashMap<String, V>,
}

impl<V: Clone> TextMemo<V> {
    pub(crate) fn new() -> Self {
        Self {
            last: None,
            map: std::collections::HashMap::new(),
        }
    }

    /// The value remembered for `sql`.
    pub(crate) fn get(&mut self, sql: &str) -> Option<V> {
        if let Some((text, v)) = &self.last {
            if text == sql {
                return Some(v.clone());
            }
        }
        let v = self.map.get(sql)?.clone();
        self.last = Some((sql.to_string(), v.clone()));
        Some(v)
    }

    /// Remember `v` for `sql`, the map cleared first once it holds `max`.
    pub(crate) fn insert(&mut self, sql: &str, v: V, max: usize) {
        if self.map.len() >= max {
            self.map.clear();
        }
        self.last = Some((sql.to_string(), v.clone()));
        self.map.insert(sql.to_string(), v);
    }
}

fn memoised<V: Clone>(
    memo: &'static std::thread::LocalKey<std::cell::RefCell<TextMemo<V>>>,
    sql: &str,
    f: impl FnOnce(&str) -> V,
) -> V {
    const MEMO_MAX: usize = 512;
    if let Some(v) = memo.with(|m| m.borrow_mut().get(sql)) {
        return v;
    }
    let v = f(sql);
    // A parse a cancel cut short answered nothing; it is not the text's.
    if crate::cancel::pending() {
        return v;
    }
    memo.with(|m| m.borrow_mut().insert(sql, v.clone(), MEMO_MAX));
    v
}

fn sql_relations_uncached(sql: &str) -> Vec<(String, &'static str)> {
    let Ok(parsed) = parse_tree(sql) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in &parsed.stmts {
        let Some(stmt) = raw.stmt.as_ref() else {
            continue;
        };
        let mut ctes: Vec<String> = Vec::new();
        let mut targets: Vec<(String, &'static str)> = Vec::new();
        match stmt.node.as_ref() {
            Some(N::ViewStmt(_)) | Some(N::CreateFunctionStmt(_)) | Some(N::RuleStmt(_)) => {
                continue
            }
            Some(N::InsertStmt(i)) => {
                if let Some(r) = &i.relation {
                    targets.push((raw_key(r), "INSERT"));
                    let updates = i.on_conflict_clause.as_ref().is_some_and(|c| {
                        c.action == pg_query::protobuf::OnConflictAction::OnconflictUpdate as i32
                    });
                    if updates {
                        targets.push((raw_key(r), "UPDATE"));
                    }
                    if !i.returning_list.is_empty() {
                        targets.push((raw_key(r), "SELECT"));
                    }
                }
            }
            Some(N::UpdateStmt(u)) => {
                if let Some(r) = &u.relation {
                    targets.push((raw_key(r), "UPDATE"));
                    if u.where_clause.is_some() || !u.returning_list.is_empty() {
                        targets.push((raw_key(r), "SELECT"));
                    }
                }
            }
            Some(N::DeleteStmt(d)) => {
                if let Some(r) = &d.relation {
                    targets.push((raw_key(r), "DELETE"));
                    if d.where_clause.is_some() || !d.returning_list.is_empty() {
                        targets.push((raw_key(r), "SELECT"));
                    }
                }
            }
            Some(N::TruncateStmt(t)) => {
                for r in &t.relations {
                    if let Some(N::RangeVar(r)) = r.node.as_ref() {
                        targets.push((raw_key(r), "TRUNCATE"));
                    }
                }
            }
            Some(N::CopyStmt(c)) => {
                if let Some(r) = &c.relation {
                    targets.push((raw_key(r), if c.is_from { "INSERT" } else { "SELECT" }));
                }
            }
            _ => {}
        }
        for (t, p) in targets {
            push(&mut out, &t, p);
        }
        let Some(mut inner) = stmt.node.as_ref() else {
            continue;
        };
        // pg_query's walk does not descend into a DECLARE's query: the
        // cursor's reads are checked from the query itself.
        if let N::DeclareCursorStmt(d) = inner {
            match d.query.as_ref().and_then(|q| q.node.as_ref()) {
                Some(q) => inner = q,
                None => continue,
            }
        }
        let nodes = inner.nodes();
        for (node, _, _, _) in &nodes {
            if let pg_query::NodeRef::CommonTableExpr(c) = node {
                ctes.push(c.ctename.clone());
            }
        }
        for (node, _, context, _) in &nodes {
            // Nor into a TABLESAMPLE's relation, which is read like any other.
            let r = match node {
                pg_query::NodeRef::RangeVar(r) => *r,
                pg_query::NodeRef::RangeTableSample(ts) => {
                    match ts.relation.as_ref().and_then(|r| r.node.as_ref()) {
                        Some(N::RangeVar(r)) => r,
                        _ => continue,
                    }
                }
                _ => continue,
            };
            let catalog = matches!(r.schemaname.as_str(), "pg_catalog" | "information_schema");
            if *context == pg_query::Context::Select && !catalog && !ctes.contains(&r.relname) {
                push(&mut out, &raw_key(r), "SELECT");
            }
        }
    }
    out
}

/// The columns of `table` a statement needs `privilege` on, for checking a
/// role that holds only COLUMN privileges (`GRANT SELECT (a) ON t`), as
/// PostgreSQL's `ExecCheckRTPerms` checks `selectedCols` / `insertedCols` /
/// `updatedCols`. SELECT: every column read anywhere in the statement, `*` or
/// a whole-row reference meaning all of them. INSERT: the target list (all
/// columns without one). UPDATE: the SET targets. `columns` is the table's
/// column list, which attributes an unqualified name.
pub fn sql_columns(sql: &str, table: &str, columns: &[String], privilege: &str) -> Vec<String> {
    let Ok(parsed) = parse_tree(sql) else {
        return columns.to_vec();
    };
    let mut out: Vec<String> = Vec::new();
    let add = |c: &str, out: &mut Vec<String>| {
        if columns.iter().any(|k| k == c) && !out.iter().any(|k| k == c) {
            out.push(c.to_string());
        }
    };
    let target_names = |list: &[pg_query::protobuf::Node]| -> Vec<String> {
        list.iter()
            .filter_map(|n| match n.node.as_ref() {
                Some(N::ResTarget(r)) => Some(r.name.clone()),
                _ => None,
            })
            .collect()
    };
    for raw in &parsed.stmts {
        let Some(mut stmt) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) else {
            continue;
        };
        // A DECLARE reads what its query reads (the walk does not reach it).
        if let N::DeclareCursorStmt(d) = stmt {
            match d.query.as_ref().and_then(|q| q.node.as_ref()) {
                Some(q) => stmt = q,
                None => continue,
            }
        }
        match (privilege, stmt) {
            ("INSERT", N::InsertStmt(i))
                if i.relation.as_ref().is_some_and(|r| key(r) == table) =>
            {
                if i.cols.is_empty() {
                    return columns.to_vec();
                }
                for c in target_names(&i.cols) {
                    add(&c, &mut out);
                }
            }
            ("UPDATE", N::UpdateStmt(u))
                if u.relation.as_ref().is_some_and(|r| key(r) == table) =>
            {
                for c in target_names(&u.target_list) {
                    add(&c, &mut out);
                }
            }
            ("UPDATE", N::InsertStmt(i))
                if i.relation.as_ref().is_some_and(|r| key(r) == table) =>
            {
                if let Some(oc) = &i.on_conflict_clause {
                    for c in target_names(&oc.target_list) {
                        add(&c, &mut out);
                    }
                }
            }
            ("SELECT", _) => {
                // The names this table goes by in the statement.
                let mut names = vec![table.to_string()];
                if let Some((_, bare)) = table.split_once('.') {
                    names.push(bare.to_string());
                }
                for (node, _, _, _) in stmt.nodes() {
                    let r = match node {
                        pg_query::NodeRef::RangeVar(r) => r,
                        pg_query::NodeRef::RangeTableSample(ts) => {
                            match ts.relation.as_ref().and_then(|r| r.node.as_ref()) {
                                Some(N::RangeVar(r)) => r,
                                _ => continue,
                            }
                        }
                        _ => continue,
                    };
                    if key(r) == table {
                        if let Some(a) = &r.alias {
                            names.push(a.aliasname.clone());
                        }
                    }
                }
                for (node, _, _, _) in stmt.nodes() {
                    let pg_query::NodeRef::ColumnRef(c) = node else {
                        continue;
                    };
                    let parts: Vec<Option<&str>> = c
                        .fields
                        .iter()
                        .map(|f| match f.node.as_ref() {
                            Some(N::String(s)) => Some(s.sval.as_str()),
                            _ => None,
                        })
                        .collect();
                    match parts.as_slice() {
                        // `*`, or `t.*`
                        [None] => return columns.to_vec(),
                        [Some(q), None] if names.iter().any(|n| n == q) => {
                            return columns.to_vec();
                        }
                        // A bare name: a column, or the whole row.
                        [Some(n)] => {
                            if columns.iter().any(|k| k == n) {
                                add(n, &mut out);
                            } else if names.iter().any(|t| t == n) {
                                return columns.to_vec();
                            }
                        }
                        [.., Some(q), Some(n)] if names.iter().any(|t| t == q) => add(n, &mut out),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The catalog key of the relation `r` names: `schema.name` for a table of
/// a schema other than `public` (written qualified, or found first on the
/// search path), else the bare name -- so a privilege is checked on the
/// table the statement reads, not on whichever shares its bare name.
fn key(r: &pg_query::protobuf::RangeVar) -> String {
    key_parts(&r.schemaname, &r.relname)
}

fn key_parts(s: &str, relname: &str) -> String {
    if s.is_empty() {
        let found = crate::schemas::resolve_unqualified(relname);
        return if found.starts_with("pg_temp_") {
            relname.to_string()
        } else {
            found
        };
    }
    if s == "pg_temp" || s.starts_with("pg_temp_") {
        return relname.to_string();
    }
    crate::schemas::relation_key(s, relname)
}

fn push(out: &mut Vec<(String, &'static str)>, table: &str, privilege: &'static str) {
    if !table.is_empty() && !out.iter().any(|(t, p)| t == table && *p == privilege) {
        out.push((table.to_string(), privilege));
    }
}

/// The relations a DDL statement locks, with PostgreSQL's lock mode for each
/// (1 ACCESS SHARE .. 8 ACCESS EXCLUSIVE): `ALTER TABLE`, `DROP TABLE`, a
/// rename and `CLUSTER` take ACCESS EXCLUSIVE, so they wait for a session
/// still reading the table; `CREATE INDEX` takes SHARE (which a reader does
/// not block). `ALTER SEQUENCE` takes SHARE ROW EXCLUSIVE, which a reader of
/// the sequence does not block and a `nextval` does, then the ROW EXCLUSIVE
/// `init_sequence` takes; every other change of a sequence takes ACCESS
/// EXCLUSIVE. Empty for any other statement.
pub fn ddl_locks(sql: &str) -> Vec<(String, i32)> {
    thread_local! {
        static MEMO: std::cell::RefCell<TextMemo<Vec<(String, i32)>>> =
            std::cell::RefCell::new(TextMemo::new());
    }
    // Named as `sql_relations` names them, or a lock on `s.t` and a write to
    // it would be of two tables and never meet (RP-1456). Only the
    // parse-tree walk is a function of the text alone.
    memoised(&MEMO, sql, ddl_locks_uncached)
        .into_iter()
        .map(|(r, mode)| {
            let (schema, name) = r.split_once('\u{1f}').unwrap_or(("", r.as_str()));
            (key_parts(schema, name), mode)
        })
        .collect()
}

/// PostgreSQL's `AlterTableGetLockLevel` (tablecmds.c): the strongest
/// lock any of the statement's subcommands needs. Most take ACCESS
/// EXCLUSIVE; these take less (lock-mode numbers as `LockMode`).
fn alter_table_lock_level(cmds: &[pg_query::protobuf::Node]) -> i32 {
    use pg_query::protobuf::{AlterTableType as T, ConstrType};
    const SHARE_UPDATE_EXCLUSIVE: i32 = 4;
    const SHARE_ROW_EXCLUSIVE: i32 = 6;
    const ACCESS_EXCLUSIVE: i32 = 8;
    let mut level = 0;
    for c in cmds {
        let Some(N::AlterTableCmd(cmd)) = c.node.as_ref() else {
            level = ACCESS_EXCLUSIVE;
            continue;
        };
        let def = cmd.def.as_ref().and_then(|d| d.node.as_ref());
        let mode = match T::try_from(cmd.subtype) {
            Ok(
                T::AtSetStatistics
                | T::AtSetOptions
                | T::AtResetOptions
                | T::AtClusterOn
                | T::AtDropCluster
                | T::AtValidateConstraint
                | T::AtAttachPartition
                | T::AtDetachPartitionFinalize,
            ) => SHARE_UPDATE_EXCLUSIVE,
            Ok(T::AtDetachPartition) => match def {
                Some(N::PartitionCmd(p)) if p.concurrent => SHARE_UPDATE_EXCLUSIVE,
                _ => ACCESS_EXCLUSIVE,
            },
            Ok(
                T::AtEnableTrig
                | T::AtEnableAlwaysTrig
                | T::AtEnableReplicaTrig
                | T::AtEnableTrigAll
                | T::AtEnableTrigUser
                | T::AtDisableTrig
                | T::AtDisableTrigAll
                | T::AtDisableTrigUser,
            ) => SHARE_ROW_EXCLUSIVE,
            // A foreign key takes SHARE ROW EXCLUSIVE; any other constraint
            // ACCESS EXCLUSIVE.
            Ok(T::AtAddConstraint) => match def {
                Some(N::Constraint(k)) if k.contype == ConstrType::ConstrForeign as i32 => {
                    SHARE_ROW_EXCLUSIVE
                }
                _ => ACCESS_EXCLUSIVE,
            },
            // `AlterTableGetRelOptionsLockLevel`: each reloption's own
            // level (reloptions.c); all of the heap's but
            // `user_catalog_table` are SHARE UPDATE EXCLUSIVE.
            Ok(T::AtSetRelOptions | T::AtResetRelOptions) => match def {
                Some(N::List(l)) => l
                    .items
                    .iter()
                    .map(|o| match o.node.as_ref() {
                        Some(N::DefElem(d)) if reloption_is_share_update(&d.defname) => {
                            SHARE_UPDATE_EXCLUSIVE
                        }
                        _ => ACCESS_EXCLUSIVE,
                    })
                    .max()
                    .unwrap_or(ACCESS_EXCLUSIVE),
                _ => ACCESS_EXCLUSIVE,
            },
            _ => ACCESS_EXCLUSIVE,
        };
        level = level.max(mode);
    }
    if level == 0 {
        ACCESS_EXCLUSIVE
    } else {
        level
    }
}

/// The heap reloptions reloptions.c registers at ShareUpdateExclusiveLock.
fn reloption_is_share_update(name: &str) -> bool {
    let name = name.strip_prefix("toast.").unwrap_or(name);
    name.starts_with("autovacuum_")
        || matches!(
            name,
            "fillfactor"
                | "toast_tuple_target"
                | "parallel_workers"
                | "log_autovacuum_min_duration"
                | "vacuum_index_cleanup"
                | "vacuum_truncate"
        )
}

fn ddl_locks_uncached(sql: &str) -> Vec<(String, i32)> {
    use pg_query::protobuf::ObjectType;
    let Ok(parsed) = parse_tree(sql) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in &parsed.stmts {
        let Some(node) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) else {
            continue;
        };
        match node {
            // (`ALTER SEQUENCE s OWNER TO` is one of these too.)
            N::AlterTableStmt(a)
                if a.objtype == ObjectType::ObjectTable as i32
                    || a.objtype == ObjectType::ObjectSequence as i32 =>
            {
                if let Some(r) = &a.relation {
                    out.push((raw_key(r), alter_table_lock_level(&a.cmds)));
                }
            }
            N::RenameStmt(r)
                if matches!(
                    ObjectType::try_from(r.rename_type),
                    Ok(ObjectType::ObjectTable
                        | ObjectType::ObjectColumn
                        | ObjectType::ObjectSequence)
                ) =>
            {
                if let Some(rel) = &r.relation {
                    out.push((raw_key(rel), 8));
                }
            }
            N::ClusterStmt(c) => {
                if let Some(r) = &c.relation {
                    out.push((raw_key(r), 8));
                }
            }
            N::IndexStmt(i) if !i.concurrent => {
                if let Some(r) = &i.relation {
                    out.push((raw_key(r), 5));
                }
            }
            N::AlterSeqStmt(a) => {
                if let Some(r) = &a.sequence {
                    out.push((raw_key(r), 6));
                    out.push((raw_key(r), 3));
                }
            }
            N::AlterObjectSchemaStmt(a) if a.object_type == ObjectType::ObjectSequence as i32 => {
                if let Some(r) = &a.relation {
                    out.push((raw_key(r), 8));
                }
            }
            N::DropStmt(d)
                if d.remove_type == ObjectType::ObjectTable as i32
                    || d.remove_type == ObjectType::ObjectSequence as i32 =>
            {
                for o in &d.objects {
                    if let Some(N::List(l)) = o.node.as_ref() {
                        let mut parts = l.items.iter().rev().filter_map(|n| match &n.node {
                            Some(N::String(s)) => Some(s.sval.as_str()),
                            _ => None,
                        });
                        if let Some(relname) = parts.next() {
                            let schema = parts.next().unwrap_or_default();
                            out.push((format!("{schema}\u{1f}{relname}"), 8));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    out
}

/// The tables a statement's row-locking clause (`FOR UPDATE` / `FOR SHARE`
/// / …) locks: those take PostgreSQL's `RowShareLock` on the table instead
/// of `AccessShareLock`. `OF rels` narrows the set to the named tables;
/// without it every table in the FROM list is locked. What the implicit
/// statement table locks use (`RP-047`).
pub fn row_locked_tables(sql: &str) -> Vec<String> {
    thread_local! {
        static MEMO: std::cell::RefCell<TextMemo<Vec<String>>> =
            std::cell::RefCell::new(TextMemo::new());
    }
    let raw = memoised(&MEMO, sql, row_locked_tables_uncached);
    let mut out: Vec<String> = Vec::new();
    for r in raw {
        let (schema, name) = r.split_once('\u{1f}').unwrap_or(("", r.as_str()));
        let key = key_parts(schema, name);
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

fn row_locked_tables_uncached(sql: &str) -> Vec<String> {
    let Ok(parsed) = parse_tree(sql) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for raw in &parsed.stmts {
        let Some(N::SelectStmt(s)) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) else {
            continue;
        };
        if s.locking_clause.is_empty() {
            continue;
        }
        // `OF t` locks only the named tables; no OF locks the whole FROM.
        let named: Vec<&pg_query::protobuf::RangeVar> = s
            .locking_clause
            .iter()
            .filter_map(|n| match n.node.as_ref() {
                Some(N::LockingClause(l)) => {
                    Some(l.locked_rels.iter().filter_map(|r| match r.node.as_ref() {
                        Some(N::RangeVar(rv)) => Some(rv),
                        _ => None,
                    }))
                }
                _ => None,
            })
            .flatten()
            .collect();
        let from: Vec<&pg_query::protobuf::RangeVar> = s
            .from_clause
            .iter()
            .filter_map(|n| match n.node.as_ref() {
                Some(N::RangeVar(r)) => Some(r),
                _ => None,
            })
            .collect();
        let locked: Vec<&&pg_query::protobuf::RangeVar> = if named.is_empty() {
            from.iter().collect()
        } else {
            named.iter().collect()
        };
        for r in locked {
            let key = raw_key(r);
            if !out.contains(&key) {
                out.push(key);
            }
        }
    }
    out
}

/// The schema each object a `CREATE` statement in `sql` makes lands in --
/// the one it names, else the first usable schema on the search path -- for
/// the schema `CREATE` privilege PostgreSQL checks there. A temporary
/// object needs none.
///
/// Beside each schema, the byte offset in `sql` a refusal points at:
/// CREATE TABLE's relation name, which `transformCreateStmt` resolves under
/// `setup_parser_errposition_callback` (PostgreSQL 15.20 positions it, LIKE,
/// PARTITION OF and IF NOT EXISTS alike). Every other kind -- CREATE TABLE
/// AS, SELECT INTO, a view, a sequence, a type, a function -- checks its
/// schema with no location, so `None`.
pub fn sql_creation_schemas(sql: &str) -> Vec<(String, Option<usize>)> {
    let Ok(parsed) = parse_tree(sql) else {
        return Vec::new();
    };
    let names_of = |list: &[pg_query::protobuf::Node]| -> Vec<String> {
        list.iter()
            .filter_map(|n| match n.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.clone()),
                _ => None,
            })
            .collect()
    };
    let mut out = Vec::new();
    for raw in &parsed.stmts {
        let Some(stmt) = raw.stmt.as_ref().and_then(|s| s.node.as_ref()) else {
            continue;
        };
        // `Some(schema written)` ("" when unqualified); `None`: no check.
        let at = match stmt {
            N::CreateStmt(c) => c
                .relation
                .as_ref()
                .and_then(|r| usize::try_from(r.location).ok()),
            _ => None,
        };
        let target: Option<String> = match stmt {
            N::CreateStmt(c) => c.relation.as_ref().and_then(range_var_schema),
            N::ViewStmt(v) => v.view.as_ref().and_then(range_var_schema),
            N::CreateSeqStmt(c) => c.sequence.as_ref().and_then(range_var_schema),
            N::CreateTableAsStmt(c) => c
                .into
                .as_ref()
                .and_then(|i| i.rel.as_ref())
                .and_then(range_var_schema),
            N::SelectStmt(s) => s
                .into_clause
                .as_ref()
                .and_then(|i| i.rel.as_ref())
                .and_then(range_var_schema),
            N::CompositeTypeStmt(c) => c.typevar.as_ref().and_then(range_var_schema),
            N::CreateFunctionStmt(f) => {
                let names = names_of(&f.funcname);
                Some(if names.len() > 1 {
                    names[names.len() - 2].clone()
                } else {
                    String::new()
                })
            }
            N::CreateOpClassStmt(c) => {
                let names = names_of(&c.opclassname);
                Some(if names.len() > 1 {
                    names[names.len() - 2].clone()
                } else {
                    String::new()
                })
            }
            N::CreateOpFamilyStmt(c) => {
                let names = names_of(&c.opfamilyname);
                Some(if names.len() > 1 {
                    names[names.len() - 2].clone()
                } else {
                    String::new()
                })
            }
            N::CreateEnumStmt(e) => {
                let names = names_of(&e.type_name);
                Some(if names.len() > 1 {
                    names[names.len() - 2].clone()
                } else {
                    String::new()
                })
            }
            N::CreateDomainStmt(d) => {
                let names = names_of(&d.domainname);
                Some(if names.len() > 1 {
                    names[names.len() - 2].clone()
                } else {
                    String::new()
                })
            }
            _ => None,
        };
        let Some(written) = target else {
            continue;
        };
        if written == "pg_temp" || written.starts_with("pg_temp_") {
            continue;
        }
        let schema = if written.is_empty() {
            match crate::schemas::creation_schema() {
                Ok(s) => s,
                Err(_) => continue,
            }
        } else {
            written
        };
        if !out.iter().any(|(s, _)| *s == schema) {
            out.push((schema, at));
        }
    }
    out
}

/// A CREATE target's written schema ("" when unqualified); `None` for a
/// temporary relation, which needs no schema privilege.
fn range_var_schema(r: &pg_query::protobuf::RangeVar) -> Option<String> {
    (r.relpersistence != "t").then(|| r.schemaname.clone())
}

/// What PostgreSQL checks the ownership of while it looks a utility
/// statement's target up, before the statement is analysed: so a role
/// that does not own the target is refused (42501) ahead of anything the
/// statement itself would be refused for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OwnerTarget {
    /// `ALTER TABLE` / `VIEW` / `INDEX` / ... (`RangeVarCallbackForAlterRelation`)
    /// and `CREATE INDEX` (`RangeVarCallbackOwnsRelation`): the relation's
    /// key, named by its kind.
    Relation(String),
    /// `COMMENT ON RULE` / `POLICY` (`check_object_ownership`): the
    /// relation's key, named "relation"; the rule or policy is the second
    /// field.
    RelationOf(String, String),
    /// `COMMENT ON STATISTICS`: the statistics object's name as written.
    Statistics(String),
}

/// The [`OwnerTarget`] of `sql`, a single utility statement, if it has one.
pub fn sql_owner_target(sql: &str) -> Option<OwnerTarget> {
    // Asked for every statement: only these three can have one.
    let head = sql.trim_start().get(..7)?.to_ascii_lowercase();
    if !(head.starts_with("alter") || head.starts_with("create") || head == "comment") {
        return None;
    }
    let parsed = parse_tree(sql).ok()?;
    let [raw] = parsed.stmts.as_slice() else {
        return None;
    };
    let key = |r: &pg_query::protobuf::RangeVar| {
        if r.schemaname.is_empty() {
            crate::schemas::resolve_unqualified(&r.relname)
        } else {
            crate::schemas::relation_key(&r.schemaname, &r.relname)
        }
    };
    let strings = |items: &[pg_query::protobuf::Node]| -> Vec<String> {
        items
            .iter()
            .filter_map(|n| match n.node.as_ref() {
                Some(N::String(s)) => Some(s.sval.clone()),
                _ => None,
            })
            .collect()
    };
    match raw.stmt.as_ref()?.node.as_ref()? {
        N::AlterTableStmt(a) => Some(OwnerTarget::Relation(key(a.relation.as_ref()?))),
        N::IndexStmt(i) => Some(OwnerTarget::Relation(key(i.relation.as_ref()?))),
        N::CommentStmt(c) => {
            use pg_query::protobuf::ObjectType as OT;
            let names = match c.object.as_ref()?.node.as_ref()? {
                N::List(l) => strings(&l.items),
                N::String(s) => vec![s.sval.clone()],
                _ => return None,
            };
            match OT::try_from(c.objtype).ok()? {
                OT::ObjectRule | OT::ObjectPolicy => {
                    let (name, rel) = names.split_last()?;
                    let relation = match rel {
                        [r] => crate::schemas::resolve_unqualified(r),
                        [s, r] => crate::schemas::relation_key(s, r),
                        _ => return None,
                    };
                    Some(OwnerTarget::RelationOf(relation, name.clone()))
                }
                OT::ObjectStatisticExt => Some(OwnerTarget::Statistics(names.join("."))),
                _ => None,
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod alter_table_lock_tests {
    use super::ddl_locks;

    fn mode(sql: &str) -> i32 {
        ddl_locks(sql)[0].1
    }

    /// `AlterTableGetLockLevel`'s levels, as PostgreSQL 15 takes them.
    #[test]
    fn alter_table_takes_the_lock_its_actions_need() {
        assert_eq!(mode("alter table t validate constraint c"), 4);
        assert_eq!(mode("alter table t set without cluster"), 4);
        assert_eq!(mode("alter table t alter a set statistics 10"), 4);
        assert_eq!(mode("alter table t set (fillfactor = 70)"), 4);
        assert_eq!(mode("alter table t enable trigger user"), 6);
        assert_eq!(
            mode("alter table t add foreign key (a) references u (a)"),
            6
        );
        assert_eq!(mode("alter table t add check (a > 0)"), 8);
        assert_eq!(mode("alter table t add column b int"), 8);
        // The strongest of several actions.
        assert_eq!(
            mode("alter table t enable trigger all, add column b int"),
            8
        );
        assert_eq!(
            mode("alter table t validate constraint c, disable trigger all"),
            6
        );
    }
}

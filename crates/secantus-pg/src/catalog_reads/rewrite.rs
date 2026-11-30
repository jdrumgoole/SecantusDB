//! The catalog reads of a view's rules (RP-290): the relation cache's read
//! of them, and the rewriter's walk of the query the view becomes.
//!
//! - `RelationBuildRuleLock` reads each of the relation's `pg_rewrite` rows
//!   and, when the row's `ev_action` was moved out of line
//!   (`heap_toast_insert_or_update`), fetches it: `toast_fetch_datum` opens
//!   `pg_toast_2618` and its index (`toast_open_indexes` reads the index
//!   list) and scans the index for the value's chunks. Which rules those
//!   are follows from the tree's text, compressed as PostgreSQL does.
//! - `ApplyRetrieveRule` copies the view's query and locks what it names
//!   (`AcquireRewriteLocks`): each relation is opened, and each join's
//!   alias variables are checked for a column dropped since
//!   (`get_rte_attribute_is_dropped`), an ATTNUM lookup a table's column,
//!   the row type of a function's.
//! - `fireRIRrules` goes on into the views the query names, its
//!   subqueries, its CTEs and its sublinks' queries.
//!
//! Not walked: the planning and execution of a system view's query (a user
//! view's is walked from its text), a user's rules other than a view's
//! `_RETURN`, and a composite-returning or user function's row type.

use std::sync::Mutex;

use super::*;
use crate::catalog_places::{toast_chunks, toasted_sizes, Varlena, REWRITE_FIXED};

/// `pg_toast_2618`, `pg_rewrite`'s TOAST table, and its index.
const REWRITE_TOAST: i64 = 2838;
const REWRITE_TOAST_INDEX: i64 = 2839;
/// `COERCE_IMPLICIT_CAST`.
const IMPLICIT_CAST: i64 = 2;
/// `record`.
const RECORD: i64 = 2249;

/// What `AcquireRewriteLocks` reads for one range table entry or one join
/// alias variable.
#[derive(Debug, PartialEq)]
enum Lock {
    /// `table_open`.
    Open(i64),
    /// `get_rte_attribute_is_dropped` of a table's column.
    Column(i64, i64),
    /// The same of a function's column: `get_expr_result_type`.
    Function(i64),
}

/// A view's rules, as the relation cache and the rewriter read them.
#[derive(Debug, Default)]
pub(crate) struct ViewRules {
    /// Its `pg_rewrite` rows.
    rows: i64,
    /// The stored size of each value moved out of line.
    toasted: Vec<u32>,
    /// `AcquireRewriteLocks`' reads of its query.
    locks: Vec<Lock>,
    /// The views its query names, where `fireRIRrules` goes on.
    views: Vec<i64>,
}

impl Model<'_> {
    /// `RelationBuildRuleLock`.
    pub(super) fn build_rule_lock(&mut self, rel: &Rel) {
        if self.silent > 0 {
            return;
        }
        let rules = self.h.cr_view_rules(rel);
        self.ct.index(2693, vec![K::O(rel.oid)], rules.rows);
        for size in &rules.toasted {
            // `toast_fetch_datum`.
            if let Some(toast) = self.catalog_rel(REWRITE_TOAST) {
                self.open_relation(&toast);
                self.index_list(&toast);
                self.open_catalog_index(REWRITE_TOAST_INDEX);
                self.ct.index(
                    REWRITE_TOAST_INDEX,
                    vec![K::O(rel.oid)],
                    toast_chunks(*size),
                );
            }
        }
    }

    /// `check_enable_rls`, which `fireRIRrules` asks of each table: a
    /// built-in relation (below `FirstNormalObjectId`) has no row security
    /// to read.
    pub(super) fn row_security(&mut self, rel: &Rel) {
        if rel.kind == 'r' && rel.oid >= FIRST_NORMAL_OBJECT_ID {
            self.search(Cache::RelOid, vec![K::O(rel.oid)], |_| true);
        }
    }

    /// `ApplyRetrieveRule` of a view, and `fireRIRrules` of its query.
    pub(super) fn retrieve_rule(&mut self, rel: &Rel) {
        if self.silent > 0 || rel.kind != 'v' || self.active_views.contains(&rel.oid) {
            return;
        }
        let rules = self.h.cr_view_rules(rel);
        for lock in &rules.locks {
            match lock {
                Lock::Open(oid) => {
                    if let Some(r) = self.rel_by_oid(*oid) {
                        self.open_relation(&r);
                        self.row_security(&r);
                    }
                }
                Lock::Column(oid, att) => {
                    self.search(Cache::AttNum, vec![K::O(*oid), K::O(*att)], |_| true);
                }
                Lock::Function(oid) => {
                    self.proc_oid(*oid);
                    if let Some(p) = builtin().procs.get(oid) {
                        // `build_function_result_tupdesc_t`, else
                        // `get_type_func_class`.
                        if p.ret == RECORD {
                            for t in &p.out {
                                self.type_oid(*t);
                            }
                        } else {
                            self.type_oid(p.ret);
                        }
                    }
                }
            }
        }
        self.active_views.push(rel.oid);
        for oid in &rules.views {
            if let Some(view) = self.rel_by_oid(*oid) {
                self.open_relation(&view);
                self.retrieve_rule(&view);
            }
        }
        self.active_views.pop();
    }
}

impl PgHandler {
    /// A view's rules: a system view's from the trees `initdb` would
    /// store, read once per process, a user view's from its own.
    fn cr_view_rules(&self, rel: &Rel) -> Arc<ViewRules> {
        static SYSTEM: OnceLock<Mutex<HashMap<i64, Arc<ViewRules>>>> = OnceLock::new();
        let unknown = || {
            Arc::new(ViewRules {
                rows: 1,
                ..ViewRules::default()
            })
        };
        if !rel.catalog {
            let key = if rel.nsp == PUBLIC {
                rel.name.clone()
            } else {
                match self.namespaces().into_iter().find(|(_, o)| *o == rel.nsp) {
                    Some((schema, _)) => format!("{schema}.{}", rel.name),
                    None => return unknown(),
                }
            };
            let Ok(docs) = self.type_catalog_docs(Self::VIEW_COLLECTION) else {
                return unknown();
            };
            let action = docs
                .iter()
                .find(|d| d.get_str("view").or_else(|_| d.get_str("_id")) == Ok(key.as_str()))
                .and_then(|d| d.get_str("ev_action").ok());
            return action.map_or_else(unknown, |a| {
                Arc::new(view_rules(rel.oid, &[("_RETURN", "<>", a)]))
            });
        }
        let memo = SYSTEM.get_or_init(Mutex::default);
        let held = |m: &Mutex<HashMap<i64, Arc<ViewRules>>>| {
            m.lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&rel.oid)
                .cloned()
        };
        if let Some(r) = held(memo) {
            return r;
        }
        let trees = self.system_rule_trees();
        let rules: Vec<(&str, &str, &str)> = trees
            .iter()
            .filter(|((oid, _), _)| *oid == rel.oid)
            .map(|((_, name), (qual, action))| (name.as_str(), qual.as_str(), action.as_str()))
            .collect();
        if rules.is_empty() {
            // The trees were not built: the next read tries again.
            return unknown();
        }
        let rules = Arc::new(view_rules(rel.oid, &rules));
        memo.lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(rel.oid, Arc::clone(&rules));
        rules
    }
}

/// The rules `(name, ev_qual, ev_action)` of the view `oid`.
fn view_rules(oid: i64, rules: &[(&str, &str, &str)]) -> ViewRules {
    let mut out = ViewRules {
        rows: rules.len() as i64,
        ..ViewRules::default()
    };
    for (name, qual, action) in rules {
        let vars = [Varlena::text(qual), Varlena::text(action)];
        out.toasted
            .extend(toasted_sizes(8, false, REWRITE_FIXED, &vars).unwrap_or_default());
        if *name == "_RETURN" {
            if let Some(Tree::List(queries)) = read(action) {
                for q in &queries {
                    walk_query(q, oid, &mut out);
                }
            }
        }
    }
    out
}

/// `AcquireRewriteLocks` and `fireRIRrules` over one query of the view
/// `view`, whose OLD and NEW entries name the view itself.
fn walk_query(query: &Tree, view: i64, out: &mut ViewRules) {
    let rtable = query.items("rtable");
    for rte in rtable {
        match rte.int("rtekind") {
            // RTE_RELATION
            Some(0) => {
                let Some(oid) = rte.int("relid") else {
                    continue;
                };
                out.locks.push(Lock::Open(oid));
                if oid != view && rte.atom("relkind") == Some("v") {
                    out.views.push(oid);
                }
            }
            // RTE_SUBQUERY
            Some(1) => {
                if let Some(q) = rte.child("subquery") {
                    walk_query(q, view, out);
                }
            }
            // RTE_JOIN
            Some(2) => {
                for item in rte.items("joinaliasvars") {
                    out.locks.extend(alias_lock(item, rtable));
                }
            }
            _ => {}
        }
    }
    for cte in query.items("cteList") {
        if let Some(q) = cte.child("ctequery") {
            walk_query(q, view, out);
        }
    }
    if query.atom("hasSubLinks") == Some("true") {
        if let Tree::Node(_, fields) = query {
            for (name, values) in fields {
                if name != "cteList" {
                    for v in values {
                        sublinks(v, view, out);
                    }
                }
            }
        }
    }
}

/// What checking one join alias variable reads
/// (`get_rte_attribute_is_dropped`): nothing for a join's, a subquery's or
/// a VALUES' column, nor for a merged column that is no plain variable.
fn alias_lock(item: &Tree, rtable: &[Tree]) -> Option<Lock> {
    let mut item = item;
    // `strip_implicit_coercions`.
    loop {
        let format = match item.label()? {
            "FUNCEXPR" => "funcformat",
            "RELABELTYPE" => "relabelformat",
            "COERCEVIAIO" | "ARRAYCOERCEEXPR" => "coerceformat",
            "CONVERTROWTYPEEXPR" => "convertformat",
            _ => break,
        };
        if item.int(format) != Some(IMPLICIT_CAST) {
            return None;
        }
        item = item.items("args").first().or_else(|| item.child("arg"))?;
    }
    if item.label() != Some("VAR") {
        return None;
    }
    let at = usize::try_from(item.int("varno")? - 1).ok()?;
    let att = item.int("varattno")?;
    let rte = rtable.get(at)?;
    match rte.int("rtekind")? {
        0 => Some(Lock::Column(rte.int("relid")?, att)),
        // RTE_FUNCTION: the function the column is of; one with a column
        // definition list has all of its columns.
        3 => {
            let mut done = 0;
            for f in rte.items("functions") {
                let count = f.int("funccolcount")?;
                if att <= done + count {
                    let listed = !f.items("funccolnames").is_empty();
                    let call = f.child("funcexpr")?;
                    return (!listed && call.label() == Some("FUNCEXPR"))
                        .then(|| call.int("funcid").map(Lock::Function))
                        .flatten();
                }
                done += count;
            }
            None
        }
        _ => None,
    }
}

/// The queries of the sublinks in an expression: not a range table's
/// subquery, which [`walk_query`] comes to itself.
fn sublinks(tree: &Tree, view: i64, out: &mut ViewRules) {
    match tree {
        Tree::List(items) => {
            for t in items {
                sublinks(t, view, out);
            }
        }
        Tree::Node(label, fields) if label != "QUERY" => {
            for (name, values) in fields {
                for v in values {
                    if label == "SUBLINK" && name == "subselect" {
                        walk_query(v, view, out);
                    } else {
                        sublinks(v, view, out);
                    }
                }
            }
        }
        _ => {}
    }
}

/// A stored node tree (`nodeToString`): a node's label and fields, a list,
/// or a token.
#[derive(Debug, PartialEq)]
enum Tree {
    Node(String, Vec<(String, Vec<Tree>)>),
    List(Vec<Tree>),
    Atom(String),
}

impl Tree {
    fn label(&self) -> Option<&str> {
        match self {
            Tree::Node(label, _) => Some(label),
            _ => None,
        }
    }

    fn child(&self, field: &str) -> Option<&Tree> {
        match self {
            Tree::Node(_, fields) => fields.iter().find(|f| f.0 == field)?.1.first(),
            _ => None,
        }
    }

    fn items(&self, field: &str) -> &[Tree] {
        match self.child(field) {
            Some(Tree::List(items)) => items,
            _ => &[],
        }
    }

    fn atom(&self, field: &str) -> Option<&str> {
        match self.child(field) {
            Some(Tree::Atom(a)) => Some(a),
            _ => None,
        }
    }

    fn int(&self, field: &str) -> Option<i64> {
        self.atom(field)?.parse().ok()
    }
}

/// `stringToNode`, as far as the shape: `None` for text it cannot read or
/// one nested deeper than any expression is walked.
fn read(text: &str) -> Option<Tree> {
    let tokens = tokens(text);
    let mut at = 0;
    let tree = read_one(&tokens, &mut at, 0)?;
    (at == tokens.len()).then_some(tree)
}

fn read_one(tokens: &[&str], at: &mut usize, depth: u32) -> Option<Tree> {
    if depth > MAX_DEPTH {
        return None;
    }
    let token = *tokens.get(*at)?;
    *at += 1;
    match token {
        "{" => {
            let label = (*tokens.get(*at)?).to_string();
            *at += 1;
            let mut fields: Vec<(String, Vec<Tree>)> = Vec::new();
            loop {
                let token = *tokens.get(*at)?;
                if token == "}" {
                    *at += 1;
                    return Some(Tree::Node(label, fields));
                }
                // A field's first value may itself start with a colon.
                let begins = fields.last().is_none_or(|f| !f.1.is_empty());
                match token.strip_prefix(':') {
                    Some(name) if begins => {
                        fields.push((name.to_string(), Vec::new()));
                        *at += 1;
                    }
                    _ => {
                        let value = read_one(tokens, at, depth + 1)?;
                        fields.last_mut()?.1.push(value);
                    }
                }
            }
        }
        "(" => {
            let mut items = Vec::new();
            while *tokens.get(*at)? != ")" {
                items.push(read_one(tokens, at, depth + 1)?);
            }
            *at += 1;
            Some(Tree::List(items))
        }
        "}" | ")" => None,
        atom => Some(Tree::Atom(atom.to_string())),
    }
}

/// `pg_strtok`: tokens end at whitespace and at each of `(){}`, which are
/// tokens of their own, a backslash taking the next character with it.
fn tokens(text: &str) -> Vec<&str> {
    let b = text.as_bytes();
    let space = |c: u8| matches!(c, b' ' | b'\n' | b'\t');
    let mark = |c: u8| matches!(c, b'(' | b')' | b'{' | b'}');
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        if space(b[i]) {
            i += 1;
            continue;
        }
        if mark(b[i]) {
            i += 1;
        } else {
            while i < b.len() && !space(b[i]) && !mark(b[i]) {
                i += if b[i] == b'\\' && i + 1 < b.len() {
                    2
                } else {
                    1
                };
            }
            // A backslash before a multi-byte character took its first
            // byte alone.
            while !text.is_char_boundary(i) {
                i += 1;
            }
        }
        out.push(&text[start..i]);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stored_tree_is_read_as_pg_strtok_splits_it() {
        let t = read(r#"({A :x \(a\)\ b :y :z :l (o 1 2) :c 4 [ 1 0 ] :n <>})"#);
        let Some(Tree::List(items)) = t else {
            panic!("no list");
        };
        let a = &items[0];
        assert_eq!(a.label(), Some("A"));
        assert_eq!(a.atom("x"), Some(r"\(a\)\ b"));
        assert_eq!(a.atom("y"), Some(":z"));
        assert_eq!(a.items("l").len(), 3);
        assert_eq!(a.int("c"), Some(4));
        assert_eq!(a.atom("n"), Some("<>"));
        assert_eq!(read("({A :x 1)"), None);
        assert_eq!(read("({A :x 1}"), None);
        assert_eq!(read(&"(".repeat(100_000)), None);
    }

    #[test]
    fn a_view_rule_locks_its_relations_and_its_join_columns() {
        let action = "({QUERY :hasSubLinks true :cteList <> :rtable (\
            {RANGETBLENTRY :rtekind 0 :relid 900 :relkind v} \
            {RANGETBLENTRY :rtekind 0 :relid 1259 :relkind r} \
            {RANGETBLENTRY :rtekind 0 :relid 12000 :relkind v} \
            {RANGETBLENTRY :rtekind 3 :functions ({RANGETBLFUNCTION :funcexpr \
              {FUNCEXPR :funcid 2022} :funccolcount 2 :funccolnames <>})} \
            {RANGETBLENTRY :rtekind 2 :joinaliasvars (\
              {VAR :varno 2 :varattno 1} \
              {RELABELTYPE :arg {VAR :varno 2 :varattno 2} :relabelformat 2} \
              {RELABELTYPE :arg {VAR :varno 2 :varattno 3} :relabelformat 1} \
              {VAR :varno 4 :varattno 2} {VAR :varno 5 :varattno 1} \
              {COALESCEEXPR :args ({VAR :varno 2 :varattno 4})})}) \
            :jointree {FROMEXPR :quals {SUBLINK :testexpr <> :subselect \
              {QUERY :hasSubLinks false :rtable (\
                {RANGETBLENTRY :rtekind 0 :relid 2615 :relkind r})}}}})";
        let r = view_rules(900, &[("_RETURN", "<>", action)]);
        assert_eq!(r.rows, 1);
        assert_eq!(r.views, [12000]);
        assert_eq!(
            r.locks,
            [
                Lock::Open(900),
                Lock::Open(1259),
                Lock::Open(12000),
                Lock::Column(1259, 1),
                Lock::Column(1259, 2),
                Lock::Function(2022),
                Lock::Open(2615),
            ]
        );
    }
}

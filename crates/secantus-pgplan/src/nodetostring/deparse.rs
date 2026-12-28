//! `ruleutils.c` over an analysed `Query`: `pg_get_viewdef`'s text, printed
//! from the tree `pg_rewrite` holds as PostgreSQL prints it (RP-798).
//!
//! A transcription of `get_query_def` and everything a stored SELECT
//! reaches from it, each function under its C name: the alias choice
//! (`set_deparse_for_query`), the clauses, the expressions and the names
//! (`generate_relation_name` and its kin, which qualify what the session's
//! `search_path` does not find). What it does not transcribe -- a constant
//! of a type it has no output function for, a `Param`, a data-modifying
//! query -- is an error, never an approximate text.

use super::catalog::*;
use super::func::FuncDetail;
use super::nodefuncs::{expr_type, expr_typmod, is_length_coercion, strip_implicit_coercions};
use super::nodes::*;
use super::parse::{AnalysisContext, Analyzer};
use super::{unsupported, AnalysisError, R};
use crate::scalar::quote_identifier;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

const PRETTYINDENT_STD: i32 = 8;
const PRETTYINDENT_JOIN: i32 = 4;
const PRETTYINDENT_VAR: i32 = 4;
const PRETTYINDENT_LIMIT: i32 = 40;
const NAMEDATALEN: usize = 64;

/// How `pg_get_viewdef` was asked to print. Line breaks and indentation
/// (`PRETTYFLAG_INDENT`) are always on, as they are for every form of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Style {
    /// `PRETTYFLAG_PAREN`: leave out the parentheses precedence implies.
    pub pretty: bool,
    /// The wrap column: 0 puts each item on its own line, a negative one
    /// wraps nothing.
    pub wrap: i32,
}

/// `pg_get_viewdef`'s text for the view `relid`, whose `_RETURN` rule's
/// action is `query` (`make_viewdef`).
pub fn viewdef(ctx: &AnalysisContext<'_>, relid: Oid, query: &Query, style: Style) -> R<String> {
    let a = Analyzer::new(ctx);
    let result_desc: Vec<String> = a
        .relation_tupdesc(relid)
        .into_iter()
        .map(|c| c.name)
        .collect();
    let mut p = Deparser {
        a: &a,
        buf: String::new(),
        namespaces: Vec::new(),
        window_clause: &[],
        window_tlist: &[],
        varprefix: false,
        style,
        indent: 0,
        in_group_by: false,
    };
    p.get_query_def(query, &[], Some(&result_desc), true, 0)?;
    p.buf.push(';');
    Ok(p.buf)
}

/// `deparse_columns`.
#[derive(Clone, Default)]
struct Columns {
    colnames: Vec<Option<String>>,
    new_colnames: Vec<Option<String>>,
    is_new_col: Vec<bool>,
    printaliases: bool,
    parent_using: Vec<String>,
    leftrti: usize,
    rightrti: usize,
    leftattnos: Vec<i32>,
    rightattnos: Vec<i32>,
    using_names: Vec<String>,
}

impl Columns {
    /// `expand_colnames_array_to`.
    fn expand_to(&mut self, n: usize) {
        if n > self.colnames.len() {
            self.colnames.resize(n, None);
        }
    }
}

/// `deparse_namespace`.
struct Namespace<'q> {
    rtable: &'q [RangeTblEntry],
    ctes: &'q [CommonTableExpr],
    rtable_names: Vec<Option<String>>,
    rtable_columns: Vec<Columns>,
    unique_using: bool,
    using_names: Vec<String>,
}

/// `deparse_context`. `namespaces` has the innermost level last.
struct Deparser<'p, 'a, 'q> {
    a: &'p Analyzer<'a>,
    buf: String,
    namespaces: Vec<Rc<Namespace<'q>>>,
    window_clause: &'q [WindowClause],
    window_tlist: &'q [TargetEntry],
    varprefix: bool,
    style: Style,
    indent: i32,
    /// `special_exprkind == EXPR_KIND_GROUP_BY`.
    in_group_by: bool,
}

fn bad<T>(what: impl Into<String>) -> R<T> {
    Err(AnalysisError::new(what.into()))
}

/// `rt_fetch`.
fn rt_fetch(rtable: &[RangeTblEntry], rti: usize) -> R<&RangeTblEntry> {
    match rti.checked_sub(1).and_then(|i| rtable.get(i)) {
        Some(r) => Ok(r),
        None => bad(format!("bogus varno: {rti}")),
    }
}

/// `base` with `_n`, its end clipped so that the whole fits a name.
fn numbered_name(base: &str, n: u32) -> String {
    let suffix = format!("_{n}");
    let mut len = base.len();
    while len + suffix.len() >= NAMEDATALEN {
        len -= 1;
        while !base.is_char_boundary(len) {
            len -= 1;
        }
    }
    format!("{}{suffix}", &base[..len])
}

fn remove_spaces(s: &mut String) {
    s.truncate(s.trim_end_matches(' ').len());
}

/// The length of the line being written.
fn current_line_len(s: &str) -> usize {
    s.rsplit('\n').next().map_or(0, str::len)
}

/// `quote_qualified_identifier`.
fn quote_qualified(nsp: Option<&str>, name: &str) -> String {
    match nsp {
        Some(n) => format!("{}.{}", quote_identifier(n), quote_identifier(name)),
        None => quote_identifier(name),
    }
}

/// `get_sortgroupref_tle`.
fn sortgroupref_tle(r: u32, tlist: &[TargetEntry]) -> R<&TargetEntry> {
    match tlist.iter().find(|t| t.ressortgroupref == r) {
        Some(t) => Ok(t),
        None => bad("ORDER/GROUP BY expression not found in targetlist"),
    }
}

/// `get_tle_by_resno`, of a column its query puts out.
fn output_tle(tlist: &[TargetEntry], resno: i32) -> R<&TargetEntry> {
    match tlist.iter().find(|t| t.resno == resno && !t.resjunk) {
        Some(t) => Ok(t),
        None => bad(format!("a subquery does not have attribute {resno}")),
    }
}

/// Whether `parent` sets an argument apart by its own syntax, as the
/// `isSimpleNode` cases that look at the parent agree.
fn parent_separates(parent: &Node) -> bool {
    match parent {
        Node::FuncExpr(f) => f.funcformat == CoercionForm::ExplicitCall,
        Node::OpExpr(o) => o.kind == OpKind::NullIf,
        Node::SubscriptingRef(_)
        | Node::ArrayExpr(_)
        | Node::RowExpr(_)
        | Node::CoalesceExpr(_)
        | Node::MinMaxExpr(_)
        | Node::Aggref(_)
        | Node::GroupingFunc(_)
        | Node::WindowFunc(_)
        | Node::CaseExpr(_) => true,
        _ => false,
    }
}

/// `looks_like_function`.
fn looks_like_function(cat: &Catalog, n: &Node) -> bool {
    match n {
        Node::FuncExpr(f) => match f.funcformat {
            CoercionForm::ExplicitCall => true,
            CoercionForm::SqlSyntax => !cat.proc_row(f.funcid).is_some_and(|p| {
                matches!(p.name.as_str(), "timezone" | "overlaps" | "is_normalized")
            }),
            _ => false,
        },
        Node::OpExpr(o) => o.kind == OpKind::NullIf,
        Node::CoalesceExpr(_) | Node::MinMaxExpr(_) | Node::SqlValueFunction(_) => true,
        _ => false,
    }
}

/// `colname_is_unique`.
fn colname_is_unique(name: &str, using_names: &[String], c: &Columns) -> bool {
    let taken = |l: &[Option<String>]| l.iter().any(|o| o.as_deref() == Some(name));
    !(taken(&c.colnames)
        || taken(&c.new_colnames)
        || using_names.iter().any(|o| o == name)
        || c.parent_using.iter().any(|o| o == name))
}

/// `make_colname_unique`.
fn make_colname_unique(name: &str, using_names: &[String], c: &Columns) -> String {
    if colname_is_unique(name, using_names, c) {
        return name.to_string();
    }
    let mut i = 0;
    loop {
        i += 1;
        let candidate = numbered_name(name, i);
        if colname_is_unique(&candidate, using_names, c) {
            return candidate;
        }
    }
}

impl<'p, 'a, 'q> Deparser<'p, 'a, 'q> {
    fn cat(&self) -> &'a Catalog {
        self.a.cat
    }

    /// The namespace `up` levels out.
    fn namespace(&self, up: usize) -> R<Rc<Namespace<'q>>> {
        match self.namespaces.len().checked_sub(up + 1) {
            Some(i) => Ok(Rc::clone(&self.namespaces[i])),
            None => bad(format!("bogus varlevelsup: {up}")),
        }
    }

    // ---- The choice of names ----

    /// `set_rtable_names`.
    fn set_rtable_names(
        &self,
        rtable: &[RangeTblEntry],
        parents: &[Rc<Namespace<'q>>],
    ) -> R<Vec<Option<String>>> {
        let mut counters: HashMap<String, u32> = HashMap::new();
        for p in parents {
            for n in p.rtable_names.iter().flatten() {
                counters.insert(n.clone(), 0);
            }
        }
        let mut out = Vec::new();
        for rte in rtable {
            let refname = match (&rte.alias, &rte.kind) {
                (Some(a), _) => Some(a.aliasname.clone()),
                (None, RteKind::Relation { relid, .. }) => Some(self.relation_name(*relid)?),
                (None, RteKind::Join { .. }) => None,
                _ => Some(rte.eref.aliasname.clone()),
            };
            let Some(refname) = refname else {
                out.push(None);
                continue;
            };
            let Some(mut n) = counters.get(&refname).copied() else {
                counters.insert(refname.clone(), 0);
                out.push(Some(refname));
                continue;
            };
            let chosen = loop {
                n += 1;
                let candidate = numbered_name(&refname, n);
                if !counters.contains_key(&candidate) {
                    break candidate;
                }
            };
            counters.insert(refname, n);
            counters.insert(chosen.clone(), 0);
            out.push(Some(chosen));
        }
        Ok(out)
    }

    /// `set_deparse_for_query`.
    fn set_deparse_for_query(
        &self,
        query: &'q Query,
        parents: &[Rc<Namespace<'q>>],
    ) -> R<Namespace<'q>> {
        let mut ns = Namespace {
            rtable: &query.rtable,
            ctes: &query.cte_list,
            rtable_names: self.set_rtable_names(&query.rtable, parents)?,
            rtable_columns: vec![Columns::default(); query.rtable.len()],
            unique_using: false,
            using_names: Vec::new(),
        };
        if let Some(jt) = &query.jointree {
            for n in &jt.fromlist {
                ns.unique_using |= Self::has_dangerous_join_using(&ns, n)?;
            }
            for n in &jt.fromlist {
                Self::set_using_names(&mut ns, n, &[])?;
            }
        }
        for i in 0..ns.rtable.len() {
            let mut c = std::mem::take(&mut ns.rtable_columns[i]);
            let rte = &ns.rtable[i];
            if matches!(rte.kind, RteKind::Join { .. }) {
                Self::set_join_column_names(&ns, rte, &mut c)?;
            } else {
                self.set_relation_column_names(&ns, rte, &mut c)?;
            }
            ns.rtable_columns[i] = c;
        }
        Ok(ns)
    }

    /// `has_dangerous_join_using`.
    fn has_dangerous_join_using(ns: &Namespace<'q>, n: &JoinTreeNode) -> R<bool> {
        let JoinTreeNode::JoinExpr(j) = n else {
            return Ok(false);
        };
        if j.alias.is_none() && !j.using_clause.is_empty() {
            if let RteKind::Join {
                joinmergedcols,
                joinaliasvars,
                ..
            } = &rt_fetch(ns.rtable, j.rtindex as usize)?.kind
            {
                let merged = joinaliasvars.iter().take(*joinmergedcols as usize);
                if merged.into_iter().any(|v| !matches!(v, Node::Var(_))) {
                    return Ok(true);
                }
            }
        }
        Ok(Self::has_dangerous_join_using(ns, &j.larg)?
            || Self::has_dangerous_join_using(ns, &j.rarg)?)
    }

    /// `identify_join_columns`.
    fn identify_join_columns(j: &JoinExpr, rte: &RangeTblEntry, c: &mut Columns) -> R<()> {
        let rti = |n: &JoinTreeNode| match n {
            JoinTreeNode::RangeTblRef(r) => *r as usize,
            JoinTreeNode::JoinExpr(j) => j.rtindex as usize,
        };
        c.leftrti = rti(&j.larg);
        c.rightrti = rti(&j.rarg);
        let RteKind::Join {
            joinmergedcols,
            joinaliasvars,
            joinleftcols,
            joinrightcols,
            ..
        } = &rte.kind
        else {
            return bad("a join without a join entry");
        };
        let n = joinaliasvars.len();
        let merged = *joinmergedcols as usize;
        c.leftattnos = joinleftcols.clone();
        c.leftattnos.resize(n, 0);
        c.rightattnos = vec![0; n];
        let mut at = joinleftcols.len();
        for (i, attno) in joinrightcols.iter().enumerate() {
            let slot = if i < merged {
                i
            } else {
                at += 1;
                at - 1
            };
            match c.rightattnos.get_mut(slot) {
                Some(s) => *s = *attno,
                None => return bad("a join column out of range"),
            }
        }
        Ok(())
    }

    /// Give `name` to the join column `i`'s input columns.
    fn push_down_name(ns: &mut Namespace<'q>, c: &Columns, i: usize, name: &str) {
        for (rti, attnos) in [(c.leftrti, &c.leftattnos), (c.rightrti, &c.rightattnos)] {
            // Not a system column.
            if let Some(attno) = attnos.get(i).copied().filter(|a| *a > 0) {
                let child = &mut ns.rtable_columns[rti - 1];
                child.expand_to(attno as usize);
                child.colnames[attno as usize - 1] = Some(name.to_string());
            }
        }
    }

    /// `set_using_names`.
    fn set_using_names(ns: &mut Namespace<'q>, n: &JoinTreeNode, parent: &[String]) -> R<()> {
        let JoinTreeNode::JoinExpr(j) = n else {
            return Ok(());
        };
        let at = j.rtindex as usize;
        let rte = rt_fetch(ns.rtable, at)?;
        let mut c = std::mem::take(&mut ns.rtable_columns[at - 1]);
        Self::identify_join_columns(j, rte, &mut c)?;
        if rte.alias.is_none() {
            for i in 0..c.colnames.len() {
                if let Some(name) = c.colnames[i].clone() {
                    Self::push_down_name(ns, &c, i, &name);
                }
            }
        }
        let mut parent_using = parent.to_vec();
        if !j.using_clause.is_empty() {
            c.expand_to(j.using_clause.len());
            for (i, written) in j.using_clause.iter().enumerate() {
                let name = match &c.colnames[i] {
                    Some(n) => n.clone(),
                    None => {
                        let wanted = rte
                            .alias
                            .as_ref()
                            .and_then(|a| a.colnames.get(i))
                            .unwrap_or(written);
                        let name = make_colname_unique(wanted, &ns.using_names, &c);
                        if ns.unique_using {
                            ns.using_names.push(name.clone());
                        }
                        c.colnames[i] = Some(name.clone());
                        name
                    }
                };
                c.using_names.push(name.clone());
                parent_using.push(name.clone());
                Self::push_down_name(ns, &c, i, &name);
            }
        }
        for rti in [c.leftrti, c.rightrti] {
            ns.rtable_columns[rti - 1].parent_using = parent_using.clone();
        }
        ns.rtable_columns[at - 1] = c;
        Self::set_using_names(ns, &j.larg, &parent_using)?;
        Self::set_using_names(ns, &j.rarg, &parent_using)
    }

    /// An entry's current column names, `None` for a dropped column
    /// (`set_relation_column_names`' `real_colnames`).
    fn real_colnames(&self, rte: &RangeTblEntry) -> R<Vec<Option<String>>> {
        match &rte.kind {
            RteKind::Relation { relid, .. } => Ok(self
                .a
                .relation_tupdesc(*relid)
                .into_iter()
                .map(|c| (!c.dropped).then_some(c.name))
                .collect()),
            // `expandRTE`, with the dropped columns of a composite result.
            RteKind::Function {
                functions,
                funcordinality,
            } => {
                let mut out = Vec::new();
                for f in functions {
                    let first = out.len();
                    let desc = if f.funccolnames.is_empty() {
                        self.a.get_expr_result_type(&f.funcexpr)?.2
                    } else {
                        None
                    };
                    for i in 0..f.funccolcount as usize {
                        let column = desc.as_ref().and_then(|d| d.get(i));
                        out.push(if column.is_some_and(|c| c.dropped) {
                            None
                        } else {
                            rte.eref
                                .colnames
                                .get(first + i)
                                .cloned()
                                .or_else(|| column.map(|c| c.name.clone()))
                        });
                    }
                }
                if *funcordinality {
                    out.push(rte.eref.colnames.last().cloned());
                }
                Ok(out)
            }
            _ => Ok(rte
                .eref
                .colnames
                .iter()
                .map(|n| (!n.is_empty()).then(|| n.clone()))
                .collect()),
        }
    }

    /// `set_relation_column_names`.
    fn set_relation_column_names(
        &self,
        ns: &Namespace<'q>,
        rte: &RangeTblEntry,
        c: &mut Columns,
    ) -> R<()> {
        let real = self.real_colnames(rte)?;
        c.expand_to(real.len());
        let written = rte.alias.as_ref().map_or(&[][..], |a| &a.colnames[..]);
        let noldcolumns = rte.eref.colnames.len();
        let mut changed_any = false;
        // Set on the entry only after the loop: `colname_is_unique` would
        // otherwise read them, as it does not in the C.
        let (mut new_colnames, mut is_new_col) = (Vec::new(), Vec::new());
        for (i, real_name) in real.iter().enumerate() {
            let Some(real_name) = real_name else {
                continue;
            };
            let name = match &c.colnames[i] {
                Some(n) => n.clone(),
                None => {
                    let wanted = written.get(i).unwrap_or(real_name);
                    let name = make_colname_unique(wanted, &ns.using_names, c);
                    c.colnames[i] = Some(name.clone());
                    name
                }
            };
            changed_any |= name != *real_name;
            new_colnames.push(Some(name));
            is_new_col.push(i >= noldcolumns);
        }
        c.new_colnames = new_colnames;
        c.is_new_col = is_new_col;
        c.printaliases = match &rte.kind {
            RteKind::Relation { .. } => changed_any,
            RteKind::Function { .. } => true,
            _ => !written.is_empty() || changed_any,
        };
        Ok(())
    }

    /// `set_join_column_names`.
    fn set_join_column_names(ns: &Namespace<'q>, rte: &RangeTblEntry, c: &mut Columns) -> R<()> {
        if c.leftrti == 0 || c.rightrti == 0 {
            return bad("a join entry outside the join tree");
        }
        let left = &ns.rtable_columns[c.leftrti - 1];
        let right = &ns.rtable_columns[c.rightrti - 1];
        let noldcolumns = rte.eref.colnames.len();
        c.expand_to(noldcolumns);
        let child_name = |side: &Columns, attno: i32| {
            side.colnames
                .get(attno as usize - 1)
                .and_then(Option::clone)
        };
        let mut changed_any = false;
        for i in c.using_names.len()..noldcolumns {
            let real = if c.leftattnos[i] > 0 {
                child_name(left, c.leftattnos[i])
            } else if c.rightattnos[i] > 0 {
                child_name(right, c.rightattnos[i])
            } else {
                // A system column.
                Some(rte.eref.colnames[i].clone())
            };
            let (Some(real), Some(alias)) = (&real, &rte.alias) else {
                // Dropped, or an unnamed join's column: the child's name.
                c.colnames[i] = real;
                continue;
            };
            let name = match &c.colnames[i] {
                Some(n) => n.clone(),
                None => {
                    let wanted = alias.colnames.get(i).unwrap_or(real);
                    let name = make_colname_unique(wanted, &ns.using_names, c);
                    c.colnames[i] = Some(name.clone());
                    name
                }
            };
            changed_any |= name != *real;
        }
        // The join's columns as they would be if it were parsed now: the
        // merged ones, then each input's others, a column added since
        // among them.
        let (mut leftmerged, mut rightmerged) = (HashSet::new(), HashSet::new());
        let mut i = 0;
        c.new_colnames = Vec::new();
        c.is_new_col = Vec::new();
        while i < noldcolumns && c.leftattnos[i] != 0 && c.rightattnos[i] != 0 {
            let name = c.colnames[i].clone();
            c.new_colnames.push(name);
            c.is_new_col.push(false);
            leftmerged.insert(c.leftattnos[i]);
            rightmerged.insert(c.rightattnos[i]);
            i += 1;
        }
        for (side, merged) in [(left, &leftmerged), (right, &rightmerged)] {
            let mut ic = 0;
            for (jc, child) in side.new_colnames.iter().enumerate() {
                let is_new = side.is_new_col[jc];
                let name = if !is_new {
                    while side.colnames.get(ic).is_some_and(Option::is_none) {
                        ic += 1;
                    }
                    ic += 1;
                    if merged.contains(&(ic as i32)) {
                        continue;
                    }
                    while c.colnames.get(i).is_some_and(Option::is_none) {
                        i += 1;
                    }
                    i += 1;
                    match c.colnames.get(i - 1) {
                        Some(n) => n.clone(),
                        None => return bad("a join column without a name"),
                    }
                } else if let (Some(child), true) = (child, rte.alias.is_some()) {
                    let name = make_colname_unique(child, &ns.using_names, c);
                    changed_any |= name != *child;
                    Some(name)
                } else {
                    child.clone()
                };
                c.new_colnames.push(name);
                c.is_new_col.push(is_new);
            }
        }
        c.printaliases = rte.alias.is_some() && changed_any;
        Ok(())
    }

    // ---- Queries ----

    /// `appendContextKeyword`.
    fn keyword(&mut self, s: &str, before: i32, after: i32, plus: i32) {
        self.indent += before;
        remove_spaces(&mut self.buf);
        self.buf.push('\n');
        let amount = if self.indent < PRETTYINDENT_LIMIT {
            self.indent.max(0) + plus
        } else {
            let n =
                PRETTYINDENT_LIMIT + (self.indent - PRETTYINDENT_LIMIT) / (PRETTYINDENT_STD / 2);
            n % PRETTYINDENT_LIMIT + plus
        };
        self.buf.extend((0..amount).map(|_| ' '));
        self.buf.push_str(s);
        self.indent = (self.indent + after).max(0);
    }

    /// `(` where the output does not leave precedence to the reader.
    fn open(&mut self) {
        if !self.style.pretty {
            self.buf.push('(');
        }
    }

    fn close(&mut self) {
        if !self.style.pretty {
            self.buf.push(')');
        }
    }

    fn names(&mut self, names: &[String]) {
        let quoted: Vec<String> = names.iter().map(|n| quote_identifier(n)).collect();
        self.buf.push_str(&quoted.join(", "));
    }

    /// `get_query_def`, in a context of its own that shares the buffer.
    fn get_query_def(
        &mut self,
        query: &'q Query,
        parents: &[Rc<Namespace<'q>>],
        result_desc: Option<&[String]>,
        col_names_visible: bool,
        start_indent: i32,
    ) -> R<()> {
        if query.command_type != CMD_SELECT {
            return unsupported("printing a query that is not a SELECT");
        }
        let ns = Rc::new(self.set_deparse_for_query(query, parents)?);
        let mut namespaces = parents.to_vec();
        namespaces.push(ns);
        let varprefix = !parents.is_empty() || query.rtable.len() != 1;
        let mut inner = Deparser {
            a: self.a,
            buf: std::mem::take(&mut self.buf),
            namespaces,
            window_clause: &[],
            window_tlist: &[],
            varprefix,
            style: self.style,
            indent: start_indent,
            in_group_by: false,
        };
        let done = inner.get_select_query_def(query, result_desc, col_names_visible);
        self.buf = inner.buf;
        done
    }

    /// `get_query_def` of a query nested in this one.
    fn get_nested_query(
        &mut self,
        query: &'q Query,
        result_desc: Option<&[String]>,
        col_names_visible: bool,
    ) -> R<()> {
        let parents = self.namespaces.clone();
        self.get_query_def(query, &parents, result_desc, col_names_visible, self.indent)
    }

    /// `get_values_def`.
    fn get_values_def(&mut self, lists: &'q [Vec<Node>]) -> R<()> {
        self.buf.push_str("VALUES ");
        for (i, list) in lists.iter().enumerate() {
            self.buf.push_str(if i > 0 { ", (" } else { "(" });
            for (j, col) in list.iter().enumerate() {
                if j > 0 {
                    self.buf.push(',');
                }
                self.get_rule_expr_toplevel(col, false)?;
            }
            self.buf.push(')');
        }
        Ok(())
    }

    /// `get_with_clause`.
    fn get_with_clause(&mut self, query: &'q Query) -> R<()> {
        if query.cte_list.is_empty() {
            return Ok(());
        }
        self.indent += PRETTYINDENT_STD;
        self.buf.push(' ');
        let mut sep = if query.has_recursive {
            "WITH RECURSIVE "
        } else {
            "WITH "
        };
        for cte in &query.cte_list {
            self.buf.push_str(sep);
            self.buf.push_str(&quote_identifier(&cte.ctename));
            if !cte.aliascolnames.is_empty() {
                self.buf.push('(');
                self.names(&cte.aliascolnames);
                self.buf.push(')');
            }
            self.buf.push_str(match cte.ctematerialized {
                1 => " AS MATERIALIZED (",
                2 => " AS NOT MATERIALIZED (",
                _ => " AS (",
            });
            self.keyword("", 0, 0, 0);
            self.get_nested_query(&cte.ctequery, None, true)?;
            self.keyword("", 0, 0, 0);
            self.buf.push(')');
            if let Some(s) = &cte.search_clause {
                self.buf.push_str(if s.search_breadth_first {
                    " SEARCH BREADTH FIRST BY "
                } else {
                    " SEARCH DEPTH FIRST BY "
                });
                self.names(&s.search_col_list);
                self.buf.push_str(" SET ");
                self.buf.push_str(&quote_identifier(&s.search_seq_column));
            }
            if let Some(c) = &cte.cycle_clause {
                self.buf.push_str(" CYCLE ");
                self.names(&c.cycle_col_list);
                self.buf.push_str(" SET ");
                self.buf.push_str(&quote_identifier(&c.cycle_mark_column));
                let is_bool = |n: &Node, want: u8| {
                    matches!(n, Node::Const(Const {
                        consttype: BOOLOID,
                        constvalue: Some(Datum::ByVal { bytes, .. }),
                        ..
                    }) if bytes[0] == want)
                };
                if !(is_bool(&c.cycle_mark_value, 1) && is_bool(&c.cycle_mark_default, 0)) {
                    self.buf.push_str(" TO ");
                    self.get_rule_expr(&c.cycle_mark_value, false)?;
                    self.buf.push_str(" DEFAULT ");
                    self.get_rule_expr(&c.cycle_mark_default, false)?;
                }
                self.buf.push_str(" USING ");
                self.buf.push_str(&quote_identifier(&c.cycle_path_column));
            }
            sep = ", ";
        }
        self.indent -= PRETTYINDENT_STD;
        self.keyword("", 0, 0, 0);
        Ok(())
    }

    /// `get_select_query_def`.
    fn get_select_query_def(
        &mut self,
        query: &'q Query,
        result_desc: Option<&[String]>,
        col_names_visible: bool,
    ) -> R<()> {
        self.get_with_clause(query)?;
        self.window_clause = &query.window_clause;
        self.window_tlist = &query.target_list;
        let force_colno = match &query.set_operations {
            Some(s) => {
                self.get_setop_stmt(s, query, result_desc, col_names_visible)?;
                true
            }
            None => {
                self.get_basic_select_query(query, result_desc, col_names_visible)?;
                false
            }
        };
        let std = PRETTYINDENT_STD;
        if !query.sort_clause.is_empty() {
            self.keyword(" ORDER BY ", -std, std, 1);
            self.get_rule_orderby(&query.sort_clause, &query.target_list, force_colno)?;
        }
        if let Some(offset) = &query.limit_offset {
            self.keyword(" OFFSET ", -std, std, 0);
            self.get_rule_expr(offset, false)?;
        }
        if let Some(count) = &query.limit_count {
            if query.limit_option == 1 {
                self.keyword(" FETCH FIRST ", -std, std, 0);
                self.buf.push('(');
                self.get_rule_expr(count, false)?;
                self.buf.push_str(") ROWS WITH TIES");
            } else {
                self.keyword(" LIMIT ", -std, std, 0);
                if matches!(
                    count,
                    Node::Const(Const {
                        constvalue: None,
                        ..
                    })
                ) {
                    self.buf.push_str("ALL");
                } else {
                    self.get_rule_expr(count, false)?;
                }
            }
        }
        if query.has_for_update {
            for rc in query.row_marks.iter().filter(|rc| !rc.pushed_down) {
                let what = match rc.strength {
                    1 => " FOR KEY SHARE",
                    2 => " FOR SHARE",
                    3 => " FOR NO KEY UPDATE",
                    4 => " FOR UPDATE",
                    n => return bad(format!("unrecognized LockClauseStrength {n}")),
                };
                self.keyword(what, -std, std, 0);
                let name = self.rtable_name(rc.rti as usize)?;
                self.buf.push_str(" OF ");
                self.buf.push_str(&quote_identifier(&name));
                self.buf.push_str(match rc.wait_policy {
                    2 => " NOWAIT",
                    1 => " SKIP LOCKED",
                    _ => "",
                });
            }
        }
        Ok(())
    }

    /// `get_simple_values_rte`: the lists of a bare `VALUES`.
    fn simple_values(query: &'q Query, result_desc: Option<&[String]>) -> Option<&'q [Vec<Node>]> {
        let mut result = None;
        for rte in &query.rtable {
            match &rte.kind {
                RteKind::Values { values_lists, .. } if rte.in_from_cl => {
                    if result.is_some() {
                        return None;
                    }
                    result = Some((&values_lists[..], &rte.eref.colnames));
                }
                RteKind::Relation { .. } if !rte.in_from_cl => {}
                _ => return None,
            }
        }
        let (lists, names) = result?;
        if query.target_list.len() != names.len() {
            return None;
        }
        for (i, (tle, name)) in query.target_list.iter().zip(names).enumerate() {
            let column = result_desc.and_then(|d| d.get(i)).or(tle.resname.as_ref());
            if tle.resjunk || column != Some(name) {
                return None;
            }
        }
        Some(lists)
    }

    /// `get_basic_select_query`.
    fn get_basic_select_query(
        &mut self,
        query: &'q Query,
        result_desc: Option<&[String]>,
        col_names_visible: bool,
    ) -> R<()> {
        let std = PRETTYINDENT_STD;
        self.indent += std;
        self.buf.push(' ');
        if let Some(lists) = Self::simple_values(query, result_desc) {
            return self.get_values_def(lists);
        }
        self.buf
            .push_str(if query.is_return { "RETURN" } else { "SELECT" });
        if !query.distinct_clause.is_empty() {
            if query.has_distinct_on {
                self.buf.push_str(" DISTINCT ON (");
                self.sort_group_list(&query.distinct_clause, &query.target_list)?;
                self.buf.push(')');
            } else {
                self.buf.push_str(" DISTINCT");
            }
        }
        self.get_target_list(&query.target_list, result_desc, col_names_visible)?;
        self.get_from_clause(query)?;
        if let Some(quals) = query.jointree.as_ref().and_then(|j| j.quals.as_ref()) {
            self.keyword(" WHERE ", -std, std, 1);
            self.get_rule_expr(quals, false)?;
        }
        if !query.group_clause.is_empty() || !query.grouping_sets.is_empty() {
            self.keyword(" GROUP BY ", -std, std, 1);
            if query.group_distinct {
                self.buf.push_str("DISTINCT ");
            }
            let save = std::mem::replace(&mut self.in_group_by, true);
            if query.grouping_sets.is_empty() {
                self.sort_group_list(&query.group_clause, &query.target_list)?;
            } else {
                for (i, g) in query.grouping_sets.iter().enumerate() {
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.get_rule_groupingset(g, &query.target_list, true)?;
                }
            }
            self.in_group_by = save;
        }
        if let Some(having) = &query.having_qual {
            self.keyword(" HAVING ", -std, std, 0);
            self.get_rule_expr(having, false)?;
        }
        self.get_rule_windowclause(query)
    }

    /// `get_target_list`.
    fn get_target_list(
        &mut self,
        tlist: &'q [TargetEntry],
        result_desc: Option<&[String]>,
        col_names_visible: bool,
    ) -> R<()> {
        let mut last_was_multiline = false;
        for (i, tle) in tlist.iter().filter(|t| !t.resjunk).enumerate() {
            self.buf.push_str(if i > 0 { ", " } else { " " });
            // Into a buffer of its own, to see whether it needs a new line.
            let outer = std::mem::take(&mut self.buf);
            let attname = if let Node::Var(v) = &tle.expr {
                self.get_variable(v, 0, true)?
            } else {
                self.get_rule_expr(&tle.expr, true)?;
                (!col_names_visible).then(|| "?column?".to_string())
            };
            let colname = result_desc.and_then(|d| d.get(i)).or(tle.resname.as_ref());
            if let Some(name) = colname.filter(|c| attname.as_ref() != Some(c)) {
                self.buf.push_str(" AS ");
                self.buf.push_str(&quote_identifier(name));
            }
            let target = std::mem::replace(&mut self.buf, outer);
            if self.style.wrap >= 0 {
                let leading_nl = target.starts_with('\n');
                if leading_nl {
                    remove_spaces(&mut self.buf);
                } else if i > 0 && (self.overflows(&target) || last_was_multiline) {
                    self.keyword("", -PRETTYINDENT_STD, PRETTYINDENT_STD, PRETTYINDENT_VAR);
                }
                last_was_multiline = target[usize::from(leading_nl)..].contains('\n');
            }
            self.buf.push_str(&target);
        }
        Ok(())
    }

    /// Whether `item` would run past the wrap column on this line.
    fn overflows(&self, item: &str) -> bool {
        (current_line_len(&self.buf) + item.len()) as i64 > i64::from(self.style.wrap)
    }

    /// `get_setop_query`.
    fn get_setop_query(
        &mut self,
        n: &'q SetOpNode,
        query: &'q Query,
        result_desc: Option<&[String]>,
        col_names_visible: bool,
    ) -> R<()> {
        let rti = match n {
            SetOpNode::SetOp(s) => {
                return self.get_setop_stmt(s, query, result_desc, col_names_visible)
            }
            SetOpNode::RangeTblRef(r) => *r as usize,
        };
        let RteKind::Subquery { subquery, .. } = &rt_fetch(&query.rtable, rti)?.kind else {
            return bad("a set operation over no subquery");
        };
        let need_paren = !subquery.cte_list.is_empty()
            || !subquery.sort_clause.is_empty()
            || !subquery.row_marks.is_empty()
            || subquery.limit_offset.is_some()
            || subquery.limit_count.is_some()
            || subquery.set_operations.is_some();
        if need_paren {
            self.buf.push('(');
        }
        self.get_nested_query(subquery, result_desc, col_names_visible)?;
        if need_paren {
            self.buf.push(')');
        }
        Ok(())
    }

    /// `get_setop_query` of a `SetOperationStmt`.
    fn get_setop_stmt(
        &mut self,
        op: &'q SetOperationStmt,
        query: &'q Query,
        result_desc: Option<&[String]>,
        col_names_visible: bool,
    ) -> R<()> {
        let need_paren =
            matches!(&op.larg, SetOpNode::SetOp(l) if !(l.op == op.op && l.all == op.all));
        let subindent = if need_paren { PRETTYINDENT_STD } else { 0 };
        if need_paren {
            self.buf.push('(');
            self.keyword("", subindent, 0, 0);
        }
        self.get_setop_query(&op.larg, query, result_desc, col_names_visible)?;
        self.keyword(if need_paren { ") " } else { "" }, -subindent, 0, 0);
        self.buf.push_str(match op.op {
            1 => "UNION ",
            2 => "INTERSECT ",
            3 => "EXCEPT ",
            n => return bad(format!("unrecognized set op: {n}")),
        });
        if op.all {
            self.buf.push_str("ALL ");
        }
        let need_paren = matches!(op.rarg, SetOpNode::SetOp(_));
        let subindent = if need_paren { PRETTYINDENT_STD } else { 0 };
        if need_paren {
            self.buf.push('(');
        }
        self.keyword("", subindent, 0, 0);
        self.get_setop_query(&op.rarg, query, result_desc, false)?;
        self.indent -= subindent;
        if need_paren {
            self.keyword(")", 0, 0, 0);
        }
        Ok(())
    }

    /// `get_rule_sortgroupclause`: returns the expression.
    fn get_rule_sortgroupclause(
        &mut self,
        r: u32,
        tlist: &'q [TargetEntry],
        force_colno: bool,
    ) -> R<&'q Node> {
        let tle = sortgroupref_tle(r, tlist)?;
        match &tle.expr {
            _ if force_colno => self.buf.push_str(&tle.resno.to_string()),
            Node::Const(c) => self.get_const_expr(c, 1)?,
            Node::Var(_) => self.get_rule_expr(&tle.expr, true)?,
            e => {
                let need_paren = self.style.pretty
                    || matches!(e, Node::FuncExpr(_) | Node::Aggref(_) | Node::WindowFunc(_));
                if need_paren {
                    self.buf.push('(');
                }
                self.get_rule_expr(e, true)?;
                if need_paren {
                    self.buf.push(')');
                }
            }
        }
        Ok(&tle.expr)
    }

    fn sort_group_list(
        &mut self,
        clauses: &'q [SortGroupClause],
        tlist: &'q [TargetEntry],
    ) -> R<()> {
        for (i, c) in clauses.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.get_rule_sortgroupclause(c.tle_sort_group_ref, tlist, false)?;
        }
        Ok(())
    }

    /// `get_rule_groupingset`.
    fn get_rule_groupingset(
        &mut self,
        g: &'q GroupingSet,
        tlist: &'q [TargetEntry],
        omit_parens: bool,
    ) -> R<()> {
        let mut omit_child_parens = true;
        match g.kind {
            0 => {
                self.buf.push_str("()");
                return Ok(());
            }
            1 => {
                let parens = !omit_parens || g.content.len() != 1;
                if parens {
                    self.buf.push('(');
                }
                for (i, c) in g.content.iter().enumerate() {
                    let GroupingSetContent::Ref(r) = c else {
                        return bad("a simple grouping set of sets");
                    };
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.get_rule_sortgroupclause(*r as u32, tlist, false)?;
                }
                if parens {
                    self.buf.push(')');
                }
                return Ok(());
            }
            2 => self.buf.push_str("ROLLUP("),
            3 => self.buf.push_str("CUBE("),
            _ => {
                self.buf.push_str("GROUPING SETS (");
                omit_child_parens = false;
            }
        }
        for (i, c) in g.content.iter().enumerate() {
            let GroupingSetContent::Set(s) = c else {
                return bad("a grouping set of references");
            };
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.get_rule_groupingset(s, tlist, omit_child_parens)?;
        }
        self.buf.push(')');
        Ok(())
    }

    /// `get_rule_orderby`.
    fn get_rule_orderby(
        &mut self,
        order: &'q [SortGroupClause],
        tlist: &'q [TargetEntry],
        force_colno: bool,
    ) -> R<()> {
        for (i, s) in order.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            let e = self.get_rule_sortgroupclause(s.tle_sort_group_ref, tlist, force_colno)?;
            let t = expr_type(self.cat(), e);
            let tc = self.cat().typcache(t);
            if s.sortop == tc.lt_opr {
                if s.nulls_first {
                    self.buf.push_str(" NULLS FIRST");
                }
            } else if s.sortop == tc.gt_opr {
                self.buf.push_str(" DESC");
                if !s.nulls_first {
                    self.buf.push_str(" NULLS LAST");
                }
            } else {
                let op = self.generate_operator_name(s.sortop, t, t)?;
                self.buf.push_str(" USING ");
                self.buf.push_str(&op);
                self.buf.push_str(if s.nulls_first {
                    " NULLS FIRST"
                } else {
                    " NULLS LAST"
                });
            }
        }
        Ok(())
    }

    /// `get_rule_windowclause`.
    fn get_rule_windowclause(&mut self, query: &'q Query) -> R<()> {
        let mut first = true;
        for wc in &query.window_clause {
            let Some(name) = &wc.name else { continue };
            if first {
                self.keyword(" WINDOW ", -PRETTYINDENT_STD, PRETTYINDENT_STD, 1);
            } else {
                self.buf.push_str(", ");
            }
            first = false;
            self.buf.push_str(&quote_identifier(name));
            self.buf.push_str(" AS ");
            self.get_rule_windowspec(wc, &query.target_list)?;
        }
        Ok(())
    }

    /// `get_rule_windowspec`.
    fn get_rule_windowspec(&mut self, wc: &'q WindowClause, tlist: &'q [TargetEntry]) -> R<()> {
        let mut needspace = false;
        self.buf.push('(');
        if let Some(r) = &wc.refname {
            self.buf.push_str(&quote_identifier(r));
            needspace = true;
        } else if !wc.partition_clause.is_empty() {
            self.buf.push_str("PARTITION BY ");
            self.sort_group_list(&wc.partition_clause, tlist)?;
            needspace = true;
        }
        if !wc.order_clause.is_empty() && !wc.copied_order {
            if needspace {
                self.buf.push(' ');
            }
            self.buf.push_str("ORDER BY ");
            self.get_rule_orderby(&wc.order_clause, tlist, false)?;
            needspace = true;
        }
        // The `FRAMEOPTION_*` bits.
        let has = |bit: i32| wc.frame_options & bit != 0;
        if has(0x1) {
            if needspace {
                self.buf.push(' ');
            }
            self.buf.push_str(if has(0x2) {
                "RANGE "
            } else if has(0x4) {
                "ROWS "
            } else {
                "GROUPS "
            });
            if has(0x10) {
                self.buf.push_str("BETWEEN ");
            }
            if has(0x20) {
                self.buf.push_str("UNBOUNDED PRECEDING ");
            } else if has(0x200) {
                self.buf.push_str("CURRENT ROW ");
            } else if has(0x800 | 0x2000) {
                self.frame_offset(wc.start_offset.as_ref(), has(0x800))?;
            }
            if has(0x10) {
                self.buf.push_str("AND ");
                if has(0x100) {
                    self.buf.push_str("UNBOUNDED FOLLOWING ");
                } else if has(0x400) {
                    self.buf.push_str("CURRENT ROW ");
                } else if has(0x1000 | 0x4000) {
                    self.frame_offset(wc.end_offset.as_ref(), has(0x1000))?;
                }
            }
            if has(0x8000) {
                self.buf.push_str("EXCLUDE CURRENT ROW ");
            } else if has(0x10000) {
                self.buf.push_str("EXCLUDE GROUP ");
            } else if has(0x20000) {
                self.buf.push_str("EXCLUDE TIES ");
            }
            self.buf.pop();
        }
        self.buf.push(')');
        Ok(())
    }

    fn frame_offset(&mut self, offset: Option<&'q Node>, preceding: bool) -> R<()> {
        if let Some(e) = offset {
            self.get_rule_expr(e, false)?;
        }
        self.buf.push_str(if preceding {
            " PRECEDING "
        } else {
            " FOLLOWING "
        });
        Ok(())
    }

    // ---- FROM ----

    /// `get_rtable_name`, of an entry that has one.
    fn rtable_name(&self, rti: usize) -> R<String> {
        let ns = self.namespace(0)?;
        match rti.checked_sub(1).and_then(|i| ns.rtable_names.get(i)) {
            Some(Some(n)) => Ok(n.clone()),
            _ => bad(format!("range table entry {rti} has no name")),
        }
    }

    /// `get_from_clause`.
    fn get_from_clause(&mut self, query: &'q Query) -> R<()> {
        let Some(jointree) = &query.jointree else {
            return Ok(());
        };
        let std = PRETTYINDENT_STD;
        let mut first = true;
        for n in &jointree.fromlist {
            if let JoinTreeNode::RangeTblRef(r) = n {
                if !rt_fetch(&query.rtable, *r as usize)?.in_from_cl {
                    continue;
                }
            }
            if first {
                self.keyword(" FROM ", -std, std, 2);
                first = false;
                self.get_from_clause_item(n, query)?;
                continue;
            }
            self.buf.push_str(", ");
            let outer = std::mem::take(&mut self.buf);
            self.get_from_clause_item(n, query)?;
            let item = std::mem::replace(&mut self.buf, outer);
            if self.style.wrap >= 0 {
                if item.starts_with('\n') {
                    remove_spaces(&mut self.buf);
                } else if self.overflows(&item) {
                    self.keyword("", -std, std, PRETTYINDENT_VAR);
                }
            }
            self.buf.push_str(&item);
        }
        Ok(())
    }

    /// `get_from_clause_item`.
    fn get_from_clause_item(&mut self, n: &'q JoinTreeNode, query: &'q Query) -> R<()> {
        let ns = self.namespace(0)?;
        let j = match n {
            JoinTreeNode::RangeTblRef(r) => return self.get_from_rte(*r as usize, query, &ns),
            JoinTreeNode::JoinExpr(j) => j,
        };
        let colinfo = &ns.rtable_columns[j.rtindex as usize - 1];
        let pretty = self.style.pretty;
        let need_paren_on_right =
            pretty && matches!(&j.rarg, JoinTreeNode::JoinExpr(r) if r.alias.is_none());
        let parens = !pretty || j.alias.is_some();
        if parens {
            self.buf.push('(');
        }
        self.get_from_clause_item(&j.larg, query)?;
        let word = match j.jointype {
            0 if j.quals.is_some() => " JOIN ",
            0 => " CROSS JOIN ",
            1 => " LEFT JOIN ",
            2 => " FULL JOIN ",
            3 => " RIGHT JOIN ",
            t => return bad(format!("unrecognized join type: {t}")),
        };
        let std = PRETTYINDENT_STD;
        self.keyword(word, -std, std, PRETTYINDENT_JOIN);
        if need_paren_on_right {
            self.buf.push('(');
        }
        self.get_from_clause_item(&j.rarg, query)?;
        if need_paren_on_right {
            self.buf.push(')');
        }
        if !j.using_clause.is_empty() {
            self.buf.push_str(" USING (");
            self.names(&colinfo.using_names);
            self.buf.push(')');
            if let Some(a) = &j.join_using_alias {
                self.buf.push_str(" AS ");
                self.buf.push_str(&quote_identifier(&a.aliasname));
            }
        } else if let Some(quals) = &j.quals {
            self.buf.push_str(" ON ");
            self.open();
            self.get_rule_expr(quals, false)?;
            self.close();
        } else if j.jointype != 0 {
            self.buf.push_str(" ON TRUE");
        }
        if parens {
            self.buf.push(')');
        }
        if j.alias.is_some() {
            let name = self.rtable_name(j.rtindex as usize)?;
            self.buf.push(' ');
            self.buf.push_str(&quote_identifier(&name));
            self.get_column_alias_list(colinfo);
        }
        Ok(())
    }

    /// `get_from_clause_item` of a `RangeTblRef`.
    fn get_from_rte(&mut self, rti: usize, query: &'q Query, ns: &Namespace<'q>) -> R<()> {
        let rte = rt_fetch(&query.rtable, rti)?;
        let colinfo = &ns.rtable_columns[rti - 1];
        // The single function whose column definitions follow the alias.
        let mut coldefs = None;
        if rte.lateral {
            self.buf.push_str("LATERAL ");
        }
        match &rte.kind {
            RteKind::Relation { relid, .. } => {
                if !rte.inh {
                    self.buf.push_str("ONLY ");
                }
                let name = self.generate_relation_name(*relid)?;
                self.buf.push_str(&name);
            }
            RteKind::Subquery { subquery, .. } => {
                self.buf.push('(');
                self.get_nested_query(subquery, None, true)?;
                self.buf.push(')');
            }
            RteKind::Function {
                functions,
                funcordinality,
            } => {
                match functions.as_slice() {
                    [f] if f.funccolnames.is_empty() || !funcordinality => {
                        self.get_rule_expr_funccall(&f.funcexpr)?;
                        coldefs = (!f.funccolnames.is_empty()).then_some(f);
                    }
                    _ => self.get_rows_from(functions)?,
                }
                if *funcordinality {
                    self.buf.push_str(" WITH ORDINALITY");
                }
            }
            RteKind::Values { values_lists, .. } => {
                self.buf.push('(');
                self.get_values_def(values_lists)?;
                self.buf.push(')');
            }
            RteKind::Cte { ctename, .. } => self.buf.push_str(&quote_identifier(ctename)),
            RteKind::Join { .. } | RteKind::Result => {
                return bad("a range table entry of this kind in FROM")
            }
        }
        self.get_rte_alias(rte, rti, colinfo)?;
        match coldefs {
            Some(f) => {
                let names: Vec<String> = colinfo.colnames.iter().flatten().cloned().collect();
                self.get_from_clause_coldeflist(f, &names)
            }
            None => {
                self.get_column_alias_list(colinfo);
                Ok(())
            }
        }
    }

    /// `ROWS FROM (...)`, or the multi-argument `UNNEST(...)` it stands for.
    fn get_rows_from(&mut self, functions: &'q [RangeTblFunction]) -> R<()> {
        let unnest_args = |f: &'q RangeTblFunction| match &f.funcexpr {
            Node::FuncExpr(e)
                if f.funccolnames.is_empty()
                    && self.a.cat.proc_row(e.funcid).is_some_and(|p| {
                        p.name == "unnest"
                            && p.nsp == PG_CATALOG_NAMESPACE
                            && p.argtypes == [ANYARRAYOID]
                    }) =>
            {
                Some(&e.args)
            }
            _ => None,
        };
        let all: Option<Vec<&'q Vec<Node>>> = functions.iter().map(unnest_args).collect();
        if let Some(lists) = all {
            self.buf.push_str("UNNEST(");
            for (i, arg) in lists.into_iter().flatten().enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                self.get_rule_expr(arg, true)?;
            }
            self.buf.push(')');
            return Ok(());
        }
        self.buf.push_str("ROWS FROM(");
        for (i, f) in functions.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.get_rule_expr_funccall(&f.funcexpr)?;
            if !f.funccolnames.is_empty() {
                self.buf.push_str(" AS ");
                self.get_from_clause_coldeflist(f, &f.funccolnames)?;
            }
        }
        self.buf.push(')');
        Ok(())
    }

    /// `get_rte_alias`.
    fn get_rte_alias(&mut self, rte: &RangeTblEntry, rti: usize, c: &Columns) -> R<()> {
        let refname = self.rtable_name(rti)?;
        let print = rte.alias.is_some()
            || c.printaliases
            || match &rte.kind {
                RteKind::Relation { relid, .. } => refname != self.relation_name(*relid)?,
                RteKind::Function { .. } | RteKind::Subquery { .. } | RteKind::Values { .. } => {
                    true
                }
                RteKind::Cte { ctename, .. } => refname != *ctename,
                RteKind::Join { .. } | RteKind::Result => false,
            };
        if print {
            self.buf.push(' ');
            self.buf.push_str(&quote_identifier(&refname));
        }
        Ok(())
    }

    /// `get_column_alias_list`.
    fn get_column_alias_list(&mut self, c: &Columns) {
        let names: Vec<String> = c.new_colnames.iter().flatten().cloned().collect();
        if c.printaliases && !names.is_empty() {
            self.buf.push('(');
            self.names(&names);
            self.buf.push(')');
        }
    }

    /// `get_from_clause_coldeflist`.
    fn get_from_clause_coldeflist(&mut self, f: &RangeTblFunction, names: &[String]) -> R<()> {
        self.buf.push('(');
        for (i, t) in f.funccoltypes.iter().enumerate() {
            let Some(name) = names.get(i) else {
                return bad("a column definition without a name");
            };
            if i > 0 {
                self.buf.push_str(", ");
            }
            let typmod = f.funccoltypmods.get(i).copied().unwrap_or(-1);
            let shown = self.format_type(*t, typmod)?;
            self.buf.push_str(&quote_identifier(name));
            self.buf.push(' ');
            self.buf.push_str(&shown);
            let coll = f.funccolcollations.get(i).copied().unwrap_or(0);
            if coll != 0 && coll != self.cat().get_typcollation(*t) {
                let coll = self.generate_collation_name(coll)?;
                self.buf.push_str(" COLLATE ");
                self.buf.push_str(&coll);
            }
        }
        self.buf.push(')');
        Ok(())
    }

    // ---- Variables ----

    /// `get_rte_attribute_name`.
    fn rte_attribute_name(&self, rte: &RangeTblEntry, attnum: i32) -> R<String> {
        let at = usize::try_from(attnum - 1).ok();
        if let Some(n) = at.and_then(|i| rte.alias.as_ref()?.colnames.get(i)) {
            return Ok(n.clone());
        }
        if let RteKind::Relation { relid, .. } = &rte.kind {
            let found = self
                .cat()
                .data
                .attributes
                .iter()
                .find(|a| a.relid == *relid && a.num == attnum);
            if let Some(a) = found {
                return Ok(a.name.clone());
            }
            // The system columns, the same for every relation.
            return match attnum {
                -1 => Ok("ctid".into()),
                -2 => Ok("xmin".into()),
                -3 => Ok("cmin".into()),
                -4 => Ok("xmax".into()),
                -5 => Ok("cmax".into()),
                -6 => Ok("tableoid".into()),
                _ => bad(format!("invalid attnum {attnum}")),
            };
        }
        match at.and_then(|i| rte.eref.colnames.get(i)) {
            Some(n) => Ok(n.clone()),
            None => bad(format!("invalid attnum {attnum}")),
        }
    }

    /// The entry and column a `Var` names: its syntactic referent, when it
    /// has one.
    fn referent(v: &Var) -> (usize, i32) {
        if v.varnosyn > 0 {
            (v.varnosyn as usize, v.varattnosyn)
        } else {
            (usize::try_from(v.varno).unwrap_or(0), v.varattno)
        }
    }

    /// `get_variable`: returns the column name printed, `None` for a whole
    /// row.
    fn get_variable(&mut self, v: &Var, levelsup: usize, istoplevel: bool) -> R<Option<String>> {
        let net = v.varlevelsup as usize + levelsup;
        let ns = self.namespace(net)?;
        let (varno, attnum) = Self::referent(v);
        let rte = rt_fetch(ns.rtable, varno)?;
        let refname = &ns.rtable_names[varno - 1];
        // An unnamed join's column is the input column it stands for, when
        // it is simply one.
        if let (RteKind::Join { joinaliasvars, .. }, None) = (&rte.kind, &rte.alias) {
            let aliasvar = usize::try_from(attnum - 1)
                .ok()
                .and_then(|i| joinaliasvars.get(i));
            if let Some(Node::Var(inner)) = aliasvar {
                return self.get_variable(inner, net, istoplevel);
            }
        }
        let attname = match attnum {
            0 => None,
            n if n > 0 => match ns.rtable_columns[varno - 1].colnames.get(n as usize - 1) {
                Some(name) => Some(
                    name.clone()
                        .unwrap_or_else(|| "?dropped?column?".to_string()),
                ),
                None => {
                    return bad(format!(
                        "invalid attnum {n} for relation \"{}\"",
                        rte.eref.aliasname
                    ))
                }
            },
            n => Some(self.rte_attribute_name(rte, n)?),
        };
        if let Some(r) = refname {
            if self.varprefix || attname.is_none() {
                self.buf.push_str(&quote_identifier(r));
                self.buf.push('.');
            }
        }
        match &attname {
            Some(n) => self.buf.push_str(&quote_identifier(n)),
            None => {
                self.buf.push('*');
                if istoplevel {
                    self.push_cast(v.vartype, v.vartypmod)?;
                }
            }
        }
        Ok(attname)
    }

    /// `get_name_for_var_field`: the name of a composite value's field.
    fn get_name_for_var_field(&mut self, n: &'q Node, fieldno: i32, levelsup: usize) -> R<String> {
        let at = usize::try_from(fieldno - 1)
            .or_else(|_| bad(format!("bogus field number {fieldno}")))?;
        if let Node::RowExpr(r) = n {
            if let Some(name) = r.colnames.get(at) {
                return Ok(name.clone());
            }
        }
        let v = match n {
            Node::Var(v) if v.vartype == RECORDOID => v,
            other => return self.field_of(other, at),
        };
        let net = v.varlevelsup as usize + levelsup;
        let ns = self.namespace(net)?;
        let (varno, attnum) = Self::referent(v);
        let rtable: &'q [RangeTblEntry] = ns.rtable;
        let rte = rt_fetch(rtable, varno)?;
        if attnum == 0 {
            return self.rte_attribute_name(rte, fieldno);
        }
        match &rte.kind {
            RteKind::Subquery { subquery, .. } => {
                self.field_of_query_output(subquery, &subquery.target_list, attnum, net, fieldno)
            }
            RteKind::Join { joinaliasvars, .. } => {
                let aliasvar = usize::try_from(attnum - 1)
                    .ok()
                    .and_then(|i| joinaliasvars.get(i));
                match aliasvar {
                    Some(e @ Node::Var(_)) => self.get_name_for_var_field(e, fieldno, net),
                    Some(e) => self.field_of(e, at),
                    None => bad(format!("a join does not have attribute {attnum}")),
                }
            }
            RteKind::Cte {
                ctename,
                ctelevelsup,
                ..
            } => {
                let up = *ctelevelsup as usize + net;
                let ctes: &'q [CommonTableExpr] = self.namespace(up)?.ctes;
                let Some(cte) = ctes.iter().find(|c| c.ctename == *ctename) else {
                    return bad(format!("no CTE \"{ctename}\""));
                };
                let q: &'q Query = &cte.ctequery;
                // `GetCTETargetList`.
                let tlist = if q.command_type == CMD_SELECT {
                    &q.target_list
                } else {
                    &q.returning_list
                };
                self.field_of_query_output(q, tlist, attnum, up, fieldno)
            }
            _ => self.field_of(n, at),
        }
    }

    /// The field's name, from what the expression itself returns.
    fn field_of(&self, e: &Node, at: usize) -> R<String> {
        match self.a.get_expr_result_tupdesc(e)?.get(at) {
            Some(c) => Ok(c.name.clone()),
            None => bad(format!("a record without field {}", at + 1)),
        }
    }

    /// The field's name, in the output column `attnum` of `q`, a query of
    /// the namespace `up` levels out: a `Var` is followed in a namespace
    /// made for `q`, to keep its `varlevelsup` in step.
    fn field_of_query_output(
        &mut self,
        q: &'q Query,
        tlist: &'q [TargetEntry],
        attnum: i32,
        up: usize,
        fieldno: i32,
    ) -> R<String> {
        let e = &output_tle(tlist, attnum)?.expr;
        if !matches!(e, Node::Var(_)) {
            return self.field_of(e, (fieldno - 1) as usize);
        }
        let mut inner = self.namespaces[..self.namespaces.len() - up].to_vec();
        inner.push(Rc::new(self.set_deparse_for_query(q, &inner)?));
        let saved = std::mem::replace(&mut self.namespaces, inner);
        let name = self.get_name_for_var_field(e, fieldno, 0);
        self.namespaces = saved;
        name
    }

    // ---- Expressions ----

    /// `get_simple_binary_op_name`: a binary operator's name, when it is
    /// one character.
    fn simple_binary_op(&self, o: &OpExpr) -> R<Option<char>> {
        let [l, r] = o.args.as_slice() else {
            return Ok(None);
        };
        let (l, r) = (expr_type(self.cat(), l), expr_type(self.cat(), r));
        let name = self.generate_operator_name(o.opno, l, r)?;
        let mut chars = name.chars();
        Ok(match (chars.next(), chars.next()) {
            (Some(c), None) => Some(c),
            _ => None,
        })
    }

    /// `isSimpleNode`, under `PRETTYFLAG_PAREN` (its only caller here asks
    /// nothing without it).
    fn is_simple_node(&self, n: &Node, parent: &Node) -> R<bool> {
        Ok(match n {
            Node::Var(_)
            | Node::Const(_)
            | Node::Param(_)
            | Node::SetToDefault(_)
            | Node::SubscriptingRef(_)
            | Node::ArrayExpr(_)
            | Node::RowExpr(_)
            | Node::CoalesceExpr(_)
            | Node::MinMaxExpr(_)
            | Node::SqlValueFunction(_)
            | Node::Aggref(_)
            | Node::GroupingFunc(_)
            | Node::WindowFunc(_)
            | Node::FuncExpr(_)
            | Node::CaseExpr(_) => true,
            Node::FieldSelect(_) => !matches!(parent, Node::FieldSelect(_)),
            Node::CoerceToDomain(c) => self.is_simple_node(&c.arg, n)?,
            Node::RelabelType(c) => self.is_simple_node(&c.arg, n)?,
            Node::CoerceViaIO(c) => self.is_simple_node(&c.arg, n)?,
            Node::ArrayCoerceExpr(c) => self.is_simple_node(&c.arg, n)?,
            Node::ConvertRowtypeExpr(c) => self.is_simple_node(&c.arg, n)?,
            Node::OpExpr(o) if o.kind == OpKind::NullIf => true,
            Node::OpExpr(o) => match parent {
                Node::OpExpr(p) if o.kind == OpKind::Op && p.kind == OpKind::Op => {
                    // `Some(true)` for `* / %`, `Some(false)` for `+ -`.
                    let priority = |op: Option<char>| match op {
                        Some('+' | '-') => Some(false),
                        Some('*' | '/' | '%') => Some(true),
                        _ => None,
                    };
                    let Some(own) = priority(self.simple_binary_op(o)?) else {
                        return Ok(false);
                    };
                    match priority(self.simple_binary_op(p)?) {
                        None => false,
                        Some(above) if own != above => own,
                        // (a - b) - c needs none; a - (b - c) does.
                        Some(_) => p.args.first().is_some_and(|f| std::ptr::eq(f, n)),
                    }
                }
                _ => matches!(parent, Node::BoolExpr(_)) || parent_separates(parent),
            },
            Node::SubLink(_) | Node::NullTest(_) | Node::BooleanTest(_) => {
                matches!(parent, Node::BoolExpr(_)) || parent_separates(parent)
            }
            Node::BoolExpr(b) => match parent {
                Node::BoolExpr(p) => match b.boolop {
                    BoolOp::Not | BoolOp::And => matches!(p.boolop, BoolOp::And | BoolOp::Or),
                    BoolOp::Or => p.boolop == BoolOp::Or,
                },
                _ => parent_separates(parent),
            },
            _ => false,
        })
    }

    /// `get_rule_expr_paren`.
    fn get_rule_expr_paren(&mut self, n: &'q Node, showimplicit: bool, parent: &Node) -> R<()> {
        let need_paren = self.style.pretty && !self.is_simple_node(n, parent)?;
        if need_paren {
            self.buf.push('(');
        }
        self.get_rule_expr(n, showimplicit)?;
        if need_paren {
            self.buf.push(')');
        }
        Ok(())
    }

    /// `get_rule_expr` of a `List`.
    fn get_rule_list(&mut self, list: &'q [Node], showimplicit: bool) -> R<()> {
        for (i, n) in list.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.get_rule_expr(n, showimplicit)?;
        }
        Ok(())
    }

    /// `get_rule_expr_toplevel`.
    fn get_rule_expr_toplevel(&mut self, n: &'q Node, showimplicit: bool) -> R<()> {
        match n {
            Node::Var(v) => self.get_variable(v, 0, true).map(|_| ()),
            _ => self.get_rule_expr(n, showimplicit),
        }
    }

    /// `get_rule_list_toplevel`.
    fn get_rule_list_toplevel(&mut self, list: &'q [Node], showimplicit: bool) -> R<()> {
        for (i, n) in list.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            self.get_rule_expr_toplevel(n, showimplicit)?;
        }
        Ok(())
    }

    /// `get_rule_expr_funccall`.
    fn get_rule_expr_funccall(&mut self, n: &'q Node) -> R<()> {
        if looks_like_function(self.cat(), n) {
            return self.get_rule_expr(n, true);
        }
        self.buf.push_str("CAST(");
        self.get_rule_expr(n, false)?;
        let t = self.format_type(expr_type(self.cat(), n), expr_typmod(self.cat(), n))?;
        self.buf.push_str(" AS ");
        self.buf.push_str(&t);
        self.buf.push(')');
        Ok(())
    }

    /// `::type`.
    fn push_cast(&mut self, t: Oid, typmod: i32) -> R<()> {
        let t = self.format_type(t, typmod)?;
        self.buf.push_str("::");
        self.buf.push_str(&t);
        Ok(())
    }

    /// A coercion node: its argument alone where an implicit one is not
    /// to be shown, `get_coercion_expr` otherwise.
    fn get_coercion(
        &mut self,
        arg: &'q Node,
        form: CoercionForm,
        showimplicit: bool,
        result: (Oid, i32),
        node: &Node,
    ) -> R<()> {
        if form == CoercionForm::ImplicitCast && !showimplicit {
            return self.get_rule_expr_paren(arg, false, node);
        }
        self.get_coercion_expr(arg, result, node)
    }

    /// `get_coercion_expr`.
    fn get_coercion_expr(
        &mut self,
        arg: &'q Node,
        (resulttype, resulttypmod): (Oid, i32),
        parent: &Node,
    ) -> R<()> {
        match arg {
            Node::Const(c) if c.consttype == resulttype && c.consttypmod == -1 => {
                self.get_const_expr(c, -1)?;
            }
            _ => {
                self.open();
                self.get_rule_expr_paren(arg, false, parent)?;
                self.close();
            }
        }
        self.push_cast(resulttype, resulttypmod)
    }

    /// `get_rule_expr`.
    fn get_rule_expr(&mut self, node: &'q Node, showimplicit: bool) -> R<()> {
        match node {
            Node::Var(v) => {
                self.get_variable(v, 0, false)?;
            }
            Node::Const(c) => self.get_const_expr(c, 0)?,
            Node::Param(_) => return unsupported("printing a parameter"),
            Node::Aggref(g) => self.get_agg_expr(g)?,
            Node::GroupingFunc(g) => {
                self.buf.push_str("GROUPING(");
                self.get_rule_list(&g.args, true)?;
                self.buf.push(')');
            }
            Node::WindowFunc(w) => self.get_windowfunc_expr(w)?,
            Node::SubscriptingRef(s) => {
                if s.refassgnexpr.is_some() {
                    return unsupported("printing a subscripted assignment");
                }
                let need_parens = !matches!(s.refexpr, Node::Var(_) | Node::FieldSelect(_));
                if need_parens {
                    self.buf.push('(');
                }
                self.get_rule_expr(&s.refexpr, showimplicit)?;
                if need_parens {
                    self.buf.push(')');
                }
                // `printSubscripts`.
                for (i, upper) in s.refupperindexpr.iter().enumerate() {
                    self.buf.push('[');
                    if let Some(lower) = s.reflowerindexpr.as_ref().and_then(|l| l.get(i)) {
                        if let Some(e) = lower {
                            self.get_rule_expr(e, false)?;
                        }
                        self.buf.push(':');
                    }
                    if let Some(e) = upper {
                        self.get_rule_expr(e, false)?;
                    }
                    self.buf.push(']');
                }
            }
            Node::FuncExpr(f) => self.get_func_expr(node, f, showimplicit)?,
            Node::NamedArgExpr(n) => {
                self.buf.push_str(&quote_identifier(&n.name));
                self.buf.push_str(" => ");
                self.get_rule_expr(&n.arg, showimplicit)?;
            }
            Node::OpExpr(o) => match (o.kind, o.args.as_slice()) {
                (OpKind::Op, _) => self.get_oper_expr(node, o)?,
                (OpKind::Distinct, [l, r]) => {
                    self.open();
                    self.get_rule_expr_paren(l, true, node)?;
                    self.buf.push_str(" IS DISTINCT FROM ");
                    self.get_rule_expr_paren(r, true, node)?;
                    self.close();
                }
                (OpKind::Distinct, _) => return bad("IS DISTINCT FROM without two arguments"),
                (OpKind::NullIf, args) => {
                    self.buf.push_str("NULLIF(");
                    self.get_rule_list(args, true)?;
                    self.buf.push(')');
                }
            },
            Node::ScalarArrayOpExpr(s) => {
                let [l, r] = s.args.as_slice() else {
                    return bad("ANY or ALL without two arguments");
                };
                let cat = self.cat();
                self.open();
                self.get_rule_expr_paren(l, true, node)?;
                let elem = cat.base_element_type(expr_type(cat, r));
                let op = self.generate_operator_name(s.opno, expr_type(cat, l), elem)?;
                let which = if s.use_or { "ANY" } else { "ALL" };
                self.buf.push_str(&format!(" {op} {which} ("));
                self.get_rule_expr_paren(r, true, node)?;
                // A bare scalar sub-SELECT would read as an ANY sublink.
                if matches!(r, Node::SubLink(l) if l.sub_link_type == SubLinkType::Expr) {
                    self.push_cast(expr_type(cat, r), expr_typmod(cat, r))?;
                }
                self.buf.push(')');
                self.close();
            }
            Node::BoolExpr(b) => {
                let Some((first, rest)) = b.args.split_first() else {
                    return bad("a boolean expression without arguments");
                };
                self.open();
                if b.boolop == BoolOp::Not {
                    self.buf.push_str("NOT ");
                }
                self.get_rule_expr_paren(first, false, node)?;
                for arg in rest {
                    self.buf.push_str(match b.boolop {
                        BoolOp::And => " AND ",
                        BoolOp::Or => " OR ",
                        BoolOp::Not => return bad("NOT of two arguments"),
                    });
                    self.get_rule_expr_paren(arg, false, node)?;
                }
                self.close();
            }
            Node::SubLink(s) => self.get_sublink_expr(node, s)?,
            Node::FieldSelect(f) => {
                let need_parens = !matches!(f.arg, Node::SubscriptingRef(_) | Node::FieldSelect(_));
                if need_parens {
                    self.buf.push('(');
                }
                self.get_rule_expr(&f.arg, true)?;
                if need_parens {
                    self.buf.push(')');
                }
                let name = self.get_name_for_var_field(&f.arg, f.fieldnum, 0)?;
                self.buf.push('.');
                self.buf.push_str(&quote_identifier(&name));
            }
            Node::RelabelType(c) => {
                let result = (c.resulttype, c.resulttypmod);
                self.get_coercion(&c.arg, c.relabelformat, showimplicit, result, node)?;
            }
            Node::CoerceViaIO(c) => {
                let result = (c.resulttype, -1);
                self.get_coercion(&c.arg, c.coerceformat, showimplicit, result, node)?;
            }
            Node::ArrayCoerceExpr(c) => {
                let result = (c.resulttype, c.resulttypmod);
                self.get_coercion(&c.arg, c.coerceformat, showimplicit, result, node)?;
            }
            Node::ConvertRowtypeExpr(c) => {
                let result = (c.resulttype, -1);
                self.get_coercion(&c.arg, c.convertformat, showimplicit, result, node)?;
            }
            Node::CollateExpr(c) => {
                self.open();
                self.get_rule_expr_paren(&c.arg, showimplicit, node)?;
                let name = self.generate_collation_name(c.coll_oid)?;
                self.buf.push_str(" COLLATE ");
                self.buf.push_str(&name);
                self.close();
            }
            Node::CaseExpr(c) => self.get_case_expr(c)?,
            Node::CaseTestExpr(_) => self.buf.push_str("CASE_TEST_EXPR"),
            Node::ArrayExpr(e) => {
                self.buf.push_str("ARRAY[");
                self.get_rule_list(&e.elements, true)?;
                self.buf.push(']');
                if e.elements.is_empty() {
                    self.push_cast(e.array_typeid, -1)?;
                }
            }
            Node::RowExpr(r) => {
                // A named type's columns, for one dropped or added since.
                let desc = if r.row_typeid == RECORDOID {
                    Vec::new()
                } else {
                    let cat = self.cat();
                    self.a
                        .relation_tupdesc(cat.type_or_domain_type_relid(r.row_typeid))
                };
                self.buf.push_str("ROW(");
                let mut sep = "";
                for (i, e) in r.args.iter().enumerate() {
                    if !desc.get(i).is_some_and(|c| c.dropped) {
                        self.buf.push_str(sep);
                        self.get_rule_expr_toplevel(e, true)?;
                        sep = ", ";
                    }
                }
                for _ in desc.iter().skip(r.args.len()).filter(|c| !c.dropped) {
                    self.buf.push_str(sep);
                    self.buf.push_str("NULL");
                    sep = ", ";
                }
                self.buf.push(')');
                if r.row_format == CoercionForm::ExplicitCast {
                    self.push_cast(r.row_typeid, -1)?;
                }
            }
            Node::RowCompareExpr(r) => {
                self.buf.push_str("(ROW(");
                self.get_rule_list_toplevel(&r.largs, true)?;
                let op = self.row_compare_operator(r)?;
                self.buf.push_str(&format!(") {op} ROW("));
                self.get_rule_list_toplevel(&r.rargs, true)?;
                self.buf.push_str("))");
            }
            Node::CoalesceExpr(c) => {
                self.buf.push_str("COALESCE(");
                self.get_rule_list(&c.args, true)?;
                self.buf.push(')');
            }
            Node::MinMaxExpr(m) => {
                self.buf
                    .push_str(if m.op == 0 { "GREATEST(" } else { "LEAST(" });
                self.get_rule_list(&m.args, true)?;
                self.buf.push(')');
            }
            Node::SqlValueFunction(s) => {
                let name = match s.op {
                    SvfOp::CurrentDate => "CURRENT_DATE",
                    SvfOp::CurrentTime | SvfOp::CurrentTimeN => "CURRENT_TIME",
                    SvfOp::CurrentTimestamp | SvfOp::CurrentTimestampN => "CURRENT_TIMESTAMP",
                    SvfOp::Localtime | SvfOp::LocaltimeN => "LOCALTIME",
                    SvfOp::Localtimestamp | SvfOp::LocaltimestampN => "LOCALTIMESTAMP",
                    SvfOp::CurrentRole => "CURRENT_ROLE",
                    SvfOp::CurrentUser => "CURRENT_USER",
                    SvfOp::User => "USER",
                    SvfOp::SessionUser => "SESSION_USER",
                    SvfOp::CurrentCatalog => "CURRENT_CATALOG",
                    SvfOp::CurrentSchema => "CURRENT_SCHEMA",
                };
                self.buf.push_str(name);
                if matches!(
                    s.op,
                    SvfOp::CurrentTimeN
                        | SvfOp::CurrentTimestampN
                        | SvfOp::LocaltimeN
                        | SvfOp::LocaltimestampN
                ) {
                    self.buf.push_str(&format!("({})", s.typmod));
                }
            }
            Node::NullTest(t) => {
                let cat = self.cat();
                self.open();
                self.get_rule_expr_paren(&t.arg, true, node)?;
                // A scalar test of a row is spelled so as to stay one.
                let scalar = t.argisrow || !cat.type_is_rowtype(expr_type(cat, &t.arg));
                self.buf.push_str(match (scalar, t.nulltesttype) {
                    (true, 0) => " IS NULL",
                    (true, _) => " IS NOT NULL",
                    (false, 0) => " IS NOT DISTINCT FROM NULL",
                    (false, _) => " IS DISTINCT FROM NULL",
                });
                self.close();
            }
            Node::BooleanTest(t) => {
                self.open();
                self.get_rule_expr_paren(&t.arg, false, node)?;
                self.buf.push_str(match t.booltesttype {
                    0 => " IS TRUE",
                    1 => " IS NOT TRUE",
                    2 => " IS FALSE",
                    3 => " IS NOT FALSE",
                    4 => " IS UNKNOWN",
                    5 => " IS NOT UNKNOWN",
                    n => return bad(format!("unrecognized booltesttype: {n}")),
                });
                self.close();
            }
            Node::CoerceToDomain(c) => {
                if c.coercionformat == CoercionForm::ImplicitCast && !showimplicit {
                    // Without get_rule_expr_paren, unlike the others.
                    self.get_rule_expr(&c.arg, false)?;
                } else {
                    self.get_coercion_expr(&c.arg, (c.resulttype, c.resulttypmod), node)?;
                }
            }
            Node::SetToDefault(_) => self.buf.push_str("DEFAULT"),
            Node::TargetEntry(_) => return bad("a target entry in an expression"),
        }
        Ok(())
    }

    /// `get_rule_expr` of a `CaseExpr`.
    fn get_case_expr(&mut self, c: &'q CaseExpr) -> R<()> {
        self.keyword("CASE", 0, PRETTYINDENT_VAR, 0);
        if let Some(arg) = &c.arg {
            self.buf.push(' ');
            self.get_rule_expr(arg, true)?;
        }
        for when in &c.args {
            // `CASE x WHEN y` is held as `CaseTestExpr = y`.
            let w = match &when.expr {
                Node::OpExpr(o) if c.arg.is_some() && o.kind == OpKind::Op => {
                    match o.args.as_slice() {
                        [l, r] if matches!(strip_implicit_coercions(l), Node::CaseTestExpr(_)) => r,
                        _ => &when.expr,
                    }
                }
                e => e,
            };
            self.keyword("WHEN ", 0, 0, 0);
            self.get_rule_expr(w, false)?;
            self.buf.push_str(" THEN ");
            self.get_rule_expr(&when.result, true)?;
        }
        self.keyword("ELSE ", 0, 0, 0);
        self.get_rule_expr(&c.defresult, true)?;
        self.keyword("END", -PRETTYINDENT_VAR, 0, 0);
        Ok(())
    }

    /// `get_oper_expr`.
    fn get_oper_expr(&mut self, node: &Node, o: &'q OpExpr) -> R<()> {
        let cat = self.cat();
        self.open();
        match o.args.as_slice() {
            [l, r] => {
                self.get_rule_expr_paren(l, true, node)?;
                let op =
                    self.generate_operator_name(o.opno, expr_type(cat, l), expr_type(cat, r))?;
                self.buf.push_str(&format!(" {op} "));
                self.get_rule_expr_paren(r, true, node)?;
            }
            [arg] => {
                let op = self.generate_operator_name(o.opno, 0, expr_type(cat, arg))?;
                self.buf.push_str(&format!("{op} "));
                self.get_rule_expr_paren(arg, true, node)?;
            }
            _ => return bad("an operator without one or two arguments"),
        }
        self.close();
        Ok(())
    }

    /// `get_func_expr`.
    fn get_func_expr(&mut self, node: &Node, f: &'q FuncExpr, showimplicit: bool) -> R<()> {
        if matches!(
            f.funcformat,
            CoercionForm::ExplicitCast | CoercionForm::ImplicitCast
        ) {
            let Some(arg) = f.args.first() else {
                return bad("a cast function without an argument");
            };
            let typmod = is_length_coercion(node).unwrap_or(-1);
            let result = (f.funcresulttype, typmod);
            return self.get_coercion(arg, f.funcformat, showimplicit, result, node);
        }
        if f.funcformat == CoercionForm::SqlSyntax && self.get_func_sql_syntax(node, f)? {
            return Ok(());
        }
        let name = self.call_name(f.funcid, &f.args, f.funcvariadic)?;
        self.buf.push_str(&name);
        self.buf.push('(');
        for (i, arg) in f.args.iter().enumerate() {
            if i > 0 {
                self.buf.push_str(", ");
            }
            if f.funcvariadic && i + 1 == f.args.len() {
                self.buf.push_str("VARIADIC ");
            }
            self.get_rule_expr(arg, true)?;
        }
        self.buf.push(')');
        Ok(())
    }

    /// `generate_function_name` for a call over `args`.
    fn call_name(&self, funcid: Oid, args: &[Node], variadic: bool) -> R<String> {
        let names: Vec<String> = args
            .iter()
            .filter_map(|a| match a {
                Node::NamedArgExpr(n) => Some(n.name.clone()),
                _ => None,
            })
            .collect();
        let types: Vec<Oid> = args.iter().map(|a| expr_type(self.cat(), a)).collect();
        self.generate_function_name(funcid, &names, &types, variadic)
    }

    /// `get_agg_expr`.
    fn get_agg_expr(&mut self, g: &'q Aggref) -> R<()> {
        let name = self.generate_function_name(g.aggfnoid, &[], &g.aggargtypes, g.aggvariadic)?;
        self.buf.push_str(&name);
        self.buf.push('(');
        if !g.aggdistinct.is_empty() {
            self.buf.push_str("DISTINCT ");
        }
        // AGGKIND_IS_ORDERED_SET: an ordered-set or hypothetical-set one.
        if g.aggkind != 'n' {
            self.get_rule_list(&g.aggdirectargs, true)?;
            self.buf.push_str(") WITHIN GROUP (ORDER BY ");
            self.get_rule_orderby(&g.aggorder, &g.args, false)?;
        } else {
            if g.aggstar {
                self.buf.push('*');
            }
            for (i, tle) in g.args.iter().filter(|t| !t.resjunk).enumerate() {
                if i > 0 {
                    self.buf.push_str(", ");
                }
                if g.aggvariadic && i + 1 == g.aggargtypes.len() {
                    self.buf.push_str("VARIADIC ");
                }
                self.get_rule_expr(&tle.expr, true)?;
            }
            if !g.aggorder.is_empty() {
                self.buf.push_str(" ORDER BY ");
                self.get_rule_orderby(&g.aggorder, &g.args, false)?;
            }
        }
        self.get_filter(g.aggfilter.as_ref())?;
        self.buf.push(')');
        Ok(())
    }

    fn get_filter(&mut self, filter: Option<&'q Node>) -> R<()> {
        if let Some(e) = filter {
            self.buf.push_str(") FILTER (WHERE ");
            self.get_rule_expr(e, false)?;
        }
        Ok(())
    }

    /// `get_windowfunc_expr`.
    fn get_windowfunc_expr(&mut self, w: &'q WindowFunc) -> R<()> {
        let name = self.call_name(w.winfnoid, &w.args, false)?;
        self.buf.push_str(&name);
        self.buf.push('(');
        if w.winstar {
            self.buf.push('*');
        } else {
            self.get_rule_list(&w.args, true)?;
        }
        self.get_filter(w.aggfilter.as_ref())?;
        self.buf.push_str(") OVER ");
        let clauses = self.window_clause;
        let Some(wc) = clauses.iter().find(|c| c.winref == w.winref) else {
            return bad(format!(
                "could not find window clause for winref {}",
                w.winref
            ));
        };
        match &wc.name {
            Some(n) => self.buf.push_str(&quote_identifier(n)),
            None => self.get_rule_windowspec(wc, self.window_tlist)?,
        }
        Ok(())
    }

    /// `get_func_sql_syntax`: whether the function has such a syntax. The
    /// C's `F_*` cases name every overload of each of these, `substring`
    /// and `position` by their argument counts.
    fn get_func_sql_syntax(&mut self, node: &Node, f: &'q FuncExpr) -> R<bool> {
        let cat = self.cat();
        let Some(p) = cat
            .proc_row(f.funcid)
            .filter(|p| p.nsp == PG_CATALOG_NAMESPACE)
        else {
            return Ok(false);
        };
        let keyword = |n: &Node| match n {
            Node::Const(Const {
                consttype: TEXTOID,
                constvalue: Some(d),
                ..
            }) => self.datum_out(TEXTOID, d),
            _ => bad("a keyword argument that is not a text constant"),
        };
        match (p.name.as_str(), f.args.as_slice()) {
            ("timezone", [zone, time]) => {
                self.buf.push('(');
                self.get_rule_expr_paren(time, false, node)?;
                self.buf.push_str(" AT TIME ZONE ");
                self.get_rule_expr_paren(zone, false, node)?;
                self.buf.push(')');
            }
            ("overlaps", [a, b, c, d]) => {
                for (before, e) in [("((", a), (", ", b), (") OVERLAPS (", c), (", ", d)] {
                    self.buf.push_str(before);
                    self.get_rule_expr(e, false)?;
                }
                self.buf.push_str("))");
            }
            ("extract", [field, from]) => {
                let field = keyword(field)?;
                self.buf
                    .push_str(&format!("EXTRACT({} FROM ", quote_identifier(&field)));
                self.get_rule_expr(from, false)?;
                self.buf.push(')');
            }
            ("is_normalized", [arg, rest @ ..]) => {
                let form = rest.first().map(keyword).transpose()?;
                self.buf.push('(');
                self.get_rule_expr_paren(arg, false, node)?;
                self.buf.push_str(" IS");
                if let Some(form) = form {
                    self.buf.push(' ');
                    self.buf.push_str(&form);
                }
                self.buf.push_str(" NORMALIZED)");
            }
            ("pg_collation_for", [arg]) => {
                self.buf.push_str("COLLATION FOR (");
                self.get_rule_expr(arg, false)?;
                self.buf.push(')');
            }
            ("normalize", [arg, rest @ ..]) => {
                let form = rest.first().map(keyword).transpose()?;
                self.buf.push_str("NORMALIZE(");
                self.get_rule_expr(arg, false)?;
                if let Some(form) = form {
                    self.buf.push_str(", ");
                    self.buf.push_str(&form);
                }
                self.buf.push(')');
            }
            ("overlay", [arg, placing, from, rest @ ..]) => {
                self.buf.push_str("OVERLAY(");
                self.get_rule_expr(arg, false)?;
                self.buf.push_str(" PLACING ");
                self.get_rule_expr(placing, false)?;
                self.buf.push_str(" FROM ");
                self.get_rule_expr(from, false)?;
                if let Some(e) = rest.first() {
                    self.buf.push_str(" FOR ");
                    self.get_rule_expr(e, false)?;
                }
                self.buf.push(')');
            }
            ("position", [within, what]) => {
                self.buf.push_str("POSITION((");
                self.get_rule_expr(what, false)?;
                self.buf.push_str(") IN (");
                self.get_rule_expr(within, false)?;
                self.buf.push_str("))");
            }
            ("substring", [arg, second, rest @ ..])
                if p.argtypes.get(1) == Some(&INT4OID) || rest.len() == 1 =>
            {
                let (from, to) = if p.argtypes[1] == INT4OID {
                    (" FROM ", " FOR ")
                } else {
                    (" SIMILAR ", " ESCAPE ")
                };
                self.buf.push_str("SUBSTRING(");
                self.get_rule_expr(arg, false)?;
                self.buf.push_str(from);
                self.get_rule_expr(second, false)?;
                if let Some(e) = rest.first() {
                    self.buf.push_str(to);
                    self.get_rule_expr(e, false)?;
                }
                self.buf.push(')');
            }
            (name @ ("btrim" | "ltrim" | "rtrim"), [arg, rest @ ..]) => {
                self.buf.push_str(match name {
                    "btrim" => "TRIM(BOTH",
                    "ltrim" => "TRIM(LEADING",
                    _ => "TRIM(TRAILING",
                });
                if let Some(chars) = rest.first() {
                    self.buf.push(' ');
                    self.get_rule_expr(chars, false)?;
                }
                self.buf.push_str(" FROM ");
                self.get_rule_expr(arg, false)?;
                self.buf.push(')');
            }
            ("xmlexists", [path, xml]) => {
                self.buf.push_str("XMLEXISTS((");
                self.get_rule_expr(path, false)?;
                self.buf.push_str(") PASSING (");
                self.get_rule_expr(xml, false)?;
                self.buf.push_str("))");
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    /// The operator of a row comparison: the first column's.
    fn row_compare_operator(&self, r: &RowCompareExpr) -> R<String> {
        match (r.opnos.first(), r.largs.first(), r.rargs.first()) {
            (Some(op), Some(l), Some(rhs)) => self.generate_operator_name(
                *op,
                expr_type(self.cat(), l),
                expr_type(self.cat(), rhs),
            ),
            _ => bad("an empty row comparison"),
        }
    }

    /// `get_sublink_expr`.
    fn get_sublink_expr(&mut self, node: &Node, s: &'q SubLink) -> R<()> {
        self.buf.push_str(if s.sub_link_type == SubLinkType::Array {
            "ARRAY("
        } else {
            "("
        });
        let operands = |n: &'q Node| match n {
            Node::OpExpr(o) if o.kind == OpKind::Op => match o.args.as_slice() {
                [l, r] => Ok((o.opno, l, r)),
                _ => bad("a sublink's operator without two arguments"),
            },
            _ => bad("an unrecognized sublink testexpr"),
        };
        let cat = self.cat();
        let mut opname = None;
        match &s.testexpr {
            None => {}
            Some(e @ Node::OpExpr(_)) => {
                let (op, l, r) = operands(e)?;
                self.get_rule_expr_paren(l, true, node)?;
                opname =
                    Some(self.generate_operator_name(op, expr_type(cat, l), expr_type(cat, r))?);
            }
            Some(Node::BoolExpr(b)) => {
                self.buf.push('(');
                for (i, e) in b.args.iter().enumerate() {
                    let (op, l, r) = operands(e)?;
                    if i > 0 {
                        self.buf.push_str(", ");
                    }
                    self.get_rule_expr(l, true)?;
                    if opname.is_none() {
                        opname = Some(self.generate_operator_name(
                            op,
                            expr_type(cat, l),
                            expr_type(cat, r),
                        )?);
                    }
                }
                self.buf.push(')');
            }
            Some(Node::RowCompareExpr(r)) => {
                self.buf.push('(');
                self.get_rule_list(&r.largs, true)?;
                opname = Some(self.row_compare_operator(r)?);
                self.buf.push(')');
            }
            Some(_) => return bad("an unrecognized sublink testexpr"),
        }
        let need_paren = match (s.sub_link_type, opname) {
            (SubLinkType::Exists, _) => {
                self.buf.push_str("EXISTS ");
                true
            }
            (SubLinkType::Any, Some(op)) if op == "=" => {
                self.buf.push_str(" IN ");
                true
            }
            (SubLinkType::Any, Some(op)) => {
                self.buf.push_str(&format!(" {op} ANY "));
                true
            }
            (SubLinkType::All, Some(op)) => {
                self.buf.push_str(&format!(" {op} ALL "));
                true
            }
            (SubLinkType::RowCompare, Some(op)) => {
                self.buf.push_str(&format!(" {op} "));
                true
            }
            (SubLinkType::Expr | SubLinkType::MultiExpr | SubLinkType::Array, _) => false,
            _ => return bad("an unrecognized sublink type"),
        };
        if need_paren {
            self.buf.push('(');
        }
        self.get_nested_query(&s.subselect, None, false)?;
        self.buf.push_str(if need_paren { "))" } else { ")" });
        Ok(())
    }

    // ---- Constants ----

    /// `get_const_expr`.
    fn get_const_expr(&mut self, c: &Const, showtype: i32) -> R<()> {
        let Some(value) = &c.constvalue else {
            self.buf.push_str("NULL");
            if showtype >= 0 {
                self.push_cast(c.consttype, c.consttypmod)?;
                self.get_const_collation(c)?;
            }
            return Ok(());
        };
        let text = self.datum_out(c.consttype, value)?;
        let mut needlabel = false;
        match c.consttype {
            INT4OID if !text.starts_with('-') => self.buf.push_str(&text),
            NUMERICOID
                if text.starts_with(|c: char| c.is_ascii_digit())
                    && text.contains(['e', 'E', '.']) =>
            {
                self.buf.push_str(&text);
            }
            INT4OID | NUMERICOID => {
                self.buf.push_str(&format!("'{text}'"));
                needlabel = true;
            }
            BOOLOID => self
                .buf
                .push_str(if text == "t" { "true" } else { "false" }),
            _ => {
                let quoted = simple_quote_literal(&text);
                self.buf.push_str(&quoted);
            }
        }
        if showtype < 0 {
            return Ok(());
        }
        match c.consttype {
            BOOLOID | UNKNOWNOID => needlabel = false,
            INT4OID => {}
            NUMERICOID => needlabel |= c.consttypmod >= 0,
            _ => needlabel = true,
        }
        if needlabel || showtype > 0 {
            self.push_cast(c.consttype, c.consttypmod)?;
        }
        self.get_const_collation(c)
    }

    /// `get_const_collation`.
    fn get_const_collation(&mut self, c: &Const) -> R<()> {
        if c.constcollid != 0 && c.constcollid != self.cat().get_typcollation(c.consttype) {
            let name = self.generate_collation_name(c.constcollid)?;
            self.buf.push_str(" COLLATE ");
            self.buf.push_str(&name);
        }
        Ok(())
    }

    /// `OidOutputFunctionCall`, for the types whose output is here: the
    /// inverse of `datum::type_input`.
    fn datum_out(&self, t: Oid, d: &Datum) -> R<String> {
        let cat = self.cat();
        let text = |b: &[u8]| match std::str::from_utf8(b) {
            Ok(s) => Ok(s.to_string()),
            Err(_) => bad("a constant that is not valid text"),
        };
        match (cat.base_type(t), d) {
            (BOOLOID, Datum::ByVal { bytes, .. }) => {
                Ok(if bytes[0] != 0 { "t" } else { "f" }.to_string())
            }
            (CHAROID, Datum::ByVal { bytes, .. }) => Ok(match bytes[0] {
                0 => String::new(),
                b if b.is_ascii() => char::from(b).to_string(),
                b => format!("\\{b:03o}"),
            }),
            (INT2OID, Datum::ByVal { bytes, .. }) => {
                Ok(i16::from_le_bytes([bytes[0], bytes[1]]).to_string())
            }
            (INT4OID, Datum::ByVal { bytes, .. }) => {
                Ok(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).to_string())
            }
            (INT8OID, Datum::ByVal { bytes, .. }) => Ok(i64::from_le_bytes(*bytes).to_string()),
            (b @ (OIDOID | REGCLASSOID), Datum::ByVal { bytes, .. }) => {
                let oid = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
                self.oid_out(b, oid)
            }
            (NAMEOID, Datum::ByRef(b)) => text(b.split(|c| *c == 0).next().unwrap_or(b.as_slice())),
            (TEXTOID | VARCHAROID | BPCHAROID | UNKNOWNOID, Datum::ByRef(b)) if b.len() >= 4 => {
                text(&b[4..])
            }
            (b, Datum::ByRef(bytes)) if cat.element_type(b) != 0 => {
                self.array_out(cat.element_type(b), bytes)
            }
            (b, Datum::ByRef(bytes))
                if bytes.len() > 8
                    && cat
                        .type_row(b)
                        .is_some_and(|r| crate::vector::is_vector_type(&r.name)) =>
            {
                Ok(crate::vector::text(&bytes[8..]))
            }
            (b, _) => unsupported(format!(
                "printing a constant of type {}",
                cat.format_type_be(b)
            )),
        }
    }

    /// `oidout`, or `regclassout`.
    fn oid_out(&self, t: Oid, oid: Oid) -> R<String> {
        if t != REGCLASSOID {
            return Ok(oid.to_string());
        }
        Ok(match self.cat().rel(oid) {
            _ if oid == 0 => "-".to_string(),
            None => oid.to_string(),
            Some(r) => {
                let nsp = (!self.relation_is_visible(r)).then_some(r.nsp);
                quote_qualified(self.namespace_to_show(nsp)?, &r.name)
            }
        })
    }

    /// `array_out` of a one-dimensional array of `oid`s without NULLs (the
    /// one kind the system views hold), or an empty array.
    fn array_out(&self, elem: Oid, bytes: &[u8]) -> R<String> {
        // vl_len_, ndim, dataoffset, elemtype, then the dimensions, the
        // lower bounds and the elements.
        let word = |i: usize| {
            bytes
                .get(4 * i..4 * i + 4)
                .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };
        match (word(1), word(2), word(4), word(5)) {
            (Some(0), ..) => Ok("{}".to_string()),
            (Some(1), Some(0), Some(n), Some(1)) if elem == OIDOID => {
                let items: Option<Vec<String>> = (0..n as usize)
                    .map(|i| word(6 + i).map(|v| (v as u32).to_string()))
                    .collect();
                match items {
                    Some(items) => Ok(format!("{{{}}}", items.join(","))),
                    None => bad("a truncated array constant"),
                }
            }
            _ => unsupported(format!(
                "printing an array constant of type {}",
                self.cat().format_type_be(elem)
            )),
        }
    }

    // ---- Names ----

    /// `get_namespace_name_or_temp`, for the schema a name is to show.
    fn namespace_to_show(&self, nsp: Option<Oid>) -> R<Option<&'a str>> {
        match nsp {
            None => Ok(None),
            Some(n) if self.a.temp_namespace == Some(n) => Ok(Some("pg_temp")),
            Some(n) => match self.a.cat.namespace_name(n) {
                Some(name) => Ok(Some(name)),
                None => bad(format!("cache lookup failed for namespace {n}")),
            },
        }
    }

    /// `get_relation_name`.
    fn relation_name(&self, relid: Oid) -> R<String> {
        match self.cat().rel(relid) {
            Some(r) => Ok(r.name.clone()),
            None => bad(format!("cache lookup failed for relation {relid}")),
        }
    }

    /// `RelationIsVisible`: the first relation of its name on the path.
    fn relation_is_visible(&self, rel: &RelRow) -> bool {
        self.a
            .path
            .iter()
            .find(|n| self.cat().rels_named(&rel.name).any(|r| r.nsp == **n))
            == Some(&rel.nsp)
    }

    /// `generate_relation_name`.
    fn generate_relation_name(&self, relid: Oid) -> R<String> {
        let Some(rel) = self.cat().rel(relid) else {
            return bad(format!("cache lookup failed for relation {relid}"));
        };
        let hidden_by_cte = self
            .namespaces
            .iter()
            .any(|ns| ns.ctes.iter().any(|c| c.ctename == rel.name));
        let nsp = (hidden_by_cte || !self.relation_is_visible(rel)).then_some(rel.nsp);
        Ok(quote_qualified(self.namespace_to_show(nsp)?, &rel.name))
    }

    /// `generate_function_name`.
    fn generate_function_name(
        &self,
        funcid: Oid,
        argnames: &[String],
        argtypes: &[Oid],
        variadic: bool,
    ) -> R<String> {
        let Some(p) = self.cat().proc_row(funcid) else {
            return bad(format!("cache lookup failed for function {funcid}"));
        };
        let force_qualify = self.in_group_by && matches!(p.name.as_str(), "cube" | "rollup");
        let found = !force_qualify && {
            let name = [p.name.clone()];
            let d = self
                .a
                .func_get_detail(&name, &[], argnames, argtypes, !variadic, true)?;
            d.funcid == funcid
                && matches!(
                    d.code,
                    FuncDetail::Normal | FuncDetail::Aggregate | FuncDetail::WindowFunc
                )
        };
        let nsp = (!found).then_some(p.nsp);
        Ok(quote_qualified(self.namespace_to_show(nsp)?, &p.name))
    }

    /// `generate_operator_name`.
    fn generate_operator_name(&self, operid: Oid, arg1: Oid, arg2: Oid) -> R<String> {
        let Some(op) = self.cat().oper_row(operid) else {
            return bad(format!("cache lookup failed for operator {operid}"));
        };
        let name = [op.name.clone()];
        // `noError`: an operator not found, or not unique, is qualified.
        let found = match op.kind {
            'b' => self.a.oper(&name, arg1, arg2),
            'l' => self.a.left_oper(&name, arg2),
            k => return bad(format!("unrecognized oprkind: {k}")),
        };
        if found.is_ok_and(|o| o == operid) {
            return Ok(op.name.clone());
        }
        let nsp = self.namespace_to_show(Some(op.nsp))?.unwrap_or_default();
        Ok(format!("OPERATOR({}.{})", quote_identifier(nsp), op.name))
    }

    /// `generate_collation_name`.
    fn generate_collation_name(&self, coll: Oid) -> R<String> {
        let rows = &self.cat().data.collations;
        let Some(c) = rows.iter().find(|c| c.oid == coll) else {
            return bad(format!("cache lookup failed for collation {coll}"));
        };
        // `CollationIsVisible`: one of this encoding, or of any.
        let encoding = self.cat().data.encoding;
        let usable = |r: &&CollRow| r.encoding == -1 || r.encoding == encoding;
        let first = self.a.object_path().find_map(|n| {
            rows.iter()
                .filter(usable)
                .find(|r| r.nsp == n && r.name == c.name)
        });
        let nsp = (first.map(|r| r.oid) != Some(coll)).then_some(c.nsp);
        Ok(quote_qualified(self.namespace_to_show(nsp)?, &c.name))
    }

    /// `format_type_with_typemod`: a type the path does not find is
    /// qualified.
    fn format_type(&self, t: Oid, typmod: i32) -> R<String> {
        let cat = self.cat();
        let Some(row) = cat.type_row(t) else {
            return bad(format!("cache lookup failed for type {t}"));
        };
        if cat.type_is_array(t) {
            return Ok(format!("{}[]", self.format_type(row.elem, typmod)?));
        }
        if let Some(name) = cat.special_type_name(t, Some(typmod)) {
            return Ok(name);
        }
        if typmod >= 0 {
            return unsupported("printing the modifier of a type that has a typmodout");
        }
        let visible = self
            .a
            .path
            .iter()
            .find(|n| cat.types_named(&row.name).any(|r| r.nsp == **n))
            == Some(&row.nsp);
        let nsp = (!visible).then_some(row.nsp);
        Ok(quote_qualified(self.namespace_to_show(nsp)?, &row.name))
    }
}

/// `simple_quote_literal`: never `E''`, so a backslash is doubled only
/// where the session reads one as an escape.
fn simple_quote_literal(s: &str) -> String {
    let escapes = crate::session_setting("standard_conforming_strings").as_deref() == Some("off");
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        if c == '\'' || (c == '\\' && escapes) {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

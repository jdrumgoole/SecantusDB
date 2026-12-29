//! Expression indexes kept in storage.
//!
//! An expression index (`CREATE UNIQUE INDEX ON t (lower(email))`) is a
//! storage index on a hidden field, `__sqlexpr_<name>`, partial on that field
//! existing. Every row the server writes carries the field: the expression's
//! value (a document `{"0": .., "1": ..}` for several expressions), or no
//! field at all when a value is NULL or the index's WHERE does not hold -- so
//! NULLs stay distinct, as PostgreSQL's are, and the storage index enforces
//! UNIQUE. A `NULLS NOT DISTINCT` index keeps a NULL value as its key.
//!
//! Before this the field was never written: the index was empty and UNIQUE
//! was checked by re-evaluating the expression over EVERY stored row on every
//! write -- a single-row INSERT took 1.6 s at 20,000 rows.
//!
//! Rows another writer left (the Python server knows no expression indexes,
//! and a MongoDB client can write the collection) carry no field, or a stale
//! one. The store is held by one process at a time, so the fields are
//! recomputed once when the server opens it (`refresh_all_expression_indexes`),
//! before any client connects.

use bson::{Bson, Document};
use pgwire::error::PgWireResult;
use secantus_pgcatalog::TableDef;

use crate::{decode_doc, encode_doc, PgHandler};

thread_local! {
    /// Each hidden field's `(index name, key SQL)`, recorded as the indexes
    /// are planned, for the 23505 a collision on it is reported as.
    static FIELDS: std::cell::RefCell<std::collections::HashMap<String, (String, Vec<String>)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// The expression index a hidden field belongs to: `(name, key SQL)`.
pub(crate) fn field_index(field: &str) -> Option<(String, Vec<String>)> {
    FIELDS.with(|f| f.borrow().get(field).cloned())
}

/// Whether an index key `sql` (planned as `expr`) is a `bpchar`: a bare
/// `bpchar` column, or an expression of that type. Such a key compares by
/// `bpcharcmp`, its trailing blanks ignored (RP-693).
pub(crate) fn is_bpchar_key(def: &TableDef, sql: &str, expr: &secantus_pgplan::ColumnExpr) -> bool {
    let bare = sql
        .strip_prefix('"')
        .and_then(|r| r.strip_suffix('"'))
        .map_or_else(|| sql.to_string(), |r| r.replace("\"\"", "\""));
    def.column(&bare).map_or_else(
        || secantus_pgplan::column_expr_type(expr) == "bpchar",
        |c| c.pg_type == "bpchar",
    )
}

/// One expression index, its expressions planned once -- or a partial
/// index over plain columns whose predicate is kept as SQL
/// (`check_only`): it has no field, and a write evaluates its predicate
/// only for the error it may raise, as `ExecInsertIndexTuples` evaluates
/// every partial index's predicate for every row it inserts (RP-1455).
/// An index keying expressions, as ANALYZE measures it
/// ([`PgHandler::index_expression_columns`]).
pub(crate) struct IndexExpressions {
    pub name: String,
    pub oid: i64,
    /// Its hidden field (`__sqlexpr_<name>`).
    pub field: String,
    /// Keyed on one expression alone: the field holds its value, which a
    /// WHERE over the expression reads (`expr_where`).
    pub single: bool,
    pub predicate: Option<secantus_pgplan::ColumnExpr>,
    pub columns: Vec<IndexExpression>,
}

/// One expression column of an index.
pub(crate) struct IndexExpression {
    /// Its position in the index, from 1 (`staattnum`).
    pub attnum: i32,
    pub attname: String,
    pub pg_type: String,
    /// Its SQL, as the index keeps it.
    pub sql: String,
    expr: secantus_pgplan::ColumnExpr,
}

pub(crate) struct ExprIndex {
    pub field: String,
    /// A plain-column partial index's predicate, evaluated for its errors.
    check_only: bool,
    exprs: Vec<secantus_pgplan::ColumnExpr>,
    /// Per expression, whether its key is a `bpchar`: keyed with its
    /// trailing blanks trimmed (`bcTruelen`), as `bpcharcmp` compares
    /// (RP-693).
    bpchar: Vec<bool>,
    /// Per expression that keys a vector, the vector itself, and the
    /// dimensions of those the index holds (0 for none yet).
    vectors: Vec<Option<VectorKey>>,
    predicate: Option<secantus_pgplan::ColumnExpr>,
    /// `NULLS NOT DISTINCT`: a NULL value is a key like any other.
    nulls_not_distinct: bool,
}

/// A key of a btree's `vector_ops`. `vector_cmp` compares two vectors of the
/// same dimensions only, so an index never holds two that differ.
struct VectorKey {
    column: secantus_pgplan::ColumnExpr,
    dims: std::cell::Cell<usize>,
}

impl VectorKey {
    fn check(&self, key: &Bson) -> PgWireResult<()> {
        let dims = key_dims(key);
        if dims == 0 {
            return Ok(());
        }
        match self.dims.replace(dims) {
            held if held != 0 && held != dims => Err(PgHandler::user_error(
                "22000",
                format!("different vector dimensions {held} and {dims}"),
            )),
            _ => Ok(()),
        }
    }
}

/// The dimensions of the vector a `__vector_sortkey` is of; 0 for a NULL's.
/// The index holds it as every `bytea` key: its hex digits, then a `\x01`.
fn key_dims(key: &Bson) -> usize {
    match key {
        Bson::Binary(b) => b.bytes.len() / 4,
        Bson::String(s) => s.split('\u{1}').next().map_or(0, str::len) / 8,
        _ => 0,
    }
}

impl ExprIndex {
    /// The value this row's index field takes; `None` for no field, and
    /// always for a `check_only` index, once its predicate computes.
    fn value(&self, row: &Document) -> PgWireResult<Option<Bson>> {
        if let Some(p) = &self.predicate {
            if secantus_pgplan::apply_row_expr(p, row).map_err(|e| PgHandler::err(&e))?
                != Bson::Boolean(true)
            {
                return Ok(None);
            }
        }
        if self.check_only {
            return Ok(None);
        }
        // Every expression is computed, as `FormIndexDatum` does: one after a
        // NULL may still error (RP-1458).
        let mut no_key = false;
        let mut values = Vec::with_capacity(self.exprs.len());
        for ((e, bpchar), vector) in self.exprs.iter().zip(&self.bpchar).zip(&self.vectors) {
            let v = secantus_pgplan::apply_row_expr(e, row).map_err(|e| PgHandler::err(&e))?;
            if let Some(vector) = vector {
                vector.check(&v)?;
            }
            let v = match v {
                Bson::String(s) if *bpchar => Bson::String(s.trim_end_matches(' ').to_string()),
                v => v,
            };
            no_key |= v == Bson::Null && !self.nulls_not_distinct;
            values.push(v);
        }
        if no_key {
            return Ok(None);
        }
        Ok(Some(match values.len() {
            // An array alone is wrapped, as a key of several values is: a
            // storage index over an array field is multikey, one key per
            // element, where `array_eq` compares the whole value (RP-1556).
            1 if !matches!(values[0], Bson::Array(_)) => values.remove(0),
            _ => Bson::Document(
                values
                    .into_iter()
                    .enumerate()
                    .map(|(i, v)| (i.to_string(), v))
                    .collect(),
            ),
        }))
    }
}

impl PgHandler {
    /// Whether `table` has an expression index, without planning it.
    pub(crate) fn has_expr_index(&self, def: &TableDef) -> PgWireResult<bool> {
        Ok(self
            .storage
            .list_indexes_shared(self.db(), &def.name)
            .map_err(|e| Self::storage_err("could not list the indexes", e))?
            .iter()
            .any(|ix| secantus_storage::index_ready(ix) && Self::index_expressions(ix).is_some()))
    }

    /// `row`'s key in the expression index that `field` holds, as an error
    /// shows it: the values `FormIndexDatum` computes, a `bpchar` keeping the
    /// trailing blanks its stored key drops (RP-1340). `None` when no index
    /// of `def` has that field.
    pub(crate) fn expr_key_as_written(
        &self,
        def: &TableDef,
        field: &str,
        row: &Document,
    ) -> PgWireResult<Option<Vec<Bson>>> {
        self.expr_indexes(def)?
            .iter()
            .find(|ix| ix.field == field)
            .map(|ix| {
                ix.exprs
                    .iter()
                    .zip(&ix.vectors)
                    .map(|(e, vector)| {
                        let e = vector.as_ref().map_or(e, |v| &v.column);
                        secantus_pgplan::apply_row_expr(e, row).map_err(|e| PgHandler::err(&e))
                    })
                    .collect()
            })
            .transpose()
    }

    /// `table`'s expression indexes, planned. One a failed CONCURRENTLY
    /// build left is not among them: no write keys it, and no plan reads
    /// it (RP-1454). They are what a write keys, so they are read from the
    /// catalog a write sees -- the committed one with the transaction's own
    /// changes, not its data snapshot (RP-1775).
    pub(crate) fn expr_indexes(&self, def: &TableDef) -> PgWireResult<Vec<ExprIndex>> {
        let indexes = self
            .storage
            .list_write_indexes(self.db(), &def.name)
            .map_err(|e| Self::storage_err("could not list the indexes", e))?;
        let mut out = Vec::new();
        for ix in indexes
            .iter()
            .filter(|ix| secantus_storage::index_ready(ix))
        {
            let Some(planned) = Self::plan_expr_index(def, ix)? else {
                continue;
            };
            if planned.vectors.iter().any(Option::is_some) {
                self.read_vector_dims(def, ix.get_str("name").unwrap_or_default(), &planned)?;
            }
            out.push(planned);
        }
        Ok(out)
    }

    /// The dimensions of the vectors the index `name` holds, from one entry:
    /// its last, or its first where the last is a NULL.
    fn read_vector_dims(&self, def: &TableDef, name: &str, ix: &ExprIndex) -> PgWireResult<()> {
        let failed = |e| Self::storage_err("could not read an index", e);
        for backward in [true, false] {
            let edge = self
                .storage
                .index_entries_from(
                    self.db(),
                    &def.name,
                    name,
                    secantus_storage::IndexPos::Edge,
                    None,
                    1,
                    backward,
                )
                .map_err(failed)?;
            let Some(entry) = edge.first() else {
                return Ok(());
            };
            let page = self
                .storage
                .index_keys_page(self.db(), &def.name, name, &entry.resume, false, 1)
                .map_err(failed)?;
            let Some(key) = page
                .and_then(|p| p.keys.into_iter().next())
                .and_then(|k| k.values.into_iter().next())
            else {
                return Ok(());
            };
            for (i, vector) in ix.vectors.iter().enumerate() {
                let Some(vector) = vector else { continue };
                let dims = match &key {
                    Bson::Document(d) => d.get(i.to_string()).map_or(0, key_dims),
                    key => key_dims(key),
                };
                if vector.dims.get() == 0 {
                    vector.dims.set(dims);
                }
            }
        }
        Ok(())
    }

    /// The index `ix` describes, planned; `None` for one without
    /// expressions and without a predicate kept as SQL.
    fn plan_expr_index(def: &TableDef, ix: &Document) -> PgWireResult<Option<ExprIndex>> {
        let sql_predicate = ix.get_str("sqlPredicate").ok().or_else(|| {
            ix.get_document("options")
                .ok()
                .and_then(|o| o.get_str("sqlPredicate").ok())
        });
        let plan_predicate =
            |p: &str| secantus_pgplan::plan_check_expression(p, def).map_err(|e| Self::err(&e));
        let Some((exprs, keys)) = Self::index_expressions(ix) else {
            // A partial index over plain columns: its predicate, which a
            // storage filter may not express, is evaluated for its errors.
            return sql_predicate
                .map(|p| {
                    Ok(ExprIndex {
                        field: String::new(),
                        check_only: true,
                        exprs: Vec::new(),
                        bpchar: Vec::new(),
                        vectors: Vec::new(),
                        predicate: Some(plan_predicate(p)?),
                        nulls_not_distinct: false,
                    })
                })
                .transpose();
        };
        let name = ix.get_str("name").unwrap_or_default().to_string();
        FIELDS.with(|f| {
            f.borrow_mut().insert(
                Self::expression_index_field(&name),
                (name.clone(), keys.clone()),
            )
        });
        let planned = exprs
            .iter()
            .map(|e| secantus_pgplan::plan_check_expression(e, def).map_err(|e| Self::err(&e)))
            .collect::<PgWireResult<Vec<_>>>()?;
        let bpchar = exprs
            .iter()
            .zip(&planned)
            .map(|(sql, e)| is_bpchar_key(def, sql, e))
            .collect();
        let vectors = exprs
            .iter()
            .map(|sql| {
                let Some(column) = sql
                    .strip_prefix("__vector_sortkey(")
                    .and_then(|s| s.strip_suffix(')'))
                else {
                    return Ok(None);
                };
                let column = secantus_pgplan::plan_check_expression(column, def)
                    .map_err(|e| Self::err(&e))?;
                Ok(Some(VectorKey {
                    column,
                    dims: std::cell::Cell::new(0),
                }))
            })
            .collect::<PgWireResult<Vec<_>>>()?;
        let predicate = sql_predicate.map(plan_predicate).transpose()?;
        Ok(Some(ExprIndex {
            field: Self::expression_index_field(&name),
            check_only: false,
            exprs: planned,
            bpchar,
            vectors,
            predicate,
            nulls_not_distinct: crate::nulls_not_distinct(ix),
        }))
    }

    /// Compute the key of every row of `def` for the index `ix` describes,
    /// which is not made yet: the first that errors is the build's error.
    /// For a plain-column partial index that is its predicate (RP-1455).
    pub(crate) fn check_expr_keys(&self, def: &TableDef, ix: &Document) -> PgWireResult<()> {
        let Some(index) = Self::plan_expr_index(def, ix)? else {
            return Ok(());
        };
        let rows = self
            .storage
            .find_matching(self.db(), &def.name, &Document::new())
            .map_err(|e| Self::storage_err("could not read", e))?;
        for raw in rows {
            let row = decode_doc(&raw).map_err(|e| Self::storage_err("could not read a row", e))?;
            index.value(&row)?;
        }
        Ok(())
    }

    /// Set (or clear) every expression index's field on `row`.
    pub(crate) fn fill_expr_fields(indexes: &[ExprIndex], row: &mut Document) -> PgWireResult<()> {
        for ix in indexes {
            if ix.check_only {
                ix.value(row)?;
                continue;
            }
            match ix.value(row)? {
                Some(v) => {
                    row.insert(ix.field.clone(), v);
                }
                None => {
                    row.remove(&ix.field);
                }
            }
        }
        Ok(())
    }

    /// Encoded rows about to be written to `table`, with their expression
    /// index fields set. A table with none passes them through untouched.
    pub(crate) fn with_expr_fields(
        &self,
        table: &str,
        rows: Vec<Vec<u8>>,
    ) -> PgWireResult<Vec<Vec<u8>>> {
        let Some(def) = self.lookup_ref(table) else {
            return Ok(rows);
        };
        // The key is not derived here: the rows come keyed, and an ALTER's
        // rewrite writes the rows of its NEW shape while `def` is still the
        // old one, whose key it would put back into them (RP-1341).
        let indexes = self.expr_indexes(&def)?;
        if indexes.is_empty() {
            return Ok(rows);
        }
        rows.into_iter()
            .map(|raw| {
                let mut d =
                    decode_doc(&raw).map_err(|e| Self::storage_err("could not read a row", e))?;
                Self::fill_expr_fields(&indexes, &mut d)?;
                encode_doc(&d).map_err(|e| Self::storage_err("could not encode a row", e))
            })
            .collect()
    }

    /// [`Self::with_expr_fields`] over rows not yet encoded, giving each
    /// stored document with its encoding: what `with_expr_fields` writes,
    /// as storage would decode it, so the insert need not decode it again
    /// (`Storage::insert_documents`, RP-014).
    pub(crate) fn stored_rows(
        &self,
        table: &str,
        rows: &[Document],
    ) -> PgWireResult<Vec<(Vec<u8>, Document)>> {
        self.stored_rows_of(table, rows.iter().map(std::borrow::Cow::Borrowed))
    }

    /// [`Self::stored_rows`] of rows the caller no longer needs: each is
    /// moved into its stored form rather than copied (RP-014).
    pub(crate) fn stored_rows_owned(
        &self,
        table: &str,
        rows: Vec<Document>,
    ) -> PgWireResult<Vec<(Vec<u8>, Document)>> {
        self.stored_rows_of(table, rows.into_iter().map(std::borrow::Cow::Owned))
    }

    fn stored_rows_of<'a>(
        &self,
        table: &str,
        rows: impl Iterator<Item = std::borrow::Cow<'a, Document>>,
    ) -> PgWireResult<Vec<(Vec<u8>, Document)>> {
        let def = self.lookup_ref(table);
        let indexes = match &def {
            Some(def) => self.expr_indexes(def)?,
            None => Vec::new(),
        };
        let keyed = def.as_ref().filter(|d| d.has_bpchar_key());
        rows.map(|row| {
            self.check_cancel()?;
            // With expression indexes, the row as `with_expr_fields`
            // reads it back from its encoding, and fills.
            let filled = if indexes.is_empty() {
                keyed.map(|def| {
                    let mut d = row.clone().into_owned();
                    def.derive_bpchar_keys(&mut d);
                    d
                })
            } else {
                let raw = crate::encode_doc(&row)
                    .map_err(|e| Self::storage_err("could not encode a row", e))?;
                let mut d =
                    decode_doc(&raw).map_err(|e| Self::storage_err("could not read a row", e))?;
                if let Some(def) = keyed {
                    def.derive_bpchar_keys(&mut d);
                }
                Self::fill_expr_fields(&indexes, &mut d)?;
                Some(d)
            };
            let stored = match filled {
                Some(d) => crate::stored_form(&d),
                None => crate::stored_form_owned(row),
            };
            let bytes = bson::to_vec(&stored)
                .map_err(|e| Self::storage_err("could not encode a row", e))?;
            Ok((bytes, stored))
        })
        .collect()
    }

    /// Recompute the expression index fields of `table`'s rows matching
    /// `filter` (all of them for an empty one), writing only the rows whose
    /// fields change. A duplicate is the storage index's 23505.
    pub(crate) fn refresh_expr_fields(&self, table: &str, filter: &Document) -> PgWireResult<()> {
        let Some(def) = self.lookup(table) else {
            return Ok(());
        };
        let indexes = self.expr_indexes(&def)?;
        self.fill_stored_fields(table, filter, &indexes)
    }

    /// Give every row of `def`'s table the field of the index `ix`, before
    /// that index is there.
    pub(crate) fn refresh_fields_of(&self, def: &TableDef, ix: &Document) -> PgWireResult<()> {
        let planned: Vec<ExprIndex> = Self::plan_expr_index(def, ix)?.into_iter().collect();
        self.fill_stored_fields(&def.name, &Document::new(), &planned)
    }

    fn fill_stored_fields(
        &self,
        table: &str,
        filter: &Document,
        indexes: &[ExprIndex],
    ) -> PgWireResult<()> {
        if indexes.is_empty() {
            return Ok(());
        }
        let rows = self
            .storage
            .find_matching(self.db(), table, filter)
            .map_err(|e| Self::storage_err("could not read", e))?;
        for raw in rows {
            let old = decode_doc(&raw).map_err(|e| Self::storage_err("could not read a row", e))?;
            let mut new = old.clone();
            Self::fill_expr_fields(indexes, &mut new)?;
            let mut set = Document::new();
            let mut unset = Vec::new();
            for ix in indexes.iter().filter(|ix| !ix.check_only) {
                match (old.get(&ix.field), new.get(&ix.field)) {
                    (a, Some(b)) if a != Some(b) => {
                        set.insert(ix.field.clone(), b.clone());
                    }
                    (Some(_), None) => unset.push(ix.field.clone()),
                    _ => {}
                }
            }
            if set.is_empty() && unset.is_empty() {
                continue;
            }
            let Some(id) = crate::stored_row_id(&old) else {
                continue;
            };
            self.update_rows_raw(
                table,
                &bson::doc! { "_id": { "$eq": id } },
                &set,
                &unset,
                Some(&new),
            )?;
        }
        Ok(())
    }

    /// Recompute every expression index's fields in this database: rows
    /// another writer left carry none, or a stale one. A row whose value
    /// collides (written by a server that does not enforce the index) keeps
    /// no field and is reported, since the data already violates it. False
    /// when a table's could not be brought up to date.
    pub(crate) fn refresh_all_expression_indexes(&self) -> PgWireResult<bool> {
        let mut all = true;
        for def in self.shared_table_defs()?.iter() {
            // A predicate-only index keeps no field to rebuild: its rows
            // were checked as they were written.
            let indexes = self.expr_indexes(def)?;
            if indexes.iter().all(|ix| ix.check_only) {
                continue;
            }
            if let Err(e) = self.refresh_expr_fields(&def.name, &Document::new()) {
                all = false;
                eprintln!(
                    "secantusd-pg: could not rebuild the expression indexes of \"{}\": {e}",
                    def.name
                );
            }
        }
        Ok(all)
    }

    /// `def`'s indexes that key an expression, each with its expression
    /// columns as ANALYZE measures them (`compute_index_stats`): a column
    /// whose key is an expression (`indkey` 0), its `pg_attribute` name
    /// ([`secantus_pgplan::index_column_names`]) and type. An expression
    /// whose type is not known, or which does not plan, is left out.
    pub(crate) fn index_expression_columns(&self, def: &TableDef) -> Vec<IndexExpressions> {
        let mut out = Vec::new();
        let stored = self
            .storage
            .list_indexes_shared(self.db(), &def.name)
            .unwrap_or_default();
        for ix in self.table_index_relations_of(&def.name) {
            if !ix.ready || ix.origin.is_some() || !ix.keys.contains(&0) {
                continue;
            }
            let Some(doc) = stored
                .iter()
                .find(|d| d.get_str("name") == Ok(ix.name.as_str()))
            else {
                continue;
            };
            let Some((exprs, _)) = Self::index_expressions(doc) else {
                continue;
            };
            if exprs.len() != ix.keys.len() {
                continue;
            }
            let predicate = doc
                .get_str("sqlPredicate")
                .ok()
                .or_else(|| {
                    doc.get_document("options")
                        .ok()
                        .and_then(|o| o.get_str("sqlPredicate").ok())
                })
                .map(|p| secantus_pgplan::plan_check_expression(p, def));
            let predicate = match predicate {
                Some(Ok(p)) => Some(p),
                Some(Err(_)) => continue,
                None => None,
            };
            let names = secantus_pgplan::index_column_names(&exprs);
            let mut columns = Vec::new();
            for (i, (sql, key)) in exprs.iter().zip(&ix.keys).enumerate() {
                if *key != 0 {
                    continue;
                }
                let Ok(expr) = secantus_pgplan::plan_check_expression(sql, def) else {
                    continue;
                };
                let ty = secantus_pgplan::column_expr_type(&expr).to_string();
                if ty.is_empty() {
                    continue;
                }
                columns.push(IndexExpression {
                    attnum: i as i32 + 1,
                    attname: names[i].clone(),
                    pg_type: ty,
                    sql: sql.clone(),
                    expr,
                });
            }
            if columns.is_empty() {
                continue;
            }
            out.push(IndexExpressions {
                name: ix.name.clone(),
                oid: ix.oid,
                field: Self::expression_index_field(&ix.name),
                // An array key is held wrapped (`ExprIndex::value`), so a
                // WHERE cannot read it as the expression's value.
                single: exprs.len() == 1 && !columns.iter().any(|c| c.pg_type.ends_with("[]")),
                predicate,
                columns,
            });
        }
        out
    }

    /// ANALYZE's statistics of `def`'s index expressions over its sample
    /// `rows` of a table estimated at `totalrows` (`compute_index_stats`):
    /// per index, the rows its predicate admits, and over them each
    /// expression's values as [`Self::stats_entry`] measures a column's,
    /// computed ones (a 4-byte varlena header). Kept by index name, each
    /// with the index's oid, so a later index of the name reads none.
    pub(crate) fn analyze_index_expressions(
        &self,
        def: &TableDef,
        rows: &[Document],
        target: usize,
        totalrows: f64,
    ) -> PgWireResult<Document> {
        let mut out = Document::new();
        if rows.is_empty() {
            return Ok(out);
        }
        for ix in self.index_expression_columns(def) {
            let mut admitted: Vec<&Document> = Vec::with_capacity(rows.len());
            for row in rows {
                let keep = match &ix.predicate {
                    Some(p) => {
                        secantus_pgplan::apply_row_expr(p, row).map_err(|e| Self::err(&e))?
                            == Bson::Boolean(true)
                    }
                    None => true,
                };
                if keep {
                    admitted.push(row);
                }
            }
            // `tupleFract`: the share of the sample the index holds.
            let indexrows = (admitted.len() as f64 / rows.len() as f64 * totalrows).ceil();
            let mut columns = Document::new();
            if !admitted.is_empty() {
                for col in &ix.columns {
                    let values = admitted
                        .iter()
                        .map(|r| secantus_pgplan::apply_row_expr(&col.expr, r))
                        .collect::<Result<Vec<Bson>, _>>()
                        .map_err(|e| Self::err(&e))?;
                    let refs: Vec<Option<&Bson>> = values.iter().map(Some).collect();
                    let c = secantus_pgcatalog::Column::new(&col.attname, &col.pg_type, false);
                    let entry = Self::stats_entry(&c, &refs, target, true, indexrows);
                    columns.insert(col.attnum.to_string(), entry);
                }
            }
            out.insert(
                ix.name.clone(),
                bson::doc! {"oid": ix.oid, "columns": columns},
            );
        }
        Ok(out)
    }

    /// Remove a dropped expression index's field from every row, and the
    /// statistics ANALYZE kept of its expressions (`RemoveStatistics`).
    pub(crate) fn clear_expr_field(&self, table: &str, field: &str) -> PgWireResult<()> {
        self.forget_expression_statistics(table, field)?;
        self.update_rows_raw(
            table,
            &bson::doc! { field: { "$exists": true } },
            &Document::new(),
            &[field.to_string()],
            None,
        )
        .map(|_| ())
    }
}

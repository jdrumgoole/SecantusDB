//! The rows an ORDER BY with a LIMIT, or a `min` / `max`, needs, read off an
//! index in its order: PostgreSQL's index scan under a Limit
//! (`create_ordered_paths`, `preprocess_minmax_aggregates`). `order by
//! created_at desc limit 20` read and sorted the whole table.

use bson::{Bson, Document};
use pgwire::error::PgWireResult;
use secantus_pgcatalog::{Column, TableDef};
use secantus_pgplan::{AggFunc, Nulls};
use secantus_storage::first_rows::{FirstRows, KeyClass, NullKeys};

use crate::PgHandler;

/// A table of no more rows than this is read whole and sorted, as PostgreSQL
/// reads one of a few pages; its rows that tie then come in the sort's order.
const SMALL: usize = 1000;

/// More rows than this are sorted: a lookup for each costs more.
const MOST: usize = 10_000;

/// The class of value `c`'s index holds, where its order is the type's.
/// Not a `date`, kept as text that a year past 9999 or BC puts out of order.
fn key_class(c: &Column) -> Option<KeyClass> {
    if c.is_written_bpchar_key() {
        return None;
    }
    match c.pg_type.trim_start_matches("pg_catalog.") {
        "int2" | "int4" | "int8" | "oid" | "float4" | "float8" | "numeric" => {
            Some(KeyClass::Number)
        }
        "text" | "varchar" | "name" | "uuid" => Some(KeyClass::Text),
        "timestamp" | "timestamptz" => Some(KeyClass::Instant),
        _ => None,
    }
}

impl PgHandler {
    fn first_by_index(
        &self,
        table: &str,
        ask: FirstRows<'_>,
    ) -> PgWireResult<Option<Vec<Vec<u8>>>> {
        let Some((index, rows)) = self
            .storage
            .first_by_index(self.db(), table, ask)
            .map_err(|e| Self::storage_err("could not read", e))?
        else {
            return Ok(None);
        };
        let oid = self.stat_index_oid(table, &index);
        let ctids = Self::row_ctids(&rows);
        self.stat_index_scan(table, oid, &ctids);
        Ok(Some(rows))
    }

    /// Whether rows may be read through an index in its order at all: a
    /// stored table of some size, outside SERIALIZABLE, whose predicate locks
    /// are those of the scan PostgreSQL's plan makes.
    fn ordered_reads(&self, def: &TableDef) -> PgWireResult<bool> {
        if def.name.starts_with("__") || self.ssi_tracking() {
            return Ok(false);
        }
        Ok(self
            .storage
            .collection_count_at_most(self.db(), &def.name, SMALL)
            .map_err(|e| Self::storage_err("could not read", e))?
            .is_none())
    }

    /// The rows `sel`'s Sort would return, and the ones that tie with the
    /// last, for a select over a stored table with an ORDER BY and a LIMIT;
    /// they are still sorted. `None`: read the table.
    pub(crate) fn first_rows_of(
        &self,
        sel: &secantus_pgplan::Select,
    ) -> PgWireResult<Option<Vec<Vec<u8>>>> {
        let (Some(key), Some(want)) = (sel.order.first(), crate::sort_bound(sel)) else {
            return Ok(None);
        };
        if want == 0
            || want > MOST
            || sel.lock.is_some()
            || !sel.windows.is_empty()
            || sel.residual.is_some()
            || key.expr.is_some()
            || key.jsonb
            || key.bpchar
        {
            return Ok(None);
        }
        let Some(def) = self.lookup(&sel.table) else {
            return Ok(None);
        };
        let Some(column) = def.columns.iter().find(|c| c.field() == key.field) else {
            return Ok(None);
        };
        let Some(class) = key_class(column) else {
            return Ok(None);
        };
        if !self.ordered_reads(&def)? {
            return Ok(None);
        }
        self.first_by_index(
            &sel.table,
            FirstRows {
                field: &key.field,
                class,
                descending: !key.ascending,
                nulls: if !column.nullable {
                    NullKeys::None
                } else if key.nulls == Nulls::First {
                    NullKeys::First
                } else {
                    NullKeys::Last
                },
                want,
                // A timestamp's microseconds are not in its key.
                ties: sel.order.len() > 1 || class == KeyClass::Instant,
                filter: &sel.filter,
                budget: want.saturating_mul(8) + 400,
            },
        )
    }

    /// A column's least and greatest value now, off the ends of an index it
    /// leads (`get_actual_variable_range`): `None` outside when no index
    /// tells, inside when no row has a value.
    pub(crate) fn column_ends(&self, table: &str, c: &Column) -> Option<Option<(Bson, Bson)>> {
        let class = match c.pg_type.trim_start_matches("pg_catalog.") {
            // Its text's order, off only for a year BC or past 9999, which an
            // estimate can miss.
            "date" => KeyClass::Text,
            "text" | "varchar" | "name" if !self.column_is_c_collation(c) => return None,
            _ => key_class(c)?,
        };
        let field = c.field();
        let mut ends = Vec::with_capacity(2);
        for descending in [false, true] {
            let ask = FirstRows {
                field: &field,
                class,
                descending,
                nulls: NullKeys::None,
                want: 1,
                ties: false,
                filter: &Document::new(),
                budget: 100,
            };
            let (_, rows) = self.storage.first_by_index(self.db(), table, ask).ok()??;
            let Some(row) = rows.first() else {
                return Some(None);
            };
            ends.push(crate::decode_doc(row).ok()?.get(&field)?.clone());
        }
        let high = ends.pop()?;
        Some(Some((ends.pop()?, high)))
    }

    /// For a select list of nothing but `min(column)` and `max(column)`: rows
    /// of the WHERE that hold each. `None`: read the table.
    pub(crate) fn min_max_rows(
        &self,
        agg: &secantus_pgplan::Aggregate,
    ) -> PgWireResult<Option<Vec<Vec<u8>>>> {
        if agg.items.is_empty() || !agg.group_by.is_empty() || agg.grouping_sets.is_some() {
            return Ok(None);
        }
        let Some(def) = self.lookup(&agg.table) else {
            return Ok(None);
        };
        let mut asks: Vec<(&str, KeyClass, bool)> = Vec::with_capacity(agg.items.len());
        for item in &agg.items {
            let Some(field) = item.field.as_deref().filter(|_| {
                matches!(item.func, AggFunc::Min | AggFunc::Max)
                    && item.expr.is_none()
                    && item.filter.is_none()
                    && item.filter_field.is_none()
            }) else {
                return Ok(None);
            };
            let Some(column) = def.columns.iter().find(|c| c.field() == field) else {
                return Ok(None);
            };
            let Some(class) = key_class(column) else {
                return Ok(None);
            };
            if class == KeyClass::Text
                && column.pg_type != "uuid"
                && !self.column_is_c_collation(column)
            {
                return Ok(None);
            }
            asks.push((field, class, item.func == AggFunc::Max));
        }
        if !self.ordered_reads(&def)? {
            return Ok(None);
        }
        let mut out = Vec::with_capacity(asks.len());
        for (field, class, descending) in asks {
            let Some(rows) = self.first_by_index(
                &agg.table,
                FirstRows {
                    field,
                    class,
                    descending,
                    nulls: NullKeys::None,
                    want: 1,
                    ties: class == KeyClass::Instant,
                    filter: &agg.filter,
                    budget: 400,
                },
            )?
            else {
                return Ok(None);
            };
            out.extend(rows);
        }
        Ok(Some(out))
    }
}

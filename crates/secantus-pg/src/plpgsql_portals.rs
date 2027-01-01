//! The portal a PL/pgSQL `OPEN` makes (see `plpgsql_fn/open_cursor.rs`): the
//! query's rows, kept as a cursor of this session -- the same state a SQL
//! `DECLARE` keeps, so `FETCH` / `MOVE` / `CLOSE` and `pg_cursors` see it.

use super::*;

/// The command of a DML statement (`INSERT`, `UPDATE`, `DELETE`, `MERGE`)
/// and whether it returns rows (a RETURNING list), as SPI reads the
/// statement's raw parse; `None` for any other statement.
fn dml_command(sql: &str) -> Option<(&'static str, bool)> {
    use pg_query::protobuf::node::Node as N;
    let tree = pg_query::parse(sql).ok()?;
    let [stmt] = tree.protobuf.stmts.as_slice() else {
        return None;
    };
    Some(match stmt.stmt.as_ref()?.node.as_ref()? {
        N::InsertStmt(i) => ("INSERT", !i.returning_list.is_empty()),
        N::UpdateStmt(u) => ("UPDATE", !u.returning_list.is_empty()),
        N::DeleteStmt(d) => ("DELETE", !d.returning_list.is_empty()),
        N::MergeStmt(_) => ("MERGE", false),
        _ => return None,
    })
}

impl PlHost<'_> {
    pub(crate) fn open_portal(
        &self,
        name: Option<&str>,
        statement: &str,
        sql: &str,
        params: &[Bson],
        types: &[String],
        scroll: bool,
    ) -> Result<String, plpgsql_fn::PlError> {
        // `SPI_cursor_open` takes any statement that returns rows: a DML
        // statement's RETURNING rows are a `PORTAL_ONE_RETURNING` portal,
        // and one with no RETURNING has none to open (RP-905).
        let dml = dml_command(sql);
        if let Some((command, false)) = dml {
            return Err(pl_error(&PgHandler::user_error(
                "42P11",
                format!("cannot open {command} query as cursor"),
            )));
        }
        if dml.is_some() {
            self.check_volatility(sql, params, types)?;
        }
        // A statement of its own, as `query` runs one: it sees what the
        // body wrote before it (a FOR loop's query reads here, RP-828).
        let level = statement_views::StatementLevel::enter(self.h);
        let stmt = self.plan(sql, params, types)?;
        // `SPI_cursor_open_internal` names an unnamed portal
        // (`CreateNewPortal`) once the query is planned and before it
        // runs, so a query that fails as it runs has taken its number
        // (RP-907); a planning error has not.
        let reserved = match name {
            Some(_) => None,
            None => Some(self.h.next_unnamed_portal()),
        };
        let name = name.or(reserved.as_deref());
        if dml.is_some() {
            let read = self.waiting_for_rows(|| {
                self.joined(|| {
                    self.atomic(|| {
                        self.h
                            .capture_for_savepoints(&stmt)
                            .and_then(|()| self.h.dml_returning_rows(stmt.clone()))
                            .map_err(|e| pl_error(&e))
                    })
                })
            });
            drop(level);
            let (schema, rows) = read?;
            let domains = vec![None; schema.len()];
            let name = self
                .h
                .register_portal(name, statement, (schema, domains), rows, scroll, None)
                .map_err(|e| pl_error(&e))?;
            if let Some(c) = self
                .h
                .cursors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&name)
            {
                c.returning = true;
            }
            return Ok(name);
        }
        // A simply updatable scan keeps each row's id, for `WHERE CURRENT
        // OF` (`current_of.rs`).
        let updatable = match &stmt {
            Statement::Select(sel) if self.h.simply_updatable(sel) => Some(sel.table.clone()),
            _ => None,
        };
        let read = self.waiting_for_rows(|| {
            if updatable.is_some() {
                *self.h.cursor_ids.lock().unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
            }
            self.joined(|| self.atomic(|| self.h.rows_with_schema(&stmt).map_err(|e| pl_error(&e))))
        });
        drop(level);
        let ids = self
            .h
            .cursor_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let (schema, rows) = read?;
        // The portal's row type keeps each column's domain (RP-807).
        let domains =
            secantus_pgplan::select_output_domains(sql, types, &|n: &str| self.h.lookup(n));
        let current_of = updatable
            .zip(ids)
            .filter(|(_, ids)| ids.len() == rows.len())
            .map(|(table, ids)| CurrentOf { table, ids });
        self.h
            .register_portal(name, statement, (schema, domains), rows, scroll, current_of)
            .map_err(|e| pl_error(&e))
    }

    /// PL/pgSQL's `FETCH` / `MOVE`: the SQL statement's step, then the row
    /// the cursor sits on.
    pub(crate) fn fetch_portal(
        &self,
        name: &str,
        direction: secantus_pgplan::FetchDirection,
        count: i64,
        is_move: bool,
    ) -> Result<(u64, plpgsql_fn::QueryOut), plpgsql_fn::PlError> {
        let (moved, _) = self
            .h
            .fetch_step(name, direction, count, true, !is_move)
            .map_err(|e| pl_error(&e))?;
        let moved = moved as u64;
        let cursors = self.h.cursors.lock().unwrap_or_else(|e| e.into_inner());
        let Some(cursor) = cursors.get(name) else {
            return Err(pl_error(&PgHandler::user_error(
                "34000",
                format!("cursor \"{name}\" does not exist"),
            )));
        };
        let columns = cursor
            .schema
            .iter()
            .map(|f| {
                let ty = secantus_pgplan::pgtypes::type_name_of_oid(i64::from(f.datatype().oid()))
                    .or_else(|| self.h.user_type_name_for_oid(f.datatype().oid()))
                    .unwrap_or_else(|| "text".to_string());
                (f.name().to_string(), ty)
            })
            .collect();
        let typmods = cursor.schema.iter().map(|f| f.type_modifier()).collect();
        let domains = cursor.domains.clone();
        let row = usize::try_from(cursor.pos - 1)
            .ok()
            .and_then(|i| i.checked_sub(cursor.base))
            .and_then(|i| cursor.typed_rows.as_ref()?.get(i))
            .map(|r| r.iter().map(|v| v.clone().unwrap_or(Bson::Null)).collect());
        Ok((
            moved,
            plpgsql_fn::QueryOut {
                columns,
                rows: row.into_iter().collect(),
                typmods,
                domains,
            },
        ))
    }
}

impl PgHandler {
    /// The next `<unnamed portal N>` no cursor holds, as `CreateNewPortal`
    /// takes it: the number is spent whether or not the portal survives.
    pub(crate) fn next_unnamed_portal(&self) -> String {
        let cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            let n = self
                .portal_seq
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            let candidate = format!("<unnamed portal {n}>");
            if !cursors.contains_key(&candidate) {
                return candidate;
            }
        }
    }

    /// Keep `rows` as the cursor `name` (or the next `<unnamed portal N>`),
    /// of the row type `(schema, domains)`: its wire description and the
    /// domain each column is of (RP-807).
    pub(crate) fn register_portal(
        &self,
        name: Option<&str>,
        statement: &str,
        (schema, domains): (Vec<FieldInfo>, Vec<Option<String>>),
        rows: Vec<Vec<Option<Bson>>>,
        scroll: bool,
        current_of: Option<CurrentOf>,
    ) -> PgWireResult<String> {
        let name = match name {
            Some(n) => n.to_string(),
            None => self.next_unnamed_portal(),
        };
        let mut cursors = self.cursors.lock().unwrap_or_else(|e| e.into_inner());
        if cursors.contains_key(&name) {
            return Err(Self::user_error(
                "42P03",
                format!("cursor \"{name}\" already in use"),
            ));
        }
        let schema = Arc::new(schema);
        let tz = self.session_timezone();
        let ds = self.session_datestyle();
        let cenc = self.client_encoding();
        let text_rows = rows
            .iter()
            .map(|r| encode_typed_row(&schema, r, &tz, &ds, cenc))
            .collect::<PgWireResult<Vec<_>>>()?;
        cursors.insert(
            name.clone(),
            CursorState {
                born: next_cursor_born(),
                schema,
                domains,
                rows: text_rows,
                pos: 0,
                statement: statement.to_string(),
                is_holdable: false,
                is_binary: false,
                is_scrollable: scroll,
                creation_time: bson::DateTime::now(),
                typed_rows: Some(rows),
                tz,
                tail: None,
                base: 0,
                pending: None,
                failed: false,
                current_of,
                held: false,
                pinned: false,
                auto_held: false,
                returning: false,
                reproject: None,
                sources: Vec::new(),
                row_locks: None,
            },
        );
        Ok(name)
    }
}

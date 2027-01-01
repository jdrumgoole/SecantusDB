//! Lowering tests. The answers these pin were checked against a live
//! PostgreSQL 14 on 2026-08-31 -- PG is the oracle, not the Python server.

use super::*;
use bson::Bson;

fn t() -> TableDef {
    TableDef::new(
        "t",
        vec![
            Column::new("id", "int4", true),
            Column::new("name", "text", false),
            Column::new("n", "int4", false),
        ],
    )
}

fn lookup(name: &str) -> Option<TableDef> {
    (name == "t").then(t)
}

fn plan_ok(sql: &str) -> Statement {
    plan(sql, &lookup).expect("should plan")
}

#[test]
fn create_table_maps_the_primary_key_onto_id() {
    match plan_ok("CREATE TABLE t (id int PRIMARY KEY, name text, n int)") {
        Statement::CreateTable(def, _) => {
            assert_eq!(def.name, "t");
            assert_eq!(def.columns.len(), 3);
            // libpg_query qualifies built-ins; the catalog stores the bare name.
            assert_eq!(def.columns[0].pg_type, "int4");
            assert_eq!(def.columns[1].pg_type, "text");
            assert!(def.columns[0].pk);
            assert!(!def.columns[0].nullable);
            assert_eq!(def.columns[0].field(), "_id");
            assert_eq!(def.columns[1].field(), "name");
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn insert_keys_rows_by_stored_field() {
    match plan_ok("INSERT INTO t VALUES (1, 'alice', 10), (2, 'bob', 20)") {
        Statement::Insert(i) => {
            assert_eq!(i.table, "t");
            assert_eq!(i.rows.len(), 2);
            // The PK arrives as `_id`, which is what makes SQL PK uniqueness
            // ride the storage layer's own index.
            assert_eq!(i.rows[0], doc! {"_id": 1i32, "name": "alice", "n": 10i32});
            assert_eq!(i.rows[1], doc! {"_id": 2i32, "name": "bob", "n": 20i32});
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn insert_honours_an_explicit_column_list_and_its_order() {
    match plan_ok("INSERT INTO t (n, id) VALUES (7, 3)") {
        Statement::Insert(i) => assert_eq!(i.rows[0], doc! {"n": 7i32, "_id": 3i32}),
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn select_star_expands_in_declared_order() {
    match plan_ok("SELECT * FROM t") {
        Statement::Select(s) => {
            assert_eq!(
                s.columns,
                vec![
                    ("id".into(), "_id".into()),
                    ("name".into(), "name".into()),
                    ("n".into(), "n".into()),
                ]
            );
            assert_eq!(s.filter, Document::new());
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn select_lowers_predicates_over_stored_fields() {
    let cases: Vec<(&str, Document)> = vec![
        ("SELECT * FROM t WHERE id = 1", doc! {"_id": 1i32}),
        ("SELECT * FROM t WHERE n > 15", doc! {"n": {"$gt": 15i32}}),
        // `<>` carries an explicit not-null guard: MQL's `$ne` matches a
        // missing-or-null field, but SQL's `<>` over NULL yields NULL and the
        // row is excluded (probed PG 14).
        (
            "SELECT * FROM t WHERE name <> 'bob'",
            doc! {"$and": [
                {"name": {"$ne": "bob"}},
                {"name": {"$ne": Bson::Null}},
            ]},
        ),
        (
            "SELECT * FROM t WHERE n >= 20 AND id <> 3",
            doc! {"$and": [
                {"n": {"$gte": 20i32}},
                {"$and": [{"_id": {"$ne": 3i32}}, {"_id": {"$ne": Bson::Null}}]},
            ]},
        ),
        (
            "SELECT * FROM t WHERE name = 'carol' OR n < 15",
            doc! {"$or": [{"name": "carol"}, {"n": {"$lt": 15i32}}]},
        ),
        (
            "SELECT * FROM t WHERE n <= 20 AND (id = 1 OR name = 'bob')",
            doc! {"$and": [
                {"n": {"$lte": 20i32}},
                {"$or": [{"_id": 1i32}, {"name": "bob"}]},
            ]},
        ),
    ];
    for (sql, want) in cases {
        match plan_ok(sql) {
            Statement::Select(s) => assert_eq!(s.filter, want, "for {sql}"),
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

#[test]
fn select_renames_through_an_alias() {
    match plan_ok("SELECT name AS who FROM t") {
        Statement::Select(s) => assert_eq!(s.columns, vec![("who".into(), "name".into())]),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// Every refusal is a specific SQLSTATE. Answering a generic error, or worse a
/// row, is the failure mode this server exists to avoid.
#[test]
fn unsupported_and_undefined_carry_postgres_sqlstates() {
    let cases: Vec<(&str, &str)> = vec![
        // A JOIN is planned now (enum/range info work); a missing side is
        // the same 42P01 PostgreSQL gives, not the old blanket 0A000.
        ("SELECT a FROM t JOIN u ON t.id = u.id", "42P01"),
        // A JOIN shape the planner does not reduce to two-table/one-ON is
        // still refused rather than half-run.
        ("SELECT a FROM t JOIN u ON t.id > u.id", "42P01"),
        ("SELECT * FROM t WHERE n LIKE 'x'", "42883"),
        ("SELECT nope FROM t", "42703"),
        ("SELECT * FROM t WHERE nope = 1", "42703"),
        ("SELECT * FROM missing", "42P01"),
        ("INSERT INTO missing VALUES (1)", "42P01"),
        // Two PRIMARY KEY constraints (not one composite key) -- 42P16.
        (
            "CREATE TABLE t (a int PRIMARY KEY, b int PRIMARY KEY)",
            "42P16",
        ),
        ("SELECT !!! FROM", "42601"),
    ];
    for (sql, want) in cases {
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), want, "for {sql} (got {err})");
    }
}

/// The shapes the backlog records sqlglot mangling. Each needs a regex
/// pre-pass in the Python planner; libpg_query parses them natively, so they
/// must reach an honest 0A000 rather than a syntax error.
/// NOT is pushed into the leaves rather than wrapped.
///
/// MQL has no operator matching SQL's NOT: `$nor` matches a missing-or-null
/// field where SQL yields NULL and excludes the row. De Morgan is valid in
/// three-valued logic, so the negation can descend to leaves that are already
/// NULL-correct. Every expectation below was checked against live PostgreSQL 14.
#[test]
fn not_is_pushed_down_to_null_correct_leaves() {
    let cases: Vec<(&str, Document)> = vec![
        (
            "SELECT * FROM t WHERE NOT (n IS NULL)",
            doc! {"n": {"$ne": Bson::Null}},
        ),
        (
            "SELECT * FROM t WHERE NOT (n IS NOT NULL)",
            doc! {"n": Bson::Null},
        ),
        (
            "SELECT * FROM t WHERE NOT (n > 1)",
            doc! {"n": {"$lte": 1i32}},
        ),
        // NOT NOT collapses rather than nesting.
        ("SELECT * FROM t WHERE NOT (NOT (n = 1))", doc! {"n": 1i32}),
        // De Morgan: NOT (a AND b) -> NOT a OR NOT b.
        (
            "SELECT * FROM t WHERE NOT (n = 1 AND name = 'bob')",
            doc! {"$or": [
                {"$and": [{"n": {"$ne": 1i32}}, {"n": {"$ne": Bson::Null}}]},
                {"$and": [{"name": {"$ne": "bob"}}, {"name": {"$ne": Bson::Null}}]},
            ]},
        ),
    ];
    for (sql, want) in cases {
        match plan_ok(sql) {
            Statement::Select(s) => assert_eq!(s.filter, want, "for {sql}"),
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

#[test]
fn order_limit_and_offset_are_planned() {
    match plan_ok("SELECT id FROM t ORDER BY n DESC, name LIMIT 5 OFFSET 2") {
        Statement::Select(s) => {
            assert_eq!(s.limit, Some(5));
            assert_eq!(s.offset, 2);
            assert_eq!(s.order.len(), 2);
            assert_eq!(s.order[0].field, "n");
            assert!(!s.order[0].ascending);
            // PostgreSQL's DESC default is NULLS FIRST; ASC is NULLS LAST.
            assert_eq!(s.order[0].nulls, Nulls::First);
            assert_eq!(s.order[1].field, "name");
            assert!(s.order[1].ascending);
            assert_eq!(s.order[1].nulls, Nulls::Last);
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// A key that is a pseudoconstant of the select list has a constant's
/// pathkey, which PostgreSQL drops (`pathkey_is_redundant`, RP-1747): the
/// ORDER BY is the other keys, under WITH TIES too (RP-2071). A DISTINCT
/// and a volatile key keep it.
#[test]
fn a_constant_order_key_is_dropped() {
    let fields = |sql: &str| match plan_ok(sql) {
        Statement::Select(s) => s.order.iter().map(|k| k.field.clone()).collect::<Vec<_>>(),
        other => panic!("wrong statement: {other:?}"),
    };
    let none: Vec<String> = Vec::new();
    assert_eq!(fields("SELECT id, 1 FROM t ORDER BY 2"), none);
    assert_eq!(fields("SELECT 1 AS x FROM t ORDER BY x"), none);
    assert_eq!(fields("SELECT id, 1 + 1 AS x FROM t ORDER BY x"), none);
    assert_eq!(fields("SELECT id, now() AS x FROM t ORDER BY x"), none);
    assert_eq!(fields("SELECT id FROM t ORDER BY 1 + 1"), none);
    assert_eq!(
        fields("SELECT id, 'q' AS x FROM t ORDER BY x, n DESC"),
        ["n"]
    );
    assert_eq!(fields("SELECT id, 1 AS x FROM t ORDER BY n, x"), ["n"]);
    assert_eq!(
        fields("SELECT id, random() AS x FROM t ORDER BY x").len(),
        1
    );
    assert_eq!(fields("SELECT id, n + 1 AS x FROM t ORDER BY x").len(), 1);
    assert_eq!(
        fields("SELECT id, 1 AS x FROM t ORDER BY x FETCH FIRST 1 ROWS WITH TIES"),
        none
    );
    assert_eq!(
        fields("SELECT id, 1 AS x FROM t ORDER BY x, n FETCH FIRST 1 ROWS WITH TIES"),
        ["n"]
    );
    assert!(!fields("SELECT DISTINCT id, 1 AS x FROM t ORDER BY x").is_empty());
}

/// A dropped pseudoconstant key no select-list entry equals is a resjunk
/// entry still, which the scan computes (RP-2061).
#[test]
fn a_dropped_constant_key_is_a_resjunk_entry() {
    let junk = |sql: &str| match plan_ok(sql) {
        Statement::Select(s) => s.junk_keys.len(),
        other => panic!("wrong statement: {other:?}"),
    };
    assert_eq!(junk("SELECT id FROM t ORDER BY 1 + 1"), 1);
    assert_eq!(junk("SELECT id FROM t ORDER BY now(), n"), 1);
    assert_eq!(junk("SELECT id, 1 + 1 FROM t ORDER BY 1 + 1"), 0);
    assert_eq!(junk("SELECT id, 1 FROM t ORDER BY 2"), 0);
    assert_eq!(junk("SELECT id, 1 AS x FROM t ORDER BY x"), 0);
    assert_eq!(junk("SELECT id FROM t ORDER BY n + 1"), 0);
}

#[test]
fn explicit_nulls_placement_overrides_the_direction_default() {
    match plan_ok("SELECT id FROM t ORDER BY n ASC NULLS FIRST") {
        Statement::Select(s) => assert_eq!(s.order[0].nulls, Nulls::First),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SELECT id FROM t ORDER BY n DESC NULLS LAST") {
        Statement::Select(s) => assert_eq!(s.order[0].nulls, Nulls::Last),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// `LIMIT NULL` means "no limit" in PostgreSQL, NOT "limit zero" -- while
/// `LIMIT 0` is a real limit that returns nothing.
#[test]
fn limit_null_is_not_limit_zero() {
    match plan_ok("SELECT id FROM t LIMIT NULL") {
        Statement::Select(s) => assert_eq!(s.limit, None),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SELECT id FROM t LIMIT 0") {
        Statement::Select(s) => assert_eq!(s.limit, Some(0)),
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn in_and_between_respect_three_valued_logic() {
    let cases: Vec<(&str, Document)> = vec![
        (
            "SELECT * FROM t WHERE n IN (1, 3)",
            doc! {"n": {"$in": [1i32, 3i32]}},
        ),
        // A NULL in a positive IN list simply never matches, so it is dropped.
        (
            "SELECT * FROM t WHERE n IN (1, NULL)",
            doc! {"n": {"$in": [1i32]}},
        ),
        // NOT IN must exclude NULL rows: `NULL <> 1` is NULL, not true.
        (
            "SELECT * FROM t WHERE n NOT IN (1)",
            doc! {"$and": [{"n": {"$nin": [1i32]}}, {"n": {"$ne": Bson::Null}}]},
        ),
        (
            "SELECT * FROM t WHERE n BETWEEN 1 AND 3",
            doc! {"n": {"$gte": 1i32, "$lte": 3i32}},
        ),
    ];
    for (sql, want) in cases {
        match plan_ok(sql) {
            Statement::Select(s) => assert_eq!(s.filter, want, "for {sql}"),
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
    // `NOT IN` over a list containing NULL is never true for any row.
    match plan_ok("SELECT * FROM t WHERE n NOT IN (1, NULL)") {
        Statement::Select(s) => assert_eq!(s.filter, doc! {"$nor": [Document::new()]}),
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn update_and_delete_are_planned() {
    match plan_ok("UPDATE t SET n = 5 WHERE id = 1") {
        Statement::Update(u) => {
            assert_eq!(u.table, "t");
            assert_eq!(u.set, doc! {"n": 5i32});
            assert_eq!(u.filter, doc! {"_id": 1i32});
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("DELETE FROM t WHERE n > 2") {
        Statement::Delete(d) => {
            assert_eq!(d.table, "t");
            assert_eq!(d.filter, doc! {"n": {"$gt": 2i32}});
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // The PK is the document's `_id`: the executor re-keys the row.
    match plan_ok("UPDATE t SET id = 2 WHERE id = 1") {
        Statement::Update(u) => assert_eq!(u.set.get("_id"), Some(&Bson::Int32(2))),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// RETURNING over an UPDATE's FROM item reads the joined row, evaluated
/// before the write (RP-686): the FROM item's references become hidden
/// `joined` values, and the visible output keeps PostgreSQL's names.
#[test]
fn update_from_returning_reads_the_joined_row() {
    let sql = "UPDATE t SET n = s.n FROM t s WHERE s.id = t.n \
               RETURNING t.id, s.name, s.n + t.n, upper(s.name)";
    match plan_with_subqueries(sql, &lookup, &[], &|_| Ok(Vec::new())).expect("should plan") {
        Statement::Update(u) => {
            // `t.id` and `t.n` are the target's (only `s` names the FROM
            // item), read from the NEW row; `s.name` twice, and `s.n`.
            assert_eq!(u.joined.len(), 3, "{:?}", u.joined);
            assert!(u
                .joined
                .iter()
                .all(|(f, _)| f.starts_with(JOINED_RETURNING)));
            let returning = u.returning.expect("RETURNING");
            let names: Vec<&str> = returning.columns.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, ["id", "name", "?column?", "upper"]);
            // A bare joined read is typed by its own expression.
            assert_eq!(
                returning.casts[1].as_ref().map(column_expr_type),
                Some("text")
            );
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// A subquery in RETURNING reads an UPDATE's FROM item from the joined row
/// too (RP-686). One that also reads the target's NEW row keeps running per
/// returned row, its FROM-item reference a hidden `joined` value whose name
/// carries the column's type for the subquery's outer read; one over the
/// FROM items alone is a hidden value whole, read before the write.
#[test]
fn update_from_returning_subquery_reads_the_joined_row() {
    let sql = "UPDATE t SET n = s.n FROM t s WHERE s.id = t.n \
               RETURNING t.id, (SELECT s.name || t.n), (SELECT (SELECT s.n))";
    match plan_with_subqueries(sql, &lookup, &[], &|_| Ok(Vec::new())).expect("should plan") {
        Statement::Update(u) => {
            let types: Vec<Option<&str>> = u
                .joined
                .iter()
                .map(|(f, _)| crate::joined_returning_type(f))
                .collect();
            assert_eq!(types, [Some("text"), None], "{:?}", u.joined);
            let returning = u.returning.expect("RETURNING");
            let names: Vec<&str> = returning.columns.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, ["id", "?column?", "n"]);
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// As `update_from_returning_reads_the_joined_row`, for DELETE ... USING
/// (RP-938): the joined values are read over each row before it is deleted.
#[test]
fn delete_using_returning_reads_the_joined_row() {
    let sql = "DELETE FROM t USING t s WHERE s.id = t.n RETURNING t.id, s.name";
    match plan_with_subqueries(sql, &lookup, &[], &|_| Ok(Vec::new())).expect("should plan") {
        Statement::Delete(d) => {
            assert_eq!(d.joined.len(), 1, "{:?}", d.joined);
            let returning = d.returning.expect("RETURNING");
            let names: Vec<&str> = returning.columns.iter().map(|(n, _)| n.as_str()).collect();
            assert_eq!(names, ["id", "name"]);
            assert_eq!(
                returning.casts[1].as_ref().map(column_expr_type),
                Some("text")
            );
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn shapes_sqlglot_mis_parses_reach_us_as_real_statements() {
    // `DROP TABLE a, b, c`, `BEGIN ...`, `MOVE FORWARD 2 IN c`,
    // `NOTIFY chan, 'payload'` and `LISTEN chan` used to live here too; all
    // five now EXECUTE rather than merely parsing, which is the stronger
    // result.
    // FREEZE is taken, as PostgreSQL 15 takes it (RP-073).
    match plan_ok("COPY t FROM stdin WITH (freeze on)") {
        Statement::CopyFrom(c) => assert!(c.options.freeze),
        other => panic!("wrong statement: {other:?}"),
    }
    assert_eq!(
        plan_ok("NOTIFY chan, 'payload'"),
        Statement::Notify {
            channel: "chan".into(),
            payload: "payload".into()
        }
    );
}

/// LISTEN / UNLISTEN / NOTIFY carry the channel with the parser's case fold
/// applied (`FOO` is `foo`, `"Foo"` is `Foo`), and `UNLISTEN *` is the
/// name-less form.
#[test]
fn listen_notify_statements_carry_their_channel() {
    assert_eq!(plan_ok("LISTEN Foo"), Statement::Listen("foo".into()));
    assert_eq!(plan_ok("LISTEN \"Foo\""), Statement::Listen("Foo".into()));
    assert_eq!(
        plan_ok("UNLISTEN foo"),
        Statement::Unlisten(Some("foo".into()))
    );
    assert_eq!(plan_ok("UNLISTEN *"), Statement::Unlisten(None));
    assert_eq!(
        plan_ok("NOTIFY foo"),
        Statement::Notify {
            channel: "foo".into(),
            payload: String::new()
        }
    );
    match plan_ok("SELECT pg_notify('foo', 'p')") {
        Statement::SelectConstant(sc) => assert_eq!(
            sc.columns,
            vec![(
                "pg_notify".to_string(),
                ConstCol::PgNotify {
                    channel: Bson::String("foo".into()),
                    payload: Bson::String("p".into())
                },
                "void".to_string(),
                -1
            )]
        ),
        other => panic!("{other:?}"),
    }
    match plan_ok("SELECT pg_listening_channels()") {
        Statement::SelectConstant(sc) => assert_eq!(
            sc.columns,
            vec![(
                "pg_listening_channels".to_string(),
                ConstCol::ListeningChannels,
                "text".to_string(),
                -1
            )]
        ),
        other => panic!("{other:?}"),
    }
}

/// Aggregates plan to POSITIONAL output columns.
///
/// `SELECT count(*), count(n)` yields two columns both called `count`. An
/// earlier cut keyed the result row by name, so the second silently overwrote
/// the first and `count(*)` reported `count(n)`'s answer.
#[test]
fn duplicate_aggregate_names_stay_distinct_columns() {
    match plan_ok("SELECT count(*), count(n) FROM t") {
        Statement::Aggregate(a) => {
            assert_eq!(a.items.len(), 2);
            assert_eq!(a.items[0].func, AggFunc::CountStar);
            assert_eq!(a.items[0].field, None);
            assert_eq!(a.items[1].func, AggFunc::Count);
            assert_eq!(a.items[1].field.as_deref(), Some("n"));
            assert_eq!(
                a.select,
                vec![
                    ("count".to_string(), OutputCol::Agg(0)),
                    ("count".to_string(), OutputCol::Agg(1)),
                ]
            );
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// ORDER BY over a column that is neither grouped nor aggregated is
/// PostgreSQL's 42803, not a silent no-op.
#[test]
fn order_by_a_non_grouped_column_is_refused() {
    let err = plan("SELECT count(*) FROM t ORDER BY name", &lookup).expect_err("must refuse");
    assert_eq!(err.sqlstate(), "42803");
}

/// A GROUP BY constant that is no integer is PostgreSQL's 42601 at the
/// constant (`findTargetlistEntrySQL92`), after what parse analysis meets
/// first: the select list, and a GROUP BY item before it (RP-854).
#[test]
fn a_non_integer_group_by_constant_is_42601() {
    for (sql, at) in [
        ("SELECT count(*) FROM t GROUP BY 1.5", 32),
        ("SELECT name FROM t GROUP BY name, 'x'", 34),
        ("SELECT 1 FROM t GROUP BY -1.5", 25),
        ("SELECT 1 FROM t GROUP BY rollup(name, NULL)", 38),
        ("SELECT 1 GROUP BY true", 18),
        ("SELECT name FROM t GROUP BY 1.5", 28),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), "42601", "{sql}: {err}");
        assert_eq!(err.to_string(), "non-integer constant in GROUP BY", "{sql}");
        assert_eq!(take_error_location(), Some(at), "{sql}");
    }
    let err = plan("SELECT nosuch FROM t GROUP BY 1.5", &lookup).expect_err("must refuse");
    assert_eq!(err.sqlstate(), "42703", "{err}");
    let err = plan("SELECT 1 FROM t GROUP BY 9, 1.5", &lookup).expect_err("must refuse");
    assert_eq!(err.sqlstate(), "42P10", "{err}");
    // A constant under a cast or an operator is an expression.
    plan("SELECT 1 FROM t GROUP BY 'x'::text", &lookup).expect("an expression key");
}

/// A DISTINCT ON constant that is no integer is PostgreSQL's 42601 at the
/// constant, after the GROUP BY and an earlier DISTINCT ON item, and before
/// the ORDER BY match and the ungrouped-column check (RP-872).
#[test]
fn a_non_integer_distinct_on_constant_is_42601() {
    for (sql, at) in [
        ("SELECT DISTINCT ON (1.5) name FROM t", 20),
        ("SELECT DISTINCT ON (name, 'x') name FROM t", 26),
        (
            "SELECT DISTINCT ON (id, NULL) name, id FROM t ORDER BY name",
            24,
        ),
        ("SELECT DISTINCT ON (1.5) name, id FROM t GROUP BY name", 20),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), "42601", "{sql}: {err}");
        assert_eq!(
            err.to_string(),
            "non-integer constant in DISTINCT ON",
            "{sql}"
        );
        assert_eq!(take_error_location(), Some(at), "{sql}");
    }
    let err =
        plan("SELECT DISTINCT ON (nosuch, 1.5) name FROM t", &lookup).expect_err("must refuse");
    assert_eq!(err.sqlstate(), "42703", "{err}");
    let err = plan("SELECT DISTINCT ON (1.5) name FROM t GROUP BY 2.5", &lookup)
        .expect_err("must refuse");
    assert_eq!(err.to_string(), "non-integer constant in GROUP BY", "{err}");
    plan("SELECT DISTINCT ON ('x'::text) name FROM t", &lookup).expect("an expression key");
}

/// A DISTINCT ON name looks among the output names first, and two outputs
/// of that name holding different expressions are 42702 at the name
/// (RP-1524).
#[test]
fn a_distinct_on_name_finds_an_output_column() {
    plan("SELECT DISTINCT ON (y) name AS y FROM t", &lookup).expect("an output name");
    plan(
        "SELECT DISTINCT ON (q) name AS q, name AS q FROM t",
        &lookup,
    )
    .expect("one expression under two names");
    let err =
        plan("SELECT DISTINCT ON (q) name AS q, id AS q FROM t", &lookup).expect_err("must refuse");
    assert_eq!(err.sqlstate(), "42702", "{err}");
    assert_eq!(err.to_string(), "DISTINCT ON \"q\" is ambiguous", "{err}");
    assert_eq!(take_error_location(), Some(20));
}

/// A DISTINCT ON position outside the select list as `*` expands it is
/// PostgreSQL's 42P10 at the constant, in item order with a non-integer
/// constant's 42601 and after an ORDER BY error; one inside a star names
/// the column the star stands for, and is held to the ORDER BY match
/// (RP-884).
#[test]
fn a_distinct_on_position_is_checked_against_the_select_list() {
    for (sql, pos, at) in [
        ("SELECT DISTINCT ON (9) name FROM t", 9, 20),
        ("SELECT DISTINCT ON (0) name FROM t", 0, 20),
        ("SELECT DISTINCT ON (-1) name FROM t", -1, 20),
        ("SELECT DISTINCT ON (9, 1.5) name FROM t", 9, 20),
        ("SELECT DISTINCT ON (name, 4) * FROM t", 4, 26),
        (
            "SELECT DISTINCT ON (3) name, count(*) FROM t GROUP BY name",
            3,
            20,
        ),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), "42P10", "{sql}: {err}");
        assert_eq!(
            err.to_string(),
            format!("DISTINCT ON position {pos} is not in select list"),
            "{sql}"
        );
        assert_eq!(take_error_location(), Some(at), "{sql}");
    }
    let err = plan(
        "SELECT DISTINCT ON (1, 9) name FROM t ORDER BY nosuch",
        &lookup,
    )
    .expect_err("must refuse");
    assert_eq!(err.sqlstate(), "42703", "{err}");
    let err = plan("SELECT DISTINCT ON (2) * FROM t ORDER BY 1", &lookup).expect_err("must refuse");
    assert!(
        err.to_string()
            .starts_with("SELECT DISTINCT ON expressions must match initial ORDER BY"),
        "{err}"
    );
    for sql in [
        "SELECT DISTINCT ON (2) * FROM t",
        "SELECT DISTINCT ON (3) t.* FROM t ORDER BY n, id",
        "SELECT DISTINCT ON (2) * FROM (VALUES (1, 2)) v(a, b)",
    ] {
        match plan(sql, &lookup).expect(sql) {
            Statement::Select(s) => assert!(matches!(s.distinct, Distinct::On(_)), "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

#[test]
fn group_by_resolves_order_by_index() {
    match plan_ok("SELECT count(*) FROM t GROUP BY name ORDER BY name DESC") {
        Statement::Aggregate(a) => {
            assert_eq!(a.group_by.len(), 1);
            assert_eq!(a.group_by[0].name, "name");
            assert_eq!(a.group_by[0].field, "name");
            assert!(a.group_by[0].expr.is_none());
            // `name` is grouped but NOT projected; only the aggregate is.
            assert_eq!(a.select, vec![("count".to_string(), OutputCol::Agg(0))]);
            assert_eq!(a.order.len(), 1);
            assert_eq!(a.order[0].group_index, 0);
            assert!(!a.order[0].ascending);
            // DESC defaults to NULLS FIRST.
            assert_eq!(a.order[0].nulls, Nulls::First);
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// `GROUP BY <expression>` and `GROUP BY <position>` both key on the
/// expression, evaluated per row; a projected copy of the same expression is
/// the group column, matched by structure. Types and names probed on PG 16:
/// `length(data)` is `int4` named `length`, `x is null` is `bool` named
/// `?column?`.
#[test]
fn group_by_an_expression_or_a_position_keys_on_the_expression() {
    for sql in [
        "SELECT length(name), name IS NULL, count(*) FROM t GROUP BY length(name), name IS NULL",
        "SELECT length(name), name IS NULL, count(*) FROM t GROUP BY 1, 2",
        "SELECT length(name) AS length, name IS NULL, count(*) FROM t GROUP BY length, 2",
    ] {
        match plan(sql, &lookup).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {
            Statement::Aggregate(a) => {
                assert_eq!(a.group_by.len(), 2, "{sql}");
                assert_eq!(a.group_by[0].name, "length");
                assert_eq!(a.group_by[0].pg_type, "int4");
                assert_eq!(a.group_by[1].name, "?column?");
                assert_eq!(a.group_by[1].pg_type, "bool");
                let row = doc! { "_id": 1, "name": "ab", "n": 3 };
                let key0 = a.group_by[0].expr.as_ref().expect("an expression key");
                assert_eq!(apply_row_expr(key0, &row).unwrap(), Bson::Int32(2));
                let key1 = a.group_by[1].expr.as_ref().expect("an expression key");
                assert_eq!(apply_row_expr(key1, &row).unwrap(), Bson::Boolean(false));
                assert_eq!(
                    a.select,
                    vec![
                        ("length".to_string(), OutputCol::Group(0)),
                        ("?column?".to_string(), OutputCol::Group(1)),
                        ("count".to_string(), OutputCol::Agg(0)),
                    ],
                    "{sql}"
                );
            }
            other => panic!("wrong statement: {other:?}"),
        }
    }
    // A position past the select list is 42P10, worded as PostgreSQL words it.
    let err =
        plan("SELECT length(name), count(*) FROM t GROUP BY 3", &lookup).expect_err("must refuse");
    assert_eq!(err.sqlstate(), "42P10");
    assert!(err
        .to_string()
        .contains("GROUP BY position 3 is not in select list"));
    // A position inside a grouping set or a parenthesised list is a
    // position too (RP-873).
    for sql in [
        "SELECT length(name), count(*) FROM t GROUP BY ROLLUP(3)",
        "SELECT length(name), count(*) FROM t GROUP BY (3, 1)",
    ] {
        let err = plan(sql, &lookup).expect_err("must refuse");
        assert_eq!(err.sqlstate(), "42P10", "{sql}");
    }
    for sql in [
        "SELECT length(name), count(*) FROM t GROUP BY ROLLUP(1)",
        "SELECT length(name), count(*) FROM t GROUP BY GROUPING SETS ((1), ())",
    ] {
        plan(sql, &lookup).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    // ORDER BY may name the key by position, alias, or expression.
    for sql in [
        "SELECT length(name) AS len, count(*) FROM t GROUP BY 1 ORDER BY 1 DESC",
        "SELECT length(name) AS len, count(*) FROM t GROUP BY len ORDER BY len DESC",
        "SELECT length(name) AS len, count(*) FROM t GROUP BY length(name) ORDER BY length(name) DESC",
    ] {
        match plan(sql, &lookup).unwrap_or_else(|e| panic!("{sql}: {e:?}")) {
            Statement::Aggregate(a) => {
                assert_eq!(a.order.len(), 1, "{sql}");
                assert_eq!(a.order[0].group_index, 0);
                assert!(!a.order[0].ascending);
            }
            other => panic!("wrong statement: {other:?}"),
        }
    }
}

/// `IS [NOT] NULL` over a constant, including PostgreSQL's row rule: a row is
/// null only when every field is, and not null only when none is.
#[test]
fn is_null_over_constants_matches_postgresql() {
    let sql = "SELECT row(null, null) IS NULL, row(null, null) IS NOT NULL, \
               row(1, null) IS NULL, row(1, null) IS NOT NULL, null IS NULL, \
               1 IS NOT NULL, '{}'::int[] IS NULL";
    match plan_ok(sql) {
        Statement::SelectConstant(sc) => {
            let values: Vec<Bson> = sc
                .columns
                .iter()
                .map(|(name, col, ty, _)| {
                    assert_eq!(name, "?column?");
                    assert_eq!(ty, "bool");
                    match col {
                        ConstCol::Value(v) => v.clone(),
                        other => panic!("not a value: {other:?}"),
                    }
                })
                .collect();
            assert_eq!(
                values,
                [true, false, false, false, true, true, false]
                    .map(Bson::Boolean)
                    .to_vec()
            );
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// A FROM-less `select unnest(array)` is one row per element in a column
/// named `unnest` of the element type; a NULL array is no rows at all. The
/// elements arrive as a text[] LITERAL, so the literal parser must keep the
/// quoted characters (`"`, `\`, `,`, `{`, `}`) intact.
#[test]
fn from_less_unnest_is_one_row_per_element() {
    match plan_ok(r#"SELECT unnest('{a,"b",",","\\","{","}",€}'::text[])"#) {
        Statement::ValuesConstant(vc) => {
            assert_eq!(vc.names, vec!["unnest".to_string()]);
            assert_eq!(vc.types, vec!["text".to_string()]);
            let got: Vec<&str> = vc.rows.iter().map(|r| r[0].as_str().unwrap()).collect();
            assert_eq!(got, ["a", "b", ",", "\\", "{", "}", "€"]);
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SELECT unnest('{1,2}'::int[]) AS u") {
        Statement::ValuesConstant(vc) => {
            assert_eq!(vc.names, vec!["u".to_string()]);
            assert_eq!(vc.types, vec!["int4".to_string()]);
            assert_eq!(vc.rows, vec![vec![Bson::Int32(1)], vec![Bson::Int32(2)]]);
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SELECT unnest(null::text[])") {
        Statement::ValuesConstant(vc) => {
            assert_eq!(vc.types, vec!["text".to_string()]);
            assert!(vc.rows.is_empty());
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn min_and_max_carry_their_source_type() {
    match plan_ok("SELECT min(n), max(name) FROM t") {
        Statement::Aggregate(a) => {
            assert_eq!(a.items[0].source_type.as_deref(), Some("int4"));
            assert_eq!(a.items[1].source_type.as_deref(), Some("text"));
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn aggregate_refusals_carry_the_right_sqlstate() {
    let cases: Vec<(&str, &str)> = vec![
        // A bare column beside an aggregate must be grouped.
        ("SELECT name, count(*) FROM t", "42803"),
        // `DISTINCT ON` over an aggregate resolves its keys against the GROUP
        // BY output, which this slice does not do; plain `count(DISTINCT n)`
        // IS supported (see `count_distinct_plans_a_distinct_aggregate`).
        ("SELECT DISTINCT ON (n) count(*) FROM t GROUP BY n", "0A000"),
        ("SELECT count(nope) FROM t", "42703"),
        ("SELECT sum(nope + 1) FROM t", "42703"),
        ("SELECT count(*) FROM t GROUP BY nope", "42703"),
    ];
    for (sql, want) in cases {
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), want, "for {sql} (got {err})");
    }
}

/// HAVING plans, including an aggregate the SELECT list never asks for.
#[test]
fn having_plans_and_adds_the_aggregates_it_needs() {
    match plan("SELECT count(*) FROM t HAVING count(*) > 1", &lookup).unwrap() {
        Statement::Aggregate(a) => {
            assert!(a.having.is_some());
            // `count(*)` is already in the select list, so HAVING reuses it.
            assert_eq!(a.items.len(), 1);
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan("SELECT n FROM t GROUP BY n HAVING count(*) > 1", &lookup).unwrap() {
        Statement::Aggregate(a) => {
            // `count(*)` is computed for the test and never projected.
            assert_eq!(a.items.len(), 1);
            assert_eq!(a.select.len(), 1);
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // An ungrouped column in HAVING is PostgreSQL's 42803.
    let err = plan("SELECT count(*) FROM t HAVING count(*) > n", &lookup).expect_err("n in HAVING");
    assert_eq!(err.sqlstate(), "42803");
}

/// A grouped HAVING's conjunct over grouping columns alone is the WHERE's,
/// as `subquery_planner` moves it (RP-1566); one naming an aggregate, or a
/// column not grouped, stays in the HAVING.
#[test]
fn a_grouped_having_over_keys_moves_to_the_where() {
    match plan(
        "SELECT n FROM t GROUP BY n HAVING n > 1 AND count(*) > 1",
        &lookup,
    )
    .unwrap()
    {
        Statement::Aggregate(a) => {
            assert!(!a.filter.is_empty(), "the key's test filters the scan");
            assert!(matches!(a.having, Some(Having::Compare { .. })));
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan("SELECT n FROM t GROUP BY n HAVING n > 1", &lookup).unwrap() {
        Statement::Aggregate(a) => {
            assert!(!a.filter.is_empty());
            assert!(a.having.is_none());
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // Over no GROUP BY nothing moves: the one group's row is returned
    // whatever the input.
    match plan("SELECT count(*) FROM t HAVING count(*) > 1", &lookup).unwrap() {
        Statement::Aggregate(a) => assert!(a.filter.is_empty() && a.having.is_some()),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// `count(DISTINCT col)` plans as an aggregate that dedups its input.
#[test]
fn count_distinct_plans_a_distinct_aggregate() {
    match plan("SELECT count(DISTINCT n) FROM t", &lookup).unwrap() {
        Statement::Aggregate(a) => {
            assert_eq!(a.items.len(), 1);
            assert!(a.items[0].distinct, "the aggregate is not marked DISTINCT");
            assert!(!a.distinct, "the SELECT itself is not DISTINCT");
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan("SELECT DISTINCT count(*) FROM t", &lookup).unwrap() {
        Statement::Aggregate(a) => {
            assert!(a.distinct, "the SELECT is DISTINCT");
            assert!(!a.items[0].distinct, "the aggregate itself is not");
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// `$N` placeholders resolve from the extended protocol's bound values.
#[test]
fn bound_parameters_substitute_into_the_plan() {
    let params = vec![Bson::Int32(5), Bson::String("bob".into())];
    match plan_with_params("SELECT id FROM t WHERE n > $1", &lookup, &params).unwrap() {
        Statement::Select(s) => assert_eq!(s.filter, doc! {"n": {"$gt": 5i32}}),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_with_params("SELECT id FROM t WHERE name = $2", &lookup, &params).unwrap() {
        Statement::Select(s) => assert_eq!(s.filter, doc! {"name": "bob"}),
        other => panic!("wrong statement: {other:?}"),
    }
    // A bound value works anywhere a literal does.
    match plan_with_params("SELECT id FROM t LIMIT $1", &lookup, &params).unwrap() {
        Statement::Select(s) => assert_eq!(s.limit, Some(5)),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_with_params("UPDATE t SET n = $1 WHERE name = $2", &lookup, &params).unwrap() {
        Statement::Update(u) => {
            assert_eq!(u.set, doc! {"n": 5i32});
            assert_eq!(u.filter, doc! {"name": "bob"});
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// A comparison against NULL is never TRUE -- bound or literal.
///
/// `n = NULL` yields NULL, not true, so no row qualifies; only `IS NULL`
/// matches. MQL's `{n: null}` WOULD match, so the lowering short-circuits.
/// Probed PG 14. Found by the parameterised differential, but the literal form
/// was equally wrong and equally untested.
#[test]
fn comparing_against_null_matches_nothing() {
    let never = doc! {"$nor": [Document::new()]};
    // A literal NULL operand is folded first (`strict_fold`, RP-075), to a
    // NULL WHERE, which lowers to the other filter that matches no row.
    let folded = doc! {"_id": {"$in": []}};
    for sql in [
        "SELECT id FROM t WHERE n = NULL",
        "SELECT id FROM t WHERE n <> NULL",
        "SELECT id FROM t WHERE n > NULL",
        "SELECT id FROM t WHERE n <= NULL",
    ] {
        match plan_ok(sql) {
            Statement::Select(s) => assert!(
                s.filter == never || s.filter == folded,
                "for {sql}: {:?}",
                s.filter
            ),
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
    // The same, arriving as a bound parameter.
    let params = vec![Bson::Null];
    match plan_with_params("SELECT id FROM t WHERE n = $1", &lookup, &params).unwrap() {
        Statement::Select(s) => assert_eq!(s.filter, never),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// A `$N` with nothing bound is a client error, not a panic.
#[test]
fn an_unbound_parameter_is_42p02() {
    let err = plan_with_params("SELECT id FROM t WHERE n = $2", &lookup, &[Bson::Int32(1)])
        .expect_err("must refuse");
    assert_eq!(err.sqlstate(), "42P02");
}

/// Transaction control is planned, not refused.
///
/// psycopg wraps even its connection setup in BEGIN/COMMIT, so a server that
/// refuses these is unusable by real clients no matter how good its queries
/// are -- the psycopg gauge failed on the very first statement until this
/// existed.
#[test]
fn transaction_statements_are_planned() {
    for (sql, want) in [
        (
            "BEGIN",
            TransactionControl::Begin(TransactionModes::default()),
        ),
        // `START TRANSACTION` is `BEGIN` with a different command tag, so it
        // is a different variant rather than the same one.
        (
            "START TRANSACTION",
            TransactionControl::Start(TransactionModes::default()),
        ),
        // The transaction characteristics are parsed onto the variant: the
        // isolation level and read-write mode were named, the deferrable mode
        // was not (so it stays `None` and inherits the session default).
        (
            "BEGIN ISOLATION LEVEL SERIALIZABLE READ WRITE",
            TransactionControl::Begin(TransactionModes {
                isolation: Some("serializable".into()),
                read_only: Some(false),
                deferrable: None,
            }),
        ),
        ("COMMIT", TransactionControl::Commit { chain: false }),
        ("ROLLBACK", TransactionControl::Rollback { chain: false }),
        // `AND CHAIN` ends the block and opens another, which the executor
        // cannot know unless the planner carries it.
        (
            "COMMIT AND CHAIN",
            TransactionControl::Commit { chain: true },
        ),
        (
            "ROLLBACK AND CHAIN",
            TransactionControl::Rollback { chain: true },
        ),
        // Two spellings PostgreSQL treats as COMMIT and ROLLBACK outright.
        ("END", TransactionControl::Commit { chain: false }),
        ("ABORT", TransactionControl::Rollback { chain: false }),
    ] {
        match plan_ok(sql) {
            Statement::Transaction(c) => assert_eq!(c, want, "for {sql}"),
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
    // Savepoints are planned too -- a nested `conn.transaction()` block in any
    // client becomes one, and the name has to survive both spellings.
    for (sql, want) in [
        ("SAVEPOINT s1", TransactionControl::Savepoint("s1".into())),
        ("RELEASE s1", TransactionControl::Release("s1".into())),
        (
            "RELEASE SAVEPOINT s1",
            TransactionControl::Release("s1".into()),
        ),
        (
            "ROLLBACK TO s1",
            TransactionControl::RollbackTo("s1".into()),
        ),
        (
            "ROLLBACK TO SAVEPOINT s1",
            TransactionControl::RollbackTo("s1".into()),
        ),
        // Two-phase commit: the gid is a string literal that survives
        // byte-for-byte -- spaces, quotes and case included.
        (
            "PREPARE TRANSACTION 'My Gid '",
            TransactionControl::Prepare("My Gid ".into()),
        ),
        (
            "COMMIT PREPARED 'it''s'",
            TransactionControl::CommitPrepared("it's".into()),
        ),
        (
            "ROLLBACK PREPARED ''",
            TransactionControl::RollbackPrepared(String::new()),
        ),
    ] {
        match plan_ok(sql) {
            Statement::Transaction(c) => assert_eq!(c, want, "for {sql}"),
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

/// `SET TRANSACTION` and `SET SESSION CHARACTERISTICS AS TRANSACTION` are both
/// VAR_SET_MULTI in the parse tree, distinguished only by name; each carries the
/// characteristics as its own statement so the executor can tell "this block"
/// from "the session default".
#[test]
fn set_transaction_characteristics_are_planned() {
    match plan_ok("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ READ ONLY") {
        Statement::SetTransaction(m) => assert_eq!(
            m,
            TransactionModes {
                isolation: Some("repeatable read".into()),
                read_only: Some(true),
                deferrable: None,
            }
        ),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE") {
        Statement::SetSessionCharacteristics(m) => assert_eq!(
            m,
            TransactionModes {
                isolation: Some("serializable".into()),
                read_only: None,
                deferrable: None,
            }
        ),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE NOT DEFERRABLE") {
        Statement::SetSessionCharacteristics(m) => assert_eq!(
            m,
            TransactionModes {
                isolation: None,
                read_only: Some(false),
                deferrable: Some(false),
            }
        ),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// `SELECT` with no FROM, including the session functions a connecting client
/// probes before it does anything else.
#[test]
fn select_without_from_answers_session_functions() {
    match plan_ok("SELECT version()") {
        Statement::SelectConstant(sc) => {
            assert_eq!(sc.columns.len(), 1);
            assert_eq!(sc.columns[0].0, "version");
            let ConstCol::Value(Bson::String(v)) = &sc.columns[0].1 else {
                panic!("version() must be a text value");
            };
            // The gauges refuse to score a daemon whose version() does not
            // name SecantusDB, so a real PostgreSQL cannot inflate the number.
            assert!(v.contains("SecantusDB"), "{v}");
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SELECT 1 AS one, current_database()") {
        Statement::SelectConstant(sc) => {
            assert_eq!(
                sc.columns[0],
                (
                    "one".to_string(),
                    ConstCol::Value(Bson::Int32(1)),
                    "int4".to_string(),
                    -1
                )
            );
            assert_eq!(
                sc.columns[1],
                (
                    "current_database".to_string(),
                    ConstCol::CurrentDatabase,
                    "name".to_string(),
                    -1
                )
            );
        }
        other => panic!("wrong statement: {other:?}"),
    }
    let err = plan("SELECT nosuchfunc()", &lookup).expect_err("unknown function");
    assert_eq!(err.sqlstate(), "0A000");
}

#[test]
fn a_session_function_defers_alone_and_folds_inside_an_expression() {
    // The pair that has to hold together. ALONE, `current_database()` becomes
    // a `ConstCol` the server answers -- its value is the live one, and
    // `current_setting` in particular has to see a `set_config` from earlier
    // in the session. Inside an EXPRESSION there is no `ConstCol` to defer
    // to, so the constant evaluator answers it from the session snapshot.
    //
    // Making the second work by adding these names to `scalar::is_scalar`
    // silently broke the first: the bare-target gate matched them first and
    // folded them, which a planner unit test (no session installed) saw as
    // "unrecognized configuration parameter" for a GUC that exists.
    match plan_ok("SELECT current_database()") {
        Statement::SelectConstant(sc) => {
            assert_eq!(sc.columns[0].1, ConstCol::CurrentDatabase);
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SELECT current_database() IS NOT NULL") {
        Statement::SelectConstant(sc) => {
            // Folded here, so it is a VALUE rather than a deferred column.
            assert!(
                matches!(sc.columns[0].1, ConstCol::Value(_)),
                "{:?}",
                sc.columns[0]
            );
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// A cast DECLARES its column's type, which is not the same as the type of the
/// value that turns up.
///
/// `Describe` runs before `Bind`, so it plans against NULL placeholders. Typing
/// the column from the value made `$1::int` a `varchar`, and the client then
/// decoded a correct integer as a string.
#[test]
fn a_cast_declares_the_column_type() {
    match plan_ok("SELECT '1'::int") {
        Statement::SelectConstant(sc) => {
            assert_eq!(sc.columns[0].1, ConstCol::Value(Bson::Int32(1)));
            assert_eq!(sc.columns[0].2, "int4");
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // The value is NULL, but the declared type is still int4.
    match plan_with_params("SELECT $1::int", &lookup, &[Bson::Null]).unwrap() {
        Statement::SelectConstant(sc) => {
            assert_eq!(sc.columns[0].1, ConstCol::Value(Bson::Null));
            assert_eq!(sc.columns[0].2, "int4");
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // A value that cannot convert is 22P02, quoting the input as PostgreSQL does.
    let err = plan("SELECT 'x'::int", &lookup).expect_err("bad cast");
    assert_eq!(err.sqlstate(), "22P02");
    assert!(
        err.to_string()
            .contains("invalid input syntax for type integer"),
        "{err}"
    );
}

/// An INSERT types an undeclared parameter from the column it goes into --
/// named when the statement lists columns, positional when it does not.
/// psycopg sends an empty `Multirange([])` untyped, so `insert into mr
/// values ($1, $2)` is the only thing that can say `$2` is an int4multirange.
#[test]
fn an_insert_types_a_parameter_from_its_column_by_name_or_position() {
    let column_type = |table: &str, column: ColumnRef<'_>| {
        assert_eq!(table, "mr");
        match column {
            ColumnRef::Name("id") | ColumnRef::Target("id") | ColumnRef::Position(0) => {
                Some("int4".to_string())
            }
            ColumnRef::Name("m") | ColumnRef::Target("m") | ColumnRef::Position(1) => {
                Some("int4multirange".to_string())
            }
            _ => None,
        }
    };
    let none = [None, None];
    assert_eq!(
        catalog_param_types_opt(
            "insert into mr (m, id) values ($1, $2)",
            &none,
            &column_type
        ),
        vec![Some("int4multirange".to_string()), Some("int4".to_string())]
    );
    assert_eq!(
        catalog_param_types_opt("insert into mr values ($1, $2)", &none, &column_type),
        vec![Some("int4".to_string()), Some("int4multirange".to_string())]
    );
    // A column the table does not have types nothing.
    assert_eq!(
        catalog_param_types_opt(
            "insert into mr values ($1, $2, $3)",
            &[None, None, None],
            &column_type
        ),
        vec![
            Some("int4".to_string()),
            Some("int4multirange".to_string()),
            None
        ]
    );
}

#[test]
fn drop_table_is_planned() {
    match plan_ok("DROP TABLE t") {
        Statement::DropTable(d) => {
            assert_eq!(d.tables, vec!["t".to_string()]);
            assert!(!d.if_exists);
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("DROP TABLE IF EXISTS a, b") {
        Statement::DropTable(d) => {
            assert_eq!(d.tables, vec!["a".to_string(), "b".to_string()]);
            assert!(d.if_exists);
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // CASCADE is carried to the executor, which drops the dependants.
    assert!(matches!(
        plan_ok("DROP TABLE t CASCADE"),
        Statement::DropTable(d) if d.cascade
    ));
    // An index and a view are their own statements, never a table drop.
    assert!(matches!(
        plan_ok("DROP INDEX i, j"),
        Statement::DropIndex { names, if_exists: false } if names == ["i", "j"]
    ));
    assert!(matches!(
        plan_ok("DROP VIEW IF EXISTS v CASCADE"),
        Statement::DropView { names, if_exists: true, cascade: true } if names == ["v"]
    ));
}

/// Constant expressions, with the corners PostgreSQL gets surprising.
#[test]
fn constant_expressions_follow_postgres() {
    let cases: Vec<(&str, Bson)> = vec![
        ("SELECT 1+1", Bson::Int32(2)),
        ("SELECT 1-2", Bson::Int32(-1)),
        ("SELECT 2*3", Bson::Int32(6)),
        // Integer division TRUNCATES: 7/2 is 3, not 3.5.
        ("SELECT 7/2", Bson::Int32(3)),
        ("SELECT 7%2", Bson::Int32(1)),
        ("SELECT (1+2)*3", Bson::Int32(9)),
        ("SELECT -3", Bson::Int32(-3)),
        ("SELECT 'a'||'b'", Bson::String("ab".into())),
        // `||` coerces the non-text side.
        ("SELECT 'n='||1", Bson::String("n=1".into())),
        // NULL propagates through every operator.
        ("SELECT 1+NULL", Bson::Null),
        ("SELECT 1=1", Bson::Boolean(true)),
        ("SELECT 2<>2", Bson::Boolean(false)),
    ];
    for (sql, want) in cases {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => {
                assert_eq!(sc.columns[0].1, ConstCol::Value(want), "for {sql}")
            }
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
    let err = plan("SELECT 5/0", &lookup).expect_err("division by zero");
    assert_eq!(err.sqlstate(), "22012");
}

/// An expression's column type comes from the OPERATOR, not from the value.
///
/// `Describe` precedes `Bind`, so `SELECT $1 + 1` evaluates to NULL when the
/// type is decided. Reading the type off that NULL would call it `text`.
#[test]
fn an_expression_is_typed_by_its_operator() {
    match plan_with_params("SELECT $1 + 1", &lookup, &[Bson::Null]).unwrap() {
        Statement::SelectConstant(sc) => {
            assert_eq!(sc.columns[0].1, ConstCol::Value(Bson::Null));
            assert_eq!(sc.columns[0].2, "int4");
        }
        other => panic!("wrong statement: {other:?}"),
    }
    for (sql, want) in [("SELECT 'a'||'b'", "text"), ("SELECT 1<2", "bool")] {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => assert_eq!(sc.columns[0].2, want, "for {sql}"),
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

#[test]
fn session_settings_are_planned() {
    match plan_ok("SHOW client_encoding") {
        Statement::Show(n) => assert_eq!(n, "client_encoding"),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SET my.x = '7'") {
        Statement::Set { name, value } => {
            assert_eq!(name, "my.x");
            assert_eq!(value, "7");
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("RESET my.x") {
        Statement::Reset(n) => assert_eq!(n, "my.x"),
        other => panic!("wrong statement: {other:?}"),
    }
    // RESET ALL is an empty name rather than its own variant.
    match plan_ok("RESET ALL") {
        Statement::Reset(n) => assert!(n.is_empty()),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// The GUC functions resolve at EXECUTION, not while planning: the settings
/// live on the connection and the planner is stateless.
#[test]
fn guc_functions_defer_to_the_connection() {
    match plan_ok("SELECT current_setting('x')") {
        Statement::SelectConstant(sc) => assert_eq!(
            sc.columns[0].1,
            ConstCol::CurrentSetting {
                name: "x".into(),
                missing_ok: false
            }
        ),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SELECT current_setting('x', true)") {
        Statement::SelectConstant(sc) => assert_eq!(
            sc.columns[0].1,
            ConstCol::CurrentSetting {
                name: "x".into(),
                missing_ok: true
            }
        ),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SELECT set_config('a', 'b', false)") {
        Statement::SelectConstant(sc) => assert_eq!(
            sc.columns[0].1,
            ConstCol::SetConfig {
                name: "a".into(),
                value: Bson::String("b".into()),
                is_local: false,
            }
        ),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// `date` and `time` are stored as canonical TEXT -- the same representation
/// the Python server writes, because the two share one store.
#[test]
fn date_and_time_canonicalise() {
    let cases = [
        ("SELECT '2026-09-01'::date", "2026-09-01"),
        // PostgreSQL accepts several spellings and renders exactly one.
        ("SELECT '2026-9-1'::date", "2026-09-01"),
        ("SELECT '20260901'::date", "2026-09-01"),
        ("SELECT '12:34:56'::time", "12:34:56"),
        ("SELECT '12:34'::time", "12:34:00"),
        // A fraction keeps only the digits that matter.
        ("SELECT '12:34:56.5'::time", "12:34:56.5"),
        ("SELECT '12:34:56.000'::time", "12:34:56"),
    ];
    for (sql, want) in cases {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => assert_eq!(
                sc.columns[0].1,
                ConstCol::Value(Bson::String(want.into())),
                "for {sql}"
            ),
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

/// Malformed and impossible are DIFFERENT SQLSTATEs, probed on PG 14.
#[test]
fn bad_dates_distinguish_22007_from_22008() {
    // Not a date at all.
    for sql in ["SELECT 'not-a-date'::date", "SELECT 'xx:yy'::time"] {
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), "22007", "for {sql}");
    }
    // Well-formed, but naming a value that cannot exist.
    for sql in ["SELECT '2026-02-30'::date", "SELECT '25:00:00'::time"] {
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), "22008", "for {sql}");
    }
    // NULL survives every cast, including these.
    match plan_ok("SELECT NULL::date") {
        Statement::SelectConstant(sc) => assert_eq!(sc.columns[0].1, ConstCol::Value(Bson::Null)),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// `numeric` keeps its SCALE, which is part of the value rather than
/// formatting: PostgreSQL answers `'1.50'`, not `'1.5'`.
#[test]
fn numeric_preserves_scale() {
    for (sql, want) in [
        ("SELECT 1.5", "1.5"),
        ("SELECT 1.50", "1.50"),
        ("SELECT '0.1'::numeric", "0.1"),
        ("SELECT '-0.30'::numeric", "-0.30"),
        ("SELECT '2.5000000000000000'::numeric", "2.5000000000000000"),
    ] {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => {
                let ConstCol::Value(Bson::Decimal128(d)) = &sc.columns[0].1 else {
                    panic!("{sql} should be a Decimal128, got {:?}", sc.columns[0].1);
                };
                assert_eq!(d.to_string(), want, "for {sql}");
                // A decimal literal is `numeric` in PostgreSQL, not float8.
                assert_eq!(sc.columns[0].2, "numeric", "for {sql}");
            }
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

/// Beyond 34 significant digits a numeric is stored as the wide-numeric
/// document, exactly -- never rounded -- and comes back as the same text.
///
/// PostgreSQL's `numeric` is arbitrary precision and Decimal128 is not; a
/// 35-digit value used to be refused (22003), and one whose EXTRA digit was a
/// trailing zero was silently rounded by `Decimal128::from_str`
/// (`100000000000000000.00000000000000000` lost a place of scale). Probed on
/// PostgreSQL 16, 2026-09-09.
#[test]
fn numeric_wider_than_decimal128_is_stored_exactly() {
    let value = |sql: &str| match plan_ok(sql) {
        Statement::SelectConstant(sc) => match &sc.columns[0].1 {
            ConstCol::Value(v) => v.clone(),
            other => panic!("{sql} should be a value, got {other:?}"),
        },
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for (sql, want) in [
        (
            "SELECT '1.2345678901234567890123456789012345'::numeric",
            "1.2345678901234567890123456789012345",
        ),
        (
            "SELECT '999999999999999999.99999999999999999'::numeric",
            "999999999999999999.99999999999999999",
        ),
        (
            "SELECT '100000000000000000.00000000000000000'::numeric",
            "100000000000000000.00000000000000000",
        ),
        ("SELECT 1e40", "10000000000000000000000000000000000000000"),
        (
            "SELECT 1e40 + 0.5",
            "10000000000000000000000000000000000000000.5",
        ),
    ] {
        let v = value(sql);
        assert_eq!(numeric_text(&v).as_deref(), Some(want), "for {sql}");
    }
    assert_eq!(
        value("SELECT (1e40 + 0.5)::text"),
        Bson::String("10000000000000000000000000000000000000000.5".into())
    );
    // The wide form is the marker-key document; a value that fits stays a
    // Decimal128 (an integer with trailing zeros fits as `1E+40`).
    assert!(is_wide_numeric(&value(
        "SELECT '1.2345678901234567890123456789012345'::numeric"
    )));
    assert!(matches!(value("SELECT 1e40"), Bson::Decimal128(_)));
    // Not a number at all is a different code.
    let err = plan("SELECT 'x'::numeric", &lookup).expect_err("not numeric");
    assert_eq!(err.sqlstate(), "22P02");
    // Past PostgreSQL's own limits is its error, not a rounding.
    let err = plan("SELECT 1e131072", &lookup).expect_err("overflows numeric");
    assert_eq!(err.sqlstate(), "22003");
}

/// The canonical text rules, probed on PostgreSQL 16.
#[test]
fn numeric_canonical_text_matches_postgres() {
    for (input, want) in [
        ("0001.10", "1.10"),
        ("-0.0", "0.0"),
        ("-0.00e2", "0"),
        ("0.00e3", "0"),
        ("1.1e5", "110000"),
        ("1.1e-5", "0.000011"),
        ("100e-1", "10.0"),
        ("1.0e-3", "0.0010"),
        ("1.50e1", "15.0"),
        ("  12  ", "12"),
        ("1_000", "1000"),
        ("1_000.5", "1000.5"),
        ("+5", "5"),
        (".5", "0.5"),
        ("5.", "5"),
        ("nan", "NaN"),
        ("-inf", "-Infinity"),
        ("Infinity", "Infinity"),
    ] {
        assert_eq!(
            canonical_numeric_text(input).unwrap(),
            want,
            "for {input:?}"
        );
    }
    for bad in ["", "x", "1_", "_1", "1__0", "1e", "1.2.3", "--1"] {
        assert!(
            canonical_numeric_text(bad).is_err(),
            "{bad:?} should be invalid"
        );
    }
}

/// The sort key orders bytewise as the numbers order, across widths.
#[test]
fn numeric_sort_key_orders_like_the_numbers() {
    let texts = [
        "-Infinity",
        "-100000000000000000000000000000000000000",
        "-100",
        "-99.5",
        "-0.51",
        "-0.5",
        "-0.000000000000000000000000000000000000001",
        "0",
        "0.000000000000000000000000000000000000001",
        "0.5",
        "0.51",
        "99.5",
        "100",
        "100.0000000000000000000000000000000000001",
        "100000000000000000000000000000000000000",
        "Infinity",
        "NaN",
    ];
    let keys: Vec<String> = texts.iter().map(|t| numeric::numeric_sort_key(t)).collect();
    for w in keys.windows(2) {
        assert!(w[0] < w[1], "{} should sort before {}", w[0], w[1]);
    }
    // Scale is not part of the key: equal values share one key.
    assert_eq!(
        numeric::numeric_sort_key("1.50"),
        numeric::numeric_sort_key("1.5")
    );
    assert_eq!(
        numeric::numeric_sort_key("0.00"),
        numeric::numeric_sort_key("0")
    );
}

/// A wide constant lowers to an exact two-arm filter: the Decimal128 rows
/// compare against the constant's Decimal128 bracket, the wide rows against
/// the sort key.
#[test]
fn wide_numeric_where_lowers_to_bracket_and_key() {
    use numeric::{decimal128_bracket, Bracket};
    let def = TableDef::new(
        "w",
        vec![
            Column::new("id", "int4", true),
            Column::new("n", "numeric", false),
        ],
    );
    let lookup = |name: &str| (name == "w").then(|| def.clone());
    let filter = |sql: &str| match plan(sql, &lookup).expect("should plan") {
        Statement::Select(s) => s.filter,
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    // 35 digits: no Decimal128 equals it, so `=` has only the wide arm.
    let f = filter("SELECT id FROM w WHERE n = 1.2345678901234567890123456789012345");
    assert_eq!(
        f,
        doc! { "n": { "$gte": Document::new() }, "n.__numkey": { "$eq": numeric::numeric_sort_key("1.2345678901234567890123456789012345") } }
    );
    // `>` on a wide constant: every Decimal128 at or above the bracket's
    // upper neighbour, or a wide row above the key.
    let f = filter("SELECT id FROM w WHERE n > 1.2345678901234567890123456789012345");
    let Bracket::Between(lo, hi) =
        decimal128_bracket("1.2345678901234567890123456789012345").unwrap()
    else {
        panic!("35 digits should not be exact");
    };
    assert_eq!(lo.to_string(), "1.234567890123456789012345678901234");
    assert_eq!(hi.to_string(), "1.234567890123456789012345678901235");
    let nan = Bson::Decimal128("NaN".parse().unwrap());
    assert_eq!(
        f,
        doc! { "$or": [
            { "n": { "$gte": hi } },
            { "n": { "$gte": Document::new() }, "n.__numkey": { "$gt": numeric::numeric_sort_key("1.2345678901234567890123456789012345") } },
            { "n": &nan },
        ]}
    );
    // NaN sits ABOVE every number on PostgreSQL, where MQL's ranges exclude
    // it: `n < NaN` is every non-null, non-NaN row; `n > NaN` is no row.
    assert_eq!(
        filter("SELECT id FROM w WHERE n < 'NaN'::numeric"),
        doc! { "$and": [ { "n": { "$ne": &nan } }, { "n": { "$ne": Bson::Null } } ] }
    );
    assert_eq!(
        filter("SELECT id FROM w WHERE n > 'NaN'::numeric"),
        doc! { "n": { "$in": [] } }
    );
    assert_eq!(
        filter("SELECT id FROM w WHERE n >= 'NaN'::numeric"),
        doc! { "n": &nan }
    );
    // A narrow constant on a numeric column still gets the wide arm, because
    // the column may hold wide rows.
    let f = filter("SELECT id FROM w WHERE n < 5");
    assert_eq!(
        f,
        doc! { "$or": [
            { "n": { "$lt": Bson::Decimal128("5".parse().unwrap()) } },
            { "n": { "$gte": Document::new() }, "n.__numkey": { "$lt": numeric::numeric_sort_key("5") } },
        ]}
    );
    // A non-numeric column is lowered as before.
    assert_eq!(filter("SELECT id FROM w WHERE id = 5"), doc! { "_id": 5 });
    // The bracket of a value that fits by VALUE but not by scale is exact.
    assert!(matches!(
        decimal128_bracket("1.0000000000000000000000000000000000000000").unwrap(),
        Bracket::Exact(_)
    ));
    // Beyond Decimal128's exponent range the bracket is the finite ceiling.
    let Bracket::Between(lo, hi) = decimal128_bracket(&format!("1{}", "0".repeat(7000))).unwrap()
    else {
        panic!("1e7000 is not a Decimal128");
    };
    assert_eq!(lo.to_string(), "9.999999999999999999999999999999999E+6144");
    assert_eq!(hi.to_string(), "Infinity");
}

/// The bracket CONTAINS its value: `below < v < above`, for every exponent
/// Decimal128 can reach -- including just above its floor. Truncating a
/// 35-digit value to 34 digits there pushes the exponent below -6176, and the
/// old fallback answered `(0, 1E-6176)`, a bracket that does not contain
/// `1.23…E-6150` at all, so a range filter on such a constant selected wrong
/// Decimal128 rows. Found porting this function to the Python server.
#[test]
fn wide_numeric_bracket_contains_its_value_down_to_the_exponent_floor() {
    use numeric::{
        canonical_numeric_text, compare_decimal_text, decimal128_bracket, plain_numeric_text,
        Bracket,
    };
    use std::cmp::Ordering;
    let mut checked = 0;
    for sign in ["", "-"] {
        for exp in (-6180..=-6100).chain(-40..=40).chain(6100..=6112) {
            let text = canonical_numeric_text(&format!(
                "{sign}1.2345678901234567890123456789012345E{exp}"
            ))
            .unwrap();
            let Bracket::Between(lo, hi) = decimal128_bracket(&text).unwrap() else {
                panic!("35 significant digits cannot be exact: {text}");
            };
            let (lo, hi) = (
                plain_numeric_text(&lo.to_string()),
                plain_numeric_text(&hi.to_string()),
            );
            let below =
                hi == "Infinity" || compare_decimal_text(&text, &hi) == Some(Ordering::Less);
            let above =
                lo == "-Infinity" || compare_decimal_text(&lo, &text) == Some(Ordering::Less);
            assert!(
                below && above,
                "E{exp}{sign}: bracket ({lo}, {hi}) does not contain the value"
            );
            checked += 1;
        }
    }
    assert_eq!(checked, 2 * (81 + 81 + 13));
    // Short values at and past the floor: exact where a Decimal128 holds the
    // value, else a bracket that still contains it.
    for text in [
        "1.5E-6176",
        "1.5E-6177",
        "1.5E-6180",
        "-1.5E-6177",
        "9E-6177",
    ] {
        let text = canonical_numeric_text(text).unwrap();
        match decimal128_bracket(&text).unwrap() {
            Bracket::Exact(d) => assert_eq!(
                compare_decimal_text(&plain_numeric_text(&d.to_string()), &text),
                Some(Ordering::Equal),
                "{text} bracketed exactly by a different value {d}"
            ),
            Bracket::Between(lo, hi) => {
                let (lo, hi) = (
                    plain_numeric_text(&lo.to_string()),
                    plain_numeric_text(&hi.to_string()),
                );
                assert_eq!(
                    compare_decimal_text(&lo, &text),
                    Some(Ordering::Less),
                    "{text}: lo {lo}"
                );
                assert_eq!(
                    compare_decimal_text(&text, &hi),
                    Some(Ordering::Less),
                    "{text}: hi {hi}"
                );
            }
        }
    }
}

/// Arithmetic on wide numerics is exact, with PostgreSQL's result scales
/// (probed on 16, 2026-09-09) -- including division, which used to be
/// refused.
#[test]
fn wide_numeric_arithmetic_is_exact() {
    let calc = |sql: &str| match plan_ok(sql) {
        Statement::SelectConstant(sc) => match &sc.columns[0].1 {
            ConstCol::Value(v) => {
                numeric::numeric_operand_text(v).unwrap_or_else(|| panic!("{sql}: {v:?}"))
            }
            other => panic!("{sql} should be a value, got {other:?}"),
        },
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for (sql, want) in [
        (
            "SELECT 99999999999999999999999999999999999 + 1",
            "100000000000000000000000000000000000",
        ),
        (
            "SELECT 1.2345678901234567890123456789012345 * 2",
            "2.4691357802469135780246913578024690",
        ),
        ("SELECT 1.50 / 3", "0.50000000000000000000"),
        ("SELECT 10.0 / 4", "2.5000000000000000"),
        ("SELECT 1 / 3.0", "0.33333333333333333333"),
        ("SELECT 2::numeric / 7", "0.28571428571428571429"),
        ("SELECT 0 / 3.0", "0.00000000000000000000"),
        ("SELECT 1000000 / 3.0", "333333.333333333333"),
        ("SELECT 1 / 8.0", "0.12500000000000000000"),
        ("SELECT 0.001 / 3", "0.00033333333333333333"),
        (
            "SELECT 123456789012345678901234567890123456789012345678901234567890 / 7",
            "17636684144620811271604938270017636684144620811271604938270",
        ),
        (
            "SELECT -1.2345678901234567890123456789012345",
            "-1.2345678901234567890123456789012345",
        ),
        (
            "SELECT abs(-1.2345678901234567890123456789012345)",
            "1.2345678901234567890123456789012345",
        ),
        (
            "SELECT round(1.2345678901234567890123456789012345, 2)",
            "1.23",
        ),
        ("SELECT 'NaN'::numeric + 1", "NaN"),
        ("SELECT 'Infinity'::numeric * 0", "NaN"),
        ("SELECT 'Infinity'::numeric * -2", "-Infinity"),
        ("SELECT 10 / 4", "2"),
    ] {
        assert_eq!(calc(sql), want, "for {sql}");
    }
    let err = plan("SELECT 1.5 / 0", &lookup).expect_err("division by zero");
    assert_eq!(err.sqlstate(), "22012");
    // Wide values compare exactly, across widths and against integers.
    use std::cmp::Ordering;
    let v = |t: &str| numeric_bson(t);
    assert_eq!(
        compare_constants(
            &v("100000000000000000000000000000000000000"),
            &v("100000000000000000000000000000000000000.0000000000000000000000000000001")
        ),
        Some(Ordering::Less)
    );
    assert_eq!(
        compare_constants(
            &v("1.0000000000000000000000000000000000000000"),
            &Bson::Int32(1)
        ),
        Some(Ordering::Equal)
    );
}

/// A datetime / interval ARRAY element renders as its scalar text, not as the
/// BSON value's Debug form. PostgreSQL 16: `array['2020-01-01 00:00:00.5'
/// ::timestamp]::text` is `{"2020-01-01 00:00:00.5"}`, `array['1 day'::
/// interval]::text` is `{"1 day"}`, `array['12:00'::time]::text` is
/// `{12:00:00}`. Before this the first two were `{"DateTime(2020-01-01
/// 0:00:00.5 +00:00:00)"}` and `{"Document({\"__ivl_mon\": ...})"}`.
#[test]
fn datetime_array_elements_render_as_their_scalar_text() {
    for (sql, want) in [
        (
            "SELECT ARRAY['2020-01-01 00:00:00.5'::timestamp]",
            "{\"2020-01-01 00:00:00.5\"}",
        ),
        ("SELECT ARRAY['1 day'::interval]", "{\"1 day\"}"),
        ("SELECT ARRAY['12:00'::time]", "{12:00:00}"),
        ("SELECT ARRAY['2020-01-01'::date]", "{2020-01-01}"),
    ] {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => {
                let ConstCol::Value(Bson::Array(items)) = &sc.columns[0].1 else {
                    panic!("{sql} should be an array, got {:?}", sc.columns[0].1);
                };
                assert_eq!(render_array(items), want, "for {sql}");
            }
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

/// The binary-wire helpers behind the datetime family, pinned to the bytes
/// PostgreSQL 16 sends (`binpin.py`, 2026-09-09): `date_send` is i32 days
/// since 2000-01-01 with the infinities at the i32 extremes and a BC date
/// counted back through the proleptic calendar; `timetz_send` is micros since
/// midnight plus the zone as seconds WEST of UTC; `timestamp_send` is i64
/// micros since 2000-01-01 with the infinities at the i64 extremes.
#[test]
fn datetime_binary_helpers_match_postgres() {
    assert_eq!(date_to_pg_days("2000-01-02"), Some(1));
    assert_eq!(date_to_pg_days("infinity"), Some(i32::MAX));
    assert_eq!(date_to_pg_days("-infinity"), Some(i32::MIN));
    assert_eq!(date_to_pg_days("0001-01-01 BC"), Some(-0x000b_2575)); // fff4da8b
    assert_eq!(date_to_pg_days("4713-01-01 BC"), Some(-0x0025_6833)); // ffda97cd
    assert_eq!(date_to_pg_days("not a date"), None);

    assert_eq!(
        timetz_to_pg_wire("12:00:00+05:30"),
        Some((43_200_000_000, -19_800))
    );
    assert_eq!(
        timetz_to_pg_wire("23:59:59.5-08"),
        Some((86_399_500_000, 28_800))
    );
    assert_eq!(timetz_to_pg_wire("12:00:00"), Some((43_200_000_000, 0)));

    assert_eq!(
        timestamp_text_to_pg_micros("2000-01-01 00:00:01"),
        Some(1_000_000)
    );
    // The values PostgreSQL sends in binary and psycopg's loader then refuses
    // ("timestamp too large" / "too small", hour 24): a wide year, a BC
    // timestamptz with its pass-through offset, and the end-of-day time.
    assert_eq!(
        timestamp_text_to_pg_micros("10000-01-01 12:00:00"),
        Some(0x0380_e715_a027_3000)
    );
    assert_eq!(
        timestamp_text_to_pg_micros("1000-01-01 12:00+00:00 BC"),
        Some(-0x0150_39e1_ac8b_1000)
    );
    assert_eq!(
        timestamp_text_to_pg_micros("2000-01-01 01:00:00+01"),
        Some(0)
    );
    assert_eq!(time_to_pg_micros("24:00:00"), Some(86_400_000_000));
    assert_eq!(time_to_pg_micros("24:00"), Some(86_400_000_000));
    assert_eq!(time_to_pg_micros("24:00:01"), None);
    assert_eq!(timestamp_text_to_pg_micros("infinity"), Some(i64::MAX));
    assert_eq!(timestamp_text_to_pg_micros("-infinity"), Some(i64::MIN));
    assert_eq!(
        timestamp_text_to_pg_micros("0001-01-01 00:00:00 BC"),
        Some(-0x00e0_39c2_e44e_e000) // ff1fc63d1bb12000
    );
    assert_eq!(timestamp_text_to_pg_micros("garbage"), None);
}

/// Array text form: `{...}`, nested, with the quoting PostgreSQL uses.
///
/// An element is quoted only when leaving it bare would change how the array
/// reads back — a comma, a brace, a space, a quote, a backslash, or the bare
/// word NULL (which would otherwise become a real NULL).
#[test]
fn array_renders_like_postgres() {
    for (sql, want) in [
        ("SELECT ARRAY[1,2,3]::int[]", "{1,2,3}"),
        ("SELECT '{}'::int[]", "{}"),
        ("SELECT '{{1,2},{3,4}}'::int[]", "{{1,2},{3,4}}"),
        ("SELECT ARRAY['a','b']::text[]", "{a,b}"),
        ("SELECT ARRAY['a b']::text[]", "{\"a b\"}"),
        ("SELECT ARRAY['a,b']::text[]", "{\"a,b\"}"),
        ("SELECT ARRAY['NULL']::text[]", "{\"NULL\"}"),
        ("SELECT '{a,NULL,b}'::text[]", "{a,NULL,b}"),
    ] {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => {
                let ConstCol::Value(v) = &sc.columns[0].1 else {
                    panic!("{sql} should be a value, got {:?}", sc.columns[0].1);
                };
                let Bson::Array(items) = v else {
                    panic!("{sql} should be an Array, got {v:?}");
                };
                assert_eq!(render_array(items), want, "for {sql}");
            }
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

/// Inside an array, NULL does NOT behave the way it does in scalar SQL.
///
/// Scalar `NULL = NULL` is NULL, so the obvious implementation — compare
/// elementwise through the scalar path — gets every one of these wrong. All
/// four rules were probed against a live PostgreSQL 14 rather than reasoned
/// out; see the matching cases in `tests/test_rust_pgserver_differential.py`.
#[test]
fn array_comparison_follows_postgres_null_rules() {
    for (sql, want) in [
        // Two NULLs are EQUAL inside an array.
        ("SELECT ARRAY[NULL]::text[] = ARRAY[NULL]::text[]", true),
        // A NULL sorts AFTER any non-NULL element.
        (
            "SELECT ARRAY['a',NULL]::text[] > ARRAY['a','z']::text[]",
            true,
        ),
        // A common prefix makes the SHORTER array the smaller one.
        ("SELECT ARRAY['a']::text[] < ARRAY['a','b']::text[]", true),
        ("SELECT '{}'::int[] < ARRAY[1]::int[]", true),
        // Ordinary elementwise comparison, for contrast.
        ("SELECT ARRAY[1,2]::int[] = ARRAY[1,2]::int[]", true),
        ("SELECT ARRAY[1,2]::int[] = ARRAY[1,3]::int[]", false),
        ("SELECT ARRAY[1,2]::int[] < ARRAY[1,3]::int[]", true),
        // The first differing element decides, not the length.
        ("SELECT ARRAY[2]::int[] > ARRAY[1,9,9]::int[]", true),
        ("SELECT ARRAY[1,2,3]::int[] <> ARRAY[1,2]::int[]", true),
    ] {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => {
                assert_eq!(
                    sc.columns[0].1,
                    ConstCol::Value(Bson::Boolean(want)),
                    "for {sql}"
                );
            }
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

/// `int[]` is a DIFFERENT declared type from `int`, and losing the brackets is
/// silent: libpg_query keeps the array-ness in `array_bounds`, not in the type
/// name, so reading only the name types an array column as its element type.
///
/// That mistake reads as harmless — until a cast target loses its brackets
/// too, at which point `%s::text[] = %s::text[]` degrades to comparing two
/// rendered STRINGS. That happens to give the right answer often enough to
/// look fine, which is why this is pinned here.
#[test]
fn array_type_keeps_its_brackets() {
    match plan_ok("CREATE TABLE t (id int PRIMARY KEY, xs int[], names text[])") {
        Statement::CreateTable(ct, _) => {
            let types: Vec<&str> = ct.columns.iter().map(|c| c.pg_type.as_str()).collect();
            assert_eq!(types, vec!["int4", "int4[]", "text[]"]);
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// Splitting a multi-command string goes through the PARSER, not a scan for
/// `;`, so a semicolon inside a literal or a comment does not split the batch.
#[test]
fn split_statements_respects_quoting() {
    for (sql, want) in [
        ("select 1", vec!["select 1"]),
        ("select 1; select 2", vec!["select 1", " select 2"]),
        // A trailing or doubled semicolon produces no extra command.
        ("select 1;", vec!["select 1"]),
        ("select 1;;", vec!["select 1"]),
        (";", vec![]),
        ("", vec![]),
        // The semicolon here is DATA, not a separator.
        ("select 'a;b'", vec!["select 'a;b'"]),
        ("select 'a;b'; select 2", vec!["select 'a;b'", " select 2"]),
    ] {
        let got = split_statements(sql).expect("split");
        let want: Vec<String> = want.into_iter().map(|s| s.trim().to_string()).collect();
        assert_eq!(got, want, "for {sql:?}");
    }
}

/// A command its bytes show to be alone is not sent to the parser to be
/// split -- and where that shortcut answers, it is the parser's answer.
#[test]
fn a_lone_command_is_what_the_parser_would_split_off() {
    for sql in [
        "select 1",
        "  select 1  ",
        "select 1;",
        "select 1 ;  ",
        "select v from t where k = 5;",
        "select 'a' from t",
        "select \"a\" from t",
        "select $1",
        "selct 1",
    ] {
        let one = lone_command(sql).unwrap_or_else(|| panic!("{sql:?} is alone"));
        if let Ok(parts) = pg_query::split_with_parser(sql) {
            let parts: Vec<&str> = parts.into_iter().map(str::trim).collect();
            assert_eq!(parts, vec![one], "for {sql:?}");
        }
    }
    // Anything that could end a command, hide one, or be no command at all
    // is the parser's to split.
    for sql in [
        "",
        "  ",
        ";",
        "select 1;;",
        "select 1; select 2",
        "select 'a;b'",
        "select 'a';",
        "select \"a\";",
        "select $$a$$;",
        "-- nothing",
        "select 1 -- one",
        "/* nothing */",
        "select 1 /* one */",
    ] {
        assert_eq!(lone_command(sql), None, "for {sql:?}");
    }
}

/// A statement whose WITH writes is told apart from one whose WITH only
/// reads (RP-503): the first needs a transaction of its own, because its
/// item writes while it is planned.
#[test]
fn a_data_modifying_with_is_found_at_the_top_of_each_command() {
    for sql in [
        "with x as (delete from t returning id) select * from x",
        "WITH x AS (INSERT INTO t VALUES (1) RETURNING id) SELECT 1",
        "with x as (update t set n = 1 returning id) select nosuch from x",
        "with r as (select 1), x as (delete from t returning id) select 1",
        "with x as (delete from t returning id) insert into u select id from x",
        "insert into u with x as (delete from t returning id) select id from x",
        "with x as (delete from t returning id) update u set b = 1",
        "with x as (delete from t returning id) delete from u",
    ] {
        assert!(has_data_modifying_with(sql), "for {sql:?}");
    }
    for sql in [
        "select 1",
        "delete from t",
        "select 'with x as (delete from t returning id)'",
        "with x as (select 1) select * from x",
        "with recursive r(n) as (select 1 union all select n + 1 from r where n < 3) select * from r",
        "select * from t where name = 'without'",
        "selct with",
    ] {
        assert!(!has_data_modifying_with(sql), "for {sql:?}");
    }
}

/// The extended protocol takes ONE command: it has a single parameter list and
/// a single row description, which two commands cannot share. PostgreSQL says
/// so with 42601, not with "not supported".
#[test]
fn a_prepared_statement_refuses_several_commands() {
    let err = plan("select 1; select 2", &lookup).expect_err("two commands");
    assert_eq!(err.sqlstate(), "42601");
    assert_eq!(
        err.to_string(),
        "cannot insert multiple commands into a prepared statement"
    );
}

/// Casting to an integer uses TWO DIFFERENT rounding rules in PostgreSQL, and
/// using one for both is a wrong answer rather than a rounding preference.
///
/// numeric -> integer rounds half AWAY FROM ZERO; float -> integer rounds half
/// TO EVEN. Rust's `f64::round()` is the former, so it answered 3 for
/// `2.5::float8::int` where PostgreSQL answers 2. Measured on PostgreSQL 14.
#[test]
fn integer_casts_round_by_source_type() {
    for (sql, want) in [
        // numeric: half away from zero.
        ("SELECT 0.5::int", 1),
        ("SELECT 1.5::int", 2),
        ("SELECT 2.5::int", 3),
        ("SELECT 3.5::int", 4),
        ("SELECT -1.5::int", -2),
        ("SELECT -0.5::int", -1),
        ("SELECT 1.4::int", 1),
        // float8: half to even.
        ("SELECT 0.5::float8::int", 0),
        ("SELECT 1.5::float8::int", 2),
        ("SELECT 2.5::float8::int", 2),
        ("SELECT 3.5::float8::int", 4),
        ("SELECT -2.5::float8::int", -2),
    ] {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => {
                assert_eq!(
                    sc.columns[0].1,
                    ConstCol::Value(Bson::Int32(want)),
                    "for {sql}"
                );
            }
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

/// A `numeric` is rounded on its DIGITS, not through an f64.
///
/// Decimal128 carries up to 34 significant digits and an f64 has 15, so a big
/// value routed through a float would round twice and could land on a
/// different integer than PostgreSQL reports.
#[test]
fn numeric_to_integer_does_not_go_through_a_float() {
    // Exactly representable as i64, but NOT as f64.
    match plan_ok("SELECT '9007199254740993'::numeric::int8") {
        Statement::SelectConstant(sc) => {
            assert_eq!(
                sc.columns[0].1,
                ConstCol::Value(Bson::Int64(9_007_199_254_740_993))
            );
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // Too large for the target: an error, never a truncation.
    let err =
        plan("SELECT '12345678901234567890.5'::numeric::int8", &lookup).expect_err("out of range");
    assert_eq!(err.sqlstate(), "22003");
}

/// `pg_typeof` answers the DISPLAY name of the STATIC type.
#[test]
fn pg_typeof_reports_display_names() {
    for (sql, want) in [
        ("SELECT pg_typeof(1)", "integer"),
        ("SELECT pg_typeof(1::int8)", "bigint"),
        ("SELECT pg_typeof(1.5)", "numeric"),
        ("SELECT pg_typeof(1.5::float8)", "double precision"),
        ("SELECT pg_typeof('a'::varchar)", "character varying"),
        ("SELECT pg_typeof('a'::bpchar)", "character"),
        ("SELECT pg_typeof('12:00'::time)", "time without time zone"),
        ("SELECT pg_typeof(ARRAY[1,2])", "integer[]"),
        ("SELECT pg_typeof(ARRAY['a']::text[])", "text[]"),
        // Static, not read off the value: no value can report `unknown`.
        ("SELECT pg_typeof(null)", "unknown"),
        ("SELECT pg_typeof(1=1)", "boolean"),
    ] {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => {
                // A regtype VALUE now, rendered to its display name -- a plain
                // string could not also answer `::oid`. A type the catalog
                // cannot number (`unknown`) is still carried as its name.
                let rendered = match &sc.columns[0].1 {
                    ConstCol::Value(v) => match regtype_oid(v) {
                        Some(oid) => regtype_text(oid),
                        None => match v {
                            Bson::String(s) => s.clone(),
                            other => panic!("unexpected value for {sql}: {other:?}"),
                        },
                    },
                    other => panic!("not a value for {sql}: {other:?}"),
                };
                assert_eq!(rendered, want, "for {sql}");
                assert_eq!(sc.columns[0].2, "regtype", "for {sql}");
            }
            other => panic!("wrong statement for {sql}: {other:?}"),
        }
    }
}

/// `SET TimeZone` uses the POSIX sign, which is the REVERSE of the sign in a
/// timestamp literal: `SET TimeZone TO '+02:00'` means two hours WEST of
/// Greenwich and renders as `-02`, while `'12:00+02'` is two hours EAST.
///
/// Probed against PostgreSQL 14. Getting this backwards is invisible in UTC
/// and wrong by four hours everywhere else.
#[test]
fn set_timezone_uses_the_posix_sign() {
    let east = |secs: i32| chrono::FixedOffset::east_opt(secs).unwrap();
    for (value, want) in [
        ("+02:00", east(-2 * 3600)),
        ("-02:00", east(2 * 3600)),
        ("+05:30", east(-(5 * 3600 + 30 * 60))),
        // A bare NUMBER is hours EAST of UTC, unlike a POSIX string
        // (`set timezone = 2` shows `<+02>-02` on PostgreSQL 15).
        ("2", east(2 * 3600)),
    ] {
        match TimeZoneSetting::parse(value) {
            TimeZoneSetting::Fixed(off) => assert_eq!(off, want, "for {value}"),
            other => panic!("{value} should be a fixed offset, got {other:?}"),
        }
    }
    assert_eq!(TimeZoneSetting::parse("UTC"), TimeZoneSetting::Utc);
    assert_eq!(TimeZoneSetting::parse("gmt"), TimeZoneSetting::Utc);
    assert!(matches!(
        TimeZoneSetting::parse("Europe/Rome"),
        TimeZoneSetting::Named(_)
    ));
    // An unknown name falls back to UTC rather than failing: the setting is
    // applied when it is SET, and refusing a later query would be worse.
    assert_eq!(TimeZoneSetting::parse("Mars/Olympus"), TimeZoneSetting::Utc);
}

/// A named zone carries a DST rule, so the SAME wall-clock reading resolves to
/// different offsets in January and July. A fixed offset does not.
#[test]
fn a_named_zone_changes_offset_across_dst() {
    let rome = TimeZoneSetting::parse("Europe/Rome");
    let jan = "2026-01-01 12:00";
    let jul = "2026-07-01 12:00";
    let of = |t: &str, tz: &TimeZoneSetting| {
        let micros = super::parse_timestamptz(t, tz).expect("parses");
        super::render_timestamptz(micros, tz)
    };
    assert_eq!(of(jan, &rome), "2026-01-01 12:00:00+01");
    assert_eq!(of(jul, &rome), "2026-07-01 12:00:00+02");

    let fixed = TimeZoneSetting::parse("-02:00"); // POSIX: two hours EAST
    assert_eq!(of(jan, &fixed), "2026-01-01 12:00:00+02");
    assert_eq!(of(jul, &fixed), "2026-07-01 12:00:00+02");
}

/// An offset can carry MINUTES and SECONDS, and both must survive the round
/// trip. A comment here once claimed no zone in use carried seconds; psycopg's
/// own corpus contains `+01:02:03`.
#[test]
fn offsets_keep_their_minutes_and_seconds() {
    let utc = TimeZoneSetting::Utc;
    for (literal, want) in [
        ("2000-01-01 00:00+01:02:03", "1999-12-31 22:57:57+00"),
        ("2026-01-01 12:00+02", "2026-01-01 10:00:00+00"),
        ("2026-01-01 12:00+05:30", "2026-01-01 06:30:00+00"),
        ("2026-01-01 12:00Z", "2026-01-01 12:00:00+00"),
        ("2026-01-01 12:00-02", "2026-01-01 14:00:00+00"),
    ] {
        let micros = super::parse_timestamptz(literal, &utc).expect("parses");
        assert_eq!(
            super::render_timestamptz(micros, &utc),
            want,
            "for {literal}"
        );
    }
}

/// A `-` inside a DATE must not be mistaken for the start of an offset.
#[test]
fn a_dates_hyphen_is_not_an_offset() {
    let utc = TimeZoneSetting::Utc;
    let micros = super::parse_timestamptz("2026-01-01 12:00", &utc).expect("parses");
    assert_eq!(
        super::render_timestamptz(micros, &utc),
        "2026-01-01 12:00:00+00"
    );
    // A bare date has no time at all, so nothing that follows can be an offset.
    let micros = super::parse_timestamptz("2026-01-01", &utc).expect("parses");
    assert_eq!(
        super::render_timestamptz(micros, &utc),
        "2026-01-01 00:00:00+00"
    );
}

/// Interval literals in every shape PostgreSQL accepts, rendered back the way
/// it renders them. Each pair was measured against PostgreSQL 14.
#[test]
fn interval_literals_round_trip() {
    for (literal, want) in [
        ("1 day", "1 day"),
        ("1 day 02:03:04", "1 day 02:03:04"),
        ("1d 3h 4m 5.678s", "1 day 03:04:05.678"),
        ("1 year 2 months", "1 year 2 mons"),
        ("P1Y2M3D", "1 year 2 mons 3 days"),
        ("PT1H2M3S", "01:02:03"),
        ("1 mon -1 day", "1 mon -1 days"),
        ("1.5 days", "1 day 12:00:00"),
        ("1 week", "7 days"),
        ("12 mons", "1 year"),
        ("13 mons", "1 year 1 mon"),
        ("0", "00:00:00"),
        // An interval's time part may exceed 24 hours; it is not a clock.
        ("25:00:00", "25:00:00"),
        ("0.5 sec", "00:00:00.5"),
        ("500 ms", "00:00:00.5"),
        ("1000 us", "00:00:00.001"),
        ("2 hrs 30 mins", "02:30:00"),
        // Negative values pluralise, which reads like a typo and is what
        // PostgreSQL emits.
        ("-1 day", "-1 days"),
        ("-1 mon", "-1 mons"),
        ("-13 mons", "-1 years -1 mons"),
        ("-1.5 hours", "-01:30:00"),
        // Independent signs: a positive day and a negative time.
        ("1 day -02:03:04", "1 day -02:03:04"),
    ] {
        let iv = super::parse_interval(literal).unwrap_or_else(|e| panic!("{literal}: {e:?}"));
        assert_eq!(super::render_interval(&iv), want, "for {literal}");
    }
}

/// Stripping a plural `s` from a unit must not eat the unit itself.
///
/// `trim_end_matches('s')` turned `s` (seconds) into the empty string and `ms`
/// (milliseconds) into `m` (minutes) — a factor of sixty thousand, and silent.
#[test]
fn interval_units_survive_depluralisation() {
    let us = |lit: &str| super::parse_interval(lit).expect("parses").micros;
    assert_eq!(us("5s"), 5_000_000);
    assert_eq!(us("5 s"), 5_000_000);
    assert_eq!(us("5 secs"), 5_000_000);
    assert_eq!(us("5 ms"), 5_000);
    assert_eq!(us("5 m"), 5 * 60_000_000);
    assert_eq!(us("5 mins"), 5 * 60_000_000);
    assert_eq!(us("5 us"), 5);
}

/// Intervals compare FLATTENED — 30-day months, 24-hour days — even though
/// they are stored as three parts. Probed: `'1 mon' = '30 days'` is true.
#[test]
fn intervals_compare_flattened() {
    let iv = |s: &str| super::parse_interval(s).expect("parses").to_bson();
    use std::cmp::Ordering;
    assert_eq!(
        super::compare_constants(&iv("1 day"), &iv("24:00:00")),
        Some(Ordering::Equal)
    );
    assert_eq!(
        super::compare_constants(&iv("1 mon"), &iv("30 days")),
        Some(Ordering::Equal)
    );
    assert_eq!(
        super::compare_constants(&iv("1 day"), &iv("25:00:00")),
        Some(Ordering::Less)
    );
    assert_eq!(
        super::compare_constants(&iv("1 day"), &iv("1 hour")),
        Some(Ordering::Greater)
    );
}

/// Adding months CLAMPS to the end of the target month, and that is why an
/// interval cannot be flattened for arithmetic: January 31st plus one month is
/// February 28th, which no number of microseconds expresses.
#[test]
fn adding_months_clamps_to_the_month_end() {
    let at = |t: &str| super::parse_timestamp(t).expect("parses");
    let add = |t: &str, i: &str| {
        let iv = super::parse_interval(i).expect("parses");
        super::render_timestamp(super::add_interval_to_micros(at(t), &iv, 1).expect("in range"))
    };
    assert_eq!(add("2026-01-31 00:00:00", "1 mon"), "2026-02-28 00:00:00");
    assert_eq!(add("2026-01-31 00:00:00", "2 mons"), "2026-03-31 00:00:00");
    assert_eq!(add("2024-02-29 00:00:00", "1 year"), "2025-02-28 00:00:00");
    // Days and time are added AFTER the month shift, and are exact.
    assert_eq!(
        add("2026-01-01 00:00:00", "1d 3h 4m 5.678s"),
        "2026-01-02 03:04:05.678"
    );
}

/// Scaling an interval spills fractions DOWNWARD — months into days, days into
/// time — because a fraction of a month has no calendar meaning even though a
/// whole one does. `'1 mon' * 1.5` is `1 mon 15 days`, not `1.5 mons`.
#[test]
fn scaling_an_interval_spills_downward() {
    let scale = |lit: &str, op: &str, n: Bson| {
        let iv = super::parse_interval(lit).expect("parses").to_bson();
        let out = super::eval_binary(op, iv, n).expect("scales");
        super::render_interval(&Interval::from_bson(&out).expect("an interval"))
    };
    assert_eq!(scale("1 day", "*", Bson::Int32(2)), "2 days");
    assert_eq!(scale("1 day", "*", Bson::Double(0.5)), "12:00:00");
    assert_eq!(scale("1 mon", "*", Bson::Double(1.5)), "1 mon 15 days");
    assert_eq!(scale("1 year", "*", Bson::Double(0.5)), "6 mons");
    assert_eq!(scale("1 day", "/", Bson::Int32(2)), "12:00:00");
    assert_eq!(scale("1 mon 1 day", "*", Bson::Int32(2)), "2 mons 2 days");

    // Dividing by zero is an error, not an infinity.
    let iv = super::parse_interval("1 day").expect("parses").to_bson();
    let err = super::eval_binary("/", iv, Bson::Int32(0)).expect_err("div by zero");
    assert_eq!(err.sqlstate(), "22012");
}

/// `numeric` arithmetic is EXACT, and its result SCALE is part of the answer.
///
/// Measured on PostgreSQL 14: addition and subtraction take `max(s1, s2)`,
/// multiplication takes `s1 + s2`. So `1.50 + 1.5` is `3.00`, not `3.0`, and
/// `1.50 * 1.50` is `2.2500`. None of this survives a trip through an `f64`.
///
/// This is a REGRESSION test in the strict sense: when decimal literals became
/// `numeric` rather than floats, every one of these operators started refusing
/// outright — `1.5 + 1.5` was an error — and no test caught it.
#[test]
fn decimal_arithmetic_is_exact_and_keeps_its_scale() {
    let calc = |sql: &str| match plan_ok(sql) {
        Statement::SelectConstant(sc) => match &sc.columns[0].1 {
            ConstCol::Value(Bson::Decimal128(d)) => d.to_string(),
            other => panic!("{sql} should be a decimal, got {other:?}"),
        },
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for (sql, want) in [
        ("SELECT 1.5 + 1.5", "3.0"),
        ("SELECT 1.50 + 1.5", "3.00"),
        ("SELECT 1 + 1.5", "2.5"),
        ("SELECT 1.234 + 1.1", "2.334"),
        ("SELECT 2.00 - 1.0", "1.00"),
        ("SELECT 2.5 * 2", "5.0"),
        ("SELECT 2.5 * 2.0", "5.00"),
        ("SELECT 1.50 * 1.50", "2.2500"),
        ("SELECT 0.1 * 0.1", "0.01"),
        // The reason exactness matters at all.
        ("SELECT 0.1 + 0.2", "0.3"),
        ("SELECT -1.5", "-1.5"),
    ] {
        assert_eq!(calc(sql), want, "for {sql}");
    }
}

/// Decimals compare on their DIGITS, not through a float.
///
/// A `numeric` holds 34 significant digits and an `f64` holds about 15, so two
/// different 20-digit numbers are the SAME float. Scale is not part of
/// equality — `1.50 = 1.5` — but precision is.
#[test]
fn decimals_compare_exactly() {
    use std::cmp::Ordering;
    let d = |t: &str| Bson::Decimal128(t.parse().expect("a decimal"));
    assert_eq!(
        super::compare_constants(&d("1.50"), &d("1.5")),
        Some(Ordering::Equal)
    );
    assert_eq!(
        super::compare_constants(&d("0"), &d("-0")),
        Some(Ordering::Equal)
    );
    // Identical as f64, different as numerics.
    assert_eq!(
        super::compare_constants(&d("12345678901234567890.1"), &d("12345678901234567890.2")),
        Some(Ordering::Less)
    );
    assert_eq!(
        super::compare_constants(&d("-1.5"), &d("-1.4")),
        Some(Ordering::Less)
    );
    // A magnitude Decimal128 renders in exponent form (`-8.34184E-7`) is
    // still a number: the digit comparison used to see the `E` and give up,
    // which reached psycopg as "comparing numeric range bounds is not
    // supported yet" on any `numrange` with a small enough bound.
    assert_eq!(
        super::compare_constants(&d("-8.34184E-7"), &d("1")),
        Some(Ordering::Less)
    );
    assert_eq!(
        super::compare_constants(&d("1.5E+20"), &d("150000000000000000000")),
        Some(Ordering::Equal)
    );
    assert_eq!(
        super::compare_constants(&d("8.34184E-7"), &d("0.000000834184")),
        Some(Ordering::Equal)
    );
    assert_eq!(
        super::compare_constants(&d("8.34184E-7"), &d("0.000000834185")),
        Some(Ordering::Less)
    );
}

/// PostgreSQL gives NaN a place in a TOTAL order, which IEEE does not: NaN
/// equals itself and sorts ABOVE every number, infinity included.
///
/// `f64::partial_cmp` reports every NaN comparison as `None`, which this server
/// turned into "cannot compare" — an error where PostgreSQL has an answer.
#[test]
fn nan_sorts_above_everything_and_equals_itself() {
    use std::cmp::Ordering;
    let f = |v: f64| Bson::Double(v);
    assert_eq!(
        super::compare_constants(&f(f64::NAN), &f(f64::NAN)),
        Some(Ordering::Equal)
    );
    assert_eq!(
        super::compare_constants(&f(f64::NAN), &f(f64::INFINITY)),
        Some(Ordering::Greater)
    );
    assert_eq!(
        super::compare_constants(&f(f64::INFINITY), &f(1e308)),
        Some(Ordering::Greater)
    );
    assert_eq!(
        super::compare_constants(&f(f64::NEG_INFINITY), &f(-1e308)),
        Some(Ordering::Less)
    );
    // A decimal NaN follows the same rule.
    let d = |t: &str| Bson::Decimal128(t.parse().expect("a decimal"));
    assert_eq!(
        super::compare_constants(&d("NaN"), &d("NaN")),
        Some(Ordering::Equal)
    );
}

/// `json` keeps what it was given; `jsonb` normalises. Every pair measured
/// against PostgreSQL 14.
#[test]
fn jsonb_normalises_where_json_preserves() {
    let jsonb = |t: &str| {
        let v = crate::json::parse(t).expect("valid json");
        crate::json::render_jsonb(&v)
    };
    for (input, want) in [
        // Keys sort by BYTE LENGTH first, then bytewise — not lexicographically.
        (r#"{"bb":1,"a":2}"#, r#"{"a": 2, "bb": 1}"#),
        (r#"{"aa":1,"ab":2,"b":3}"#, r#"{"b": 3, "aa": 1, "ab": 2}"#),
        // `z` is one byte and `é` is two, so `z` sorts first.
        (r#"{"é":1,"z":2}"#, r#"{"z": 2, "é": 1}"#),
        // Bytewise, so uppercase precedes lowercase.
        (r#"{"b":1,"A":2}"#, r#"{"A": 2, "b": 1}"#),
        // The LAST of a duplicate pair wins.
        (r#"{"a":1, "a":2}"#, r#"{"a": 2}"#),
        // Whitespace is canonical, and nesting is normalised too.
        ("  {\"a\" : 1 }  ", r#"{"a": 1}"#),
        (r#"[1,  2,   3]"#, "[1, 2, 3]"),
        (
            r#"{"nested": {"z":1,"a":2}}"#,
            r#"{"nested": {"a": 2, "z": 1}}"#,
        ),
        (r#"{}"#, "{}"),
        (r#"[]"#, "[]"),
    ] {
        assert_eq!(jsonb(input), want, "for {input}");
    }
}

/// A `jsonb` number is a `numeric`, and prints the way one does.
///
/// So the exponent is expanded, but a trailing zero written in the literal
/// SURVIVES — it is the value's scale. Any parser that routes numbers through
/// an `f64` loses the second half.
#[test]
fn jsonb_numbers_print_as_numerics() {
    let jsonb = |t: &str| {
        let v = crate::json::parse(t).expect("valid json");
        crate::json::render_jsonb(&v)
    };
    for (input, want) in [
        (r#"{"x": 1.10}"#, r#"{"x": 1.10}"#),
        (r#"{"n":-1.5e10}"#, r#"{"n": -15000000000}"#),
        (r#"{"n":1e3}"#, r#"{"n": 1000}"#),
        (r#"{"n":1.5E-3}"#, r#"{"n": 0.0015}"#),
        (r#"{"n":0.0}"#, r#"{"n": 0.0}"#),
        (r#"{"n":100}"#, r#"{"n": 100}"#),
        (
            r#"{"big":123456789012345678901234567890}"#,
            r#"{"big": 123456789012345678901234567890}"#,
        ),
    ] {
        assert_eq!(jsonb(input), want, "for {input}");
    }
}

/// Malformed JSON is refused. `01` matters beyond JSON: it is the case that
/// showed parameter sniffing was making a value MORE acceptable than the
/// client wrote it.
#[test]
fn malformed_json_is_refused() {
    for bad in [
        "{bad}",
        r#"{"a":}"#,
        "[1,]",
        "01",
        r#"{"a":1} x"#,
        "",
        r#"{"a" 1}"#,
        "[1 2]",
        r#""unterminated"#,
        "{",
        "tru",
    ] {
        assert!(crate::json::parse(bad).is_err(), "{bad:?} should not parse");
    }
}

/// `\uXXXX` escapes, measured against PostgreSQL 16's `jsonb` input: a
/// surrogate PAIR is one character, either half alone is a 22P02, and
/// `\u0000` is the distinct 22P05 (it decodes, but to a NUL text cannot
/// hold). The `json` type keeps every escape verbatim, which the cast
/// handles by tolerating the last two errors.
#[test]
fn json_unicode_escapes_match_postgres() {
    use crate::json::{parse, Json, ParseError};
    assert_eq!(
        parse(r#""\ud83d\ude00""#),
        Ok(Json::Str("\u{1F600}".into()))
    );
    assert_eq!(parse(r#""\u00e9""#), Ok(Json::Str("\u{e9}".into())));
    assert_eq!(parse(r#""\u0041\u00000""#), Err(ParseError::NulEscape));
    assert_eq!(parse(r#""\u0000""#), Err(ParseError::NulEscape));
    for lone in [
        r#""\ud83d""#,
        r#""\ude00""#,
        r#""\ud83dx""#,
        r#""\ud83d\ud83d""#,
        r#"{"a":"\ud83d"}"#,
    ] {
        assert_eq!(parse(lone), Err(ParseError::UnpairedSurrogate), "{lone}");
    }
    assert_eq!(parse(r#""\u12g4""#), Err(ParseError::Syntax));
    assert_eq!(parse(r#""\u12""#), Err(ParseError::Syntax));

    let cast = |t: &str, lit: &str| match plan_ok(&format!("SELECT '{lit}'::{t}::text")) {
        Statement::SelectConstant(sc) => match &sc.columns[0].1 {
            ConstCol::Value(Bson::String(s)) => s.clone(),
            other => panic!("{lit} -> {other:?}"),
        },
        other => panic!("wrong statement for {lit}: {other:?}"),
    };
    assert_eq!(cast("jsonb", r#""\ud83d\ude00""#), "\"\u{1F600}\"");
    assert_eq!(cast("json", r#""\ud83d""#), r#""\ud83d""#);
    assert_eq!(cast("json", r#""\u0000""#), r#""\u0000""#);
    let err = plan(r#"SELECT '"\ud83d"'::jsonb"#, &lookup).unwrap_err();
    assert_eq!(err.sqlstate(), "22P02");
    assert_eq!(
        err.to_string(),
        "invalid input syntax for type json\nDetail: Unicode low surrogate must follow a \
         high surrogate.\nContext: JSON data, line 1: \"\\ud83d\""
    );
    let err = plan(r#"SELECT '"\u0000"'::jsonb"#, &lookup).unwrap_err();
    assert_eq!(err.sqlstate(), "22P05");
    assert_eq!(
        err.to_string(),
        "unsupported Unicode escape sequence\nDetail: \\u0000 cannot be converted to \
         text.\nContext: JSON data, line 1: \"\\u0000..."
    );
}

/// The scalar built-ins, every case measured against PostgreSQL 14.
///
/// Types are as much of the answer as values: `length` gives `int4`, `exp`
/// gives `float8`, `abs` gives back what it was handed. And the two rounding
/// families disagree — `round` on a `numeric` goes half AWAY FROM ZERO while on
/// a `float8` it goes half TO EVEN, the same split the integer casts have.
#[test]
fn scalar_builtins_match_postgres() {
    let calc = |sql: &str| match plan_ok(&format!("SELECT ({sql})::text")) {
        Statement::SelectConstant(sc) => match &sc.columns[0].1 {
            ConstCol::Value(Bson::String(s)) => s.clone(),
            ConstCol::Value(Bson::Null) => "NULL".to_string(),
            other => panic!("{sql} -> {other:?}"),
        },
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for (expr, want) in [
        // strings
        ("upper('aB')", "AB"),
        ("lower('Ab')", "ab"),
        ("initcap('ab cd')", "Ab Cd"),
        ("btrim('xxaxx','x')", "a"),
        ("substr('abcdef',2,3)", "bcd"),
        ("replace('abcabc','b','X')", "aXcaXc"),
        ("repeat('ab',3)", "ababab"),
        ("reverse('abc')", "cba"),
        // A negative count means "all but this many from the other end".
        ("left('abcde',-2)", "abc"),
        ("right('abcde',-2)", "cde"),
        ("split_part('a,b,c',',',2)", "b"),
        ("md5('a')", "0cc175b9c0f1b6a831c399e269772661"),
        // `length` counts CHARACTERS and `octet_length` counts BYTES; they
        // differ the moment the text stops being ASCII.
        ("length('héllo')", "5"),
        ("octet_length('héllo')", "6"),
        ("chr(233)", "é"),
        ("ascii('é')", "233"),
        ("strpos('abcabc','c')", "3"),
        ("strpos('abc','z')", "0"),
        // `concat` SKIPS nulls rather than propagating them.
        ("concat('a',null,'b')", "ab"),
        ("concat_ws('-','a',null,'b')", "a-b"),
        // numbers
        ("abs(-5.5)", "5.5"),
        ("sign(-3)", "-1"),
        ("ceil(-1.2)", "-1"),
        ("floor(-1.7)", "-2"),
        ("trunc(-1.9)", "-1"),
        ("round(1.234,2)", "1.23"),
        ("trunc(1.999,2)", "1.99"),
        ("div(7,3)", "2"),
        ("mod(-7,3)", "-1"),
        ("power(2,3)", "8"),
        ("log(100)", "2"),
        // numeric rounds half AWAY FROM ZERO...
        ("round(1.5)", "2"),
        ("round(2.5)", "3"),
        ("round(-1.5)", "-2"),
        // ...and float8 rounds half TO EVEN.
        ("round(1.5::float8)", "2"),
        ("round(2.5::float8)", "2"),
        // conditionals: greatest/least IGNORE nulls, unlike everything else
        ("greatest(1,2,3)", "3"),
        ("least(3,2,1)", "1"),
        ("greatest(1,null)", "1"),
        ("greatest(null,null)", "NULL"),
        ("coalesce(null,1)", "1"),
        ("coalesce(null,null)", "NULL"),
        ("nullif(1,1)", "NULL"),
        ("nullif(1,2)", "1"),
        // `div` is defined on numeric, so integer arguments coerce and the
        // answer is a numeric — not the int8 the arithmetic suggests.
        ("div(7,3)", "2"),
        ("sign(-2.5)", "-1"),
    ] {
        assert_eq!(calc(expr), want, "for {expr}");
    }
}

/// A simple CASE compares its argument to each WHEN with `=`, so an untyped
/// WHEN literal takes the argument's type (RP-433). Each answer measured on
/// PostgreSQL 15.19; every non-text one was 0A000 `comparing int32 with
/// string` before.
#[test]
fn simple_case_reads_an_untyped_when_as_its_argument_type() {
    let calc = |sql: &str| match plan_ok(sql) {
        Statement::SelectConstant(sc) => match &sc.columns[0].1 {
            ConstCol::Value(Bson::String(s)) => s.clone(),
            other => panic!("{sql} -> {other:?}"),
        },
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for sql in [
        "select case 1 when '1' then 'y' else 'n' end",
        "select case 1::int8 when '1' then 'y' else 'n' end",
        "select case 1.5 when '1.5' then 'y' else 'n' end",
        "select case true when 't' then 'y' else 'n' end",
        "select case interval '1 day' when '24 hours' then 'y' else 'n' end",
        "select case '1' when '1' then 'y' else 'n' end",
        "select case 1 when 2 then 'n' when '1' then 'y' end",
    ] {
        assert_eq!(calc(sql), "y", "for {sql}");
    }
    // A NULL argument matches no WHEN, its label typed all the same.
    assert_eq!(
        calc("select case null::int when '1' then 'y' else 'n' end"),
        "n"
    );
    // A label the argument type's input refuses is that input's 22P02.
    let err = plan_ok_err("select case 1 when 'x' then 'y' else 'n' end");
    assert!(
        err.to_string()
            .contains("invalid input syntax for type integer: \"x\""),
        "{err}"
    );
}

/// A simple CASE resolves `argument = WHEN` against `pg_operator`, so a
/// TYPED WHEN of another category has no operator: 42883 at the WHEN keyword
/// (RP-439), as `transformCaseExpr`'s `make_op` answers. Each measured on
/// PostgreSQL 15.19 (`position` there is this 0-based location plus one);
/// every one was 0A000 `comparing ... is not supported yet` before.
#[test]
fn simple_case_refuses_a_when_with_no_equality_to_its_argument() {
    for (sql, want, at) in [
        (
            "select case 1 when true then 1 end",
            "operator does not exist: integer = boolean",
            14,
        ),
        (
            "select case 'a'::text when 1 then 1 end",
            "operator does not exist: text = integer",
            22,
        ),
        // An untyped argument is coerced to text first.
        (
            "select case 'a' when 1 then 1 end",
            "operator does not exist: text = integer",
            16,
        ),
        // The first WHEN with no operator, in order.
        (
            "select case 1 when 2 then 1 when true then 2 end",
            "operator does not exist: integer = boolean",
            28,
        ),
        (
            "select case 1 when null::bool then 1 else 0 end",
            "operator does not exist: integer = boolean",
            14,
        ),
        (
            "select case true when 1 then 1 end",
            "operator does not exist: boolean = integer",
            17,
        ),
    ] {
        take_error_location();
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), "42883", "for {sql} (got {err})");
        assert!(err.to_string().contains(want), "for {sql}: {err}");
        assert_eq!(take_error_location(), Some(at), "for {sql}");
    }
    // Types an `=` joins still compare, across a category's members.
    for sql in [
        "select case 1::int2 when 1::int8 then 1 else 0 end",
        "select case 'x'::varchar when 'x'::text then 1 else 0 end",
        "select case 1::numeric when 1::float8 then 1 else 0 end",
        "select case 1 when null then 1 else 0 end",
    ] {
        assert!(analysed(sql).is_ok(), "{sql}: {:?}", analysed(sql).err());
    }
}

/// A built-in's RESULT TYPE is as much of the answer as its value.
///
/// `sign` answers `float8` even for an integer argument; `nullif` answers its
/// LEFT operand's type even when the result is NULL — and a NULL cannot report
/// a type, so reading it from the value gave `text` where PostgreSQL says
/// `int4`. A literal carries its type in its own node.
#[test]
fn scalar_builtins_report_postgres_result_types() {
    let ty = |sql: &str| match plan_ok(&format!("SELECT {sql}")) {
        Statement::SelectConstant(sc) => sc.columns[0].2.clone(),
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for (expr, want) in [
        ("length('abc')", "int4"),
        ("ascii('A')", "int4"),
        ("upper('a')", "text"),
        ("md5('a')", "text"),
        ("exp(1)", "float8"),
        ("sqrt(4)", "float8"),
        ("sign(-3)", "float8"),
        ("div(7,3)", "numeric"),
        ("starts_with('abc','ab')", "bool"),
        // NULL results still carry the type of what they came from.
        ("nullif(1,1)", "int4"),
        ("nullif(1.5,1.5)", "numeric"),
        ("nullif('a','a')", "text"),
    ] {
        assert_eq!(ty(expr), want, "for {expr}");
    }
}

/// A NULL argument gives a NULL answer for the propagating majority.
#[test]
fn scalar_builtins_propagate_null() {
    for expr in ["upper(null)", "length(null)", "abs(null)", "round(null)"] {
        match plan_ok(&format!("SELECT {expr}")) {
            Statement::SelectConstant(sc) => {
                assert_eq!(sc.columns[0].1, ConstCol::Value(Bson::Null), "for {expr}");
            }
            other => panic!("wrong statement for {expr}: {other:?}"),
        }
    }
}

/// A range over a DISCRETE element type has exactly one spelling.
///
/// PostgreSQL rewrites every bound to `[)`, so `'[1,5]'` is stored and printed
/// as `[1,6)` and `'(1,5)'` as `[2,5)`. Over a CONTINUOUS type there is no such
/// rewrite, because there is no "next" number to move a bound to — so
/// `'[1.0,2.0]'::numrange` stays inclusive.
///
/// Getting that split wrong makes two spellings of one range compare unequal.
#[test]
fn discrete_ranges_canonicalise_and_continuous_ones_do_not() {
    let render = |sql: &str, ty: &str| {
        let r = crate::range::from_text(sql, ty).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        crate::range::render(&r)
    };
    // int4range is discrete.
    assert_eq!(render("[1,5)", "int4range"), "[1,5)");
    assert_eq!(render("[1,5]", "int4range"), "[1,6)");
    assert_eq!(render("(1,5)", "int4range"), "[2,5)");
    assert_eq!(render("(1,5]", "int4range"), "[2,6)");
    // daterange steps by whole days.
    assert_eq!(
        render("[2026-01-01,2026-01-05]", "daterange"),
        "[2026-01-01,2026-01-06)"
    );
    // numrange is continuous: the bounds are left exactly as written.
    assert_eq!(render("[1.0,2.0]", "numrange"), "[1.0,2.0]");
    assert_eq!(render("(1.0,2.0)", "numrange"), "(1.0,2.0)");
    // An infinite bound prints as nothing at all.
    assert_eq!(render("(,5)", "int4range"), "(,5)");
    assert_eq!(render("[1,)", "int4range"), "[1,)");
    assert_eq!(render("(,)", "int4range"), "(,)");
    // A range that contains nothing IS empty, however it was written.
    assert_eq!(render("[1,1)", "int4range"), "empty");
    assert_eq!(render("empty", "int4range"), "empty");
}

/// Two spellings of one range are the same range, which is what
/// canonicalisation is for.
#[test]
fn equal_ranges_render_identically() {
    let render = |sql: &str, ty: &str| {
        crate::range::render(&crate::range::from_text(sql, ty).expect("valid"))
    };
    assert_eq!(render("[1,5]", "int4range"), render("[1,6)", "int4range"));
    assert_eq!(render("(0,5)", "int4range"), render("[1,5)", "int4range"));
}

/// A bound needs quoting when its text would be ambiguous inside the brackets.
/// A timestamp always does — it has a space in the middle.
#[test]
fn range_bounds_are_quoted_when_ambiguous() {
    let r = crate::range::from_text("[2026-01-01 00:00:00,2026-01-02 00:00:00)", "tsrange")
        .expect("valid");
    assert_eq!(
        crate::range::render(&r),
        "[\"2026-01-01 00:00:00\",\"2026-01-02 00:00:00\")"
    );
}

/// A crossed bound is a DATA error (22000), while a malformed literal is an
/// invalid-text one (22P02) and bad bound flags are a syntax error (42601).
/// Three different classes for three different mistakes.
#[test]
fn range_errors_carry_postgres_classes() {
    let crossed = crate::range::from_text("[5,1)", "int4range").expect_err("crossed");
    assert_eq!(crossed.sqlstate(), "22000");
    let malformed = crate::range::from_text("x", "int4range").expect_err("malformed");
    assert_eq!(malformed.sqlstate(), "22P02");
    let flags = crate::range::from_args(
        &[Bson::Int32(1), Bson::Int32(5), Bson::String("x".into())],
        "int4range",
        true,
    )
    .expect_err("bad flags");
    assert_eq!(flags.sqlstate(), "42601");

    // A literal NULL for the flags is a data error; the same NULL arriving
    // from a not-yet-bound parameter is not, because Describe runs before Bind.
    let null_literal = crate::range::from_args(
        &[Bson::Int32(1), Bson::Int32(5), Bson::Null],
        "int4range",
        true,
    )
    .expect_err("null flags");
    assert_eq!(null_literal.sqlstate(), "22000");
    assert!(crate::range::from_args(
        &[Bson::Int32(1), Bson::Int32(5), Bson::Null],
        "int4range",
        false,
    )
    .is_ok());
}

/// A multirange is a NORMALISED set of ranges: empties dropped, the rest
/// sorted, and any two that overlap **or merely touch** merged into one.
///
/// Adjacency is the part that is easy to miss. `{[1,5),[5,8)}` is `{[1,8)}`
/// because nothing lies between them, while `{[1,5),[6,8)}` stays two members
/// because 5 does. So the test is "does the next one start at or before this
/// one ends", not "do they overlap". Every case measured on PostgreSQL 14.
#[test]
fn multiranges_merge_what_touches() {
    let mr = |text: &str, ty: &str| {
        let members = crate::range::multirange_from_text(text, ty)
            .unwrap_or_else(|e| panic!("{text}: {e:?}"));
        crate::range::render_multirange(&members)
    };
    for (input, want) in [
        ("{[1,5)}", "{[1,5)}"),
        // sorted
        ("{[10,20),[1,5)}", "{[1,5),[10,20)}"),
        // overlapping
        ("{[1,5),[3,8)}", "{[1,8)}"),
        // touching, so merged
        ("{[1,5),[5,8)}", "{[1,8)}"),
        // a gap at 5, so kept apart
        ("{[1,5),[6,8)}", "{[1,5),[6,8)}"),
        // chains collapse
        ("{[1,2),[2,3),[3,4)}", "{[1,4)}"),
        // wholly contained
        ("{[1,5),[2,3)}", "{[1,5)}"),
        // empties are dropped, including all of them
        ("{}", "{}"),
        ("{empty}", "{}"),
        ("{[1,5),empty,[10,20)}", "{[1,5),[10,20)}"),
        // members canonicalise first, so this is [1,6)
        ("{[1,5]}", "{[1,6)}"),
        // infinite bounds
        ("{(,5)}", "{(,5)}"),
        ("{(,5),[10,)}", "{(,5),[10,)}"),
    ] {
        assert_eq!(mr(input, "int4multirange"), want, "for {input}");
    }
    // A CONTINUOUS element type has no adjacency by stepping, so touching
    // depends entirely on the bounds: `[2.0` closes the gap that `(2.0` leaves.
    assert_eq!(mr("{[1.0,2.0),[2.0,3.0)}", "nummultirange"), "{[1.0,3.0)}");
    assert_eq!(
        mr("{[1.0,2.0),(2.0,3.0)}", "nummultirange"),
        "{[1.0,2.0),(2.0,3.0)}"
    );
}

/// A multirange literal is split on brackets, not on every comma — its members
/// contain commas of their own.
#[test]
fn malformed_multiranges_are_refused() {
    for bad in ["{[1,5)", "{x}", "[1,5)", "{[1,5)},", "{{}}"] {
        assert!(
            crate::range::multirange_from_text(bad, "int4multirange").is_err(),
            "{bad:?} should not parse"
        );
    }
}

/// `generate_series` counts by its step, which may be negative — and a range
/// that runs the wrong way for its step is EMPTY rather than reversed.
#[test]
fn generate_series_counts_by_its_step() {
    let vals = |start: i64, stop: i64, step: i64| {
        crate::Series {
            start,
            stop,
            step,
            column: "generate_series".into(),
            int8: false,
        }
        .values()
        .collect::<Vec<i64>>()
    };
    assert_eq!(vals(1, 5, 1), vec![1, 2, 3, 4, 5]);
    assert_eq!(vals(1, 10, 3), vec![1, 4, 7, 10]);
    assert_eq!(vals(5, 1, -2), vec![5, 3, 1]);
    // Counting up towards a smaller stop produces nothing; it does not reverse.
    assert_eq!(vals(5, 1, 1), Vec::<i64>::new());
    assert_eq!(vals(1, 0, 1), Vec::<i64>::new());
    assert_eq!(vals(3, 3, 1), vec![3]);
    // A zero step never terminates, which is why PostgreSQL refuses it before
    // it gets this far.
    assert_eq!(vals(1, 5, 0), Vec::<i64>::new());
}

/// A zero step is `22023` — the argument is a number of the right shape whose
/// VALUE cannot work, which PostgreSQL separates from its generic data class.
#[test]
fn generate_series_rejects_a_zero_step() {
    let err = plan("SELECT * FROM generate_series(1,5,0)", &lookup).expect_err("zero step");
    assert_eq!(err.sqlstate(), "22023");
    assert_eq!(err.to_string(), "step size cannot equal zero");
}

/// The FROM item's alias renames the generated column, and a column alias
/// beats the table one.
#[test]
fn a_series_alias_renames_its_column() {
    let column = |sql: &str| match plan_ok(sql) {
        Statement::Select(sel) => {
            let series = sel.series.expect("a series");
            (series.column, sel.columns)
        }
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    let (col, out) = column("SELECT * FROM generate_series(1,3)");
    assert_eq!(col, "generate_series");
    assert_eq!(
        out,
        vec![("generate_series".to_string(), "generate_series".to_string())]
    );

    let (col, _) = column("SELECT * FROM generate_series(1,3) AS g");
    assert_eq!(col, "g");

    // `AS g(x)` — the COLUMN alias wins over the table alias.
    let (col, _) = column("SELECT * FROM generate_series(1,3) AS g(x)");
    assert_eq!(col, "x");
}

/// A WHERE clause over a generated source becomes the series' filter (it
/// used to be refused with `0A000`; PostgreSQL 16 answers 3 rows here).
#[test]
fn a_where_over_a_series_filters_it() {
    let planned = plan(
        "SELECT * FROM generate_series(1,5) WHERE generate_series > 2",
        &lookup,
    )
    .expect("where over a series");
    match planned {
        Statement::Select(sel) => {
            assert!(sel.series.is_some());
            assert_eq!(sel.filter, bson::doc! { "generate_series": { "$gt": 2 } });
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// A WHERE over a series that does not lower to a filter -- an expression
/// over the column -- is a residual run per row, as over a table, not a
/// refusal (RP-703: `where f.x + 1 > 0` was 0A000, and a correlated
/// subquery there a 42883 naming the internal per-row call). A conjunct
/// that lowers stays the filter.
#[test]
fn a_where_over_a_series_that_does_not_lower_is_a_residual() {
    match plan_ok("SELECT x FROM generate_series(1,5) f(x) WHERE x % 2 = 0 AND x > 2") {
        Statement::Select(sel) => {
            assert!(sel.series.is_some());
            assert_eq!(sel.filter, bson::doc! { "x": { "$gt": 2 } });
            assert!(sel.residual.is_some(), "x % 2 = 0 runs per row");
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // An undefined column is still the error, not a silent residual.
    assert!(matches!(
        plan(
            "SELECT x FROM generate_series(1,5) f(x) WHERE y + 1 > 0",
            &lookup
        ),
        Err(Error::UndefinedColumn(_))
    ));
}

/// A set-returning function in the SELECT LIST of a FROM-less query is not a
/// constant: `select generate_series(1,3)` is three ROWS.
///
/// It is planned as an ordinary select over a generated source — the same shape
/// `FROM generate_series(...)` produces — so ORDER BY, LIMIT and OFFSET keep
/// working without a second implementation of any of them.
#[test]
fn a_set_returning_function_in_the_select_list_makes_rows() {
    match plan_ok("SELECT generate_series(1,3)") {
        Statement::Select(sel) => {
            let series = sel.series.expect("a series");
            assert_eq!(series.values().collect::<Vec<_>>(), [1, 2, 3]);
            assert_eq!(series.column, "generate_series");
            assert_eq!(
                sel.columns,
                vec![("generate_series".to_string(), "generate_series".to_string())]
            );
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // The alias renames the output column.
    match plan_ok("SELECT generate_series(1,3) AS g") {
        Statement::Select(sel) => {
            assert_eq!(sel.series.expect("a series").column, "g");
        }
        other => panic!("wrong statement: {other:?}"),
    }
    // ORDER BY and LIMIT come along.
    match plan_ok("SELECT generate_series(1,10) ORDER BY 1 DESC LIMIT 3") {
        Statement::Select(sel) => {
            assert_eq!(sel.limit, Some(3));
            assert_eq!(sel.order.len(), 1);
            assert!(!sel.order[0].ascending);
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// A set-returning function BESIDE another output column plans -- as a
/// LATERAL join over one row, which repeats the constant across the generated
/// rows as PostgreSQL does. Several run in LOCKSTEP -- a `ROWS FROM` of them
/// all -- and two inside ONE expression are refused by name.
#[test]
fn a_set_returning_function_beside_a_column_plans_and_several_run_in_lockstep() {
    plan("SELECT 1, generate_series(1,3)", &lookup).expect("srf beside a column");
    plan("SELECT unnest(ARRAY[1]), unnest(ARRAY[2])", &lookup).expect("two srfs");
    // Two in one expression run in lockstep too (PostgreSQL 15.19:
    // `generate_series(1,2) + generate_series(1,3)` is 2, 4, NULL).
    plan("SELECT unnest(ARRAY[1]) + unnest(ARRAY[2])", &lookup)
        .expect("two srfs in one expression");
}

#[test]
fn a_numeric_never_renders_in_exponent_notation() {
    // PostgreSQL's numeric output is always plain; Decimal128's is not, and
    // the difference reached the wire, `::text` and array elements alike.
    assert_eq!(plain_numeric_text("1.5E+20"), "150000000000000000000");
    assert_eq!(plain_numeric_text("2E+3"), "2000");
    assert_eq!(plain_numeric_text("1E-10"), "0.0000000001");
    assert_eq!(plain_numeric_text("1.5E-5"), "0.000015");
    assert_eq!(plain_numeric_text("-1.5E+3"), "-1500");
    // The scale is part of the value, so a plain rendering is left alone.
    assert_eq!(plain_numeric_text("1.50"), "1.50");
    assert_eq!(plain_numeric_text("0"), "0");
    // Non-finite values carry no exponent to expand.
    assert_eq!(plain_numeric_text("NaN"), "NaN");
    assert_eq!(plain_numeric_text("Infinity"), "Infinity");
    // Anything that is not a decimal at all is passed through untouched
    // rather than mangled into one.
    assert_eq!(plain_numeric_text("elephant"), "elephant");
}

/// The bounds of a series arrive as PARAMETERS far more often than as
/// literals, and an untyped parameter arrives as TEXT.
///
/// Every answer here was taken from PostgreSQL 14: a text bound is read as an
/// integer, a NULL bound makes an EMPTY series rather than an error, and a
/// `float8` bound matches no overload there -- this server used to truncate
/// one, which is a wrong answer where a real server refuses.
#[test]
fn a_series_reads_its_bounds_from_parameters() {
    let series = |params: &[Bson]| -> Series {
        match plan_with_params("SELECT * FROM generate_series(1, $1)", &lookup, params) {
            Ok(Statement::Select(sel)) => sel.series.expect("a series"),
            other => panic!("wrong statement: {other:?}"),
        }
    };
    assert_eq!(
        series(&[Bson::String("4".into())])
            .values()
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    // Whitespace around a bound is accepted, as PostgreSQL's integer parser is.
    assert_eq!(
        series(&[Bson::String(" 3 ".into())])
            .values()
            .collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    // A NULL bound: zero rows, not an error.
    assert_eq!(series(&[Bson::Null]).values().count(), 0);

    let err = plan_with_params(
        "SELECT * FROM generate_series(1, $1)",
        &lookup,
        &[Bson::String("x".into())],
    )
    .expect_err("not an integer");
    assert_eq!(err.sqlstate(), "22P02");
    assert_eq!(
        err.to_string(),
        "invalid input syntax for type integer: \"x\""
    );

    // There is no `generate_series(int, float8)` in PostgreSQL.
    let err = plan("SELECT * FROM generate_series(1, 3::float8)", &lookup)
        .expect_err("no float8 overload");
    assert_eq!(err.sqlstate(), "42883");
    assert_eq!(
        err.to_string(),
        "function generate_series(integer, double precision) does not exist"
    );
}

/// `CREATE TABLE IF NOT EXISTS` is a NO-OP on an existing table.
///
/// The flag has to reach the executor, which is the only place that knows
/// whether the table is there: a fixture that creates a table if it is missing
/// used to fail the second time a session ran it.
#[test]
fn create_table_carries_if_not_exists() {
    match plan_ok("CREATE TABLE t (id int)") {
        Statement::CreateTable(_, if_not_exists) => assert!(!if_not_exists),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("CREATE TABLE IF NOT EXISTS t (id int)") {
        Statement::CreateTable(_, if_not_exists) => assert!(if_not_exists),
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn end_of_day_time_is_accepted_and_rendered_verbatim() {
    // PostgreSQL accepts 24:00:00 as a valid `time` and renders it back
    // verbatim; only the all-zero forms qualify.
    for input in ["24:00", "24:00:00", "24:00:00.000000"] {
        assert_eq!(
            super::parse_time(input).expect("valid"),
            "24:00:00",
            "{input}"
        );
    }
    // Anything past the end-of-day instant is out of range.
    for input in ["24:00:01", "24:00:00.1", "24:01", "25:00"] {
        assert!(super::parse_time(input).is_err(), "{input}");
    }
}

#[test]
fn epoch_literal_parses_on_date() {
    assert_eq!(super::parse_date("epoch").expect("valid"), "1970-01-01");
    assert_eq!(super::parse_date("EPOCH").expect("valid"), "1970-01-01");
}

#[test]
fn date_pg_text_covers_bc_and_wide_years() {
    use chrono::NaiveDate;
    assert_eq!(
        super::render_date_pg(NaiveDate::from_ymd_opt(2000, 1, 6).unwrap()),
        "2000-01-06"
    );
    // Year 0 in the proleptic calendar is 1 BC in PostgreSQL's rendering.
    assert_eq!(
        super::render_date_pg(NaiveDate::from_ymd_opt(0, 12, 31).unwrap()),
        "0001-12-31 BC"
    );
    assert_eq!(
        super::render_date_pg(NaiveDate::from_ymd_opt(10000, 1, 1).unwrap()),
        "10000-01-01"
    );
}

#[test]
fn datetime_arith_type_maps_the_operand_combinations() {
    let t = |op, l, r| super::datetime_arith_type(op, l, r);
    assert_eq!(t("+", "date", "int4"), Some("date"));
    assert_eq!(t("+", "int4", "date"), Some("date"));
    assert_eq!(t("-", "date", "date"), Some("int4"));
    assert_eq!(t("+", "timestamp", "interval"), Some("timestamp"));
    assert_eq!(t("+", "timestamptz", "interval"), Some("timestamptz"));
    assert_eq!(t("+", "interval", "interval"), Some("interval"));
    assert_eq!(t("*", "interval", "int4"), Some("interval"));
    assert_eq!(t("*", "numeric", "interval"), Some("interval"));
    assert_eq!(
        t("+", "timestamp with time zone", "interval"),
        Some("timestamptz")
    );
    // Not a datetime combination.
    assert_eq!(t("+", "int4", "int4"), None);
    assert_eq!(t("/", "int4", "interval"), None);
}

// -- constraints: names and shapes measured on PostgreSQL 16 (2026-09-09) --

#[test]
fn create_table_records_not_null_check_and_foreign_key_constraints() {
    let sql = "CREATE TEMP TABLE nm_t (a int not null, b serial, c int check (c > 0), \
               x int, check (a < b), check (x > 0), check (b*2 > a + c), \
               z int references t on delete cascade, \
               w int constraint fkw references t (id) deferrable initially deferred, \
               check (true))";
    let Statement::CreateTable(def, _) = plan_ok(sql) else {
        panic!("not a CREATE TABLE");
    };
    assert!(def.temp);
    assert!(!def.column("a").unwrap().nullable);
    assert!(!def.column("b").unwrap().nullable, "serial is NOT NULL");
    assert!(def.column("c").unwrap().nullable);
    let names: Vec<(&str, &str)> = def
        .check_constraints
        .iter()
        .map(|c| (c.name.as_str(), c.expression.as_str()))
        .collect();
    assert_eq!(
        names,
        vec![
            ("nm_t_c_check", "(c > 0)"),
            ("nm_t_check", "(a < b)"),
            ("nm_t_check1", "((b * 2) > (a + c))"),
            ("nm_t_check2", "true"),
            ("nm_t_x_check", "(x > 0)"),
        ]
    );
    let fks: Vec<_> = def
        .foreign_keys
        .iter()
        .map(|f| {
            (
                f.name.as_str(),
                f.columns.clone(),
                f.ref_table.as_str(),
                f.ref_columns.clone(),
                f.on_delete.as_deref(),
                f.deferrable,
                f.initially_deferred,
            )
        })
        .collect();
    assert_eq!(
        fks,
        vec![
            (
                "nm_t_z_fkey",
                vec!["z".to_string()],
                "t",
                vec![],
                Some("CASCADE"),
                false,
                false
            ),
            (
                "fkw",
                vec!["w".to_string()],
                "t",
                vec!["id".to_string()],
                None,
                true,
                true
            ),
        ]
    );
}

#[test]
fn create_table_self_referencing_foreign_key_resolves_to_the_pk() {
    let Statement::CreateTable(def, _) = plan_ok(
        "create table selfref (x serial primary key, y int references selfref (x) \
         deferrable initially deferred)",
    ) else {
        panic!("not a CREATE TABLE");
    };
    let fk = &def.foreign_keys[0];
    assert_eq!(fk.name, "selfref_y_fkey");
    assert_eq!(fk.ref_columns, vec!["x".to_string()]);
    assert!(fk.deferrable && fk.initially_deferred);
    let err = plan(
        "create table s2 (x int primary key, u int, y int references s2 (u))",
        &lookup,
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "42830");
    assert_eq!(
        err.to_string(),
        "there is no unique constraint matching given keys for referenced table \"s2\""
    );
}

#[test]
fn create_table_check_naming_a_missing_column_is_42703_at_create() {
    let err = plan("create table bad (a int, check (nope > 0))", &lookup).unwrap_err();
    assert_eq!(err.sqlstate(), "42703");
}

#[test]
fn check_expression_evaluates_false_true_and_null() {
    let def = t();
    let expr = plan_check_expression("(n > 0)", &def).unwrap();
    let row = |n: Bson| {
        let mut d = Document::new();
        d.insert("_id", 1);
        d.insert("n", n);
        d
    };
    assert_eq!(
        apply_row_expr(&expr, &row(Bson::Int32(1))).unwrap(),
        Bson::Boolean(true)
    );
    assert_eq!(
        apply_row_expr(&expr, &row(Bson::Int32(0))).unwrap(),
        Bson::Boolean(false)
    );
    assert_eq!(apply_row_expr(&expr, &row(Bson::Null)).unwrap(), Bson::Null);
}

#[test]
fn insert_with_untyped_parameters_takes_the_column_types() {
    // libpq's `PQprepare` with `nParams = 0` declares nothing; the values
    // still bind. Failed "there is no parameter $1" (2026-09-09).
    let stmt = plan_with_session_types(
        "insert into t values ($1, $2, $3)",
        &lookup,
        &[Bson::Int64(1), Bson::String("a".into()), Bson::Int64(2)],
        &[None, None, None],
        &TimeZoneSetting::default(),
    )
    .expect("should plan");
    match stmt {
        Statement::Insert(i) => assert_eq!(i.rows[0].get("_id"), Some(&Bson::Int32(1))),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// An assignment needs an assignment cast: a `text`-declared parameter into
/// an `int4` column is 42804 with PostgreSQL's hint, on INSERT and UPDATE
/// alike, while into `text` it stores and an `int8`-declared one into `int4`
/// stores too (measured on 16).
#[test]
fn assigning_a_text_typed_expression_to_a_non_text_column_is_42804() {
    let plan_typed = |sql: &str, types: &[Option<String>]| {
        plan_with_session_types(
            sql,
            &lookup,
            &[Bson::String("1".into())],
            types,
            &TimeZoneSetting::default(),
        )
    };
    let text = [Some("text".to_string())];
    for sql in ["insert into t (n) values ($1)", "update t set n = $1"] {
        let err = plan_typed(sql, &text).expect_err("should refuse");
        assert_eq!(err.sqlstate(), "42804");
        assert_eq!(
            err.to_string(),
            "column \"n\" is of type integer but expression is of type text"
        );
        assert_eq!(
            err.hint(),
            Some("You will need to rewrite or cast the expression.")
        );
    }
    let err = plan_ok_err("update t set n = '1'::varchar");
    assert_eq!(
        err.to_string(),
        "column \"n\" is of type integer but expression is of type character varying"
    );
    plan_typed("insert into t (name) values ($1)", &text).expect("text into text");
    plan_typed("insert into t (n) values ($1)", &[Some("int8".to_string())])
        .expect("bigint into integer");
    plan_typed("insert into t (n) values ($1)", &[None]).expect("untyped coerces");
}

/// An assigned operator expression has the type its operator fixes, and a
/// mismatch is refused while planning (RP-1839): a comparison is `boolean`,
/// `||` over a string column is `text`. Into a string column both store.
#[test]
fn an_assigned_operator_expression_is_typed_by_its_operator() {
    for (sql, from) in [
        ("update t set n = 1 > 0", "boolean"),
        ("insert into t (n) values (1 > 0)", "boolean"),
        ("update t set n = name || 'x'", "text"),
    ] {
        let err = plan_ok_err(sql);
        assert_eq!(err.sqlstate(), "42804", "{sql}");
        assert_eq!(
            err.to_string(),
            format!("column \"n\" is of type integer but expression is of type {from}"),
            "{sql}"
        );
    }
    plan("update t set name = name || 'x'", &lookup).expect("text into text");
    plan("update t set name = n || 'x'", &lookup).expect("integer || unknown is text");
}

fn plan_ok_err(sql: &str) -> Error {
    plan(sql, &lookup).expect_err("should refuse")
}

#[test]
fn max_param_number_sees_the_values_of_an_insert() {
    assert_eq!(max_param_number("insert into t values ($1, $2)"), 2);
    assert_eq!(
        max_param_number("insert into t values ($1, $2) returning id"),
        2
    );
    assert_eq!(max_param_number("insert into t (id) select $3"), 3);
    assert_eq!(max_param_number("update t set n = $2 where id = $1"), 2);
    assert_eq!(max_param_number("select '$9' -- $8"), 0);
}

#[test]
fn create_and_drop_database_plan() {
    match plan_ok("CREATE DATABASE mydb WITH OWNER = joe") {
        Statement::CreateDatabase { name, .. } => assert_eq!(name, "mydb"),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("DROP DATABASE IF EXISTS mydb") {
        Statement::DropDatabase {
            name,
            if_exists,
            force,
        } => {
            assert_eq!(name, "mydb");
            assert!(if_exists && !force);
        }
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("DROP DATABASE mydb WITH (FORCE)") {
        Statement::DropDatabase { force, .. } => assert!(force),
        other => panic!("wrong statement: {other:?}"),
    }
    match plan_ok("SELECT current_catalog AS c") {
        Statement::SelectConstant(sc) => assert_eq!(
            sc.columns[0],
            (
                "c".to_string(),
                ConstCol::CurrentDatabase,
                "name".to_string(),
                -1
            )
        ),
        other => panic!("wrong statement: {other:?}"),
    }
}

/// A type key keeps a quoted name's case with its quotes stripped, so a
/// key with a capital in it is a user type's (`Date`, from `"Date"`), never
/// the built-in it folds to; text a user wrote still folds (RP-1475).
#[test]
fn a_type_key_with_a_capital_is_no_built_in() {
    for key in ["Date", "Text", "INT4", "Date[]", "_Int4"] {
        assert_eq!(pgtypes::oid_of_name(key), None, "{key}");
    }
    assert_eq!(pgtypes::oid_of_name("date"), Some(1082));
    assert_eq!(pgtypes::oid_of_name("\"date\""), Some(1082));
    assert_eq!(pgtypes::oid_of_name("\"Date\""), None);
    assert_eq!(pgtypes::oid_of_type_text("Date"), Some(1082));
    assert_eq!(pgtypes::oid_of_type_text("INT4[]"), Some(1007));
    assert_eq!(pgtypes::oid_of_type_text("\"Date\""), None);
}

/// RP-911: a lookup of a `pg_catalog` type's name never reaches a user
/// type, since `pg_catalog` is searched first, so it is answered without
/// deriving the composite table the executor deferred. A key keeps a quoted
/// name's case (`"Text"` is `Text`), and that is still a user type.
#[test]
fn a_catalog_type_lookup_derives_no_deferred_composite_table() {
    for name in [
        "oid",
        "text[]",
        "\"char\"",
        "pg_node_tree",
        "_int4",
        "regproc",
    ] {
        assert!(
            pgtypes::is_catalog_type_name(name),
            "{name} is pg_catalog's"
        );
    }
    for name in ["Text", "mood", "\"int\"", "public.text"] {
        assert!(
            !pgtypes::is_catalog_type_name(name),
            "{name} is not pg_catalog's"
        );
    }
    let derived = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = std::rc::Rc::clone(&derived);
    let of = |n: &str| (n == "one").then(|| (67_100, vec![("b".into(), "text".into())]));
    defer_user_composites(
        move || {
            counter.set(counter.get() + 1);
            vec![("Text".into(), 67_101, vec![("a".into(), "int4".into())])]
        },
        FindType {
            by_name: Box::new(of),
            by_oid: Box::new(|o| (o == 67_100).then(|| "one".to_string())),
        },
    );
    // One type is found without listing the others.
    assert_eq!(user_composite_oid("one"), Some(67_100));
    assert_eq!(user_composite_name(67_100).as_deref(), Some("one"));
    assert_eq!(derived.get(), 0, "one type's lookup derived the table");
    for name in ["oid", "text[]", "\"char\"", "pg_node_tree"] {
        assert_eq!(user_composite_oid(name), None, "{name}");
    }
    assert_eq!(
        derived.get(),
        0,
        "a catalog type's lookup derived the table"
    );
    assert_eq!(user_composite_oid("\"Text\""), Some(67_101));
    assert_eq!(derived.get(), 1);
    set_user_composites(Vec::new());
}

/// The constraint texts and the comments are published as derivations the
/// planner runs at the first lookup (RP-911): a statement that asks for
/// neither derives neither, a lookup derives each once, and an error
/// published in place of the comments is still what a lookup raises.
#[test]
fn constraint_texts_and_comments_are_derived_at_the_first_lookup() {
    let texts = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = std::rc::Rc::clone(&texts);
    defer_constraint_defs(move || {
        counter.set(counter.get() + 1);
        vec![(90_001, "PRIMARY KEY (a)".into())]
    });
    let comments = std::rc::Rc::new(std::cell::Cell::new(0));
    let counter = std::rc::Rc::clone(&comments);
    defer_object_comments(move || {
        counter.set(counter.get() + 1);
        vec![(16_384, 0, "t".into()), (16_384, 1, "a".into())]
    });
    assert_eq!(
        (texts.get(), comments.get()),
        (0, 0),
        "publishing derives nothing"
    );
    let text = |oid: i64| {
        deferred::read(&CONSTRAINT_DEFS, |d| {
            d.iter().find(|(o, _)| *o == oid).map(|(_, t)| t.clone())
        })
    };
    assert_eq!(text(90_001).as_deref(), Some("PRIMARY KEY (a)"));
    assert_eq!(text(90_002), None);
    assert_eq!(texts.get(), 1, "derived once");
    assert_eq!(
        object_comment(16_384, 1).ok().flatten().as_deref(),
        Some("a")
    );
    assert_eq!(object_comment(16_384, 2).ok().flatten(), None);
    assert_eq!(comments.get(), 1, "derived once");
    set_object_comments(Err(Error::Unsupported("the comments".into())));
    assert!(
        object_comment(16_384, 0).is_err(),
        "the read's error is raised"
    );
    set_object_comments(Ok(Vec::new()));
    set_constraint_defs(Vec::new());
}

/// `to_regtype` resolves a user type's ARRAY -- `mood[]`, `rt1[]` for a
/// table's row type, or PostgreSQL's internal `_rt1` spelling -- to the
/// element's oid plus the array offset, and renders it back as `name[]`.
/// Measured on PostgreSQL 16: `to_regtype('_rt1')::text` is `rt1[]`; an
/// unknown element stays NULL.
#[test]
fn to_regtype_resolves_user_type_arrays() {
    set_user_types(vec![("mood".into(), 65_001, vec!["a".into()])]);
    set_user_composites(vec![(
        "rt1".into(),
        67_002,
        vec![("data".into(), "text".into())],
    )]);
    let regtype = |sql: &str| match plan_ok(sql) {
        Statement::SelectConstant(sc) => match &sc.columns[0].1 {
            ConstCol::Value(Bson::Null) => None,
            ConstCol::Value(v) => Some(regtype_text(regtype_oid(v).expect("a regtype"))),
            other => panic!("not a value for {sql}: {other:?}"),
        },
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for (sql, want) in [
        ("SELECT to_regtype('mood')", Some("mood")),
        ("SELECT to_regtype('mood[]')", Some("mood[]")),
        ("SELECT to_regtype('MOOD []')", Some("mood[]")),
        ("SELECT to_regtype('_mood')", Some("mood[]")),
        ("SELECT to_regtype('rt1')", Some("rt1")),
        ("SELECT to_regtype('rt1[]')", Some("rt1[]")),
        ("SELECT to_regtype('_rt1')", Some("rt1[]")),
        ("SELECT to_regtype('nope[]')", None),
        ("SELECT to_regtype('_nope')", None),
    ] {
        assert_eq!(regtype(sql).as_deref(), want, "for {sql}");
    }
    set_user_types(Vec::new());
    set_user_composites(Vec::new());
}

/// A bare type name is looked up as `TypenameGetTypid` walks the path: the
/// session's temporary schema first, so a temporary table's row type is
/// found by its bare name, its `_t` array spelling and `pg_temp.t`, and a
/// routine over it records the temporary schema's type; and a type prints
/// bare only when its bare name finds it, so the `public` type a temporary
/// one hides prints qualified. Measured on PostgreSQL 15.19 (RP-565,
/// RP-889).
#[test]
fn a_bare_type_name_searches_the_temporary_schema_first() {
    schemas::set_temp_schema(Some("pg_temp_7".into()));
    schemas::set_temp_namespace_made(true);
    let field = || vec![("a".to_string(), "int4".to_string())];
    set_user_composites(vec![
        ("pg_temp_7.tt".into(), 67_101, field()),
        ("hid".into(), 67_102, field()),
        ("pg_temp_7.hid".into(), 67_103, field()),
    ]);
    let regtype = |sql: &str| match plan_ok(sql) {
        Statement::SelectConstant(sc) => match &sc.columns[0].1 {
            ConstCol::Value(Bson::Null) => None,
            ConstCol::Value(v) => Some(regtype_text(regtype_oid(v).expect("a regtype"))),
            other => panic!("not a value for {sql}: {other:?}"),
        },
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for (sql, want) in [
        ("SELECT to_regtype('tt')", Some("tt")),
        ("SELECT to_regtype('_tt')", Some("tt[]")),
        ("SELECT to_regtype('tt[]')", Some("tt[]")),
        ("SELECT to_regtype('pg_temp.tt')", Some("tt")),
        ("SELECT to_regtype('hid')", Some("hid")),
        ("SELECT to_regtype('public.hid')", Some("public.hid")),
    ] {
        assert_eq!(regtype(sql).as_deref(), want, "for {sql}");
    }
    match plan_ok("CREATE FUNCTION f(tt, pg_temp.tt) RETURNS int LANGUAGE sql AS 'select 1'") {
        Statement::CreateUserFunction(def) => {
            let types: Vec<&str> = def.params.iter().map(|(_, t)| t.as_str()).collect();
            assert_eq!(types, ["pg_temp_7.tt", "pg_temp_7.tt"]);
        }
        other => panic!("wrong statement: {other:?}"),
    }
    set_user_composites(Vec::new());
    schemas::set_temp_namespace_made(false);
    schemas::set_temp_schema(None);
}

/// `CREATE TABLE ... AS query` carries the planned query and the table's
/// persistence, name list and `WITH [NO] DATA` -- the columns come from the
/// query's description at execution. Measured on PostgreSQL 16 (2026-09-09).
#[test]
fn create_table_as_carries_its_query() {
    match plan_ok("CREATE TEMP TABLE tt (a, b) AS SELECT 1, 'x'::text WITH NO DATA") {
        Statement::CreateTableAs {
            table,
            if_not_exists,
            temp,
            column_names,
            query,
            with_data,
            ..
        } => {
            assert_eq!(table, "tt");
            assert!(!if_not_exists);
            assert!(temp);
            assert_eq!(column_names, vec!["a".to_string(), "b".to_string()]);
            assert!(!with_data);
            assert!(matches!(*query, Statement::SelectConstant(_)));
        }
        other => panic!("{other:?}"),
    }
    match plan_ok("CREATE TABLE IF NOT EXISTS t2 AS (SELECT name FROM t)") {
        Statement::CreateTableAs {
            if_not_exists,
            temp,
            with_data,
            query,
            ..
        } => {
            assert!(if_not_exists);
            assert!(!temp);
            assert!(with_data);
            assert!(matches!(*query, Statement::Select(_)));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        plan("CREATE MATERIALIZED VIEW mv AS SELECT 1", &lookup),
        Ok(Statement::CreateTableAs {
            matview_sql: Some(_),
            ..
        })
    ));
}

/// A function in FROM is the row source: `select 'ok' from pg_sleep(0.5)`
/// names its column `?column?`, `select * from pg_listening_channels()` reads
/// the function's own column (one row per channel), and a column that is not
/// the function's is 42703. Measured on PostgreSQL 16 (2026-09-09).
#[test]
fn a_function_in_from_is_the_row_source() {
    match plan_ok("SELECT 'ok' FROM pg_sleep(0.5)") {
        Statement::SelectConstant(sc) => {
            assert_eq!(
                sc.source,
                Some(Box::new(ConstCol::Sleep(Bson::Double(0.5))))
            );
            assert_eq!(
                sc.columns,
                vec![(
                    "?column?".to_string(),
                    ConstCol::Value(Bson::String("ok".into())),
                    "text".to_string(),
                    -1
                )]
            );
        }
        other => panic!("{other:?}"),
    }
    match plan_ok("SELECT * FROM pg_listening_channels()") {
        Statement::SelectConstant(sc) => {
            assert_eq!(sc.source, Some(Box::new(ConstCol::ListeningChannels)));
            assert_eq!(
                sc.columns,
                vec![(
                    "pg_listening_channels".to_string(),
                    ConstCol::FromColumn,
                    "text".to_string(),
                    -1
                )]
            );
        }
        other => panic!("{other:?}"),
    }
    match plan_ok("SELECT ch FROM pg_listening_channels() ch") {
        Statement::SelectConstant(sc) => {
            assert_eq!(sc.columns[0].0, "ch");
            assert_eq!(sc.columns[0].1, ConstCol::FromColumn);
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        plan("SELECT nope FROM pg_sleep(0)", &lookup),
        Err(Error::UndefinedColumn(c)) if c == "nope"
    ));
}

/// An aggregate over an EXPRESSION reads a hidden per-row slot the executor
/// fills; the item's result type follows the expression, not the column.
#[test]
fn aggregates_over_expressions_read_a_hidden_slot() {
    match plan_ok("SELECT max(length(name)), sum(n * 2), count(*) FROM t") {
        Statement::Aggregate(a) => {
            assert_eq!(a.items[0].field.as_deref(), Some("__agg0"));
            assert!(a.items[0].expr.is_some());
            assert_eq!(a.items[0].source_type.as_deref(), Some("int4"));
            assert_eq!(a.items[1].field.as_deref(), Some("__agg1"));
            assert!(a.items[1].expr.is_some());
            assert!(a.items[2].expr.is_none());
        }
        other => panic!("{other:?}"),
    }
}

/// `now()` and `current_timestamp` are `timestamptz`, whatever the value
/// looks like on the wire.
#[test]
fn now_is_a_timestamptz() {
    for sql in ["SELECT now()", "SELECT current_timestamp"] {
        match plan_ok(sql) {
            Statement::SelectConstant(sc) => {
                assert_eq!(sc.columns[0].2, "timestamptz", "{sql}");
                assert!(matches!(sc.columns[0].1, ConstCol::Value(_)), "{sql}");
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(scalar::static_result_type("now"), "timestamptz");
}

/// PostgreSQL 16 describes `$1::int8 + $2::int8` as int8 (and `$1::int2 +
/// $2::int2` as int2): integer arithmetic types from its operands when the
/// values are still NULL placeholders, not from the int4 default.
#[test]
fn integer_arithmetic_over_casts_types_from_the_operands() {
    for (sql, want) in [
        ("SELECT $1::int8 + $2::int8 AS fld", "int8"),
        ("SELECT $1::int2 * $2::int2", "int2"),
        ("SELECT $1::int4 - $2::int8", "int8"),
        ("SELECT $1 + 1", "int4"),
    ] {
        match plan_with_params(sql, &lookup, &[Bson::Null, Bson::Null]).unwrap() {
            Statement::SelectConstant(sc) => assert_eq!(sc.columns[0].2, want, "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
}

/// `ALTER ROLE` / `ALTER USER` plan to the role they name and the options
/// given; whether the role exists is the executor's question.
#[test]
fn alter_role_names_its_role() {
    match plan_ok("ALTER USER \"ashesh\" PASSWORD 'x'") {
        Statement::AlterRole { name, options } => {
            assert_eq!(name, "ashesh");
            assert_eq!(options.password, Some(Some("x".into())));
            assert_eq!(options.login, None);
        }
        other => panic!("{other:?}"),
    }
    match plan_ok("ALTER ROLE ashesh WITH LOGIN PASSWORD NULL") {
        Statement::AlterRole { name, options } => {
            assert_eq!(name, "ashesh");
            assert_eq!(options.login, Some(true));
            assert_eq!(options.password, Some(None));
        }
        other => panic!("{other:?}"),
    }
}

/// `CREATE USER` is `CREATE ROLE` with LOGIN on; `NOLOGIN` and the other
/// attribute words set their flags; DROP takes several names and IF EXISTS.
#[test]
fn role_statements_plan() {
    match plan_ok("CREATE USER ashesh LOGIN PASSWORD 'psycopg2'") {
        Statement::CreateRole { name, options } => {
            assert_eq!(name, "ashesh");
            assert_eq!(options.login, Some(true));
            assert_eq!(options.password, Some(Some("psycopg2".into())));
        }
        other => panic!("{other:?}"),
    }
    match plan_ok("CREATE USER u2") {
        Statement::CreateRole { options, .. } => assert_eq!(options.login, Some(true)),
        other => panic!("{other:?}"),
    }
    match plan_ok("CREATE ROLE r1 SUPERUSER CREATEDB NOINHERIT CONNECTION LIMIT 5") {
        Statement::CreateRole { options, .. } => {
            assert_eq!(options.login, None);
            assert_eq!(options.superuser, Some(true));
            assert_eq!(options.createdb, Some(true));
            assert_eq!(options.inherit, Some(false));
            assert_eq!(options.connection_limit, Some(5));
        }
        other => panic!("{other:?}"),
    }
    match plan_ok("DROP USER IF EXISTS a, \"B\"") {
        Statement::DropRole { names, if_exists } => {
            assert_eq!(names, vec!["a".to_string(), "B".to_string()]);
            assert!(if_exists);
        }
        other => panic!("{other:?}"),
    }
}

/// `CREATE / DROP EXTENSION` carry the name and the IF [NOT] EXISTS flag.
#[test]
fn extension_statements_plan() {
    match plan_ok("CREATE EXTENSION IF NOT EXISTS hstore") {
        Statement::CreateExtension {
            name,
            if_not_exists,
            schema,
        } => {
            assert_eq!(name, "hstore");
            assert!(if_not_exists);
            assert_eq!(schema, None);
        }
        other => panic!("{other:?}"),
    }
    match plan_ok("CREATE EXTENSION citext WITH SCHEMA s VERSION '1.6'") {
        Statement::CreateExtension { schema, .. } => assert_eq!(schema.as_deref(), Some("s")),
        other => panic!("{other:?}"),
    }
    match plan_ok("DROP EXTENSION postgis CASCADE") {
        Statement::DropExtension {
            names,
            if_exists,
            cascade,
        } => {
            assert_eq!(names, vec!["postgis".to_string()]);
            assert!(!if_exists);
            assert!(cascade);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn arithmetic_over_a_numeric_aggregate_plans() {
    // The plan-time sample for a numeric aggregate slot was the TEXT "1", so
    // these answered 42883 "operator does not exist: integer - text".
    for q in [
        "SELECT - avg(23)",
        "SELECT avg(23) + 1",
        "SELECT 40 + avg(2) / count(*)",
        "SELECT - avg(CAST(NULL AS integer))",
    ] {
        assert!(plan(q, &|_| None).is_ok(), "{q}");
    }
}

// citext: measured against PostgreSQL 15 (citext 1.6) on 2026-10-02.

#[test]
fn citext_collation_compares_lowercased_bytes() {
    let r = collation::resolve(collation::CITEXT).unwrap();
    assert!(r.is_locale());
    assert!(!r.deterministic());
    let k = |s: &str| collation::sort_key(collation::CITEXT, s).unwrap();
    assert_eq!(k("Apple"), k("aPPLE"));
    assert_eq!(k("É"), k("é"));
    // `ß` lowercases to itself, so it is not `ss`.
    assert_ne!(k("ß"), k("SS"));
    // Byte order of the lowercased text: `_` (0x5f) sorts before `a`.
    assert!(k("_x") < k("Apple"));
    assert!(k("b") < k("BANANA"));
}

#[test]
fn a_collated_value_is_keyed_at_any_depth_of_an_array() {
    let k = |v: Bson| collation::keyed("und-x-icu", &v).unwrap();
    let text = |s: &str| Bson::String(s.into());
    let key = |s: &str| Bson::String(collation::sort_key("und-x-icu", s).unwrap());
    assert_eq!(k(text("A")), key("A"));
    assert_eq!(
        k(Bson::Array(vec![
            text("a"),
            Bson::Null,
            Bson::Array(vec![text("B")]),
        ])),
        Bson::Array(vec![key("a"), Bson::Null, Bson::Array(vec![key("B")])])
    );
    assert_eq!(k(Bson::Int32(3)), Bson::Int32(3));
}

/// A bound condition names the key's collation; byte order over a column of
/// no other collation is left as it is (RP-1228).
#[test]
fn a_bound_condition_compares_under_the_keys_collation() {
    let condition = |collation: Option<&str>| {
        let key = partitions::Key {
            columns: vec![partitions::KeyColumn {
                name: "t",
                expression: false,
                ty: "text",
                collation: collation.map(str::to_string),
                typmod: -1,
            }],
        };
        partitions::bound_condition(&key, &doc! {"kind": "list", "values": ["a"]}, &[])
    };
    assert_eq!(condition(None), "(t IN ('a'::text))");
    assert_eq!(condition(Some(collation::CITEXT)), "(t IN ('a'::text))");
    assert_eq!(
        condition(Some("und-x-icu")),
        "(t COLLATE \"und-x-icu\" IN ('a'::text))"
    );
}

#[test]
fn citext_column_collation_needs_the_extension() {
    let col = Column::new("name", "citext", false);
    set_installed_extensions(vec![]);
    assert_eq!(collation::column_collation(&col), None);
    set_installed_extensions(vec![("citext".into(), "public".into())]);
    assert_eq!(
        collation::column_collation(&col).as_deref(),
        Some(collation::CITEXT)
    );
    // A declared collation wins.
    let mut declared = Column::new("name", "citext", false);
    declared.extra.insert("collation", "C");
    assert_eq!(collation::column_collation(&declared).as_deref(), Some("C"));
    set_installed_extensions(vec![]);
}

#[test]
fn citext_internal_functions() {
    let call = |name: &str, args: &[Bson]| scalar::call(name, args).unwrap().unwrap();
    assert_eq!(
        call("__regex_quote", &[Bson::String("a.B*_1".into())]),
        Bson::String("a\\.B\\*_1".into())
    );
    assert_eq!(call("__regex_quote", &[Bson::Null]), Bson::Null);
    let keys = call(
        "__coll_keys",
        &[
            Bson::String(collation::CITEXT.into()),
            Bson::Array(vec![Bson::String("A".into()), Bson::Null]),
        ],
    );
    assert_eq!(
        keys,
        Bson::Array(vec![
            Bson::String(collation::sort_key(collation::CITEXT, "a").unwrap()),
            Bson::Null
        ])
    );
}

#[test]
fn a_using_clause_name_error_has_no_position() {
    // `transformFromClauseItem` matches USING names with no
    // `parser_errposition` (PostgreSQL 15.19, RP-481).
    for (sql, state, message) in [
        (
            "select * from fs join fe using (nosuch)",
            "42703",
            "column \"nosuch\" specified in USING clause does not exist in left table",
        ),
        (
            "select * from fs join fe using (c)",
            "42703",
            "column \"c\" specified in USING clause does not exist in right table",
        ),
        (
            "select * from (select 1 as a, 2 as a) l join fe using (a)",
            "42702",
            "common column name \"a\" appears more than once in left table",
        ),
        (
            "select * from fs join fe using (a, a)",
            "42701",
            "column name \"a\" appears more than once in USING clause",
        ),
    ] {
        take_error_location();
        assert_eq!(error_position(sql, state, message), None, "for {sql}");
    }
    // An unknown column elsewhere in the statement is still placed.
    take_error_location();
    assert_eq!(
        error_position(
            "select nosuch from fs join fe using (a)",
            "42703",
            "column \"nosuch\" does not exist"
        ),
        Some(8)
    );
}

/// A set operation's unmatched column types are placed at the right arm's
/// column in the query an `INSERT ... SELECT` writes, as in a plain query
/// (PostgreSQL 15.19 positions, RP-1050).
#[test]
fn a_set_operation_mismatch_under_insert_select_is_at_the_right_arm() {
    let msg = "UNION types ctp and record cannot be matched";
    for (sql, want) in [
        ("select (1,'x')::ctp union select row(2,'y')", 34),
        (
            "insert into tct(c) select (1,'x')::ctp union select row(2,'y')",
            53,
        ),
        (
            "insert into tct(c) (select (1,'x')::ctp union select row(2,'y'))",
            54,
        ),
        (
            "with w as (select 1) insert into tct(c) select (1,'x')::ctp union select row(2,'y')",
            74,
        ),
        (
            "insert into tct(c) with w as (select 1) select (1,'x')::ctp union select row(2,'y')",
            74,
        ),
    ] {
        take_error_location();
        assert_eq!(error_position(sql, "42804", msg), Some(want), "for {sql}");
    }
    take_error_location();
    assert_eq!(
        error_position(
            "insert into tct(c) select (1,'x')::ctp except select row(2,'y')",
            "42804",
            "EXCEPT types ctp and record cannot be matched",
        ),
        Some(54)
    );
}

#[test]
fn an_unterminated_literal_is_positioned_where_it_opens() {
    let at = |sql: &str, message: &str| error_position(sql, "42601", message);
    assert_eq!(
        at(
            "select 'abc",
            "unterminated quoted string at or near \"'abc\""
        ),
        Some(8)
    );
    assert_eq!(
        at(
            "  select 1, 'abc;",
            "unterminated quoted string at or near \"'abc;\""
        ),
        Some(13)
    );
    // Counted in characters, not bytes.
    assert_eq!(
        at(
            "select 'é', \"ab",
            "unterminated quoted identifier at or near \"\"ab\""
        ),
        Some(13)
    );
    assert_eq!(
        at(
            "select 1 /* open",
            "unterminated /* comment at or near \"/* open\""
        ),
        Some(10)
    );
    // A message that does not quote the end of this text: no guess.
    assert_eq!(
        at("select 1", "unterminated quoted string at or near \"'abc\""),
        None
    );
}

/// RP-040: PostgreSQL resolves `float8 = numeric`, either way round, as
/// `float8 = float8` (15.19). A filter that met a stored double with a
/// Decimal128 matched it only while the matcher compared the two by the
/// double's shortest decimal; compared exactly (mongod 8.2.11, RM-152),
/// `0.1` is not `Decimal128("0.1")`. So no lowered filter over a floating
/// column may hold a Decimal128, and a float against a numeric column, which
/// needs the column cast, is evaluated per row.
#[test]
fn float8_against_numeric_lowers_as_float8() {
    let def = || {
        TableDef::new(
            "p",
            vec![
                Column::new("id", "int4", true),
                Column::new("f", "float8", false),
                Column::new("n", "numeric", false),
                Column::new("r", "float4", false),
            ],
        )
    };
    let lookup = |name: &str| (name == "p").then(def);
    fn has_decimal(v: &Bson) -> bool {
        match v {
            Bson::Decimal128(_) => true,
            Bson::Document(d) => d.values().any(has_decimal),
            Bson::Array(a) => a.iter().any(has_decimal),
            _ => false,
        }
    }
    let lowered = |sql: &str| match plan(sql, &lookup).expect("should plan") {
        Statement::Select(s) => (Bson::Document(s.filter), s.residual.is_some()),
        other => panic!("wrong statement: {other:?}"),
    };
    for sql in [
        "select id from p where f = 0.1",
        "select id from p where f = 0.1::numeric",
        "select id from p where f in (0.1, 5)",
        "select id from p where f = any(array[0.1])",
        "select id from p where f between 0.05 and 0.2",
        "select id from p where r = 0.1",
    ] {
        let (filter, _) = lowered(sql);
        assert!(!has_decimal(&filter), "{sql}: {filter:?}");
    }
    for sql in [
        "select id from p where n = 0.1::float8",
        "select id from p where n = any(array[0.1::float8])",
    ] {
        let (_, residual) = lowered(sql);
        assert!(residual, "{sql} should be evaluated per row");
    }
}

/// `x IS [NOT] NULL` over a composite column tests its FIELDS
/// (`ExecEvalRowNull`: `row(1, null)` is neither), which no `{x: null}`
/// filter expresses, so it is evaluated per row (RP-534); over a scalar
/// column it stays a filter.
#[test]
fn composite_null_test_is_evaluated_per_row() {
    set_user_composites(vec![(
        "fs".into(),
        67_010,
        vec![("a".into(), "int4".into()), ("c".into(), "text".into())],
    )]);
    let def = || {
        TableDef::new(
            "fk",
            vec![
                Column::new("k", "fs", false),
                Column::new("r", "record", false),
                Column::new("n", "int4", false),
            ],
        )
    };
    let lookup = |name: &str| (name == "fk").then(def);
    let lowered = |sql: &str| match plan(sql, &lookup).expect("should plan") {
        Statement::Select(s) => (s.filter, s.residual.is_some()),
        other => panic!("wrong statement: {other:?}"),
    };
    for sql in [
        "select n from fk where k is null",
        "select n from fk where k is not null",
        "select n from fk where not (k is null)",
        "select n from fk where r is not null",
    ] {
        let (filter, residual) = lowered(sql);
        assert!(residual, "{sql} should be evaluated per row: {filter:?}");
    }
    let (filter, residual) = lowered("select n from fk where n is null");
    assert!(!residual, "a scalar null test is a filter: {filter:?}");
    assert_eq!(filter, doc! { "n": Bson::Null });
    set_user_composites(Vec::new());
}

/// A strict WHERE on a LEFT join's nullable side drops every
/// NULL-extended row, so the narrow path plans an inner join
/// (`reduce_outer_joins`, RP-365); `NOT col` is not strict and keeps the
/// join a LEFT one, which the narrow path refuses.
#[test]
fn left_join_reduced_by_a_strict_where_on_its_nullable_side() {
    let two = |name: &str| -> Option<TableDef> {
        matches!(name, "e" | "k").then(|| {
            TableDef::new(
                name,
                vec![
                    Column::new("a", "int4", false),
                    Column::new("b", "text", false),
                    Column::new("f", "bool", false),
                ],
            )
        })
    };
    let join_of = |sql: &str| match plan(sql, &two) {
        Ok(Statement::Select(s)) => s.join.map(|j| j.left_join),
        _ => None,
    };
    assert_eq!(
        join_of("select e.a from e left join k on e.b = k.b where k.a = 3"),
        Some(false)
    );
    assert_eq!(
        join_of("select e.a from e left join k on e.b = k.b where e.b = 'v1'"),
        Some(true)
    );
    assert_ne!(
        join_of("select e.a from e left join k on e.b = k.b where not k.f"),
        Some(false)
    );
}

/// The narrow join path reads each WHERE constant as its column's type, as
/// a one-table filter does: an untyped `'1'` against an `int4` column is the
/// integer. A type it does not compare as PostgreSQL does (`char(n)`, an
/// array) goes to the general join, whose filters resolve the operator
/// (RP-723, RP-724; the rows are in `pg_corpora/join_constants.sql`).
#[test]
fn a_narrow_join_reads_its_where_constants_as_the_columns_type() {
    let two = |name: &str| -> Option<TableDef> {
        matches!(name, "e" | "k").then(|| {
            TableDef::new(
                name,
                vec![
                    Column::new("a", "int4", false),
                    Column::new("c", "bpchar", false),
                    Column::new("t", "text[]", false),
                ],
            )
        })
    };
    let narrow = |sql: &str| match plan(sql, &two) {
        Ok(Statement::Select(s)) => s
            .join
            .map(|j| j.filter.iter().map(|p| p.value.clone()).collect::<Vec<_>>()),
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(
        narrow("select e.a from e join k on e.a = k.a where e.a = '1'"),
        Some(vec![Bson::Int32(1)])
    );
    for predicate in ["k.c = 'ab '::char(3)", "e.t = '{ab}'"] {
        assert_eq!(
            narrow(&format!(
                "select e.a from e join k on e.a = k.a where {predicate}"
            )),
            None,
            "{predicate}"
        );
    }
}

/// A join qual over two aliases of the same column name: each reference
/// reads its own side's row (RP-390).
#[test]
fn a_pair_expression_reads_each_sides_row() {
    let s = TableDef::new("s", vec![Column::new("a", "int4", false)]);
    let e = TableDef::new("e", vec![Column::new("a", "int4", false)]);
    let qual = plan_pair_expression("((s.a + 1) < e.a)", ("s", &s), ("e", &e)).unwrap();
    let pair = |o: i32, i: Option<i32>| {
        let mut d = Document::new();
        d.insert(format!("{PAIR_OUTER_PREFIX}{}", s.columns[0].field()), o);
        d.insert(
            format!("{PAIR_INNER_PREFIX}{}", e.columns[0].field()),
            i.map_or(Bson::Null, Bson::Int32),
        );
        apply_row_expr(&qual, &d).unwrap()
    };
    assert_eq!(pair(1, Some(3)), Bson::Boolean(true));
    assert_eq!(pair(2, Some(3)), Bson::Boolean(false));
    assert_eq!(pair(2, None), Bson::Null);
    // An unqualified column, or another alias, is refused.
    assert!(plan_pair_expression("(a < e.a)", ("s", &s), ("e", &e)).is_err());
    assert!(plan_pair_expression("(x.a < e.a)", ("s", &s), ("e", &e)).is_err());
}

/// A join qual over a char(n) column reads it blank-padded to its width,
/// as PostgreSQL stores it (RP-390).
#[test]
fn a_pair_expression_pads_a_char_n_column() {
    let mut b = Column::new("b", "bpchar", false);
    b.typmod = 8;
    let cc = TableDef::new("cc", vec![b]);
    let s = TableDef::new("s", vec![Column::new("c", "text", false)]);
    let qual = plan_pair_expression("(octet_length(cc.b) = 4)", ("cc", &cc), ("s", &s)).unwrap();
    let mut d = Document::new();
    d.insert(
        format!("{PAIR_OUTER_PREFIX}{}", cc.columns[0].field()),
        "ab",
    );
    d.insert(format!("{PAIR_INNER_PREFIX}{}", s.columns[0].field()), "x");
    assert_eq!(apply_row_expr(&qual, &d).unwrap(), Bson::Boolean(true));
}

/// A join qual over a chain of relations reads each alias's row under
/// its own prefix, and refuses an alias not in the chain (RP-390).
#[test]
fn a_relations_expression_reads_each_aliass_row() {
    let z = TableDef::new("z", vec![Column::new("a", "int4", false)]);
    let rels = [("z", "r0.", &z), ("z2", "r1.", &z), ("z3", "r2.", &z)];
    let qual = plan_relations_expression("((z.a < z2.a) and (z2.a < z3.a))", &rels).unwrap();
    let row = |a: i32, b: i32, c: i32| {
        let f = z.columns[0].field();
        let mut d = Document::new();
        d.insert(format!("r0.{f}"), a);
        d.insert(format!("r1.{f}"), b);
        d.insert(format!("r2.{f}"), c);
        apply_row_expr(&qual, &d).unwrap()
    };
    assert_eq!(row(1, 2, 3), Bson::Boolean(true));
    assert_eq!(row(1, 3, 2), Bson::Boolean(false));
    assert!(plan_relations_expression("(z.a < x.a)", &rels).is_err());
    assert!(plan_relations_expression("(z.a < 1)", &[("z", "a.", &z), ("z", "b.", &z)]).is_err());
}

/// EXPLAIN analyses its statement before it reads an option, as
/// `transformExplainStmt` runs before `ExplainQuery` (RP-419). Each answer
/// was measured on PostgreSQL 15.19.
#[test]
fn explain_refuses_what_parse_analysis_refuses() {
    for (sql, want) in [
        ("EXPLAIN SELECT * FROM t WHERE n = true", "42883"),
        (
            "EXPLAIN (COSTS OFF) SELECT * FROM t WHERE name = 1",
            "42883",
        ),
        ("EXPLAIN ANALYZE DELETE FROM t WHERE name = 1", "42883"),
        ("EXPLAIN UPDATE t SET n = 1 WHERE n = true", "42883"),
        ("EXPLAIN (BOGUS) SELECT * FROM t WHERE n = true", "42883"),
        (
            "EXPLAIN (FORMAT nope) SELECT * FROM t WHERE n = true",
            "42883",
        ),
        (
            "EXPLAIN SELECT n AS x, name AS x FROM t ORDER BY x",
            "42702",
        ),
        // An option's own error still precedes a planner-time one.
        ("EXPLAIN (BOGUS) SELECT 1/0", "42601"),
    ] {
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), want, "for {sql} (got {err})");
    }
}

#[test]
fn a_join_on_after_a_comma_item_is_type_checked_in_its_own_scope() {
    // RP-416: an ON sees only its join's two sides, so in `FROM e, s JOIN
    // k ON b = k.a` the bare `b` is `k.b` (text) -- `e.b` is not in view
    // -- and PostgreSQL 15.19 answers 42883 `text = integer`. Judged in
    // the whole FROM's scope, `b` read as ambiguous and the ON ran.
    let three = |name: &str| -> Option<TableDef> {
        let cols = match name {
            "e" => vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
            ],
            "s" => vec![
                Column::new("a", "int4", false),
                Column::new("c", "text", false),
            ],
            "k" => vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
                Column::new("bc", "int4", false),
            ],
            _ => return None,
        };
        Some(TableDef::new(name, cols))
    };
    // The server's entry point: `plan` alone runs no operator check.
    let run = |_: &Statement| -> Result<Vec<Vec<Bson>>> { Ok(Vec::new()) };
    let plan = |q: &str, lookup: &dyn Fn(&str) -> Option<TableDef>| {
        plan_with_subqueries(q, lookup, &[], &run)
    };
    for q in [
        "select * from e, s join k on b = k.a",
        "select * from s join k on b = k.a",
        "select * from e, (s join k on b = k.a) j",
        "select * from s join (e cross join k) on k.bc = s.c",
    ] {
        match plan(q, &three) {
            Err(Error::UndefinedFunction(m)) => {
                assert!(m.starts_with("operator does not exist: "), "{q}: {m}")
            }
            other => panic!("{q}: {other:?}"),
        }
    }
    // What must still plan: a well-typed ON after a comma item, and a
    // later join's ON over the sides an earlier join built.
    for q in [
        "select * from e, s join k on c = k.b",
        "select * from e, s join k on s.a = k.a",
        "select * from e join s on e.a = s.a join k on k.b = e.b",
    ] {
        assert!(plan(q, &three).is_ok(), "{q}: {:?}", plan(q, &three).err());
    }
}

#[test]
fn an_aliased_join_resolves_names_as_postgresql_does() {
    // RP-454: `(fs join fe using (a)) as j` names the join's columns and
    // hides its sides' names; `join ... using (a) as u` names the merged
    // column beside them. Each answer measured on PostgreSQL 15.19.
    let tables = |name: &str| -> Option<TableDef> {
        let cols = match name {
            "fe" => vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
            ],
            "fs" => vec![
                Column::new("a", "int4", false),
                Column::new("c", "text", false),
            ],
            _ => return None,
        };
        Some(TableDef::new(name, cols))
    };
    let run = |_: &Statement| -> Result<Vec<Vec<Bson>>> { Ok(Vec::new()) };
    let plan = |q: &str| plan_with_subqueries(q, &tables, &[], &run);
    for q in [
        "select u.a from fs join fe using (a) as u",
        "select u.*, fs.c, fe.b from fs join fe using (a) as u",
        "select j.a, j.c, j.b from (fs join fe using (a)) as j",
        "select j.x, y, b from (fs join fe using (a)) as j(x, y)",
        "select j.c from (fs join fe using (a)) as j join fe x on j.a = x.a",
        "select (select j.a from (fs join fe using (a)) as j limit 1)",
        "select (select fs.a from (fs join fe using (a)) as j) from fs",
    ] {
        assert!(plan(q).is_ok(), "{q}: {:?}", plan(q).err());
    }
    for (q, want) in [
        // A hidden side's name is an "invalid reference", not a missing one.
        ("select fs.a from (fs join fe using (a)) as j", "42P01"),
        (
            "select j.c from (fs join fe using (a)) as j join fe x on fs.a = x.a",
            "42P01",
        ),
        ("select u.c from fs join fe using (a) as u", "42703"),
        ("select u.a from (fs join fe using (a) as u) as x", "42P01"),
        ("select j.a from (fs join fe on fs.a = fe.a) as j", "42702"),
        ("select a from (fs join fe using (a)) as j(x)", "42703"),
        (
            "select * from (fs join fe using (a)) as j(x, y, z, w)",
            "42P10",
        ),
        ("select * from fs join fe using (a) as fs", "42712"),
        (
            "select * from (fs join fe using (a)) as j where j.b = 1",
            "42883",
        ),
        // A nested USING join's merged column is visible in an enclosing ON.
        (
            "select * from fs join fe using (a) join fe x on a = x.a",
            "42702",
        ),
    ] {
        let err = plan(q).expect_err(q);
        assert_eq!(err.sqlstate(), want, "for {q} (got {err})");
    }
    // RP-469: a table the alias hides may be named again beside it; each
    // leaf of the name is keyed apart, so the two never share a key. RP-972:
    // a subquery or function of the name too.
    for q in [
        "select * from (fs join fe using (a)) as j, (select 2 as z) fs",
        "select * from (fs join fe using (a)) as j, generate_series(1, 2) fs",
        "select * from (fs join fe using (a)) as j, fs",
        "select * from fs, (fs join fe using (a)) as j",
        "select fs from (fs join fe using (a)) as j, fs",
    ] {
        let Ok(Statement::Select(s)) = plan(q) else {
            panic!("for {q}: not planned as a SELECT")
        };
        let cols: Vec<&String> = s.columns.iter().map(|(_, k)| k).collect();
        let distinct = cols.iter().enumerate().all(|(i, k)| !cols[..i].contains(k));
        assert!(distinct, "for {q}: shared keys {cols:?}");
    }
}

/// A statement planned as the server plans it, parse analysis first.
fn analysed(sql: &str) -> Result<Statement> {
    plan_with_subqueries(sql, &lookup, &[], &|_| Ok(Vec::new()))
}

#[test]
fn a_write_reads_the_ctes_of_its_own_with() {
    // `transformWithClause` puts a write's CTEs in scope for the whole
    // write, as a SELECT's (RP-432). Each of these was 42P01 `relation "c"
    // does not exist`.
    for q in [
        "with c as (select 1 as id) delete from t using c where t.id = c.id",
        "with c as (select 'x'::text as z) update t set n = 1 from c where t.name = c.z",
        "with c as (select 1 as id) update t set n = 1 where id in (select id from c)",
        "with c as (select 1 as id) delete from t where exists (select 1 from c where c.id = t.id)",
        "with c as (select 1 as id) insert into t (id) values ((select id from c))",
        "with recursive r(k) as (select 1 union all select k + 1 from r where k < 3) \
         delete from t where id in (select k from r)",
        "with c as (select 1 as id), d as (delete from t where id in (select id from c) \
         returning id) select * from d",
        "with c as (select 1 as id), d as (insert into t (id) select id from c returning id) \
         select * from d",
    ] {
        if let Err(e) = analysed(q) {
            panic!("{q}: {e}");
        }
    }
    // A CTE in USING exposes its columns to the unqualified-name check.
    let err = analysed("with c as (select name from t) delete from t using c where name = 'x'")
        .expect_err("ambiguous");
    assert_eq!(err.sqlstate(), "42702", "{err}");
}

#[test]
fn an_insert_query_and_every_cte_body_are_type_checked() {
    // `transformWithClause` analyses each CTE's query, used or not, and
    // `transformInsertStmt` its SELECT: an operator with no overload for its
    // operands is 42883 there as in a bare SELECT (RP-427). These planned,
    // and answered no rows.
    for q in [
        "insert into t select * from t where n = true",
        "with c as (select * from t where n = true) select * from c",
        "with c as (select * from t where n = true) select 1",
        "with c as (select name from t), d as (select * from c where name = 1) select 1",
        "with c as (select name as z from t) insert into t (name) select z from c where z = 1",
        "with c as (select * from t where n = true) update t set name = 'x'",
        "with c as (select * from t where n = true) delete from t",
        "with c as (update t set name = 'q' where n = true returning *) select * from c",
        "select * from t where exists (with c as (select 1 as x where t.n = true) select * from c)",
    ] {
        let err = analysed(q).expect_err(q).to_string();
        assert!(err.contains("operator does not exist"), "{q}: {err}");
    }
    // A CTE's own name, a shadowing CTE and a recursive one stay in view.
    for q in [
        "with recursive r(k) as (select 1 union all select k + 1 from r where k < 5) select * from r",
        "with t as (select 'x'::text as a) select * from t where a = 'y'",
        "with c as (select n from t) insert into t (n) select n from c where n > 8",
    ] {
        if let Err(e) = analysed(q) {
            assert!(!e.to_string().contains("operator does not exist"), "{q}: {e}");
        }
    }
}

#[test]
fn a_subquerys_join_on_may_name_the_outer_query() {
    // RP-430: an outer qualifier in a subquery's join ON makes it correlated,
    // as one in its WHERE does. The ON was not searched, so the subquery
    // planned uncorrelated and failed on `e` (42P01 or 42703).
    let three = |name: &str| -> Option<TableDef> {
        let cols = match name {
            "e" => vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
            ],
            "s" => vec![
                Column::new("a", "int4", false),
                Column::new("c", "text", false),
            ],
            "k" => vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
                Column::new("bc", "int4", false),
            ],
            _ => return None,
        };
        Some(TableDef::new(name, cols))
    };
    let run = |_: &Statement| -> Result<Vec<Vec<Bson>>> { Ok(Vec::new()) };
    for q in [
        "select * from e where exists (select 1 from s join k on s.a = k.a and k.b = e.b)",
        "select * from e where exists (select 1 from s join k on k.b = e.b)",
        "select * from e where e.a in (select s.a from s left join k on k.b = e.b)",
        "select * from e where exists (select 1 from s join (k join s s2 on s2.a = k.a and k.b = e.b) on s.a = k.a)",
        "select e.a, (select count(*) from s full join k on s.a = k.a and k.b = e.b) from e",
    ] {
        let planned = plan_with_subqueries(q, &three, &[], &run);
        assert!(planned.is_ok(), "{q}: {:?}", planned.err());
    }
    // A qualifier naming nothing, here or outside, is still 42P01.
    let err = plan_with_subqueries(
        "select * from e where exists (select 1 from s join k on k.b = nosuch.b)",
        &three,
        &[],
        &run,
    )
    .expect_err("an unknown qualifier");
    assert_eq!(err.sqlstate(), "42P01", "{err}");
}

#[test]
fn a_star_derived_table_is_type_checked() {
    // A FROM subquery or CTE written `select *` has its FROM items' column
    // types (`ExpandColumnRefStar`), renamed by an alias list, a USING join's
    // merged column listed once (RP-431). These planned, and answered no rows.
    for q in [
        "select * from (select * from t) s where n = true",
        "select * from (select t.* from t) s where name = 1",
        "select * from (select * from t) s(x, y, z) where z = true",
        "select * from (select id as k, * from t) s where name = 1",
        "with c as (select * from t) select * from c where n = true",
        "with c(x, y) as (select * from t) select * from c where y = 1",
        "select * from (select * from t join t u using (id)) s where id = true",
        "select * from (select * from (select * from t) u) s where n = true",
    ] {
        let err = analysed(q).expect_err(q).to_string();
        assert!(err.contains("operator does not exist"), "{q}: {err}");
    }
    // A name the expansion lists twice is ambiguous, never typed as either.
    for q in [
        "select * from (select * from t, t u) s where name = 1",
        "select * from (select *, * from t) s where name = 1",
        "select * from (select * from t) s where n = 5",
    ] {
        if let Err(e) = analysed(q) {
            assert!(
                !e.to_string().contains("operator does not exist"),
                "{q}: {e}"
            );
        }
    }
}

#[test]
fn a_join_on_may_hold_a_subquery() {
    // RP-438: a subquery in a join's ON is resolved as one in a WHERE is --
    // an uncorrelated one run once while planning, a correlated one per row.
    // The ON was not searched, so its SubLink reached the lowering, 0A000.
    let two = |name: &str| -> Option<TableDef> {
        let cols = match name {
            "s" => vec![
                Column::new("a", "int4", false),
                Column::new("c", "text", false),
            ],
            "k" => vec![
                Column::new("a", "int4", false),
                Column::new("b", "text", false),
                Column::new("bc", "int4", false),
            ],
            _ => return None,
        };
        Some(TableDef::new(name, cols))
    };
    let ran = std::cell::Cell::new(0);
    let run = |_: &Statement| -> Result<Vec<Vec<Bson>>> {
        ran.set(ran.get() + 1);
        Ok(vec![vec![Bson::String("p".into())]])
    };
    for q in [
        "select * from s join k on s.a = k.a and k.b = (select 'p'::text)",
        "select * from s left join k on s.a = k.a and k.b = (select 'p'::text)",
        "select * from s full join k on s.a = k.a and k.a in (select 2)",
        "select * from s left join (k join k k2 on k2.a = k.a and k2.b = (select 'q')) on s.a = k.a",
    ] {
        ran.set(0);
        let planned = plan_with_subqueries(q, &two, &[], &run);
        assert!(planned.is_ok(), "{q}: {:?}", planned.err());
        assert_eq!(ran.get(), 1, "{q}: the subquery runs once, while planning");
    }
    // A correlated one is evaluated per row, not run while planning.
    ran.set(0);
    let q = "select * from s join k on s.a = k.a and k.bc = (select max(bc) from k k2 where k2.a = s.a)";
    let planned = plan_with_subqueries(q, &two, &[], &run);
    assert!(planned.is_ok(), "{q}: {:?}", planned.err());
    assert_eq!(ran.get(), 0, "{q}");
}

#[test]
fn an_exists_subquery_is_analysed_before_its_list_is_dropped() {
    // `transformSubLink` resolves every name in an EXISTS subquery's list,
    // ORDER BY and DISTINCT ON before `simplify_EXISTS_query` drops them
    // (RP-444): each of these planned, and answered, here. (The position
    // the client sees is pinned by tests/backlog/test_rp_fromless_analysis.py.)
    for sql in [
        "select exists (select nosuch)",
        "select exists (select nosuch from t)",
        "select exists (select abs(nosuch) from t)",
        "select exists (select t.id, nosuch from t)",
        "select exists (select 1 from t order by nosuch)",
        "select exists (select distinct on (nosuch) 1 from t)",
        // The one-table, one-equality shape rewritten to an IN.
        "select id from t where exists (select nosuch from t x where x.id = t.id)",
    ] {
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), "42703", "for {sql} (got {err})");
    }
    // Names the subquery's own table answers, an output column the ORDER
    // BY names, and a value never computed: the list is still dropped.
    for sql in [
        "select exists (select name from t)",
        "select exists (select t.n + id from t order by name)",
        "select exists (select id as x from t order by x)",
        "select exists (select 1/0)",
    ] {
        analysed(sql).expect("analysed clean");
        let parsed = pg_query::parse(sql).expect("parses");
        let Some(N::SelectStmt(outer)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|s| s.node.as_ref())
        else {
            panic!("a select");
        };
        let Some(N::ResTarget(rt)) = outer.target_list[0].node.as_ref() else {
            panic!("a target");
        };
        let Some(N::SubLink(sl)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) else {
            panic!("an EXISTS");
        };
        let Some(N::SelectStmt(sub)) = sl.subselect.as_deref().and_then(|q| q.node.as_ref()) else {
            panic!("its subquery");
        };
        assert!(
            exists_target_refs_to_analyse(sub, &lookup).is_empty(),
            "{sql}"
        );
    }
}

#[test]
fn a_star_with_no_from_has_no_tables_to_expand() {
    // `ExpandAllTables` with an empty range table (RP-446): 42601 at the
    // `*`, in its place in the target list, and in an EXISTS subquery's
    // list before the planner drops it. Each was 0A000 `this target is not
    // supported yet`, and the EXISTS answered `true`.
    for (sql, state, at) in [
        ("select *", "42601", 7),
        ("select *, nosuch", "42601", 7),
        ("select nosuch, *", "42703", 7),
        ("select * where nosuch", "42601", 7),
        ("select exists (select *)", "42601", 22),
        ("select exists (select 1, *)", "42601", 25),
        ("select exists (select nosuch, *)", "42703", 22),
    ] {
        take_error_location();
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), state, "for {sql} (got {err})");
        assert_eq!(take_error_location(), Some(at), "for {sql}");
    }
    // A qualified star is the qualifier's check, and a FROM gives the bare
    // one a table to expand.
    let err = analysed("select exists (select x.*)").expect_err("should refuse");
    assert_eq!(err.sqlstate(), "42P01", "got {err}");
    analysed("select exists (select * from t)").expect("a table to expand");
}

#[test]
fn a_column_reference_with_no_from_names_nothing() {
    // `transformColumnRef` over an empty range table (RP-441): 42703 for a
    // bare name, 42P01 for a qualified one, at the reference's own token,
    // in whichever clause it is. Each was 0A000 `ColumnRef is not
    // supported yet`, or planned with the ORDER BY / GROUP BY name ignored.
    for (sql, state, at) in [
        ("select 1 + nosuch", "42703", 11),
        ("select abs(nosuch)", "42703", 11),
        ("select case nosuch when 1 then 1 end", "42703", 12),
        ("select 1 where 1 + nosuch = 2", "42703", 19),
        ("select 1 as x order by x + 1", "42703", 23),
        ("select 1 group by nosuch", "42703", 18),
        ("select 1 offset nosuch limit nosuch2", "42703", 16),
        ("select nosuch.a + 1", "42P01", 7),
        ("select 1 + x.y.z", "42P01", 11),
    ] {
        take_error_location();
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), state, "for {sql} (got {err})");
        assert_eq!(take_error_location(), Some(at), "for {sql}");
    }
    // A bare ORDER BY / GROUP BY name may name an output column.
    for sql in [
        "select 1 as x order by x",
        "select abs(1) order by abs",
        "select 1 x group by x order by x",
    ] {
        analysed(sql).expect("an output column");
    }
    // An untyped literal's input function runs as its cast is analysed,
    // before the reference to its right.
    let err = analysed("select 'x'::int, 1 + nosuch").expect_err("should refuse");
    assert_eq!(err.sqlstate(), "22P02", "{err}");
    // A call is looked up as it is analysed: the planner's refusal of a
    // function PostgreSQL lacks, which the server answers as 42883.
    let err = analysed("select nosuchfn(1), nosuch").expect_err("should refuse");
    assert!(
        matches!(&err, Error::Unsupported(m) if m == "function nosuchfn(integer)"),
        "{err:?}"
    );
    // An aggregate exists, so the reference after it is what fails.
    let err = analysed("select count(1), nosuch").expect_err("should refuse");
    assert_eq!(err.sqlstate(), "42703", "{err}");
}

#[test]
fn a_values_reference_and_an_unread_with_item_are_analysed() {
    // `transformValuesClause` and `transformWithClause` (RP-501): a VALUES
    // row's reference was 0A000 `ColumnRef is not supported yet`, or the
    // error of an item evaluated before it, and an item no part of the
    // statement reads was dropped unanalysed.
    for (sql, state, at) in [
        ("values (nosuch)", "42703", Some(8)),
        ("values (1/0, nosuch)", "42703", Some(13)),
        ("values (1, 2), (nosuch)", "42703", Some(16)),
        ("values (x.y)", "42P01", Some(8)),
        ("with w as (select nosuch) select 1", "42703", Some(18)),
        // A missing relation is placed by the server, from its name.
        ("with w as (select 1 from nosuch) select 1", "42P01", None),
        (
            "with v as (select nosuch2), w as (select 1 from nosuch) select * from v",
            "42703",
            Some(18),
        ),
        ("with w as (select nosuch) delete from t", "42703", Some(18)),
    ] {
        take_error_location();
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), state, "for {sql} (got {err})");
        assert_eq!(take_error_location(), at, "for {sql}");
    }
    // A row's length is compared after the row is analysed.
    let err = analysed("values (1, 2), (3), (nosuch)").expect_err("should refuse");
    assert_eq!(err.sqlstate(), "42601", "{err}");
    // Nothing in an unread item is evaluated.
    analysed("with w as (select 1/0) select 1").expect("an unread item is not run");
    analysed("with w as (select 1 a), v as (select a from w) select * from w")
        .expect("an item reading an earlier one");
}

#[test]
fn a_subquery_target_is_named_as_written() {
    // FigureColname names a target from the expression as written (RP-449):
    // a correlated subquery's per-row call named it `\x1fcorrelated`, and a
    // cast over a scalar subquery took its type's name. Answers measured on
    // PostgreSQL 15.19.
    for (q, want) in [
        ("select (select id + 1) from t", "?column?"),
        ("select (select (select id) + 1) from t", "?column?"),
        ("select (select id + 1)::int8 from t", "?column?"),
        ("select (select id)::int8 from t", "id"),
        ("select (select abs(id))::text from t", "abs"),
        ("select (select id + 1 as z) from t", "z"),
        ("select exists(select id)::int from t", "exists"),
    ] {
        match analysed(q) {
            Ok(Statement::Select(s)) => assert_eq!(
                s.columns.first().map(|(out, _)| out.as_str()),
                Some(want),
                "for {q}"
            ),
            other => panic!("{q}: {other:?}"),
        }
    }
}

#[test]
fn an_aggregate_clause_on_a_plain_function_is_42809() {
    // Without OVER, `ParseFuncOrColumn` refuses the same clauses on a plain
    // function (RP-868); each of these answered the plain call. Answers
    // measured on PostgreSQL 15.19.
    let not_agg =
        |clause: &str, f: &str| format!("{clause} specified, but {f} is not an aggregate function");
    for (q, want, at) in [
        (
            "select upper(distinct 'a')",
            not_agg("DISTINCT", "upper"),
            7,
        ),
        (
            "select upper('a' order by 1)",
            not_agg("ORDER BY", "upper"),
            7,
        ),
        (
            "select upper('a') filter (where true)",
            not_agg("FILTER", "upper"),
            7,
        ),
        (
            "select upper(distinct 'a') filter (where true)",
            not_agg("DISTINCT", "upper"),
            7,
        ),
        (
            "select pg_catalog.upper(distinct 'a')",
            not_agg("DISTINCT", "pg_catalog.upper"),
            7,
        ),
        (
            "select now(*)",
            "now(*) specified, but now is not an aggregate function".to_string(),
            7,
        ),
        ("select abs(distinct -1)", not_agg("DISTINCT", "abs"), 7),
        (
            "select id, lower(name order by name) from t",
            not_agg("ORDER BY", "lower"),
            11,
        ),
        (
            "select 1 where upper('a') filter (where true) = 'A'",
            not_agg("FILTER", "upper"),
            15,
        ),
        (
            "select (select lower('a' order by 1))",
            not_agg("ORDER BY", "lower"),
            15,
        ),
        (
            "select 1 order by upper('a') filter (where true)",
            not_agg("FILTER", "upper"),
            18,
        ),
    ] {
        let _ = take_error_location();
        let err = analysed(q).expect_err(q);
        assert!(
            matches!(&err, Error::Sqlstate("42809", m) if *m == want),
            "{q}: {err:?}"
        );
        assert_eq!(take_error_location(), Some(at), "{q}");
    }
    // WITHIN GROUP's items count as the call's arguments: `left` takes
    // `(unknown, integer)`, `upper` does not (42883, which the planner
    // would answer over `upper('a')` alone).
    let err = analysed("select left('a') within group (order by 1)").expect_err("left");
    assert!(
        matches!(&err, Error::Sqlstate("42809", m)
            if m == "WITHIN GROUP specified, but left is not an aggregate function"),
        "{err:?}"
    );
    let _ = take_error_location();
    let err = analysed("select upper('a') within group (order by 1)").expect_err("upper");
    assert!(
        matches!(&err, Error::UndefinedFunction(m)
            if m == "function upper(unknown, integer) does not exist"),
        "{err:?}"
    );
    assert_eq!(take_error_location(), Some(7));
    // A call no function takes is the planner's 42883 first, as without
    // the clause.
    for q in [
        "select upper(distinct 1)",
        "select nosuch(distinct 1)",
        "select upper(*)",
    ] {
        let err = analysed(q).expect_err(q);
        assert!(!matches!(&err, Error::Sqlstate("42809", _)), "{q}: {err:?}");
    }
    // The aggregates themselves are untouched.
    for q in [
        "select count(distinct id) from t",
        "select string_agg(name, ',' order by name) from t",
        "select count(*) filter (where id > 1) from t",
    ] {
        analysed(q).expect(q);
    }
}

#[test]
fn an_ordered_set_aggregate_under_over_is_refused() {
    // RP-869: `rank(1)` resolves to the hypothetical-set aggregate, so it
    // needs WITHIN GROUP (42809); with WITHIN GROUP, OVER is 0A000. Answers
    // measured on PostgreSQL 15.19.
    for (q, code, want) in [
        (
            "select rank(1) over ()",
            "42809",
            "WITHIN GROUP is required for ordered-set aggregate rank",
        ),
        (
            "select percentile_cont(0.5) within group (order by id) over () from t",
            "0A000",
            "OVER is not supported for ordered-set aggregate percentile_cont",
        ),
        (
            "select rank(1) within group (order by id) over () from t",
            "0A000",
            "OVER is not supported for ordered-set aggregate rank",
        ),
    ] {
        let _ = take_error_location();
        let err = analysed(q).expect_err(q);
        assert!(
            matches!(&err, Error::Sqlstate(c, m) if *c == code && *m == want),
            "{q}: {err:?}"
        );
        assert_eq!(take_error_location(), Some(7), "{q}");
    }
    // With no argument `rank` is still the window function.
    analysed("select rank() over (order by id) from t").expect("rank()");
}

#[test]
fn over_on_a_plain_function_is_42809_after_the_call_resolves() {
    // `ParseFuncOrColumn` resolves the arguments and the function, then
    // refuses an aggregate-only clause on a plain function, first one first
    // (RP-682): each OVER here was 0A000 `window function upper() is not
    // supported yet`. Answers measured on PostgreSQL 15.19.
    let over = |f: &str| {
        format!("OVER specified, but {f} is not a window function nor an aggregate function")
    };
    for (q, want, at) in [
        ("select octet_length('x') over ()", over("octet_length"), 7),
        (
            "select id, upper(name) over (partition by id) from t",
            over("upper"),
            11,
        ),
        (
            "select pg_catalog.lower(name) over () from t",
            over("pg_catalog.lower"),
            7,
        ),
        ("select 1 + upper('a') over ()", over("upper"), 11),
        (
            "select now(*) over ()",
            "now(*) specified, but now is not an aggregate function".to_string(),
            7,
        ),
        (
            "select upper('a' order by 1) over ()",
            "ORDER BY specified, but upper is not an aggregate function".to_string(),
            7,
        ),
        (
            "select upper(distinct 'a') filter (where true) over ()",
            "DISTINCT specified, but upper is not an aggregate function".to_string(),
            7,
        ),
    ] {
        let _ = take_error_location();
        let err = analysed(q).expect_err(q);
        assert!(
            matches!(&err, Error::Sqlstate("42809", m) if *m == want),
            "{q}: {err:?}"
        );
        assert_eq!(take_error_location(), Some(at), "{q}");
    }
    // A call no function takes fails first as it does without OVER (42883
    // on the wire; the server judges a name this crate does not know).
    for q in [
        "select upper(1)",
        "select nosuch(1)",
        "select upper(nosuch())",
    ] {
        let plain = analysed(q).expect_err(q);
        let windowed = analysed(&format!("{q} over ()")).expect_err(q);
        assert_eq!(format!("{windowed:?}"), format!("{plain:?}"), "{q}");
    }
    // Every plain aggregate runs over a window (RP-870), checked as it is
    // without OVER; an ordered-set one under OVER is still this server's
    // gap (RP-869).
    analysed("select stddev(id) over () from t").expect("stddev");
    analysed("select corr(id, id) over () from t").expect("corr");
    let err = analysed("select bit_and(name) over () from t").expect_err("bit_and(text)");
    assert!(
        matches!(&err, Error::UndefinedFunction(m) if m == "function bit_and(text) does not exist"),
        "{err:?}"
    );
    let err = analysed("select percentile_cont(0.5) over () from t").expect_err("percentile_cont");
    assert!(matches!(&err, Error::Unsupported(_)), "{err:?}");
}

#[test]
fn column_notation_over_a_base_type_is_refused_at_analysis() {
    // `ParseFuncOrColumn` refuses `.field` over a type that is not
    // composite, at the operand, whatever the rows; `ExpandRowReference`
    // refuses `.*` with no position (RP-483). Each was 0A000 `field
    // selection on a non-record value`, or a NULL. Answers measured on
    // PostgreSQL 15.19.
    let notation = |ty: &str| {
        format!("column notation .x applied to type {ty}, which is not a composite type")
    };
    for (q, want, at) in [
        ("select (1).x", notation("integer"), Some(8)),
        ("select (null::int).x", notation("integer"), Some(8)),
        ("select (id).x from t", notation("integer"), Some(8)),
        (
            "select 1 from t where (name).x = 'a'",
            notation("text"),
            Some(23),
        ),
        ("select (array[array[1]]).x", notation("integer[]"), Some(8)),
        ("select (unnest(array[1])).x", notation("integer"), Some(8)),
        (
            "select (generate_series(1, 2)).x",
            notation("integer"),
            Some(8),
        ),
        (
            "select (1).*",
            "type integer is not composite".to_string(),
            None,
        ),
    ] {
        let _ = take_error_location();
        let err = analysed(q).expect_err(q);
        assert!(
            matches!(&err, Error::Sqlstate("42809", m) if *m == want),
            "{q}: {err:?}"
        );
        assert_eq!(take_error_location(), at, "{q}");
    }
    // A record's field still reads.
    analysed("select (row(1, 2)).f1").expect("a record's field");
}

#[test]
fn a_subquery_two_levels_down_reads_the_outer_row() {
    // `colNameToVar` searches every enclosing level, nearest first (RP-445):
    // a FROM-less subquery in between hid the outer row, as 42703 or a
    // leaked `\x1fcorrelated` call.
    for q in [
        "select (select (select id)) from t",
        "select (select (select t.id)) from t",
        "select (select (select (select id))) from t",
        "select (select (select id) + 1) from t",
        "select (select (select id + b) from (select 2 b) u) from t",
    ] {
        let planned = analysed(q);
        assert!(planned.is_ok(), "{q}: {:?}", planned.err());
    }
    let err = analysed("select (select (select nosuch)) from t").expect_err("no level has it");
    assert_eq!(err.sqlstate(), "42703", "{err}");
}

/// `errorMissingRTE`'s hint across query levels (RP-455): the entry found
/// innermost first, the alias hinted only when it is what the name would
/// resolve to from the referring level. Answers measured on PostgreSQL
/// 15.19.
#[test]
fn missing_rte_hint_follows_search_range_table_for_rel() {
    fn parse_level(from: &str, target: Option<&str>) -> RangeLevel {
        let sql = if from.is_empty() {
            "select 1".to_string()
        } else {
            format!("select 1 from {from}")
        };
        let tree = pg_query::parse(&sql).expect("parses");
        let Some(N::SelectStmt(s)) = tree.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("a SELECT");
        };
        let target = target.map(|t| {
            let (relname, alias) = t.split_once(' ').map_or((t, None), |(r, a)| (r, Some(a)));
            pg_query::protobuf::RangeVar {
                relname: relname.into(),
                alias: alias.map(|a| pg_query::protobuf::Alias {
                    aliasname: a.into(),
                    ..Default::default()
                }),
                ..Default::default()
            }
        });
        range_level(&s.from_clause, &target.iter().collect::<Vec<_>>(), true)
    }
    let alias = |a: &str| Some(format!("alias {a}"));
    let entry = |e: &str| Some(format!("entry {e}"));
    let hint = |levels: &[RangeLevel], q: &str| {
        missing_rte_hint(levels, q).map(|h| match h {
            MissingRteHint::Alias(a) => format!("alias {a}"),
            MissingRteHint::Entry(e) => format!("entry {e}"),
        })
    };
    // `update fe x set a = (select fe.a from fs limit 1)`
    let levels = [parse_level("fs", None), parse_level("", Some("fe x"))];
    assert_eq!(hint(&levels, "fe"), alias("x"));
    // `update fe x set a = (select fe.a from fs x limit 1)`: the inner `x`
    // shadows the target's alias.
    let mut shadowed = levels.clone();
    shadowed[0] = parse_level("fs x", None);
    assert_eq!(hint(&shadowed, "fe"), entry("x"));
    // `select (select fs.a) from (fs join fe using (a)) as j`: a table an
    // aliased join hides has no alias of its own.
    let mut hidden = parse_level("(fs join fe using (a)) as j", None);
    hidden.visible = vec!["j".into()];
    assert_eq!(hint(&[RangeLevel::default(), hidden], "fs"), entry("fs"));
    // A name no level's range table has.
    assert_eq!(hint(&levels, "q"), None);
}

/// `select x from t as x(a, b)`'s whole row after the column-alias and
/// whole-row rewrites: its cast's type, the ROW's arguments and its field
/// names.
fn aliased_whole_row(sql: &str) -> (String, Vec<String>, Vec<String>) {
    let parsed = pg_query::parse(sql).unwrap();
    let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
        .stmt
        .as_ref()
        .and_then(|n| n.node.as_ref())
    else {
        panic!("not a SELECT: {sql}");
    };
    let aliased = column_alias_rewrite(s, &lookup).unwrap().expect("aliased");
    let out = whole_row_rewrite(&aliased, &lookup, &[])
        .unwrap()
        .expect("a whole row");
    let Some(N::ResTarget(rt)) = out.target_list[0].node.as_ref() else {
        panic!("no target");
    };
    let Some(N::TypeCast(cast)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) else {
        panic!("the row is not cast to a row type: {:?}", rt.val);
    };
    let Some(N::RowExpr(row)) = cast.arg.as_deref().and_then(|v| v.node.as_ref()) else {
        panic!("no ROW under the cast");
    };
    let names = |ns: &[pg_query::protobuf::Node]| -> Vec<String> {
        ns.iter()
            .map(|n| match n.node.as_ref() {
                Some(N::String(sv)) => sv.sval.clone(),
                Some(N::ColumnRef(c)) => match c.fields.last().and_then(|f| f.node.as_ref()) {
                    Some(N::String(sv)) => sv.sval.clone(),
                    _ => String::new(),
                },
                _ => String::new(),
            })
            .collect()
    };
    let ty = cast
        .type_name
        .as_ref()
        .map(|t| names(&t.names).join("."))
        .unwrap_or_default();
    (ty, names(&row.args), names(&row.colnames))
}

#[test]
fn a_tables_whole_row_under_a_column_alias_list_is_its_row_type() {
    // PostgreSQL 15.19: the whole row of `t x(a, b)` is of t's row type,
    // its fields named as t names them (`row_to_json` prints `id`, not
    // `a`), read from the renamed columns (RP-480).
    assert_eq!(
        aliased_whole_row("select x from t as x(a, b)"),
        (
            "t".to_string(),
            vec!["a".into(), "b".into(), "n".into()],
            vec!["id".into(), "name".into(), "n".into()],
        )
    );
}

/// `sql` after the whole-row rewrite.
fn whole_rows_rewritten(sql: &str) -> pg_query::protobuf::SelectStmt {
    let parsed = pg_query::parse(sql).unwrap();
    let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
        .stmt
        .as_ref()
        .and_then(|n| n.node.as_ref())
    else {
        panic!("not a SELECT: {sql}");
    };
    whole_row_rewrite(s, &lookup, &[])
        .unwrap()
        .expect("a whole row")
}

/// Is `n` the row of t, `ROW(id, name, n)::t`?
fn is_row_of_t(n: Option<&pg_query::protobuf::Node>) -> bool {
    let Some(N::TypeCast(cast)) = n.and_then(|n| n.node.as_ref()) else {
        return false;
    };
    matches!(cast.arg.as_deref().and_then(|a| a.node.as_ref()), Some(N::RowExpr(r)) if r.args.len() == 3)
}

#[test]
fn a_whole_row_is_grouped_by_and_tested_in_having() {
    // PostgreSQL 15.19: `group by fs` groups by the row whether or not the
    // select list names it, and HAVING reads it as WHERE does (RP-532).
    let s = whole_rows_rewritten("select count(*) from t group by t having t is not null");
    assert!(is_row_of_t(s.group_clause.first()), "{:?}", s.group_clause);
    let Some(N::NullTest(test)) = s.having_clause.as_deref().and_then(|h| h.node.as_ref()) else {
        panic!("no null test: {:?}", s.having_clause);
    };
    assert!(is_row_of_t(test.arg.as_deref()), "{:?}", test.arg);
    let s = whole_rows_rewritten("select count(*) from t group by t.*");
    assert!(is_row_of_t(s.group_clause.first()), "{:?}", s.group_clause);
}

#[test]
fn an_ungrouped_whole_row_is_named_t_star() {
    // PostgreSQL 15.19's `check_ungrouped_columns` names a whole-row Var
    // `t.*`, in the select list, ORDER BY and HAVING alike (RP-536).
    for sql in [
        "select t, count(*) from t group by n",
        "select count(*) from t having t is not null",
        "select count(*) from t group by n order by t",
    ] {
        let parsed = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("not a SELECT: {sql}");
        };
        match whole_row_rewrite(s, &lookup, &[]) {
            Err(Error::Grouping(m)) => assert!(m.starts_with("column \"t.*\" must appear"), "{m}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
    // Grouped by the row itself, or by its ordinal, the row is grouped.
    whole_rows_rewritten("select t, count(*) from t group by t");
    whole_rows_rewritten("select t, count(*) from t group by 1");
}

#[test]
fn a_field_of_a_whole_row_is_its_column() {
    // PostgreSQL 15.19's `ParseComplexProjection`: `(t).n` is t's column
    // n, so under `group by t` it is ungrouped (42803 at `t`), RP-532.
    let s = whole_rows_rewritten("select (t).n, count(*) from t group by t");
    let Some(N::ResTarget(rt)) = s.target_list[0].node.as_ref() else {
        panic!("no target");
    };
    match rt.val.as_deref().and_then(|v| v.node.as_ref()) {
        Some(N::ColumnRef(c)) => {
            assert_eq!(column_ref_name(c).as_deref(), Some("n"));
            // The reference is where `t` was written.
            assert_eq!(c.location, 8);
        }
        other => panic!("not the column: {other:?}"),
    }
}

/// Whether `sql`'s UPDATE names its target as a whole row, and what its
/// first SET value's whole-row reference became: the cast's type and the
/// ROW's arguments, or `None` where nothing was rewritten.
fn write_target_row(sql: &str, table: &TableDef) -> (bool, Option<(String, Vec<String>)>) {
    let parsed = pg_query::parse(sql).unwrap();
    let Some(N::UpdateStmt(u)) = parsed.protobuf.stmts[0]
        .stmt
        .as_ref()
        .and_then(|n| n.node.as_ref())
    else {
        panic!("not an UPDATE: {sql}");
    };
    let mut u = (**u).clone();
    let Some(N::ResTarget(rt)) = u.target_list[0].node.as_mut() else {
        panic!("no SET target");
    };
    let value = rt.val.as_deref_mut().expect("a SET value");
    let named = names_write_target(u.relation.as_ref(), table, &[&*value]);
    rewrite_write_target_rows(u.relation.as_ref(), table, vec![&mut *value]).unwrap();
    let mut row = None;
    walk_expr(value, &mut |n| {
        if let Some(N::TypeCast(cast)) = n.node.as_ref() {
            if let Some(N::RowExpr(r)) = cast.arg.as_deref().and_then(|a| a.node.as_ref()) {
                let name = |n: &pg_query::protobuf::Node| match n.node.as_ref() {
                    Some(N::String(sv)) => sv.sval.clone(),
                    Some(N::ColumnRef(c)) => match c.fields.last().and_then(|f| f.node.as_ref()) {
                        Some(N::String(sv)) => sv.sval.clone(),
                        _ => String::new(),
                    },
                    _ => String::new(),
                };
                let ty = cast
                    .type_name
                    .as_ref()
                    .map(|t| t.names.iter().map(name).collect::<Vec<_>>().join("."));
                row = Some((ty.unwrap_or_default(), r.args.iter().map(name).collect()));
            }
        }
        Ok(())
    })
    .unwrap();
    (named, row)
}

#[test]
fn a_writes_target_is_its_own_whole_row() {
    // PostgreSQL 15.19: `update fs set c = fs::text` reads the target's
    // row, of the table's row type; under an alias only the alias names
    // it; a column of the table's name wins (RP-516).
    let row = Some((
        "t".to_string(),
        vec!["id".into(), "name".into(), "n".into()],
    ));
    assert_eq!(
        write_target_row("update t set name = t::text", &t()),
        (true, row.clone())
    );
    assert_eq!(
        write_target_row("update t x set name = (x.*)::text", &t()),
        (true, row)
    );
    assert_eq!(
        write_target_row("update t x set name = t::text", &t()),
        (false, None)
    );
    let own = TableDef::new(
        "t",
        vec![
            Column::new("id", "int4", true),
            Column::new("t", "text", false),
        ],
    );
    assert_eq!(write_target_row("update t set t = t", &own), (false, None));
}

/// What `check_write_qualifiers` says of `sql`'s one write: `None` when
/// every qualifier is in its namespace, else the 42P01 message.
fn write_qualifier_error(sql: &str) -> Option<String> {
    let parsed = pg_query::parse(sql).unwrap();
    let node = parsed.protobuf.stmts[0].stmt.as_deref().unwrap();
    match check_write_qualifiers(node) {
        Ok(()) => None,
        Err(Error::Sqlstate("42P01", m)) => Some(m),
        Err(e) => panic!("{sql}: {e:?}"),
    }
}

#[test]
fn a_writes_qualifiers_are_looked_up_in_its_namespace() {
    // PostgreSQL 15.19: an aliased target answers to its alias alone, and
    // a qualifier nothing in the statement has is missing (RP-523).
    let hidden = "invalid reference to FROM-clause entry for table \"fs\"\nHint: Perhaps you meant to reference the table alias \"x\".";
    for sql in [
        "update fs x set c = fs.c",
        "update fs x set c = 'q' where fs.a = 1",
        "update fs x set c = 'q' returning fs.c",
        "update fs x set c = 'q' returning fs.*",
        "update fs x set (a, c) = (fs.a, 'q')",
        "update fs x set c = 'q' from fe where fe.a = x.a returning fs.c",
        "update public.fs x set c = public.fs.c",
        "delete from fs x where fs.a = 1",
        "delete from fs x using fe where fe.a = x.a returning fs.a",
        "insert into fs as x values (2, 'z') returning fs.a",
    ] {
        assert_eq!(write_qualifier_error(sql).as_deref(), Some(hidden), "{sql}");
    }
    for (sql, q) in [
        ("update fs set c = zz.c", "zz"),
        ("update fs set c = fe.b", "fe"),
        ("delete from fs where fe.a = 1", "fe"),
        ("insert into fs values (2, 'z') returning zz.a", "zz"),
    ] {
        assert_eq!(
            write_qualifier_error(sql),
            Some(format!("missing FROM-clause entry for table \"{q}\"")),
            "{sql}"
        );
    }
    // EXCLUDED is in the range table, but in the namespace only for the
    // ON CONFLICT clause.
    assert_eq!(
        write_qualifier_error("insert into fs values (2, 'z') on conflict (a) do update set c = excluded.c returning excluded.a")
            .as_deref(),
        Some("invalid reference to FROM-clause entry for table \"excluded\"\nHint: There is an entry for table \"excluded\", but it cannot be referenced from this part of the query.")
    );
    for sql in [
        "update fs x set c = x.c where x.a = 1 returning x.*",
        "update fs set c = fs.c returning public.fs.c",
        "update fs set c = 'q' from fe e where e.a = fs.a returning e.b",
        "update fs x set c = 'q' where x.a in (select fs.a from fs)",
        "delete from fs x where exists (select 1 from fe where fe.a = fs.a)",
        "insert into fs values (1, 'z') on conflict (a) do update set c = excluded.c where fs.a = 1",
        "insert into fs as x values (1, 'z') returning x.a",
    ] {
        assert_eq!(write_qualifier_error(sql), None, "{sql}");
    }
}

/// RP-522: a composite comparison is `record_eq` / `record_cmp`, which
/// check each field pair they reach -- its types before its NULLs or values
/// -- and a different width once every shared pair is equal (15.19).
#[test]
fn composite_record_compare_checks_the_fields_it_reaches() {
    let s = |v: &[&str]| v.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    let (row, lit) = (s(&["int4", "text"]), s(&["int4", "unknown"]));
    let fs = [Bson::Int32(1), Bson::String("y".into())];
    let msg = |r: Result<Bson>| r.unwrap_err().to_string();
    // A field of another type is 42804, an `unknown` one has no operator.
    let e = msg(record_compare("=", &fs, &fs, true, Some((&row, &lit))));
    assert!(
        e.contains("cannot compare dissimilar column types text and unknown at record column 2"),
        "{e}"
    );
    let e = msg(record_compare("<", &fs, &fs, true, Some((&lit, &row))));
    assert!(
        e.contains("types unknown and text at record column 2"),
        "{e}"
    );
    let e = msg(record_compare("=", &fs, &fs, true, Some((&lit, &lit))));
    assert!(
        e.contains("could not identify an equality operator for type unknown"),
        "{e}"
    );
    // A pair decided first is never checked.
    let other = [Bson::Int32(2), Bson::String("y".into())];
    let got = record_compare("=", &fs, &other, true, Some((&row, &lit))).unwrap();
    assert_eq!(got, Bson::Boolean(false));
    // A NULL is checked too: its type comes first.
    let null_first = [Bson::Null, Bson::String("y".into())];
    let e = msg(record_compare(
        "=",
        &fs,
        &null_first,
        true,
        Some((&row, &s(&["unknown", "text"]))),
    ));
    assert!(
        e.contains("types integer and unknown at record column 1"),
        "{e}"
    );
    // A type modifier is not part of the type.
    let got = record_compare(
        "=",
        &fs,
        &fs,
        true,
        Some((&s(&["int4", "varchar(3)"]), &s(&["int4", "varchar"]))),
    )
    .unwrap();
    assert_eq!(got, Bson::Boolean(true));
    // Equal shared pairs, different widths: 42804 for `=` and `<` alike.
    let wide = [Bson::Int32(1), Bson::String("y".into()), Bson::Int32(3)];
    let wide_t = s(&["int4", "text", "int4"]);
    for op in ["=", "<"] {
        let e = msg(record_compare(op, &fs, &wide, true, Some((&row, &wide_t))));
        assert!(e.contains("different numbers of columns"), "{op}: {e}");
    }
    // Two row constructors are compared field by field, unchecked.
    let got = record_compare("=", &fs, &fs, false, Some((&row, &lit))).unwrap();
    assert_eq!(got, Bson::Boolean(true));
}

/// RP-531: GREATEST and LEAST order records by `record_cmp`, called
/// (current, next) as `ExecEvalMinMax` calls it, NULL fields last, and
/// pass its field checks through (PostgreSQL 15.19).
#[test]
fn greatest_and_least_order_records_by_record_cmp() {
    let rec = |a: Bson, c: Bson| {
        typed_record_value(vec![a, c], vec!["int4".to_string(), "text".to_string()])
    };
    let fs = rec(Bson::Int32(1), Bson::String("y".into()));
    let low = rec(Bson::Int32(0), Bson::String("a".into()));
    let null_c = rec(Bson::Int32(1), Bson::Null);
    let call = |name: &str, args: &[Bson]| scalar::call(name, args).unwrap();
    assert_eq!(call("least", &[fs.clone(), low.clone()]).unwrap(), low);
    assert_eq!(call("greatest", &[fs.clone(), low.clone()]).unwrap(), fs);
    // A NULL field sorts after any value: `(1,)` is past `(1,y)`.
    assert_eq!(
        call("greatest", &[fs.clone(), null_c.clone()]).unwrap(),
        null_c
    );
    assert_eq!(call("least", &[fs.clone(), null_c.clone()]).unwrap(), fs);
    // A NULL argument is skipped.
    assert_eq!(call("least", &[Bson::Null, fs.clone()]).unwrap(), fs);
    // A field of another type is `record_cmp`'s 42804.
    let int_c = typed_record_value(
        vec![Bson::Int32(1), Bson::Int32(2)],
        vec!["int4".to_string(), "int4".to_string()],
    );
    let e = call("greatest", &[fs.clone(), int_c])
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("cannot compare dissimilar column types text and integer at record column 2"),
        "{e}"
    );
    assert_eq!(
        record_cmp(&fs, &low).map(|r| r.unwrap()),
        Some(std::cmp::Ordering::Greater)
    );
    assert!(record_cmp(&fs, &Bson::Int32(1)).is_none());
}

/// RP-529: a domain field is its own type to `record_eq`, not its base: a
/// table's domain column against a field of the base type is 42804
/// (`fd = row(1)` on 15.19), against the domain itself it compares.
#[test]
fn composite_record_compare_tells_a_domain_from_its_base() {
    let s = |v: &[&str]| v.iter().map(|t| t.to_string()).collect::<Vec<_>>();
    let one = [Bson::Int32(1)];
    let e = record_compare("=", &one, &one, true, Some((&s(&["dint"]), &s(&["int4"]))))
        .unwrap_err()
        .to_string();
    assert!(
        e.contains("cannot compare dissimilar column types dint and integer at record column 1"),
        "{e}"
    );
    let got = record_compare("=", &one, &one, true, Some((&s(&["dint"]), &s(&["dint"])))).unwrap();
    assert_eq!(got, Bson::Boolean(true));
}

/// RP-535: the sorts order two records by `record_cmp` (`btrecordcmp`),
/// NULL fields last, so a DESC sort reverses it; before, two records had
/// no order and `ORDER BY` a row kept its input order (PostgreSQL 15.19).
#[test]
fn sorts_order_records_by_record_cmp() {
    use std::cmp::Ordering;
    let rec = |a: Bson, c: Bson| {
        typed_record_value(vec![a, c], vec!["int4".to_string(), "text".to_string()])
    };
    let y = rec(Bson::Int32(1), Bson::String("y".into()));
    let z = rec(Bson::Int32(2), Bson::String("z".into()));
    let nulls = rec(Bson::Null, Bson::Null);
    assert_eq!(compare_values(&y, &z), Some(Ordering::Less));
    assert_eq!(compare_values(&z, &nulls), Some(Ordering::Less));
    assert_eq!(compare_values(&nulls, &y), Some(Ordering::Greater));
    assert_eq!(compare_values(&y, &y.clone()), Some(Ordering::Equal));
    // An anonymous ROW(...) orders the same way.
    let anon = |a: i32| Bson::Document(bson::doc! { RECORD_KEY: [a, Bson::Null] });
    assert_eq!(compare_values(&anon(1), &anon(2)), Some(Ordering::Less));
    // A scalar pair is unchanged.
    assert_eq!(
        compare_values(&Bson::Int32(2), &Bson::Int32(1)),
        Some(Ordering::Greater)
    );
}

/// RP-722: the sorts order two arrays by `array_cmp` -- the elements in
/// row-major order, then their count, the dimensions, each dimension's
/// length and last the lower bounds -- an array whose lower bound is not 1
/// (a tagged document) included; before, one beside a plain array had no
/// order. Each pair's order was measured on PostgreSQL 15.19.
#[test]
fn sorts_order_arrays_by_array_cmp() {
    use std::cmp::Ordering;
    let ints = |v: &[i32]| Bson::Array(v.iter().map(|i| Bson::Int32(*i)).collect());
    let texts = |v: &[&str]| Bson::Array(v.iter().map(|s| Bson::String((*s).into())).collect());
    let ab = texts(&["ab"]);
    let ab_at_0 = arrays::bounded(ab.clone(), &[0]);
    let ab_at_2 = arrays::bounded(ab.clone(), &[2]);
    let xy_at_0 = arrays::bounded(texts(&["x", "y"]), &[0]);
    let cd_ab = texts(&["cd", "ab"]);
    // `'[0:0]={ab}' < '{ab}' < '[2:2]={ab}' < '{cd,ab}' < '[0:1]={x,y}'`.
    let chain = [&ab_at_0, &ab, &ab_at_2, &cd_ab, &xy_at_0];
    for pair in chain.windows(2) {
        assert_eq!(
            compare_values(pair[0], pair[1]),
            Some(Ordering::Less),
            "{pair:?}"
        );
        assert_eq!(
            compare_values(pair[1], pair[0]),
            Some(Ordering::Greater),
            "{pair:?}"
        );
    }
    assert_eq!(
        compare_values(&ab_at_2, &ab_at_2.clone()),
        Some(Ordering::Equal)
    );
    // Two dimensions: elements first (`{{1,2},{3,4}}` > `{{1,2,3}}`, one
    // more element), then the dimension count (`{1,2,3}` < `{{1,2,3}}`),
    // then the lengths (`[1:1][0:3]={{1,2,3,4}}` < `{{1,2},{3,4}}`).
    let m22 = Bson::Array(vec![ints(&[1, 2]), ints(&[3, 4])]);
    let m13 = Bson::Array(vec![ints(&[1, 2, 3])]);
    let m14_at_0 = arrays::bounded(Bson::Array(vec![ints(&[1, 2, 3, 4])]), &[1, 0]);
    let m22_at_0 = arrays::bounded(m22.clone(), &[0, 1]);
    assert_eq!(compare_values(&m13, &m22), Some(Ordering::Less));
    assert_eq!(
        compare_values(&ints(&[1, 2, 3]), &m13),
        Some(Ordering::Less)
    );
    assert_eq!(
        compare_values(&ints(&[1, 2, 3, 4]), &m14_at_0),
        Some(Ordering::Less)
    );
    assert_eq!(compare_values(&m14_at_0, &m22_at_0), Some(Ordering::Less));
    assert_eq!(compare_values(&m22_at_0, &m22), Some(Ordering::Less));
    // A NULL element after every value, and `'{}'` first of all.
    let one_null = Bson::Array(vec![Bson::Int32(1), Bson::Null]);
    assert_eq!(compare_values(&m22, &one_null), Some(Ordering::Less));
    assert_eq!(
        compare_values(&Bson::Array(vec![]), &ints(&[1])),
        Some(Ordering::Less)
    );
}

/// RP-733: an array column compared with a constant is evaluated per row,
/// by `array_cmp`, never as an MQL filter: MQL also matches an array whose
/// ELEMENT equals the operand (`a = '{x,y}'` found `{{x,y},{z,w}}`), sorts a
/// NULL element first, and puts an array whose lower bound is not 1 (a
/// tagged document) in no range. A scalar column's comparison stays a
/// filter.
#[test]
fn array_column_against_a_constant_is_per_row() {
    let def = || {
        TableDef::new(
            "ta",
            vec![
                Column::new("k", "int4", false),
                Column::new("a", "text[]", true),
                Column::new("b", "int4[]", true),
            ],
        )
    };
    let lookup = |name: &str| (name == "ta").then(def);
    let lowered = |sql: &str| match plan(sql, &lookup).expect("should plan") {
        Statement::Select(s) => (s.filter, s.residual.is_some()),
        other => panic!("wrong statement: {other:?}"),
    };
    for sql in [
        "select k from ta where a = '{x,y}'",
        "select k from ta where a <> '{x,y}'",
        "select k from ta where a > '{b}'",
        "select k from ta where a >= '{b}'::text[]",
        "select k from ta where '{b}' < a",
        "select k from ta where b <= array[1, 2]",
        "select k from ta where a between '{b}' and '{y}'",
        "select k from ta where a not between '{b}' and '{y}'",
        "select k from ta where a in ('{x,y}', '{x}')",
        "select k from ta where a not in ('{x,y}')",
        "select k from ta where a is distinct from '{x,y}'",
        "select k from ta where a is not distinct from null",
        "select k from ta where a > '{b}' and k > 0",
    ] {
        let (filter, residual) = lowered(sql);
        assert!(residual, "{sql} should be evaluated per row: {filter:?}");
    }
    for sql in [
        "select k from ta where k = 1",
        "select k from ta where k between 1 and 2",
        "select k from ta where a = null",
    ] {
        let (filter, residual) = lowered(sql);
        assert!(!residual, "{sql} stays a filter: {filter:?}");
    }
}

/// RP-739: `IS [NOT] NULL` over an array column is evaluated per row: the
/// MQL `{b: null}` also matches an array holding a NULL element
/// (`{NULL,1}`), which PostgreSQL 15.19 finds NOT NULL. A scalar column's
/// null test stays a filter.
#[test]
fn null_test_over_an_array_column_is_per_row() {
    let def = || {
        TableDef::new(
            "ta",
            vec![
                Column::new("k", "int4", true),
                Column::new("c", "int4", false),
                Column::new("b", "int4[]", false),
            ],
        )
    };
    let lookup = |name: &str| (name == "ta").then(def);
    let lowered = |sql: &str| match plan(sql, &lookup).expect("should plan") {
        Statement::Select(s) => (s.filter, s.residual.is_some()),
        other => panic!("wrong statement: {other:?}"),
    };
    for sql in [
        "select k from ta where b is null",
        "select k from ta where b is not null",
        "select k from ta where b isnull",
        "select k from ta where b notnull",
        "select k from ta where not (b is null)",
        "select k from ta where not (b is not null)",
        "select k from ta where b is null and k > 0",
    ] {
        let (filter, residual) = lowered(sql);
        assert!(residual, "{sql} should be evaluated per row: {filter:?}");
    }
    for sql in [
        "select k from ta where c is null",
        "select k from ta where not (c is null)",
    ] {
        let (filter, residual) = lowered(sql);
        assert!(!residual, "{sql} stays a filter: {filter:?}");
    }
}

/// RP-739: an aggregate's FILTER the MQL filter cannot express -- an array
/// column's null test or comparison -- is evaluated per row, `count(*)`'s
/// included, rather than refused as 0A000.
#[test]
fn aggregate_filter_over_an_array_column_is_per_row() {
    let def = || {
        TableDef::new(
            "ta",
            vec![
                Column::new("k", "int4", true),
                Column::new("b", "int4[]", false),
            ],
        )
    };
    let lookup = |name: &str| (name == "ta").then(def);
    for sql in [
        "select count(*) filter (where b is null) from ta",
        "select count(*) filter (where b = '{1,2}') from ta",
        "select array_agg(k) filter (where b is not null) from ta",
        "select sum(k) filter (where b >= '{1,2}') from ta group by k",
    ] {
        if let Err(e) = plan(sql, &lookup) {
            panic!("{sql} should plan: {e:?}");
        }
    }
    // An undefined column in a FILTER stays its own error.
    assert!(matches!(
        plan(
            "select count(*) filter (where nope is null) from ta",
            &lookup
        ),
        Err(Error::UndefinedColumn(_))
    ));
}

/// RP-734: an untyped literal beside an array is read as that array type
/// -- beside one whose lower bound is not 1 too, where it was left a string
/// and the comparison was 42883 -- its element type from the first element
/// that is not NULL. Each answer was measured on PostgreSQL 15.19.
#[test]
fn an_unknown_beside_an_array_is_its_array_type() {
    let value = |sql: &str| {
        let parsed = pg_query::parse(&format!("select {sql}")).expect(sql);
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("not a SELECT: {sql}");
        };
        let Some(N::ResTarget(t)) = s.target_list[0].node.as_ref() else {
            panic!("no target: {sql}");
        };
        const_value(t.val.as_deref().expect(sql), &[])
    };
    for (sql, want) in [
        ("'[0:1]={x,y}'::text[] > '{b}'", true),
        ("'{b}' < '[0:1]={x,y}'::text[]", true),
        ("'[0:1]={x,y}'::text[] = '{x,y}'", false),
        ("'[0:1]={x,y}'::text[] = '[0:1]={x,y}'", true),
        ("'[0:1]={x,y}'::text[] < '{x}'", false),
        ("'{NULL,2}'::int[] > '{NULL,1}'", true),
        ("'[2:3]={NULL,2}'::int[] > '{NULL,1}'", true),
    ] {
        assert_eq!(value(sql), Ok(Bson::Boolean(want)), "{sql}");
    }
}

/// RP-661: a CREATE TABLE AS records the domain each of its query's columns
/// is of, read from the query as written: a column of a domain, through a
/// WITH or a FROM subquery, and none for a cast to the base type or a
/// VALUES list. `domain_column` makes a column as `CREATE TABLE (a dc)`
/// declares one. Measured on PostgreSQL 15.19 (`intorel_startup`).
#[test]
fn create_table_as_records_its_columns_domains() {
    domains::set_user_domains(vec![domains::Domain {
        name: "dc661".to_string(),
        oid: 90661,
        base: "bpchar".to_string(),
        typmod: 7,
        not_null: false,
        checks: Vec::new(),
        not_valid: Vec::new(),
        default_sql: None,
        collation: None,
    }]);
    let table = || {
        let mut a = Column::new("a", "bpchar", false);
        a.typmod = 7;
        a.extra.insert("domain_type", "dc661");
        TableDef::new("fd661", vec![a, Column::new("i", "int4", false)])
    };
    let lookup = |name: &str| (name == "fd661").then(table);
    let domains_of = |sql: &str| match plan(sql, &lookup) {
        Ok(Statement::CreateTableAs { column_domains, .. }) => column_domains,
        other => panic!("{sql}: {other:?}"),
    };
    let dc = Some("dc661".to_string());
    assert_eq!(
        domains_of("CREATE TABLE c AS SELECT a, i FROM fd661"),
        vec![dc.clone(), None]
    );
    assert_eq!(
        domains_of("CREATE TABLE c AS WITH q AS (SELECT a FROM fd661) SELECT * FROM q"),
        vec![dc.clone()]
    );
    assert_eq!(
        domains_of("CREATE TABLE c AS SELECT s.a FROM (SELECT a FROM fd661) s WITH NO DATA"),
        vec![dc.clone()]
    );
    assert_eq!(domains_of("SELECT a INTO c FROM fd661"), vec![dc.clone()]);
    assert_eq!(
        domains_of("CREATE TABLE c AS SELECT a::bpchar FROM fd661"),
        vec![None]
    );
    // A VALUES list's column is of no domain unless every row's value is
    // of one (RP-884 made its columns known).
    assert_eq!(domains_of("CREATE TABLE c AS VALUES (1)"), vec![None]);
    let column = domain_column("a", "dc661")
        .expect("plans")
        .expect("a domain");
    assert_eq!((column.pg_type.as_str(), column.typmod), ("bpchar", 7));
    assert_eq!(column.extra.get_str("domain_type").ok(), Some("dc661"));
    assert!(domain_column("a", "int4").expect("plans").is_none());
    domains::set_user_domains(Vec::new());
}

/// RP-551: a domain's values are coerced to its base type at the base's
/// modifier, `getBaseTypeAndTypmod`'s, through a domain over a domain too
/// (`dc3n` over `dc3 char(3)` is a width-3 `bpchar`, though its own
/// `typtypmod` is -1), and an explicit cast truncates and pads. Answers
/// measured on PostgreSQL 15.19.
#[test]
fn a_domain_over_char_n_coerces_to_its_base_width() {
    let domain = |name: &str, oid, base: &str, typmod| domains::Domain {
        name: name.to_string(),
        oid,
        base: base.to_string(),
        typmod,
        not_null: false,
        checks: Vec::new(),
        not_valid: Vec::new(),
        default_sql: None,
        collation: None,
    };
    domains::set_user_domains(vec![
        domain("dc3", 90001, "bpchar", 7),
        domain("dc3n", 90002, "dc3", -1),
    ]);
    let (base, typmod, chain) = domains::base_type_and_typmod("dc3n").expect("a domain");
    assert_eq!((base.as_str(), typmod), ("bpchar", 7));
    assert_eq!(
        chain.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
        ["dc3n", "dc3"]
    );
    assert!(domains::base_type_and_typmod("bpchar").is_none());
    assert!(is_bpchar_type("dc3n") && is_bpchar_type("bpchar") && !is_bpchar_type("text"));
    let s = |t: &str| Bson::String(t.to_string());
    assert_eq!(explicit_typmod(s("ab"), "bpchar", 7).unwrap(), s("ab "));
    assert_eq!(explicit_typmod(s("abcd"), "bpchar", 7).unwrap(), s("abc"));
    assert_eq!(explicit_typmod(s("abcd"), "varchar", 7).unwrap(), s("abc"));
    // A column of the outer domain stores the innermost base and its width.
    match plan_ok("CREATE TABLE fcn (a dc3n)") {
        Statement::CreateTable(def, _) => {
            let c = &def.columns[0];
            assert_eq!((c.pg_type.as_str(), c.typmod), ("bpchar", 7));
            assert_eq!(c.extra.get_str("domain_type").ok(), Some("dc3n"));
        }
        other => panic!("wrong statement: {other:?}"),
    }
    domains::set_user_domains(Vec::new());
}

/// RP-799: a column ADD COLUMN adds of a domain is typed as CREATE TABLE
/// types one -- the innermost base at its width, tagged with the domain,
/// with the domain's DEFAULT until the column declares its own. It was
/// typed by the domain's name and tagged with nothing.
#[test]
fn an_added_domain_column_is_tagged_like_a_declared_one() {
    let domain = |name: &str, oid, base: &str, typmod, default_sql: Option<&str>| domains::Domain {
        name: name.to_string(),
        oid,
        base: base.to_string(),
        typmod,
        not_null: false,
        checks: Vec::new(),
        not_valid: Vec::new(),
        default_sql: default_sql.map(str::to_string),
        collation: None,
    };
    domains::set_user_domains(vec![
        domain("dc3", 90011, "bpchar", 7, None),
        domain("dc3n", 90012, "dc3", -1, None),
        domain("dd", 90013, "int4", -1, Some("42")),
    ]);
    let added = |sql: &str| match plan_ok(sql) {
        Statement::AlterTable { mut actions, .. } => match actions.remove(0) {
            AlterTableAction::AddColumn { column, .. } => column,
            other => panic!("wrong action: {other:?}"),
        },
        other => panic!("wrong statement: {other:?}"),
    };
    let c = added("ALTER TABLE t ADD COLUMN a dc3n");
    assert_eq!((c.pg_type.as_str(), c.typmod), ("bpchar", 7));
    assert_eq!(c.extra.get_str("domain_type").ok(), Some("dc3n"));
    let c = added("ALTER TABLE t ADD COLUMN d dd");
    assert_eq!(c.pg_type, "int4");
    assert_eq!(c.extra.get_str("domain_type").ok(), Some("dd"));
    assert_eq!(c.default, Some(Bson::Int32(42)));
    assert_eq!(c.extra.get_bool("default_from_domain").ok(), Some(true));
    // The column's own DEFAULT replaces the domain's, whichever form it has.
    let c = added("ALTER TABLE t ADD COLUMN d dd DEFAULT (random() * 10)::int4");
    assert_eq!(c.default, None);
    assert!(c.default_expr().is_some());
    assert!(c.extra.get_bool("default_from_domain").is_err());
    let c = added("ALTER TABLE t ADD COLUMN d dd DEFAULT 1");
    assert_eq!(c.default, Some(Bson::Int32(1)));
    assert!(c.extra.get_bool("default_from_domain").is_err());
    domains::set_user_domains(Vec::new());
}

/// RP-844: `transformTableLikeClause` copies a column's `attcollation`
/// with its type, under any LIKE options, so a `text COLLATE "C"` column's
/// copy is collated "C" and an uncollated one stays uncollated. The copy
/// used to take its type's default collation.
#[test]
fn a_like_copy_keeps_a_columns_collation() {
    let mut source = t();
    source.columns[1].extra.insert("collation", "C");
    let lookup = |name: &str| (name == "t").then(|| source.clone());
    for sql in [
        "CREATE TABLE l (LIKE t)",
        "CREATE TABLE l (LIKE t INCLUDING ALL)",
    ] {
        let def = match plan(sql, &lookup).expect("should plan") {
            Statement::CreateTable(def, _) => def,
            other => panic!("wrong statement: {other:?}"),
        };
        let collation = |c: &str| {
            def.column(c)
                .unwrap()
                .extra
                .get_str("collation")
                .ok()
                .map(str::to_string)
        };
        assert_eq!(collation("name").as_deref(), Some("C"), "{sql}");
        assert_eq!(collation("n"), None, "{sql}");
    }
}

/// RP-839: `CREATE TABLE ... (LIKE t)` copies a column's `atttypid`, so a
/// column of a domain stays one of it and follows the domain's DEFAULT,
/// which INCLUDING DEFAULTS does not copy in as the column's own (it is the
/// type's); a DEFAULT the column set itself is copied. The copy used to be
/// typed by the domain's base, untagged, with the domain's DEFAULT made its
/// own under INCLUDING DEFAULTS.
#[test]
fn a_like_copy_of_a_domain_column_is_one_of_the_domain() {
    let domain = |name: &str, oid| domains::Domain {
        name: name.to_string(),
        oid,
        base: "int4".to_string(),
        typmod: -1,
        not_null: false,
        checks: Vec::new(),
        not_valid: Vec::new(),
        default_sql: Some("42".to_string()),
        collation: None,
    };
    domains::set_user_domains(vec![domain("dd", 90041), domain("Mixed Dom", 90042)]);
    let mut source = t();
    for (name, dom) in [("d", "dd"), ("m", "Mixed Dom"), ("own", "dd")] {
        let Some(column) = domain_column(name, dom).expect("a domain column") else {
            panic!("{dom} is a domain");
        };
        source.columns.push(column);
    }
    // `own` sets a DEFAULT of its own, as SET DEFAULT leaves it.
    let own = source.columns.iter_mut().find(|c| c.name == "own").unwrap();
    own.default = Some(Bson::Int32(7));
    own.extra.remove("default_from_domain");
    let lookup = |name: &str| (name == "t").then(|| source.clone());
    for sql in [
        "CREATE TABLE l (LIKE t)",
        "CREATE TABLE l (LIKE t INCLUDING DEFAULTS)",
    ] {
        let def = match plan(sql, &lookup).expect("should plan") {
            Statement::CreateTable(def, _) => def,
            other => panic!("wrong statement: {other:?}"),
        };
        for (name, dom) in [("d", "dd"), ("m", "Mixed Dom")] {
            let c = def.column(name).unwrap();
            assert_eq!(c.pg_type, "int4", "{sql}");
            assert_eq!(c.extra.get_str("domain_type").ok(), Some(dom), "{sql}");
            assert_eq!(c.default, Some(Bson::Int32(42)), "{sql}");
            assert_eq!(
                c.extra.get_bool("default_from_domain").ok(),
                Some(true),
                "{sql}"
            );
        }
        let c = def.column("own").unwrap();
        assert_eq!(c.extra.get_str("domain_type").ok(), Some("dd"), "{sql}");
        if sql.contains("INCLUDING") {
            assert_eq!(c.default, Some(Bson::Int32(7)), "{sql}");
            assert!(c.extra.get_bool("default_from_domain").is_err(), "{sql}");
        } else {
            assert_eq!(c.default, Some(Bson::Int32(42)), "{sql}");
            assert_eq!(
                c.extra.get_bool("default_from_domain").ok(),
                Some(true),
                "{sql}"
            );
        }
    }
    domains::set_user_domains(Vec::new());
}

/// RP-825: a column of a domain has no default of its own until it sets
/// one; an INSERT takes the domain's (`typdefault`). SET DEFAULT makes one
/// the column's, which an ALTER DOMAIN no longer moves, and DROP DEFAULT
/// leaves the domain's again. Here SET DEFAULT kept the column following
/// the domain, and DROP DEFAULT left it with none.
#[test]
fn a_columns_set_and_drop_default_leave_its_domains() {
    domains::set_user_domains(vec![domains::Domain {
        name: "dd".to_string(),
        oid: 90031,
        base: "int4".to_string(),
        typmod: -1,
        not_null: false,
        checks: Vec::new(),
        not_valid: Vec::new(),
        default_sql: Some("42".to_string()),
        collation: None,
    }]);
    let mut def = t();
    let Some(column) = domain_column("d", "dd").expect("a domain column") else {
        panic!("dd is a domain");
    };
    def.columns.push(column);
    let alter = |def: &TableDef, sql: &str| {
        let lookup = |name: &str| (name == "t").then(|| def.clone());
        match plan(sql, &lookup).expect("should plan") {
            Statement::AlterTable { mut actions, .. } => actions.remove(0),
            other => panic!("wrong statement: {other:?}"),
        }
    };
    let from_domain = |def: &TableDef| {
        def.column("d")
            .unwrap()
            .extra
            .get_bool("default_from_domain")
            .is_ok_and(|b| b)
    };
    assert!(from_domain(&def));
    let set = alter(&def, "ALTER TABLE t ALTER COLUMN d SET DEFAULT 7");
    apply_alter_to_def(&mut def, &set);
    assert_eq!(def.column("d").unwrap().default, Some(Bson::Int32(7)));
    assert!(!from_domain(&def));
    let drop = alter(&def, "ALTER TABLE t ALTER COLUMN d DROP DEFAULT");
    apply_alter_to_def(&mut def, &drop);
    assert_eq!(def.column("d").unwrap().default, Some(Bson::Int32(42)));
    assert!(from_domain(&def));
    // A column of no domain has nothing to fall back to.
    let drop = alter(&def, "ALTER TABLE t ALTER COLUMN n DROP DEFAULT");
    apply_alter_to_def(&mut def, &drop);
    assert_eq!(def.column("n").unwrap().default, None);
    domains::set_user_domains(Vec::new());
}

/// RP-824: `ALTER COLUMN TYPE` sets `atttypid` to the new type, so a column
/// retyped off its domain is no longer one of it -- no domain tag, no
/// domain DEFAULT, and the new type's collation (`GetColumnDefCollation`),
/// not the one it had. The tag stayed, and every write checked the domain.
#[test]
fn a_column_retyped_off_its_domain_is_not_one_of_it() {
    domains::set_user_domains(vec![domains::Domain {
        name: "dd".to_string(),
        oid: 90021,
        base: "int4".to_string(),
        typmod: -1,
        not_null: false,
        checks: Vec::new(),
        not_valid: Vec::new(),
        default_sql: Some("42".to_string()),
        collation: None,
    }]);
    let alter = |sql: &str| match plan_ok(sql) {
        Statement::AlterTable { mut actions, .. } => actions.remove(0),
        other => panic!("wrong statement: {other:?}"),
    };
    let mut def = t();
    let AlterTableAction::AddColumn { column, .. } = alter("ALTER TABLE t ADD COLUMN d dd") else {
        panic!("not an ADD COLUMN");
    };
    def.columns.push(column.clone());
    let mut own = column.clone();
    own.name = "e".to_string();
    own.extra.remove("default_from_domain");
    own.default = Some(Bson::Int32(7));
    def.columns.push(own);
    for name in ["d", "e"] {
        apply_alter_to_def(
            &mut def,
            &AlterTableAction::AlterType {
                column: name.to_string(),
                pg_type: "int8".to_string(),
                typmod: -1,
                ndims: 0,
                using: None,
                collation: None,
                domain: None,
            },
        );
    }
    let d = def.column("d").unwrap();
    assert_eq!(d.pg_type, "int8");
    assert!(d.extra.get_str("domain_type").is_err());
    assert!(d.extra.get_bool("default_from_domain").is_err());
    assert_eq!(d.default, None);
    // A DEFAULT the column set itself is the column's, and stays.
    let e = def.column("e").unwrap();
    assert!(e.extra.get_str("domain_type").is_err());
    assert_eq!(e.default, Some(Bson::Int32(7)));
    domains::set_user_domains(Vec::new());

    // The clause's collation, else the new type's: none for `text`.
    let collation_of = |sql: &str| match alter(sql) {
        AlterTableAction::AlterType { collation, .. } => collation,
        other => panic!("wrong action: {other:?}"),
    };
    assert_eq!(
        collation_of(r#"ALTER TABLE t ALTER COLUMN name TYPE text COLLATE "C""#).as_deref(),
        Some("C")
    );
    assert_eq!(
        collation_of("ALTER TABLE t ALTER COLUMN name TYPE text"),
        None
    );
    let mut def = t();
    def.columns[1].extra.insert("collation", "C");
    apply_alter_to_def(
        &mut def,
        &AlterTableAction::AlterType {
            column: "name".to_string(),
            pg_type: "text".to_string(),
            typmod: -1,
            ndims: 0,
            using: None,
            collation: None,
            domain: None,
        },
    );
    assert!(def
        .column("name")
        .unwrap()
        .extra
        .get_str("collation")
        .is_err());
}

/// RP-834: a column retyped INTO a domain is one of it, as CREATE TABLE
/// declares one -- stored as the domain's base, tagged with the domain, and
/// following its DEFAULT unless it set one of its own. It was stored under
/// the domain's name with no tag, and its DEFAULT was NULL.
#[test]
fn a_column_retyped_into_a_domain_is_one_of_it() {
    domains::set_user_domains(vec![domains::Domain {
        name: "dd".to_string(),
        oid: 90022,
        base: "int4".to_string(),
        typmod: -1,
        not_null: false,
        checks: vec![("dd_check".to_string(), "VALUE > 0".to_string())],
        not_valid: Vec::new(),
        default_sql: Some("42".to_string()),
        collation: None,
    }]);
    let alter = |sql: &str| match plan_ok(sql) {
        Statement::AlterTable { mut actions, .. } => actions.remove(0),
        other => panic!("wrong statement: {other:?}"),
    };
    let action = alter("ALTER TABLE t ALTER COLUMN n TYPE dd USING n::dd");
    let AlterTableAction::AlterType {
        pg_type, domain, ..
    } = &action
    else {
        panic!("not an ALTER COLUMN TYPE: {action:?}");
    };
    assert_eq!(pg_type, "int4");
    assert_eq!(
        domain
            .as_ref()
            .and_then(|c| c.extra.get_str("domain_type").ok()),
        Some("dd")
    );
    let mut def = t();
    def.columns[0].default = Some(Bson::Int32(7));
    apply_alter_to_def(&mut def, &action);
    let n = def.column("n").unwrap();
    assert_eq!(n.pg_type, "int4");
    assert_eq!(n.extra.get_str("domain_type"), Ok("dd"));
    assert_eq!(n.extra.get_bool("default_from_domain"), Ok(true));
    assert_eq!(n.default, Some(Bson::Int32(42)));
    // A DEFAULT the column set itself stays the column's.
    let action = alter("ALTER TABLE t ALTER COLUMN id TYPE dd USING id::dd");
    apply_alter_to_def(&mut def, &action);
    let id = def.column("id").unwrap();
    assert_eq!(id.extra.get_str("domain_type"), Ok("dd"));
    assert!(id.extra.get_bool("default_from_domain").is_err());
    assert_eq!(id.default, Some(Bson::Int32(7)));
    domains::set_user_domains(Vec::new());
}

/// `ALTER DOMAIN ... ADD CONSTRAINT ... NOT VALID` carries the NOT VALID
/// (`skip_validation`), which a plain ADD does not, and `VALIDATE
/// CONSTRAINT` names the constraint (RP-555).
#[test]
fn alter_domain_not_valid_and_validate() {
    use domains::DomainChange as C;
    let change = |sql: &str| match plan_ok(sql) {
        Statement::AlterDomain { name, change, .. } => {
            assert_eq!(name, "dnv");
            change
        }
        other => panic!("wrong statement: {other:?}"),
    };
    assert_eq!(
        change("ALTER DOMAIN dnv ADD CONSTRAINT big CHECK (value > 5) NOT VALID"),
        C::AddCheck {
            name: "big".into(),
            expr: "value > 5".into(),
            not_valid: true,
        }
    );
    assert!(matches!(
        change("ALTER DOMAIN dnv ADD CONSTRAINT big CHECK (value > 5)"),
        C::AddCheck {
            not_valid: false,
            ..
        }
    ));
    assert_eq!(
        change("ALTER DOMAIN dnv VALIDATE CONSTRAINT big"),
        C::Validate("big".into())
    );
}

/// `select_common_type` over an ARRAY constructor (RP-559): elements all of
/// one domain make that domain's array, and any other mix -- another type, or
/// an `unknown` NULL or string -- smashes each domain to its base first.
#[test]
fn an_array_of_one_domain_is_the_domains_array() {
    domains::set_user_domains(vec![domains::Domain {
        name: "di".to_string(),
        oid: 90011,
        base: "int4".to_string(),
        typmod: -1,
        not_null: false,
        checks: Vec::new(),
        not_valid: Vec::new(),
        default_sql: None,
        collation: None,
    }]);
    let array_type = |sql: &str| {
        let parsed = pg_query::parse(sql).expect("parses");
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|s| s.node.as_ref())
        else {
            panic!("a select");
        };
        let Some(N::ResTarget(rt)) = s.target_list[0].node.as_ref() else {
            panic!("a target");
        };
        static_type(rt.val.as_deref().expect("an expression"), &Bson::Null)
    };
    for (sql, expected) in [
        ("select array[1::di, 2::di]", "di[]"),
        ("select array[null::di]", "di[]"),
        ("select array[array[1::di]]", "di[]"),
        ("select array[1::di, 2]", "int4[]"),
        ("select array[null, 1::di]", "int4[]"),
        ("select array['1', 1::di]", "int4[]"),
    ] {
        assert_eq!(array_type(sql), expected, "{sql}");
    }
    domains::set_user_domains(Vec::new());
}

/// RP-570: a cast to a domain's array coerces each element to the domain.
/// From text it is `array_in` reading each element with `domain_in` -- the
/// base type's input at the domain's modifier, so a long `char(3)` element
/// is 22001 -- and from an array an explicit element cast, which truncates.
/// Every domain of the chain checks each element, a NULL one too. Answers
/// measured on PostgreSQL 15.19.
#[test]
fn a_cast_to_a_domain_array_coerces_each_element() {
    let domain = |name: &str, oid, base: &str, typmod, not_null| domains::Domain {
        name: name.to_string(),
        oid,
        base: base.to_string(),
        typmod,
        not_null,
        checks: Vec::new(),
        default_sql: None,
        collation: None,
        not_valid: Vec::new(),
    };
    domains::set_user_domains(vec![
        domain("da3", 90011, "bpchar", 7, false),
        domain("da3n", 90012, "da3", -1, true),
        domain("dan", 90013, "numeric", (5 << 16 | 2) + 4, false),
        domain("dai", 90014, "int4", -1, false),
    ]);
    let s = |t: &str| Bson::String(t.to_string());
    let arr = |items: &[&str]| Bson::Array(items.iter().map(|t| s(t)).collect());
    let cast = |v: Bson, e: &str| domain_array_cast(&v, e);
    // Input: padded, too long refused, blank excess cut, nested dimensions.
    assert_eq!(cast(s("{ab}"), "da3").unwrap(), Some(arr(&["ab "])));
    assert_eq!(cast(s("{\"ab   \"}"), "da3").unwrap(), Some(arr(&["ab "])));
    let err = cast(s("{abcd}"), "da3").unwrap_err().to_string();
    assert!(
        err.contains("value too long for type character(3)"),
        "{err}"
    );
    assert_eq!(
        cast(s("{{ab,c}}"), "da3").unwrap(),
        Some(Bson::Array(vec![arr(&["ab ", "c  "])]))
    );
    // An array value: an explicit cast, which truncates.
    assert_eq!(
        cast(arr(&["abcd", "x"]), "da3").unwrap(),
        Some(arr(&["abc", "x  "]))
    );
    // Through a domain over a domain, whose NOT NULL sees a NULL element.
    assert_eq!(cast(s("{ab}"), "da3n").unwrap(), Some(arr(&["ab "])));
    let err = cast(s("{ab,NULL}"), "da3n").unwrap_err().to_string();
    assert!(err.contains("does not allow null values"), "{err}");
    // numeric(5,2) rounds on input and refuses what does not fit.
    let Some(Bson::Array(items)) = cast(s("{1.234}"), "dan").unwrap() else {
        panic!("an array");
    };
    assert_eq!(numeric::numeric_text(&items[0]).as_deref(), Some("1.23"));
    assert!(cast(s("{123456}"), "dan").is_err());
    // A domain with no modifier, and no domain at all, are not this path's.
    assert_eq!(cast(s("{7}"), "dai").unwrap(), None);
    assert_eq!(cast(s("{ab}"), "bpchar").unwrap(), None);
    domains::set_user_domains(Vec::new());
}

/// RP-530: a row beside a typed operand that is not a row has no operator,
/// so parse analysis refuses it with 42883 at the operator, over no row
/// too. Each was 0A000 `comparing document with int32` at run time, or
/// answered (`t || 1`, `t in (t, 1)`, a NULL). Measured on PostgreSQL
/// 15.19 (`position` there is this 0-based location plus one).
#[test]
fn a_row_beside_a_scalar_has_no_operator() {
    for (sql, want, at) in [
        ("select t = 1 from t", "t = integer", 9),
        ("select 1 = t from t", "integer = t", 9),
        ("select name = (1, 'y') from t", "text = record", 12),
        ("select (1, 2) < 1::bigint", "record < bigint", 14),
        ("select t <> 'a'::text from t", "t <> text", 9),
        ("select t = null::int from t where false", "t = integer", 9),
        ("select t || 1 from t", "t || integer", 9),
        ("select t is distinct from 1 from t", "t = integer", 9),
        ("select nullif(t, 1) from t", "t = integer", 7),
        ("select t in (t, 1) from t", "t = integer", 9),
        ("select 1 in (2, t) from t", "integer = t", 9),
        ("select t not in (1) from t", "t <> integer", 9),
        ("select t <> all(array[1]) from t", "t <> integer", 9),
        ("select t = any('{1}'::int[]) from t", "t = integer", 9),
        ("select t between 1 and 2 from t", "t >= integer", 9),
        ("select count(*) from t x where x = 1.5", "t = numeric", 33),
        ("select t = (select 1) from t", "t = integer", 9),
    ] {
        take_error_location();
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), "42883", "for {sql} (got {err})");
        assert!(
            err.to_string()
                .contains(&format!("operator does not exist: {want}")),
            "for {sql}: {err}"
        );
        assert_eq!(take_error_location(), Some(at), "for {sql}");
    }
    // `anynonarray || text`, a row beside a row, an untyped literal and a
    // field of the row are left to resolve.
    for sql in [
        "select t || 'x'::text from t",
        "select 'x'::varchar || t from t",
        "select t = t from t",
        "select t = row(1, 'a', 2) from t",
        "select t = null from t",
        "select t.n = 1, (t).n = 1 from t",
        "select t is null from t",
    ] {
        assert!(analysed(sql).is_ok(), "{sql}: {:?}", analysed(sql).err());
    }
    // RP-592: an array beside the row is typed as `transformArrayExpr`
    // types it, and `||` takes the row only beside an array of rows. Each
    // named the row `text`, or (`t || array[1]`, `nullif`) answered.
    for (sql, want, at) in [
        ("select array[1] = (1, 2)", "integer[] = record", 16),
        ("select t = array[1] from t", "t = integer[]", 9),
        ("select array[1] = t from t", "integer[] = t", 16),
        ("select t = '{1}'::int[] from t", "t = integer[]", 9),
        ("select t = array[1, 2.5] from t", "t = numeric[]", 9),
        ("select t = array['x'] from t", "t = text[]", 9),
        ("select t = array[array[1]] from t", "t = integer[]", 9),
        ("select t = array[1]::bigint[] from t", "t = bigint[]", 9),
        ("select nullif(t, array[1]) from t", "t = integer[]", 7),
        ("select t || array[1] from t", "t || integer[]", 9),
        ("select (1, 2) || array[1]", "record || integer[]", 14),
        (
            "select t <> all (array[array[1]]) from t",
            "t <> integer",
            9,
        ),
    ] {
        take_error_location();
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), "42883", "for {sql} (got {err})");
        assert!(
            err.to_string()
                .contains(&format!("operator does not exist: {want}")),
            "for {sql}: {err}"
        );
        assert_eq!(take_error_location(), Some(at), "for {sql}");
    }
    // `ROW(...) = (SELECT ...)` is a row comparison SubLink, and a scalar
    // subquery of two columns is `transformSubLink`'s 42601: neither is
    // an operator's 42883.
    for sql in [
        "select (1, 2) = (select 1)",
        "select t = (select 1, 2) from t",
        "select (select 1, 2) = t from t",
    ] {
        take_error_location();
        if let Err(e) = analysed(sql) {
            assert_ne!(e.sqlstate(), "42883", "for {sql}: {e}");
        }
    }
}

/// A cast to an array with a modifier on the element type itself is the
/// explicit length coercion over each element of the array `array_in` read
/// at typmod -1: char(n) truncates and pads, varchar(n) truncates, numeric
/// rounds and overflows with apply_typmod's DETAIL, and a NULL element, the
/// nesting and the bounds are kept (15.19, RP-579, RP-582).
#[test]
fn typmod_array_cast_coerces_each_element() {
    let s = |t: &str| Bson::String(t.to_string());
    let arr = |items: &[&str]| Bson::Array(items.iter().map(|t| s(t)).collect());
    let cast = |v: Bson, e: &str, typmod: i32| typmod_array_cast(v, e, typmod);
    assert_eq!(
        cast(arr(&["ab", "abcd"]), "bpchar", 7).unwrap(),
        arr(&["ab ", "abc"])
    );
    assert_eq!(
        cast(arr(&["ab", "abcd"]), "varchar", 7).unwrap(),
        arr(&["ab", "abc"])
    );
    assert_eq!(
        cast(
            Bson::Array(vec![arr(&["abcd"]), Bson::Array(vec![Bson::Null])]),
            "bpchar",
            6
        )
        .unwrap(),
        Bson::Array(vec![arr(&["ab"]), Bson::Array(vec![Bson::Null])])
    );
    let bounded = arrays::bounded(arr(&["abcd", "x"]), &[0]);
    assert_eq!(
        cast(bounded, "bpchar", 6).unwrap(),
        arrays::bounded(arr(&["ab", "x "]), &[0])
    );
    let n52 = (5 << 16 | 2) + 4;
    let Bson::Array(items) = cast(
        cast_value(s("{1.234}"), "numeric[]").unwrap(),
        "numeric",
        n52,
    )
    .unwrap() else {
        panic!("an array");
    };
    assert_eq!(numeric::numeric_text(&items[0]).as_deref(), Some("1.23"));
    let err = cast(
        cast_value(s("{123456}"), "numeric[]").unwrap(),
        "numeric",
        n52,
    )
    .unwrap_err();
    assert_eq!(err.sqlstate(), "22003");
    assert_eq!(
        err.to_string(),
        "numeric field overflow\nDetail: A field with precision 5, scale 2 must round to an \
         absolute value less than 10^3."
    );
}

/// The composite types RP-590's tests install, as the server installs
/// them: each among the user types with no labels, and with its fields.
fn install_rp590_composites() {
    let comps: Vec<(String, i64, CompositeFields)> = vec![
        (
            "ca".into(),
            67_590,
            vec![("x".into(), "int4".into()), ("y".into(), "text".into())],
        ),
        (
            "cb".into(),
            67_591,
            vec![("x".into(), "int4".into()), ("y".into(), "int4".into())],
        ),
        (
            "cd".into(),
            67_592,
            vec![("p".into(), "int4".into()), ("q".into(), "text".into())],
        ),
        (
            "cc".into(),
            67_593,
            vec![
                ("x".into(), "int4".into()),
                ("y".into(), "text".into()),
                ("z".into(), "int4".into()),
            ],
        ),
    ];
    set_user_types(
        comps
            .iter()
            .map(|(n, oid, _)| (n.clone(), *oid, Vec::new()))
            .collect(),
    );
    set_user_composites(comps);
}

/// RP-590: two different composite types compare through `record =
/// record`, which both coerce to, so parse analysis finds the operator
/// (`row(1)::ca = row(1)::cd` is `t` on PostgreSQL 15.19). They were 42883
/// `operator does not exist: ca = cd`: the enum rule took a composite,
/// installed among the user types with no labels, for an enum. An operator
/// `record` does not have is still refused.
#[test]
fn two_composite_types_compare_as_records() {
    install_rp590_composites();
    for sql in [
        "select row(1, 'a')::ca = row(1, 'a')::cd",
        "select row(1, 'a')::ca < row(2, 'a')::cd",
        "select row(1, 'a')::ca <> row(1, 2)::cb",
        "select row(1, 'a')::ca >= row(1, 'a', 1)::cc",
        "select row(1, 'a')::ca is distinct from row(1, 'a')::cd",
        "select row(1, 'a')::ca *= row(1, 'a')::cd",
    ] {
        take_error_location();
        if let Err(e) = analysed(sql) {
            assert_ne!(e.sqlstate(), "42883", "for {sql}: {e}");
        }
    }
    take_error_location();
    let err = analysed("select row(1, 'a')::ca + row(1, 'a')::cd").expect_err("no `ca + cd`");
    assert_eq!(err.sqlstate(), "42883", "{err}");
    assert!(
        err.to_string().contains("operator does not exist: ca + cd"),
        "{err}"
    );
    set_user_types(Vec::new());
    set_user_composites(Vec::new());
}

/// RP-590: a composite column compared with a record of other field types
/// or names is evaluated per row, where `record_compare` makes `record_eq`
/// / `record_cmp`'s field checks (42804 on PostgreSQL 15.19 for `v = row(1,
/// 2)::cb` over `(1, 'a')`) and compares the fields by position (`v =
/// row(1, 'a')::cd` is true). As a filter the stored record was compared
/// whole, its field types and names included, and matched no row. A record
/// of the column's own type stays a filter.
#[test]
fn composite_column_against_another_record_type_is_per_row() {
    install_rp590_composites();
    let def = || {
        TableDef::new(
            "tk",
            vec![
                Column::new("v", "ca", false),
                Column::new("n", "int4", false),
            ],
        )
    };
    let lookup = |name: &str| (name == "tk").then(def);
    let lowered = |sql: &str| match plan(sql, &lookup).expect("should plan") {
        Statement::Select(s) => (s.filter, s.residual.is_some()),
        other => panic!("wrong statement: {other:?}"),
    };
    for sql in [
        "select n from tk where v = row(1, 2)::cb",
        "select n from tk where v = row(1, 'a')::cd",
        "select n from tk where v < row(1, 'a')::cd",
        "select n from tk where v = row(1, 'a', 0)::cc",
        "select n from tk where v = (1, 'a')",
        "select n from tk where v is distinct from row(1, 2)::cb",
        "select n from tk where v in (row(1, 'a')::ca, row(1, 2)::cb)",
        "select n from tk where v not in (row(1, 'a', 0)::cc)",
        "select n from tk where v = any(array[row(1, 2)::cb])",
        "select n from tk where v between row(1, 2)::cb and row(1, 3)::cb",
        "select n from tk where not (v = row(1, 2)::cb)",
        "select n from tk where v not between row(1, 2)::cb and row(1, 3)::cb",
    ] {
        let (filter, residual) = lowered(sql);
        assert!(residual, "{sql} should be evaluated per row: {filter:?}");
    }
    for sql in [
        "select n from tk where v = row(1, 'a')::ca",
        "select n from tk where v in (row(1, 'a')::ca, row(2, 'b')::ca)",
        "select n from tk where n = 1",
    ] {
        let (filter, residual) = lowered(sql);
        assert!(!residual, "{sql} stays a filter: {filter:?}");
    }
    set_user_types(Vec::new());
    set_user_composites(Vec::new());
}

/// RP-580: a cast to a domain whose base type carries a modifier counts as a
/// cast with a modifier, so a bare column's cast to it takes the general
/// path, which coerces to the base type at the domain's modifier, as
/// PostgreSQL 15.19's `coerce_to_domain` does (`t::d` over `char(3)` pads
/// `ab` to `ab `). A domain with no modifier, at any depth, does not.
#[test]
fn a_cast_to_a_domain_with_a_modifier_has_a_typmod() {
    let domain = |name: &str, oid, base: &str, typmod| domains::Domain {
        name: name.to_string(),
        oid,
        base: base.to_string(),
        typmod,
        not_null: false,
        checks: Vec::new(),
        default_sql: None,
        collation: None,
        not_valid: Vec::new(),
    };
    domains::set_user_domains(vec![
        domain("dm3", 90021, "bpchar", 7),
        domain("dm3c", 90022, "dm3", -1),
        domain("dmi", 90023, "int4", -1),
    ]);
    let has_typmod = |sql: &str| -> bool {
        let parsed = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("not a SELECT: {sql}");
        };
        let Some(N::ResTarget(rt)) = s.target_list[0].node.as_ref() else {
            panic!("no target");
        };
        let Some(N::TypeCast(tc)) = rt.val.as_deref().and_then(|v| v.node.as_ref()) else {
            panic!("not a cast: {sql}");
        };
        cast_chain_has_typmod(tc)
    };
    let cases = [
        ("select t::dm3 from x", true),
        ("select t::dm3c from x", true),
        ("select t::dm3[] from x", true),
        ("select t::dm3::text from x", true),
        ("select t::varchar(3) from x", true),
        ("select t::dmi from x", false),
        ("select t::text from x", false),
    ];
    for (sql, want) in cases {
        assert_eq!(has_typmod(sql), want, "{sql}");
    }
    domains::set_user_domains(Vec::new());
}

/// RP-603: an `oidvector`'s order key orders as `btoidvectorcmp` -- the
/// shorter vector first, then oid by oid, each unsigned -- and carries the
/// vector's text after its `|`, which `greatest` / `least` read back.
#[test]
fn oidvector_key_orders_as_btoidvectorcmp() {
    let key = |text: &str| match crate::range_ops::sort_key(&Bson::String(text.into()), "oidvector")
    {
        Ok(Bson::String(k)) => k,
        other => panic!("for {text:?}: {other:?}"),
    };
    let ordered = ["", "3", "5", "4294967295", "1 2", "2 1", "1 1 1"];
    for pair in ordered.windows(2) {
        assert!(key(pair[0]) < key(pair[1]), "{:?} < {:?}", pair[0], pair[1]);
    }
    assert_eq!(key("1 2"), key("1  2"));
    assert_eq!(key("1 2").rsplit_once('|').map(|(_, t)| t), Some("1 2"));
    assert_eq!(
        crate::range_ops::sort_key(&Bson::Null, "oidvector").ok(),
        Some(Bson::Null)
    );
}

/// RP-611: an `oidvector[]`'s order key orders as `array_cmp` with
/// `btoidvectorcmp` for its elements -- element by element, a NULL element
/// after every other, the array whose elements run out first first, then
/// the number of dimensions -- and carries the array's text after its `|`,
/// which `greatest` / `least` / `max` / `min` read back.
#[test]
fn oidvector_array_key_orders_as_array_cmp() {
    let key =
        |text: &str| match crate::range_ops::sort_key(&Bson::String(text.into()), "oidvector[]") {
            Ok(Bson::String(k)) => k,
            other => panic!("for {text:?}: {other:?}"),
        };
    let ordered = [
        "{}",
        "{3}",
        "{{3}}",
        "{3,\"1 2\"}",
        "{3,NULL}",
        "{\"1 2\"}",
        "{\"1 2\",3}",
        "{NULL}",
    ];
    for pair in ordered.windows(2) {
        assert!(key(pair[0]) < key(pair[1]), "{:?} < {:?}", pair[0], pair[1]);
    }
    assert_eq!(
        key("{{\"1 2\"},{3}}").rsplit_once('|').map(|(_, t)| t),
        Some("{{\"1 2\"},{\"3\"}}")
    );
    assert_eq!(
        crate::range_ops::sort_key(
            &Bson::Array(vec![Bson::String("1 2".into()), Bson::Null]),
            crate::range_ops::OIDVECTOR_ELEMENTS
        )
        .ok(),
        Some(Bson::Array(vec![
            Bson::String("000000020000000100000002|1 2".into()),
            Bson::Null
        ]))
    );
}

/// A domain column is cast to its domain where an array shows its type
/// (RP-569): an `ARRAY[...]` element, `array_agg`'s argument, `pg_typeof`'s,
/// and an ARRAY subquery's one column. Not a column of another table, nor
/// one a WITH hides. The cast is a relabel, which checks nothing, so a
/// domain with a `NOT VALID` CHECK is cast to as well (RP-655).
#[test]
fn a_domain_column_is_cast_to_its_domain_where_an_array_shows_it() {
    let domain = |name: &str, not_valid: Vec<String>| domains::Domain {
        name: name.to_string(),
        oid: 90021,
        base: "bpchar".to_string(),
        typmod: 7,
        not_null: false,
        checks: Vec::new(),
        not_valid,
        default_sql: None,
        collation: None,
    };
    domains::set_user_domains(vec![
        domain("dc", Vec::new()),
        domain("dnv", vec!["pos".to_string()]),
    ]);
    let table = || {
        let mut a = Column::new("a", "bpchar", false);
        a.extra.insert("domain_type", "dc");
        let mut b = Column::new("b", "bpchar", false);
        b.extra.insert("domain_type", "dnv");
        TableDef::new("fd", vec![a, b, Column::new("i", "int4", false)])
    };
    let lookup = |name: &str| (name == "fd").then(table);
    let select = |sql: &str| {
        let parsed = pg_query::parse(sql).expect("parses");
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|s| s.node.as_ref())
        else {
            panic!("a select");
        };
        (**s).clone()
    };
    let deparse = |s: pg_query::protobuf::SelectStmt| {
        pg_query::protobuf::Node {
            node: Some(N::SelectStmt(Box::new(s))),
        }
        .deparse()
        .expect("deparses")
    };
    let rewritten = |sql: &str| rewrite_domain_typeof(&select(sql), &lookup).expect("rewrites");
    for (sql, expected) in [
        ("SELECT ARRAY[a] FROM fd", "SELECT ARRAY[a::dc] FROM fd"),
        (
            "SELECT ARRAY[x.a, i] FROM fd x",
            "SELECT ARRAY[x.a::dc, i] FROM fd x",
        ),
        (
            "SELECT array_agg(a) FROM fd",
            "SELECT array_agg(a::dc) FROM fd",
        ),
        (
            "SELECT pg_typeof(fd.a) FROM fd",
            "SELECT pg_typeof(fd.a::dc) FROM fd",
        ),
        ("SELECT ARRAY[b] FROM fd", "SELECT ARRAY[b::dnv] FROM fd"),
    ] {
        assert_eq!(
            rewritten(sql).map(deparse).as_deref(),
            Some(expected),
            "{sql}"
        );
    }
    for sql in [
        "SELECT ARRAY[y.a] FROM fd x",
        "SELECT a FROM fd",
        "WITH fd AS (SELECT 'x'::text AS a) SELECT ARRAY[a] FROM fd",
    ] {
        assert_eq!(rewritten(sql), None, "{sql}");
    }
    let mut sub = select("SELECT a FROM fd");
    cast_subquery_column_to_domain(&mut sub, &lookup);
    assert_eq!(deparse(sub), "SELECT a::dc FROM fd");
    let mut two = select("SELECT a, i FROM fd");
    cast_subquery_column_to_domain(&mut two, &lookup);
    assert_eq!(deparse(two), "SELECT a, i FROM fd");
}

/// A domain column keeps its domain however the FROM list reaches it
/// (RP-657): through a join, a WITH item, a FROM subquery (under its
/// column aliases), and in an ARRAY subquery over a set operation whose
/// branches are all of the domain. A bare name another FROM item also
/// has, or one a USING merges, or one beside an item whose columns are
/// not known, is cast to nothing.
#[test]
fn a_domain_column_keeps_its_domain_through_joins_withs_and_set_operations() {
    domains::set_user_domains(vec![domains::Domain {
        name: "dc".to_string(),
        oid: 90023,
        base: "bpchar".to_string(),
        typmod: 7,
        not_null: false,
        checks: Vec::new(),
        not_valid: Vec::new(),
        default_sql: None,
        collation: None,
    }]);
    let table = |name: &str| {
        let mut a = Column::new("a", "bpchar", false);
        a.extra.insert("domain_type", "dc");
        TableDef::new(name, vec![a, Column::new("i", "int4", false)])
    };
    let lookup = |name: &str| match name {
        "fd" | "fe" => Some(table(name)),
        "pl" => Some(TableDef::new(
            "pl",
            vec![
                Column::new("c", "bpchar", false),
                Column::new("a", "text", false),
            ],
        )),
        _ => None,
    };
    let select = |sql: &str| {
        let parsed = pg_query::parse(sql).expect("parses");
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|s| s.node.as_ref())
        else {
            panic!("a select");
        };
        (**s).clone()
    };
    let deparse = |s: pg_query::protobuf::SelectStmt| {
        pg_query::protobuf::Node {
            node: Some(N::SelectStmt(Box::new(s))),
        }
        .deparse()
        .expect("deparses")
    };
    let rewritten = |sql: &str| {
        rewrite_domain_typeof(&select(sql), &lookup)
            .expect("rewrites")
            .map(deparse)
    };
    for (sql, expected) in [
        ("SELECT ARRAY[a] FROM fd x JOIN pl y ON true", None),
        (
            "SELECT ARRAY[x.a] FROM fd x JOIN pl y ON true",
            Some("SELECT ARRAY[x.a::dc] FROM fd x JOIN pl y ON true"),
        ),
        ("SELECT ARRAY[i] FROM fd x JOIN pl y ON true", None),
        (
            "SELECT ARRAY[c, a] FROM fe, (SELECT c FROM pl) s",
            Some("SELECT ARRAY[c, a::dc] FROM fe, (SELECT c FROM pl) s"),
        ),
        (
            "SELECT ARRAY[b] FROM (SELECT a, i FROM fd) s(b)",
            Some("SELECT ARRAY[b::dc] FROM (SELECT a, i FROM fd) s(b)"),
        ),
        (
            "WITH q AS (SELECT * FROM fd) SELECT ARRAY[a] FROM q",
            Some("WITH q AS (SELECT * FROM fd) SELECT ARRAY[a::dc] FROM q"),
        ),
        ("SELECT ARRAY[a] FROM fd JOIN fe USING (a)", None),
        (
            "SELECT ARRAY[fd.a] FROM fd JOIN fe USING (i)",
            Some("SELECT ARRAY[fd.a::dc] FROM fd JOIN fe USING (i)"),
        ),
        ("SELECT ARRAY[a] FROM fd, generate_series(1, 2) g", None),
    ] {
        assert_eq!(rewritten(sql).as_deref(), expected, "{sql}");
    }
    for (sql, expected) in [
        (
            "SELECT a FROM fd x JOIN pl y ON true",
            "SELECT a FROM fd x JOIN pl y ON true",
        ),
        (
            "SELECT a FROM fd x JOIN fe y ON true",
            "SELECT a FROM fd x JOIN fe y ON true",
        ),
        (
            "SELECT y.a FROM fd x JOIN fe y ON true",
            "SELECT y.a::dc FROM fd x JOIN fe y ON true",
        ),
        (
            "SELECT a FROM fd UNION ALL SELECT a FROM fe",
            "SELECT a::dc FROM fd UNION ALL SELECT a::dc FROM fe",
        ),
        (
            "SELECT a FROM fd UNION SELECT a FROM pl",
            "SELECT a FROM fd UNION SELECT a FROM pl",
        ),
    ] {
        let mut sub = select(sql);
        cast_subquery_column_to_domain(&mut sub, &lookup);
        assert_eq!(deparse(sub), expected, "{sql}");
    }
}

/// A cast of a domain column to its own domain is no coercion (RP-655):
/// `coerce_type` returns the column as it is, so the cast is marked a
/// relabel, which checks none of the domain's constraints. A cast of the
/// column to another type, of another column, or of a computed value to
/// the domain stays a coercion.
#[test]
fn a_cast_of_a_domain_column_to_its_own_domain_is_a_relabel() {
    domains::set_user_domains(vec![domains::Domain {
        name: "dnv".to_string(),
        oid: 90022,
        base: "int4".to_string(),
        typmod: -1,
        not_null: false,
        checks: vec![("pos".to_string(), "VALUE > 0".to_string())],
        not_valid: vec!["pos".to_string()],
        default_sql: None,
        collation: None,
    }]);
    let table = || {
        let mut a = Column::new("a", "int4", false);
        a.extra.insert("domain_type", "dnv");
        TableDef::new("fd", vec![a, Column::new("i", "int4", false)])
    };
    let lookup = |name: &str| (name == "fd").then(table);
    let relabels = |sql: &str| -> Vec<bool> {
        let parsed = pg_query::parse(sql).expect("parses");
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|s| s.node.as_ref())
        else {
            panic!("a select");
        };
        let out = rewrite_domain_typeof(s, &lookup)
            .expect("rewrites")
            .unwrap_or_else(|| (**s).clone());
        N::SelectStmt(Box::new(out))
            .nodes()
            .into_iter()
            .filter_map(|(n, _, _, _)| match n {
                pg_query::NodeRef::TypeCast(tc) => Some(is_relabel(tc)),
                _ => None,
            })
            .collect()
    };
    assert_eq!(relabels("SELECT a::dnv FROM fd"), [true]);
    assert_eq!(
        relabels("SELECT fd.a::dnv FROM fd WHERE a::dnv < 0"),
        [true, true]
    );
    assert_eq!(relabels("SELECT pg_typeof(a) FROM fd"), [true]);
    assert_eq!(relabels("SELECT a::int4 FROM fd"), [false]);
    assert_eq!(relabels("SELECT i::dnv FROM fd"), [false]);
    assert_eq!(relabels("SELECT (a + 0)::dnv FROM fd"), [false]);
    assert_eq!(relabels("SELECT a::int4::dnv FROM fd"), [false, false]);
    assert_eq!(relabels("SELECT y.a::dnv FROM fd x"), [false]);

    // A relabel reads the value and checks nothing; the same cast as a
    // coercion checks the NOT VALID CHECK.
    let cast = |relabel: bool| {
        let mut type_name = type_name_node("dnv");
        if relabel {
            type_name.location = RELABEL_LOCATION;
        }
        pg_query::protobuf::Node {
            node: Some(N::TypeCast(Box::new(pg_query::protobuf::TypeCast {
                arg: Some(Box::new(pg_query::protobuf::Node {
                    node: Some(N::AConst(pg_query::protobuf::AConst {
                        val: Some(pg_query::protobuf::a_const::Val::Ival(
                            pg_query::protobuf::Integer { ival: -1 },
                        )),
                        isnull: false,
                        location: -1,
                    })),
                })),
                type_name: Some(type_name),
                location: -1,
            }))),
        }
    };
    assert_eq!(const_value(&cast(true), &[]).ok(), Some(Bson::Int32(-1)));
    assert!(const_value(&cast(false), &[]).is_err());
    // ... and the coercion after it checks again.
    assert!(const_value(&cast(false), &[]).is_err());
}

/// `attndims` counts the bounds a column's type is WRITTEN with, never the
/// array-ness of the type itself (RP-658).
#[test]
fn a_column_records_its_declared_array_dimensions() {
    let Statement::CreateTable(def, _) =
        plan_ok("CREATE TABLE t (a int[], b int[][], c int, d int[3], e int ARRAY, f _int4)")
    else {
        panic!("not a CREATE TABLE");
    };
    let got: Vec<i32> = def.columns.iter().map(|c| c.ndims()).collect();
    assert_eq!(got, vec![1, 2, 0, 1, 1, 0]);
}

/// `ALTER COLUMN TYPE` with no USING is `find_coercion_pathway` in the
/// ASSIGNMENT context (RP-662). Each answer measured on PostgreSQL 15.19,
/// across 2025 type pairs on a fresh cluster.
#[test]
fn alter_column_type_follows_the_assignment_pathway() {
    for (from, to, ok) in [
        // An array's path is its element's (`array_coerce`).
        ("int4[]", "int8[]", true),
        ("int2[]", "int4[]", true),
        ("int8[]", "numeric[]", true),
        ("int4[][]", "int8[]", true),
        ("text[]", "int4[]", false),
        // An assignment to a string type goes through I/O; nothing else does.
        ("int4[]", "text", true),
        ("text", "int4[]", false),
        ("text", "int4", false),
        // `pg_cast` rows decide by their context alone.
        ("int8", "int4", true),
        ("int4", "oid", true),
        ("int4", "money", true),
        ("int4", QUOTED_CHAR, false),
        ("int4", "bool", false),
        ("date", "time", false),
        ("timestamp", "date", true),
        ("json", "jsonb", true),
        // A vector type is an array source by its element, but the element
        // rule never targets one (no `pg_cast` row joins them).
        ("int2vector", "int2[]", true),
        ("int2[]", "int2vector", false),
        ("int8[]", "int2vector", false),
    ] {
        assert_eq!(alter_type_is_automatic(from, to), ok, "{from} -> {to}");
    }
}

/// The body of the subquery `select ... ` as `foreign_qualifier` sees it.
fn subquery_body(sql: &str) -> pg_query::protobuf::SelectStmt {
    let parsed = pg_query::parse(sql).expect("parses");
    match parsed.protobuf.stmts[0]
        .stmt
        .as_ref()
        .and_then(|s| s.node.as_ref())
    {
        Some(N::SelectStmt(s)) => (**s).clone(),
        other => panic!("not a SELECT: {other:?}"),
    }
}

/// RP-668: a table a derived table, a UNION arm or a nested subquery binds is
/// visible only inside it, so the same name beside it is the enclosing
/// query's, and the subquery is correlated.
#[test]
fn a_name_bound_inside_a_derived_table_is_not_bound_beside_it() {
    for (sql, outer) in [
        ("select x.a from (select a from t where n < 0) x where t.n < 0", Some("t.n")),
        (
            "select 1 from (select id from t where n < 0 union all select id from u where id > t.id) x",
            Some("t.id"),
        ),
        (
            "select 1 from u, lateral (select id from t i where i.id = u.id and t.n = i.n) x",
            Some("t.n"),
        ),
        // The derived table's own `t` is its own, not the outer row's.
        ("select 1 from (select id from t where t.n > 0) x", None),
        ("select 1 from u, lateral (select id from t i where i.id = u.id) x", None),
        ("select 1 from (select id from (select id, n from t) y where y.n > 0) x", None),
    ] {
        let body = subquery_body(sql);
        assert_eq!(foreign_qualifier(&body).as_deref(), outer, "{sql}");
    }
}

/// RP-698: a set operation's arms each read the outer row, a qualified
/// reference in either arm correlating it, and a bare name only from an
/// arm with no FROM of its own (an arm's own column is not the outer one).
#[test]
fn a_set_operations_arms_are_correlated_one_by_one() {
    let body = subquery_body;
    for (sql, outer) in [
        ("select v.a intersect select 5", Some("v.a")),
        ("select 9 union select v.a", Some("v.a")),
        ("select 1 union (select 2 except select v.a)", Some("v.a")),
        ("select t.a from t union select 9", None),
    ] {
        assert_eq!(foreign_qualifier(&body(sql)).as_deref(), outer, "{sql}");
    }
    let outer = vec!["a".to_string()];
    for (sql, want) in [
        ("select a union select 9", true),
        ("select 9 union all select a + 1", true),
        ("select a from t union select 9", false),
        ("select a from t union select 9 order by a", false),
        ("select a from t union select a", true),
    ] {
        assert_eq!(
            correlated::fromless_outer_ref(&body(sql), &outer),
            want,
            "{sql}"
        );
    }
}

/// Which sides of `x op ANY (array)` drop their trailing blanks, each pair
/// measured on PostgreSQL 15.19 (RP-684).
#[test]
fn any_array_bpchar_trims_follow_operator_resolution() {
    for (lhs, lu, array, au, want) in [
        // `bpchareq` over both sides.
        ("bpchar", false, "bpchar[]", false, (true, true)),
        // An untyped literal on either side is read as the `char(n)` one.
        ("bpchar", false, "text", true, (true, true)),
        ("text", true, "bpchar[]", false, (true, true)),
        // A `varchar` side against a `char(n)` one is compared as `bpchar`.
        ("bpchar", false, "varchar[]", false, (true, true)),
        ("varchar", false, "bpchar[]", false, (true, true)),
        // `text` / `name` against `char(n)`: the `char(n)` side through
        // `rtrim`, the text side as it is.
        ("bpchar", false, "text[]", false, (true, false)),
        ("bpchar", false, "name[]", false, (true, false)),
        ("text", false, "bpchar[]", false, (false, true)),
        // No `char(n)` side: nothing is trimmed.
        ("text", false, "text[]", false, (false, false)),
        ("varchar", false, "varchar[]", false, (false, false)),
    ] {
        assert_eq!(
            any_array_bpchar_trims(lhs, lu, array, au),
            want,
            "{lhs} op ANY ({array})"
        );
    }
}

/// An unsized `bpchar` column of a materialised source keeps its cells'
/// trailing blanks (`stored_bpchar_cell` has no width to pad back to), so a
/// predicate over it is evaluated per row, as `bpchar`, not lowered to an
/// MQL filter that reads the blanks (RP-775). So is a stored table's
/// unsized `bpchar`, whose cell keeps the value as written (RP-693); a
/// stored `char(n)` cell is written trimmed, and its predicate still lowers.
#[test]
fn a_blank_keeping_bpchar_column_is_compared_per_row() {
    let mut sized = Column::new("g", "bpchar", false);
    sized.typmod = 8;
    let mut stored = TableDef::new("t", vec![Column::new("f", "bpchar", false), sized]);
    stored.system_columns = secantus_pgcatalog::system_columns();
    let lookup = |name: &str| (name == "t").then(|| stored.clone());
    let planned = |sql: &str| match plan(sql, &lookup).expect("should plan") {
        Statement::Select(s) => (s.filter.is_empty(), s.residual.is_some()),
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for sql in [
        "SELECT f FROM (VALUES ('uu'::char(4)), ('tt')) s(f) WHERE f = 'uu'",
        "SELECT f FROM (VALUES ('uu'::char(4)), ('tt')) s(f) WHERE f IN ('uu  ', 'tt')",
        "SELECT f FROM (SELECT 'uu'::char(4) f UNION ALL SELECT 'tt') s WHERE f <> 'uu'",
    ] {
        assert_eq!(planned(sql), (true, true), "per row: {sql}");
    }
    // A sized column of the same source is stored trimmed: still a filter.
    assert_eq!(
        planned("SELECT f FROM (VALUES ('uu'::char(4)), ('tt'::char(4))) s(f) WHERE f = 'uu'"),
        (false, false)
    );
    assert_eq!(planned("SELECT f FROM t WHERE f = 'uu'"), (true, true));
    assert_eq!(planned("SELECT f FROM t WHERE g = 'uu'"), (false, false));
}

/// An IN list of more than one non-Var member compares those members as
/// the list's common type (`transformAExprIn`): against a `char(n)` operand
/// that is `bpchar`, so a `text` or `varchar` member's trailing blanks do
/// not count. A Var member, and a list with one constant, are a plain `=`
/// each, which against `text` is `texteq` (RP-792).
#[test]
fn an_in_lists_constants_take_its_common_type() {
    let calc = |sql: &str| match plan_ok(&format!("SELECT {sql}")) {
        Statement::SelectConstant(sc) => match &sc.columns[0].1 {
            ConstCol::Value(v) => v.clone(),
            other => panic!("{sql} -> {other:?}"),
        },
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    for (sql, want) in [
        ("'uu'::char(4) in ('uu  '::text, 'tt')", true),
        ("'uu'::char(4) in ('uu  '::text, 'tt'::varchar)", true),
        ("'uu'::char(4) not in ('uu  '::text, 'tt')", false),
        ("'uu'::char(4) in ('uu  '::text)", false),
        ("'uu  '::text in ('uu'::char(4), 'tt')", false),
        ("1 in (1.0, 2.5)", true),
        ("2 in ('2', 2.5)", true),
    ] {
        assert_eq!(calc(sql), Bson::Boolean(want), "{sql}");
    }
    // Evaluated per row: the column is a `$n` past the statement's
    // parameters, a Var, and the constants still meet as `bpchar`.
    let def = TableDef::new("c", vec![Column::new("f", "bpchar", false)]);
    let row = |f: &str| doc! {"_id": 1, "f": f};
    let expr = plan_check_expression("(f in ('uu  '::text, 'tt'))", &def).unwrap();
    assert_eq!(
        apply_row_expr(&expr, &row("uu  ")).unwrap(),
        Bson::Boolean(true)
    );
    assert_eq!(
        apply_row_expr(&expr, &row("vv")).unwrap(),
        Bson::Boolean(false)
    );
    let expr = plan_check_expression("('uu  '::text in (f, 'tt'))", &def).unwrap();
    assert_eq!(
        apply_row_expr(&expr, &row("uu")).unwrap(),
        Bson::Boolean(false)
    );
}

/// A constant compared with a `char(n)` column keeps its trailing blanks
/// only when the comparison is `text`'s: against a `text` or `name` value
/// PostgreSQL 15.19 casts the column to `text` (RP-685). An untyped, a
/// `char(n)` or a `varchar` constant, a longer IN list's members (coerced
/// to the list's common type) and a BETWEEN's untyped bounds compare as
/// `bpchar`, which drops them (RP-691); a one-member IN list is a plain `=`
/// (RP-793).
#[test]
fn a_char_n_column_strips_a_constant_only_for_a_bpchar_comparison() {
    let def = TableDef::new(
        "t",
        vec![Column::new("k", "int4", true), {
            let mut f = Column::new("f", "bpchar", false);
            f.typmod = 7;
            f
        }],
    );
    let lookup = |name: &str| (name == "t").then(|| def.clone());
    let planned = |sql: &str| match plan(sql, &lookup).expect("should plan") {
        Statement::Select(s) => (format!("{:?}", s.filter), s.residual.is_some()),
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    let filter = |sql: &str| planned(sql).0;
    // Against `text` or `name` the column is the parser's `(f)::text`, an
    // expression evaluated per row as PostgreSQL filters it (RP-1586):
    // the filter holds no stripped constant, and the residual compares.
    for sql in [
        "SELECT k FROM t WHERE f = 'xy  '::text",
        "SELECT k FROM t WHERE f = 'xy  '::name",
        "SELECT k FROM t WHERE f < 'xy  '::text",
        "SELECT k FROM t WHERE f BETWEEN 'xy  '::text AND 'xz'::text",
    ] {
        let (got, residual) = planned(sql);
        assert!(
            residual && !got.contains("\"xy\""),
            "per row for {sql}: {got}"
        );
    }
    // One member is a plain `=`, `text`'s (RP-793), kept with its blanks.
    for sql in [
        "SELECT k FROM t WHERE f IN ('xy  '::text)",
        "SELECT k FROM t WHERE f NOT IN ('xy  '::text)",
    ] {
        assert!(
            filter(sql).contains("\"xy  \""),
            "kept for {sql}: {}",
            filter(sql)
        );
    }
    for sql in [
        "SELECT k FROM t WHERE f = 'xy  '",
        "SELECT k FROM t WHERE f = 'xy  '::varchar",
        "SELECT k FROM t WHERE f IN ('xy  ', 'q')",
        "SELECT k FROM t WHERE f IN ('xy  '::text, 'q'::text)",
        "SELECT k FROM t WHERE f NOT IN ('xy  ', 'q')",
        "SELECT k FROM t WHERE f BETWEEN 'xy  ' AND 'xy  '",
    ] {
        let got = filter(sql);
        assert!(
            got.contains("\"xy\"") && !got.contains("\"xy  \""),
            "stripped for {sql}: {got}"
        );
    }
}

/// The first SELECT of `sql`, as parsed.
fn parsed_select(sql: &str) -> pg_query::protobuf::SelectStmt {
    let tree = pg_query::parse(sql).expect("parses").protobuf;
    match tree.stmts[0].stmt.as_ref().and_then(|s| s.node.as_ref()) {
        Some(N::SelectStmt(s)) => (**s).clone(),
        _ => panic!("not a SELECT"),
    }
}

/// The written form of each select-list target: `q.c` or `q.*`.
fn target_refs(s: &pg_query::protobuf::SelectStmt) -> Vec<String> {
    s.target_list
        .iter()
        .map(|t| match t.node.as_ref() {
            Some(N::ResTarget(rt)) => match rt.val.as_deref().and_then(|v| v.node.as_ref()) {
                Some(N::ColumnRef(c)) => c
                    .fields
                    .iter()
                    .map(|f| match f.node.as_ref() {
                        Some(N::String(s)) => s.sval.clone(),
                        Some(N::AStar(_)) => "*".to_string(),
                        _ => "?".to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join("."),
                _ => "?".to_string(),
            },
            _ => "?".to_string(),
        })
        .collect()
}

#[test]
fn a_star_over_an_outer_from_item_is_its_columns() {
    // RP-517: `ExpandColumnRefStar` expands `q.*` with whichever level's
    // RTE answers to `q`; a star the subquery's own FROM binds is its own.
    let outer = parsed_select("select 1 from t, (values (1, 2)) v(a, c)");
    let depth = correlated::push_outer_from(&outer.from_clause);
    let mut inner = parsed_select("select v.*, t.*, x.*, w.* from (select 1) x");
    correlated::expand_outer_stars(&mut inner, &lookup);
    let mut own = parsed_select("select v.* from (values (9)) v(z)");
    correlated::expand_outer_stars(&mut own, &lookup);
    correlated::pop_outer_from(depth);
    assert_eq!(
        target_refs(&inner),
        ["v.a", "v.c", "t.id", "t.name", "t.n", "x.*", "w.*"]
    );
    assert_eq!(target_refs(&own), ["v.*"]);
}

/// A `bpchar` value assigned to `text`, `varchar` or `name` drops its
/// trailing blanks (`rtrim1`, `bpchar_name` on PostgreSQL 15.19; RP-672).
/// (One assigned to `bpchar` is stored trimmed, as every `char(n)` value
/// is here; an unsized column's blanks are RP-693.)
#[test]
fn bpchar_assigned_to_a_string_type_drops_its_blanks() {
    let padded = || Bson::String("xy  ".into());
    for target in ["text", "varchar", "name"] {
        assert_eq!(
            assign_value(padded(), "bpchar", target).unwrap(),
            Bson::String("xy".into()),
            "{target}"
        );
    }
    assert_eq!(
        assign_value(padded(), "text", "text").unwrap(),
        padded(),
        "a text value keeps its blanks"
    );
}

/// An untyped literal a VALUES column or a set operation reads as `bpchar`
/// keeps its trailing blanks: the column has no modifier, and `bpcharin` at
/// -1 keeps the text as written (`(values ('a'::char(3)), ('b ')) s(f)` is
/// `b `, 2 bytes, on PostgreSQL 15.19; RP-804). A `char(3)` member keeps
/// its padding, as it did.
#[test]
fn an_untyped_literal_read_as_bpchar_keeps_its_blanks() {
    let tz = TimeZoneSetting::Utc;
    assert_eq!(
        cast_unknown_text_to("b ", "bpchar", &tz).unwrap(),
        Bson::String("b ".into())
    );
    assert_eq!(
        cast_text_to("b ", "bpchar", &tz).unwrap(),
        Bson::String("b".into()),
        "a stored char(n) value is still trimmed"
    );
    assert_eq!(
        cast_unknown_text_to("7", "int4", &tz).unwrap(),
        Bson::Int32(7)
    );
    match plan_ok("values ('a'::char(3)), ('b '), (null)") {
        Statement::ValuesConstant(vc) => {
            assert_eq!(vc.types, vec!["bpchar".to_string()]);
            assert_eq!(vc.typmods, Some(vec![-1]));
            assert_eq!(
                vc.rows,
                vec![
                    vec![Bson::String("a  ".into())],
                    vec![Bson::String("b ".into())],
                    vec![Bson::Null],
                ]
            );
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

#[test]
fn a_field_of_an_outer_whole_row_is_its_column() {
    // RP-699: `(v).a` over an outer FROM item's whole row is `v.a`, and
    // `(v).*` is `v.*`, which the star expansion then reads; a name this
    // level binds, one of its columns and a FROM function's whole row stay
    // field selections.
    let outer =
        parsed_select("select 1 from t, (values (1, 2)) v(a, c), generate_series(1, 2) f(x)");
    let depth = correlated::push_outer_from(&outer.from_clause);
    let mut inner = parsed_select("select (v).a, (v).*");
    correlated::outer_field_selections(&mut inner, &lookup, &[]).unwrap();
    correlated::expand_outer_stars(&mut inner, &lookup);
    let mut own = parsed_select("select (v).a from (values (7)) w(v)");
    correlated::outer_field_selections(&mut own, &lookup, &[]).unwrap();
    let mut bound = parsed_select("select (v).a from (values (7)) v(a)");
    correlated::outer_field_selections(&mut bound, &lookup, &[]).unwrap();
    // RP-702: the function's whole row is its integer value, so a field of
    // it is 42809.
    let mut function = parsed_select("select (f).x");
    let refused = correlated::outer_field_selections(&mut function, &lookup, &[]);
    correlated::pop_outer_from(depth);
    assert!(
        matches!(refused, Err(Error::Sqlstate("42809", ref m)) if m.contains("type integer")),
        "{refused:?}"
    );
    assert_eq!(target_refs(&inner), ["v.a", "v.a", "v.c"]);
    assert_eq!(target_refs(&own), ["?"]);
    assert_eq!(target_refs(&bound), ["?"]);
}

/// `transformAExprIn` reads an IN list's untyped members as a type when the
/// statement is analysed (RP-806): the common type of the left operand and
/// the members with no Var when there are more than one of them, otherwise
/// the left operand's. A member that type's input refuses is its 22P02 at
/// planning, before any row is compared, even one past a member that
/// matches; each measured on PostgreSQL 15.19.
#[test]
fn an_in_lists_untyped_member_is_read_as_the_lists_type_at_planning() {
    // (statement, message, 0-based location: PostgreSQL's position less one)
    for (sql, want, at) in [
        (
            "select n in (1, 'x') from t",
            "invalid input syntax for type integer: \"x\"",
            16,
        ),
        (
            "select 1 in (1, 'x')",
            "invalid input syntax for type integer: \"x\"",
            16,
        ),
        // One member with no Var: a plain `=`, read as the left operand's
        // type.
        (
            "select n in (id, 'x') from t",
            "invalid input syntax for type integer: \"x\"",
            17,
        ),
        // The common type of `int4` and `numeric` is `numeric`.
        (
            "select n in (1.5, 'x') from t",
            "invalid input syntax for type numeric: \"x\"",
            18,
        ),
        // NOT IN coerces the same way.
        (
            "select n not in (2, '1.5') from t",
            "invalid input syntax for type integer: \"1.5\"",
            20,
        ),
    ] {
        take_error_location();
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), "22P02", "for {sql}: {err}");
        assert_eq!(err.to_string(), want, "for {sql}");
        assert_eq!(take_error_location(), Some(at), "for {sql}");
    }
    // A member the type reads is no error.
    for sql in [
        "select n in (1, '2') from t",
        "select n in (1, ' 2 ', null) from t",
        "select n in (1.5, '1.5') from t",
        "select 1::int2 in (1, '70000')",
        "select name in ('a', 'x') from t",
    ] {
        assert!(analysed(sql).is_ok(), "{sql}: {:?}", analysed(sql).err());
    }
}

/// A CHECK constraint is coerced to boolean as `cookConstraint` does it
/// (RP-811): 42804 under the test's or the clause's name at the argument's
/// leftmost token, after any missing column written before it, and with no
/// position at all under ALTER TABLE, whose parse state has no query text.
/// Measured on PostgreSQL 15.19.
#[test]
fn a_check_constraint_is_coerced_to_boolean() {
    for (sql, state, want, at) in [
        (
            "create table c (x int check (x))",
            "42804",
            "argument of CHECK",
            29,
        ),
        (
            "create table c (x int check (x is true))",
            "42804",
            "argument of IS TRUE",
            29,
        ),
        (
            "create table c (x int check (x and y))",
            "42804",
            "argument of AND",
            29,
        ),
        (
            "create table c (x int check (y and x))",
            "42703",
            "\"y\"",
            29,
        ),
        ("create table c (x int check (x + y))", "42703", "\"y\"", 33),
        (
            "create table c (x int check ((x is true) = y))",
            "42804",
            "IS TRUE",
            30,
        ),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err("should refuse");
        assert_eq!(err.sqlstate(), state, "for {sql} (got {err})");
        assert!(err.to_string().contains(want), "for {sql}: {err}");
        assert!(!error_unpositioned(), "for {sql}");
        assert_eq!(
            crate::errpos::error_position(sql, state, &err.to_string()),
            Some(at as usize + 1),
            "for {sql}"
        );
    }
    for sql in [
        "create table c (x int check (x > 0))",
        "create table c (x int check ('t'))",
        "create table c (x int check (null))",
        "create table c (x bool check (x))",
    ] {
        plan(sql, &lookup).expect("should plan");
    }
    for sql in [
        "alter table t add check (n)",
        "alter table t add constraint k check (n is false)",
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err("should refuse");
        assert_eq!(err.sqlstate(), "42804", "for {sql} (got {err})");
        assert_eq!(
            crate::errpos::error_position(sql, "42804", &err.to_string()),
            None,
            "for {sql}"
        );
        // Every ask answers none (the server asks twice), until the next
        // statement is planned.
        assert!(error_unpositioned(), "for {sql}");
        take_error_location();
        assert!(!error_unpositioned(), "for {sql}");
    }
}

/// A CHECK may name its table's whole row (RP-860): `t.*` and a bare `t`
/// are the whole-row Var, stored as `pg_get_constraintdef` prints it;
/// `(t).x` is the column `x`, which names the constraint; `ROW(t.*)` is a
/// row of the columns. Another relation's row, a field the row lacks and
/// the row as the whole condition are refused where PostgreSQL 15.19
/// refuses them.
#[test]
fn a_check_takes_its_tables_whole_row() {
    for (sql, name, text) in [
        (
            "create table w (x int check ((w.*) is not null))",
            "w_check",
            "CHECK ((w.* IS NOT NULL))",
        ),
        (
            "create table w (x int, y text, check (w is not null))",
            "w_check",
            "CHECK ((w.* IS NOT NULL))",
        ),
        (
            "create table w (x int, y int, check (row(w.*) is not null))",
            "w_check",
            "CHECK ((ROW(x, y) IS NOT NULL))",
        ),
        (
            "create table w (x int, y text, check (w::text <> '(1,a)'))",
            "w_check",
            "CHECK (((w.*)::text <> '(1,a)'::text))",
        ),
        (
            "create table w (x int, check ((w).x > 0))",
            "w_x_check",
            "CHECK ((x > 0))",
        ),
        (
            "create table w (x int, check ((w.*) = row(1)::w))",
            "w_check",
            "CHECK ((w.* = ROW(1)::w))",
        ),
    ] {
        let Statement::CreateTable(def, _) = plan_ok(sql) else {
            panic!("{sql} is not a CREATE TABLE");
        };
        let [check] = def.check_constraints.as_slice() else {
            panic!("{sql}: {:?}", def.check_constraints);
        };
        assert_eq!(check.name, name, "for {sql}");
        // Once created, the table's row type is published.
        set_user_composites(vec![(
            "w".into(),
            16400,
            def.columns
                .iter()
                .map(|c| (c.name.clone(), c.pg_type.clone()))
                .collect(),
        )]);
        let printed = crate::check_constraint_text(&check.expression, &def);
        let planned = crate::plan_check_expression(&check.expression, &def);
        set_user_composites(Vec::new());
        assert_eq!(printed, text, "for {sql}");
        planned.expect("plans per row");
    }
    for (sql, state, message, at) in [
        (
            "create table w (x int, check ((w.*).nosuch > 0))",
            "42703",
            "column w.nosuch does not exist",
            31,
        ),
        (
            "create table w (x int, check ((w).nosuch > 0))",
            "42703",
            "column w.nosuch does not exist",
            31,
        ),
        (
            "create table w (x int, check (other.* is not null))",
            "42P01",
            "missing FROM-clause entry for table \"other\"",
            30,
        ),
        (
            "create table w (x int, check (w.*))",
            "42804",
            "argument of CHECK must be type boolean, not type w",
            30,
        ),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err("should refuse");
        assert_eq!(err.sqlstate(), state, "for {sql} (got {err})");
        assert_eq!(err.to_string(), message, "for {sql}");
        assert_eq!(
            crate::errpos::error_position(sql, state, &err.to_string()),
            Some(at as usize + 1),
            "for {sql}"
        );
    }
}

/// A system column other than `tableoid` in a CHECK is 42P10 where
/// `scanNSItemForColumn` meets it (RP-816): after a missing column written
/// before it, before an argument refused after it, and with no position
/// under ALTER TABLE. Measured on PostgreSQL 15.19.
#[test]
fn a_system_column_in_a_check_constraint_is_refused() {
    let refused =
        |col: &str| format!("system column \"{col}\" reference in check constraint is invalid");
    for (sql, state, want, at) in [
        (
            "create table c (x int check (xmin))",
            "42P10",
            refused("xmin"),
            29,
        ),
        (
            "create table c (x int check (xmin = '1'))",
            "42P10",
            refused("xmin"),
            29,
        ),
        (
            "create table c (x int, check (c.xmin = '1'))",
            "42P10",
            refused("xmin"),
            30,
        ),
        (
            "create table c (x int check (ctid is not null))",
            "42P10",
            refused("ctid"),
            29,
        ),
        (
            "create table c (x int check (cmin = cmax))",
            "42P10",
            refused("cmin"),
            29,
        ),
        (
            "create table c (x int check (xmin = '1' and y = 1))",
            "42P10",
            refused("xmin"),
            29,
        ),
        (
            "create table c (x int check ((xmin = '1') = x))",
            "42P10",
            refused("xmin"),
            30,
        ),
        (
            "create table c (x int check (y = 1 and xmin = '1'))",
            "42703",
            "column \"y\" does not exist".to_string(),
            29,
        ),
        (
            "create table c (x int check (x and xmin = '1'))",
            "42804",
            "argument of AND must be type boolean, not type integer".to_string(),
            29,
        ),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err("should refuse");
        assert_eq!(err.sqlstate(), state, "for {sql} (got {err})");
        assert_eq!(err.to_string(), want, "for {sql}");
        assert_eq!(
            crate::errpos::error_position(sql, state, &err.to_string()),
            Some(at as usize + 1),
            "for {sql}"
        );
    }
    for (sql, col) in [
        ("alter table t add check (xmin = '1')", "xmin"),
        ("alter table t add constraint k check (xmax = '1')", "xmax"),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err("should refuse");
        assert_eq!(err.sqlstate(), "42P10", "for {sql} (got {err})");
        assert_eq!(err.to_string(), refused(col), "for {sql}");
        assert_eq!(
            crate::errpos::error_position(sql, "42P10", &err.to_string()),
            None,
            "for {sql}"
        );
        take_error_location();
    }
}

/// GRANT and REVOKE find their routine with `LookupFuncWithArgs`, which has
/// no parse position: a signature no routine has is 42883 with none, as
/// from DROP / ALTER / COMMENT (PostgreSQL 15.19, RP-520). A call's missing
/// function still points at its name.
#[test]
fn grant_revoke_missing_routine_has_no_position() {
    for (sql, message) in [
        (
            "grant execute on function gc(bool) to public",
            "function gc(boolean) does not exist",
        ),
        (
            "grant execute on procedure gc(bool) to public",
            "procedure gc(boolean) does not exist",
        ),
        (
            "REVOKE execute on function gc(bool) from public",
            "function gc(boolean) does not exist",
        ),
        (
            "revoke grant option for execute on function public.gc(int) from public",
            "function public.gc(integer) does not exist",
        ),
    ] {
        take_error_location();
        assert_eq!(error_position(sql, "42883", message), None, "for {sql}");
    }
    take_error_location();
    assert_eq!(
        error_position(
            "select gc(true)",
            "42883",
            "function gc(boolean) does not exist"
        ),
        Some(8)
    );
}

/// A literal in the select list of a query with a FROM item is typed by its
/// node, as PostgreSQL types it: `1.5` is `numeric` and `B'101'` is `bit`,
/// which their decoded values alone do not say. Both were `text`, so the
/// client read a string and `insert into t (x) select 1.5 from t` was 42804
/// (RP-843; measured on PostgreSQL 15.19, 2026-11-10).
#[test]
fn a_select_list_literal_over_a_from_item_is_typed_by_its_node() {
    let const_types = |sql: &str| -> Vec<String> {
        match plan_ok(sql) {
            Statement::Select(s) => s
                .casts
                .iter()
                .map(|c| match c {
                    Some(ColumnExpr::Const { result_type, .. }) => result_type.clone(),
                    other => panic!("{sql}: {other:?}"),
                })
                .collect(),
            other => panic!("{sql}: {other:?}"),
        }
    };
    let want = ["numeric", "numeric", "bit", "int4", "int8", "bool", "text"];
    for from in ["t", "generate_series(1, 2) g"] {
        assert_eq!(
            const_types(&format!(
                "select 1.5, 1e-3, B'101', 1, 15000000000, true, 'x' from {from}"
            )),
            want,
            "from {from}"
        );
    }
}

/// `sql`'s select list after `whole_row_star_rewrite`, deparsed; `None`
/// when it rewrote nothing.
fn whole_row_star(sql: &str) -> Option<String> {
    let parsed = pg_query::parse(sql).unwrap();
    let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
        .stmt
        .as_ref()
        .and_then(|n| n.node.as_ref())
    else {
        panic!("not a SELECT: {sql}");
    };
    let out = whole_row_star_rewrite(s, &lookup)?;
    let tree = pg_query::protobuf::ParseResult {
        version: parsed.protobuf.version,
        stmts: vec![pg_query::protobuf::RawStmt {
            stmt: Some(Box::new(pg_query::protobuf::Node {
                node: Some(N::SelectStmt(Box::new(out))),
            })),
            stmt_location: 0,
            stmt_len: 0,
        }],
    };
    Some(pg_query::deparse(&tree).unwrap())
}

#[test]
fn a_whole_row_star_is_the_items_star() {
    // PostgreSQL 15.19 (RP-704): `transformIndirection` reads `(v)` as the
    // FROM item's whole row when no column is named `v`, and expands its
    // star as `v.*` does.
    assert_eq!(
        whole_row_star("select 0 as k, (v).* from (values (1)) v(a)").as_deref(),
        Some("SELECT 0 AS k, v.* FROM (VALUES (1)) v(a)")
    );
    assert_eq!(
        whole_row_star("select (x).* from t x").as_deref(),
        Some("SELECT x.* FROM t x")
    );
    // `(v.*).*` is the row whatever the item's columns are called.
    assert_eq!(
        whole_row_star("select (v.*).* from (values (1)) v(v)").as_deref(),
        Some("SELECT v.* FROM (VALUES (1)) v(v)")
    );
    // A column of the name wins: `(v).*` of an integer is PostgreSQL's
    // 42809, as is a one-column function's alias, whose whole row is its
    // scalar value.
    assert_eq!(whole_row_star("select (v).* from (values (1)) v(v)"), None);
    assert_eq!(whole_row_star("select (name).* from t name"), None);
    assert_eq!(
        whole_row_star("select (f).* from generate_series(1, 2) f(x)"),
        None
    );
    // A name no FROM item has is left to be reported as a missing column.
    assert_eq!(whole_row_star("select (q).* from t"), None);
}

/// `numeric_int2` / `numeric_int4_opt_error` / `numeric_int8` (RP-749,
/// measured on PostgreSQL 15.19): out of range is 22003 naming the target
/// type and quoting no value; NaN and +/-Infinity are 0A000.
#[test]
fn numeric_to_integer_errors_match_postgres() {
    let cases = [
        ("1e20", "int4", "22003", "integer out of range"),
        ("-3e9", "int4", "22003", "integer out of range"),
        ("2147483647.5", "int4", "22003", "integer out of range"),
        ("1e20", "int2", "22003", "smallint out of range"),
        ("40000", "int2", "22003", "smallint out of range"),
        ("1e30", "int8", "22003", "bigint out of range"),
        ("NaN", "int4", "0A000", "cannot convert NaN to integer"),
        ("NaN", "int2", "0A000", "cannot convert NaN to smallint"),
        ("NaN", "int8", "0A000", "cannot convert NaN to bigint"),
        (
            "Infinity",
            "int4",
            "0A000",
            "cannot convert infinity to integer",
        ),
        (
            "-Infinity",
            "int2",
            "0A000",
            "cannot convert infinity to smallint",
        ),
        (
            "Infinity",
            "int8",
            "0A000",
            "cannot convert infinity to bigint",
        ),
    ];
    for (text, target, state, message) in cases {
        let err = cast_value(numeric::parse_numeric(text).unwrap(), target).unwrap_err();
        assert_eq!(
            (err.sqlstate(), err.to_string().as_str()),
            (state, message),
            "{text}::{target}"
        );
    }
    assert_eq!(
        cast_value(numeric::parse_numeric("-2147483648.4").unwrap(), "int4").unwrap(),
        Bson::Int32(i32::MIN)
    );
    assert_eq!(
        cast_value(numeric::parse_numeric("-32768.4").unwrap(), "int2").unwrap(),
        Bson::Int32(-32768)
    );
}

/// `make_row_comparison_op` holds two row constructors to each other's
/// length before any operator is looked up, at the operator (RP-849):
/// 42601 for rows of different lengths, then 0A000 for rows of none --
/// for `=`, `<>` and an ordering operator alike, each item of a row IN
/// list, and a subquery of no columns. `IS DISTINCT FROM` is
/// `make_row_distinct_op`, which has the first check only. Locations are
/// PostgreSQL 15.19's, less one (it counts from 1).
#[test]
fn a_row_comparison_is_held_to_its_rows_lengths() {
    for (sql, state, want, at) in [
        (
            "select row() = row()",
            "0A000",
            "cannot compare rows of zero length",
            13,
        ),
        (
            "select row() <> row()",
            "0A000",
            "cannot compare rows of zero length",
            13,
        ),
        (
            "select row() < row()",
            "0A000",
            "cannot compare rows of zero length",
            13,
        ),
        (
            "select row()  in  (row())",
            "0A000",
            "cannot compare rows of zero length",
            14,
        ),
        (
            "select row() in (select)",
            "0A000",
            "cannot compare rows of zero length",
            13,
        ),
        (
            "select row() <> all (select)",
            "0A000",
            "cannot compare rows of zero length",
            13,
        ),
        (
            "select row() = (select)",
            "0A000",
            "cannot compare rows of zero length",
            13,
        ),
        (
            "select row(1) < row(1, 2)",
            "42601",
            "unequal number of entries in row expressions",
            14,
        ),
        (
            "select row(1, 2) in (row(1, 2), row(1))",
            "42601",
            "unequal number of entries in row expressions",
            17,
        ),
        (
            "select row(1) is distinct from row(1, 2)",
            "42601",
            "unequal number of entries in row expressions",
            14,
        ),
    ] {
        take_error_location();
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), state, "for {sql} (got {err})");
        assert!(err.to_string().contains(want), "for {sql}: {err}");
        assert_eq!(take_error_location(), Some(at), "for {sql}");
    }
    // The operands are transformed first: a column nothing has is its
    // 42703, and two rows of no fields are not distinct.
    take_error_location();
    let err = analysed("select row() = row(nosuch)").expect_err("should refuse");
    assert_eq!(err.sqlstate(), "42703", "got {err}");
    analysed("select row() is distinct from row()").expect("analysed clean");
}

/// A call qualified with a schema that does not exist is that schema's
/// 3F000 at the call, a built-in's name included (RP-485); an analysis
/// error PostgreSQL meets first -- the FROM clause's, the call's own
/// argument's -- comes first, and the call found nowhere does not.
/// Measured on PostgreSQL 15.19.
#[test]
fn a_call_in_a_missing_schema_is_3f000() {
    let missing = r#"schema "nosuch_schema" does not exist"#;
    for sql in [
        "select nosuch_schema.f()",
        "select 1 + nosuch_schema.f(1)",
        "select nosuch_schema.abs(-2)",
        "select nosuch_schema.count(*)",
        "select nosuch_schema.f(), realmissing()",
        "select * from t where nosuch_schema.f(n)",
        "values (1), (nosuch_schema.f())",
    ] {
        take_error_location();
        let err = plan(sql, &lookup).unwrap_err();
        assert_eq!(
            (err.sqlstate(), err.to_string().as_str()),
            ("3F000", missing),
            "{sql}"
        );
    }
    take_error_location();
    plan("select 1 + nosuch_schema.f(1)", &lookup).unwrap_err();
    assert_eq!(take_error_location(), Some(11));
    for (sql, sqlstate) in [
        ("select nosuch_schema.f() from nosuch_table", "42P01"),
        ("select nosuch_schema.f(nosuch_col) from t", "42703"),
    ] {
        assert_eq!(
            plan(sql, &lookup).unwrap_err().sqlstate(),
            sqlstate,
            "{sql}"
        );
    }
    // Schemas that exist are left to the lookup.
    let err = plan("select pg_catalog.abs(-2), public.f()", &lookup).unwrap_err();
    assert_ne!(err.sqlstate(), "3F000");
}

/// A DEFAULT is analysed when CREATE TABLE declares it, as `cookDefault`
/// analyses it, at the first token that fails (RP-881; locations measured
/// on PostgreSQL 15.19, which reports them one-based).
#[test]
fn create_table_analyses_each_default() {
    for (sql, sqlstate, message, at) in [
        (
            "create table t881c (a int, b int default a)",
            "0A000",
            "cannot use column reference in DEFAULT expression",
            41,
        ),
        (
            "create table t881c (a int default (select 1))",
            "0A000",
            "cannot use subquery in DEFAULT expression",
            34,
        ),
        (
            "create table t881c (a int default sum(1))",
            "42803",
            "aggregate functions are not allowed in DEFAULT expressions",
            34,
        ),
        (
            "create table t881c (a int default row_number() over ())",
            "42P20",
            "window functions are not allowed in DEFAULT expressions",
            34,
        ),
        (
            "create table t881c (a int default generate_series(1, 2))",
            "0A000",
            "set-returning functions are not allowed in DEFAULT expressions",
            34,
        ),
        (
            "create table t881c (a int default abs(1) over ())",
            "42809",
            "OVER specified, but abs is not a window function nor an aggregate function",
            34,
        ),
        (
            "create table t881c (a int default nosuch_fn(b))",
            "0A000",
            "cannot use column reference in DEFAULT expression",
            44,
        ),
        (
            "create table t881c (a int default abs(nosuch_fn()))",
            "0A000",
            "function nosuch_fn()",
            38,
        ),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), sqlstate, "{sql}: {err}");
        assert!(err.to_string().starts_with(message), "{sql}: {err}");
        assert_eq!(take_error_location(), Some(at), "{sql}");
    }
    let Statement::CreateTable(def, _) = plan_ok(
        "create table t881c (a int default abs(-1) + length('xy'), b timestamptz default now())",
    ) else {
        panic!("not a CREATE TABLE");
    };
    assert_eq!(def.columns[0].default, Some(Bson::Int32(3)));
    assert!(def.columns[1].default_expr().is_some());
}

/// A constant DEFAULT whose folding raises a data error is kept as its
/// expression, for the INSERT that runs it to raise, while a string
/// literal's input error is CREATE's (RP-886, measured on PostgreSQL 15.19).
#[test]
fn a_default_that_does_not_fold_is_kept_as_its_expression() {
    for sql in [
        "create table t886 (a int default 1/0)",
        "create table t886 (a int default 2147483647 + 1)",
        "create table t886 (a int default 'x'::text::int)",
        "create table t886 (a int2 default 100000)",
    ] {
        take_error_location();
        let Statement::CreateTable(def, _) = plan_ok(sql) else {
            panic!("not a CREATE TABLE: {sql}");
        };
        assert_eq!(def.columns[0].default, None, "{sql}");
        assert!(def.columns[0].default_expr().is_some(), "{sql}");
        assert_eq!(take_error_location(), None, "{sql}");
    }
    for sql in [
        "create table t886 (a int default 'x')",
        "create table t886 (a int default 'x' + 1)",
        "create table t886 (a int default 1/0 + 'x'::int)",
    ] {
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), "22P02", "{sql}: {err}");
    }
}

/// `explain_scan_expr_quals` of a single-table SELECT over `t`.
fn scan_expr_quals(sql: &str) -> Option<Vec<ExprQual>> {
    let parsed = pg_query::parse(sql).expect("parses");
    let node = parsed.protobuf.stmts[0]
        .stmt
        .as_ref()
        .and_then(|n| n.node.clone())
        .expect("a statement");
    explain_scan_expr_quals(&node, &lookup)
}

#[test]
fn a_cast_of_a_column_is_an_expression_with_its_functions_cost() {
    // RP-354, measured on PostgreSQL 15.19: an I/O conversion is its
    // output and input functions (`n::text <> '5'` is `cost=0.00..22.50`
    // over 1,000 rows of five pages, three operators a row); a cast with
    // a function is that one call (`n::int8 > 5`, two operators).
    let q = scan_expr_quals("select * from t where n::text <> '5'").expect("priced");
    assert_eq!(q.len(), 1);
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Ne, 3));
    let q = scan_expr_quals("select * from t where n::int8 > 5").expect("priced");
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Gt, 2));
    let q = scan_expr_quals("select * from t where name::int < 3").expect("priced");
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Lt, 3));
    // A folded constant cast on the other side costs nothing.
    let q = scan_expr_quals("select * from t where n::int2 = 5::int2").expect("priced");
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Eq, 2));
    // A cast of an expression is its operators and the cast (RP-423):
    // `(n + 1)::text <> '5'` is `cost=0.00..25.00` over 1,000 rows of five
    // pages on PostgreSQL 15.20, four operators a row.
    let q = scan_expr_quals("select * from t where (n + 1)::text <> '5'").expect("priced");
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Ne, 4));
    // A numeric comparison with an integer constant, which is folded to a
    // numeric one (RP-411): the cast and `numeric_gt`, two operators a row
    // (`a::numeric > 5` is `cost=0.00..20.00 rows=333` over 1,000 rows of
    // five pages on PostgreSQL 15.20).
    let q = scan_expr_quals("select * from t where n::numeric > 5").expect("priced");
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Gt, 2));
    // A decimal literal is a numeric constant (RP-423), so an integer
    // expression beside it is cast: `(a * 1.5) > 3` is three operators a
    // row, `(((a)::numeric * 1.5) > '3'::numeric)` (PostgreSQL 15.20).
    // Beside a float it is folded to the float's constant, `'2.5'::double
    // precision`. (A bare column's `a = 5.0` lowers to its comparison, which
    // the planner reads as the cast's, RP-1769.)
    for (sql, op, operators) in [
        ("select * from t where (n * 1.5) > 3", colstats::Op::Gt, 3),
        ("select * from t where (n + 1) = 5.0", colstats::Op::Eq, 3),
        ("select * from t where n::float8 > 2.5", colstats::Op::Gt, 2),
        (
            "select * from t where (n + 1) > 3000000000",
            colstats::Op::Gt,
            2,
        ),
    ] {
        let q = scan_expr_quals(sql).unwrap_or_else(|| panic!("priced: {sql}"));
        assert_eq!((q[0].op, q[0].operators), (op, operators), "{sql}");
    }
    // A number cast to a float or numeric is folded to its constant
    // (`'1.5'::double precision`, `'5'::numeric`), and a comparison of
    // another type estimates as its operator's estimator does, an untyped
    // literal taking the other side's type: `(c)::tsquery = '''a'''::tsquery`
    // is `cost=0.00..24.50 rows=5` over 1,000 rows of seven pages, three
    // operators a row; its `<>` `rows=995`, its `<` `rows=333` (PostgreSQL
    // 15.20).
    for (sql, op, operators) in [
        (
            "select * from t where (n * 1.5::float8) > 3",
            colstats::Op::Gt,
            3,
        ),
        (
            "select * from t where (n + 5::numeric) > 3",
            colstats::Op::Gt,
            3,
        ),
        (
            "select * from t where name::tsquery = 'a'::tsquery",
            colstats::Op::Eq,
            3,
        ),
        (
            "select * from t where name::tsquery = 'a'",
            colstats::Op::Eq,
            3,
        ),
        (
            "select * from t where name::tsquery <> 'a'",
            colstats::Op::Ne,
            3,
        ),
        (
            "select * from t where 'a' < name::tsquery",
            colstats::Op::Gt,
            3,
        ),
        (
            "select * from t where name::inet = '1.2.3.4'",
            colstats::Op::Eq,
            3,
        ),
    ] {
        let q = scan_expr_quals(sql).unwrap_or_else(|| panic!("priced: {sql}"));
        assert_eq!((q[0].op, q[0].operators), (op, operators), "{sql}");
    }
    // A box's `<` estimates by `areasel`, which is not modelled.
    assert_eq!(
        scan_expr_quals("select * from t where name::box < '(1,1),(0,0)'"),
        None
    );
    // A decimal literal folded to a float whose output is in exponent
    // notation (`'1e+300'::double precision`) is not modelled.
    assert_eq!(
        scan_expr_quals("select * from t where n::float8 > 1e300"),
        None
    );
    // Not priced as an expression: a binary-coercible cast (a RelabelType
    // stripped before planning, RP-912, so a column qual).
    assert_eq!(
        scan_expr_quals("select * from t where name::varchar <> 'x'"),
        None
    );
    // A cast with a type modifier is the cast and the type's length
    // coercion function (`coerce_type_typmod`), one call more:
    // `n::varchar(3) <> '5'` is four operators a row on PostgreSQL 15.20
    // (`cost=0.00..35.40` over 1,270 estimated rows, `n::text <> '5'`
    // 32.23), RP-1937.
    let q = scan_expr_quals("select * from t where n::varchar(3) <> '5'").expect("priced");
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Ne, 4));
}

/// A three-part call name in another database is 0A000 naming the whole
/// name, four parts are 42601, both at the call and before its schema is
/// looked up; the session's own database leaves the schema to be looked up
/// as for two parts (RP-880). Measured on PostgreSQL 15.19.
#[test]
fn a_call_name_is_deconstructed_before_its_schema_is_looked_up() {
    set_session_database("postgres");
    for (sql, sqlstate, message, at) in [
        (
            "select a.b.c()",
            "0A000",
            "cross-database references are not implemented: a.b.c",
            7,
        ),
        (
            "select 1 + x.nosuch_schema.abs(-1)",
            "0A000",
            "cross-database references are not implemented: x.nosuch_schema.abs",
            11,
        ),
        (
            "select a.b.c.d()",
            "42601",
            "improper qualified name (too many dotted names): a.b.c.d",
            7,
        ),
        (
            "select postgres.nosuch_schema.f()",
            "3F000",
            r#"schema "nosuch_schema" does not exist"#,
            7,
        ),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).unwrap_err();
        assert_eq!(
            (
                err.sqlstate(),
                err.to_string().as_str(),
                take_error_location()
            ),
            (sqlstate, message, Some(at)),
            "{sql}"
        );
    }
    // An analysis error PostgreSQL meets first still comes first.
    assert_eq!(
        plan("select a.b.c() from nosuch_table", &lookup)
            .unwrap_err()
            .sqlstate(),
        "42P01"
    );
    // The session's own database is no cross-database reference.
    plan("select postgres.pg_catalog.abs(-2)", &lookup).expect("planned");
    set_session_database("");
}

/// RP-612: `btoidvectorcmp` answers the difference of the lengths when they
/// differ, then -1 / 1 at the first oid that differs, unsigned, as `oid.c`
/// does; NULL in, NULL out. The catalog spells the vector functions'
/// arguments by the vector's own name, so an untyped literal is read as one.
#[test]
fn btoidvectorcmp_orders_by_length_then_unsigned_oid() {
    let s = |t: &[&str]| t.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(
        funcsig::selected_args("btoidvectorcmp", &s(&["unknown", "unknown"])),
        Some(s(&["oidvector", "oidvector"]))
    );
    assert_eq!(
        funcsig::selected_args("int2vectorout", &s(&["int2vector"])),
        Some(s(&["int2vector"]))
    );
    let v = |s: &str| Bson::String(s.into());
    for (a, b, want) in [
        ("1 2", "3", 1),
        ("3", "1 2 4", -2),
        ("1 4294967295", "1 2", 1),
        ("1 2", "1 2", 0),
        ("", "", 0),
    ] {
        let got = crate::cmpfn::call("btoidvectorcmp", &[v(a), v(b)])
            .expect("a comparison function")
            .expect("compared");
        assert_eq!(got, Bson::Int32(want), "btoidvectorcmp('{a}', '{b}')");
    }
    let null = crate::cmpfn::call("btoidvectorcmp", &[Bson::Null, v("3")]);
    assert_eq!(null.expect("strict").expect("NULL"), Bson::Null);
}

/// RP-601: a vector is a true array to the polymorphic resolution, its
/// element `int2` / `oid`: `cardinality(int2vector)` and
/// `array_position(oidvector, oid)` resolve.
#[test]
fn a_vector_is_an_array_to_the_polymorphic_resolution() {
    let s = |t: &[&str]| t.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(
        funcsig::selected_args("cardinality", &s(&["int2vector"])),
        Some(s(&["anyarray"]))
    );
    assert_eq!(
        funcsig::selected_args("array_position", &s(&["oidvector", "oid"])),
        Some(s(&["anycompatiblearray", "anycompatible"]))
    );
}

#[test]
fn an_input_functions_out_of_range_error_is_at_its_literal() {
    for (sql, message) in [
        (
            "select '70000'::int2",
            "value \"70000\" is out of range for type smallint",
        ),
        (
            "select '{\"1 70000\"}'::int2vector[]",
            "value \"70000\" is out of range for type smallint",
        ),
    ] {
        take_error_location();
        assert_eq!(error_position(sql, "22003", message), Some(8), "for {sql}");
    }
    // Arithmetic overflow names no literal: no position.
    take_error_location();
    assert_eq!(
        error_position("select 2147483647 + 1", "22003", "integer out of range"),
        None
    );
}

/// An unknown parameter takes the type of a declared parameter, a cast or
/// a numeric constant beside it, and COALESCE's typed argument (RP-507).
#[test]
fn an_unknown_parameter_takes_its_typed_operands_type() {
    let none = |_: &str, _: ColumnRef<'_>| -> Option<String> { None };
    let got =
        |sql: &str, declared: &[Option<String>]| catalog_param_types_opt(sql, declared, &none);
    assert_eq!(
        got("select $1 + $2", &[Some("integer".into()), None])[1].as_deref(),
        Some("integer")
    );
    assert_eq!(got("select $1 = 1", &[None])[0].as_deref(), Some("integer"));
    assert_eq!(
        got("select $1 = 3000000000", &[None])[0].as_deref(),
        Some("bigint")
    );
    assert_eq!(
        got("select $1 = 1.5", &[None])[0].as_deref(),
        Some("numeric")
    );
    assert_eq!(
        got("select coalesce($1, 1)", &[None])[0].as_deref(),
        Some("integer")
    );
    assert_eq!(
        got("select $1::int4 + $2", &[None, None])[1].as_deref(),
        Some("int4")
    );
    assert_eq!(got("select $1 || 'x'", &[None])[0], None);
    // Where no operator takes the known type twice, the candidate's.
    assert_eq!(
        got("select $1 || $2", &[Some("integer".into()), None])[1].as_deref(),
        Some("text")
    );
    assert_eq!(
        got("select '{}'::json #>> $1", &[None])[0].as_deref(),
        Some("text[]")
    );
    assert_eq!(got("select $1 #>> '{}'::jsonb", &[None])[0], None);
}

/// A system column other than `tableoid` in a generation expression is
/// 42P10 at the reference, as on PostgreSQL 15.19 (RP-862).
#[test]
fn a_system_column_in_a_generation_expression_is_refused() {
    let sql = "create table t816 (x int, y int generated always as (xmin::text::int) stored)";
    take_error_location();
    let err = plan(sql, &lookup).expect_err("should refuse");
    assert_eq!(err.sqlstate(), "42P10", "got {err}");
    assert_eq!(
        err.to_string(),
        "cannot use system column \"xmin\" in column generation expression"
    );
    assert_eq!(
        crate::errpos::error_position(sql, "42P10", &err.to_string()),
        Some(54)
    );
    take_error_location();
    plan(
        "create table t816 (x int, y oid generated always as (tableoid) stored)",
        &lookup,
    )
    .expect("tableoid is allowed");
}

/// A CHECK's range table holds only its own table: another qualifier is
/// 42P01, and a qualified missing column is named with its qualifier at the
/// reference's start, as on PostgreSQL 15.19 (RP-861).
#[test]
fn a_checks_qualified_column_is_resolved_against_its_table() {
    for (sql, state, msg, pos) in [
        (
            "create table t816 (x int, check (other.x = 1))",
            "42P01",
            "missing FROM-clause entry for table \"other\"",
            34,
        ),
        (
            "create table t816 (x int, check (t816.nosuch = 1))",
            "42703",
            "column t816.nosuch does not exist",
            34,
        ),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err("should refuse");
        assert_eq!(err.sqlstate(), state, "got {err}");
        assert_eq!(err.to_string(), msg);
        assert_eq!(
            crate::errpos::error_position(sql, state, &err.to_string()),
            Some(pos)
        );
    }
}

/// A composite's attributes count their written bounds too (RP-663).
#[test]
fn a_composite_records_its_attributes_declared_array_dimensions() {
    let Statement::CreateComposite { ndims, .. } =
        plan_ok("CREATE TYPE c AS (p int[][], q int, r text[], s _int4)")
    else {
        panic!("not a CREATE TYPE");
    };
    assert_eq!(ndims, vec![2, 0, 1, 0]);
}

#[test]
fn an_aliased_scalar_functions_whole_row_is_its_value() {
    // RP-702: `f` of `generate_series(1, 2) f(x)` is the function's value,
    // read as its column `x`, inside an expression too.
    for sql in [
        "select f + 1 from generate_series(1, 2) f(x)",
        "select coalesce(f) from generate_series(1, 2) f(x)",
    ] {
        let parsed = pg_query::parse(sql).unwrap();
        let Some(N::SelectStmt(s)) = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.as_ref())
        else {
            panic!("not a SELECT: {sql}");
        };
        assert!(
            whole_row_rewrite(s, &lookup, &[]).unwrap().is_some(),
            "{sql}"
        );
        plan_select(s, &lookup, &[]).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
}

/// A sequence function's literal argument is read as `regclass` while the
/// DEFAULT is analysed, so a relation it does not name is 42P01 at the
/// literal (RP-888; PostgreSQL 15.19).
#[test]
fn a_regclass_literal_in_a_default_is_resolved() {
    let sql = "create table t888 (a int default nextval('nosuch_seq'))";
    take_error_location();
    let err = plan(sql, &lookup).expect_err(sql);
    assert_eq!(err.sqlstate(), "42P01", "{err}");
    assert!(err.to_string().contains("\"nosuch_seq\""), "{err}");
    assert_eq!(take_error_location(), Some(41));
}

#[test]
fn an_operator_is_resolved_after_a_reference_to_its_left() {
    // `make_op` runs after its operands are analysed (RP-447): a missing
    // column to an operator's left fails first, one to its right after.
    for (sql, state, at) in [
        ("select nosuch + (1 + true)", "42703", 7),
        ("select (1 + true) + nosuch", "42883", 10),
        ("select 1/0, nosuch", "42703", 12),
        ("select ('x' || 'y')::int + nosuch", "42703", 27),
    ] {
        take_error_location();
        let err = analysed(sql).expect_err("should refuse");
        assert_eq!(err.sqlstate(), state, "for {sql} (got {err})");
        assert_eq!(take_error_location(), Some(at), "for {sql}");
    }
}

/// A domain's CHECK (`domainAddConstraint`, no position) and a partial
/// index's WHERE (`transformIndexStmt`, at the argument) are coerced to
/// boolean (RP-813). Measured on PostgreSQL 15.19.
#[test]
fn a_domain_check_and_an_index_predicate_are_coerced_to_boolean() {
    for (sql, want, at) in [
        (
            "create domain d as int check (value)",
            "argument of CHECK must be type boolean, not type integer",
            None,
        ),
        (
            "create domain d as int check (value is true)",
            "argument of IS TRUE must be type boolean, not type integer",
            None,
        ),
        (
            "create index on t (n) where n",
            "argument of WHERE must be type boolean, not type integer",
            Some(29),
        ),
    ] {
        take_error_location();
        let err = plan(sql, &lookup).expect_err("should refuse");
        assert_eq!(err.sqlstate(), "42804", "for {sql} (got {err})");
        assert!(err.to_string().contains(want), "for {sql}: {err}");
        assert_eq!(
            crate::errpos::error_position(sql, "42804", &err.to_string()),
            at,
            "for {sql}"
        );
    }
    for sql in [
        "create domain d as int check (value > 0)",
        "create domain d as bool check (value)",
        "create index on t (n) where n > 0",
    ] {
        plan(sql, &lookup).expect("should plan");
    }
}

/// `tableoid` is the one system column a CHECK may name: the constraint is
/// created, and a bare `tableoid` is refused as a non-boolean `oid`, as on
/// PostgreSQL 15.19 (RP-859).
#[test]
fn tableoid_in_a_check_is_a_column() {
    take_error_location();
    plan(
        "create table t816 (x int check (tableoid::int > 0))",
        &lookup,
    )
    .expect("tableoid is allowed");
    take_error_location();
    let err =
        plan("create table t816 (x int check (tableoid))", &lookup).expect_err("should refuse");
    assert_eq!(err.sqlstate(), "42804", "got {err}");
    assert_eq!(
        err.to_string(),
        "argument of CHECK must be type boolean, not type oid"
    );
}

/// A write's unknown bare column is located at the reference PostgreSQL
/// transforms first -- WHERE, then RETURNING, then SET -- not at the first
/// matching word of the text, the target (RP-524).
#[test]
fn a_writes_unknown_column_is_at_the_reference_transformed_first() {
    for (sql, needle) in [
        ("update t x set name = t::text", "t::"),
        ("update t x set name = 'q' where t is null", "t is"),
        ("update t set name = zz where zz = 1", "zz = 1"),
        ("update t set name = zz returning zz", "zz\0"),
        ("delete from t where n = 1 returning zz", "zz\0"),
    ] {
        let at = format!("{sql}\0").find(needle).unwrap() as i32;
        take_error_location();
        let err = plan(sql, &lookup).expect_err(sql);
        assert_eq!(err.sqlstate(), "42703", "{sql}: {err}");
        assert_eq!(take_error_location(), Some(at), "{sql}");
    }
}

/// A RENAME COLUMN renames the column in a stored CHECK, qualified or not,
/// and leaves a string literal and the other columns alone (RP-939).
#[test]
fn rename_column_in_a_check_expression() {
    let Statement::CreateTable(def, _) =
        plan_ok("create table w (x int, z int, check (x > z and w.x::text <> 'x'))")
    else {
        panic!("not a CREATE TABLE");
    };
    let [check] = def.check_constraints.as_slice() else {
        panic!("{:?}", def.check_constraints);
    };
    let renamed =
        crate::rename_column_in_expression(&check.expression, &def, "x", "Big Y").expect("renames");
    assert_eq!(
        renamed, "\"Big Y\" > z AND w.\"Big Y\"::text <> 'x'",
        "from {}",
        check.expression
    );
    assert_eq!(
        crate::rename_column_in_expression(&check.expression, &def, "q", "r").expect("unchanged"),
        check.expression
    );
}

/// A RENAME COLUMN renames the column where an index's stored key,
/// expression and predicate name it, and nothing else in their text: a
/// literal, a field of another column, the key's suffix (RP-1054).
#[test]
fn rename_column_in_index_text() {
    let r = |text: &str, key: bool| {
        crate::rename_column_in_index_text(text, "w", "x", "Big Y", key).expect("renames")
    };
    assert_eq!(r("((x + 1))", true), "((\"Big Y\" + 1))");
    assert_eq!(r("x DESC NULLS LAST", true), "\"Big Y\" DESC NULLS LAST");
    assert_eq!(
        r("x COLLATE \"C\" text_pattern_ops", true),
        "\"Big Y\" COLLATE \"C\" text_pattern_ops"
    );
    assert_eq!(r("lower((x)::text)", true), "lower((\"Big Y\")::text)");
    assert_eq!(r("xx", true), "xx");
    assert_eq!(
        r("(x > 0) AND (w.x <> 'x')", false),
        "(\"Big Y\" > 0) AND (w.\"Big Y\" <> 'x')"
    );
    assert_eq!(r("(z).x + x", false), "(z).x + \"Big Y\"");
    assert_eq!(
        r("__coll_key('x', \"x\")", false),
        "__coll_key('x', \"Big Y\")"
    );
    assert_eq!(r("(z > 0)", false), "(z > 0)");
}

/// `reduce_outer_joins_pass2`'s kinds, in the written tree's shape
/// (RP-1118): a WHERE proving a FULL join's left side non-NULL leaves a
/// LEFT join, its right side a RIGHT one, both an inner one; an inner join
/// above proves what its ON reads, a LEFT join above passes its ON to its
/// nullable side only, and a FULL join above passes nothing. A USING join
/// is reduced too (RP-1168).
#[test]
fn outer_join_kinds_as_reduce_outer_joins_leaves_them() {
    use pg_query::protobuf::JoinType;
    fn kinds(n: &N, out: &mut Vec<JoinType>) {
        if let N::JoinExpr(j) = n {
            out.push(JoinType::try_from(j.jointype).unwrap());
            for side in [j.larg.as_deref(), j.rarg.as_deref()].into_iter().flatten() {
                if let Some(n) = side.node.as_ref() {
                    kinds(n, out);
                }
            }
        }
    }
    let reduced = |sql: &str| {
        let Ok(N::SelectStmt(s)) = parse_one(sql) else {
            panic!("{sql}");
        };
        let r = joins::reduced_join_kinds(&s, &|_| None);
        let mut out = Vec::new();
        for item in &r.from_clause {
            kinds(item.node.as_ref().unwrap(), &mut out);
        }
        out
    };
    use JoinType::{JoinFull as F, JoinInner as I, JoinLeft as L, JoinRight as R};
    let f = "select 1 from e full join k on e.a = k.a";
    assert_eq!(reduced(f), [F]);
    assert_eq!(reduced(&format!("{f} where e.a > 0")), [L]);
    assert_eq!(reduced(&format!("{f} where k.a > 0")), [R]);
    assert_eq!(
        reduced(&format!("{f} where e.a > 0 and k.b is not null")),
        [I]
    );
    assert_eq!(reduced(&format!("{f} join e e2 on e2.a = e.a")), [I, L]);
    assert_eq!(
        reduced(&format!(
            "select 1 from e e2 left join ({}) on e2.a = e.a",
            &f[14..]
        )),
        [L, L]
    );
    assert_eq!(
        reduced(&format!(
            "select 1 from ({}) left join e e2 on e2.a = e.a",
            &f[14..]
        )),
        [L, F]
    );
    assert_eq!(
        reduced(&format!(
            "select 1 from e e2 full join ({}) on e2.a = e.a",
            &f[14..]
        )),
        [F, F]
    );
    assert_eq!(
        reduced(
            "select 1 from e left join k on e.a = k.a left join e e2 on e2.a = k.a where e2.b > ''"
        ),
        [I, I]
    );
    // A USING join is reduced as any other is (RP-1168); its merged
    // column stays the parser's `COALESCE`, which proves nothing here.
    assert_eq!(
        reduced("select 1 from e full join k using (a) where e.a > 0"),
        [L]
    );
    assert_eq!(
        reduced("select 1 from e full join k using (a) where a > 0"),
        [F]
    );
}

/// A set operation's leaf sides record where each column is, as
/// `exprLocation` finds the analysed target: a cast of an untyped literal
/// at the literal, any other expression at its leftmost token, a `*` at
/// its column reference for every column it expands to, a `VALUES` side
/// nowhere, and a nested set operation not at all (the executor takes its
/// columns from the expressions its common types came from). PostgreSQL
/// 15.19 positions, RP-1087.
#[test]
fn a_set_operation_records_each_leaf_sides_column_locations() {
    let sides = |sql: &str| match plan_ok(sql) {
        Statement::SetOp(s) => (s.left_locations, s.right_locations),
        other => panic!("wrong statement for {sql}: {other:?}"),
    };
    let sql = "select 1, 2, 3, 4 union select cast(null as text), cast(1 as text), text 'a', 'a'::text || 'b'";
    let at = |needle: &str| i32::try_from(sql.find(needle).expect(needle)).ok();
    let (left, right) = sides(sql);
    assert_eq!(left, vec![at("1,"), at("2,"), at("3,"), at("4 ")]);
    assert_eq!(
        right,
        vec![at("null"), at("cast(1"), at("'a',"), at("'a'::text ||")]
    );
    let (_, right) = sides("select 1, 2, 3 union select * from t");
    assert_eq!(right, vec![Some(28); 3]);
    let (left, right) = sides("values (1, 2) union select 'a'::text, 2");
    assert_eq!(left, vec![Some(-1), Some(-1)]);
    assert_eq!(right, vec![Some(27), Some(38)]);
    let (left, right) = sides("(select 1 union select 2) union select 3");
    assert!(left.is_empty());
    assert_eq!(right, vec![Some(39)]);
}

/// A LEFT join's class is judged as `reduce_outer_joins` leaves the join
/// (RP-1148): a strict WHERE conjunct on the nullable side makes it inner,
/// so its ON's equality joins the class and two constants contradict. A
/// LEFT join the WHERE does not reduce keeps its ON out of the classes,
/// but two constants on its preserved side make it dummy (RP-1495).
#[test]
fn join_const_contradiction_reads_the_reduced_join() {
    let lookup = |name: &str| {
        matches!(name, "e" | "k").then(|| {
            TableDef::new(
                name,
                vec![
                    Column::new("a", "int4", true),
                    Column::new("b", "text", false),
                ],
            )
        })
    };
    let contradicts = |sql: &str| join_const_contradiction(&parse_one(sql).unwrap(), &lookup);
    let left = "select * from e left join k on e.a = k.a";
    assert!(contradicts(&format!("{left} where e.a = 3 and k.a = 4")));
    assert!(!contradicts(&format!("{left} where e.a = 3 and k.a = 3")));
    assert!(!contradicts(&format!("{left} where e.a = 3")));
    assert!(!contradicts(
        "select * from e left join k on e.a = k.a and k.a = 4 where e.a = 3"
    ));
    assert!(!contradicts(&format!(
        "{left} where e.a = 3 and (k.a = 4 or k.b is null)"
    )));
    assert!(contradicts(&format!("{left} where e.a = 3 and e.a = 4")));
    assert!(!contradicts(&format!("{left} where e.a = 3 and e.a = 3")));
    assert!(contradicts(
        "select * from k right join e on e.a = k.a where e.a = 3 and e.a = 4"
    ));
    assert!(!contradicts(
        "select * from e left join k on e.a = k.a and k.a = 3 and k.a = 4"
    ));
    assert!(!contradicts(
        "select * from e left join (k join k k2 on k.a = 3 and k.a = 4) on e.a = k.a"
    ));
    // The WHERE makes the FULL join a LEFT one preserving `e`.
    assert!(contradicts(
        "select * from e full join k on e.a = k.a where e.b = 'x' and e.b = 'y'"
    ));
}

/// The select an aggregate's joined rows are filtered in is told from a
/// subquery the query wrote, and is absent where the WHERE is a filter
/// (RP-1302).
#[test]
fn filtered_join_is_only_the_planners_own_select() {
    let lookup = |name: &str| {
        matches!(name, "e" | "k").then(|| {
            TableDef::new(
                name,
                vec![
                    Column::new("a", "int4", true),
                    Column::new("b", "text", false),
                ],
            )
        })
    };
    let filtered = |sql: &str| match plan(sql, &lookup).expect("should plan") {
        Statement::Aggregate(agg) => agg
            .filtered_join()
            .map(|sel| (!sel.filter.is_empty(), sel.residual.is_some())),
        other => panic!("wrong statement: {other:?}"),
    };
    let join = "from e join k on e.a = k.a";
    let own = filtered(&format!("select count(*) {join} where length(e.b) > 1"));
    assert!(matches!(own, Some((_, true))), "{own:?}");
    assert!(filtered("select count(*) from e, k where e.a = k.a").is_some());
    // A subquery merged into the query is the query's own join.
    let merged = filtered(&format!(
        "select count(*) from (select e.b {join} where length(e.b) > 1) s"
    ));
    assert!(matches!(merged, Some((_, true))), "{merged:?}");
    for sql in [
        format!("select count(*) {join} where e.a = 3"),
        // One that stays whole.
        format!("select count(*) from (select e.b {join} where length(e.b) > 1 offset 0) s"),
        "select count(*) from e where length(b) > 1".to_string(),
    ] {
        assert_eq!(filtered(&sql), None, "{sql}");
    }
}

/// An indirection's argument is deparsed in the parentheses `c_expr` in
/// gram.y needs, and in none where it needs none, so the text parses back
/// to the same tree (RP-1352).
#[test]
fn an_indirection_deparses_to_text_that_parses() {
    for (sql, want) in [
        ("SELECT (ARRAY[1, 2])[1]", None),
        ("SELECT ((ARRAY[1, 2, 3])[2:3])[1]", None),
        ("SELECT (ARRAY(SELECT 1))[1]", None),
        ("SELECT (CASE WHEN true THEN a END)[1] FROM t", None),
        ("SELECT (COALESCE(a, b))[1] FROM t", None),
        ("SELECT (COALESCE(a, b)).f FROM t", None),
        ("SELECT (GREATEST(a, b))[1] FROM t", None),
        ("SELECT (a COLLATE \"C\")[1] FROM t", None),
        ("SELECT ('{1}')[1]", None),
        ("SELECT (f(a))[1] FROM t", None),
        ("SELECT (a).f FROM t", None),
        ("SELECT (a).f[1] FROM t", None),
        ("SELECT a[1] FROM t", None),
        ("SELECT (t.a)[1] FROM t", Some("SELECT t.a[1] FROM t")),
        ("SELECT $1[1]", None),
        ("SELECT (SELECT a)[1]", None),
    ] {
        let parsed = pg_query::parse(sql).expect("parses");
        let text = parsed.deparse().expect("deparses");
        assert_eq!(text, want.unwrap_or(sql));
        let again = pg_query::parse(&text).expect("the deparsed text parses");
        assert_eq!(again.deparse().expect("deparses again"), text);
    }
}

/// RP-423: a call's `procost` is its resolved overload's, as PostgreSQL
/// 15.19's `pg_proc` has it: `ts_rewrite(tsquery, text)` is 100 and its
/// three-argument form 1, and an untyped literal resolves the overload
/// as `func_select_candidate` reads it.
#[test]
fn a_call_costs_its_resolved_overloads_procost() {
    let s = |t: &[&str]| t.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    assert_eq!(
        sort_input::builtin_overload_procost("ts_rewrite", &s(&["tsquery", "text"])),
        Some(100.0)
    );
    assert_eq!(
        sort_input::builtin_overload_procost("ts_rewrite", &s(&["tsquery", "tsquery", "tsquery"])),
        Some(1.0)
    );
    assert_eq!(
        sort_input::builtin_overload_procost("abs", &s(&["float8"])),
        Some(1.0)
    );
    assert_eq!(
        sort_input::builtin_overload_procost("ts_rewrite", &s(&["text"])),
        None
    );
    assert_eq!(
        funcsig::call_overload("ts_rewrite", &s(&["tsquery", "unknown"])),
        Some((s(&["tsquery", "text"]), "tsquery".to_string()))
    );
    assert_eq!(
        funcsig::call_overload("numnode", &s(&["tsquery"])),
        Some((s(&["tsquery"]), "int4".to_string()))
    );
    assert_eq!(
        funcsig::call_overload("lpad", &s(&["text", "int4", "unknown"])),
        Some((s(&["text", "int4", "text"]), "text".to_string()))
    );
}

/// `storage_comparison` reads each storage form back as the one comparison
/// it lowers (RP-1416), and a user's own `OR` of the same arms as none.
#[test]
fn storage_forms_read_back_as_one_comparison() {
    let at = bson::DateTime::from_millis(1_578_182_400_000);
    for op in ["$eq", "$ne", "$gt", "$gte", "$lt", "$lte"] {
        let ts = timestamp_filter("d", op, &Bson::DateTime(at)).unwrap();
        assert_eq!(
            storage_comparison(&ts),
            Some(("d".to_string(), op, Bson::DateTime(at))),
            "timestamp {op}"
        );
        let us = Bson::Document(doc! { COMPOSITE_DATE: at, COMPOSITE_US: 123 });
        let ts = timestamp_filter("d", op, &us).unwrap();
        assert_eq!(
            storage_comparison(&ts),
            Some(("d".to_string(), op, us)),
            "{op} µs"
        );
        let n = numeric::numeric_filter("c", op, &Bson::Int32(3)).unwrap();
        let (f, got, _) = storage_comparison(&n).unwrap();
        assert_eq!((f.as_str(), got), ("c", op), "numeric {op}");
    }
    let f = float_nan_filter("f", "$gt", &Bson::Int32(3)).unwrap();
    assert_eq!(
        storage_comparison(&f),
        Some(("f".to_string(), "$gt", Bson::Int32(3)))
    );
    // `f > 3 or f = 'NaN'` is two arms, the first its own storage form.
    let user = doc! { "$or": [f.clone(), { "f": f64::NAN }] };
    assert_eq!(storage_comparison(&user), None);
    assert_eq!(storage_comparison(&doc! { "f": { "$gt": 3 } }), None);
    let list = numeric::numeric_in_filter("c", &[Bson::Int32(3), Bson::Int32(4)], true).unwrap();
    let (f, values, negated) = storage_in(&list).unwrap();
    assert_eq!((f.as_str(), values.len(), negated), ("c", 2, true));
}

#[test]
fn a_null_test_boolean_test_or_and_coalesce_are_clauses_of_their_own() {
    // RP-1432, measured on PostgreSQL 15.20: a null test of an expression
    // is `nulltestsel`'s default, the test itself free; a boolean test of
    // a clause is the clause's selectivity; an OR with an expression arm
    // combines its arms; BETWEEN is two comparisons; COALESCE costs
    // nothing of its own and is an expression with no statistics.
    let q = scan_expr_quals("select * from t where length(name) is not null").expect("priced");
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].operators, 1);
    assert_eq!(q[0].clause, Some(ExprClause::Fixed(0.995)));
    let q = scan_expr_quals("select * from t where (n > 4) is true").expect("priced");
    assert_eq!(q[0].operators, 1);
    let Some(ExprClause::Group {
        quals,
        negated: false,
    }) = &q[0].clause
    else {
        panic!("{q:?}");
    };
    assert!(matches!(quals[0].clause, Some(ExprClause::Lowered(_))));
    let q = scan_expr_quals("select * from t where (n > 4) is not true").expect("priced");
    assert!(matches!(
        q[0].clause,
        Some(ExprClause::Group { negated: true, .. })
    ));
    let q = scan_expr_quals("select * from t where (length(name) > 1 or n > 590)").expect("priced");
    assert_eq!(q[0].operators, 3);
    let Some(ExprClause::Or(arms)) = &q[0].clause else {
        panic!("{q:?}");
    };
    assert_eq!(arms.len(), 2);
    assert!(arms[0][0].clause.is_none());
    assert!(matches!(arms[1][0].clause, Some(ExprClause::Lowered(_))));
    let q = scan_expr_quals("select * from t where (length(name) > 1 and n < 10) or name = 'v3'")
        .expect("priced");
    assert_eq!(q[0].operators, 4);
    // NOT BETWEEN is an OR of two comparisons; SYMMETRIC an OR of both
    // orders, each expression comparison evaluating the expression.
    let q =
        scan_expr_quals("select * from t where length(name) not between 1 and 3").expect("priced");
    assert_eq!(q[0].operators, 4);
    assert!(matches!(&q[0].clause, Some(ExprClause::Or(arms)) if arms.len() == 2));
    let q = scan_expr_quals("select * from t where length(name) between symmetric 3 and 1")
        .expect("priced");
    assert_eq!(q[0].operators, 8);
    let q = scan_expr_quals("select * from t where length(name) between 1 and 3").expect("priced");
    assert_eq!(q.len(), 2);
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Ge, 2));
    assert_eq!((q[1].op, q[1].operators), (colstats::Op::Le, 2));
    let q = scan_expr_quals("select * from t where coalesce(name, 'zz') = 'zz'").expect("priced");
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Eq, 1));
    assert!(q[0].clause.is_none());
    // A bare column's null test is the lowered filter's, from statistics.
    assert!(scan_expr_quals("select * from t where name is not null").is_none());
}

/// An ORDER BY key an earlier key already sorts by is a redundant pathkey
/// (`pathkey_is_redundant`, RP-1163), whatever its direction: the plan
/// sorts by the first alone. An equal computed key is the same target
/// entry (`findTargetlistEntrySQL99`), a volatile one too; a different
/// computed key stays. Measured on PostgreSQL 15.20 by EXPLAIN.
#[test]
fn a_repeated_order_by_key_is_dropped() {
    let keys = |sql: &str| match plan_ok(sql) {
        Statement::Select(s) => s
            .order
            .iter()
            .map(|k| (k.field.clone(), k.ascending))
            .collect::<Vec<_>>(),
        other => panic!("wrong statement: {other:?}"),
    };
    assert_eq!(
        keys("SELECT id, name FROM t ORDER BY name DESC, name, 2"),
        vec![("name".to_string(), false)]
    );
    assert_eq!(
        keys("SELECT id FROM t ORDER BY n, id, n DESC, id"),
        vec![("n".to_string(), true), ("_id".to_string(), true)]
    );
    assert_eq!(
        keys("SELECT id FROM t ORDER BY random(), random()").len(),
        1
    );
    assert_eq!(
        keys("SELECT id FROM t ORDER BY upper(name), lower(name)").len(),
        2
    );
    match plan_ok("SELECT name, count(*) FROM t GROUP BY name ORDER BY name DESC, name, 1") {
        Statement::Aggregate(a) => {
            assert_eq!(a.order.len(), 1);
            assert!(!a.order[0].ascending);
        }
        other => panic!("wrong statement: {other:?}"),
    }
}

/// EXPLAIN analyses its statement's sublinks as running the statement
/// does: one over a relation that does not exist is 42P01 before anything
/// is planned (RP-1306), and one over a relation that does is planned.
#[test]
fn explain_raises_a_sublinks_missing_relation() {
    for sql in [
        "EXPLAIN SELECT * FROM t WHERE n IN (SELECT n FROM nosuch)",
        "EXPLAIN SELECT * FROM t WHERE EXISTS (SELECT 1 FROM nosuch)",
        "EXPLAIN SELECT (SELECT n FROM nosuch) FROM t",
    ] {
        match plan(sql, &lookup) {
            Err(Error::UndefinedTable(name)) => assert_eq!(name, "nosuch", "{sql}"),
            other => panic!("{sql}: {other:?}"),
        }
    }
    assert!(matches!(
        plan_ok("EXPLAIN SELECT * FROM t WHERE n IN (SELECT n FROM t)"),
        Statement::Explain { .. }
    ));
}

/// EXPLAIN ANALYZE draws a select list's scalar subquery as its InitPlan
/// and runs the statement as written, its subquery resolved by the
/// session's runner (RP-1742). EXPLAIN alone runs nothing, and a qual's
/// sublink beside it, not drawn as an InitPlan under ANALYZE, leaves the
/// statement drawn the one that runs.
#[test]
fn explain_analyze_runs_a_select_lists_initplan_as_written() {
    let ran = std::cell::Cell::new(0);
    let run = |_: &Statement| -> Result<Vec<Vec<Bson>>> {
        ran.set(ran.get() + 1);
        Ok(vec![vec![Bson::Int32(1)]])
    };
    let options_of = |sql: &str| match plan_with_subqueries(sql, &lookup, &[], &run) {
        Ok(Statement::Explain { options, .. }) => options,
        other => panic!("{sql}: {other:?}"),
    };
    let o = options_of("EXPLAIN ANALYZE SELECT n, (SELECT 1) FROM t");
    assert_eq!(o.target_init_plans.len(), 1);
    assert!(
        matches!(o.analyzed.as_deref(), Some(Statement::Select(_))),
        "{:?}",
        o.analyzed
    );
    // Once, for the statement that runs; the plan drawn runs nothing.
    assert_eq!(ran.get(), 1);
    let o = options_of("EXPLAIN SELECT n, (SELECT 1) FROM t");
    assert_eq!(o.target_init_plans.len(), 1);
    assert!(o.analyzed.is_none());
    let o = options_of("EXPLAIN ANALYZE SELECT n, (SELECT 1) FROM t WHERE n = (SELECT 2)");
    assert_eq!(o.target_init_plans.len(), 1);
    assert!(o.analyzed.is_none());
    assert_eq!(ran.get(), 1);
}

/// `select_common_type` refuses a VALUES column or ARRAY constructor whose
/// parts are of two categories, in parse analysis, at the first part that
/// does not match (PostgreSQL 15.20 messages and positions, RP-1841).
#[test]
fn values_and_array_parts_of_two_categories_are_refused() {
    for (sql, msg, want) in [
        (
            "values (1), (1 + 1.5), ('a' || 'b')",
            "VALUES types numeric and text cannot be matched",
            25,
        ),
        (
            "select array[1, 'x'::text]",
            "ARRAY types integer and text cannot be matched",
            17,
        ),
    ] {
        take_error_location();
        let err = analysed(sql)
            .err()
            .unwrap_or_else(|| panic!("{sql} planned"));
        assert_eq!(err.sqlstate(), "42804", "{sql}: {err}");
        assert_eq!(err.to_string(), msg, "{sql}");
        assert_eq!(error_position(sql, "42804", msg), Some(want), "{sql}");
    }
    take_error_location();
}

/// A comparison of a volatile call with a constant (RP-2113): measured on
/// PostgreSQL 15.20 over 1,000 rows of five pages, `random() < 2` is
/// `cost=0.00..20.00 rows=333`: the call's `procost` and the operator a
/// row, `DEFAULT_INEQ_SEL` with no statistics. A column compared with one
/// has no constant side.
#[test]
fn a_volatile_call_is_an_expression_read_each_row() {
    let q = scan_expr_quals("select * from t where random() < 2").expect("priced");
    assert_eq!(q.len(), 1);
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Lt, 2));
    assert!(q[0].fields.is_empty() && !q[0].no_constant);
    let q = scan_expr_quals("select * from t where 0.5 > random()").expect("priced");
    assert_eq!((q[0].op, q[0].operators), (colstats::Op::Lt, 2));
    let q = scan_expr_quals("select * from t where n < random()").expect("priced");
    assert!(q[0].no_constant);
    // Inside an expression it is not modelled.
    assert_eq!(
        scan_expr_quals("select * from t where n + random() < 2"),
        None
    );
}

/// A series says how many rows it has before one is made.
#[test]
fn a_series_length_is_its_number_of_values() {
    for (start, stop, step) in [
        (1, 3, 1),
        (1, 3, 2),
        (1, 4, 2),
        (3, 1, 1),
        (3, 1, -1),
        (3, 1, -2),
        (1, 3, -1),
        (5, 5, 1),
        (5, 5, -1),
        (5, 5, 0),
        (i64::MAX - 1, i64::MAX, 1),
        (i64::MIN, i64::MIN + 5, 3),
    ] {
        let series = Series {
            int8: false,
            column: String::new(),
            start,
            stop,
            step,
        };
        let values: Vec<i64> = series.values().collect();
        assert_eq!(series.len(), values.len() as u64, "{start} {stop} {step}");
    }
}

/// An array column compared with an `ARRAY[...]` reading the row (RP-1818):
/// measured on PostgreSQL 15.20 over 2,000 rows of 17 pages, `t = ARRAY[b,
/// 1]` is `cost=0.00..42.00 rows=10`: the ArrayExpr is charged nothing over
/// its elements, so the row pays the comparison alone, and with no
/// constant side `eqsel` is `DEFAULT_EQ_SEL`. `ARRAY[(b + 1), 1]` adds the
/// `+`, and `ARRAY[d, 2]` over a bigint `d` folds the literal to
/// `'2'::bigint` (`select_common_type`). An array of constants is the
/// folded constant, not this.
#[test]
fn an_array_built_from_a_column_has_no_constant_side() {
    let arrays = |name: &str| {
        (name == "a").then(|| {
            TableDef::new(
                "a",
                vec![
                    Column::new("t", "int4[]", false),
                    Column::new("b", "int4", false),
                    Column::new("e", "int8[]", false),
                    Column::new("d", "int8", false),
                ],
            )
        })
    };
    let quals = |sql: &str| {
        let parsed = pg_query::parse(sql).expect("parses");
        let node = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.clone())
            .expect("a statement");
        explain_scan_expr_quals(&node, &arrays)
    };
    for (sql, op, operators) in [
        ("select b from a where t = array[b, 1]", colstats::Op::Eq, 1),
        (
            "select b from a where array[1, b] <> t",
            colstats::Op::Ne,
            1,
        ),
        (
            "select b from a where t < array[b + 1, 1]",
            colstats::Op::Lt,
            2,
        ),
        // The literal is the bigint constant `'2'::bigint`, folded.
        ("select b from a where e = array[d, 2]", colstats::Op::Eq, 1),
    ] {
        let q = quals(sql).unwrap_or_else(|| panic!("{sql} priced"));
        assert_eq!(q.len(), 1, "{sql}");
        assert_eq!((q[0].op, q[0].operators), (op, operators), "{sql}");
        assert!(q[0].no_constant, "{sql}");
        let mut fields = q[0].fields.clone();
        fields.sort();
        let want = if sql.contains(" e ") {
            ["d", "e"]
        } else {
            ["b", "t"]
        };
        assert_eq!(fields, want, "{sql}");
    }
    // Elements of two types are coerced to their common one, not modelled.
    assert_eq!(quals("select b from a where t = array[b, 1.5]"), None);
}

/// `transformAExprIn` over an array column (RP-1816): the list is the OR
/// of its `=`s, a NOT IN the AND of its `<>`s, one member its `=` alone; a
/// list over a scalar column is left for the ScalarArrayOpExpr it is.
#[test]
fn an_in_list_of_arrays_is_rewritten_as_its_or() {
    use pg_query::protobuf::node::Node as N;
    let arrays = |name: &str| {
        (name == "a").then(|| {
            TableDef::new(
                "a",
                vec![
                    Column::new("t", "int4[]", false),
                    Column::new("b", "int4", false),
                ],
            )
        })
    };
    let rewritten = |sql: &str| {
        let parsed = pg_query::parse(sql).expect("parses");
        let mut node = parsed.protobuf.stmts[0]
            .stmt
            .as_ref()
            .and_then(|n| n.node.clone())
            .expect("a statement");
        in_lists_of_arrays_as_ors(&mut node, &arrays);
        let N::SelectStmt(s) = node else {
            panic!("a SELECT")
        };
        s.where_clause.and_then(|w| w.node).expect("a WHERE")
    };
    let boolop = |n: &N| match n {
        N::BoolExpr(b) => Some((b.boolop, b.args.len())),
        _ => None,
    };
    let or = pg_query::protobuf::BoolExprType::OrExpr as i32;
    let and = pg_query::protobuf::BoolExprType::AndExpr as i32;
    assert_eq!(
        boolop(&rewritten(
            "select b from a where t in (array[1, 1], array[2, 1])"
        )),
        Some((or, 2))
    );
    assert_eq!(
        boolop(&rewritten(
            "select b from a where t not in (array[1, 1], array[2, 1], null)"
        )),
        Some((and, 3))
    );
    match rewritten("select b from a where t in (array[1, 1])") {
        N::AExpr(e) => assert_eq!(e.kind, AExprKind::AexprOp as i32),
        other => panic!("one member is its `=`: {other:?}"),
    }
    // Inside an AND and a NOT too.
    match rewritten("select b from a where b < 5 and not (t in (array[1, 1], array[2, 1]))") {
        N::BoolExpr(b) => match b.args[1].node.as_ref() {
            Some(N::BoolExpr(not)) => assert_eq!(
                boolop(not.args[0].node.as_ref().expect("an operand")),
                Some((or, 2))
            ),
            other => panic!("a NOT: {other:?}"),
        },
        other => panic!("an AND: {other:?}"),
    }
    match rewritten("select b from a where b in (1, 2)") {
        N::AExpr(e) => assert_eq!(e.kind, AExprKind::AexprIn as i32),
        other => panic!("a scalar list stays a list: {other:?}"),
    }
}

/// A series column its WHERE equates with a constant of its btree operator
/// family is a redundant pathkey, so the select sorts by nothing; a
/// `numeric` constant joins no class and sorts still (RP-2139).
#[test]
fn a_series_column_fixed_by_a_constant_sorts_nothing() {
    let order = |sql: &str| match plan_ok(sql) {
        Statement::Select(s) => s.order.len(),
        other => panic!("not a Select: {other:?}"),
    };
    assert_eq!(
        order("select * from generate_series(1,3) g where g = 2 order by g desc"),
        0
    );
    assert_eq!(
        order("select * from generate_series(1,3) g where 2 = g and g > 0 order by g"),
        0
    );
    assert_eq!(
        order("select * from generate_series(1,3) g where g = 2.5 order by g"),
        1
    );
    assert_eq!(
        order("select * from generate_series(1,3) g where g > 2 order by g"),
        1
    );
    assert_eq!(
        order("select * from unnest(array[1,2]) u where u = 2 order by u"),
        0
    );
    assert_eq!(
        order("select * from unnest(array[1,2]) u where u > 1 order by u"),
        1
    );
}

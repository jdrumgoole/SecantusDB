//! The planner port (`tasks/plan-pg-planner-port.md`, slice 1): under
//! `SECANTUS_PG_PLANNER=diff` an EXPLAIN of a single-table SELECT is also
//! planned by `secantus_pgplan::optimizer::planner`, and its plan recorded
//! in `SECANTUS_PG_PLANNER_DIFF_FILE`. Each recorded plan must be
//! PostgreSQL 15.19's own EXPLAIN of the statement -- every node, index,
//! cost, row count and width -- measured on a private 15.19 cluster after
//! the same statements (the literals below).

use std::sync::Arc;

use secantus_pg::{bind, DatabaseRegistry};
use secantus_storage::Storage;
use tempfile::TempDir;
use tokio::runtime::Runtime;

enum Step {
    Run(&'static str),
    Explain(&'static str, &'static [&'static str]),
}

const STEPS: &[Step] = &[
    Step::Run("create table t (a int primary key, b int, c text, d int);"),
    Step::Run(
        "insert into t select g, g % 100, 'v' || (g % 37), g % 7 from generate_series(1, 20000) g;",
    ),
    Step::Run("create index t_b on t (b);"),
    Step::Run("create index t_cd on t (c, d);"),
    Step::Run("analyze t;"),
    Step::Explain(
        "explain select * from t where a = 5;",
        &["Index Scan using t_pkey on t  (cost=0.29..8.30 rows=1 width=15)"],
    ),
    Step::Explain(
        "explain select * from t where b = 3;",
        &[
            "Bitmap Heap Scan on t  (cost=5.84..119.17 rows=200 width=15)",
            "  ->  Bitmap Index Scan on t_b  (cost=0.00..5.79 rows=200 width=0)",
        ],
    ),
    Step::Explain(
        "explain select * from t where b < 2;",
        &[
            "Bitmap Heap Scan on t  (cost=7.39..121.39 rows=400 width=15)",
            "  ->  Bitmap Index Scan on t_b  (cost=0.00..7.29 rows=400 width=0)",
        ],
    ),
    Step::Explain(
        "explain select * from t where b > 10;",
        &["Seq Scan on t  (cost=0.00..359.00 rows=17800 width=15)"],
    ),
    Step::Explain(
        "explain select a from t where a < 100;",
        &["Index Only Scan using t_pkey on t  (cost=0.29..10.02 rows=99 width=4)"],
    ),
    Step::Explain(
        "explain select * from t order by a limit 10;",
        &[
            "Limit  (cost=0.29..0.61 rows=10 width=15)",
            "  ->  Index Scan using t_pkey on t  (cost=0.29..640.29 rows=20000 width=15)",
        ],
    ),
    Step::Explain(
        "explain select * from t order by a desc limit 10;",
        &[
            "Limit  (cost=0.29..0.61 rows=10 width=15)",
            "  ->  Index Scan Backward using t_pkey on t  (cost=0.29..640.29 rows=20000 width=15)",
        ],
    ),
    Step::Explain(
        "explain select * from t where b = 3 order by a;",
        &[
            "Sort  (cost=126.82..127.32 rows=200 width=15)",
            "  ->  Bitmap Heap Scan on t  (cost=5.84..119.17 rows=200 width=15)",
            "        ->  Bitmap Index Scan on t_b  (cost=0.00..5.79 rows=200 width=0)",
        ],
    ),
    Step::Explain(
        "explain select * from t order by b limit 5;",
        &[
            "Limit  (cost=0.29..0.49 rows=5 width=15)",
            "  ->  Index Scan using t_b on t  (cost=0.29..812.22 rows=20000 width=15)",
        ],
    ),
    Step::Explain(
        "explain select * from t where c = 'v3' and d = 2;",
        &[
            "Bitmap Heap Scan on t  (cost=5.08..110.57 rows=77 width=15)",
            "  ->  Bitmap Index Scan on t_cd  (cost=0.00..5.06 rows=77 width=0)",
        ],
    ),
    Step::Explain(
        "explain select * from t where c = 'v3' order by d;",
        &[
            "Sort  (cost=148.80..150.16 rows=541 width=15)",
            "  ->  Bitmap Heap Scan on t  (cost=8.48..124.24 rows=541 width=15)",
            "        ->  Bitmap Index Scan on t_cd  (cost=0.00..8.34 rows=541 width=0)",
        ],
    ),
    Step::Explain(
        "explain select * from t where d = 3;",
        &["Seq Scan on t  (cost=0.00..359.00 rows=2857 width=15)"],
    ),
    Step::Explain(
        "explain select * from t order by d limit 3;",
        &[
            "Limit  (cost=567.50..567.50 rows=3 width=15)",
            "  ->  Sort  (cost=567.50..617.50 rows=20000 width=15)",
            "        ->  Seq Scan on t  (cost=0.00..309.00 rows=20000 width=15)",
        ],
    ),
    Step::Explain(
        "explain select * from t where a between 100 and 200 order by a;",
        &["Index Scan using t_pkey on t  (cost=0.29..10.31 rows=101 width=15)"],
    ),
    Step::Explain(
        "explain select * from t where b = 3 or b = 7;",
        &[
            "Bitmap Heap Scan on t  (cost=11.77..126.77 rows=398 width=15)",
            "  ->  BitmapOr  (cost=11.77..11.77 rows=400 width=0)",
            "        ->  Bitmap Index Scan on t_b  (cost=0.00..5.79 rows=200 width=0)",
            "        ->  Bitmap Index Scan on t_b  (cost=0.00..5.79 rows=200 width=0)",
        ],
    ),
    Step::Explain(
        "explain select * from t where b in (1, 2, 3);",
        &[
            "Bitmap Heap Scan on t  (cost=17.51..134.76 rows=600 width=15)",
            "  ->  Bitmap Index Scan on t_b  (cost=0.00..17.36 rows=600 width=0)",
        ],
    ),
    Step::Explain(
        "explain select * from t where b is null;",
        &["Index Scan using t_b on t  (cost=0.29..8.30 rows=1 width=15)"],
    ),
    Step::Explain(
        "explain select * from t where c like 'v1%';",
        &["Seq Scan on t  (cost=0.00..359.00 rows=5951 width=15)"],
    ),
    Step::Explain(
        "explain select * from t where a > 100 and b = 4;",
        &[
            "Bitmap Heap Scan on t  (cost=5.84..119.67 rows=199 width=15)",
            "  ->  Bitmap Index Scan on t_b  (cost=0.00..5.79 rows=200 width=0)",
        ],
    ),
    Step::Explain(
        "explain select c, d from t where c = 'v5';",
        &[
            "Bitmap Heap Scan on t  (cost=8.48..124.24 rows=541 width=7)",
            "  ->  Bitmap Index Scan on t_cd  (cost=0.00..8.34 rows=541 width=0)",
        ],
    ),
    Step::Explain(
        "explain select * from t order by a limit 10 offset 100;",
        &[
            "Limit  (cost=3.49..3.81 rows=10 width=15)",
            "  ->  Index Scan using t_pkey on t  (cost=0.29..640.29 rows=20000 width=15)",
        ],
    ),
    Step::Explain(
        "explain select * from t order by b nulls first limit 5;",
        &[
            "Limit  (cost=641.19..641.21 rows=5 width=15)",
            "  ->  Sort  (cost=641.19..691.19 rows=20000 width=15)",
            "        ->  Seq Scan on t  (cost=0.00..309.00 rows=20000 width=15)",
        ],
    ),
    Step::Explain(
        "explain select * from t where b = 3 order by a limit 5;",
        &[
            "Limit  (cost=0.29..17.54 rows=5 width=15)",
            "  ->  Index Scan using t_pkey on t  (cost=0.29..690.29 rows=200 width=15)",
        ],
    ),
    Step::Run("create table u (x int, y int);"),
    Step::Run("insert into u select g, g % 10 from generate_series(1, 5000) g;"),
    Step::Run("create index u_x on u (x);"),
    Step::Explain(
        "explain select * from u where x = 5;",
        &[
            "Bitmap Heap Scan on u  (cost=4.48..28.94 rows=25 width=8)",
            "  ->  Bitmap Index Scan on u_x  (cost=0.00..4.47 rows=25 width=0)",
        ],
    ),
    Step::Explain(
        "explain select * from u where y = 5;",
        &["Seq Scan on u  (cost=0.00..85.50 rows=25 width=8)"],
    ),
    Step::Run("set enable_seqscan = off;"),
    Step::Explain(
        "explain select * from t where b > 10;",
        &[
            "Bitmap Heap Scan on t  (cost=206.24..537.74 rows=17800 width=15)",
            "  ->  Bitmap Index Scan on t_b  (cost=0.00..201.79 rows=17800 width=0)",
        ],
    ),
    Step::Run("set enable_seqscan = on;"),
    Step::Run("set enable_bitmapscan = off;"),
    Step::Explain(
        "explain select * from t where b = 3;",
        &["Seq Scan on t  (cost=0.00..359.00 rows=200 width=15)"],
    ),
    Step::Run("reset enable_bitmapscan;"),
];

#[test]
fn the_ports_plans_are_postgresqls() {
    let dir = TempDir::new().expect("tempdir");
    let diff = dir.path().join("diff.jsonl");
    // Read once, when the first EXPLAIN asks: set before the server starts.
    std::env::set_var("SECANTUS_PG_PLANNER", "diff");
    std::env::set_var("SECANTUS_PG_PLANNER_DIFF_FILE", &diff);
    let home = dir.path().join("store");
    std::fs::create_dir_all(&home).expect("store dir");
    let storage = Storage::open(home.to_str().expect("utf-8 home")).expect("open storage");
    let databases = Arc::new(DatabaseRegistry::new("postgres", Vec::new()));
    let mut server = bind("127.0.0.1:0", storage, databases).expect("bind");
    let rt = Runtime::new().expect("runtime");
    rt.block_on(async {
        let (client, connection) = tokio_postgres::connect(&server.dsn(), tokio_postgres::NoTls)
            .await
            .expect("connect");
        let handle = tokio::spawn(async move {
            let _ = connection.await;
        });
        for step in STEPS {
            let sql = match step {
                Step::Run(sql) | Step::Explain(sql, _) => *sql,
            };
            client.batch_execute(sql).await.expect(sql);
        }
        drop(client);
        let _ = handle.await;
    });
    server.stop();
    let recorded: Vec<bson::Document> = std::fs::read_to_string(&diff)
        .expect("the diff file")
        .lines()
        .map(|l| {
            let v: serde_json::Value = serde_json::from_str(l).expect("a JSON line");
            bson::to_document(&v).expect("a document")
        })
        .collect();
    let explains: Vec<(&str, &[&str])> = STEPS
        .iter()
        .filter_map(|s| match s {
            Step::Explain(sql, plan) => Some((*sql, *plan)),
            Step::Run(_) => None,
        })
        .collect();
    // Every EXPLAIN recorded one line: none went unplanned unnoticed.
    assert_eq!(recorded.len(), explains.len(), "{recorded:#?}");
    let mut wrong = Vec::new();
    for ((sql, want), line) in explains.iter().zip(&recorded) {
        let new = line.get_document("new").expect("new");
        let got = new.get_str("plan").unwrap_or_default();
        let got: Vec<&str> = got.lines().collect();
        if got != *want {
            wrong.push(format!(
                "{sql}\n  PostgreSQL: {want:?}\n  port:       {got:?} {new}"
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

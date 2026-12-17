//! Times `query::matches` over a `$regex` filter (`cargo test --release
//! --test regex_compile_bench -- --ignored --nocapture`).

use bson::{doc, Regex};
use secantus_core::{query, vars::Vars};
use std::time::Instant;

#[test]
#[ignore]
fn regex_filter_over_many_documents() {
    let docs: Vec<_> = (0..200_000)
        .map(|i| doc! {"b": format!("s{}x{}", 3 + i % 2, i)})
        .collect();
    let filters = [
        ("$regex", doc! {"b": {"$regex": "^s4.*7$", "$options": "i"}}),
        (
            "$in regex",
            doc! {"b": {"$in": [Regex {pattern: "^s4.*7$".into(), options: "i".into()}, Regex {pattern: "^s9".into(), options: String::new()}]}},
        ),
    ];
    for (name, filter) in &filters {
        let t = Instant::now();
        let mut hits = 0;
        for d in &docs {
            if query::matches(d, filter, &Vars::new(), None).unwrap() {
                hits += 1;
            }
        }
        println!("BENCH {name}: {hits} hits, {:?}", t.elapsed());
    }
}

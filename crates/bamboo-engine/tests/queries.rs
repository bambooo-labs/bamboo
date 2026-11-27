// SPDX-License-Identifier: Elastic-2.0
//! End-to-end projection semantics through the real engine: aggregates,
//! `DISTINCT`, `ORDER BY`, `SKIP`/`LIMIT`, `UNWIND` and `WITH`, focusing on
//! null handling and numeric edge cases that the gate tests do not cover.

use bamboo_core::config::BambooConfig;
use bamboo_core::model::Value;
use bamboo_core::{BambooError, ScopeSet};
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest};
use serde_json::{json, Value as J};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

async fn engine() -> Engine {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = 4;
    Engine::open_writers(
        store,
        &cfg,
        None,
        WriterIdentity {
            holder: "w".into(),
            endpoint: String::new(),
            lease_wait: Duration::from_secs(5),
        },
        &cfg.engine.partitions,
    )
    .await
    .unwrap()
}

fn alice() -> ScopeSet {
    ScopeSet::new("alice").with_company()
}

async fn run(e: &Engine, q: &str, p: J) -> Result<(Vec<String>, Vec<Vec<J>>), BambooError> {
    let params = match Value::from_json(&p) {
        Value::Map(m) => m,
        _ => BTreeMap::new(),
    };
    let r = e
        .execute(
            &alice(),
            QueryRequest {
                query: q.into(),
                params,
                ..QueryRequest::default()
            },
        )
        .await?;
    Ok((r.columns, r.rows))
}

async fn rows(e: &Engine, q: &str, p: J) -> Vec<Vec<J>> {
    run(e, q, p)
        .await
        .unwrap_or_else(|err| panic!("{q}\n{err:?}"))
        .1
}

/// Single-row, single-column query result.
async fn one(e: &Engine, q: &str, p: J) -> J {
    let r = rows(e, q, p).await;
    assert_eq!(r.len(), 1, "{q}: {r:?}");
    r[0][0].clone()
}

async fn code(e: &Engine, q: &str, p: J) -> &'static str {
    match run(e, q, p).await {
        Ok(r) => panic!("{q} should fail, got {r:?}"),
        Err(err) => err.code(),
    }
}

#[tokio::test]
async fn count_star_counts_rows_count_expr_skips_nulls() {
    let e = engine().await;
    let p = json!({"xs": [1, null, 2, null, 3]});
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN count(*)", p.clone()).await,
        json!(5)
    );
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN count(x)", p.clone()).await,
        json!(3)
    );
    assert_eq!(
        one(&e, "UNWIND [] AS x RETURN count(*)", json!({})).await,
        json!(0)
    );
    assert_eq!(
        one(&e, "UNWIND [] AS x RETURN count(x)", json!({})).await,
        json!(0)
    );
}

#[tokio::test]
async fn count_distinct_treats_equal_numbers_as_one_value() {
    let e = engine().await;
    let q = "UNWIND $xs AS x RETURN count(DISTINCT x)";
    assert_eq!(one(&e, q, json!({"xs": [1, 1.0, 2, null]})).await, json!(2));
    assert_eq!(one(&e, q, json!({"xs": [0.0, -0.0]})).await, json!(1));
    assert_eq!(
        one(
            &e,
            q,
            json!({"xs": [9007199254740992i64, 9007199254740992.0]})
        )
        .await,
        json!(1)
    );
    assert_eq!(
        one(
            &e,
            q,
            json!({"xs": [9007199254740993i64, 9007199254740992.0]})
        )
        .await,
        json!(2)
    );
    assert_eq!(
        one(&e, q, json!({"xs": ["1", 1, [1], [1.0]]})).await,
        json!(3)
    );
}

#[tokio::test]
async fn sum_semantics() {
    let e = engine().await;
    let q = "UNWIND $xs AS x RETURN sum(x)";
    assert_eq!(one(&e, q, json!({"xs": [1, 2, 3]})).await, json!(6));
    assert_eq!(one(&e, q, json!({"xs": [1, 2.5]})).await, json!(3.5));
    assert_eq!(one(&e, q, json!({"xs": [1, null, 2]})).await, json!(3));
    assert_eq!(one(&e, q, json!({"xs": []})).await, json!(0));
    assert_eq!(one(&e, q, json!({"xs": [null]})).await, json!(0));
    assert_eq!(
        one(
            &e,
            "UNWIND $xs AS x RETURN sum(DISTINCT x)",
            json!({"xs": [2, 2, 3]})
        )
        .await,
        json!(5)
    );
    assert_eq!(
        code(&e, q, json!({"xs": [i64::MAX, 1]})).await,
        "INVALID_ARGUMENT"
    );
    assert_eq!(code(&e, q, json!({"xs": [1, "a"]})).await, "TYPE");
}

#[tokio::test]
async fn avg_min_max_semantics() {
    let e = engine().await;
    let p = |xs: J| json!({ "xs": xs });
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN avg(x)", p(json!([1, 2]))).await,
        json!(1.5)
    );
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN avg(x)", p(json!([]))).await,
        J::Null
    );
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN avg(x)", p(json!([null, 4]))).await,
        json!(4.0)
    );
    assert_eq!(
        code(&e, "UNWIND $xs AS x RETURN avg(x)", p(json!(["a"]))).await,
        "TYPE"
    );

    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN min(x)", p(json!([3, 1.5, 2]))).await,
        json!(1.5)
    );
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN max(x)", p(json!([3, 1.5, 2]))).await,
        json!(3)
    );
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN min(x)", p(json!([null, 2]))).await,
        json!(2)
    );
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN max(x)", p(json!([]))).await,
        J::Null
    );
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN min(x)", p(json!(["b", "a"]))).await,
        json!("a")
    );
    // Mixed types follow Cypher orderability: strings < numbers.
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN max(x)", p(json!(["z", 1]))).await,
        json!(1)
    );
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN min(x)", p(json!(["z", 1]))).await,
        json!("z")
    );
    // Exact comparison beyond 2^53.
    assert_eq!(
        one(
            &e,
            "UNWIND $xs AS x RETURN max(x)",
            p(json!([9007199254740992.0, 9007199254740993i64]))
        )
        .await,
        json!(9007199254740993i64)
    );
}

#[tokio::test]
async fn collect_skips_nulls_and_supports_distinct() {
    let e = engine().await;
    let p = json!({"xs": [1, null, 2, 1, 1.0]});
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN collect(x)", p.clone()).await,
        json!([1, 2, 1, 1.0])
    );
    assert_eq!(
        one(&e, "UNWIND $xs AS x RETURN collect(DISTINCT x)", p).await,
        json!([1, 2])
    );
    assert_eq!(
        one(&e, "UNWIND [] AS x RETURN collect(x)", json!({})).await,
        json!([])
    );
}

#[tokio::test]
async fn grouping_by_keys() {
    let e = engine().await;
    let p = json!({"rows": [
        {"k": "a", "v": 1}, {"k": "b", "v": 2}, {"k": "a", "v": 3},
        {"k": null, "v": 4}, {"k": null, "v": 5}
    ]});
    let r = rows(
        &e,
        "UNWIND $rows AS row RETURN row.k AS k, sum(row.v) AS s, count(*) AS c ORDER BY k",
        p,
    )
    .await;
    // Null forms its own group and sorts last.
    assert_eq!(
        r,
        vec![
            vec![json!("a"), json!(4), json!(2)],
            vec![json!("b"), json!(2), json!(1)],
            vec![J::Null, json!(9), json!(2)],
        ]
    );
    // 1 and 1.0 land in the same group.
    let r = rows(
        &e,
        "UNWIND $xs AS x RETURN x AS k, count(*) AS c",
        json!({"xs": [1, 1.0, 2]}),
    )
    .await;
    assert_eq!(r.len(), 2, "{r:?}");
}

#[tokio::test]
async fn return_distinct() {
    let e = engine().await;
    let r = rows(
        &e,
        "UNWIND $xs AS x RETURN DISTINCT x",
        json!({"xs": [1, 1.0, null, null, "1", [1], [1.0], {"a": 1}, {"a": 1.0}, 0.0, -0.0]}),
    )
    .await;
    assert_eq!(r.len(), 6, "{r:?}"); // 1, null, "1", [1], {a:1}, 0
}

#[tokio::test]
async fn order_by_nulls_and_mixed_types() {
    let e = engine().await;
    let p = json!({"xs": [3, null, "b", 1.5, true, "a", [1], null, -1]});
    let asc: Vec<J> = rows(&e, "UNWIND $xs AS x RETURN x ORDER BY x", p.clone())
        .await
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
    assert_eq!(
        asc,
        vec![
            json!([1]),
            json!("a"),
            json!("b"),
            json!(true),
            json!(-1),
            json!(1.5),
            json!(3),
            J::Null,
            J::Null
        ]
    );
    let desc: Vec<J> = rows(&e, "UNWIND $xs AS x RETURN x ORDER BY x DESC", p)
        .await
        .into_iter()
        .map(|r| r[0].clone())
        .collect();
    let mut rev = asc.clone();
    rev.reverse();
    assert_eq!(desc, rev);
}

#[tokio::test]
async fn order_by_multiple_keys_is_stable() {
    let e = engine().await;
    let p = json!({"rows": [
        {"a": 1, "b": "y", "i": 0}, {"a": 0, "b": "z", "i": 1},
        {"a": 1, "b": "x", "i": 2}, {"a": 1, "b": "x", "i": 3}
    ]});
    let r: Vec<J> = rows(
        &e,
        "UNWIND $rows AS r RETURN r.i AS i ORDER BY r.a DESC, r.b",
        p,
    )
    .await
    .into_iter()
    .map(|r| r[0].clone())
    .collect();
    assert_eq!(r, vec![json!(2), json!(3), json!(0), json!(1)]);
}

#[tokio::test]
async fn skip_and_limit() {
    let e = engine().await;
    let p = json!({"xs": [1, 2, 3, 4, 5], "n": 2});
    let vals = |r: Vec<Vec<J>>| r.into_iter().map(|r| r[0].clone()).collect::<Vec<_>>();
    assert_eq!(
        vals(rows(&e, "UNWIND $xs AS x RETURN x SKIP 1 LIMIT 2", p.clone()).await),
        vec![json!(2), json!(3)]
    );
    assert_eq!(
        vals(rows(&e, "UNWIND $xs AS x RETURN x LIMIT $n", p.clone()).await),
        vec![json!(1), json!(2)]
    );
    assert!(rows(&e, "UNWIND $xs AS x RETURN x LIMIT 0", p.clone())
        .await
        .is_empty());
    assert!(rows(&e, "UNWIND $xs AS x RETURN x SKIP 10", p.clone())
        .await
        .is_empty());
    assert_eq!(
        vals(
            rows(
                &e,
                "UNWIND $xs AS x RETURN x ORDER BY x DESC LIMIT 1",
                p.clone()
            )
            .await
        ),
        vec![json!(5)]
    );
    for bad in [
        "UNWIND $xs AS x RETURN x LIMIT -1",
        "UNWIND $xs AS x RETURN x SKIP -1",
        "UNWIND $xs AS x RETURN x LIMIT 1.5",
        "UNWIND $xs AS x RETURN x LIMIT 'a'",
        "UNWIND $xs AS x RETURN x LIMIT null",
    ] {
        assert_eq!(code(&e, bad, p.clone()).await, "INVALID_ARGUMENT", "{bad}");
    }
}

#[tokio::test]
async fn unwind_edge_cases() {
    let e = engine().await;
    assert!(rows(&e, "UNWIND null AS x RETURN x", json!({}))
        .await
        .is_empty());
    assert!(rows(&e, "UNWIND [] AS x RETURN x", json!({}))
        .await
        .is_empty());
    // A scalar unwinds to a single row.
    assert_eq!(
        rows(&e, "UNWIND 5 AS x RETURN x", json!({})).await,
        vec![vec![json!(5)]]
    );
    // Nested unwind is a cross product; nulls inside a list are kept.
    assert_eq!(
        one(
            &e,
            "UNWIND [1, 2] AS a UNWIND [10, null] AS b RETURN count(*)",
            json!({})
        )
        .await,
        json!(4)
    );
}

#[tokio::test]
async fn with_where_filters_on_three_valued_logic() {
    let e = engine().await;
    let p = json!({"xs": [1, null, 3, 0.0, 5]});
    let r = rows(
        &e,
        "UNWIND $xs AS x WITH x WHERE x > 2 RETURN collect(x) AS c",
        p.clone(),
    )
    .await;
    assert_eq!(r, vec![vec![json!([3, 5])]]);
    // null and false are both filtered out; NOT(null) is still null.
    let r = rows(
        &e,
        "UNWIND $xs AS x WITH x WHERE NOT (x > 2) RETURN collect(x) AS c",
        p,
    )
    .await;
    assert_eq!(r, vec![vec![json!([1, 0.0])]]);
    let r = rows(
        &e,
        "UNWIND $xs AS x WITH x WHERE x IS NULL RETURN count(*) AS c",
        json!({"xs": [1, null, null]}),
    )
    .await;
    assert_eq!(r, vec![vec![json!(2)]]);
}

#[tokio::test]
async fn aggregate_with_then_filter() {
    let e = engine().await;
    let p = json!({"rows": [{"k": "a"}, {"k": "a"}, {"k": "b"}]});
    let r = rows(
        &e,
        "UNWIND $rows AS r WITH r.k AS k, count(*) AS c WHERE c > 1 RETURN k, c",
        p,
    )
    .await;
    assert_eq!(r, vec![vec![json!("a"), json!(2)]]);
}

#[tokio::test]
async fn column_names_follow_aliases_and_source_text() {
    let e = engine().await;
    let (cols, _) = run(&e, "RETURN 1 + 1, 2 AS two, toUpper('a')", json!({}))
        .await
        .unwrap();
    assert_eq!(cols, vec!["1 + 1", "two", "toUpper('a')"]);
}

#[tokio::test]
async fn nested_aggregates_and_aggregates_in_where_are_rejected() {
    let e = engine().await;
    for bad in [
        "UNWIND [1] AS x RETURN sum(count(x))",
        "UNWIND [1] AS x WITH x WHERE count(x) > 0 RETURN x",
    ] {
        let c = code(&e, bad, json!({})).await;
        assert!(c == "PLAN" || c == "SYNTAX", "{bad}: {c}");
    }
}

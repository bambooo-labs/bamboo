// SPDX-License-Identifier: Elastic-2.0
//! Unit tests for the engine's pure helpers: read/write classification (which
//! decides writer-vs-reader routing), `memory.recall` option parsing, token
//! estimation, recall hit rendering, and the system-property mapping that
//! protects `id`, `created_at`, visibility, confidence and validity bounds.

use bamboo_core::model::{format_micros, parse_rfc3339, TemporalFilter, Value, Visibility};
use bamboo_core::model::{EdgeRecord, VertexRecord};
use bamboo_core::{BambooError, ObjectId, ScopeSet};
use bamboo_engine::classify;
use bamboo_engine::graph::{
    edge_property, set_edge_property, set_vertex_property, value_to_embedding,
    value_to_embedding_change, value_to_micros, vertex_property, vertex_visible, EmbeddingChange,
    SYSTEM_PROPERTIES,
};
use bamboo_engine::recall::{estimate_tokens, RecallHit, RecallOptions, MAX_RECALL_HOPS};
use bamboo_index::fusion::RankWeights;
use proptest::prelude::*;
use std::collections::BTreeMap;

// ---------------------------------------------------------------------------
// classify: read vs write routing
// ---------------------------------------------------------------------------

#[test]
fn classify_reads() {
    for q in [
        "RETURN 1",
        "MATCH (n) RETURN n",
        "OPTIONAL MATCH (n:Fact) WHERE n.x = 1 RETURN n",
        "MATCH (n) WITH n RETURN count(n)",
        "UNWIND [1, 2] AS x RETURN x",
        "CALL memory.recall('q') YIELD text RETURN text",
        "CALL memory.keyword('q', 5) YIELD id RETURN id",
        "CALL memory.vector([0.1, 0.2], 5) YIELD id RETURN id",
        "SHOW DATABASES",
        "SHOW INDEXES",
        "SHOW PROCEDURES",
        // Words that look like writes inside strings, names and properties.
        "MATCH (n {kind: 'CREATE'}) RETURN n.set AS delete",
        "MATCH (n) WHERE n.text CONTAINS 'DETACH DELETE' RETURN n",
        // Unknown procedures are not writes (planning rejects them later).
        "CALL db.labels()",
    ] {
        assert_eq!(classify(q), Ok(false), "{q}");
    }
}

#[test]
fn classify_writes() {
    for q in [
        "CREATE (n:Fact {text: 'x'})",
        "CREATE (n) RETURN n",
        "MERGE (e:Entity {name: 'x'})",
        "MERGE (e:Entity {name: 'x'}) ON CREATE SET e.c = 1 ON MATCH SET e.m = 1",
        "MATCH (n) SET n.x = 1",
        "MATCH (n) SET n += {x: 1}",
        "MATCH (n) REMOVE n.x",
        "MATCH (n) REMOVE n:Label",
        "MATCH (n) DELETE n",
        "MATCH (n) DETACH DELETE n",
        "MATCH (n) WITH n SET n.x = 1 RETURN n",
        "UNWIND [1] AS x CREATE (:N {v: x})",
        "CALL memory.invalidate($a, $b)",
        "call MEMORY.INVALIDATE($a, $b) YIELD edge RETURN edge",
        "MATCH (n) WITH n CALL memory.invalidate($a, $b) YIELD edge RETURN edge",
        "CREATE INDEX i FOR (f:Fact) ON (f.kind)",
        "CREATE FULLTEXT INDEX ft FOR (n:Fact) ON EACH [n.text]",
        "CREATE VECTOR INDEX v FOR (f:Fact) ON (f.embedding)",
        "DROP INDEX i",
        "DROP INDEX i IF EXISTS",
    ] {
        assert_eq!(classify(q), Ok(true), "{q}");
    }
}

#[test]
fn classify_propagates_syntax_errors() {
    for bad in ["", "MATCH (n RETURN n", "CREATE", "RETURN 'unterminated"] {
        assert!(
            matches!(classify(bad), Err(BambooError::Syntax { .. })),
            "{bad}"
        );
    }
}

// ---------------------------------------------------------------------------
// RecallOptions
// ---------------------------------------------------------------------------

fn opts(pairs: &[(&str, Value)]) -> Result<RecallOptions, BambooError> {
    let m: BTreeMap<String, Value> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    RecallOptions::from_value(&Value::Map(m), 777)
}

#[test]
fn recall_options_defaults() {
    let d = RecallOptions::from_value(&Value::Null, 777).unwrap();
    assert_eq!(
        d,
        RecallOptions {
            max_postings_per_term: 777,
            ..RecallOptions::default()
        }
    );
    assert_eq!(opts(&[]).unwrap(), d);
    assert_eq!((d.k_kw, d.k_vec, d.n_seed, d.hops), (20, 20, 8, 1));
    assert_eq!((d.token_budget, d.limit, d.as_of), (2_000, 20, None));
    assert_eq!(d.weights, RankWeights::default());
    assert_eq!(d.temporal(), TemporalFilter::Current);
    // Explicit nulls mean "use the default".
    assert_eq!(
        opts(&[("hops", Value::Null), ("w_rrf", Value::Null)]).unwrap(),
        d
    );
}

#[test]
fn recall_options_overrides() {
    let o = opts(&[
        ("k_kw", Value::Int(5)),
        ("k_vec", Value::Int(6)),
        ("n_seed", Value::Int(3)),
        ("hops", Value::Int(2)),
        ("token_budget", Value::Int(100)),
        ("max_postings_per_term", Value::Int(9)),
        ("limit", Value::Int(4)),
        ("w_rrf", Value::Float(0.5)),
        ("w_recency", Value::Int(0)),
        ("w_confidence", Value::Float(0.25)),
        ("half_life_days", Value::Int(7)),
        ("w_keyword", Value::Float(1.5)),
        ("w_vector", Value::Int(3)),
        ("rrf_k", Value::Int(60)),
        ("as_of", Value::String("2026-11-19T14:30:00Z".into())),
    ])
    .unwrap();
    assert_eq!((o.k_kw, o.k_vec, o.n_seed, o.hops), (5, 6, 3, 2));
    assert_eq!(
        (o.token_budget, o.max_postings_per_term, o.limit),
        (100, 9, 4)
    );
    assert_eq!(
        o.weights,
        RankWeights {
            w_rrf: 0.5,
            w_recency: 0.0,
            w_confidence: 0.25,
            half_life_days: 7.0,
            w_keyword: 1.5,
            w_vector: 3.0,
            rrf_k: 60.0,
        }
    );
    let t = parse_rfc3339("2026-11-19T14:30:00Z").unwrap();
    assert_eq!(o.as_of, Some(t));
    assert_eq!(o.temporal(), TemporalFilter::AsOf(t));
    assert_eq!(opts(&[("as_of", Value::Int(42))]).unwrap().as_of, Some(42));
}

#[test]
fn recall_option_k_sets_both_branches_unless_overridden() {
    let o = opts(&[("k", Value::Int(7))]).unwrap();
    assert_eq!((o.k_kw, o.k_vec), (7, 7));
    let o = opts(&[("k", Value::Int(7)), ("k_vec", Value::Int(2))]).unwrap();
    assert_eq!((o.k_kw, o.k_vec), (7, 2));
    // k = 0 means "not set".
    let o = opts(&[("k", Value::Int(0))]).unwrap();
    assert_eq!((o.k_kw, o.k_vec), (20, 20));
}

#[test]
fn recall_hops_are_capped() {
    for h in 0..=MAX_RECALL_HOPS as i64 {
        assert_eq!(opts(&[("hops", Value::Int(h))]).unwrap().hops, h as u32);
    }
    for bad in [
        Value::Int(MAX_RECALL_HOPS as i64 + 1),
        Value::Int(i64::MAX),
        Value::Int(-1),
        Value::Float(1.0),
        Value::String("1".into()),
        Value::Bool(true),
    ] {
        let e = opts(&[("hops", bad.clone())]).unwrap_err();
        assert_eq!(e.code(), "INVALID_ARGUMENT", "{bad:?}");
    }
}

#[test]
fn recall_integer_options_reject_negatives_and_non_integers() {
    for k in [
        "k",
        "k_kw",
        "k_vec",
        "n_seed",
        "token_budget",
        "max_postings_per_term",
        "limit",
    ] {
        for bad in [Value::Int(-1), Value::Float(2.0), Value::String("5".into())] {
            let e = opts(&[(k, bad.clone())]).unwrap_err();
            assert_eq!(e.code(), "INVALID_ARGUMENT", "{k} = {bad:?}");
            assert!(e.to_string().contains(k), "{e}");
        }
        assert!(opts(&[(k, Value::Int(i64::MAX))]).is_ok(), "{k}");
    }
}

#[test]
fn recall_weights_must_be_finite_and_non_negative() {
    for k in [
        "w_rrf",
        "w_recency",
        "w_confidence",
        "half_life_days",
        "w_keyword",
        "w_vector",
        "rrf_k",
    ] {
        for bad in [
            Value::Float(-0.1),
            Value::Int(-1),
            Value::Float(f64::NAN),
            Value::Float(f64::INFINITY),
            Value::String("0.5".into()),
            Value::Bool(true),
        ] {
            let e = opts(&[(k, bad.clone())]).unwrap_err();
            assert_eq!(e.code(), "INVALID_ARGUMENT", "{k} = {bad:?}");
        }
        assert!(opts(&[(k, Value::Float(0.0))]).is_ok(), "{k}");
        assert!(opts(&[(k, Value::Int(3))]).is_ok(), "{k}");
    }
}

#[test]
fn recall_needs_a_list_with_weight() {
    let e = opts(&[
        ("w_keyword", Value::Int(0)),
        ("w_vector", Value::Float(0.0)),
    ])
    .unwrap_err();
    assert_eq!(e.code(), "INVALID_ARGUMENT");
    assert!(e.to_string().contains("w_keyword"), "{e}");
}

#[test]
fn recall_options_reject_unknown_keys_and_non_maps() {
    let e = opts(&[("hop", Value::Int(1))]).unwrap_err();
    assert!(e.to_string().contains("unknown recall option `hop`"), "{e}");
    for bad in [
        Value::Int(1),
        Value::String("{}".into()),
        Value::List(vec![]),
        Value::Bool(false),
    ] {
        let e = RecallOptions::from_value(&bad, 1).unwrap_err();
        assert_eq!(e.code(), "INVALID_ARGUMENT", "{bad:?}");
    }
    for bad in [
        Value::String("yesterday".into()),
        Value::Float(1.5),
        Value::Bool(true),
    ] {
        assert!(opts(&[("as_of", bad.clone())]).is_err(), "{bad:?}");
    }
}

#[test]
fn token_estimate_is_ceil_bytes_over_four() {
    for (bytes, tokens) in [(0, 0), (1, 1), (3, 1), (4, 1), (5, 2), (8, 2), (2_001, 501)] {
        assert_eq!(estimate_tokens(bytes), tokens, "{bytes}");
    }
    assert_eq!(estimate_tokens(usize::MAX), usize::MAX / 4 + 1);
}

fn fact(text: &str) -> VertexRecord {
    let mut properties = BTreeMap::new();
    properties.insert("text".into(), Value::String(text.into()));
    VertexRecord {
        id: ObjectId::new(),
        labels: vec!["Fact".into()],
        visibility: Visibility::Company,
        owner: "alice".into(),
        confidence: 0.9,
        valid_from: 1_000,
        valid_to: None,
        created_at: 1_000,
        properties,
    }
}

fn hit(bm25: Option<usize>, vec: Option<usize>, dist: Option<u32>) -> RecallHit {
    RecallHit {
        record: fact("checkout-api timeout"),
        score: 0.5,
        rrf: 0.03,
        bm25_rank: bm25,
        vec_rank: vec,
        graph_distance: dist,
        entities: vec!["checkout-api".into()],
        sources: vec!["jira://OPS-482".into()],
        tokens: 5,
    }
}

#[test]
fn recall_hit_via_lists_every_retrieval_path() {
    assert_eq!(hit(Some(1), None, Some(0)).via(), vec!["bm25"]);
    assert_eq!(hit(None, Some(1), None).via(), vec!["vector"]);
    assert_eq!(hit(Some(1), Some(2), Some(0)).via(), vec!["bm25", "vector"]);
    // Distance 0 is the seed itself, not graph expansion.
    assert_eq!(hit(None, None, Some(1)).via(), vec!["graph"]);
    assert_eq!(
        hit(Some(3), Some(1), Some(2)).via(),
        vec!["bm25", "vector", "graph"]
    );
    assert!(hit(None, None, None).via().is_empty());
}

#[test]
fn recall_hit_value_shape() {
    let h = hit(Some(1), None, Some(1));
    let Value::Map(m) = h.to_value() else {
        panic!("not a map")
    };
    let keys: Vec<&str> = m.keys().map(String::as_str).collect();
    assert_eq!(
        keys,
        [
            "confidence",
            "created_at",
            "entities",
            "id",
            "owner",
            "rrf",
            "score",
            "sources",
            "text",
            "tokens",
            "valid_from",
            "valid_to",
            "via"
        ]
    );
    assert_eq!(m["text"], Value::String("checkout-api timeout".into()));
    assert_eq!(m["id"], Value::String(h.record.id.as_string()));
    assert_eq!(m["valid_to"], Value::Null);
    assert_eq!(m["valid_from"], Value::String(format_micros(1_000)));
    assert_eq!(m["tokens"], Value::Int(5));
    assert_eq!(
        m["via"],
        Value::List(vec![
            Value::String("bm25".into()),
            Value::String("graph".into())
        ])
    );
    let mut no_text = hit(None, None, None);
    no_text.record.properties.clear();
    assert_eq!(no_text.text(), "");
}

// ---------------------------------------------------------------------------
// System-property mapping
// ---------------------------------------------------------------------------

fn edge() -> EdgeRecord {
    EdgeRecord {
        id: ObjectId::new(),
        src: ObjectId::new(),
        dst: ObjectId::new(),
        rel_type: "ABOUT".into(),
        owner: "alice".into(),
        valid_from: 1_000,
        valid_to: None,
        created_at: 1_000,
        properties: BTreeMap::new(),
    }
}

#[test]
fn vertex_id_and_created_at_are_immutable() {
    let mut v = fact("x");
    let before = v.clone();
    let e = set_vertex_property(&mut v, "id", Value::String(ObjectId::new().as_string()));
    assert!(matches!(e, Err(BambooError::ImmutableIdentifier(_))));
    assert!(matches!(
        set_vertex_property(&mut v, "id", Value::Null),
        Err(BambooError::ImmutableIdentifier(_))
    ));
    assert!(matches!(
        set_vertex_property(&mut v, "created_at", Value::Int(5)),
        Err(BambooError::Constraint(_))
    ));
    assert_eq!(v, before, "a rejected SET must not modify the record");
}

#[test]
fn vertex_visibility_and_owner() {
    let mut v = fact("x");
    for (s, want) in [
        ("private", Visibility::Private),
        ("company", Visibility::Company),
        ("team:sre", Visibility::Team("sre".into())),
    ] {
        set_vertex_property(&mut v, "visibility", Value::String(s.into())).unwrap();
        assert_eq!(v.visibility, want);
        assert_eq!(vertex_property(&v, "visibility"), Value::String(s.into()));
    }
    for bad in ["public", "team:", "team:a/b", "", "Company"] {
        let e = set_vertex_property(&mut v, "visibility", Value::String(bad.into())).unwrap_err();
        assert_eq!(e.code(), "INVALID_ARGUMENT", "{bad}");
    }
    assert_eq!(
        set_vertex_property(&mut v, "visibility", Value::Int(1))
            .unwrap_err()
            .code(),
        "TYPE"
    );
    assert_eq!(
        set_vertex_property(&mut v, "visibility", Value::Null)
            .unwrap_err()
            .code(),
        "TYPE"
    );
    set_vertex_property(&mut v, "owner", Value::String("bob".into())).unwrap();
    assert_eq!(v.owner, "bob");
    assert_eq!(
        set_vertex_property(&mut v, "owner", Value::Int(1))
            .unwrap_err()
            .code(),
        "TYPE"
    );
}

#[test]
fn vertex_confidence_is_a_probability() {
    let mut v = fact("x");
    for ok in [
        Value::Float(0.0),
        Value::Float(1.0),
        Value::Float(0.42),
        Value::Int(1),
        Value::Int(0),
    ] {
        set_vertex_property(&mut v, "confidence", ok.clone()).unwrap();
        assert_eq!(Value::Float(v.confidence).as_f64(), ok.as_f64());
    }
    for bad in [
        Value::Float(-0.01),
        Value::Float(1.01),
        Value::Int(2),
        Value::Float(f64::NAN),
    ] {
        let e = set_vertex_property(&mut v, "confidence", bad.clone()).unwrap_err();
        assert_eq!(e.code(), "INVALID_ARGUMENT", "{bad:?}");
    }
    for bad in [Value::String("0.5".into()), Value::Null, Value::Bool(true)] {
        let e = set_vertex_property(&mut v, "confidence", bad.clone()).unwrap_err();
        assert_eq!(e.code(), "TYPE", "{bad:?}");
    }
}

#[test]
fn vertex_validity_bounds() {
    let mut v = fact("x");
    set_vertex_property(
        &mut v,
        "valid_from",
        Value::String("2026-01-01T00:00:00Z".into()),
    )
    .unwrap();
    assert_eq!(v.valid_from, parse_rfc3339("2026-01-01T00:00:00Z").unwrap());
    set_vertex_property(&mut v, "valid_from", Value::Int(123)).unwrap();
    assert_eq!(v.valid_from, 123);
    set_vertex_property(&mut v, "valid_to", Value::Int(456)).unwrap();
    assert_eq!(v.valid_to, Some(456));
    assert_eq!(
        vertex_property(&v, "valid_to"),
        Value::String(format_micros(456))
    );
    set_vertex_property(&mut v, "valid_to", Value::Null).unwrap();
    assert_eq!(v.valid_to, None);
    assert_eq!(vertex_property(&v, "valid_to"), Value::Null);
    for bad in [Value::Null, Value::Float(1.0), Value::Bool(true)] {
        assert_eq!(
            set_vertex_property(&mut v, "valid_from", bad.clone())
                .unwrap_err()
                .code(),
            "TYPE",
            "{bad:?}"
        );
    }
    assert!(set_vertex_property(&mut v, "valid_to", Value::String("soon".into())).is_err());
}

#[test]
fn vertex_embedding_is_routed_to_the_vector_index() {
    let mut v = fact("x");
    let change = set_vertex_property(
        &mut v,
        "embedding",
        Value::List(vec![Value::Float(0.5), Value::Int(1)]),
    )
    .unwrap();
    assert_eq!(change, Some(EmbeddingChange::Set(vec![0.5, 1.0])));
    assert!(
        !v.properties.contains_key("embedding"),
        "never stored on V/"
    );
    assert_eq!(
        set_vertex_property(&mut v, "embedding", Value::Null).unwrap(),
        Some(EmbeddingChange::Remove)
    );
    for bad in [
        Value::String("[1,2]".into()),
        Value::List(vec![Value::String("a".into())]),
        Value::List(vec![Value::List(vec![])]),
        Value::List(vec![Value::Null]),
    ] {
        assert_eq!(
            set_vertex_property(&mut v, "embedding", bad.clone())
                .unwrap_err()
                .code(),
            "TYPE",
            "{bad:?}"
        );
    }
}

#[test]
fn vertex_free_properties_set_and_remove() {
    let mut v = fact("x");
    assert_eq!(
        set_vertex_property(&mut v, "kind", Value::String("ops".into())).unwrap(),
        None
    );
    assert_eq!(vertex_property(&v, "kind"), Value::String("ops".into()));
    set_vertex_property(&mut v, "kind", Value::Null).unwrap();
    assert!(!v.properties.contains_key("kind"));
    assert_eq!(vertex_property(&v, "kind"), Value::Null);
    // Removing a property that does not exist is a no-op.
    set_vertex_property(&mut v, "never", Value::Null).unwrap();
}

#[test]
fn vertex_property_reads_every_system_field() {
    let v = fact("x");
    for k in SYSTEM_PROPERTIES {
        // Every system property has a value (only valid_to may be null).
        let val = vertex_property(&v, k);
        assert!(k == "valid_to" || !val.is_null(), "{k}");
    }
    assert_eq!(vertex_property(&v, "id"), Value::String(v.id.as_string()));
    assert_eq!(vertex_property(&v, "owner"), Value::String("alice".into()));
    assert_eq!(vertex_property(&v, "confidence"), Value::Float(0.9));
    assert_eq!(
        vertex_property(&v, "created_at"),
        Value::String(format_micros(1_000))
    );
    assert_eq!(vertex_property(&v, "embedding"), Value::Null);
}

#[test]
fn edge_system_fields() {
    let mut e = edge();
    let before = e.clone();
    assert!(matches!(
        set_edge_property(&mut e, "id", Value::Int(1)),
        Err(BambooError::ImmutableIdentifier(_))
    ));
    for ro in ["created_at", "owner"] {
        assert!(matches!(
            set_edge_property(&mut e, ro, Value::String("x".into())),
            Err(BambooError::Constraint(_))
        ));
    }
    assert_eq!(e, before);
    set_edge_property(
        &mut e,
        "valid_to",
        Value::String("2026-01-01T00:00:00Z".into()),
    )
    .unwrap();
    assert!(e.valid_to.is_some());
    set_edge_property(&mut e, "valid_to", Value::Null).unwrap();
    assert!(e.valid_to.is_none());
    set_edge_property(&mut e, "valid_from", Value::Int(9)).unwrap();
    assert_eq!(e.valid_from, 9);
    assert_eq!(
        set_edge_property(&mut e, "valid_from", Value::Bool(true))
            .unwrap_err()
            .code(),
        "TYPE"
    );
    set_edge_property(&mut e, "weight", Value::Float(0.5)).unwrap();
    assert_eq!(edge_property(&e, "weight"), Value::Float(0.5));
    set_edge_property(&mut e, "weight", Value::Null).unwrap();
    assert_eq!(edge_property(&e, "weight"), Value::Null);
    assert_eq!(edge_property(&e, "id"), Value::String(e.id.as_string()));
    assert_eq!(edge_property(&e, "owner"), Value::String("alice".into()));
    assert_eq!(
        edge_property(&e, "valid_from"),
        Value::String(format_micros(9))
    );
    assert_eq!(
        edge_property(&e, "created_at"),
        Value::String(format_micros(1_000))
    );
}

#[test]
fn timestamps_accept_rfc3339_or_integer_micros() {
    assert_eq!(value_to_micros(&Value::Int(-5), "t").unwrap(), -5);
    let z = value_to_micros(&Value::String("2026-11-19T14:30:00Z".into()), "t").unwrap();
    let off = value_to_micros(&Value::String("2026-11-19T20:00:00+05:30".into()), "t").unwrap();
    assert_eq!(z, off, "offsets are normalised to UTC");
    let frac = value_to_micros(&Value::String("2026-11-19T14:30:00.000123Z".into()), "t").unwrap();
    assert_eq!(frac - z, 123);
    for bad in [
        "",
        "2026-11-19",
        "14:30",
        "not a date",
        "2026-13-01T00:00:00Z",
    ] {
        assert!(
            value_to_micros(&Value::String(bad.into()), "t").is_err(),
            "{bad}"
        );
    }
    let e = value_to_micros(&Value::Float(1.0), "as_of").unwrap_err();
    assert_eq!(e.code(), "TYPE");
    assert!(e.to_string().contains("as_of"), "{e}");
    assert_eq!(
        value_to_micros(&Value::Null, "t").unwrap_err().code(),
        "TYPE"
    );
}

#[test]
fn embeddings_must_be_numeric_lists() {
    assert_eq!(
        value_to_embedding(&Value::List(vec![Value::Int(1), Value::Float(-0.5)])).unwrap(),
        vec![1.0f32, -0.5]
    );
    assert_eq!(
        value_to_embedding(&Value::List(vec![])).unwrap(),
        Vec::<f32>::new()
    );
    assert!(value_to_embedding(&Value::Float(1.0)).is_err());
    assert!(value_to_embedding(&Value::List(vec![Value::Bool(true)])).is_err());
}

#[test]
fn embeddings_may_come_in_pieces() {
    let v = |x: f64| Value::List(vec![Value::Float(x), Value::Float(0.0)]);
    assert_eq!(
        value_to_embedding_change(&Value::List(vec![v(1.0), v(0.5)])).unwrap(),
        EmbeddingChange::Pieces(vec![vec![1.0, 0.0], vec![0.5, 0.0]])
    );
    // One piece is just a vector; null removes them all.
    assert_eq!(
        value_to_embedding_change(&Value::List(vec![v(1.0)])).unwrap(),
        EmbeddingChange::Set(vec![1.0, 0.0])
    );
    assert_eq!(
        value_to_embedding_change(&Value::Null).unwrap(),
        EmbeddingChange::Remove
    );
    assert!(value_to_embedding_change(&Value::List(vec![v(1.0), Value::Int(1)])).is_err());
    assert!(value_to_embedding_change(&Value::List(vec![v(1.0); 65]))
        .unwrap_err()
        .to_string()
        .contains("at most 64"));
}

#[test]
fn visibility_combines_scope_and_time() {
    let mut v = fact("x");
    v.owner = "bob".into();
    v.visibility = Visibility::Team("sre".into());
    v.valid_from = 100;
    v.valid_to = Some(200);
    let sre = ScopeSet::new("carol").with_team("sre");
    let outsider = ScopeSet::new("dave").with_company();
    let owner = ScopeSet::new("bob");
    let admin = ScopeSet::admin("root");
    for (scope, can) in [
        (&sre, true),
        (&outsider, false),
        (&owner, true),
        (&admin, true),
    ] {
        assert_eq!(
            vertex_visible(&v, scope, TemporalFilter::All, 150),
            can,
            "{scope:?}"
        );
    }
    // Time: [valid_from, valid_to) half-open interval.
    assert!(vertex_visible(&v, &sre, TemporalFilter::AsOf(100), 0));
    assert!(vertex_visible(&v, &sre, TemporalFilter::AsOf(199), 0));
    assert!(!vertex_visible(&v, &sre, TemporalFilter::AsOf(200), 0));
    assert!(!vertex_visible(&v, &sre, TemporalFilter::AsOf(99), 0));
    assert!(vertex_visible(&v, &sre, TemporalFilter::Current, 150));
    assert!(!vertex_visible(&v, &sre, TemporalFilter::Current, 200));
    // Time never grants access that scope denies.
    assert!(!vertex_visible(&v, &outsider, TemporalFilter::AsOf(150), 0));
}

proptest! {
    #[test]
    fn rejected_system_writes_never_mutate_the_record(
        key in prop::sample::select(&["id", "created_at", "visibility", "confidence", "valid_from", "embedding"][..]),
        bad in prop_oneof![
            Just(Value::Bool(true)),
            Just(Value::Float(f64::NAN)),
            Just(Value::String("garbage".into())),
            Just(Value::List(vec![Value::String("x".into())])),
            Just(Value::Map(BTreeMap::new())),
        ],
    ) {
        let mut v = fact("x");
        let before = v.clone();
        if set_vertex_property(&mut v, key, bad).is_err() {
            prop_assert_eq!(v, before);
        }
    }

    #[test]
    fn classify_never_panics(s in "\\PC{0,80}") {
        let _ = classify(&s);
    }
}

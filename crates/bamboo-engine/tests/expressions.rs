// SPDX-License-Identifier: Elastic-2.0
//! Unit tests for Cypher expression evaluation (`executor::eval`) and runtime
//! value semantics (`value::*`): three-valued logic, null propagation,
//! numeric edge cases (overflow, NaN, exact int/float comparison), every
//! operator and every scalar function, plus ordering/grouping invariants.

use bamboo_core::model::EdgeRecord;
use bamboo_core::model::{format_micros, Micros, Value, VertexRecord, Visibility};
use bamboo_core::{BambooError, ObjectId};
use bamboo_cypher::ast::{Clause, Expr, Statement};
use bamboo_engine::executor::{eval, Row};
use bamboo_engine::value::{cmp_int_float, cypher_cmp, cypher_eq, num_cmp, order_cmp, RtValue};
use proptest::prelude::*;
use serde_json::{json, Value as J};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::sync::Arc;

const NOW: Micros = 1_764_000_000_123_456;

fn parse_expr(src: &str) -> Expr {
    match bamboo_cypher::parse(&format!("RETURN {src}")).unwrap_or_else(|e| panic!("{src}: {e}")) {
        Statement::Query(q) => match q.clauses.into_iter().last() {
            Some(Clause::Return(p)) => p.items.into_iter().next().unwrap().expr,
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

fn params(p: J) -> BTreeMap<String, Value> {
    match Value::from_json(&p) {
        Value::Map(m) => m,
        _ => BTreeMap::new(),
    }
}

fn try_eval_with(
    src: &str,
    row: &Row,
    p: &BTreeMap<String, Value>,
) -> Result<RtValue, BambooError> {
    eval(&parse_expr(src), row, p, NOW)
}

fn try_ev(src: &str) -> Result<RtValue, BambooError> {
    let mut p = params(json!({"min": i64::MIN, "max": i64::MAX}));
    p.insert("nan".into(), Value::Float(f64::NAN));
    p.insert("inf".into(), Value::Float(f64::INFINITY));
    try_eval_with(src, &Row::new(), &p)
}

fn ev(src: &str) -> RtValue {
    try_ev(src).unwrap_or_else(|e| panic!("{src}: {e}"))
}

/// Evaluate and render as JSON (integers and floats stay distinguishable:
/// `json!(1) != json!(1.0)`).
fn j(src: &str) -> J {
    ev(src).to_json()
}

#[track_caller]
fn check(cases: &[(&str, J)]) {
    for (src, want) in cases {
        assert_eq!(&j(src), want, "{src}");
    }
}

#[track_caller]
fn err_code(src: &str) -> &'static str {
    match try_ev(src) {
        Ok(v) => panic!("{src} should fail, got {v:?}"),
        Err(e) => e.code(),
    }
}

fn float(src: &str) -> f64 {
    match ev(src) {
        RtValue::Float(f) => f,
        other => panic!("{src}: expected FLOAT, got {other:?}"),
    }
}

/// Fixed ids so every fixture built by a test refers to the same objects.
fn oid(n: u8) -> ObjectId {
    ObjectId::parse(&format!("0192f0c1-0000-7000-8000-0000000000{n:02x}")).unwrap()
}

fn vertex() -> VertexRecord {
    let mut properties = BTreeMap::new();
    properties.insert("name".into(), Value::String("checkout-api".into()));
    properties.insert("tier".into(), Value::Int(1));
    VertexRecord {
        id: oid(1),
        labels: vec!["Entity".into(), "Service".into()],
        visibility: Visibility::Company,
        owner: "alice".into(),
        confidence: 0.75,
        valid_from: 1_000_000,
        valid_to: None,
        created_at: 2_000_000,
        properties,
    }
}

fn edge(src: &VertexRecord) -> EdgeRecord {
    let mut properties = BTreeMap::new();
    properties.insert("since".into(), Value::Int(2020));
    EdgeRecord {
        id: oid(2),
        src: src.id,
        dst: oid(3),
        rel_type: "DEPENDS_ON".into(),
        owner: "alice".into(),
        valid_from: 1_000_000,
        valid_to: Some(3_000_000),
        created_at: 1_000_000,
        properties,
    }
}

fn graph_row() -> (Row, VertexRecord, EdgeRecord) {
    let v = vertex();
    let e = edge(&v);
    let mut row = Row::new();
    row.insert("n".into(), RtValue::Node(Arc::new(v.clone())));
    row.insert("r".into(), RtValue::Rel(Arc::new(e.clone())));
    (row, v, e)
}

fn jg(src: &str) -> J {
    let (row, _, _) = graph_row();
    try_eval_with(src, &row, &BTreeMap::new())
        .unwrap_or_else(|e| panic!("{src}: {e}"))
        .to_json()
}

// ---------------------------------------------------------------------------
// Literals, parameters, variables, property access
// ---------------------------------------------------------------------------

#[test]
fn literals() {
    check(&[
        ("null", J::Null),
        ("true", json!(true)),
        ("false", json!(false)),
        ("42", json!(42)),
        ("-42", json!(-42)),
        ("1.5", json!(1.5)),
        ("'a'", json!("a")),
        ("[1, 'a', null, [2]]", json!([1, "a", null, [2]])),
        (
            "{a: 1, b: {c: [true]}}",
            json!({"a": 1, "b": {"c": [true]}}),
        ),
        ("[]", json!([])),
        ("{}", json!({})),
    ]);
}

#[test]
fn parameters() {
    let p = params(json!({"s": "x", "i": 7, "l": [1, 2], "m": {"k": null}, "n": null}));
    let row = Row::new();
    for (src, want) in [
        ("$s", json!("x")),
        ("$i", json!(7)),
        ("$l", json!([1, 2])),
        ("$m", json!({"k": null})),
        ("$n", J::Null),
        ("$m.k", J::Null),
        ("$l[1]", json!(2)),
    ] {
        assert_eq!(
            try_eval_with(src, &row, &p).unwrap().to_json(),
            want,
            "{src}"
        );
    }
    let e = try_eval_with("$missing", &row, &p).unwrap_err();
    assert_eq!(e.code(), "INVALID_ARGUMENT");
    assert!(e.to_string().contains("$missing"), "{e}");
}

#[test]
fn unbound_variables_are_plan_errors() {
    assert_eq!(err_code("x"), "PLAN");
    assert_eq!(err_code("x.prop"), "PLAN");
}

#[test]
fn property_access() {
    check(&[
        ("{a: 1}.a", json!(1)),
        ("{a: 1}.missing", J::Null),
        ("{a: {b: 2}}.a.b", json!(2)),
        ("null.a", J::Null),
        ("{a: null}.a.b", J::Null),
    ]);
    for bad in ["1.a", "'s'.a", "true.a", "[1].a"] {
        assert_eq!(err_code(bad), "TYPE", "{bad}");
    }
}

#[test]
fn node_and_relationship_properties_include_system_fields() {
    let (_, v, e) = graph_row();
    assert_eq!(jg("n.name"), json!("checkout-api"));
    assert_eq!(jg("n.missing"), J::Null);
    assert_eq!(jg("n.id"), json!(v.id.as_string()));
    assert_eq!(jg("n.visibility"), json!("company"));
    assert_eq!(jg("n.owner"), json!("alice"));
    assert_eq!(jg("n.confidence"), json!(0.75));
    assert_eq!(jg("n.valid_from"), json!(format_micros(1_000_000)));
    assert_eq!(jg("n.valid_to"), J::Null);
    assert_eq!(jg("n.created_at"), json!(format_micros(2_000_000)));
    assert_eq!(jg("n['tier']"), json!(1));
    // `embedding` is never stored on the vertex.
    assert_eq!(jg("n.embedding"), J::Null);
    assert_eq!(jg("r.since"), json!(2020));
    assert_eq!(jg("r.id"), json!(e.id.as_string()));
    assert_eq!(jg("r.valid_to"), json!(format_micros(3_000_000)));
    assert_eq!(jg("r.owner"), json!("alice"));
}

// ---------------------------------------------------------------------------
// Three-valued boolean logic
// ---------------------------------------------------------------------------

fn tv(x: Option<bool>) -> &'static str {
    match x {
        Some(true) => "true",
        Some(false) => "false",
        None => "null",
    }
}

fn tv_json(x: Option<bool>) -> J {
    x.map(J::Bool).unwrap_or(J::Null)
}

const TRUTH: [Option<bool>; 3] = [Some(true), Some(false), None];

#[test]
fn and_or_xor_follow_kleene_logic_for_all_27_combinations() {
    for a in TRUTH {
        for b in TRUTH {
            let and = match (a, b) {
                (Some(false), _) | (_, Some(false)) => Some(false),
                (Some(true), Some(true)) => Some(true),
                _ => None,
            };
            let or = match (a, b) {
                (Some(true), _) | (_, Some(true)) => Some(true),
                (Some(false), Some(false)) => Some(false),
                _ => None,
            };
            let xor = match (a, b) {
                (Some(x), Some(y)) => Some(x != y),
                _ => None,
            };
            let (sa, sb) = (tv(a), tv(b));
            assert_eq!(j(&format!("{sa} AND {sb}")), tv_json(and), "{sa} AND {sb}");
            assert_eq!(j(&format!("{sa} OR {sb}")), tv_json(or), "{sa} OR {sb}");
            assert_eq!(j(&format!("{sa} XOR {sb}")), tv_json(xor), "{sa} XOR {sb}");
        }
        assert_eq!(j(&format!("NOT {}", tv(a))), tv_json(a.map(|x| !x)));
    }
}

#[test]
fn boolean_operators_reject_non_booleans() {
    for bad in [
        "1 AND true",
        "true AND 1",
        "null AND 'x'",
        "1 OR false",
        "false OR [1]",
        "1 XOR true",
        "true XOR 1",
        "NOT 1",
        "NOT 'true'",
    ] {
        assert_eq!(err_code(bad), "TYPE", "{bad}");
    }
}

#[test]
fn and_or_short_circuit_on_the_left_operand() {
    // The right side is not evaluated once the result is decided, so even
    // an erroring operand is skipped.
    check(&[
        ("false AND 1/0 = 1", json!(false)),
        ("true OR 1/0 = 1", json!(true)),
        ("false AND 1", json!(false)),
    ]);
    assert_eq!(err_code("true AND 1/0 = 1"), "INVALID_ARGUMENT");
    // XOR always needs both sides.
    assert_eq!(err_code("true XOR 1/0 = 1"), "INVALID_ARGUMENT");
}

#[test]
fn precedence_not_and_xor_or() {
    check(&[
        ("NOT false AND false", json!(false)), // (NOT false) AND false
        ("true OR true AND false", json!(true)), // true OR (true AND false)
        ("true XOR true OR true", json!(true)), // (true XOR true) OR true
        ("false AND true XOR true", json!(true)), // (false AND true) XOR true
        ("NOT 1 = 2", json!(true)),            // NOT (1 = 2)
    ]);
}

// ---------------------------------------------------------------------------
// Equality and comparison
// ---------------------------------------------------------------------------

#[test]
fn equality() {
    check(&[
        ("1 = 1", json!(true)),
        ("1 = 1.0", json!(true)),
        ("1 <> 1.0", json!(false)),
        ("1 = 2", json!(false)),
        ("'a' = 'a'", json!(true)),
        ("'a' = 'A'", json!(false)),
        ("'1' = 1", json!(false)),
        ("true = 1", json!(false)),
        ("true = true", json!(true)),
        ("null = null", J::Null),
        ("null <> null", J::Null),
        ("1 = null", J::Null),
        ("null <> 1", J::Null),
        ("[1, 2] = [1, 2]", json!(true)),
        ("[1, 2] = [1.0, 2.0]", json!(true)),
        ("[1, 2] = [2, 1]", json!(false)),
        ("[1] = [1, 2]", json!(false)),
        ("[1, null] = [1, 2]", J::Null),
        ("[1, null] = [2, null]", json!(false)), // decided by the non-null pair
        ("[[1]] = [[1]]", json!(true)),
        ("{a: 1} = {a: 1.0}", json!(true)),
        ("{a: 1} = {b: 1}", json!(false)),
        ("{a: 1} = {a: 1, b: 2}", json!(false)),
        ("{a: null} = {a: null}", J::Null),
        ("{a: null, b: 1} = {a: null, b: 2}", json!(false)),
        ("[1] = {a: 1}", json!(false)),
        ("[] = []", json!(true)),
        ("{} = {}", json!(true)),
    ]);
    let (row, _, _) = graph_row();
    let p = BTreeMap::new();
    for (src, want) in [
        ("n = n", json!(true)),
        ("r = r", json!(true)),
        ("n = r", json!(false)),
        ("n <> n", json!(false)),
    ] {
        assert_eq!(
            try_eval_with(src, &row, &p).unwrap().to_json(),
            want,
            "{src}"
        );
    }
}

#[test]
fn integer_float_comparison_is_exact_beyond_2_pow_53() {
    // 2^53 + 1 is not representable as f64; `as f64` rounding used to make
    // these equal.
    check(&[
        ("9007199254740993 = 9007199254740992.0", json!(false)),
        ("9007199254740993 <> 9007199254740992.0", json!(true)),
        ("9007199254740993 > 9007199254740992.0", json!(true)),
        ("9007199254740992.0 < 9007199254740993", json!(true)),
        ("9007199254740992 = 9007199254740992.0", json!(true)),
        ("[9007199254740993] = [9007199254740992.0]", json!(false)),
        ("9007199254740993 IN [9007199254740992.0]", json!(false)),
        // i64::MAX vs 2^63 (the first float above the i64 range).
        ("$max < 9223372036854775808.0", json!(true)),
        ("$max = 9223372036854775807.0", json!(false)), // that literal *is* 2^63
        ("$min = -9223372036854775808.0", json!(true)),
        ("$min > -9223372036854777856.0", json!(true)),
        ("$max < $inf", json!(true)),
        ("$min > -$inf", json!(true)),
        ("1 < 1.5", json!(true)),
        ("2 > 1.5", json!(true)),
        ("-1 < -0.5", json!(true)),
        ("-1 > -1.5", json!(true)),
        ("0 = -0.0", json!(true)),
    ]);
}

#[test]
fn ordering_comparisons() {
    check(&[
        ("1 < 2", json!(true)),
        ("2 <= 2", json!(true)),
        ("3 > 2.5", json!(true)),
        ("2.5 >= 3", json!(false)),
        ("'a' < 'b'", json!(true)),
        ("'B' < 'a'", json!(true)), // byte order, not locale order
        ("'ab' > 'a'", json!(true)),
        ("'' < 'a'", json!(true)),
        ("false < true", json!(true)),
        // Incomparable types and null give null, never an error.
        ("1 < 'a'", J::Null),
        ("'a' >= 1", J::Null),
        ("true > 0", J::Null),
        ("[1] < [2]", J::Null),
        ("{a: 1} < {a: 2}", J::Null),
        ("null < 1", J::Null),
        ("1 >= null", J::Null),
        ("null <= null", J::Null),
    ]);
}

#[test]
fn nan_compares_false_with_everything_but_is_unequal_to_itself() {
    check(&[
        ("$nan = $nan", json!(false)),
        ("$nan <> $nan", json!(true)),
        ("$nan = 1", json!(false)),
        ("$nan < 1", json!(false)),
        ("$nan > 1", json!(false)),
        ("$nan <= $nan", json!(false)),
        ("1 >= $nan", json!(false)),
        ("$max > $nan", json!(false)),
        // Regression: comparisons with NaN were null, so NOT(...) was null too.
        ("NOT ($nan < 1)", json!(true)),
        ("$nan IN [$nan]", json!(false)),
        ("0.0 / 0.0 = 0.0 / 0.0", json!(false)),
        ("$nan < 'a'", J::Null), // still incomparable with a string
        ("$nan = null", J::Null),
    ]);
}

#[test]
fn in_operator() {
    check(&[
        ("1 IN [1, 2]", json!(true)),
        ("3 IN [1, 2]", json!(false)),
        ("1 IN [1.0]", json!(true)),
        ("1 IN []", json!(false)),
        ("3 IN [1, null]", J::Null),
        ("1 IN [null, 1]", json!(true)),
        ("null IN [1]", J::Null),
        ("null IN []", json!(false)),
        ("1 IN null", J::Null),
        ("[1] IN [[1], [2]]", json!(true)),
        ("[1] IN [1]", json!(false)),
        ("'a' IN ['a', 'b']", json!(true)),
        ("{k: 1} IN [{k: 1}]", json!(true)),
    ]);
    for bad in ["1 IN 1", "1 IN 'abc'", "1 IN {a: 1}"] {
        assert_eq!(err_code(bad), "TYPE", "{bad}");
    }
}

#[test]
fn string_predicates() {
    check(&[
        ("'abc' STARTS WITH 'ab'", json!(true)),
        ("'abc' STARTS WITH 'bc'", json!(false)),
        ("'abc' ENDS WITH 'bc'", json!(true)),
        ("'abc' ENDS WITH 'ab'", json!(false)),
        ("'abc' CONTAINS 'b'", json!(true)),
        ("'abc' CONTAINS 'x'", json!(false)),
        ("'abc' CONTAINS ''", json!(true)),
        ("'' STARTS WITH ''", json!(true)),
        ("'ABC' STARTS WITH 'a'", json!(false)), // case-sensitive
        ("'héllo wörld' CONTAINS 'ö'", json!(true)),
        ("'ERR_504' ENDS WITH '504'", json!(true)),
        // Non-strings and nulls give null.
        ("1 STARTS WITH '1'", J::Null),
        ("'1' ENDS WITH 1", J::Null),
        ("null CONTAINS 'a'", J::Null),
        ("'a' CONTAINS null", J::Null),
        ("['a'] CONTAINS 'a'", J::Null),
    ]);
}

#[test]
fn is_null_and_is_not_null() {
    check(&[
        ("null IS NULL", json!(true)),
        ("null IS NOT NULL", json!(false)),
        ("1 IS NULL", json!(false)),
        ("1 IS NOT NULL", json!(true)),
        ("'' IS NULL", json!(false)),
        ("[] IS NOT NULL", json!(true)),
        ("{a: 1}.b IS NULL", json!(true)),
        ("(null = null) IS NULL", json!(true)),
        ("$nan IS NULL", json!(false)),
    ]);
}

// ---------------------------------------------------------------------------
// Arithmetic
// ---------------------------------------------------------------------------

#[test]
fn addition_and_concatenation() {
    check(&[
        ("1 + 2", json!(3)),
        ("1 + 2.0", json!(3.0)),
        ("1.5 + 1.5", json!(3.0)),
        ("'a' + 'b'", json!("ab")),
        ("'' + ''", json!("")),
        ("[1] + [2, 3]", json!([1, 2, 3])),
        ("[1] + 2", json!([1, 2])),
        ("[1] + [[2]]", json!([1, [2]])),
        ("[] + []", json!([])),
        ("[1] + null", J::Null),
        ("null + 1", J::Null),
        ("1 + null", J::Null),
        ("'a' + null", J::Null),
    ]);
    // Implicit conversions are not supported (use toString()).
    for bad in [
        "'a' + 1",
        "1 + 'a'",
        "true + 1",
        "{a: 1} + {b: 2}",
        "1 + [2]",
    ] {
        assert_eq!(err_code(bad), "TYPE", "{bad}");
    }
}

#[test]
fn subtraction_multiplication_division_modulo() {
    check(&[
        ("5 - 3", json!(2)),
        ("3 - 5", json!(-2)),
        ("5 - 0.5", json!(4.5)),
        ("6 * 7", json!(42)),
        ("1.5 * 2", json!(3.0)),
        ("7 / 2", json!(3)), // integer division truncates
        ("-7 / 2", json!(-3)),
        ("7 / -2", json!(-3)),
        ("7.0 / 2", json!(3.5)),
        ("7 / 2.0", json!(3.5)),
        ("7 % 3", json!(1)),
        ("-7 % 3", json!(-1)), // sign follows the dividend
        ("7 % -3", json!(1)),
        ("7.5 % 2", json!(1.5)),
        ("null - 1", J::Null),
        ("2 * null", J::Null),
        ("null / 0", J::Null),
        ("0 % null", J::Null),
    ]);
    for bad in ["'a' - 1", "[1] * 2", "true / 1", "1 % 'x'", "{a: 1} - 1"] {
        assert_eq!(err_code(bad), "TYPE", "{bad}");
    }
}

#[test]
fn power_always_returns_a_float_and_is_left_associative() {
    check(&[
        ("2 ^ 10", json!(1024.0)),
        ("2 ^ -1", json!(0.5)),
        ("4 ^ 0.5", json!(2.0)),
        ("2 ^ 3 ^ 2", json!(64.0)), // (2^3)^2
        ("null ^ 2", J::Null),
    ]);
    assert_eq!(err_code("'a' ^ 2"), "TYPE");
}

#[test]
fn integer_overflow_and_division_by_zero_are_errors() {
    for bad in [
        "$max + 1",
        "$min - 1",
        "$max * 2",
        "$min * -1",
        "$min / -1",
        "$min % -1",
        "-$min",
        "1 / 0",
        "0 / 0",
        "1 % 0",
    ] {
        assert_eq!(err_code(bad), "INVALID_ARGUMENT", "{bad}");
    }
    // Just inside the range is fine.
    check(&[
        ("$max - 1 + 1", json!(i64::MAX)),
        ("$min + 1 - 1", json!(i64::MIN)),
        ("-$max", json!(-i64::MAX)),
    ]);
}

#[test]
fn float_division_by_zero_follows_ieee_754() {
    assert_eq!(float("1 / 0.0"), f64::INFINITY);
    assert_eq!(float("-1 / 0.0"), f64::NEG_INFINITY);
    assert!(float("0.0 / 0.0").is_nan());
    assert!(float("1.0 % 0").is_nan());
    // Non-finite floats render as JSON null (JSON has no NaN/Infinity).
    assert_eq!(j("0.0 / 0.0"), J::Null);
    assert_eq!(j("1 / 0.0"), J::Null);
}

#[test]
fn unary_minus_and_plus() {
    check(&[
        ("-(1)", json!(-1)),
        ("-(1.5)", json!(-1.5)),
        ("-(-(2))", json!(2)),
        ("- -2", json!(2)),
        ("+3", json!(3)),
        ("-null", J::Null),
        ("-(0.0)", json!(-0.0)),
    ]);
    assert_eq!(err_code("-'a'"), "TYPE");
    assert_eq!(err_code("-[1]"), "TYPE");
}

#[test]
fn arithmetic_precedence() {
    check(&[
        ("2 + 3 * 4", json!(14)),
        ("(2 + 3) * 4", json!(20)),
        ("10 - 4 - 3", json!(3)), // left-associative
        ("100 / 10 / 5", json!(2)),
        ("2 * 3 % 4", json!(2)),
        ("1 + 2 = 3", json!(true)),
        ("1 + 2 * 3 > 6 AND 'x' = 'x'", json!(true)),
    ]);
}

// ---------------------------------------------------------------------------
// Indexing and CASE
// ---------------------------------------------------------------------------

#[test]
fn list_and_map_indexing() {
    check(&[
        ("[1, 2, 3][0]", json!(1)),
        ("[1, 2, 3][2]", json!(3)),
        ("[1, 2, 3][-1]", json!(3)),
        ("[1, 2, 3][-3]", json!(1)),
        ("[1, 2, 3][3]", J::Null),
        ("[1, 2, 3][-4]", J::Null),
        ("[][0]", J::Null),
        ("[1][$min]", J::Null), // no overflow when normalising the index
        ("[1][$max]", J::Null),
        ("[[1, 2]][0][1]", json!(2)),
        ("{a: 1}['a']", json!(1)),
        ("{a: 1}['b']", J::Null),
        ("null[0]", J::Null),
        ("[1][null]", J::Null),
        ("null['a']", J::Null),
    ]);
    for bad in ["[1]['a']", "{a: 1}[0]", "'abc'[0]", "1[0]", "[1][1.0]"] {
        assert_eq!(err_code(bad), "TYPE", "{bad}");
    }
}

#[test]
fn case_expressions() {
    check(&[
        ("CASE 2 WHEN 1 THEN 'a' WHEN 2 THEN 'b' END", json!("b")),
        ("CASE 3 WHEN 1 THEN 'a' END", J::Null),
        ("CASE 3 WHEN 1 THEN 'a' ELSE 'z' END", json!("z")),
        ("CASE 1 WHEN 1.0 THEN 'num' END", json!("num")),
        // null never equals null, so the simple form falls through.
        ("CASE null WHEN null THEN 1 ELSE 2 END", json!(2)),
        (
            "CASE WHEN false THEN 1 WHEN null THEN 2 WHEN true THEN 3 END",
            json!(3),
        ),
        ("CASE WHEN 1 THEN 'truthy?' ELSE 'no' END", json!("no")), // only `true` matches
        (
            "CASE WHEN 1 = 1 THEN 'first' WHEN true THEN 'second' END",
            json!("first"),
        ),
        ("CASE WHEN false THEN 1 END", J::Null),
    ]);
}

#[test]
fn case_only_evaluates_the_branch_it_takes() {
    check(&[
        ("CASE WHEN true THEN 1 ELSE 1 / 0 END", json!(1)),
        ("CASE WHEN false THEN 1 / 0 ELSE 2 END", json!(2)),
        (
            "CASE 1 WHEN 1 THEN 'ok' WHEN 1 / 0 THEN 'never' END",
            json!("ok"),
        ),
    ]);
    assert_eq!(
        err_code("CASE WHEN true THEN 1 / 0 END"),
        "INVALID_ARGUMENT"
    );
}

#[test]
fn aggregates_are_rejected_outside_projections() {
    for agg in [
        "count(1)",
        "sum(1)",
        "avg(1)",
        "min(1)",
        "max(1)",
        "collect(1)",
        "COUNT(1)",
    ] {
        assert_eq!(err_code(agg), "PLAN", "{agg}");
    }
    assert_eq!(
        eval(&Expr::CountStar, &Row::new(), &BTreeMap::new(), NOW)
            .unwrap_err()
            .code(),
        "PLAN"
    );
}

// ---------------------------------------------------------------------------
// Scalar functions
// ---------------------------------------------------------------------------

#[test]
fn graph_functions() {
    let (_, v, e) = graph_row();
    assert_eq!(jg("id(n)"), json!(v.id.as_string()));
    assert_eq!(jg("elementId(n)"), json!(v.id.as_string()));
    assert_eq!(jg("id(r)"), json!(e.id.as_string()));
    assert_eq!(jg("id(null)"), J::Null);
    assert_eq!(jg("labels(n)"), json!(["Entity", "Service"]));
    assert_eq!(jg("labels(null)"), J::Null);
    assert_eq!(jg("type(r)"), json!("DEPENDS_ON"));
    assert_eq!(jg("type(null)"), J::Null);
    // properties()/keys() expose user properties only, never system fields.
    assert_eq!(
        jg("properties(n)"),
        json!({"name": "checkout-api", "tier": 1})
    );
    assert_eq!(jg("properties(r)"), json!({"since": 2020}));
    assert_eq!(jg("keys(n)"), json!(["name", "tier"]));
    assert_eq!(jg("keys(r)"), json!(["since"]));

    let (row, _, _) = graph_row();
    let p = BTreeMap::new();
    for bad in ["id(1)", "labels(r)", "labels('x')", "type(n)", "type(1)"] {
        let e = try_eval_with(bad, &row, &p).unwrap_err();
        assert_eq!(e.code(), "TYPE", "{bad}");
    }
    assert_eq!(try_eval_with("id()", &row, &p).unwrap_err().code(), "PLAN");
}

#[test]
fn map_and_collection_functions() {
    check(&[
        ("properties({a: 1})", json!({"a": 1})),
        ("properties(null)", J::Null),
        ("keys({b: 1, a: 2})", json!(["a", "b"])),
        ("keys({})", json!([])),
        ("keys(null)", J::Null),
        ("size([1, 2, 3])", json!(3)),
        ("size([])", json!(0)),
        ("size('héllo')", json!(5)), // characters, not bytes
        ("size('')", json!(0)),
        ("size({a: 1, b: 2})", json!(2)),
        ("size(null)", J::Null),
        ("length([1])", json!(1)),
        ("head([1, 2])", json!(1)),
        ("head([])", J::Null),
        ("head(null)", J::Null),
        ("last([1, 2])", json!(2)),
        ("last([])", J::Null),
        ("last(null)", J::Null),
        ("coalesce(null, null, 2, 3)", json!(2)),
        ("coalesce(null)", J::Null),
        ("coalesce()", J::Null),
        ("coalesce(false, true)", json!(false)), // first non-null, not first truthy
    ]);
    for bad in ["properties(1)", "keys('a')", "size(1)", "size(true)"] {
        assert_eq!(err_code(bad), "TYPE", "{bad}");
    }
}

#[test]
fn string_functions() {
    check(&[
        ("toLower('ÀBC')", json!("àbc")),
        ("lower('X')", json!("x")),
        ("toUpper('straße')", json!("STRASSE")),
        ("upper('x')", json!("X")),
        ("trim('  a b  ')", json!("a b")),
        ("trim('\\t\\na\\n')", json!("a")),
        ("toLower(null)", J::Null),
        ("toUpper(null)", J::Null),
        ("trim(null)", J::Null),
    ]);
}

#[test]
fn to_string() {
    check(&[
        ("toString(1)", json!("1")),
        ("toString(-42)", json!("-42")),
        ("toString(1.5)", json!("1.5")),
        // Regression: `f64::to_string` printed `1.0` as "1" and 1e300 as 301
        // digits.
        ("toString(1.0)", json!("1.0")),
        ("toString(-0.5)", json!("-0.5")),
        ("toString(1e300)", json!("1e300")),
        ("toString(0.0 / 0.0)", json!("NaN")),
        ("toString(1 / 0.0)", json!("Infinity")),
        ("toString(-1 / 0.0)", json!("-Infinity")),
        ("toString(true)", json!("true")),
        ("toString('s')", json!("s")),
        ("toString(null)", J::Null),
    ]);
    assert_eq!(err_code("toString([1])"), "TYPE");
    assert_eq!(err_code("toString({a: 1})"), "TYPE");
}

#[test]
fn to_integer_and_to_float() {
    check(&[
        ("toInteger(1)", json!(1)),
        ("toInteger(1.9)", json!(1)),
        ("toInteger(-1.9)", json!(-1)),
        ("toInteger('42')", json!(42)),
        ("toInteger(' 42 ')", json!(42)),
        ("toInteger('-7')", json!(-7)),
        ("toInteger('x')", J::Null),
        ("toInteger('')", J::Null),
        ("toInteger(null)", J::Null),
        ("toInteger(true)", J::Null),
        ("toInteger(0.0 / 0.0)", J::Null),
        ("toInteger(1 / 0.0)", J::Null),
        ("toInteger(9.2e18)", json!(9_200_000_000_000_000_000i64)),
        ("toFloat(1)", json!(1.0)),
        ("toFloat(2.5)", json!(2.5)),
        ("toFloat('1.5')", json!(1.5)),
        ("toFloat(' 3 ')", json!(3.0)),
        ("toFloat('x')", J::Null),
        ("toFloat(null)", J::Null),
        ("toFloat(true)", J::Null),
    ]);
    // Regression: `as i64` silently saturated to i64::MAX.
    assert_eq!(err_code("toInteger(1e30)"), "INVALID_ARGUMENT");
    assert_eq!(err_code("toInteger(-1e30)"), "INVALID_ARGUMENT");
    assert_eq!(
        err_code("toInteger(9223372036854775808.0)"),
        "INVALID_ARGUMENT"
    );
}

#[test]
fn numeric_functions() {
    check(&[
        ("abs(-3)", json!(3)),
        ("abs(3)", json!(3)),
        ("abs(-1.5)", json!(1.5)),
        ("abs(null)", J::Null),
        ("abs($max)", json!(i64::MAX)),
        ("round(1.4)", json!(1.0)),
        ("round(1.5)", json!(2.0)),
        ("round(-1.5)", json!(-2.0)), // half away from zero
        ("round(2)", json!(2)),       // integers pass through unchanged
        ("round(null)", J::Null),
    ]);
    assert_eq!(err_code("abs($min)"), "INVALID_ARGUMENT");
}

#[test]
fn time_and_existence_functions() {
    check(&[
        ("timestamp()", json!(NOW / 1_000)),
        ("datetime()", json!(format_micros(NOW))),
        ("exists(null)", json!(false)),
        ("exists(0)", json!(true)),
        ("exists({a: 1}.b)", json!(false)),
    ]);
}

#[test]
fn function_names_are_case_insensitive_and_unknown_ones_fail() {
    check(&[("TOUPPER('a')", json!("A")), ("Size([1])", json!(1))]);
    assert_eq!(err_code("noSuchFunction(1)"), "PLAN");
}

#[test]
fn lenient_functions_return_null_for_wrong_types() {
    // Documented behaviour: these never raise type errors.
    check(&[
        ("head('abc')", J::Null),
        ("last(1)", J::Null),
        ("toLower(1)", J::Null),
        ("toUpper([1])", J::Null),
        ("trim(1)", J::Null),
        ("abs('a')", J::Null),
        ("round('a')", J::Null),
    ]);
}

// ---------------------------------------------------------------------------
// RtValue: conversion, JSON, grouping keys, ordering
// ---------------------------------------------------------------------------

fn key(v: &RtValue) -> String {
    let mut s = String::new();
    v.group_key(&mut s);
    s
}

#[test]
fn to_value_rejects_graph_entities_anywhere_in_the_value() {
    let (row, _, _) = graph_row();
    let n = row["n"].clone();
    assert!(n.to_value().is_none());
    assert!(row["r"].to_value().is_none());
    assert!(RtValue::List(vec![RtValue::Int(1), n.clone()])
        .to_value()
        .is_none());
    let mut m = BTreeMap::new();
    m.insert("k".to_string(), n);
    assert!(RtValue::Map(m).to_value().is_none());
    assert_eq!(
        RtValue::List(vec![RtValue::Int(1), RtValue::Null]).to_value(),
        Some(Value::List(vec![Value::Int(1), Value::Null]))
    );
}

#[test]
fn type_names() {
    let (row, _, _) = graph_row();
    let cases = [
        (RtValue::Null, "NULL"),
        (RtValue::Bool(true), "BOOLEAN"),
        (RtValue::Int(1), "INTEGER"),
        (RtValue::Float(1.0), "FLOAT"),
        (RtValue::Str(String::new()), "STRING"),
        (RtValue::List(vec![]), "LIST"),
        (RtValue::Map(BTreeMap::new()), "MAP"),
        (row["n"].clone(), "NODE"),
        (row["r"].clone(), "RELATIONSHIP"),
    ];
    for (v, name) in cases {
        assert_eq!(v.type_name(), name);
    }
}

#[test]
fn node_and_relationship_json_shape() {
    let (_, v, e) = graph_row();
    let n = jg("n");
    assert_eq!(n["id"], json!(v.id.as_string()));
    assert_eq!(n["labels"], json!(["Entity", "Service"]));
    assert_eq!(n["properties"], json!({"name": "checkout-api", "tier": 1}));
    assert_eq!(n["visibility"], json!("company"));
    assert_eq!(n["owner"], json!("alice"));
    assert_eq!(n["confidence"], json!(0.75));
    assert_eq!(n["valid_to"], J::Null);
    let r = jg("r");
    assert_eq!(r["id"], json!(e.id.as_string()));
    assert_eq!(r["type"], json!("DEPENDS_ON"));
    assert_eq!(r["src"], json!(v.id.as_string()));
    assert_eq!(r["valid_to"], json!(format_micros(3_000_000)));
}

#[test]
fn grouping_keys_match_equality_for_numbers() {
    let same = [
        (RtValue::Int(1), RtValue::Float(1.0)),
        (RtValue::Float(0.0), RtValue::Float(-0.0)),
        (RtValue::Int(0), RtValue::Float(-0.0)),
        (RtValue::Float(f64::NAN), RtValue::Float(-f64::NAN)),
        // Regression: integral floats at or above 9e15 did not share the key
        // of the equal integer.
        (RtValue::Int(1 << 53), RtValue::Float((1u64 << 53) as f64)),
        (
            RtValue::Int(i64::MIN),
            RtValue::Float(-9_223_372_036_854_775_808.0),
        ),
        (
            RtValue::List(vec![RtValue::Int(1)]),
            RtValue::List(vec![RtValue::Float(1.0)]),
        ),
    ];
    for (a, b) in same {
        assert_eq!(key(&a), key(&b), "{a:?} vs {b:?}");
    }
    let different = [
        (
            RtValue::Int((1 << 53) + 1),
            RtValue::Float((1u64 << 53) as f64),
        ),
        (RtValue::Int(1), RtValue::Float(1.5)),
        (RtValue::Int(1), RtValue::Str("1".into())),
        (RtValue::Bool(true), RtValue::Int(1)),
        (RtValue::Null, RtValue::Str("N".into())),
        (
            RtValue::Float(f64::INFINITY),
            RtValue::Float(f64::NEG_INFINITY),
        ),
        (RtValue::Float(9.3e18), RtValue::Int(i64::MAX)),
        // Length prefixes keep separators inside strings from colliding.
        (
            RtValue::List(vec![RtValue::Str("a,".into()), RtValue::Str("b".into())]),
            RtValue::List(vec![RtValue::Str("a".into()), RtValue::Str(",b".into())]),
        ),
        (
            RtValue::Str("a".into()),
            RtValue::List(vec![RtValue::Str("a".into())]),
        ),
    ];
    for (a, b) in different {
        assert_ne!(key(&a), key(&b), "{a:?} vs {b:?}");
    }
}

#[test]
fn order_cmp_type_ranks_and_nulls_last() {
    let (row, _, _) = graph_row();
    let mut m = BTreeMap::new();
    m.insert("a".to_string(), RtValue::Int(1));
    // Cypher orderability: MAP < NODE < RELATIONSHIP < LIST < STRING <
    // BOOLEAN < NUMBER < NULL.
    let ranked = [
        RtValue::Map(m),
        row["n"].clone(),
        row["r"].clone(),
        RtValue::List(vec![]),
        RtValue::Str("z".into()),
        RtValue::Bool(false),
        RtValue::Int(-5),
        RtValue::Null,
    ];
    for w in ranked.windows(2) {
        assert_eq!(
            order_cmp(&w[0], &w[1]),
            Ordering::Less,
            "{:?} < {:?}",
            w[0],
            w[1]
        );
        assert_eq!(order_cmp(&w[1], &w[0]), Ordering::Greater);
    }
}

#[test]
fn order_cmp_numbers_are_exact_and_nan_sorts_above_all_numbers() {
    let mut v = [
        RtValue::Float(f64::NAN),
        RtValue::Float(f64::INFINITY),
        RtValue::Int(i64::MAX),
        RtValue::Float(1.5),
        RtValue::Int(1),
        RtValue::Float(f64::NEG_INFINITY),
        RtValue::Int((1 << 53) + 1),
        RtValue::Float((1u64 << 53) as f64),
    ];
    v.sort_by(order_cmp);
    let rendered: Vec<String> = v.iter().map(|x| format!("{x:?}")).collect();
    assert_eq!(
        rendered,
        [
            "Float(-inf)",
            "Int(1)",
            "Float(1.5)",
            "Float(9007199254740992.0)",
            "Int(9007199254740993)",
            "Int(9223372036854775807)",
            "Float(inf)",
            "Float(NaN)",
        ]
    );
    assert_eq!(
        order_cmp(&RtValue::Int(1), &RtValue::Float(1.0)),
        Ordering::Equal
    );
}

#[test]
fn order_cmp_lists_are_lexicographic() {
    let l = |xs: &[i64]| RtValue::List(xs.iter().map(|x| RtValue::Int(*x)).collect());
    assert_eq!(order_cmp(&l(&[1, 2]), &l(&[1, 3])), Ordering::Less);
    assert_eq!(order_cmp(&l(&[1]), &l(&[1, 0])), Ordering::Less);
    assert_eq!(order_cmp(&l(&[2]), &l(&[1, 9])), Ordering::Greater);
    assert_eq!(order_cmp(&l(&[]), &l(&[])), Ordering::Equal);
}

// ---------------------------------------------------------------------------
// Property tests
// ---------------------------------------------------------------------------

fn scalar() -> impl Strategy<Value = RtValue> {
    prop_oneof![
        Just(RtValue::Null),
        any::<bool>().prop_map(RtValue::Bool),
        any::<i64>().prop_map(RtValue::Int),
        (-5i64..5).prop_map(RtValue::Int),
        any::<f64>().prop_map(RtValue::Float),
        (-5i64..5).prop_map(|i| RtValue::Float(i as f64)),
        "[a-c,:]{0,3}".prop_map(RtValue::Str),
    ]
}

fn value() -> impl Strategy<Value = RtValue> {
    scalar().prop_recursive(3, 24, 4, |inner| {
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..4).prop_map(RtValue::List),
            prop::collection::btree_map("[a-c]", inner, 0..3).prop_map(RtValue::Map),
        ]
    })
}

fn contains_nan(v: &RtValue) -> bool {
    match v {
        RtValue::Float(f) => f.is_nan(),
        RtValue::List(l) => l.iter().any(contains_nan),
        RtValue::Map(m) => m.values().any(contains_nan),
        _ => false,
    }
}

/// Exact reference for `i` vs `f` using 128-bit integers.
fn reference_cmp(i: i64, f: f64) -> Option<Ordering> {
    if f.is_nan() {
        return None;
    }
    if f.abs() >= 1e38 {
        return Some(if f > 0.0 {
            Ordering::Less
        } else {
            Ordering::Greater
        });
    }
    let t = f.trunc();
    let ti = t as i128; // exact for |t| < 2^127
    Some((i as i128).cmp(&ti).then(if f > t {
        Ordering::Less
    } else if f < t {
        Ordering::Greater
    } else {
        Ordering::Equal
    }))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1_000))]

    #[test]
    fn cmp_int_float_matches_exact_reference(i in any::<i64>(), f in any::<f64>()) {
        prop_assert_eq!(cmp_int_float(i, f), reference_cmp(i, f));
    }

    #[test]
    fn cmp_int_float_near_the_i64_boundaries(
        i in prop_oneof![Just(i64::MIN), Just(i64::MAX), Just(0i64), any::<i64>()],
        delta in -4096i64..4096,
    ) {
        let f = (i as f64) + delta as f64;
        prop_assert_eq!(cmp_int_float(i, f), reference_cmp(i, f));
    }

    #[test]
    fn order_cmp_is_a_total_order(a in value(), b in value(), c in value()) {
        prop_assert_eq!(order_cmp(&a, &b), order_cmp(&b, &a).reverse());
        prop_assert_eq!(order_cmp(&a, &a), Ordering::Equal);
        if order_cmp(&a, &b) != Ordering::Greater && order_cmp(&b, &c) != Ordering::Greater {
            prop_assert_ne!(order_cmp(&a, &c), Ordering::Greater);
        }
    }

    #[test]
    fn equal_values_share_a_grouping_key(a in value(), b in value()) {
        if cypher_eq(&a, &b) == Some(true) {
            prop_assert_eq!(key(&a), key(&b));
        }
        if key(&a) == key(&b) && !contains_nan(&a) {
            prop_assert_ne!(cypher_eq(&a, &b), Some(false));
        }
        prop_assert_eq!(key(&a), key(&a.clone()));
    }

    #[test]
    fn equality_is_symmetric_and_reflexive_without_nulls_or_nan(a in value(), b in value()) {
        prop_assert_eq!(cypher_eq(&a, &b), cypher_eq(&b, &a));
        let eq_self = cypher_eq(&a, &a);
        if !contains_nan(&a) && eq_self.is_some() {
            prop_assert_eq!(eq_self, Some(true));
        }
    }

    #[test]
    fn numeric_comparison_agrees_with_ordering(a in scalar(), b in scalar()) {
        if let Some(o) = num_cmp(&a, &b) {
            prop_assert_eq!(order_cmp(&a, &b), o);
            prop_assert_eq!(cypher_cmp(&a, &b), Some(o));
            prop_assert_eq!(cypher_eq(&a, &b), Some(o == Ordering::Equal));
        }
    }

    #[test]
    fn values_round_trip_through_storage(v in value()) {
        prop_assume!(!contains_nan(&v));
        let stored = v.to_value().unwrap();
        let back = RtValue::from_value(&stored);
        prop_assert_eq!(back.to_value().unwrap(), stored);
        prop_assert_eq!(key(&back), key(&v));
    }

    #[test]
    fn int_arithmetic_matches_checked_i64(a in any::<i64>(), b in any::<i64>()) {
        let p = params(json!({"a": a, "b": b}));
        let row = Row::new();
        let run = |src: &str| try_eval_with(src, &row, &p).map(|v| v.to_json());
        for (op, want) in [
            ("+", a.checked_add(b)),
            ("-", a.checked_sub(b)),
            ("*", a.checked_mul(b)),
            ("/", a.checked_div(b)),
            ("%", a.checked_rem(b)),
        ] {
            let got = run(&format!("$a {op} $b"));
            match want {
                Some(w) => prop_assert_eq!(got.unwrap(), json!(w)),
                None => prop_assert_eq!(got.unwrap_err().code(), "INVALID_ARGUMENT"),
            }
        }
    }

    #[test]
    fn evaluation_never_panics_on_soup(
        toks in prop::collection::vec(prop::sample::select(&[
            "1", "-1", "0", "1.5", "0.0", "'a'", "''", "null", "true", "false", "$min", "$max",
            "$nan", "$inf", "[1, null]", "{a: 1}", "[]", "+", "-", "*", "/", "%", "^", "=", "<>",
            "<", ">=", "AND", "OR", "XOR", "NOT", "IN", "IS NULL", "CONTAINS", "STARTS WITH",
            "(", ")", "[0]", ".a", "toInteger(", "toString(", "size(", "abs(", "round(",
            "coalesce(", "head(", "keys(", "CASE WHEN", "THEN", "ELSE", "END", ",",
        ][..]), 1..14)
    ) {
        let src = toks.join(" ");
        if let Ok(Statement::Query(q)) = bamboo_cypher::parse(&format!("RETURN {src}")) {
            // `RETURN *` has no items.
            if let Some(Clause::Return(p)) = q.clauses.last() {
                let Some(item) = p.items.first() else { return Ok(()) };
                let mut prm = params(json!({"min": i64::MIN, "max": i64::MAX}));
                prm.insert("nan".into(), Value::Float(f64::NAN));
                prm.insert("inf".into(), Value::Float(f64::INFINITY));
                let _ = eval(&item.expr, &Row::new(), &prm, NOW);
            }
        }
    }
}

/// The deepest expression the parser accepts must evaluate without
/// exhausting a tokio worker's stack (see `bamboo-cypher/tests/robustness.rs`).
#[test]
fn deepest_accepted_expressions_evaluate_on_a_worker_stack() {
    use bamboo_cypher::parser::MAX_DEPTH;
    let n = MAX_DEPTH - 1;
    let half = MAX_DEPTH / 2 - 1;
    let exprs = vec![
        (format!("1{}", "+1".repeat(n)), json!(MAX_DEPTH as i64)),
        (
            format!("{}true", "NOT ".repeat(n)),
            json!(n.is_multiple_of(2)),
        ),
        (format!("{}1{}", "(".repeat(n), ")".repeat(n)), json!(1)),
        (format!("{}1{}", "abs(".repeat(n), ")".repeat(n)), json!(1)),
        (
            format!("{}1{}", "(1+".repeat(half), ")".repeat(half)),
            json!(half as i64 + 1),
        ),
        (format!("true{}", " AND true".repeat(n)), json!(true)),
    ];
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            for (src, want) in exprs {
                assert_eq!(j(&src), want, "{}…", &src[..30]);
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

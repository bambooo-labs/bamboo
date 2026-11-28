// SPDX-License-Identifier: Elastic-2.0
//! Robustness of the lexer, parser and planner against hostile input.
//!
//! Queries come from untrusted callers (and, for agent memory, from
//! prompt-injected text), so the front end must never panic, never overflow
//! the stack, and always answer with a structured error.

use bamboo_core::{BambooError, ScopeSet};
use bamboo_cypher::ast::{Expr, Statement};
use bamboo_cypher::lexer::{lex, Tok, MAX_QUERY_BYTES};
use bamboo_cypher::parser::MAX_DEPTH;
use bamboo_cypher::{parse, plan, PlanContext};
use proptest::prelude::*;

/// Tokio's default worker stack. Every gateway request is parsed, planned and
/// executed on such a thread, so this is the budget that matters.
const WORKER_STACK: usize = 2 << 20;

/// Run `f` on a thread with a tokio-worker-sized stack. A stack overflow
/// aborts the whole test binary, so a passing run proves the absence of one.
fn on_worker_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new()
        .stack_size(WORKER_STACK)
        .spawn(f)
        .unwrap()
        .join()
        .unwrap()
}

fn ctx() -> PlanContext {
    PlanContext::new(ScopeSet::new("alice"))
}

fn assert_too_deep(q: &str) {
    match parse(q) {
        Err(BambooError::Syntax { message, .. }) => {
            assert!(message.contains("nested too deeply"), "{message}")
        }
        other => panic!("expected a depth error, got {:?}", other.map(|_| ())),
    }
}

/// Depth of the expression tree (iterative, so it is safe on any input).
fn expr_depth(root: &Expr) -> usize {
    let mut max = 0;
    let mut stack = vec![(root, 1usize)];
    while let Some((e, d)) = stack.pop() {
        max = max.max(d);
        let mut kids: Vec<&Expr> = Vec::new();
        match e {
            Expr::Prop(b, _) => kids.push(b),
            Expr::Index(b, i) => kids.extend([&**b, &**i]),
            Expr::Unary(_, x) | Expr::IsNull(x, _) => kids.push(x),
            Expr::Binary(_, a, b) => kids.extend([&**a, &**b]),
            Expr::List(items) => kids.extend(items.iter()),
            Expr::Map(entries) => kids.extend(entries.iter().map(|(_, v)| v)),
            Expr::Func { args, .. } => kids.extend(args.iter()),
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                kids.extend(operand.iter().map(|b| &**b));
                for (w, t) in whens {
                    kids.extend([w, t]);
                }
                kids.extend(else_.iter().map(|b| &**b));
            }
            _ => {}
        }
        stack.extend(kids.into_iter().map(|k| (k, d + 1)));
    }
    max
}

fn first_return_expr(q: &str) -> Expr {
    match parse(q).unwrap() {
        Statement::Query(q) => match q.clauses.last().unwrap() {
            bamboo_cypher::ast::Clause::Return(p) => p.items[0].expr.clone(),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Stack-exhaustion regressions
// ---------------------------------------------------------------------------

/// Every shape of degenerate expression that used to abort the process with
/// `fatal runtime error: stack overflow` (unary chains during parsing; flat
/// operator / postfix chains when the resulting tree was dropped or planned).
#[test]
fn degenerate_chains_are_rejected_instead_of_overflowing_the_stack() {
    // Far beyond every crash threshold measured before the fix (3,000 unary
    // minus signs, ~30,000 flat links on a 2 MiB stack), and every query
    // still fits under `MAX_QUERY_BYTES` so it reaches the parser.
    let n = 60_000;
    let shapes: Vec<(&str, String)> = vec![
        ("unary minus", format!("RETURN {}x", "-".repeat(n))),
        ("unary minus literal", format!("RETURN {}1", "- ".repeat(n))),
        ("unary plus", format!("RETURN {}1", "+ ".repeat(n))),
        ("NOT", format!("RETURN {}true", "NOT ".repeat(n))),
        ("addition", format!("RETURN 1{}", "+1".repeat(n))),
        ("subtraction", format!("RETURN 1{}", "-1".repeat(n))),
        ("multiplication", format!("RETURN 1{}", "*1".repeat(n))),
        ("power", format!("RETURN 1{}", "^1".repeat(n))),
        ("comparison", format!("RETURN 1{}", " = 1".repeat(n))),
        ("IS NULL", format!("RETURN 1{}", " IS NULL".repeat(n))),
        ("IN", format!("RETURN 1{}", " IN [1]".repeat(n))),
        (
            "CONTAINS",
            format!("RETURN 'a'{}", " CONTAINS 'a'".repeat(n)),
        ),
        ("property", format!("MATCH (n) RETURN n{}", ".a".repeat(n))),
        ("index", format!("RETURN [1]{}", "[0]".repeat(n))),
        (
            "parentheses",
            format!("RETURN {}1{}", "(".repeat(n), ")".repeat(n)),
        ),
        (
            "list",
            format!("RETURN {}1{}", "[".repeat(n), "]".repeat(n)),
        ),
        (
            "map",
            format!("RETURN {}1{}", "{a: ".repeat(n), "}".repeat(n)),
        ),
        (
            "function",
            format!("RETURN {}1{}", "abs(".repeat(n), ")".repeat(n)),
        ),
    ];
    for (name, q) in shapes {
        assert!(q.len() <= MAX_QUERY_BYTES, "{name} exceeds the size cap");
        on_worker_stack(move || assert_too_deep(&q));
        eprintln!("ok: {name}");
    }
}

/// The limit is exact: `MAX_DEPTH` levels parse, one more does not.
#[test]
fn depth_limit_is_exact_for_each_construct() {
    // `RETURN <expr>` itself uses one level.
    let ok = MAX_DEPTH - 1;
    let cases: Vec<(String, String)> = vec![
        (
            format!("RETURN 1{}", "+1".repeat(ok)),
            format!("RETURN 1{}", "+1".repeat(ok + 1)),
        ),
        // A boolean chain adds ⌈log2 n⌉ levels: 2 operands add 1, 3 add 2.
        (
            format!(
                "RETURN {}true AND true{}",
                "(".repeat(ok - 1),
                ")".repeat(ok - 1)
            ),
            format!(
                "RETURN {}true AND true AND true{}",
                "(".repeat(ok - 1),
                ")".repeat(ok - 1)
            ),
        ),
        (
            format!("RETURN {}true", "NOT ".repeat(ok)),
            format!("RETURN {}true", "NOT ".repeat(ok + 1)),
        ),
        (
            format!("RETURN {}1{}", "(".repeat(ok), ")".repeat(ok)),
            format!("RETURN {}1{}", "(".repeat(ok + 1), ")".repeat(ok + 1)),
        ),
        (
            format!("MATCH (n) RETURN n{}", ".a".repeat(ok)),
            format!("MATCH (n) RETURN n{}", ".a".repeat(ok + 1)),
        ),
    ];
    for (good, bad) in cases {
        assert!(parse(&good).is_ok(), "{}…", &good[..40.min(good.len())]);
        assert_too_deep(&bad);
    }
}

/// `AND`, `OR` and `XOR` chains are balanced trees: tens of thousands of
/// operands parse at logarithmic depth, and everything downstream (planning,
/// cloning, formatting, dropping) stays safe on a worker stack.
#[test]
fn boolean_chains_are_balanced_and_safe_at_any_length() {
    let n = 60_000;
    let queries = vec![
        format!("RETURN true{}", " AND true".repeat(n)),
        format!("RETURN true{}", " OR true".repeat(n)),
        format!("RETURN true{}", " XOR true".repeat(n)),
        format!(
            "MATCH (n) WHERE n.a = 1{} RETURN n",
            " AND n.a = 1".repeat(n)
        ),
        format!(
            "MATCH (n) WHERE n.a = $p{} RETURN n",
            " OR n.a = $p".repeat(n)
        ),
    ];
    for q in queries {
        assert!(q.len() <= MAX_QUERY_BYTES);
        on_worker_stack(move || {
            let stmt = parse(&q).unwrap_or_else(|e| panic!("{e}: {}", &q[..40]));
            let copy = stmt.clone();
            assert_eq!(copy, stmt);
            let _ = format!("{stmt:?}");
            let _ = plan(&stmt, &ctx());
        });
    }
    // 1,024 operands: 10 levels of AND above the leaves.
    let q = format!("RETURN true{}", " AND true".repeat(1023));
    assert_eq!(expr_depth(&first_return_expr(&q)), 11);
    // 1,025 operands need one more level.
    let q = format!("RETURN true{}", " AND true".repeat(1024));
    assert_eq!(expr_depth(&first_return_expr(&q)), 12);
}

/// Operands keep their order in a balanced chain.
#[test]
fn boolean_chains_keep_operand_order() {
    use bamboo_cypher::ast::BinOp;
    fn leaves(e: &Expr, out: &mut Vec<String>) {
        match e {
            Expr::Binary(BinOp::Or, a, b) => {
                leaves(a, out);
                leaves(b, out);
            }
            Expr::Param(p) => out.push(p.clone()),
            other => panic!("unexpected {other:?}"),
        }
    }
    let names: Vec<String> = (0..37).map(|i| format!("p{i}")).collect();
    let q = format!(
        "RETURN {}",
        names
            .iter()
            .map(|n| format!("${n}"))
            .collect::<Vec<_>>()
            .join(" OR ")
    );
    let mut got = Vec::new();
    leaves(&first_return_expr(&q), &mut got);
    assert_eq!(got, names);
}

/// Realistic queries are nowhere near the limit: a 200-condition filter and
/// a 10,000-element `IN` list (lists are flat, not chains) both parse.
#[test]
fn realistic_wide_queries_still_parse() {
    let conds: Vec<String> = (0..200).map(|i| format!("n.p{i} = $v{i}")).collect();
    let q = format!("MATCH (n) WHERE {} RETURN n", conds.join(" AND "));
    assert!(parse(&q).is_ok());
    let items: Vec<String> = (0..10_000).map(|i| i.to_string()).collect();
    let q = format!("MATCH (n) WHERE n.x IN [{}] RETURN n", items.join(","));
    assert!(parse(&q).is_ok());
    let args: Vec<String> = (0..1_000).map(|i| format!("$p{i}")).collect();
    assert!(parse(&format!("RETURN coalesce({})", args.join(", "))).is_ok());
}

/// The deepest trees the parser accepts must be safe for everything that
/// recurses over them afterwards (planning, cloning, formatting, dropping).
#[test]
fn deepest_accepted_trees_are_safe_downstream() {
    let ok = MAX_DEPTH - 1;
    let half = MAX_DEPTH / 2 - 1;
    let queries = vec![
        format!("RETURN 1{}", "+1".repeat(ok)),
        format!("RETURN {}true", "NOT ".repeat(ok)),
        format!("RETURN {}1{}", "(".repeat(ok), ")".repeat(ok)),
        format!("RETURN {}1{}", "[".repeat(ok), "]".repeat(ok)),
        format!("RETURN {}1{}", "abs(".repeat(ok), ")".repeat(ok)),
        // Mixed: each level is both a paren and a chain link.
        format!("RETURN {}1{}", "(1+".repeat(half), ")".repeat(half)),
        format!(
            "MATCH (n) WHERE n.a = 1{} RETURN n",
            " OR n.a = 1".repeat(ok - 1)
        ),
    ];
    on_worker_stack(move || {
        for q in queries {
            let stmt = parse(&q).unwrap_or_else(|e| panic!("{e}: {}", &q[..40]));
            let copy = stmt.clone();
            assert_eq!(copy, stmt);
            let _ = format!("{stmt:?}");
            let _ = plan(&stmt, &ctx());
            drop(copy);
            drop(stmt);
        }
    });
}

#[test]
fn accepted_trees_never_exceed_the_depth_limit() {
    for q in [
        format!("RETURN 1{}", "+1".repeat(MAX_DEPTH - 1)),
        format!("RETURN {}1{}", "(1+".repeat(60), ")".repeat(60)),
        // Each `[i]` uses one level for the link and one for `i` itself.
        format!("RETURN [1]{}", "[0]".repeat(MAX_DEPTH - 2)),
    ] {
        assert!(expr_depth(&first_return_expr(&q)) <= MAX_DEPTH + 1);
    }
}

// ---------------------------------------------------------------------------
// Lexer edge cases
// ---------------------------------------------------------------------------

fn toks(s: &str) -> Vec<Tok> {
    lex(s).unwrap().into_iter().map(|t| t.tok).collect()
}

#[test]
fn oversized_queries_are_a_resource_limit_not_a_syntax_error() {
    let q = format!("RETURN '{}'", "a".repeat(MAX_QUERY_BYTES));
    assert!(matches!(lex(&q), Err(BambooError::ResourceLimit(_))));
    assert!(matches!(parse(&q), Err(BambooError::ResourceLimit(_))));
    // Exactly at the cap is fine.
    let q = format!("RETURN '{}'", "a".repeat(MAX_QUERY_BYTES - 9));
    assert_eq!(q.len(), MAX_QUERY_BYTES);
    assert!(lex(&q).is_ok());
}

#[test]
fn unterminated_constructs_are_syntax_errors() {
    for bad in [
        "RETURN 'abc",
        "RETURN \"abc",
        "RETURN `abc",
        "RETURN 1 /* never closed",
        "RETURN 'a\\",
        "RETURN ``",
    ] {
        assert!(matches!(lex(bad), Err(BambooError::Syntax { .. })), "{bad}");
    }
}

#[test]
fn unicode_escapes_need_exactly_four_hex_digits() {
    assert_eq!(toks("'\\u0041'"), vec![Tok::Str("A".into()), Tok::Eof]);
    assert_eq!(toks("'\\u00E9x'"), vec![Tok::Str("éx".into()), Tok::Eof]);
    for bad in [
        "'\\u+041'", // sign accepted by from_str_radix
        "'\\u-041'",
        "'\\u12'", // too short
        "'\\u12",
        "'\\uZZZZ'",
        "'\\uD800'", // lone surrogate
        "'\\q'",     // unknown escape
    ] {
        assert!(matches!(lex(bad), Err(BambooError::Syntax { .. })), "{bad}");
    }
}

#[test]
fn simple_escapes_round_trip() {
    assert_eq!(
        toks(r#"'\n\t\r\0\\\'\"'"#),
        vec![Tok::Str("\n\t\r\0\\'\"".into()), Tok::Eof]
    );
    assert_eq!(toks("\"it's\""), vec![Tok::Str("it's".into()), Tok::Eof]);
    assert_eq!(toks("`a``b`"), vec![Tok::Quoted("a`b".into()), Tok::Eof]);
}

#[test]
fn numeric_literal_bounds() {
    assert_eq!(
        toks("9223372036854775807"),
        vec![Tok::Int(i64::MAX), Tok::Eof]
    );
    assert!(lex("9223372036854775808").is_err());
    assert_eq!(
        toks("1.5e3 2E-2 3e+1"),
        vec![
            Tok::Float(1500.0),
            Tok::Float(0.02),
            Tok::Float(30.0),
            Tok::Eof
        ]
    );
    // Overflowing floats used to lex to `inf`.
    for bad in ["1e999", "1.0e400", "1e5e5"] {
        assert!(matches!(lex(bad), Err(BambooError::Syntax { .. })), "{bad}");
    }
    assert_eq!(toks("1e-400"), vec![Tok::Float(0.0), Tok::Eof]);
    // `1.` is an int followed by a dot (`1..3` ranges depend on this).
    assert_eq!(
        toks("1..3"),
        vec![Tok::Int(1), Tok::DotDot, Tok::Int(3), Tok::Eof]
    );
    // Negative literals fold in the parser.
    assert_eq!(
        first_return_expr("RETURN -9223372036854775807"),
        Expr::Lit(bamboo_cypher::ast::Literal::Int(-i64::MAX))
    );
}

#[test]
fn positions_track_lines_inside_strings_and_comments() {
    let e = lex("RETURN 'a\nb' /* x\ny */ #").unwrap_err();
    assert!(
        matches!(
            e,
            BambooError::Syntax {
                line: 3,
                column: 6,
                ..
            }
        ),
        "{e:?}"
    );
    let t = lex("MATCH\n  (n)").unwrap();
    assert_eq!((t[1].line, t[1].col, t[1].offset), (2, 3, 8));
}

#[test]
fn unicode_identifiers_and_whitespace() {
    assert_eq!(
        toks("RETURN\u{00a0}café\t$naïve"),
        vec![
            Tok::Ident("RETURN".into()),
            Tok::Ident("café".into()),
            Tok::Param("naïve".into()),
            Tok::Eof
        ]
    );
}

// ---------------------------------------------------------------------------
// Fuzzing
// ---------------------------------------------------------------------------

/// Cypher-flavoured vocabulary so random sequences reach deep into the parser
/// instead of failing on the first token.
const VOCAB: &[&str] = &[
    "MATCH",
    "OPTIONAL",
    "WHERE",
    "RETURN",
    "WITH",
    "UNWIND",
    "AS",
    "CREATE",
    "MERGE",
    "ON",
    "SET",
    "REMOVE",
    "DELETE",
    "DETACH",
    "CALL",
    "YIELD",
    "ORDER",
    "BY",
    "DESC",
    "SKIP",
    "LIMIT",
    "DISTINCT",
    "AND",
    "OR",
    "XOR",
    "NOT",
    "IS",
    "NULL",
    "IN",
    "STARTS",
    "ENDS",
    "CONTAINS",
    "CASE",
    "WHEN",
    "THEN",
    "ELSE",
    "END",
    "SHOW",
    "INDEXES",
    "DROP",
    "INDEX",
    "FOR",
    "true",
    "false",
    "count",
    "collect",
    "memory.recall",
    "n",
    "m",
    "r",
    "x",
    ":Fact",
    ":Entity",
    "id",
    "$p",
    "$q",
    "1",
    "-1",
    "2.5",
    "'s'",
    "\"t\"",
    "`q`",
    "(",
    ")",
    "[",
    "]",
    "{",
    "}",
    ",",
    ".",
    "..",
    ":",
    ";",
    "|",
    "*",
    "+",
    "+=",
    "-",
    "/",
    "%",
    "^",
    "=",
    "<>",
    "<",
    ">",
    "<=",
    ">=",
    "->",
    "<-",
    "-[",
    "]->",
    "*1..3",
    "//c\n",
    "/*c*/",
];

fn soup() -> impl Strategy<Value = String> {
    prop::collection::vec(prop::sample::select(VOCAB), 0..40).prop_map(|v| v.join(" "))
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2_000))]

    #[test]
    fn lexer_never_panics_on_arbitrary_text(s in "\\PC{0,200}") {
        let _ = lex(&s);
    }

    #[test]
    fn lexer_positions_are_consistent(s in "[ -~\n\t]{0,200}") {
        if let Ok(toks) = lex(&s) {
            let mut last = 0;
            for t in &toks[..toks.len() - 1] {
                prop_assert!(t.offset >= last);
                prop_assert!(s.is_char_boundary(t.offset));
                prop_assert!(t.line >= 1 && t.col >= 1);
                last = t.offset;
            }
            prop_assert_eq!(&toks.last().unwrap().tok, &Tok::Eof);
        }
    }

    #[test]
    fn parser_never_panics_on_arbitrary_text(s in "\\PC{0,200}") {
        let _ = parse(&s);
    }

    #[test]
    fn parser_and_planner_never_panic_on_token_soup(s in soup()) {
        let first = parse(&s);
        // Deterministic: same input, same outcome.
        prop_assert_eq!(&parse(&s), &first);
        match first {
            Ok(stmt) => {
                let _ = plan(&stmt, &ctx());
                let mut strict = ctx();
                strict.require_params = true;
                let _ = plan(&stmt, &strict);
            }
            Err(e) => prop_assert!(
                matches!(e, BambooError::Syntax { .. } | BambooError::ResourceLimit(_)),
                "unexpected error class {:?}", e
            ),
        }
    }

    #[test]
    fn parse_errors_are_always_syntax_errors(s in "[ -~]{0,120}") {
        if let Err(e) = parse(&s) {
            prop_assert!(matches!(e, BambooError::Syntax { .. }), "{:?}", e);
        }
    }
}

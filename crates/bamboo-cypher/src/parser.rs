// SPDX-License-Identifier: Elastic-2.0
//! Hand-written recursive-descent openCypher parser (Phase 1 subset).
//!
//! Clauses: `MATCH`, `OPTIONAL MATCH`, `WHERE`, `WITH`, `RETURN`, `ORDER BY`,
//! `SKIP`, `LIMIT`, `UNWIND`, `CREATE`, `MERGE` (`ON CREATE SET` /
//! `ON MATCH SET`), `SET`, `REMOVE`, `DELETE`, `DETACH DELETE`,
//! `CALL ... YIELD`. Admin: `SHOW DATABASES|INDEXES|PROCEDURES`,
//! `CREATE [FULLTEXT|VECTOR] INDEX`, `DROP INDEX`.

use crate::ast::*;
use crate::lexer::{lex, Tok, Token};
use bamboo_core::error::{BambooError, Result};

/// Maximum depth of an expression tree (guards against stack exhaustion).
///
/// Every level that becomes a level of the AST counts: parentheses and nested
/// sub-expressions, `NOT`/unary-minus chains, each link of a left-associative
/// operator chain (`a + b + c`, `a = b = c`), and each `.prop` / `[i]`
/// postfix. Without counting chains, a flat query such as `RETURN 1+1+…+1`
/// parses iteratively but produces a degenerate tree whose recursive
/// planning, evaluation and `Drop` overflow the stack and abort the process.
///
/// `AND`, `OR` and `XOR` chains are associative, so they are built as
/// balanced trees instead: `n` operands add only `⌈log2 n⌉` levels, and long
/// filters such as `x = $p0 OR … OR x = $p300` stay well within the limit.
pub const MAX_DEPTH: usize = 256;

/// Parse one statement (an optional trailing `;` is allowed).
pub fn parse(src: &str) -> Result<Statement> {
    let toks = lex(src)?;
    let mut p = Parser {
        toks,
        pos: 0,
        src,
        depth: 0,
        peak: 0,
    };
    let stmt = p.statement()?;
    if p.peek() == &Tok::Semicolon {
        p.bump();
    }
    if p.peek() != &Tok::Eof {
        return Err(p.err("unexpected input after end of statement"));
    }
    Ok(stmt)
}

struct Parser<'a> {
    toks: Vec<Token>,
    pos: usize,
    src: &'a str,
    depth: usize,
    /// Deepest AST level reached so far (see [`Parser::bool_chain`]).
    peak: usize,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> &Tok {
        self.peek_at(0)
    }

    fn peek_at(&self, n: usize) -> &Tok {
        let i = (self.pos + n).min(self.toks.len() - 1);
        &self.toks[i].tok
    }

    fn cur(&self) -> &Token {
        &self.toks[self.pos.min(self.toks.len() - 1)]
    }

    fn bump(&mut self) -> Tok {
        let t = self.peek().clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn err(&self, msg: impl Into<String>) -> BambooError {
        let t = self.cur();
        let near = match &t.tok {
            Tok::Eof => "end of input".to_string(),
            other => format!("{other:?}"),
        };
        BambooError::Syntax {
            line: t.line,
            column: t.col,
            message: format!("{} (near {near})", msg.into()),
        }
    }

    fn expect(&mut self, t: Tok) -> Result<()> {
        if *self.peek() == t {
            self.bump();
            Ok(())
        } else {
            Err(self.err(format!("expected {t:?}")))
        }
    }

    fn is_kw_at(&self, n: usize, kw: &str) -> bool {
        matches!(self.peek_at(n), Tok::Ident(s) if s.eq_ignore_ascii_case(kw))
    }

    fn is_kw(&self, kw: &str) -> bool {
        self.is_kw_at(0, kw)
    }

    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.bump();
            true
        } else {
            false
        }
    }

    fn expect_kw(&mut self, kw: &str) -> Result<()> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(self.err(format!("expected {kw}")))
        }
    }

    fn ident(&mut self) -> Result<String> {
        match self.bump() {
            Tok::Ident(s) | Tok::Quoted(s) => Ok(s),
            _ => {
                self.pos = self.pos.saturating_sub(1);
                Err(self.err("expected identifier"))
            }
        }
    }

    fn text_from(&self, start: usize) -> String {
        let s = self.toks[start].offset;
        let e = self.cur().offset;
        self.src.get(s..e).unwrap_or("").trim().to_string()
    }

    // ----- statements -----------------------------------------------------

    fn statement(&mut self) -> Result<Statement> {
        if self.is_kw("SHOW") {
            return self.show().map(Statement::Admin);
        }
        if self.is_kw("CREATE")
            && (self.is_kw_at(1, "INDEX")
                || self.is_kw_at(1, "FULLTEXT")
                || self.is_kw_at(1, "VECTOR"))
        {
            return self.create_index().map(Statement::Admin);
        }
        if self.is_kw("DROP") {
            self.bump();
            self.expect_kw("INDEX")?;
            let name = self.ident()?;
            let if_exists = if self.eat_kw("IF") {
                self.expect_kw("EXISTS")?;
                true
            } else {
                false
            };
            return Ok(Statement::Admin(AdminCommand::DropIndex {
                name,
                if_exists,
            }));
        }
        self.query().map(Statement::Query)
    }

    fn show(&mut self) -> Result<AdminCommand> {
        self.expect_kw("SHOW")?;
        let what = self.ident()?.to_ascii_uppercase();
        match what.as_str() {
            "DATABASES" | "DATABASE" => Ok(AdminCommand::ShowDatabases),
            "INDEXES" | "INDEX" => Ok(AdminCommand::ShowIndexes),
            "PROCEDURES" => Ok(AdminCommand::ShowProcedures),
            other => Err(self.err(format!("unsupported SHOW {other}"))),
        }
    }

    fn if_not_exists(&mut self) -> Result<bool> {
        if self.eat_kw("IF") {
            self.expect_kw("NOT")?;
            self.expect_kw("EXISTS")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// `(v:Label)` or `(v:L1|L2)`, returning (var, labels).
    fn index_target(&mut self) -> Result<(String, Vec<String>)> {
        self.expect(Tok::LParen)?;
        let v = self.ident()?;
        self.expect(Tok::Colon)?;
        let mut labels = vec![self.ident()?];
        while self.peek() == &Tok::Pipe {
            self.bump();
            labels.push(self.ident()?);
        }
        self.expect(Tok::RParen)?;
        Ok((v, labels))
    }

    fn index_prop(&mut self, var: &str) -> Result<String> {
        let v = self.ident()?;
        if v != var {
            return Err(self.err(format!("expected `{var}.<property>`")));
        }
        self.expect(Tok::Dot)?;
        self.ident()
    }

    fn create_index(&mut self) -> Result<AdminCommand> {
        self.expect_kw("CREATE")?;
        if self.eat_kw("FULLTEXT") {
            self.expect_kw("INDEX")?;
            let name = self.ident()?;
            let ine = self.if_not_exists()?;
            self.expect_kw("FOR")?;
            let (v, labels) = self.index_target()?;
            self.expect_kw("ON")?;
            self.expect_kw("EACH")?;
            self.expect(Tok::LBracket)?;
            let mut properties = vec![self.index_prop(&v)?];
            while self.peek() == &Tok::Comma {
                self.bump();
                properties.push(self.index_prop(&v)?);
            }
            self.expect(Tok::RBracket)?;
            return Ok(AdminCommand::CreateFulltextIndex {
                name,
                if_not_exists: ine,
                labels,
                properties,
            });
        }
        let vector = self.eat_kw("VECTOR");
        self.expect_kw("INDEX")?;
        let name = if !self.is_kw("IF") && !self.is_kw("FOR") {
            Some(self.ident()?)
        } else {
            None
        };
        let ine = self.if_not_exists()?;
        self.expect_kw("FOR")?;
        let (v, labels) = self.index_target()?;
        if labels.len() != 1 {
            return Err(self.err("index must target exactly one label"));
        }
        self.expect_kw("ON")?;
        self.expect(Tok::LParen)?;
        let property = self.index_prop(&v)?;
        self.expect(Tok::RParen)?;
        let label = labels.into_iter().next().unwrap_or_default();
        if vector {
            let mut dims = None;
            if self.eat_kw("OPTIONS") {
                let opts = self.expr()?;
                dims = find_dims(&opts);
            }
            let name = name.ok_or_else(|| self.err("vector index requires a name"))?;
            return Ok(AdminCommand::CreateVectorIndex {
                name,
                if_not_exists: ine,
                label,
                property,
                dims,
            });
        }
        Ok(AdminCommand::CreateIndex {
            name,
            if_not_exists: ine,
            label,
            property,
        })
    }

    fn query(&mut self) -> Result<Query> {
        let mut clauses = Vec::new();
        loop {
            match self.peek() {
                Tok::Eof | Tok::Semicolon => break,
                _ => {}
            }
            let c = self.clause()?;
            let is_return = matches!(c, Clause::Return(_));
            clauses.push(c);
            if is_return {
                break;
            }
        }
        if clauses.is_empty() {
            return Err(self.err("empty query"));
        }
        Ok(Query { clauses })
    }

    fn clause(&mut self) -> Result<Clause> {
        if self.eat_kw("OPTIONAL") {
            self.expect_kw("MATCH")?;
            return self.match_body(true);
        }
        if self.eat_kw("MATCH") {
            return self.match_body(false);
        }
        if self.eat_kw("UNWIND") {
            let expr = self.expr()?;
            self.expect_kw("AS")?;
            let alias = self.ident()?;
            return Ok(Clause::Unwind { expr, alias });
        }
        if self.eat_kw("WITH") {
            let mut p = self.projection()?;
            if self.eat_kw("WHERE") {
                p.where_ = Some(self.expr()?);
            }
            return Ok(Clause::With(p));
        }
        if self.eat_kw("RETURN") {
            return Ok(Clause::Return(self.projection()?));
        }
        if self.eat_kw("CREATE") {
            return Ok(Clause::Create(self.patterns()?));
        }
        if self.eat_kw("MERGE") {
            let pattern = self.path()?;
            let (mut on_create, mut on_match) = (Vec::new(), Vec::new());
            while self.is_kw("ON") {
                self.bump();
                if self.eat_kw("CREATE") {
                    self.expect_kw("SET")?;
                    on_create.extend(self.set_items()?);
                } else if self.eat_kw("MATCH") {
                    self.expect_kw("SET")?;
                    on_match.extend(self.set_items()?);
                } else {
                    return Err(self.err("expected ON CREATE or ON MATCH"));
                }
            }
            return Ok(Clause::Merge {
                pattern,
                on_create,
                on_match,
            });
        }
        if self.eat_kw("SET") {
            return Ok(Clause::Set(self.set_items()?));
        }
        if self.eat_kw("REMOVE") {
            let mut items = Vec::new();
            loop {
                let var = self.ident()?;
                if self.peek() == &Tok::Dot {
                    self.bump();
                    items.push(RemoveItem::Property {
                        var,
                        key: self.ident()?,
                    });
                } else if self.peek() == &Tok::Colon {
                    items.push(RemoveItem::Labels {
                        var,
                        labels: self.labels()?,
                    });
                } else {
                    return Err(self.err("expected `.property` or `:Label` after REMOVE target"));
                }
                if self.peek() != &Tok::Comma {
                    break;
                }
                self.bump();
            }
            return Ok(Clause::Remove(items));
        }
        let detach = self.eat_kw("DETACH");
        if self.eat_kw("DELETE") {
            let mut exprs = vec![self.expr()?];
            while self.peek() == &Tok::Comma {
                self.bump();
                exprs.push(self.expr()?);
            }
            return Ok(Clause::Delete { detach, exprs });
        }
        if detach {
            return Err(self.err("expected DELETE after DETACH"));
        }
        if self.eat_kw("CALL") {
            let mut name = self.ident()?;
            while self.peek() == &Tok::Dot {
                self.bump();
                name.push('.');
                name.push_str(&self.ident()?);
            }
            self.expect(Tok::LParen)?;
            let mut args = Vec::new();
            if self.peek() != &Tok::RParen {
                args.push(self.expr()?);
                while self.peek() == &Tok::Comma {
                    self.bump();
                    args.push(self.expr()?);
                }
            }
            self.expect(Tok::RParen)?;
            let mut yields = None;
            let mut where_ = None;
            if self.eat_kw("YIELD") {
                let mut ys = Vec::new();
                loop {
                    let n = self.ident()?;
                    let alias = if self.eat_kw("AS") {
                        Some(self.ident()?)
                    } else {
                        None
                    };
                    ys.push(YieldItem { name: n, alias });
                    if self.peek() != &Tok::Comma {
                        break;
                    }
                    self.bump();
                }
                yields = Some(ys);
                if self.eat_kw("WHERE") {
                    where_ = Some(self.expr()?);
                }
            }
            return Ok(Clause::Call {
                name,
                args,
                yields,
                where_,
            });
        }
        Err(self.err("expected a clause (MATCH, CREATE, MERGE, RETURN, ...)"))
    }

    fn match_body(&mut self, optional: bool) -> Result<Clause> {
        let patterns = self.patterns()?;
        let where_ = if self.eat_kw("WHERE") {
            Some(self.expr()?)
        } else {
            None
        };
        Ok(Clause::Match {
            optional,
            patterns,
            where_,
        })
    }

    fn set_items(&mut self) -> Result<Vec<SetItem>> {
        let mut items = Vec::new();
        loop {
            let var = self.ident()?;
            match self.peek() {
                Tok::Dot => {
                    self.bump();
                    let key = self.ident()?;
                    self.expect(Tok::Eq)?;
                    items.push(SetItem::Property {
                        var,
                        key,
                        value: self.expr()?,
                    });
                }
                Tok::Eq => {
                    self.bump();
                    items.push(SetItem::Replace {
                        var,
                        value: self.expr()?,
                    });
                }
                Tok::PlusEq => {
                    self.bump();
                    items.push(SetItem::Merge {
                        var,
                        value: self.expr()?,
                    });
                }
                Tok::Colon => items.push(SetItem::Labels {
                    var,
                    labels: self.labels()?,
                }),
                _ => return Err(self.err("expected `.prop =`, `=`, `+=` or `:Label` in SET")),
            }
            if self.peek() != &Tok::Comma {
                break;
            }
            self.bump();
        }
        Ok(items)
    }

    fn projection(&mut self) -> Result<Projection> {
        let mut p = Projection {
            distinct: self.eat_kw("DISTINCT"),
            ..Projection::default()
        };
        if self.peek() == &Tok::Star {
            self.bump();
            p.star = true;
            if self.peek() == &Tok::Comma {
                self.bump();
            }
        }
        if !p.star || !self.at_projection_end() {
            loop {
                let start = self.pos;
                let expr = self.expr()?;
                let text = self.text_from(start);
                let alias = if self.eat_kw("AS") {
                    Some(self.ident()?)
                } else {
                    None
                };
                p.items.push(ProjItem { expr, alias, text });
                if self.peek() != &Tok::Comma {
                    break;
                }
                self.bump();
            }
        }
        if self.is_kw("ORDER") {
            self.bump();
            self.expect_kw("BY")?;
            loop {
                let expr = self.expr()?;
                let ascending = if self.eat_kw("DESC") || self.eat_kw("DESCENDING") {
                    false
                } else {
                    let _ = self.eat_kw("ASC") || self.eat_kw("ASCENDING");
                    true
                };
                p.order_by.push(SortItem { expr, ascending });
                if self.peek() != &Tok::Comma {
                    break;
                }
                self.bump();
            }
        }
        if self.eat_kw("SKIP") {
            p.skip = Some(self.expr()?);
        }
        if self.eat_kw("LIMIT") {
            p.limit = Some(self.expr()?);
        }
        Ok(p)
    }

    fn at_projection_end(&self) -> bool {
        matches!(self.peek(), Tok::Eof | Tok::Semicolon)
            || [
                "ORDER", "SKIP", "LIMIT", "WHERE", "MATCH", "OPTIONAL", "WITH", "RETURN", "UNWIND",
                "CREATE", "MERGE", "SET", "DELETE", "DETACH", "REMOVE", "CALL",
            ]
            .iter()
            .any(|k| self.is_kw(k))
    }

    // ----- patterns -------------------------------------------------------

    fn patterns(&mut self) -> Result<Vec<PathPattern>> {
        let mut v = vec![self.path()?];
        while self.peek() == &Tok::Comma {
            self.bump();
            v.push(self.path()?);
        }
        Ok(v)
    }

    fn path(&mut self) -> Result<PathPattern> {
        if matches!(self.peek(), Tok::Ident(_)) && self.peek_at(1) == &Tok::Eq {
            return Err(self.err("named paths (`p = ...`) are not supported in Phase 1"));
        }
        let start = self.node()?;
        let mut hops = Vec::new();
        while matches!(self.peek(), Tok::Minus | Tok::Lt) {
            let rel = self.rel()?;
            let node = self.node()?;
            hops.push((rel, node));
        }
        Ok(PathPattern { start, hops })
    }

    fn labels(&mut self) -> Result<Vec<String>> {
        let mut labels = Vec::new();
        while self.peek() == &Tok::Colon {
            self.bump();
            labels.push(self.ident()?);
        }
        Ok(labels)
    }

    fn props(&mut self) -> Result<Option<Expr>> {
        match self.peek() {
            Tok::LBrace => Ok(Some(self.map_literal()?)),
            Tok::Param(_) => match self.bump() {
                Tok::Param(p) => Ok(Some(Expr::Param(p))),
                _ => Err(self.err("expected parameter")),
            },
            _ => Ok(None),
        }
    }

    fn node(&mut self) -> Result<NodePattern> {
        self.expect(Tok::LParen)?;
        let var = match self.peek() {
            Tok::Ident(_) | Tok::Quoted(_) => Some(self.ident()?),
            _ => None,
        };
        let labels = self.labels()?;
        let props = self.props()?;
        self.expect(Tok::RParen)?;
        Ok(NodePattern { var, labels, props })
    }

    fn rel(&mut self) -> Result<RelPattern> {
        let left = if self.peek() == &Tok::Lt {
            self.bump();
            true
        } else {
            false
        };
        self.expect(Tok::Minus)?;
        let mut rel = RelPattern {
            var: None,
            types: Vec::new(),
            dir: RelDir::Both,
            props: None,
            range: None,
        };
        if self.peek() == &Tok::LBracket {
            self.bump();
            if matches!(self.peek(), Tok::Ident(_) | Tok::Quoted(_)) {
                rel.var = Some(self.ident()?);
            }
            if self.peek() == &Tok::Colon {
                self.bump();
                rel.types.push(self.ident()?);
                while self.peek() == &Tok::Pipe {
                    self.bump();
                    if self.peek() == &Tok::Colon {
                        self.bump();
                    }
                    rel.types.push(self.ident()?);
                }
            }
            if self.peek() == &Tok::Star {
                self.bump();
                let mut min = None;
                let mut max = None;
                if let Tok::Int(i) = self.peek().clone() {
                    self.bump();
                    min = Some(to_u32(i).ok_or_else(|| self.err("invalid hop count"))?);
                    if self.peek() != &Tok::DotDot {
                        max = min;
                    }
                }
                if self.peek() == &Tok::DotDot {
                    self.bump();
                    if let Tok::Int(i) = self.peek().clone() {
                        self.bump();
                        max = Some(to_u32(i).ok_or_else(|| self.err("invalid hop count"))?);
                    }
                }
                rel.range = Some((min, max));
            }
            rel.props = self.props()?;
            self.expect(Tok::RBracket)?;
        }
        self.expect(Tok::Minus)?;
        let right = if self.peek() == &Tok::Gt {
            self.bump();
            true
        } else {
            false
        };
        rel.dir = match (left, right) {
            (true, true) => return Err(self.err("relationship cannot point both ways")),
            (true, false) => RelDir::In,
            (false, true) => RelDir::Out,
            (false, false) => RelDir::Both,
        };
        Ok(rel)
    }

    // ----- expressions ----------------------------------------------------

    /// Account for one more level of AST depth.
    ///
    /// Callers restore `self.depth` when they return successfully; on error
    /// the whole parse is abandoned, so no restore is needed.
    fn descend(&mut self) -> Result<()> {
        self.depth += 1;
        self.peak = self.peak.max(self.depth);
        if self.depth > MAX_DEPTH {
            return Err(self.err("expression nested too deeply"));
        }
        Ok(())
    }

    /// Parse `operand (KW operand)*` into a balanced tree of `op`.
    ///
    /// The operator is associative (Kleene logic), and evaluation still
    /// visits operands left to right and stops at the same operand, so the
    /// tree shape changes neither results nor errors. Each operand is parsed
    /// at the chain's own depth; the chain then adds `⌈log2 n⌉` levels on top
    /// of its deepest operand, which is checked against [`MAX_DEPTH`].
    fn bool_chain(
        &mut self,
        kw: &str,
        op: BinOp,
        operand: fn(&mut Self) -> Result<Expr>,
    ) -> Result<Expr> {
        let base = self.depth;
        let outer_peak = self.peak;
        self.peak = base;
        let mut items = vec![operand(self)?];
        while self.eat_kw(kw) {
            items.push(operand(self)?);
        }
        let levels = usize::BITS - (items.len() - 1).leading_zeros(); // ⌈log2 n⌉
        let total = self.peak + levels as usize;
        if total > MAX_DEPTH {
            return Err(self.err("expression nested too deeply"));
        }
        self.peak = outer_peak.max(total);
        self.depth = base;
        balanced(op, items).ok_or_else(|| self.err("expected an expression"))
    }

    fn expr(&mut self) -> Result<Expr> {
        self.descend()?;
        let r = self.or()?;
        self.depth -= 1;
        Ok(r)
    }

    fn or(&mut self) -> Result<Expr> {
        self.bool_chain("OR", BinOp::Or, Self::xor)
    }

    fn xor(&mut self) -> Result<Expr> {
        self.bool_chain("XOR", BinOp::Xor, Self::and)
    }

    fn and(&mut self) -> Result<Expr> {
        self.bool_chain("AND", BinOp::And, Self::not)
    }

    fn not(&mut self) -> Result<Expr> {
        if self.eat_kw("NOT") {
            self.descend()?;
            let e = self.not()?;
            self.depth -= 1;
            return Ok(Expr::Unary(UnOp::Not, Box::new(e)));
        }
        self.comparison()
    }

    fn comparison(&mut self) -> Result<Expr> {
        let base = self.depth;
        let mut l = self.additive()?;
        loop {
            let is_link = matches!(
                self.peek(),
                Tok::Eq | Tok::Neq | Tok::Lt | Tok::Le | Tok::Gt | Tok::Ge
            ) || self.is_kw("IS")
                || self.is_kw("IN")
                || self.is_kw("CONTAINS")
                || ((self.is_kw("STARTS") || self.is_kw("ENDS")) && self.is_kw_at(1, "WITH"));
            if is_link {
                self.descend()?;
            }
            let op = match self.peek() {
                Tok::Eq => Some(BinOp::Eq),
                Tok::Neq => Some(BinOp::Neq),
                Tok::Lt => Some(BinOp::Lt),
                Tok::Le => Some(BinOp::Le),
                Tok::Gt => Some(BinOp::Gt),
                Tok::Ge => Some(BinOp::Ge),
                _ => None,
            };
            if let Some(op) = op {
                self.bump();
                l = Expr::Binary(op, Box::new(l), Box::new(self.additive()?));
                continue;
            }
            if self.is_kw("IS") {
                self.bump();
                let neg = self.eat_kw("NOT");
                self.expect_kw("NULL")?;
                l = Expr::IsNull(Box::new(l), neg);
                continue;
            }
            if self.eat_kw("IN") {
                l = Expr::Binary(BinOp::In, Box::new(l), Box::new(self.additive()?));
                continue;
            }
            if self.is_kw("STARTS") && self.is_kw_at(1, "WITH") {
                self.bump();
                self.bump();
                l = Expr::Binary(BinOp::StartsWith, Box::new(l), Box::new(self.additive()?));
                continue;
            }
            if self.is_kw("ENDS") && self.is_kw_at(1, "WITH") {
                self.bump();
                self.bump();
                l = Expr::Binary(BinOp::EndsWith, Box::new(l), Box::new(self.additive()?));
                continue;
            }
            if self.eat_kw("CONTAINS") {
                l = Expr::Binary(BinOp::Contains, Box::new(l), Box::new(self.additive()?));
                continue;
            }
            break;
        }
        self.depth = base;
        Ok(l)
    }

    fn additive(&mut self) -> Result<Expr> {
        let base = self.depth;
        let mut l = self.multiplicative()?;
        loop {
            let op = match self.peek() {
                Tok::Plus => BinOp::Add,
                Tok::Minus => BinOp::Sub,
                _ => break,
            };
            self.bump();
            self.descend()?;
            l = Expr::Binary(op, Box::new(l), Box::new(self.multiplicative()?));
        }
        self.depth = base;
        Ok(l)
    }

    fn multiplicative(&mut self) -> Result<Expr> {
        let base = self.depth;
        let mut l = self.power()?;
        loop {
            let op = match self.peek() {
                Tok::Star => BinOp::Mul,
                Tok::Slash => BinOp::Div,
                Tok::Percent => BinOp::Mod,
                _ => break,
            };
            self.bump();
            self.descend()?;
            l = Expr::Binary(op, Box::new(l), Box::new(self.power()?));
        }
        self.depth = base;
        Ok(l)
    }

    fn power(&mut self) -> Result<Expr> {
        let base = self.depth;
        let mut l = self.unary()?;
        while self.peek() == &Tok::Caret {
            self.bump();
            self.descend()?;
            l = Expr::Binary(BinOp::Pow, Box::new(l), Box::new(self.unary()?));
        }
        self.depth = base;
        Ok(l)
    }

    fn unary(&mut self) -> Result<Expr> {
        match self.peek() {
            Tok::Minus => {
                self.bump();
                // Fold negative numeric literals.
                match self.peek().clone() {
                    Tok::Int(i) => {
                        self.bump();
                        Ok(Expr::Lit(Literal::Int(-i)))
                    }
                    Tok::Float(f) => {
                        self.bump();
                        Ok(Expr::Lit(Literal::Float(-f)))
                    }
                    _ => {
                        self.descend()?;
                        let e = self.unary()?;
                        self.depth -= 1;
                        Ok(Expr::Unary(UnOp::Neg, Box::new(e)))
                    }
                }
            }
            Tok::Plus => {
                self.bump();
                // `+x` adds no AST node but recurses, so it still counts.
                self.descend()?;
                let e = self.unary()?;
                self.depth -= 1;
                Ok(e)
            }
            _ => self.postfix(),
        }
    }

    fn postfix(&mut self) -> Result<Expr> {
        let base = self.depth;
        let mut e = self.atom()?;
        loop {
            match self.peek() {
                Tok::Dot => {
                    self.bump();
                    self.descend()?;
                    e = Expr::Prop(Box::new(e), self.ident()?);
                }
                Tok::LBracket => {
                    self.bump();
                    self.descend()?;
                    let idx = self.expr()?;
                    self.expect(Tok::RBracket)?;
                    e = Expr::Index(Box::new(e), Box::new(idx));
                }
                _ => break,
            }
        }
        self.depth = base;
        Ok(e)
    }

    fn map_literal(&mut self) -> Result<Expr> {
        self.expect(Tok::LBrace)?;
        let mut entries = Vec::new();
        if self.peek() != &Tok::RBrace {
            loop {
                let key = match self.bump() {
                    Tok::Ident(s) | Tok::Quoted(s) | Tok::Str(s) => s,
                    _ => {
                        self.pos = self.pos.saturating_sub(1);
                        return Err(self.err("expected map key"));
                    }
                };
                self.expect(Tok::Colon)?;
                let v = self.expr()?;
                if entries.iter().any(|(k, _): &(String, Expr)| *k == key) {
                    return Err(self.err(format!("duplicate map key `{key}`")));
                }
                entries.push((key, v));
                if self.peek() != &Tok::Comma {
                    break;
                }
                self.bump();
            }
        }
        self.expect(Tok::RBrace)?;
        Ok(Expr::Map(entries))
    }

    fn atom(&mut self) -> Result<Expr> {
        match self.peek().clone() {
            Tok::Int(i) => {
                self.bump();
                Ok(Expr::Lit(Literal::Int(i)))
            }
            Tok::Float(f) => {
                self.bump();
                Ok(Expr::Lit(Literal::Float(f)))
            }
            Tok::Str(s) => {
                self.bump();
                Ok(Expr::Lit(Literal::String(s)))
            }
            Tok::Param(p) => {
                self.bump();
                Ok(Expr::Param(p))
            }
            Tok::LParen => {
                self.bump();
                let e = self.expr()?;
                self.expect(Tok::RParen)?;
                Ok(e)
            }
            Tok::LBracket => {
                self.bump();
                let mut items = Vec::new();
                if self.peek() != &Tok::RBracket {
                    items.push(self.expr()?);
                    while self.peek() == &Tok::Comma {
                        self.bump();
                        items.push(self.expr()?);
                    }
                }
                self.expect(Tok::RBracket)?;
                Ok(Expr::List(items))
            }
            Tok::LBrace => self.map_literal(),
            Tok::Quoted(s) => {
                self.bump();
                Ok(Expr::Var(s))
            }
            Tok::Ident(s) => {
                let up = s.to_ascii_uppercase();
                match up.as_str() {
                    "TRUE" => {
                        self.bump();
                        return Ok(Expr::Lit(Literal::Bool(true)));
                    }
                    "FALSE" => {
                        self.bump();
                        return Ok(Expr::Lit(Literal::Bool(false)));
                    }
                    "NULL" => {
                        self.bump();
                        return Ok(Expr::Lit(Literal::Null));
                    }
                    "CASE" => return self.case(),
                    _ => {}
                }
                self.bump();
                if self.peek() == &Tok::LParen {
                    self.bump();
                    if up == "COUNT" && self.peek() == &Tok::Star {
                        self.bump();
                        self.expect(Tok::RParen)?;
                        return Ok(Expr::CountStar);
                    }
                    let distinct = self.eat_kw("DISTINCT");
                    let mut args = Vec::new();
                    if self.peek() != &Tok::RParen {
                        args.push(self.expr()?);
                        while self.peek() == &Tok::Comma {
                            self.bump();
                            args.push(self.expr()?);
                        }
                    }
                    self.expect(Tok::RParen)?;
                    return Ok(Expr::Func {
                        name: s,
                        distinct,
                        args,
                    });
                }
                Ok(Expr::Var(s))
            }
            _ => Err(self.err("expected an expression")),
        }
    }

    fn case(&mut self) -> Result<Expr> {
        self.expect_kw("CASE")?;
        let operand = if !self.is_kw("WHEN") {
            Some(Box::new(self.expr()?))
        } else {
            None
        };
        let mut whens = Vec::new();
        while self.eat_kw("WHEN") {
            let w = self.expr()?;
            self.expect_kw("THEN")?;
            whens.push((w, self.expr()?));
        }
        if whens.is_empty() {
            return Err(self.err("CASE requires at least one WHEN"));
        }
        let else_ = if self.eat_kw("ELSE") {
            Some(Box::new(self.expr()?))
        } else {
            None
        };
        self.expect_kw("END")?;
        Ok(Expr::Case {
            operand,
            whens,
            else_,
        })
    }
}

fn to_u32(i: i64) -> Option<u32> {
    u32::try_from(i).ok()
}

fn find_dims(e: &Expr) -> Option<u32> {
    let mut found = None;
    if let Expr::Map(entries) = e {
        for (k, v) in entries {
            match (k.as_str(), v) {
                ("vector.dimensions" | "dimensions" | "dims", Expr::Lit(Literal::Int(i))) => {
                    found = to_u32(*i)
                }
                (_, Expr::Map(_)) => found = found.or_else(|| find_dims(v)),
                _ => {}
            }
        }
    }
    found
}

/// A balanced binary tree of `op` over `items`, keeping their order
/// (`None` only for an empty list).
fn balanced(op: BinOp, mut items: Vec<Expr>) -> Option<Expr> {
    if items.len() <= 1 {
        return items.pop();
    }
    let right = items.split_off(items.len() / 2);
    Some(Expr::Binary(
        op,
        Box::new(balanced(op, items)?),
        Box::new(balanced(op, right)?),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(s: &str) -> Query {
        match parse(s).unwrap() {
            Statement::Query(q) => q,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parses_match_where_return() {
        let qq = q("MATCH (n:Fact {owner: $o})-[r:ABOUT|MENTIONS*1..2]->(e:Entity) WHERE n.confidence >= 0.5 AND NOT e.name STARTS WITH 'x' RETURN DISTINCT e.name AS name, count(*) ORDER BY name DESC SKIP 1 LIMIT 10;");
        assert_eq!(qq.clauses.len(), 2);
        let Clause::Match {
            patterns, where_, ..
        } = &qq.clauses[0]
        else {
            panic!()
        };
        let hop = &patterns[0].hops[0].0;
        assert_eq!(hop.types, vec!["ABOUT", "MENTIONS"]);
        assert_eq!(hop.range, Some((Some(1), Some(2))));
        assert_eq!(hop.dir, RelDir::Out);
        assert!(where_.is_some());
        let Clause::Return(p) = &qq.clauses[1] else {
            panic!()
        };
        assert!(p.distinct);
        assert_eq!(p.items[0].column(), "name");
        assert_eq!(p.items[1].column(), "count(*)");
        assert!(!p.order_by[0].ascending);
    }

    #[test]
    fn parses_write_clauses() {
        let qq = q("MERGE (e:Entity {name: $n}) ON CREATE SET e.created = 1 ON MATCH SET e += $p CREATE (f:Fact)-[:ABOUT]->(e) SET f:Hot, f.x = -1 REMOVE f.y, f:Cold DETACH DELETE f");
        assert_eq!(qq.clauses.len(), 5);
        assert!(
            matches!(&qq.clauses[0], Clause::Merge { on_create, on_match, .. } if on_create.len() == 1 && on_match.len() == 1)
        );
        assert!(matches!(
            &qq.clauses[4],
            Clause::Delete { detach: true, .. }
        ));
    }

    #[test]
    fn parses_call_yield_and_directions() {
        let qq = q(
            "CALL memory.recall($q, $v, {hops: 2}) YIELD id, score AS s WHERE s > 0.1 RETURN id",
        );
        let Clause::Call {
            name,
            args,
            yields,
            where_,
        } = &qq.clauses[0]
        else {
            panic!()
        };
        assert_eq!(name, "memory.recall");
        assert_eq!(args.len(), 3);
        assert_eq!(yields.as_ref().unwrap()[1].alias.as_deref(), Some("s"));
        assert!(where_.is_some());
        let qq = q("MATCH (a)<-[:T]-(b)--(c)-->(d)<--(e) RETURN a");
        let Clause::Match { patterns, .. } = &qq.clauses[0] else {
            panic!()
        };
        let dirs: Vec<RelDir> = patterns[0].hops.iter().map(|h| h.0.dir).collect();
        assert_eq!(
            dirs,
            vec![RelDir::In, RelDir::Both, RelDir::Out, RelDir::In]
        );
        let qq = q("MATCH (a)-[*]->(b), (c)-[*2]-(d), (e)-[*..3]->(f) RETURN *");
        let Clause::Match { patterns, .. } = &qq.clauses[0] else {
            panic!()
        };
        assert_eq!(patterns[0].hops[0].0.range, Some((None, None)));
        assert_eq!(patterns[1].hops[0].0.range, Some((Some(2), Some(2))));
        assert_eq!(patterns[2].hops[0].0.range, Some((None, Some(3))));
    }

    #[test]
    fn precedence() {
        let qq = q("RETURN 1 + 2 * 3 ^ 2 = 19 OR false AND NOT true");
        let Clause::Return(p) = &qq.clauses[0] else {
            panic!()
        };
        assert!(matches!(&p.items[0].expr, Expr::Binary(BinOp::Or, _, _)));
        let qq = q("RETURN CASE WHEN $x IS NULL THEN 'a' ELSE [1,2][0] END, {a: 1}.a, n.x IN [1] ");
        assert!(matches!(&qq.clauses[0], Clause::Return(p) if p.items.len() == 3));
    }

    #[test]
    fn admin_commands() {
        assert_eq!(
            parse("SHOW DATABASES").unwrap(),
            Statement::Admin(AdminCommand::ShowDatabases)
        );
        assert_eq!(
            parse("show indexes").unwrap(),
            Statement::Admin(AdminCommand::ShowIndexes)
        );
        assert_eq!(
            parse("CREATE INDEX fact_kind IF NOT EXISTS FOR (f:Fact) ON (f.kind)").unwrap(),
            Statement::Admin(AdminCommand::CreateIndex {
                name: Some("fact_kind".into()),
                if_not_exists: true,
                label: "Fact".into(),
                property: "kind".into()
            })
        );
        assert!(matches!(
            parse("CREATE FULLTEXT INDEX ft FOR (n:Fact|Note) ON EACH [n.text]").unwrap(),
            Statement::Admin(AdminCommand::CreateFulltextIndex { .. })
        ));
        assert_eq!(
            parse("CREATE VECTOR INDEX v FOR (f:Fact) ON (f.embedding) OPTIONS {indexConfig: {`vector.dimensions`: 768}}").unwrap(),
            Statement::Admin(AdminCommand::CreateVectorIndex {
                name: "v".into(),
                if_not_exists: false,
                label: "Fact".into(),
                property: "embedding".into(),
                dims: Some(768)
            })
        );
        assert!(matches!(
            parse("DROP INDEX x IF EXISTS").unwrap(),
            Statement::Admin(AdminCommand::DropIndex {
                if_exists: true,
                ..
            })
        ));
    }

    #[test]
    fn syntax_errors_have_positions() {
        for bad in [
            "MATCH (n RETURN n",
            "MATCH (n)<-[]->(m) RETURN n",
            "RETURN",
            "MATCH (n) RETURN n extra",
            "MATCH p = (n) RETURN p",
            "CREATE (n {a: 1, a: 2})",
            "",
        ] {
            assert!(
                matches!(parse(bad), Err(BambooError::Syntax { .. })),
                "{bad}"
            );
        }
        let deep = format!("RETURN {}1{}", "(".repeat(500), ")".repeat(500));
        assert!(parse(&deep).is_err());
    }
}

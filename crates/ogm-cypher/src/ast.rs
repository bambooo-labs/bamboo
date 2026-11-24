// SPDX-License-Identifier: Elastic-2.0
//! openCypher abstract syntax tree (Phase 1 subset).

/// A parsed statement.
#[derive(Clone, Debug, PartialEq)]
pub enum Statement {
    Query(Query),
    Admin(AdminCommand),
}

/// A single (non-UNION) query.
#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub clauses: Vec<Clause>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Clause {
    Match {
        optional: bool,
        patterns: Vec<PathPattern>,
        where_: Option<Expr>,
    },
    Unwind {
        expr: Expr,
        alias: String,
    },
    With(Projection),
    Return(Projection),
    Create(Vec<PathPattern>),
    Merge {
        pattern: PathPattern,
        on_create: Vec<SetItem>,
        on_match: Vec<SetItem>,
    },
    Set(Vec<SetItem>),
    Remove(Vec<RemoveItem>),
    Delete {
        detach: bool,
        exprs: Vec<Expr>,
    },
    Call {
        name: String,
        args: Vec<Expr>,
        /// `None` = no `YIELD` clause (all columns).
        yields: Option<Vec<YieldItem>>,
        where_: Option<Expr>,
    },
}

impl Clause {
    pub fn is_write(&self) -> bool {
        matches!(
            self,
            Clause::Create(_)
                | Clause::Merge { .. }
                | Clause::Set(_)
                | Clause::Remove(_)
                | Clause::Delete { .. }
        )
    }
}

/// `WITH` / `RETURN` body.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct Projection {
    pub distinct: bool,
    pub star: bool,
    pub items: Vec<ProjItem>,
    pub order_by: Vec<SortItem>,
    pub skip: Option<Expr>,
    pub limit: Option<Expr>,
    /// `WITH ... WHERE`
    pub where_: Option<Expr>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ProjItem {
    pub expr: Expr,
    pub alias: Option<String>,
    /// Source text of the expression (default column name).
    pub text: String,
}

impl ProjItem {
    pub fn column(&self) -> String {
        self.alias.clone().unwrap_or_else(|| self.text.clone())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SortItem {
    pub expr: Expr,
    pub ascending: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct YieldItem {
    pub name: String,
    pub alias: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PathPattern {
    pub start: NodePattern,
    pub hops: Vec<(RelPattern, NodePattern)>,
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct NodePattern {
    pub var: Option<String>,
    pub labels: Vec<String>,
    pub props: Option<Expr>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelDir {
    /// `-[]->`
    Out,
    /// `<-[]-`
    In,
    /// `-[]-`
    Both,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RelPattern {
    pub var: Option<String>,
    pub types: Vec<String>,
    pub dir: RelDir,
    pub props: Option<Expr>,
    /// Variable length `*min..max` (`None` = single hop).
    pub range: Option<(Option<u32>, Option<u32>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SetItem {
    /// `n.key = expr`
    Property {
        var: String,
        key: String,
        value: Expr,
    },
    /// `n = {map}`
    Replace { var: String, value: Expr },
    /// `n += {map}`
    Merge { var: String, value: Expr },
    /// `n:Label:Other`
    Labels { var: String, labels: Vec<String> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum RemoveItem {
    Property { var: String, key: String },
    Labels { var: String, labels: Vec<String> },
}

#[derive(Clone, Debug, PartialEq)]
pub enum Literal {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinOp {
    Or,
    Xor,
    And,
    Eq,
    Neq,
    Lt,
    Le,
    Gt,
    Ge,
    In,
    StartsWith,
    EndsWith,
    Contains,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Pow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnOp {
    Not,
    Neg,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Expr {
    Lit(Literal),
    Param(String),
    Var(String),
    Prop(Box<Expr>, String),
    List(Vec<Expr>),
    Map(Vec<(String, Expr)>),
    Unary(UnOp, Box<Expr>),
    Binary(BinOp, Box<Expr>, Box<Expr>),
    IsNull(Box<Expr>, bool),
    Func {
        name: String,
        distinct: bool,
        args: Vec<Expr>,
    },
    CountStar,
    Index(Box<Expr>, Box<Expr>),
    Case {
        operand: Option<Box<Expr>>,
        whens: Vec<(Expr, Expr)>,
        else_: Option<Box<Expr>>,
    },
}

/// Aggregate function names (lowercase).
pub const AGGREGATES: [&str; 6] = ["count", "sum", "avg", "min", "max", "collect"];

impl Expr {
    /// Is this expression (at top level) an aggregate call?
    pub fn is_aggregate(&self) -> bool {
        match self {
            Expr::CountStar => true,
            Expr::Func { name, .. } => AGGREGATES.contains(&name.to_ascii_lowercase().as_str()),
            _ => false,
        }
    }

    /// Does any aggregate occur anywhere inside?
    pub fn contains_aggregate(&self) -> bool {
        let mut found = false;
        self.walk(&mut |e| found |= e.is_aggregate());
        found
    }

    /// Visit this expression and every sub-expression.
    pub fn walk(&self, f: &mut dyn FnMut(&Expr)) {
        f(self);
        match self {
            Expr::Prop(e, _) | Expr::Unary(_, e) | Expr::IsNull(e, _) => e.walk(f),
            Expr::Binary(_, a, b) | Expr::Index(a, b) => {
                a.walk(f);
                b.walk(f);
            }
            Expr::List(v) | Expr::Func { args: v, .. } => v.iter().for_each(|e| e.walk(f)),
            Expr::Map(m) => m.iter().for_each(|(_, e)| e.walk(f)),
            Expr::Case {
                operand,
                whens,
                else_,
            } => {
                if let Some(o) = operand {
                    o.walk(f);
                }
                for (w, t) in whens {
                    w.walk(f);
                    t.walk(f);
                }
                if let Some(e) = else_ {
                    e.walk(f);
                }
            }
            Expr::Lit(_) | Expr::Param(_) | Expr::Var(_) | Expr::CountStar => {}
        }
    }

    /// Variables referenced.
    pub fn vars(&self) -> Vec<String> {
        let mut v = Vec::new();
        self.walk(&mut |e| {
            if let Expr::Var(n) = e {
                if !v.contains(n) {
                    v.push(n.clone());
                }
            }
        });
        v
    }
}

/// Administrative commands.
#[derive(Clone, Debug, PartialEq)]
pub enum AdminCommand {
    ShowDatabases,
    ShowIndexes,
    ShowProcedures,
    CreateIndex {
        name: Option<String>,
        if_not_exists: bool,
        label: String,
        property: String,
    },
    CreateFulltextIndex {
        name: String,
        if_not_exists: bool,
        labels: Vec<String>,
        properties: Vec<String>,
    },
    CreateVectorIndex {
        name: String,
        if_not_exists: bool,
        label: String,
        property: String,
        dims: Option<u32>,
    },
    DropIndex {
        name: String,
        if_exists: bool,
    },
}

impl AdminCommand {
    pub fn is_write(&self) -> bool {
        !matches!(
            self,
            AdminCommand::ShowDatabases | AdminCommand::ShowIndexes | AdminCommand::ShowProcedures
        )
    }
}

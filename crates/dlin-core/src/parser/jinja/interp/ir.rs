//! dlin's own representation of a parsed Jinja template.
//!
//! The abstract interpreter works on this IR instead of minijinja's AST,
//! which is only available through minijinja's unstable API. Only
//! [`super::convert`] touches that API. The IR owns its strings, so it can be
//! shared between threads and outlive the parsed source.

use std::sync::Arc;

use minijinja::Value;
use minijinja::value::ValueKind;

/// Index of a source file in a [`super::library::MacroLibrary`] or of the
/// template being analysed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum SourceId {
    /// The SQL file being analysed (a model, snapshot, test or analysis).
    Template,
    /// A string selected by a var() call.
    VarTemplate,
    /// A project macro file, by index in the library.
    MacroFile(u32),
}

/// A location in a source file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Span {
    pub(crate) source: SourceId,
    /// 1-based line of the start.
    pub(crate) line: u32,
    /// Byte offsets into the source.
    pub(crate) start: u32,
    pub(crate) end: u32,
}

impl Span {
    /// A placeholder location in the template, for values that are not
    /// tied to one expression.
    pub(crate) fn default_for_template() -> Self {
        Span {
            source: SourceId::Template,
            line: 0,
            start: 0,
            end: 0,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Expr {
    pub(crate) kind: ExprKind,
    pub(crate) span: Span,
}

// Structural equality of executable IR ignores source locations.
impl PartialEq for Expr {
    fn eq(&self, other: &Self) -> bool {
        match (&self.kind, &other.kind) {
            (ExprKind::Const(left), ExprKind::Const(right)) if left.kind() == right.kind() => {
                match left.kind() {
                    // Value equality coerces numeric representations, but
                    // rendering or a test such as 'integer' can distinguish them.
                    ValueKind::Number => left.to_string() == right.to_string(),
                    ValueKind::Bool | ValueKind::None => left == right,
                    ValueKind::String => left.is_safe() == right.is_safe() && left == right,
                    _ => false,
                }
            }
            (ExprKind::Const(_), _) | (_, ExprKind::Const(_)) => false,
            (left, right) => left == right,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnaryOp {
    Not,
    Neg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BinOp {
    Eq,
    Ne,
    Lt,
    Lte,
    Gt,
    Gte,
    And,
    Or,
    Add,
    Sub,
    Mul,
    Div,
    FloorDiv,
    Rem,
    Pow,
    Concat,
    In,
    NotIn,
}

impl BinOp {
    /// The operator as written in a Jinja expression.
    pub(crate) fn symbol(self) -> &'static str {
        match self {
            BinOp::Eq => "==",
            BinOp::Ne => "!=",
            BinOp::Lt => "<",
            BinOp::Lte => "<=",
            BinOp::Gt => ">",
            BinOp::Gte => ">=",
            BinOp::And => "and",
            BinOp::Or => "or",
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::FloorDiv => "//",
            BinOp::Rem => "%",
            BinOp::Pow => "**",
            BinOp::Concat => "~",
            BinOp::In => "in",
            BinOp::NotIn => "not in",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ExprKind {
    Var(Arc<str>),
    Const(Value),
    Slice {
        expr: Box<Expr>,
        start: Option<Box<Expr>>,
        stop: Option<Box<Expr>>,
        step: Option<Box<Expr>>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    /// A chained comparison `a < b < c`, evaluated pairwise.
    Compare {
        expr: Box<Expr>,
        ops: Vec<(BinOp, Expr)>,
    },
    IfExpr {
        test: Box<Expr>,
        then: Box<Expr>,
        otherwise: Option<Box<Expr>>,
    },
    Filter {
        name: Arc<str>,
        expr: Option<Box<Expr>>,
        args: Vec<Arg>,
    },
    Test {
        name: Arc<str>,
        expr: Box<Expr>,
        args: Vec<Arg>,
    },
    GetAttr {
        expr: Box<Expr>,
        name: Arc<str>,
    },
    GetItem {
        expr: Box<Expr>,
        subscript: Box<Expr>,
    },
    Call(Call),
    List(Vec<Expr>),
    Tuple(Vec<Expr>),
    Map(Vec<(Expr, Expr)>),
}

#[derive(Debug, Clone)]
pub(crate) struct Call {
    pub(crate) callee: Box<Expr>,
    pub(crate) args: Vec<Arg>,
    pub(crate) span: Span,
}

impl PartialEq for Call {
    fn eq(&self, other: &Self) -> bool {
        self.callee == other.callee && self.args == other.args
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Arg {
    Pos(Expr),
    Kw(Arc<str>, Expr),
    PosSplat(Expr),
    KwSplat(Expr),
}

impl Arg {
    pub(crate) fn expr(&self) -> &Expr {
        match self {
            Arg::Pos(e) | Arg::Kw(_, e) | Arg::PosSplat(e) | Arg::KwSplat(e) => e,
        }
    }

    pub(crate) fn into_expr(self) -> Expr {
        match self {
            Arg::Pos(e) | Arg::Kw(_, e) | Arg::PosSplat(e) | Arg::KwSplat(e) => e,
        }
    }
}

/// The left-hand side of an assignment or a loop target.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Target {
    Name(Arc<str>),
    Tuple(Vec<Target>),
    /// `ns.attr` on a namespace.
    Attr {
        expr: Expr,
        name: Arc<str>,
    },
    /// Any other expression, which Jinja rejects at runtime.
    Unsupported(Expr),
}

impl Target {
    /// Whether assigning to the target evaluates an expression.
    pub(crate) fn evaluates(&self) -> bool {
        match self {
            Target::Name(_) | Target::Unsupported(_) => false,
            Target::Tuple(targets) => targets.iter().any(Target::evaluates),
            Target::Attr { .. } => true,
        }
    }
}

#[derive(Debug, PartialEq)]
pub(crate) struct MacroDef {
    pub(crate) name: Arc<str>,
    pub(crate) params: Vec<Arc<str>>,
    /// Defaults for the last `defaults.len()` parameters.
    pub(crate) defaults: Vec<Expr>,
    pub(crate) body: Vec<Stmt>,
    /// Every name the macro reads, for capturing only what it can see.
    pub(crate) names: Vec<Arc<str>>,
}

impl MacroDef {
    /// Compare dispatch implementations after the resolver has matched their
    /// owning packages. The outer name is the registration key. Names of
    /// nested macros remain part of the body.
    pub(crate) fn same_implementation(&self, other: &Self) -> bool {
        self.params == other.params && self.defaults == other.defaults && self.body == other.body
    }

    /// The default expression of a parameter, if it has one.
    pub(crate) fn default_for(&self, index: usize) -> Option<&Expr> {
        let first = self.params.len().checked_sub(self.defaults.len())?;
        index.checked_sub(first).and_then(|i| self.defaults.get(i))
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Stmt {
    Emit(Expr),
    Raw(Arc<str>),
    For {
        target: Target,
        iter: Expr,
        filter: Option<Expr>,
        recursive: bool,
        body: Vec<Stmt>,
        else_body: Vec<Stmt>,
        span: Span,
    },
    If {
        cond: Expr,
        then: Vec<Stmt>,
        otherwise: Vec<Stmt>,
    },
    With {
        assignments: Vec<(Target, Expr)>,
        body: Vec<Stmt>,
    },
    Set {
        target: Target,
        expr: Expr,
    },
    SetBlock {
        target: Target,
        filter: Option<Expr>,
        body: Vec<Stmt>,
    },
    FilterBlock {
        filter: Expr,
        body: Vec<Stmt>,
    },
    AutoEscape {
        body: Vec<Stmt>,
    },
    Macro(Arc<MacroDef>),
    CallBlock {
        call: Call,
        caller: Arc<MacroDef>,
    },
    /// `{% do expr %}`: the expression is evaluated and its value dropped.
    Do(Expr),
    Break,
    Continue,
    /// A construct the interpreter does not model. Its parts are kept so a
    /// conservative scan can still find dependency calls inside them.
    Unsupported {
        construct: &'static str,
        span: Span,
        exprs: Vec<Expr>,
        body: Vec<Stmt>,
    },
}

impl PartialEq for Stmt {
    fn eq(&self, other: &Self) -> bool {
        use Stmt::*;
        match (self, other) {
            (Emit(a), Emit(b)) | (Do(a), Do(b)) => a == b,
            (Raw(a), Raw(b)) => a == b,
            (
                For {
                    target,
                    iter,
                    filter,
                    recursive,
                    body,
                    else_body,
                    span: _,
                },
                For {
                    target: other_target,
                    iter: other_iter,
                    filter: other_filter,
                    recursive: other_recursive,
                    body: other_body,
                    else_body: other_else,
                    span: _,
                },
            ) => {
                (target, iter, filter, recursive, body, else_body)
                    == (
                        other_target,
                        other_iter,
                        other_filter,
                        other_recursive,
                        other_body,
                        other_else,
                    )
            }
            (
                If {
                    cond,
                    then,
                    otherwise,
                },
                If {
                    cond: other_cond,
                    then: other_then,
                    otherwise: other_else,
                },
            ) => (cond, then, otherwise) == (other_cond, other_then, other_else),
            (
                With { assignments, body },
                With {
                    assignments: other_assignments,
                    body: other_body,
                },
            ) => (assignments, body) == (other_assignments, other_body),
            (
                Set { target, expr },
                Set {
                    target: other_target,
                    expr: other_expr,
                },
            ) => (target, expr) == (other_target, other_expr),
            (
                SetBlock {
                    target,
                    filter,
                    body,
                },
                SetBlock {
                    target: other_target,
                    filter: other_filter,
                    body: other_body,
                },
            ) => (target, filter, body) == (other_target, other_filter, other_body),
            (
                FilterBlock { filter, body },
                FilterBlock {
                    filter: other_filter,
                    body: other_body,
                },
            ) => (filter, body) == (other_filter, other_body),
            (Macro(a), Macro(b)) => a == b,
            (
                CallBlock { call, caller },
                CallBlock {
                    call: other_call,
                    caller: other_caller,
                },
            ) => (call, caller) == (other_call, other_caller),
            (Break, Break) | (Continue, Continue) => true,
            // These nodes omit parts of the source AST. A matching IR
            // fragment cannot establish equality of separate implementations.
            (AutoEscape { .. }, AutoEscape { .. }) | (Unsupported { .. }, Unsupported { .. }) => {
                false
            }
            _ => false,
        }
    }
}

/// A converted template.
#[derive(Debug)]
pub(crate) struct Template {
    pub(crate) body: Vec<Stmt>,
}

/// Collect the variable names read anywhere in statements.
pub(crate) fn collect_names(stmts: &[Stmt], defaults: &[Expr], names: &mut Vec<Arc<str>>) {
    fn expr(e: &Expr, names: &mut Vec<Arc<str>>) {
        match &e.kind {
            ExprKind::Var(name) => names.push(name.clone()),
            ExprKind::Const(_) => {}
            ExprKind::Slice {
                expr: inner,
                start,
                stop,
                step,
            } => {
                expr(inner, names);
                for part in [start, stop, step].into_iter().flatten() {
                    expr(part, names);
                }
            }
            ExprKind::Unary { expr: inner, .. } | ExprKind::GetAttr { expr: inner, .. } => {
                expr(inner, names)
            }
            ExprKind::Binary { left, right, .. } => {
                expr(left, names);
                expr(right, names);
            }
            ExprKind::Compare { expr: inner, ops } => {
                expr(inner, names);
                for (_, e) in ops {
                    expr(e, names);
                }
            }
            ExprKind::IfExpr {
                test,
                then,
                otherwise,
            } => {
                expr(test, names);
                expr(then, names);
                if let Some(e) = otherwise {
                    expr(e, names);
                }
            }
            ExprKind::Filter {
                expr: inner, args, ..
            } => {
                if let Some(e) = inner {
                    expr(e, names);
                }
                for arg in args {
                    expr(arg.expr(), names);
                }
            }
            ExprKind::Test {
                expr: inner, args, ..
            } => {
                expr(inner, names);
                for arg in args {
                    expr(arg.expr(), names);
                }
            }
            ExprKind::GetItem {
                expr: inner,
                subscript,
            } => {
                expr(inner, names);
                expr(subscript, names);
            }
            ExprKind::Call(c) => call(c, names),
            ExprKind::List(items) | ExprKind::Tuple(items) => {
                for e in items {
                    expr(e, names);
                }
            }
            ExprKind::Map(pairs) => {
                for (k, v) in pairs {
                    expr(k, names);
                    expr(v, names);
                }
            }
        }
    }
    fn call(c: &Call, names: &mut Vec<Arc<str>>) {
        expr(&c.callee, names);
        for arg in &c.args {
            expr(arg.expr(), names);
        }
    }
    fn target(t: &Target, names: &mut Vec<Arc<str>>) {
        match t {
            Target::Name(_) => {}
            Target::Tuple(items) => {
                for t in items {
                    target(t, names);
                }
            }
            Target::Attr { expr: e, .. } | Target::Unsupported(e) => expr(e, names),
        }
    }
    for e in defaults {
        expr(e, names);
    }
    for stmt in stmts {
        match stmt {
            Stmt::Emit(e) => expr(e, names),
            Stmt::Raw(_) | Stmt::Break | Stmt::Continue => {}
            Stmt::For {
                target: t,
                iter,
                filter,
                body,
                else_body,
                ..
            } => {
                target(t, names);
                expr(iter, names);
                if let Some(f) = filter {
                    expr(f, names);
                }
                collect_names(body, &[], names);
                collect_names(else_body, &[], names);
            }
            Stmt::If {
                cond,
                then,
                otherwise,
            } => {
                expr(cond, names);
                collect_names(then, &[], names);
                collect_names(otherwise, &[], names);
            }
            Stmt::With { assignments, body } => {
                for (t, e) in assignments {
                    target(t, names);
                    expr(e, names);
                }
                collect_names(body, &[], names);
            }
            Stmt::Set { target: t, expr: e } => {
                target(t, names);
                expr(e, names);
            }
            Stmt::SetBlock {
                target: t,
                filter,
                body,
            } => {
                target(t, names);
                if let Some(f) = filter {
                    expr(f, names);
                }
                collect_names(body, &[], names);
            }
            Stmt::FilterBlock { filter, body } => {
                expr(filter, names);
                collect_names(body, &[], names);
            }
            Stmt::AutoEscape { body } => collect_names(body, &[], names),
            Stmt::Macro(def) => names.extend(def.names.iter().cloned()),
            Stmt::CallBlock { call: c, caller } => {
                call(c, names);
                names.extend(caller.names.iter().cloned());
            }
            Stmt::Do(e) => expr(e, names),
            Stmt::Unsupported { exprs, body, .. } => {
                for e in exprs {
                    expr(e, names);
                }
                collect_names(body, &[], names);
            }
        }
    }
}

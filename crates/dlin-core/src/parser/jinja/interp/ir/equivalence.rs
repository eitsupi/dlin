//! Structural comparison of dispatch implementations. Locations identify
//! diagnostics, so they do not participate in this comparison.

use minijinja::value::ValueKind;

use super::*;

fn same_list<T>(a: &[T], b: &[T], same: impl Fn(&T, &T) -> bool) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))
}

fn same_optional_expr(a: Option<&Expr>, b: Option<&Expr>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_expr(a, b),
        (None, None) => true,
        _ => false,
    }
}

impl MacroDef {
    /// Compare dispatch implementations after the resolver matches their
    /// owning packages. The outer name is the registration key.
    pub(crate) fn same_implementation(&self, other: &Self) -> bool {
        self.params == other.params
            && same_list(&self.defaults, &other.defaults, same_expr)
            && same_list(&self.body, &other.body, same_stmt)
    }
}

fn same_named_macro(a: &MacroDef, b: &MacroDef) -> bool {
    a.name == b.name && a.same_implementation(b)
}

fn same_call(a: &Call, b: &Call) -> bool {
    same_expr(&a.callee, &b.callee) && same_list(&a.args, &b.args, same_arg)
}

fn same_arg(a: &Arg, b: &Arg) -> bool {
    use Arg::*;
    match (a, b) {
        (Pos(a), Pos(b)) | (PosSplat(a), PosSplat(b)) | (KwSplat(a), KwSplat(b)) => same_expr(a, b),
        (Kw(name, a), Kw(other, b)) => name == other && same_expr(a, b),
        _ => false,
    }
}

fn same_target(a: &Target, b: &Target) -> bool {
    use Target::*;
    match (a, b) {
        (Name(a), Name(b)) => a == b,
        (Tuple(a), Tuple(b)) => same_list(a, b, same_target),
        (
            Attr { expr: a, name },
            Attr {
                expr: b,
                name: other,
            },
        ) => name == other && same_expr(a, b),
        (Unsupported(a), Unsupported(b)) => same_expr(a, b),
        _ => false,
    }
}

fn same_literal(a: &Value, b: &Value) -> bool {
    a.kind() == b.kind()
        && match a.kind() {
            // Jinja equality coerces numbers. Rendering and tests such as
            // 'integer' can distinguish the original representations.
            ValueKind::Number => a.to_string() == b.to_string(),
            ValueKind::Bool | ValueKind::None => a == b,
            ValueKind::String => a.is_safe() == b.is_safe() && a == b,
            _ => false,
        }
}

fn same_expr(a: &Expr, b: &Expr) -> bool {
    use ExprKind::*;
    match (&a.kind, &b.kind) {
        (Var(a), Var(b)) => a == b,
        (Const(a), Const(b)) => same_literal(a, b),
        (
            Slice {
                expr,
                start,
                stop,
                step,
            },
            Slice {
                expr: b,
                start: b_start,
                stop: b_stop,
                step: b_step,
            },
        ) => {
            same_expr(expr, b)
                && same_optional_expr(start.as_deref(), b_start.as_deref())
                && same_optional_expr(stop.as_deref(), b_stop.as_deref())
                && same_optional_expr(step.as_deref(), b_step.as_deref())
        }
        (Unary { op, expr }, Unary { op: b_op, expr: b }) => op == b_op && same_expr(expr, b),
        (
            Binary { op, left, right },
            Binary {
                op: b_op,
                left: b_left,
                right: b_right,
            },
        ) => op == b_op && same_expr(left, b_left) && same_expr(right, b_right),
        (
            Compare { expr, ops },
            Compare {
                expr: b,
                ops: b_ops,
            },
        ) => {
            same_expr(expr, b)
                && same_list(ops, b_ops, |(op, a), (b_op, b)| {
                    op == b_op && same_expr(a, b)
                })
        }
        (
            IfExpr {
                test,
                then,
                otherwise,
            },
            IfExpr {
                test: b_test,
                then: b_then,
                otherwise: b_otherwise,
            },
        ) => {
            same_expr(test, b_test)
                && same_expr(then, b_then)
                && same_optional_expr(otherwise.as_deref(), b_otherwise.as_deref())
        }
        (
            Filter { name, expr, args },
            Filter {
                name: b_name,
                expr: b,
                args: b_args,
            },
        ) => {
            name == b_name
                && same_optional_expr(expr.as_deref(), b.as_deref())
                && same_list(args, b_args, same_arg)
        }
        (
            Test { name, expr, args },
            Test {
                name: b_name,
                expr: b,
                args: b_args,
            },
        ) => name == b_name && same_expr(expr, b) && same_list(args, b_args, same_arg),
        (
            GetAttr { expr, name },
            GetAttr {
                expr: b,
                name: b_name,
            },
        ) => name == b_name && same_expr(expr, b),
        (
            GetItem { expr, subscript },
            GetItem {
                expr: b,
                subscript: b_subscript,
            },
        ) => same_expr(expr, b) && same_expr(subscript, b_subscript),
        (Call(a), Call(b)) => same_call(a, b),
        (List(a), List(b)) | (Tuple(a), Tuple(b)) => same_list(a, b, same_expr),
        (Map(a), Map(b)) => same_list(a, b, |(key, value), (b_key, b_value)| {
            same_expr(key, b_key) && same_expr(value, b_value)
        }),
        _ => false,
    }
}

fn same_stmt(a: &Stmt, b: &Stmt) -> bool {
    use Stmt::*;
    match (a, b) {
        (Emit(a), Emit(b)) | (Do(a), Do(b)) => same_expr(a, b),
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
                target: b_target,
                iter: b_iter,
                filter: b_filter,
                recursive: b_recursive,
                body: b_body,
                else_body: b_else,
                span: _,
            },
        ) => {
            recursive == b_recursive
                && same_target(target, b_target)
                && same_expr(iter, b_iter)
                && same_optional_expr(filter.as_ref(), b_filter.as_ref())
                && same_list(body, b_body, same_stmt)
                && same_list(else_body, b_else, same_stmt)
        }
        (
            If {
                cond,
                then,
                otherwise,
            },
            If {
                cond: b_cond,
                then: b_then,
                otherwise: b_else,
            },
        ) => {
            same_expr(cond, b_cond)
                && same_list(then, b_then, same_stmt)
                && same_list(otherwise, b_else, same_stmt)
        }
        (
            With { assignments, body },
            With {
                assignments: b_assignments,
                body: b_body,
            },
        ) => {
            same_list(
                assignments,
                b_assignments,
                |(target, expr), (b_target, b_expr)| {
                    same_target(target, b_target) && same_expr(expr, b_expr)
                },
            ) && same_list(body, b_body, same_stmt)
        }
        (
            Set { target, expr },
            Set {
                target: b_target,
                expr: b_expr,
            },
        ) => same_target(target, b_target) && same_expr(expr, b_expr),
        (
            SetBlock {
                target,
                filter,
                body,
            },
            SetBlock {
                target: b_target,
                filter: b_filter,
                body: b_body,
            },
        ) => {
            same_target(target, b_target)
                && same_optional_expr(filter.as_ref(), b_filter.as_ref())
                && same_list(body, b_body, same_stmt)
        }
        (
            FilterBlock { filter, body },
            FilterBlock {
                filter: b_filter,
                body: b_body,
            },
        ) => same_expr(filter, b_filter) && same_list(body, b_body, same_stmt),
        (Macro(a), Macro(b)) => same_named_macro(a, b),
        (
            CallBlock { call, caller },
            CallBlock {
                call: b_call,
                caller: b_caller,
            },
        ) => same_call(call, b_call) && same_named_macro(caller, b_caller),
        (Break, Break) | (Continue, Continue) => true,
        // AutoEscape and Unsupported omit parts of the source AST, so
        // separate definitions containing them cannot be equated here.
        _ => false,
    }
}

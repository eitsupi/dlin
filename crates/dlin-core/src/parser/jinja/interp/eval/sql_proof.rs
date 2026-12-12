//! An isolated replay of a model SQL output expression, with one fixed adapter
//! per trial. Only the ordinary evaluation commits dependency effects.

use super::*;
use crate::parser::jinja::interp::builtin_macros::{DispatchAdapter, dispatch_adapters};
use crate::parser::jinja::interp::ir::MacroDef;

pub(super) struct SqlProof {
    /// None checks the fallback for adapters outside the pinned inventory.
    pub(super) adapter: Option<&'static DispatchAdapter>,
    pub(super) used_adapter_choice: bool,
    pub(super) candidate_depth: usize,
}

impl Interp<'_> {
    pub(super) fn eval_sql_emit(&mut self, state: &mut State, expr: &Expr) -> Ev<AValue> {
        if self.proof_steps >= MAX_STEPS
            || !Self::proof_expression(expr)
            || matches!(expr.kind, ExprKind::Var(_) | ExprKind::Const(_))
        {
            return self.eval(state, expr);
        }
        let Some(before) = self.proof_snapshot(state) else {
            return self.eval(state, expr);
        };
        // Reasons from earlier expressions (including the same diagnostic at
        // a different execution of this expression) must remain intact.
        let previous = std::mem::take(&mut self.rec.reasons);
        let value = self.eval(state, expr);
        if value.is_ok()
            && self
                .rec
                .reasons
                .iter()
                .any(|r| matches!(r, DependencyReason::UnsupportedDispatch { .. }))
            && let Some(audited) = self.prove_sql_output(&before, expr)
        {
            self.rec
                .reasons
                .retain(|r| !matches!(r, DependencyReason::UnsupportedDispatch { .. }));
            self.rec.reasons.extend(audited);
        }
        let current = std::mem::replace(&mut self.rec.reasons, previous);
        self.rec.reasons.extend(current);
        value
    }

    fn proof_snapshot(&mut self, state: &State) -> Option<State> {
        let cost = state.snapshot_cost();
        if cost > MAX_STEPS.saturating_sub(self.proof_steps) {
            self.proof_steps = MAX_STEPS;
            return None;
        }
        self.proof_steps += cost;
        Some(state.clone())
    }

    fn prove_sql_output(&mut self, state: &State, expr: &Expr) -> Option<BTreeSet<Reason>> {
        let mut audited = BTreeSet::new();
        for adapter in std::iter::once(None).chain(dispatch_adapters().iter().map(Some)) {
            let mut snapshot = self.proof_snapshot(state)?;
            let mut trial = Interp::new(self.library, self.source, self.vars);
            trial.incremental = self.incremental;
            trial.template = self.template;
            trial.steps = self.proof_steps;
            trial.next_heap = self.next_heap;
            trial.record_config = false;
            trial.proof = Some(SqlProof {
                adapter,
                used_adapter_choice: false,
                candidate_depth: 0,
            });
            let result = trial.eval(&mut snapshot, expr);
            self.proof_steps = trial.steps;
            if !matches!(result, Ok(AValue::SqlFragment { dispatch: true }))
                || trial.rec.refs.iter().any(|r| !self.rec.refs.contains(r))
                || trial
                    .rec
                    .sources
                    .iter()
                    .any(|s| !self.rec.sources.contains(s))
                || trial
                    .rec
                    .reasons
                    .iter()
                    .any(|r| !matches!(r, DependencyReason::BundledMacro { .. }))
            {
                return None;
            }
            audited.extend(trial.rec.reasons);
        }
        Some(audited)
    }

    pub(super) fn proof_statement(stmt: &Stmt) -> bool {
        matches!(
            stmt,
            Stmt::Raw(_)
                | Stmt::Emit(_)
                | Stmt::If { .. }
                | Stmt::Set {
                    target: Target::Name(_),
                    ..
                }
                | Stmt::For {
                    target: Target::Name(_),
                    filter: None,
                    recursive: false,
                    ..
                }
        )
    }

    pub(super) fn proof_expression(expr: &Expr) -> bool {
        match &expr.kind {
            ExprKind::Var(_)
            | ExprKind::Const(_)
            | ExprKind::Call(_)
            | ExprKind::Unary { .. }
            | ExprKind::Binary { .. }
            | ExprKind::Compare { .. }
            | ExprKind::IfExpr { .. }
            | ExprKind::GetAttr { .. }
            | ExprKind::GetItem { .. }
            | ExprKind::List(_)
            | ExprKind::Tuple(_) => true,
            ExprKind::Test { name, args, .. } => name.as_ref() == "number" && args.is_empty(),
            _ => false,
        }
    }

    pub(super) fn proof_builtin(
        &self,
        builtin: Builtin,
        args: &[AValue],
        kwargs: &[(Arc<str>, AValue)],
    ) -> bool {
        match builtin {
            Builtin::Ref | Builtin::Source => {
                // Edges from argument evaluation are kept by the normal run.
                self.proof.as_ref().is_some_and(|p| p.candidate_depth == 0)
                    && self.var_frames.is_empty()
            }
            Builtin::Var => {
                matches!(args.first(), Some(AValue::Known(name)) if name.as_str().is_some())
                    && ((kwargs.is_empty() && args.len() <= 2)
                        || (args.len() == 1
                            && kwargs.len() == 1
                            && kwargs[0].0.as_ref() == "default"))
                    && !args
                        .iter()
                        .chain(kwargs.iter().map(|(_, value)| value))
                        .any(|value| {
                            matches!(value, AValue::SqlFragment { .. } | AValue::ProofDispatch(_))
                        })
            }
            Builtin::Return => args.len() == 1 && kwargs.is_empty(),
            Builtin::Dispatch => self.var_frames.is_empty(),
            Builtin::DbtMacro(_) | Builtin::DbtMacroImplementation(_) => true,
            _ => false,
        }
    }

    pub(super) fn proof_arguments(
        def: &MacroDef,
        args: &[AValue],
        kwargs: &[(Arc<str>, AValue)],
    ) -> bool {
        let Some(remaining) = def.params.get(args.len()..) else {
            return false;
        };
        kwargs.iter().enumerate().all(|(i, (key, _))| {
            remaining.contains(key) && !kwargs[..i].iter().any(|(previous, _)| previous == key)
        }) && remaining.iter().enumerate().all(|(i, param)| {
            def.default_for(args.len() + i).is_some() || kwargs.iter().any(|(key, _)| key == param)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sql_proof_charges_snapshots_even_without_dispatch() {
        let library = MacroLibrary::new(&[]);
        let source = "{% for i in range(40) %}{{ [i] }}{% endfor %}{{ ref('later') }}";
        let template =
            super::super::super::convert::parse_template(source, SourceId::Template).unwrap();
        let vars = HashMap::new();
        let mut evaluator = Interp::new(&library, source, &vars);
        evaluator.sql_model = true;
        evaluator.proof_steps = MAX_STEPS - 400;
        evaluator.run_template(&template.body).unwrap();
        assert_eq!(evaluator.proof_steps, MAX_STEPS);
        assert_eq!(evaluator.rec.refs[0].name, "later");
    }

    #[test]
    fn sql_output_proof_exhaustion_keeps_the_dispatch_reason() {
        let library = MacroLibrary::new(&[(
            "macros/candidates.sql".into(),
            r#"
{% macro default__choose() %}sum(id){% endmacro %}
{% macro bigquery__choose() %}max(id){% endmacro %}
"#
            .to_owned(),
        )])
        .with_resolution(
            &crate::parser::project::MacroResolution {
                root_namespace: "root".to_owned(),
                install_dir: None,
                dispatch_overrides: Default::default(),
            },
            false,
        );
        let source = r#"{{ adapter.dispatch('choose', 'root')() }} {{ ref('later') }}"#;
        let template =
            super::super::super::convert::parse_template(source, SourceId::Template).unwrap();
        let vars = HashMap::new();
        let mut evaluator = Interp::new(&library, source, &vars);
        evaluator.sql_model = true;
        // The ordinary call fits. Proving the candidate across the full
        // adapter set would consume more than the remaining budget.
        evaluator.proof_steps = MAX_STEPS - 20;
        evaluator.run_template(&template.body).unwrap();
        assert!(evaluator.proof_steps >= MAX_STEPS);
        assert!(evaluator.steps < MAX_STEPS);
        assert_eq!(evaluator.rec.refs.len(), 1);
        assert_eq!(evaluator.rec.refs[0].name, "later");
        assert!(
            evaluator
                .rec
                .reasons
                .iter()
                .any(|reason| matches!(reason, DependencyReason::UnsupportedDispatch { .. }))
        );
    }
}

//! The abstract interpreter.
//!
//! It follows a template like a render would, but only what can select a
//! dependency is modelled precisely: `ref`/`source`/`var`, conditions,
//! loops, macro calls and their return values. Everything dbt provides at
//! run time is an unknown value with a reason, and the reason is reported
//! only when such a value selects a dependency. It is not a reimplementation
//! of dbt.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use indexmap::IndexSet;
use minijinja::value::{Value, ValueKind};

use super::ir::{Arg, BinOp, Call, Expr, ExprKind, SourceId, Span, Stmt, Target, UnaryOp};
use super::known;
use super::library::MacroLibrary;
use super::value::{
    AValue, AcceptedCall, Builtin, Causes, Closure, ConfigBool, ContextObject, Heap, HeapId,
    HeapObj, MacroRef, Output, PathEnabled, Reason, Scope, Split, State, accepted_on_both,
    merge_states, merge_states_split, merge_value,
};
use crate::graph::dependency::{
    AnalysisLimit, DependencyFunction, DependencyReason, ExtractionSite, RuntimeValueSource,
    VarTemplateOrigin,
};
use crate::parser::sql::{RefCall, SourceCall, SqlConfig, normalize_version_str};

mod adopt;
use adopt::{SharedList, SharedMap};
mod builtins;
mod bundled;
mod calls;
mod expressions;
mod methods;
mod scan;
mod sql_proof;
mod statements;
mod var_template;

pub(crate) use scan::{StaticCalls, collect_set_literals};

const MAX_DEPTH: usize = 32;
pub(crate) const MAX_STEPS: u64 = 1_000_000;
const MAX_ITEMS: usize = 10_000;
const LOOP_ROUNDS: usize = 3;

/// Non-local exits of an evaluation.
#[derive(Debug)]
pub(crate) enum Signal {
    Return(AValue),
    /// `raise_compiler_error`: dbt stops rendering on this path.
    Abort,
    /// The work budget is exhausted.
    Budget,
    /// The current isolated trial cannot establish effect-free SQL output.
    ProofRejected,
}

type Ev<T> = Result<T, Signal>;

/// What happened to a ref or source call, for comparing extractors.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum DecisionOutcome {
    /// Recorded as a dependency. `conditional` when under an unknown
    /// condition.
    Accepted { conditional: bool },
    /// Not recorded because an argument is unknown or invalid.
    Rejected,
    /// In a branch whose condition is known to be false.
    SkippedKnownFalse,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Decision {
    pub(crate) function: DependencyFunction,
    pub(crate) reference: Option<RefCall>,
    pub(crate) source: Option<SourceCall>,
    /// String literals in the arguments, for matching a rejected call.
    pub(crate) literals: Vec<String>,
    pub(crate) line: u32,
    pub(crate) outcome: DecisionOutcome,
}

/// What an extraction recorded.
#[derive(Debug, Default)]
pub(crate) struct Recorder {
    /// In the order first called.
    pub(crate) refs: IndexSet<RefCall>,
    /// Where each of `refs` was first called, by index.
    pub(crate) ref_sites: Vec<ExtractionSite>,
    /// The `refs` called where the path of the first rendering has no
    /// condition, so that every path that continues calls them.
    pub(crate) unconditional_refs: IndexSet<RefCall>,
    /// In the order first called.
    pub(crate) sources: IndexSet<SourceCall>,
    /// Where each of `sources` was first called, by index.
    pub(crate) source_sites: Vec<ExtractionSite>,
    pub(crate) config: SqlConfig,
    pub(crate) reasons: BTreeSet<Reason>,
    /// In the order first made. The two passes make the same ones again.
    pub(crate) decisions: IndexSet<Decision>,
    /// Whether `materialized` was set to a value that is not known.
    pub(crate) materialized_unknown: bool,
    /// The conditions of the paths a `config()` call stopped, when one did.
    pub(crate) enabled_stops: Option<Causes>,
}

impl Recorder {
    fn add_ref(&mut self, call: RefCall, at: ExtractionSite) {
        if self.refs.insert(call) {
            self.ref_sites.push(at);
        }
    }

    fn add_source(&mut self, call: SourceCall, at: ExtractionSite) {
        if self.sources.insert(call) {
            self.source_sites.push(at);
        }
    }

    fn add_causes(&mut self, causes: &Causes) {
        self.reasons.extend(causes.iter().cloned());
    }
}

/// The paths that reach the end of a template.
pub(crate) struct TemplateEnd {
    /// Their `enabled` config.
    pub(crate) enabled: PathEnabled,
    /// The calls accepted on every one of them.
    pub(crate) accepted: Arc<HashSet<AcceptedCall>>,
}

/// The exits of a block of statements.
#[derive(Debug, Default)]
struct Flow {
    normal: Option<State>,
    ret: Option<(State, AValue)>,
    brk: Option<State>,
    cont: Option<State>,
}

impl Flow {
    fn normal(state: State) -> Self {
        Flow {
            normal: Some(state),
            ..Flow::default()
        }
    }
}

fn merge_opt(a: Option<State>, b: Option<State>, fallback: &Causes) -> Option<State> {
    merge_opt_split(
        a,
        b,
        Split {
            base: None,
            fallback,
        },
    )
}

fn merge_opt_split(a: Option<State>, b: Option<State>, split: Split<'_>) -> Option<State> {
    match (a, b) {
        (Some(x), Some(y)) => Some(merge_states_split(x, y, split)),
        (x, None) => x,
        (None, y) => y,
    }
}

fn merge_ret(
    a: Option<(State, AValue)>,
    b: Option<(State, AValue)>,
    fallback: &Causes,
) -> Option<(State, AValue)> {
    merge_ret_split(
        a,
        b,
        Split {
            base: None,
            fallback,
        },
    )
}

fn merge_ret_split(
    a: Option<(State, AValue)>,
    b: Option<(State, AValue)>,
    split: Split<'_>,
) -> Option<(State, AValue)> {
    match (a, b) {
        (Some((sa, va)), Some((sb, vb))) => {
            let causes = split.causes(&sa.path, &sb.path);
            let value = merge_value(&va, &vb, &causes);
            Some((merge_states_split(sa, sb, split), value))
        }
        (x, None) => x,
        (None, y) => y,
    }
}

fn merge_flows_split(a: Flow, b: Flow, split: Split<'_>) -> Flow {
    Flow {
        normal: merge_opt_split(a.normal, b.normal, split),
        ret: merge_ret_split(a.ret, b.ret, split),
        brk: merge_opt_split(a.brk, b.brk, split),
        cont: merge_opt_split(a.cont, b.cont, split),
    }
}

/// The truthiness of a value, or why it is unknown.
enum Truth {
    Known(bool),
    Unknown(Causes),
}

pub(crate) struct Interp<'a> {
    library: &'a MacroLibrary,
    source: &'a str,
    vars: &'a HashMap<String, serde_json::Value>,
    pub(crate) incremental: bool,
    pub(crate) sql_model: bool,
    proof: Option<sql_proof::SqlProof>,
    pub(crate) steps: u64,
    /// Optional trials share one model-wide allowance, independent of extraction.
    proof_steps: u64,
    depth: usize,
    var_frames: Vec<var_template::VarFrame>,
    var_template_tokens: usize,
    /// The location captured before unwinding a var() template on budget exhaustion.
    pub(crate) budget_site: Option<ExtractionSite>,
    /// The call in the template that entered the current macro chain.
    root_call: Option<Span>,
    /// The last expression evaluated, for reporting where the budget ran out.
    pub(crate) current: Option<Span>,
    next_heap: HeapId,
    /// The template body, for explaining rejected computed names.
    pub(crate) template: Option<&'a [Stmt]>,
    template_literals: Option<HashMap<Arc<str>, Vec<String>>>,
    /// The template's scopes when the current call chain was entered.
    root_scopes: Vec<Scope>,
    pub(crate) rec: Recorder,
    /// Whether `config()` may still set values (only on the first pass).
    pub(crate) record_config: bool,
    /// The model's `enabled` before its SQL is rendered, when the `enabled`
    /// of its `config()` calls is evaluated.
    pub(crate) enabled_base: Option<ConfigBool>,
    /// Whether `env_var()` takes its default. Otherwise a variable is
    /// unknown even with a default, for judging what holds in every
    /// environment.
    pub(crate) env_defaults: bool,
    /// Whether `env_var()` took a default, so that the rendering may
    /// differ in another environment.
    pub(crate) env_default_used: bool,
    /// Whether a `config()` call whose `enabled` is false continues
    /// rendering, for finding the dependencies after it.
    pub(crate) ignore_stops: bool,
    /// Whether the code evaluated may not run even where the path has no
    /// condition, as the loop filter for a later item.
    maybe_skipped: bool,
}

impl<'a> Interp<'a> {
    pub(crate) fn new(
        library: &'a MacroLibrary,
        source: &'a str,
        vars: &'a HashMap<String, serde_json::Value>,
    ) -> Self {
        Interp {
            library,
            source,
            vars,
            incremental: false,
            sql_model: false,
            proof: None,
            steps: 0,
            proof_steps: 0,
            depth: 0,
            var_frames: Vec::new(),
            var_template_tokens: 0,
            budget_site: None,
            root_call: None,
            current: None,
            next_heap: 0,
            template: None,
            template_literals: None,
            root_scopes: Vec::new(),
            rec: Recorder::default(),
            record_config: true,
            enabled_base: None,
            env_defaults: true,
            env_default_used: false,
            ignore_stops: false,
            maybe_skipped: false,
        }
    }

    /// Evaluate a template for its value: the value of its expression when
    /// `single`, a template that is one `{{ expression }}`, or else the
    /// string it renders. `Err(None)` when it does not render.
    pub(crate) fn evaluate_value(
        &mut self,
        body: &'a [Stmt],
        single: bool,
    ) -> Result<Value, Option<Causes>> {
        let mut state = State::new(
            vec![Scope::new()],
            Heap::default(),
            Output::Known(String::new()),
            Causes::default(),
        );
        let span = Span::default_for_template();
        let value = match body {
            [Stmt::Emit(expr)] if single => self.eval(&mut state, expr),
            _ => self
                .exec_block(state.take(), body)
                .and_then(|flow| match flow.normal {
                    Some(end) => {
                        state = end;
                        let out = std::mem::replace(&mut state.out, Output::Discard);
                        Ok(match out {
                            // A rendered string is data, not markup.
                            Output::Known(text) => AValue::Known(Value::from(text)),
                            out => out.into_value(),
                        })
                    }
                    None => Err(Signal::Abort),
                }),
        };
        match value {
            Ok(value) => self.freeze(&state, &value, span).map_err(Some),
            Err(_) => Err(None),
        }
    }

    // ----- sites and reasons -------------------------------------------

    /// The location to report for something at `span`: the span itself in
    /// the template body, or the call that entered the macro chain.
    pub(crate) fn site(&self, span: Span) -> ExtractionSite {
        let span = self.root_call.unwrap_or(span);
        if let Some(outer) = self.var_frames.first() {
            return ExtractionSite {
                line: outer.call_line,
                expr: None,
                var_template: Some(VarTemplateOrigin {
                    names: self
                        .var_frames
                        .iter()
                        .map(|frame| frame.name.clone())
                        .collect(),
                    line: (span.source == SourceId::VarTemplate && span.line != 0)
                        .then_some(span.line),
                }),
            };
        }
        if span.source != SourceId::Template {
            return ExtractionSite::default();
        }
        let expr = self
            .source
            .get(span.start as usize..span.end as usize)
            .map(str::to_string);
        ExtractionSite {
            line: Some(span.line),
            expr,
            var_template: None,
        }
    }

    fn unsupported(&self, construct: impl Into<String>, span: Span) -> Causes {
        Causes::one(DependencyReason::UnsupportedJinjaConstruct {
            construct: construct.into(),
            at: self.site(span),
        })
    }

    fn runtime(&self, source: RuntimeValueSource, name: Option<String>, span: Span) -> Causes {
        Causes::one(DependencyReason::RuntimeValueUnknown {
            source,
            name,
            at: self.site(span),
        })
    }

    fn context_causes(&self, object: &ContextObject, span: Span) -> Causes {
        let source = match object.root {
            "target" => RuntimeValueSource::TargetAttribute,
            "adapter" => RuntimeValueSource::AdapterCall,
            _ => RuntimeValueSource::ContextObject,
        };
        self.runtime(source, Some(object.path.to_string()), span)
    }

    fn relation_causes(&self, name: Option<&str>, span: Span) -> Causes {
        self.runtime(
            RuntimeValueSource::RelationAttribute,
            name.map(str::to_string),
            span,
        )
    }

    /// Record reasons that select a dependency, together with the
    /// conditions of the current path.
    fn record_used(&mut self, st: &State, causes: &Causes) {
        self.rec.add_causes(causes);
        self.rec.add_causes(&st.path);
    }

    /// Code the analysis did not follow may have called `config()`. A
    /// model is not left out for a value such code may have changed: a
    /// false `enabled` becomes unknown. Assuming that it does not disable
    /// the model keeps the `enabled` of most models known, since such code
    /// is common (macros of packages not installed, adapter dispatch) and
    /// rarely calls `config()`. Only a model's `enabled` is evaluated.
    fn may_set_enabled(&self, st: &mut State, causes: &Causes) {
        if self.enabled_base.is_some() {
            st.enabled.may_enable(causes);
        }
    }

    fn tick(&mut self, span: Option<Span>) -> Ev<()> {
        self.charge(1, span)
    }

    fn charge(&mut self, steps: u64, span: Option<Span>) -> Ev<()> {
        self.steps += steps;
        if span.is_some() {
            self.current = span;
        }
        if self.steps > MAX_STEPS {
            return Err(Signal::Budget);
        }
        Ok(())
    }

    fn alloc(&mut self, st: &mut State, obj: HeapObj) -> AValue {
        let id = self.next_heap;
        self.next_heap += 1;
        st.heap.insert(id, obj);
        AValue::Heap(id)
    }
}

/// Whether an unknown value may be a macro or another callable, rather
/// than data.
fn may_be_callable(causes: &Causes) -> bool {
    causes.iter().any(|reason| {
        !matches!(
            reason,
            DependencyReason::RuntimeValueUnknown { .. }
                | DependencyReason::UnresolvedVar { .. }
                | DependencyReason::CyclicVarTemplate { .. }
                | DependencyReason::UnresolvedRef { .. }
                | DependencyReason::UnresolvedSource { .. }
                | DependencyReason::InvalidDependencyCall { .. }
        )
    })
}

/// The variables a macro defined here can read: only the names it uses, so
/// that defining many macros does not copy the scope each time.
fn capture(st: &State, names: &[Arc<str>]) -> Arc<Scope> {
    Arc::new(
        names
            .iter()
            .filter_map(|name| st.lookup(name).map(|value| (name.clone(), value.clone())))
            .collect(),
    )
}

fn pop_scope(flow: &mut Flow) {
    for state in [&mut flow.normal, &mut flow.brk, &mut flow.cont]
        .into_iter()
        .flatten()
    {
        state.scopes.pop();
    }
    if let Some((state, _)) = &mut flow.ret {
        state.scopes.pop();
    }
}

/// Make everything that differs from `entry` unknown.
fn widen(entry: &State, state: State, causes: &Causes) -> State {
    let mut state = state;
    for (index, scope) in state.scopes.iter_mut().enumerate() {
        for (name, value) in scope.iter_mut() {
            let unchanged = entry
                .scopes
                .get(index)
                .and_then(|s| s.get(name))
                .is_some_and(|before| before.same(value));
            if !unchanged {
                let merged = match value {
                    AValue::Unknown(c) | AValue::UnknownString(c) => c.union(causes),
                    _ => causes.clone(),
                };
                *value = AValue::Unknown(merged);
            }
        }
    }
    let ids: Vec<HeapId> = state.heap.keys().copied().collect();
    for id in ids {
        let changed = match (entry.heap.get(&id), state.heap.get(&id)) {
            (Some(before), Some(after)) => {
                !entry.heap.shares(&state.heap, &id)
                    && !matches!((before, after), (HeapObj::Clobbered(a), HeapObj::Clobbered(b)) if a == b)
                    && format!("{before:?}") != format!("{after:?}")
            }
            _ => true,
        };
        if changed {
            state.heap.insert(id, HeapObj::Clobbered(causes.clone()));
        }
    }
    if let Output::Known(_) = state.out {
        state.out = Output::Unknown(causes.clone());
    }
    state
}

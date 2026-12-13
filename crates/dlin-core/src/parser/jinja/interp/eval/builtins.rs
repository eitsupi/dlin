//! Dependency registration and dbt built-in functions.

use super::*;

/// Prefix dbt reserves for secret environment variables, which it only
/// allows in profiles and packages.
const SECRET_ENV_PREFIX: &str = "DBT_ENV_SECRET";

impl<'a> Interp<'a> {
    pub(super) fn string_arg(
        &self,
        st: &State,
        value: &AValue,
        span: Span,
    ) -> Result<Option<String>, Causes> {
        match self.freeze(st, value, span)? {
            value if value.kind() == ValueKind::String => Ok(value.as_str().map(str::to_string)),
            _ => Ok(None),
        }
    }

    pub(super) fn reject(
        &mut self,
        st: &State,
        function: DependencyFunction,
        causes: Causes,
        call: &Call,
    ) {
        self.record_used(st, &causes);
        let mut found = StaticCalls::default();
        let mut names = Vec::new();
        for arg in &call.args {
            found.literals(arg.expr());
        }
        super::super::ir::collect_names(
            &[],
            &call
                .args
                .iter()
                .map(|a| a.expr().clone())
                .collect::<Vec<_>>(),
            &mut names,
        );
        if !names.is_empty() {
            let library = self.library;
            let template_literals = self.template_set_literals();
            for name in &names {
                if let Some(literals) = template_literals.get(name.as_ref()) {
                    found.strings.extend(literals.iter().cloned());
                }
                if let Some(literals) = library.set_literals.get(name.as_ref()) {
                    found.strings.extend(literals.iter().cloned());
                }
            }
        }
        self.rec.decisions.insert(Decision {
            function,
            reference: None,
            source: None,
            literals: found.strings,
            line: call.span.line,
            outcome: DecisionOutcome::Rejected,
        });
    }

    /// String literals assigned to each variable in the template, computed
    /// on the first rejection.
    pub(super) fn template_set_literals(&mut self) -> &HashMap<Arc<str>, Vec<String>> {
        if self.template_literals.is_none() {
            let mut literals = HashMap::new();
            if let Some(body) = self.template {
                collect_set_literals(body, &mut literals);
            }
            self.template_literals = Some(literals);
        }
        self.template_literals.as_ref().expect("initialised above")
    }

    pub(super) fn invalid(&self, function: DependencyFunction, span: Span) -> Causes {
        Causes::one(DependencyReason::InvalidDependencyCall {
            function,
            at: self.site(span),
        })
    }

    pub(super) fn builtin(
        &mut self,
        st: &mut State,
        builtin: Builtin,
        args: Vec<AValue>,
        kwargs: Vec<(Arc<str>, AValue)>,
        call: &Call,
    ) -> Ev<AValue> {
        let span = call.span;
        if self.proof.is_some() && !self.proof_builtin(builtin, &args, &kwargs) {
            return Err(Signal::ProofRejected);
        }
        // A var template can recursively call var up to the interpreter's
        // depth limit. Keep the large builtin match off that recursive path.
        if !matches!(builtin, Builtin::Var) {
            return self.other_builtin(st, builtin, args, kwargs, call);
        }

        let Some(name) = args.first() else {
            return Ok(AValue::undefined());
        };
        let name = match self.string_arg(st, name, span) {
            Ok(Some(name)) => name,
            Ok(None) => return Ok(AValue::undefined()),
            Err(causes) => return Ok(AValue::Unknown(causes)),
        };
        let configured = self.vars.get(&name);
        let value = if let Some(value) = configured {
            // Each call gets a new copy of the configured value.
            let value = Value::from(minijinja::value::Serde(value));
            self.adopt_result(st, value, span)
        } else if let Some(default) = args.get(1).or_else(|| {
            kwargs
                .iter()
                .find(|(key, _)| key.as_ref() == "default")
                .map(|(_, v)| v)
        }) {
            default.clone()
        } else {
            return Ok(AValue::Unknown(Causes::one(
                DependencyReason::UnresolvedVar {
                    name: Some(name),
                    at: self.site(span),
                },
            )));
        };
        if let AValue::Known(value) = &value
            && let Some(text) = value.as_str()
            && ["{{", "{%", "{#"]
                .iter()
                .any(|marker| text.contains(marker))
        {
            return self.render_var_template(st, name, text, configured.is_some(), span);
        }
        Ok(value)
    }

    fn other_builtin(
        &mut self,
        st: &mut State,
        builtin: Builtin,
        args: Vec<AValue>,
        kwargs: Vec<(Arc<str>, AValue)>,
        call: &Call,
    ) -> Ev<AValue> {
        let span = call.span;
        let kwarg = |name: &str| {
            kwargs
                .iter()
                .find(|(k, _)| k.as_ref() == name)
                .map(|(_, v)| v)
        };
        match builtin {
            Builtin::Ref => {
                let function = DependencyFunction::Ref;
                if args.is_empty() || args.len() > 2 {
                    let causes = self.invalid(function, span);
                    self.reject(st, function, causes, call);
                    return Ok(AValue::Relation);
                }
                let mut parts = Vec::new();
                let mut unknown: Option<Causes> = None;
                let mut invalid = false;
                for value in &args {
                    match self.string_arg(st, value, span) {
                        Ok(Some(text)) => parts.push(text),
                        Ok(None) => invalid = true,
                        Err(causes) => {
                            unknown = Some(unknown.map_or(causes.clone(), |c| c.union(&causes)))
                        }
                    }
                }
                for (key, value) in &kwargs {
                    match self.freeze(st, value, span) {
                        // An unknown `**kwargs` may supply any keyword.
                        Err(causes)
                            if key.as_ref() == "**"
                                || matches!(
                                    value,
                                    AValue::Unknown(_) | AValue::UnknownString(_)
                                ) =>
                        {
                            unknown = Some(unknown.map_or(causes.clone(), |c| c.union(&causes)))
                        }
                        _ if !matches!(key.as_ref(), "version" | "v") => invalid = true,
                        _ => {}
                    }
                }
                let version = match kwarg("version").or_else(|| kwarg("v")) {
                    None => None,
                    Some(value) => match self.freeze(st, value, span) {
                        Ok(v) if v.kind() == ValueKind::Number => Some(v.to_string()),
                        Ok(v) if v.kind() == ValueKind::String => {
                            v.as_str().map(normalize_version_str)
                        }
                        Ok(v) if v.is_none() => None,
                        Ok(_) => {
                            invalid = true;
                            None
                        }
                        Err(causes) => {
                            unknown = Some(unknown.map_or(causes.clone(), |c| c.union(&causes)));
                            None
                        }
                    },
                };
                if let Some(causes) = unknown {
                    self.reject(st, function, causes, call);
                } else if invalid {
                    let causes = self.invalid(function, span);
                    self.reject(st, function, causes, call);
                } else {
                    let (package, name) = match parts.len() {
                        1 => (None, parts.remove(0)),
                        _ => {
                            let name = parts.remove(1);
                            (Some(parts.remove(0)), name)
                        }
                    };
                    let reference = RefCall {
                        package,
                        name,
                        version,
                    };
                    self.accept(st, Some(reference), None, span);
                }
                Ok(AValue::Relation)
            }
            Builtin::Source => {
                let function = DependencyFunction::Source;
                if args.len() != 2 || !kwargs.is_empty() {
                    let causes = kwargs
                        .iter()
                        .filter_map(|(_, value)| value.causes().cloned())
                        .reduce(|a, b| a.union(&b))
                        .unwrap_or_else(|| self.invalid(function, span));
                    self.reject(st, function, causes, call);
                    return Ok(AValue::Relation);
                }
                match (
                    self.string_arg(st, &args[0], span),
                    self.string_arg(st, &args[1], span),
                ) {
                    (Ok(Some(source_name)), Ok(Some(table_name))) => {
                        self.accept(
                            st,
                            None,
                            Some(SourceCall {
                                source_name,
                                table_name,
                            }),
                            span,
                        );
                    }
                    (Err(a), Err(b)) => self.reject(st, function, a.union(&b), call),
                    (Err(causes), _) | (_, Err(causes)) => self.reject(st, function, causes, call),
                    _ => {
                        let causes = self.invalid(function, span);
                        self.reject(st, function, causes, call);
                    }
                }
                Ok(AValue::Relation)
            }
            Builtin::Var => unreachable!("var templates are evaluated before other builtins"),
            Builtin::EnvVar => {
                // The environment is never read, so the result does not depend
                // on the machine: a default is taken like `var()`'s, and a
                // variable without one stays unknown. What must hold in every
                // environment, such as whether a model is disabled, is judged
                // without the default.
                let Some(name) = args.first() else {
                    return Ok(AValue::undefined());
                };
                let name = match self.string_arg(st, name, span) {
                    Ok(Some(name)) => name,
                    Ok(None) => return Ok(AValue::undefined()),
                    Err(causes) => return Ok(AValue::Unknown(causes)),
                };
                // dbt refuses secret variables outside profiles and packages,
                // so their defaults do not stand for a value dbt would use.
                if self.env_defaults
                    && !name.starts_with(SECRET_ENV_PREFIX)
                    && let Some(default) = args.get(1).or_else(|| kwarg("default"))
                {
                    self.env_default_used = true;
                    return Ok(default.clone());
                }
                Ok(AValue::Unknown(self.runtime(
                    RuntimeValueSource::EnvVar,
                    Some(name),
                    span,
                )))
            }
            Builtin::Config => {
                if self.record_config {
                    let conditional = !st.path.is_empty();
                    if let Some(value) = kwarg("materialized") {
                        let materialized = self.string_arg(st, value, span).ok().flatten();
                        // A later call overrides an earlier one. A value set
                        // on an unknown path is only kept when it is the value
                        // already in place.
                        if !conditional {
                            self.rec.materialized_unknown = materialized.is_none();
                            self.rec.config.materialized = materialized;
                        } else if materialized.is_none()
                            || materialized != self.rec.config.materialized
                        {
                            self.rec.materialized_unknown = true;
                            self.rec.config.materialized = None;
                        }
                    }
                    // Tags accumulate. Tags set on an unknown path are left
                    // out rather than claimed.
                    if !conditional
                        && let Some(value) = kwarg("tags")
                        && let Ok(tags) = self.freeze(st, value, span)
                    {
                        let tags: Vec<String> = match tags.as_str() {
                            Some(tag) => vec![tag.to_string()],
                            None => tags
                                .try_iter()
                                .map(|iter| iter.map(|tag| tag.to_string()).collect())
                                .unwrap_or_default(),
                        };
                        for tag in tags {
                            if !self.rec.config.tags.contains(&tag) {
                                self.rec.config.tags.push(tag);
                            }
                        }
                    }
                }
                if self.enabled_base.is_some() {
                    self.config_enabled(st, &args, &kwargs, span)?;
                }
                Ok(AValue::Known(Value::from("")))
            }
            Builtin::ConfigGet => {
                let name = args
                    .first()
                    .and_then(|value| self.string_arg(st, value, span).ok().flatten());
                Ok(AValue::Unknown(self.runtime(
                    RuntimeValueSource::ConfigValue,
                    name,
                    span,
                )))
            }
            Builtin::IsIncremental => Ok(AValue::Known(Value::from(self.incremental))),
            Builtin::Return => Err(Signal::Return(
                args.into_iter().next().unwrap_or_else(AValue::none),
            )),
            Builtin::Noop | Builtin::Statement => Ok(AValue::Known(Value::from(""))),
            Builtin::RunQuery => Ok(AValue::Unknown(self.runtime(
                RuntimeValueSource::RunQuery,
                None,
                span,
            ))),
            Builtin::LoadResult => Ok(AValue::Unknown(self.runtime(
                RuntimeValueSource::Statement,
                None,
                span,
            ))),
            Builtin::Namespace => {
                let mut attrs = BTreeMap::new();
                if let Some(AValue::Heap(id)) = args.first()
                    && let Some(HeapObj::Map(entries)) = st.heap.get(id)
                {
                    for (key, value) in entries {
                        if let Some(key) = key.as_str() {
                            attrs.insert(Arc::from(key), value.clone());
                        }
                    }
                }
                for (key, value) in kwargs {
                    attrs.insert(key, value);
                }
                Ok(self.alloc(st, HeapObj::Namespace(attrs)))
            }
            Builtin::Minijinja("dict")
                if let Some(entries) = self.dict_entries(st, &args, &kwargs) =>
            {
                // A new dict with the entries in order, as in Fusion: a
                // mapping argument first, then the keywords.
                Ok(self.alloc(st, HeapObj::Map(entries)))
            }
            Builtin::Minijinja(name) => {
                let mut values = match self.freeze_all_shared(st, &args, span) {
                    Ok(values) => values,
                    Err(causes) => return Ok(AValue::Unknown(causes)),
                };
                if !kwargs.is_empty() {
                    let mut pairs = Vec::new();
                    for (key, value) in &kwargs {
                        match self.freeze_shared(st, value, span) {
                            Ok(value) if key.as_ref() != "**" => {
                                pairs.push((key.to_string(), value))
                            }
                            Ok(_) => {
                                return Ok(AValue::Unknown(self.unsupported("**kwargs", span)));
                            }
                            Err(causes) => return Ok(AValue::Unknown(causes)),
                        }
                    }
                    values.push(Value::from(minijinja::value::Kwargs::from_iter(pairs)));
                }
                match Ok::<_, Causes>(values) {
                    Ok(values) => Ok(match known::call_global(name, &values) {
                        // `range()` is an iterable, not a list.
                        Ok(value) if name == "range" => AValue::Known(value),
                        Ok(value) => self.adopt_result(st, value, span),
                        Err(_) => {
                            AValue::Unknown(self.unsupported(format!("function:{name}"), span))
                        }
                    }),
                    Err(causes) => Ok(AValue::Unknown(causes)),
                }
            }
            Builtin::Unmodelled(name) => Ok(AValue::Unknown(
                self.unsupported(format!("function:{name}"), span),
            )),
            Builtin::Dispatch => {
                let name = args
                    .first()
                    .or_else(|| kwarg("macro_name"))
                    .and_then(|value| self.string_arg(st, value, span).ok().flatten());
                let namespace = kwarg("macro_namespace")
                    .or_else(|| args.get(1))
                    .and_then(|value| self.string_arg(st, value, span).ok().flatten());
                // Reject duplicate, unknown, or excess arguments before resolving dispatch.
                if let (Some(name), Some(namespace)) = (&name, &namespace)
                    && args.len() <= 2
                    && args.len() + kwargs.len() == 2
                    && kwargs
                        .iter()
                        .all(|(key, _)| matches!(key.as_ref(), "macro_name" | "macro_namespace"))
                    && (args.is_empty() || kwarg("macro_name").is_none())
                    && (args.len() < 2 || kwarg("macro_namespace").is_none())
                    && let Some(callee) = self.resolve_dispatch(name, namespace, span)
                {
                    return Ok(callee);
                }
                let causes = Causes::one(DependencyReason::UnsupportedDispatch {
                    name,
                    namespace,
                    at: self.site(span),
                });
                self.record_used(st, &causes);
                Ok(AValue::Unknown(causes))
            }
            Builtin::RaiseCompilerError => Err(Signal::Abort),
            Builtin::DbtMacro(name) | Builtin::DbtMacroImplementation(name) => {
                let keywords: Vec<&str> = kwargs.iter().map(|(key, _)| key.as_ref()).collect();
                let wrapper = matches!(builtin, Builtin::DbtMacro(_));
                let Some(entry) = super::super::builtin_macros::lookup(name).filter(|entry| {
                    if wrapper {
                        entry.binds(args.len(), &keywords)
                    } else {
                        entry.binds_implementations(args.len(), &keywords)
                    }
                }) else {
                    let causes = self.unsupported(format!("arguments of dbt.{name}"), span);
                    self.record_used(st, &causes);
                    self.may_set_enabled(st, &causes);
                    return Ok(AValue::Unknown(causes));
                };
                // Wrappers forward positional arguments. Normalize direct
                // calls too, after checking every implementation signature.
                let mut keywords: Vec<_> = kwargs.into_iter().collect();
                let mut positional = args;
                for param in &entry.params[positional.len()..] {
                    if let Some(index) = keywords.iter().position(|(key, _)| key.as_ref() == *param)
                    {
                        positional.push(keywords.remove(index).1);
                    }
                }
                if wrapper {
                    return match self.resolve_dispatch(name, "dbt", span) {
                        Some(callee) => {
                            self.call_value(st, callee, positional, Vec::new(), None, call)
                        }
                        None => {
                            let causes = Causes::one(DependencyReason::UnsupportedDispatch {
                                name: Some(name.to_string()),
                                namespace: Some("dbt".to_string()),
                                at: self.site(span),
                            });
                            self.record_used(st, &causes);
                            self.may_set_enabled(st, &causes);
                            Ok(AValue::Unknown(causes))
                        }
                    };
                }
                if !self.bundled_calls_resolve(st, name, &positional, span)? {
                    // An implementation may call a project macro, so the
                    // audit does not apply: the call stays unanalysed.
                    if self.proof.is_some() {
                        return Err(Signal::ProofRejected);
                    }
                    let causes = Causes::one(DependencyReason::UnsupportedMacroNamespace {
                        namespace: "dbt".to_owned(),
                        macro_name: name.to_owned(),
                        at: self.site(span),
                    });
                    self.record_used(st, &causes);
                    self.may_set_enabled(st, &causes);
                    return Ok(AValue::Unknown(causes));
                }
                // An audited implementation renders its arguments into a
                // SQL fragment that depends on the adapter. Reaching it is a
                // reason of its own, since the audit holds for one revision
                // of dbt Fusion only. The conditions of the path are not
                // recorded with it: they select no dependency here.
                self.rec.add_causes(&self.bundled_macro_cause(name, span));
                let values = positional;
                if self.proof.is_some() {
                    if values.iter().any(|value| {
                        !matches!(value, AValue::SqlFragment { .. })
                            && self.freeze(st, value, span).is_err()
                    }) {
                        return Err(Signal::ProofRejected);
                    }
                    let dispatch = values
                        .iter()
                        .any(|value| matches!(value, AValue::SqlFragment { dispatch: true }));
                    return Ok(AValue::SqlFragment { dispatch });
                }
                let own = self.runtime(
                    RuntimeValueSource::ContextObject,
                    Some(format!("dbt.{name}")),
                    span,
                );
                Ok(AValue::UnknownString(
                    match self.freeze_all_shared(st, &values, span) {
                        Ok(_) => own,
                        Err(causes) => own.union(&causes),
                    },
                ))
            }
        }
    }

    fn resolve_dispatch(&mut self, name: &str, namespace: &str, span: Span) -> Option<AValue> {
        let resolution = if let Some(common) = self.library.dispatch(name, namespace) {
            common
        } else {
            // A custom adapter can inherit several prefixes. Checking one fixed
            // adapter per trial cannot establish correlations between choices.
            let proof = self.proof.as_mut()?;
            if proof.used_adapter_choice {
                return None;
            }
            proof.used_adapter_choice = true;
            self.library.dispatch_on(proof.adapter, name, namespace)?
        };
        let mut callee = resolution.callee;
        if resolution.assumes_bundled_absence
            && let AValue::Macro(target) = &mut callee
        {
            target.dispatch_assumptions =
                Some(Causes::one(DependencyReason::BundledDispatchAssumption {
                    namespace: "dbt".to_owned(),
                    macro_name: name.to_owned(),
                    at: self.site(span),
                }));
        }
        // The audited dbt wrappers can also dispatch to project overrides.
        // Check those implementations under the same restrictions as explicit dispatch.
        Some(if self.proof.is_some() {
            AValue::ProofDispatch(Box::new(callee))
        } else {
            callee
        })
    }

    fn bundled_macro_cause(&self, name: &str, span: Span) -> Causes {
        Causes::one(DependencyReason::BundledMacro {
            namespace: "dbt".to_owned(),
            macro_name: name.to_owned(),
            at: self.site(span),
        })
    }

    pub(super) fn accept(
        &mut self,
        st: &mut State,
        reference: Option<RefCall>,
        source: Option<SourceCall>,
        span: Span,
    ) {
        let conditional = !st.path.is_empty();
        let (function, literals, call) = match (&reference, &source) {
            (Some(r), _) => (
                DependencyFunction::Ref,
                vec![r.name.clone()],
                AcceptedCall::Ref(r.clone()),
            ),
            (_, Some(s)) => (
                DependencyFunction::Source,
                vec![s.source_name.clone(), s.table_name.clone()],
                AcceptedCall::Source(s.clone()),
            ),
            _ => return,
        };
        // A call already accepted on every way here is a dependency whether
        // or not the conditions since hold. A proof trial keeps the
        // conditions, since only its reasons are compared.
        let accepted = self.proof.is_none() && st.accept_call(call);
        if !accepted {
            self.rec.add_causes(&st.path);
        }
        let at = self.site(span);
        if let Some(r) = &reference {
            // A call accepted before on this path may still sit under a
            // condition, so only the path tells that every path calls it.
            if self.record_config
                && self.proof.is_none()
                && !self.maybe_skipped
                && st.path.is_empty()
            {
                self.rec.unconditional_refs.insert(r.clone());
            }
            self.rec.add_ref(r.clone(), at.clone());
        }
        if let Some(s) = &source {
            self.rec.add_source(s.clone(), at);
        }
        self.rec.decisions.insert(Decision {
            function,
            reference,
            source,
            literals,
            line: span.line,
            outcome: DecisionOutcome::Accepted { conditional },
        });
    }
}

impl<'a> Interp<'a> {
    /// The entries of `dict(mapping, **kwargs)` when the mapping, if any, is
    /// a dict of the heap. `None` for any other form, which minijinja
    /// evaluates.
    fn dict_entries(
        &self,
        st: &State,
        args: &[AValue],
        kwargs: &[(Arc<str>, AValue)],
    ) -> Option<Vec<(Value, AValue)>> {
        let mut entries = match args {
            [] => Vec::new(),
            [AValue::Heap(id)] => match st.heap.get(id)? {
                HeapObj::Map(entries) => entries.clone(),
                _ => return None,
            },
            _ => return None,
        };
        for (key, value) in kwargs {
            if key.as_ref() == "**" {
                return None;
            }
            let key = Value::from(key.as_ref());
            match entries.iter_mut().find(|(k, _)| *k == key) {
                Some(entry) => entry.1 = value.clone(),
                None => entries.push((key, value.clone())),
            }
        }
        Some(entries)
    }

    /// Apply the `enabled` of a `config()` call to the path, as dbt Fusion
    /// does: the Jinja truth of the value decides whether rendering stops
    /// here, and the value converted to a boolean is what the call sets. A
    /// call without `enabled` sets the value from before rendering.
    fn config_enabled(
        &mut self,
        st: &mut State,
        args: &[AValue],
        kwargs: &[(Arc<str>, AValue)],
        span: Span,
    ) -> Ev<()> {
        let base = self.enabled_base.clone().unwrap_or(ConfigBool::Known(true));
        let given = kwargs
            .iter()
            .find(|(key, _)| key.as_ref() == "enabled")
            .map(|(_, value)| Ok(value.clone()))
            .or_else(|| {
                // `**kwargs` or a dict argument may hold it.
                let unknown = kwargs
                    .iter()
                    .find(|(key, _)| key.as_ref() == "**")
                    .and_then(|(_, value)| value.causes().cloned());
                if let Some(causes) = unknown {
                    return Some(Err(causes));
                }
                let dict = args.first()?;
                match self.freeze(st, dict, span) {
                    Ok(dict) => dict
                        .get_attr("enabled")
                        .ok()
                        .filter(|value| !value.is_undefined())
                        .map(|value| Ok(AValue::Known(value))),
                    Err(causes) => Some(Err(causes)),
                }
            });
        let (truth, value) = match given {
            None => match &base {
                ConfigBool::Known(value) => (Truth::Known(*value), base.clone()),
                ConfigBool::Unknown(causes) => (Truth::Unknown(causes.clone()), base.clone()),
            },
            Some(Err(causes)) => (Truth::Unknown(causes.clone()), ConfigBool::Unknown(causes)),
            Some(Ok(value)) => (
                self.truth(st, &value, span),
                self.config_bool(st, &value, span),
            ),
        };
        match truth {
            Truth::Known(false) if self.ignore_stops => {}
            Truth::Known(false) => {
                if self.record_config {
                    self.rec.enabled_stops = Some(match self.rec.enabled_stops.take() {
                        Some(stops) => stops.union(&st.path),
                        None => st.path.clone(),
                    });
                }
                return Err(Signal::Abort);
            }
            Truth::Known(true) => {}
            Truth::Unknown(causes) => {
                st.enabled.may_stop = Some(match st.enabled.may_stop.take() {
                    Some(stops) => stops.union(&causes),
                    None => causes,
                });
            }
        }
        st.enabled.value = value;
        Ok(())
    }

    /// A config value converted to a boolean as dbt Fusion does: a string
    /// is true when it is `true` in any case, and none is false.
    fn config_bool(&self, st: &State, value: &AValue, span: Span) -> ConfigBool {
        match self.freeze(st, value, span) {
            Ok(value) => match value.kind() {
                ValueKind::Bool => ConfigBool::Known(value.is_true()),
                ValueKind::String => ConfigBool::Known(
                    value
                        .as_str()
                        .is_some_and(|text| text.to_lowercase() == "true"),
                ),
                ValueKind::None | ValueKind::Undefined => ConfigBool::Known(false),
                _ => ConfigBool::Unknown(
                    self.unsupported("an enabled config that is not a boolean or a string", span),
                ),
            },
            Err(causes) => ConfigBool::Unknown(causes),
        }
    }
}

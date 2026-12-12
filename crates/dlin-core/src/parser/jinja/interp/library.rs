//! Project macros, parsed once per project and shared by every extraction.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use super::builtin_macros::{
    DispatchAdapter, audit_entry, dispatch_adapters, is_dispatch_internal_package,
};
use super::convert::parse_macro_file;
use super::ir::{MacroDef, SourceId, Stmt};
use super::value::{AValue, Builtin, Closure, MacroRef};
use crate::graph::dependency::PackageMacroFailure;
use crate::parser::project::MacroResolution;

#[derive(Debug)]
pub(crate) enum PackageLibrary {
    Installed(Box<MacroLibrary>),
    Missing,
    Incomplete,
    Ambiguous,
}

pub(super) enum NamespaceFailure {
    Unknown,
    MissingPackage,
    Unavailable(PackageMacroFailure),
}

pub(super) struct DispatchResolution {
    pub(super) callee: AValue,
    pub(super) assumes_bundled_absence: bool,
}

enum DispatchSearch<'a> {
    Qualified(Vec<&'a str>),
    Unqualified,
}

enum DispatchCandidate<'a> {
    Project {
        owner: &'a str,
        definition: &'a Arc<MacroDef>,
        assumes_bundled_absence: bool,
    },
    Internal {
        owner: &'static str,
        name: &'static str,
        // The existing audited dbt effect model applies to qualified lookup.
        catalog: Option<&'static str>,
    },
}

impl DispatchCandidate<'_> {
    fn audited_macro(&self) -> Option<&'static str> {
        if let Self::Internal {
            owner,
            name,
            catalog: Some(catalog),
        } = self
            && audit_entry(catalog)?.audited.contains(&(*owner, *name))
        {
            return Some(catalog);
        }
        None
    }

    fn equivalent_to(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Project {
                    owner, definition, ..
                },
                Self::Project {
                    owner: other_owner,
                    definition: other_definition,
                    ..
                },
            ) => {
                owner == other_owner
                    && (Arc::ptr_eq(definition, other_definition)
                        || definition.same_implementation(other_definition))
            }
            _ => self
                .audited_macro()
                .is_some_and(|name| other.audited_macro() == Some(name)),
        }
    }

    fn assumes_bundled_absence(&self) -> bool {
        matches!(
            self,
            Self::Project {
                assumes_bundled_absence: true,
                ..
            }
        )
    }

    fn into_value(self) -> Option<AValue> {
        match self {
            Self::Project { definition, .. } => Some(AValue::Macro(MacroRef {
                def: definition.clone(),
                closure: Closure::Project,
                dispatch_assumptions: None,
            })),
            internal => internal
                .audited_macro()
                .map(|name| AValue::Builtin(Builtin::DbtMacroImplementation(name))),
        }
    }
}

// A successful lookup with no implementation is distinct from a lookup
// blocked by an unknown or ambiguous earlier registration.
type DispatchOutcome<'a> = Result<Option<DispatchCandidate<'a>>, ()>;

/// The macros defined in the project's macro files.
#[derive(Debug, Default)]
pub(crate) struct MacroLibrary {
    /// Extra catalog edges for exercising audits through the real interpreter.
    #[cfg(test)]
    pub(super) test_calls: &'static [(&'static str, super::builtin_macros::BundledCall)],
    pub(crate) packages: HashMap<String, PackageLibrary>,
    pub(crate) package_namespaces_complete: bool,
    macros: HashMap<Arc<str>, Arc<MacroDef>>,
    duplicates: HashSet<Arc<str>>,
    resolution: Option<MacroResolution>,
    inventory_incomplete: bool,
    /// String literals of the expressions assigned to each variable name in
    /// macro bodies, for explaining rejected computed names.
    pub(crate) set_literals: HashMap<Arc<str>, Vec<String>>,
    /// Files that could not be parsed. Their macros are unknown.
    pub(crate) unparsed: Vec<PathBuf>,
}

impl MacroLibrary {
    /// Parse macro files. When several files define the same macro, the
    /// first in the given order is used.
    #[cfg(test)]
    pub(crate) fn new(files: &[(PathBuf, String)]) -> Self {
        Self::parse(files, 0)
    }

    pub(crate) fn parse(files: &[(PathBuf, String)], offset: usize) -> Self {
        let mut library = MacroLibrary::default();
        for (index, (path, source)) in files.iter().enumerate() {
            let id = SourceId::MacroFile(u32::try_from(index + offset).unwrap_or(u32::MAX));
            match parse_macro_file(source, id) {
                Ok(template) => {
                    super::eval::collect_set_literals(&template.body, &mut library.set_literals);
                    for stmt in template.body {
                        if let Stmt::Macro(def) = stmt {
                            match library.macros.entry(def.name.clone()) {
                                std::collections::hash_map::Entry::Vacant(entry) => {
                                    entry.insert(def);
                                }
                                std::collections::hash_map::Entry::Occupied(_) => {
                                    library.duplicates.insert(def.name.clone());
                                }
                            }
                        }
                    }
                }
                Err(_) => library.unparsed.push(path.clone()),
            }
        }
        library
    }

    pub(crate) fn with_resolution(
        mut self,
        resolution: &MacroResolution,
        inventory_incomplete: bool,
    ) -> Self {
        self.resolution = Some(resolution.clone());
        self.inventory_incomplete = inventory_incomplete || !self.unparsed.is_empty();
        self
    }

    pub(super) fn namespace_member(
        &self,
        namespace: &str,
        name: &str,
    ) -> Result<AValue, NamespaceFailure> {
        use NamespaceFailure::{MissingPackage, Unavailable, Unknown};
        if namespace == "dbt" {
            // `dbt.<name>` always names the bundled wrapper.
            return self
                .bundled(name)
                .map(|name| AValue::Builtin(Builtin::DbtMacro(name)))
                .ok_or(Unknown);
        }
        let library = match self.packages.get(namespace).filter(|_| namespace != "dbt") {
            Some(PackageLibrary::Installed(library)) if library.inventory_incomplete => {
                return Err(Unavailable(PackageMacroFailure::IncompleteInventory));
            }
            Some(PackageLibrary::Installed(library)) => library.as_ref(),
            Some(PackageLibrary::Missing) => return Err(MissingPackage),
            Some(PackageLibrary::Incomplete) => {
                return Err(Unavailable(PackageMacroFailure::IncompleteInventory));
            }
            Some(PackageLibrary::Ambiguous) => {
                return Err(Unavailable(PackageMacroFailure::AmbiguousPackage));
            }
            None if self.is_root(namespace) && !self.duplicates.contains(name) => self,
            None => return Err(Unknown),
        };
        if library.duplicates.contains(name) {
            return Err(Unavailable(PackageMacroFailure::AmbiguousMacro));
        }
        library
            .get(name)
            .map(|def| {
                AValue::Macro(MacroRef {
                    def: def.clone(),
                    closure: Closure::Project,
                    dispatch_assumptions: None,
                })
            })
            .ok_or(if self.is_root(namespace) {
                Unknown
            } else {
                Unavailable(PackageMacroFailure::MissingMacro)
            })
    }

    /// The name of a `dbt` macro in the catalog, unless the root project is
    /// itself named `dbt`, which makes it ambiguous which package a name
    /// belongs to.
    pub(super) fn bundled(&self, name: &str) -> Option<&'static str> {
        let root_is_dbt = self
            .resolution
            .as_ref()
            .is_some_and(|r| r.root_namespace == "dbt");
        (!root_is_dbt)
            .then(|| super::builtin_macros::lookup(name))
            .flatten()
            .map(|entry| entry.name)
    }

    /// Whether an unqualified call of `name` from a node of the root project
    /// finds no project macro: the root project defines none of that name,
    /// and all of its macros are known. dbt looks such a call up in the
    /// node's own package first, which is the root project here.
    pub(super) fn root_leaves_unbound(&self, name: &str) -> bool {
        !self.inventory_incomplete && !self.duplicates.contains(name) && self.get(name).is_none()
    }

    /// The bundled wrapper an unqualified call of `name` reaches after the
    /// root project's macros, when the root project is known to define no
    /// macro of that name.
    pub(super) fn bundled_global(&self, name: &str) -> Option<AValue> {
        if self.inventory_incomplete || self.duplicates.contains(name) {
            return None;
        }
        self.bundled(name)
            .map(|name| AValue::Builtin(Builtin::DbtMacro(name)))
    }

    pub(crate) fn mark_incomplete(&mut self, incomplete: bool) {
        self.inventory_incomplete = incomplete || !self.unparsed.is_empty();
    }

    pub(super) fn is_root(&self, namespace: &str) -> bool {
        namespace != "dbt"
            && self
                .resolution
                .as_ref()
                .is_some_and(|r| r.root_namespace == namespace)
    }

    pub(super) fn dispatch(&self, name: &str, namespace: &str) -> Option<DispatchResolution> {
        self.common_dispatch(name, namespace, self.bundled(name))
    }

    /// Resolve an audited body's dispatch without exposing its private targets
    /// to ordinary calls or adapter-specific proof trials.
    pub(super) fn audit_dispatch(&self, name: &str) -> Option<DispatchResolution> {
        if !self.package_namespaces_complete {
            return None;
        }
        let entry = audit_entry(name)?;
        self.common_dispatch(name, "dbt", Some(entry.name))
    }

    fn common_dispatch(
        &self,
        name: &str,
        namespace: &str,
        catalog: Option<&'static str>,
    ) -> Option<DispatchResolution> {
        let (root, search) = self.dispatch_search(name, namespace)?;
        let known = self.internal_inventory_known(root);
        let mut candidates = dispatch_adapters()
            .iter()
            .map(|adapter| self.dispatch_for_adapter(root, name, &search, adapter, known, catalog));
        let first = candidates.next()?;
        let first = first.ok()??;
        let mut assumes_bundled_absence = first.assumes_bundled_absence();
        for outcome in candidates {
            let candidate = outcome.ok()??;
            if !first.equivalent_to(&candidate) {
                return None;
            }
            assumes_bundled_absence |= candidate.assumes_bundled_absence();
        }
        assumes_bundled_absence |= self
            .unknown_adapter(root, name, &search, Some(&first), catalog)?
            .assumes_bundled_absence;
        Some(DispatchResolution {
            callee: first.into_value()?,
            assumes_bundled_absence,
        })
    }

    pub(super) fn dispatch_on(
        &self,
        adapter: Option<&DispatchAdapter>,
        name: &str,
        namespace: &str,
    ) -> Option<DispatchResolution> {
        let (root, search) = self.dispatch_search(name, namespace)?;
        let Some(adapter) = adapter else {
            return self.unknown_adapter(root, name, &search, None, self.bundled(name));
        };
        let candidate = self
            .dispatch_for_adapter(
                root,
                name,
                &search,
                adapter,
                self.internal_inventory_known(root),
                self.bundled(name),
            )
            .ok()??;
        Some(DispatchResolution {
            assumes_bundled_absence: candidate.assumes_bundled_absence(),
            callee: candidate.into_value()?,
        })
    }

    fn dispatch_search<'a>(
        &'a self,
        name: &str,
        namespace: &'a str,
    ) -> Option<(&'a str, DispatchSearch<'a>)> {
        if name.is_empty() || name.contains('.') {
            return None;
        }
        let resolution = self.resolution.as_ref()?;
        let root = resolution.root_namespace.as_str();
        let search = match resolution.dispatch_overrides.order(namespace).ok()? {
            Some(order) => DispatchSearch::Qualified(order.iter().map(String::as_str).collect()),
            None if self.is_root(namespace) => DispatchSearch::Qualified(vec![root]),
            None if namespace == "dbt"
                || matches!(
                    self.packages.get(namespace),
                    Some(PackageLibrary::Installed(_))
                ) =>
            {
                DispatchSearch::Qualified(vec![root, namespace])
            }
            None if self.package_namespaces_complete
                && !self.packages.contains_key(namespace)
                && !is_dispatch_internal_package(namespace) =>
            {
                DispatchSearch::Unqualified
            }
            None => return None,
        };
        Some((root, search))
    }

    fn internal_inventory_known(&self, root: &str) -> bool {
        !is_dispatch_internal_package(root)
            && !self
                .packages
                .keys()
                .any(|package| is_dispatch_internal_package(package))
    }

    /// With an unknown adapter, any registered project prefix may win.
    /// A default in the first applicable package terminates the qualified
    /// search and is also the fallback for a prefix with no implementation.
    fn unknown_adapter(
        &self,
        root: &str,
        name: &str,
        search: &DispatchSearch<'_>,
        first: Option<&DispatchCandidate<'_>>,
        catalog: Option<&'static str>,
    ) -> Option<DispatchResolution> {
        let unqualified = [root];
        let (packages, mut assumes_bundled_absence) = match search {
            DispatchSearch::Qualified(packages) => (packages.as_slice(), false),
            DispatchSearch::Unqualified => (unqualified.as_slice(), true),
        };
        let default_name = format!("default__{name}");
        for &package in packages {
            if package == "dbt" {
                if let Some(audited) = catalog {
                    // The existing effect model marks an audited bundled call
                    // partial. It does not equate a project implementation to it.
                    if first.is_some_and(|c| c.audited_macro() != Some(audited)) {
                        return None;
                    }
                    return Some(DispatchResolution {
                        callee: AValue::Builtin(Builtin::DbtMacroImplementation(audited)),
                        assumes_bundled_absence: true,
                    });
                }
                if !self.package_namespaces_complete {
                    return None;
                }
                assumes_bundled_absence = true;
                continue;
            }
            let library = self.dispatch_package(package).ok()?;
            if library.inventory_incomplete {
                return None;
            }
            let implementations = library.macros.keys().filter_map(|registered| {
                registered
                    .strip_suffix(name)
                    .and_then(|prefix| prefix.strip_suffix("__"))
                    .filter(|prefix| !prefix.is_empty() && *prefix != "default")
                    .map(|prefix| (registered, prefix))
            });
            for (registered, prefix) in implementations {
                let candidate = library
                    .project_candidate(package, registered, assumes_bundled_absence)
                    .ok()??;
                // During replay the known prefixes have their own trials.
                // Reject additional prefixes whose effects were not checked.
                if let Some(first) = first {
                    if !first.equivalent_to(&candidate) {
                        return None;
                    }
                } else if !dispatch_adapters().iter().any(|a| prefix == a.name) {
                    return None;
                }
            }
            if let Some(default) = library
                .project_candidate(package, &default_name, assumes_bundled_absence)
                .ok()?
            {
                if first.is_some_and(|c| !c.equivalent_to(&default)) {
                    return None;
                }
                return Some(DispatchResolution {
                    callee: default.into_value()?,
                    assumes_bundled_absence,
                });
            }
        }
        None
    }

    fn dispatch_for_adapter<'a>(
        &'a self,
        root: &'a str,
        name: &str,
        search: &DispatchSearch<'a>,
        adapter: &DispatchAdapter,
        internal_inventory_known: bool,
        catalog: Option<&'static str>,
    ) -> DispatchOutcome<'a> {
        let internal = |registered_name: &str, catalog: Option<&'static str>| {
            let registration = adapter.internal_registration(registered_name);
            // Skipping a qualified dbt entry based on an absent name is
            // only sound when undiscovered installed packages cannot add
            // an internal registration. The audited entries still use
            // the existing bundled effect model.
            if !internal_inventory_known
                || (registration.is_none()
                    && catalog.is_none()
                    && !self.package_namespaces_complete)
            {
                return Err(());
            }
            Ok(
                registration.map(|(owner, name)| DispatchCandidate::Internal {
                    owner,
                    name,
                    catalog,
                }),
            )
        };
        match search {
            DispatchSearch::Qualified(packages) => {
                // With a named search order, each package has priority over
                // every prefix in the next package.
                let mut assumes_bundled_absence = false;
                for &package in packages {
                    if package == "dbt" {
                        for prefix in adapter.prefixes {
                            let registered_name = format!("{prefix}__{name}");
                            if let Some(candidate) = internal(&registered_name, catalog)? {
                                return Ok(Some(candidate));
                            }
                        }
                        assumes_bundled_absence = true;
                    } else {
                        let library = self.dispatch_package(package)?;
                        for prefix in adapter.prefixes {
                            let registered_name = format!("{prefix}__{name}");
                            if let Some(candidate) = library.project_candidate(
                                package,
                                &registered_name,
                                assumes_bundled_absence,
                            )? {
                                return Ok(Some(candidate));
                            }
                        }
                    }
                }
                Ok(None)
            }
            DispatchSearch::Unqualified => {
                // For a root node, Fusion checks root then internal at each
                // prefix before moving to the next prefix.
                if !internal_inventory_known {
                    return Err(());
                }
                let mut assumes_bundled_absence = false;
                for prefix in adapter.prefixes {
                    let registered_name = format!("{prefix}__{name}");
                    if let Some(candidate) =
                        self.project_candidate(root, &registered_name, assumes_bundled_absence)?
                    {
                        return Ok(Some(candidate));
                    }
                    if let Some(candidate) = internal(&registered_name, None)? {
                        return Ok(Some(candidate));
                    }
                    assumes_bundled_absence = true;
                }
                // The index only covers prefixed registrations. A bare
                // fallback remains outside the established lookup.
                Err(())
            }
        }
    }

    fn dispatch_package(&self, package: &str) -> Result<&Self, ()> {
        if is_dispatch_internal_package(package) {
            // A named non-dbt package can be hidden by Fusion's internal
            // package registry for some adapters.
            return Err(());
        }
        if self.is_root(package) {
            return Ok(self);
        }
        match self.packages.get(package) {
            Some(PackageLibrary::Installed(library)) => Ok(library),
            _ => Err(()),
        }
    }

    fn project_candidate<'a>(
        &'a self,
        owner: &'a str,
        name: &str,
        assumes_bundled_absence: bool,
    ) -> DispatchOutcome<'a> {
        if self.inventory_incomplete || self.duplicates.contains(name) {
            return Err(());
        }
        Ok(self.get(name).map(|definition| DispatchCandidate::Project {
            owner,
            definition,
            assumes_bundled_absence,
        }))
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Arc<MacroDef>> {
        self.macros.get(name)
    }
}

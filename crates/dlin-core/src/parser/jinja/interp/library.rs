//! Project macros, parsed once per project and shared by every extraction.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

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

/// The macros defined in the project's macro files.
#[derive(Debug, Default)]
pub(crate) struct MacroLibrary {
    pub(crate) packages: HashMap<String, PackageLibrary>,
    pub(crate) package_namespaces_complete: bool,
    macros: HashMap<Arc<str>, Arc<MacroDef>>,
    duplicates: HashSet<Arc<str>>,
    adapter_overrides: HashSet<Arc<str>>,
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
                            for (index, delimiter) in def.name.as_bytes().windows(2).enumerate() {
                                if delimiter == b"__"
                                    && index != 0
                                    && &def.name[..index] != "default"
                                {
                                    // Any adapter prefix is possible without an adapter input.
                                    library
                                        .adapter_overrides
                                        .insert(Arc::from(&def.name[index + 2..]));
                                }
                            }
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
        if name.is_empty() || name.contains('.') {
            return None;
        }
        let resolution = self.resolution.as_ref()?;
        let order = resolution.dispatch_overrides.order(namespace).ok()?;
        let root = resolution.root_namespace.as_str();
        let defaults = [root, namespace];
        let fallback = if order.is_some() {
            &defaults[..0]
        } else if self.is_root(namespace) {
            &defaults[..1]
        } else if namespace == "dbt" {
            // The root project, then the bundled packages.
            &defaults[..]
        } else if namespace != "dbt"
            && matches!(
                self.packages.get(namespace),
                Some(PackageLibrary::Installed(_))
            )
        {
            &defaults[..]
        } else {
            return self
                .dispatch_unqualified_default(root, name, namespace)
                .map(|callee| DispatchResolution {
                    callee,
                    assumes_bundled_absence: true,
                });
        };
        let default_name = format!("default__{name}");
        let search_order = order
            .into_iter()
            .flatten()
            .map(String::as_str)
            .chain(fallback.iter().copied());
        for package in search_order {
            if package != "dbt" && super::builtin_macros::is_bundled_package(package) {
                // Whether dbt Fusion treats it as bundled depends on the
                // adapter.
                return None;
            }
            if package == "dbt" {
                // Every bundled implementation of a catalog entry is
                // audited, so whichever an adapter selects is known.
                return self.bundled(name).map(|name| DispatchResolution {
                    callee: AValue::Builtin(Builtin::DbtMacroImplementation(name)),
                    assumes_bundled_absence: false,
                });
            }
            let library = if self.is_root(package) {
                self
            } else if package != "dbt"
                && let Some(PackageLibrary::Installed(library)) = self.packages.get(package)
            {
                library.as_ref()
            } else {
                return None;
            };
            if library.adapter_overrides.contains(name) {
                return None;
            }
            if let Some(callee) = library.proven_macro(&default_name).ok()? {
                return Some(DispatchResolution {
                    callee,
                    assumes_bundled_absence: false,
                });
            }
        }
        None
    }

    fn dispatch_unqualified_default(
        &self,
        root: &str,
        name: &str,
        namespace: &str,
    ) -> Option<AValue> {
        use super::builtin_macros::{has_bundled_dispatch_override, is_dispatch_internal_package};

        // This lookup is for a root node. Fusion searches each adapter and
        // parent prefix across root and internal packages before trying
        // default, where the root definition wins over the internal one.
        if !self.package_namespaces_complete
            || self.packages.contains_key(namespace)
            || is_dispatch_internal_package(namespace)
            || is_dispatch_internal_package(root)
            || self
                .packages
                .keys()
                .any(|package| is_dispatch_internal_package(package))
            || self.adapter_overrides.contains(name)
            || has_bundled_dispatch_override(name)
        {
            return None;
        }
        self.proven_macro(&format!("default__{name}"))
            .ok()
            .flatten()
    }

    fn proven_macro(&self, name: &str) -> Result<Option<AValue>, ()> {
        if self.inventory_incomplete || self.duplicates.contains(name) {
            return Err(());
        }
        Ok(self.get(name).map(|def| {
            AValue::Macro(MacroRef {
                def: def.clone(),
                closure: Closure::Project,
                dispatch_assumptions: None,
            })
        }))
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Arc<MacroDef>> {
        self.macros.get(name)
    }
}

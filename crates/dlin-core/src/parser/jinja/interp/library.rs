//! Project macros, parsed once per project and shared by every extraction.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use super::convert::parse_macro_file;
use super::ir::{MacroDef, SourceId, Stmt};
use super::value::{AValue, Closure, MacroRef};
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

/// The macros defined in the project's macro files.
#[derive(Debug, Default)]
pub(crate) struct MacroLibrary {
    pub(crate) packages: HashMap<String, PackageLibrary>,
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
                            if let Some((prefix, name)) = def.name.split_once("__")
                                && !prefix.is_empty()
                                && prefix != "default"
                            {
                                // An unfamiliar prefix could be an adapter. Treat even ordinary
                                // macro names in this form as possible competitors.
                                library.adapter_overrides.insert(Arc::from(name));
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
        let (library, owner) = match self.packages.get(namespace).filter(|_| namespace != "dbt") {
            Some(PackageLibrary::Installed(library)) if library.inventory_incomplete => {
                return Err(Unavailable(PackageMacroFailure::IncompleteInventory));
            }
            Some(PackageLibrary::Installed(library)) => {
                (library.as_ref(), Some(Arc::from(namespace)))
            }
            Some(PackageLibrary::Missing) => return Err(MissingPackage),
            Some(PackageLibrary::Incomplete) => {
                return Err(Unavailable(PackageMacroFailure::IncompleteInventory));
            }
            Some(PackageLibrary::Ambiguous) => {
                return Err(Unavailable(PackageMacroFailure::AmbiguousPackage));
            }
            None if self.is_root(namespace) && !self.duplicates.contains(name) => (self, None),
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
                    owner,
                })
            })
            .ok_or(if self.is_root(namespace) {
                Unknown
            } else {
                Unavailable(PackageMacroFailure::MissingMacro)
            })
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

    pub(super) fn dispatch(&self, name: &str, namespace: &str) -> Option<AValue> {
        // A named search of the root package is closed. No internal or
        // installed package can supply an earlier implementation in it.
        if !self.is_root(namespace)
            || self.inventory_incomplete
            || self
                .resolution
                .as_ref()?
                .dispatch_overrides
                .affects(namespace)
            || self.adapter_overrides.contains(name)
            || name.is_empty()
            || name.contains('.')
        {
            return None;
        }
        self.namespace_member(namespace, &format!("default__{name}"))
            .ok()
    }

    pub(super) fn may_shadow_builtin(&self, owner: &str, name: &str) -> bool {
        self.macros.contains_key(name)
            || matches!(self.packages.get(owner), Some(PackageLibrary::Installed(library)) if library.macros.contains_key(name))
    }

    pub(crate) fn get(&self, name: &str) -> Option<&Arc<MacroDef>> {
        self.macros.get(name)
    }
}

//! Find installed package macro inputs using dbt dependency declarations.

use std::collections::{BTreeMap, BTreeSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Deserialize;

use super::discovery::SkippedInput;
use super::package_roots::relative_resource_path;
use super::project::DbtProject;
use crate::graph::dependency::{InputFailure, InputKind, InputStage};

#[derive(Debug)]
pub(crate) enum PackageMacros {
    Installed {
        path: PathBuf,
        project: Arc<DbtProject>,
    },
    Missing,
    Incomplete,
    Ambiguous,
}

#[derive(Default, Deserialize)]
struct Dependencies {
    #[serde(
        default,
        deserialize_with = "crate::parser::yaml_schema::null_as_empty"
    )]
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: Option<String>,
    local: Option<PathBuf>,
    package: Option<String>,
}

fn dependencies(root: &Path, skipped: &mut Vec<SkippedInput>) -> Vec<Package> {
    let mut packages = Vec::new();
    for name in ["packages.yml", "dependencies.yml", "package-lock.yml"] {
        let path = root.join(name);
        let (stage, failure) = match std::fs::read(&path) {
            Ok(bytes) => match std::str::from_utf8(&bytes) {
                Ok(yaml) if yaml.trim().is_empty() => continue,
                Ok(yaml) => match serde_saphyr::from_str::<Option<Dependencies>>(yaml) {
                    Ok(dependencies) => {
                        packages.extend(dependencies.unwrap_or_default().packages);
                        continue;
                    }
                    Err(_) => (InputStage::Parse, InputFailure::ParseError),
                },
                Err(_) => (InputStage::Read, InputFailure::InvalidUtf8),
            },
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            Err(error) => (InputStage::Read, InputFailure::from_io_error(&error)),
        };
        skipped.push(SkippedInput {
            path,
            kind: InputKind::Yaml,
            stage,
            failure,
        });
    }
    packages
}

fn simple_name(name: &str) -> bool {
    relative_resource_path(name)
        .is_some_and(|path| path.file_name().is_some_and(|part| part == name))
        && !["{{", "{%", "{#"]
            .iter()
            .any(|marker| name.contains(marker))
}

fn named_hub_packages(packages: &[Package]) -> BTreeSet<&str> {
    packages
        .iter()
        .filter(|package| package.name.as_deref().is_some_and(simple_name))
        .filter_map(|package| package.package.as_deref())
        .collect()
}

pub(crate) fn discover(
    root: &Path,
    install_dir: Option<&Path>,
    root_name: &str,
    skipped: &mut Vec<SkippedInput>,
) -> (BTreeMap<String, PackageMacros>, bool) {
    let skipped_before = skipped.len();
    let mut complete = true;
    let Ok(root) = root.canonicalize() else {
        return (BTreeMap::new(), false);
    };
    let mut entries = BTreeMap::new();
    if let Some(dir) = install_dir {
        match std::fs::read_dir(dir) {
            Ok(children) => {
                for entry in children {
                    let Ok(entry) = entry else {
                        complete = false;
                        continue;
                    };
                    match entry.file_type() {
                        Ok(kind) if kind.is_dir() || kind.is_symlink() => {
                            if let (Ok(slot), Ok(path)) =
                                (entry.file_name().into_string(), entry.path().canonicalize())
                                && path.is_dir()
                            {
                                entries.insert(slot, path);
                            } else {
                                complete = false;
                            }
                        }
                        Err(_) => complete = false,
                        _ => {}
                    }
                }
            }
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    && std::fs::symlink_metadata(dir)
                        .is_err_and(|error| error.kind() == ErrorKind::NotFound) => {}
            Err(_) => complete = false,
        }
    } else {
        complete = false;
    }
    let installed_roots: BTreeSet<_> = entries.values().cloned().collect();
    let mut projects = BTreeMap::new();
    let install_path_known = install_dir.is_some_and(|dir| match std::fs::metadata(dir) {
        Ok(info) => info.is_dir(),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // A broken installation-directory symlink is unreadable, not absent.
            std::fs::symlink_metadata(dir).is_err_and(|e| e.kind() == ErrorKind::NotFound)
        }
        Err(_) => false,
    });
    let mut pending = vec![root.clone()];
    let mut visited = BTreeSet::from([root.clone()]);
    let mut result = BTreeMap::new();
    let mut owners = BTreeMap::new();
    let root_dependencies = dependencies(&root, skipped);
    let root_named_hub_packages = named_hub_packages(&root_dependencies);
    while let Some(parent) = pending.pop() {
        let nested_dependencies;
        let declarations = if parent == root {
            &root_dependencies
        } else {
            nested_dependencies = dependencies(&parent, skipped);
            &nested_dependencies
        };
        let named_packages = named_hub_packages(declarations);
        for package in declarations {
            let hub_slot = package
                .package
                .as_deref()
                .filter(|slug| {
                    package.name.is_none()
                        && package.local.is_none()
                        && !root_named_hub_packages.contains(slug)
                        && !named_packages.contains(slug)
                })
                .and_then(|slug| slug.rsplit_once('/'))
                .filter(|(publisher, name)| simple_name(publisher) && simple_name(name))
                .map(|(_, name)| name);
            // An inferred slot that cannot be verified cannot claim a built-in
            // namespace or replace the root project's own namespace.
            let report_failure = hub_slot.is_none_or(|slot| slot != root_name && slot != "dbt");
            let local = package.local.as_ref().map(|path| parent.join(path));
            let local_root = local.as_ref().and_then(|path| path.canonicalize().ok());
            let name = package
                .name
                .as_ref()
                .filter(|name| simple_name(name))
                .cloned()
                .or_else(|| {
                    local_root.as_ref().and_then(|path| {
                        if path == &root {
                            Some(root_name.to_owned())
                        } else {
                            projects
                                .entry(path.clone())
                                .or_insert_with(|| DbtProject::load(path).ok().map(Arc::new))
                                .as_ref()
                                .map(|project| project.name.clone())
                        }
                    })
                });
            let name = name.or_else(|| hub_slot.map(str::to_owned));
            // The hub slug is only an installation hint. An unidentified
            // declaration or unverified installation cannot establish absence.
            complete &= name.is_some();
            // dbt copies a local package when it cannot link it, so a local
            // declaration can also be installed in the slot named after the
            // package. The copy is used only if it declares that name.
            let copied_slot = match (&local, &local_root) {
                (Some(_), Some(path)) if path == &root || installed_roots.contains(path) => None,
                (Some(_), _) => name.clone(),
                (None, _) => None,
            };
            let installed = match (&local, &local_root) {
                (_, Some(path)) if installed_roots.contains(path) => installed_roots.get(path),
                (None, None) => name.as_ref().and_then(|name| entries.get(name)),
                _ => copied_slot.as_ref().and_then(|slot| entries.get(slot)),
            };
            let Some(path) = installed else {
                complete = false;
                if report_failure && let Some(name) = name {
                    let state = match install_dir {
                        Some(dir)
                            if hub_slot.is_none()
                                && install_path_known
                                && std::fs::symlink_metadata(dir.join(&name))
                                    .is_err_and(|err| err.kind() == ErrorKind::NotFound) =>
                        {
                            PackageMacros::Missing
                        }
                        _ => PackageMacros::Incomplete,
                    };
                    result.entry(name).or_insert(state);
                }
                continue;
            };
            if path == &root {
                complete = false;
                if report_failure && let Some(slot) = hub_slot.filter(|slot| *slot != root_name) {
                    result
                        .entry(slot.to_owned())
                        .or_insert(PackageMacros::Incomplete);
                }
                continue;
            }
            let Some(project) = projects
                .entry(path.clone())
                .or_insert_with(|| DbtProject::load(path).ok().map(Arc::new))
                .as_ref()
            else {
                complete = false;
                if report_failure && let Some(name) = &name {
                    result
                        .entry(name.clone())
                        .or_insert(PackageMacros::Incomplete);
                }
                continue;
            };
            let owner = &project.name;
            if let Some(slot) = hub_slot
                .or(copied_slot.as_deref())
                .filter(|slot| *slot != owner)
            {
                complete = false;
                if report_failure {
                    result
                        .entry(slot.to_owned())
                        .or_insert(PackageMacros::Incomplete);
                }
                continue;
            }
            if !simple_name(owner) || owner == "dbt" {
                complete = false;
                continue;
            }
            // The installed project's declared name supplies the namespace.
            // The lock's name identifies a slot, and local declarations
            // can independently identify the canonical source directory.
            if owner == root_name || owners.get(owner).is_some_and(|first| first != path) {
                complete = false;
                result.insert(owner.clone(), PackageMacros::Ambiguous);
                continue;
            }
            if visited.insert(path.clone()) {
                pending.push(path.clone());
                owners.insert(owner.clone(), path.clone());
                result.insert(
                    owner.clone(),
                    PackageMacros::Installed {
                        path: path.clone(),
                        project: project.clone(),
                    },
                );
            }
        }
    }
    // Fusion can load an installed project even without a matching
    // declaration. Its namespace cannot be ruled out by this map.
    complete &= skipped.len() == skipped_before && installed_roots.is_subset(&visited);
    (result, complete)
}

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
    #[serde(default)]
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: Option<String>,
    local: Option<PathBuf>,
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

pub(crate) fn discover(
    root: &Path,
    install_dir: Option<&Path>,
    root_name: &str,
    skipped: &mut Vec<SkippedInput>,
) -> BTreeMap<String, PackageMacros> {
    let Ok(root) = root.canonicalize() else {
        return BTreeMap::new();
    };
    let mut entries = BTreeMap::new();
    if let Some(dir) = install_dir
        && let Ok(children) = std::fs::read_dir(dir)
    {
        for entry in children.flatten() {
            let Ok(slot) = entry.file_name().into_string() else {
                continue;
            };
            if let Ok(path) = entry.path().canonicalize()
                && path.is_dir()
            {
                entries.insert(slot, path);
            }
        }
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
    while let Some(parent) = pending.pop() {
        for package in dependencies(&parent, skipped) {
            let local = package.local.as_ref().map(|path| parent.join(path));
            let local_root = local.as_ref().and_then(|path| path.canonicalize().ok());
            let name = package.name.filter(|name| simple_name(name)).or_else(|| {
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
            let installed = match (&local, &local_root) {
                (_, Some(path)) => installed_roots.get(path),
                (None, None) => name.as_ref().and_then(|name| entries.get(name)),
                (Some(_), None) => None,
            };
            let Some(path) = installed else {
                if let Some(name) = name {
                    let state = match install_dir {
                        Some(dir)
                            if install_path_known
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
                continue;
            }
            let Some(project) = projects
                .entry(path.clone())
                .or_insert_with(|| DbtProject::load(path).ok().map(Arc::new))
                .as_ref()
            else {
                if let Some(name) = &name {
                    result
                        .entry(name.clone())
                        .or_insert(PackageMacros::Incomplete);
                }
                continue;
            };
            let owner = &project.name;
            if !simple_name(owner) || owner == "dbt" {
                continue;
            }
            // The installed project's declared name supplies the namespace.
            // The lock's name identifies a slot, and local declarations
            // can independently identify the canonical source directory.
            if owner == root_name || owners.get(owner).is_some_and(|first| first != path) {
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
    result
}

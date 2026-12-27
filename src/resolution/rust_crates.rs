//! Which Rust files can name each other, read from `Cargo.toml` files.
//!
//! A project can hold several crates. A name match alone would link a call in
//! one crate to a method in another that it does not depend on (#136).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use toml::{Table, Value};

use super::resolver::lang_from_path;
use crate::sync::content_hash;

const MANIFEST: &str = "Cargo.toml";

/// Changes when the rules below or the resolver's use of them change, so that
/// existing indexes resolve their references again.
const REVISION: &str = "1.1";

const NORMAL_DEPENDENCIES: &str = "dependencies";

/// Dependencies that only the package itself sees, not its dependents.
const PRIVATE_DEPENDENCIES: [&str; 4] = [
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
];

/// Top-level parts of a package that its library and other packages cannot use,
/// unless the manifest places the library or a program outside of `src`.
const PRIVATE_TARGETS: [&str; 4] = ["tests", "benches", "examples", "build.rs"];

/// The packages of a project and which of them can use which.
///
/// Dependencies are followed only through packages of the project. A package
/// reached through a crate outside the project counts as unreachable. A file
/// without a readable package manifest is never restricted, and neither is a
/// package with a dependency whose name cannot be determined. A `#[path]`
/// attribute that reaches across these borders is not taken into account.
#[derive(Debug, Default)]
pub(crate) struct RustCrates {
    files: HashMap<String, FilePackage>,
    /// For each package, itself and the packages that it can use. `None` when
    /// they are not known.
    reachable: Vec<Option<HashSet<usize>>>,
    fingerprint: String,
}

#[derive(Debug, Clone, Copy)]
struct FilePackage {
    package: usize,
    is_private_target: bool,
}

#[derive(Debug)]
struct Package {
    dir: String,
    name: String,
    normal: BTreeSet<String>,
    private: BTreeSet<String>,
    /// Whether the name of every dependency is known.
    is_complete: bool,
    has_standard_layout: bool,
}

impl RustCrates {
    /// Reads the manifests above the Rust files among `paths`, which are
    /// relative to `project_root` and use forward slashes.
    pub(crate) fn load<'p>(project_root: &Path, paths: impl IntoIterator<Item = &'p str>) -> Self {
        let mut manifests = Manifests::new(project_root);
        let mut package_dirs: HashMap<String, Option<usize>> = HashMap::new();
        let mut packages: Vec<Package> = Vec::new();
        let mut files = HashMap::new();
        for path in paths {
            // Files outside the project have absolute paths.
            if lang_from_path(path) != "rust" || Path::new(path).is_absolute() {
                continue;
            }
            let Some(dir) = manifests.nearest(parent_dir(path)) else {
                continue;
            };
            let package = *package_dirs.entry(dir.clone()).or_insert_with(|| {
                let package = manifests.package(&dir)?;
                packages.push(package);
                Some(packages.len() - 1)
            });
            let Some(package) = package else {
                continue;
            };
            let in_package = path[dir.len()..].trim_start_matches('/');
            let target = in_package.split('/').next().unwrap_or_default();
            files.insert(
                path.to_string(),
                FilePackage {
                    package,
                    is_private_target: packages[package].has_standard_layout
                        && PRIVATE_TARGETS.contains(&target),
                },
            );
        }
        Self {
            files,
            reachable: reachable_packages(&packages),
            fingerprint: fingerprint(&packages),
        }
    }

    /// Whether code in the file `from` can use an item declared in `to`.
    pub(crate) fn can_reach(&self, from: &str, to: &str) -> bool {
        if from == to || self.reachable.is_empty() {
            return true;
        }
        let (Some(from), Some(to)) = (self.files.get(from), self.files.get(to)) else {
            return true;
        };
        if from.package == to.package {
            return !to.is_private_target || from.is_private_target;
        }
        !to.is_private_target
            && self.reachable[from.package]
                .as_ref()
                .is_none_or(|reachable| reachable.contains(&to.package))
    }

    /// Identifies the packages and their dependencies. Empty without packages.
    /// References have to be resolved again when it changes.
    pub(crate) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// The package names behind the entries of `[workspace.dependencies]`.
type SharedNames = HashMap<String, String>;

/// The manifests of a project, each read at most once.
struct Manifests<'p> {
    project_root: &'p Path,
    /// `None` without a manifest, an empty table for an unreadable one.
    tables: HashMap<String, Option<Rc<Table>>>,
    /// By directory of the workspace manifest.
    shared_names: HashMap<String, Rc<SharedNames>>,
}

impl<'p> Manifests<'p> {
    fn new(project_root: &'p Path) -> Self {
        Self {
            project_root,
            tables: HashMap::new(),
            shared_names: HashMap::new(),
        }
    }

    fn table(&mut self, dir: &str) -> Option<Rc<Table>> {
        if let Some(table) = self.tables.get(dir) {
            return table.clone();
        }
        let path = self.project_root.join(dir).join(MANIFEST);
        let table = path.is_file().then(|| {
            let table = std::fs::read_to_string(path)
                .ok()
                .and_then(|text| text.parse::<Table>().ok());
            Rc::new(table.unwrap_or_default())
        });
        self.tables.insert(dir.to_string(), table.clone());
        table
    }

    /// The closest directory with a manifest, from `dir` upwards.
    fn nearest(&mut self, dir: &str) -> Option<String> {
        ancestors(dir)
            .find(|dir| self.table(dir).is_some())
            .map(str::to_string)
    }

    fn package(&mut self, dir: &str) -> Option<Package> {
        let table = self.table(dir)?;
        let name = table.get("package")?.get("name")?.as_str()?;
        let mut package = Package {
            dir: dir.to_string(),
            name: normalized(name),
            normal: BTreeSet::new(),
            private: BTreeSet::new(),
            is_complete: true,
            has_standard_layout: has_standard_layout(&table),
        };
        let shared = self.shared_names(dir);
        let targets = table.get("target").and_then(Value::as_table);
        let platforms = targets
            .into_iter()
            .flat_map(|targets| targets.values().filter_map(Value::as_table));
        for section in std::iter::once(&*table).chain(platforms) {
            let normal = dependency_names(section, NORMAL_DEPENDENCIES, &shared);
            let private = PRIVATE_DEPENDENCIES
                .iter()
                .flat_map(|kind| dependency_names(section, kind, &shared));
            for (names, found) in [
                (&mut package.normal, normal),
                (&mut package.private, private.collect()),
            ] {
                for name in found {
                    match name {
                        Some(name) => {
                            names.insert(name);
                        }
                        None => package.is_complete = false,
                    }
                }
            }
        }
        Some(package)
    }

    /// `[workspace.dependencies]` of the workspace around `dir`.
    fn shared_names(&mut self, dir: &str) -> Rc<SharedNames> {
        let root = ancestors(dir).find_map(|dir| {
            let table = self.table(dir)?;
            table.contains_key("workspace").then_some((dir, table))
        });
        let Some((root, table)) = root else {
            return Rc::default();
        };
        if let Some(names) = self.shared_names.get(root) {
            return Rc::clone(names);
        }
        let dependencies = table["workspace"]
            .get(NORMAL_DEPENDENCIES)
            .and_then(Value::as_table);
        let names: SharedNames = dependencies
            .into_iter()
            .flatten()
            .map(|(alias, dependency)| (alias.clone(), package_name(alias, dependency)))
            .collect();
        let names = Rc::new(names);
        self.shared_names
            .insert(root.to_string(), Rc::clone(&names));
        names
    }
}

/// Whether the library and all programs with an explicit path are in `src`.
fn has_standard_layout(manifest: &Table) -> bool {
    let library = manifest.get("lib").into_iter();
    let programs = manifest.get("bin").and_then(Value::as_array);
    library
        .chain(programs.into_iter().flatten())
        .filter_map(|target| target.get("path")?.as_str())
        .all(|path| path.trim_start_matches("./").starts_with("src/"))
}

/// The package names, not the local aliases, of one dependency section. `None`
/// for a shared dependency that the workspace manifest does not explain.
fn dependency_names(table: &Table, section: &str, shared: &SharedNames) -> Vec<Option<String>> {
    let dependencies = table.get(section).and_then(Value::as_table);
    dependencies
        .into_iter()
        .flatten()
        .map(|(alias, dependency)| {
            if dependency.get("workspace").and_then(Value::as_bool) == Some(true) {
                shared.get(alias).cloned()
            } else {
                Some(package_name(alias, dependency))
            }
        })
        .collect()
}

fn package_name(alias: &str, dependency: &Value) -> String {
    let name = dependency.get("package").and_then(Value::as_str);
    normalized(name.unwrap_or(alias))
}

fn reachable_packages(packages: &[Package]) -> Vec<Option<HashSet<usize>>> {
    let mut by_name: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, package) in packages.iter().enumerate() {
        by_name.entry(&package.name).or_default().push(index);
    }
    packages
        .iter()
        .enumerate()
        .map(|(index, package)| {
            let mut is_complete = package.is_complete;
            let mut reachable = HashSet::from([index]);
            let mut pending: Vec<&String> = package.normal.iter().chain(&package.private).collect();
            while let Some(name) = pending.pop() {
                for &found in by_name.get(name.as_str()).into_iter().flatten() {
                    if reachable.insert(found) {
                        is_complete &= packages[found].is_complete;
                        pending.extend(&packages[found].normal);
                    }
                }
            }
            is_complete.then_some(reachable)
        })
        .collect()
}

fn fingerprint(packages: &[Package]) -> String {
    if packages.is_empty() {
        return String::new();
    }
    let mut lines: Vec<String> = packages
        .iter()
        .map(|package| {
            format!(
                "{}|{}|{:?}|{:?}|{}|{}",
                package.dir,
                package.name,
                package.normal,
                package.private,
                package.is_complete,
                package.has_standard_layout
            )
        })
        .collect();
    lines.sort_unstable();
    format!(
        "{REVISION}.local-methods:{}",
        content_hash(&lines.join("\n"))
    )
}

/// Cargo treats `-` and `_` in package names as the same character.
fn normalized(name: &str) -> String {
    name.replace('-', "_")
}

fn parent_dir(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// `dir` and the directories above it, up to the project root (`""`).
fn ancestors(dir: &str) -> impl Iterator<Item = &str> {
    std::iter::successors(Some(dir), |dir| (!dir.is_empty()).then(|| parent_dir(dir)))
}

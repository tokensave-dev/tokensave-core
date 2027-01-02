//! Which Rust files can name each other, read from `Cargo.toml` files.
//!
//! A project can hold several crates. A name match alone would link a call in
//! one crate to a method in another that it does not depend on (#136). Only the
//! standard library needs no dependency, for a project that contains it (#159).

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::rc::Rc;

use toml::{Table, Value};

use super::resolver::lang_from_path;
use crate::sync::content_hash;

const MANIFEST: &str = "Cargo.toml";

/// Changes when the rules below or the resolver's use of them change, so that
/// existing indexes resolve their references again.
const REVISION: &str = "3";

const NORMAL_DEPENDENCIES: &str = "dependencies";

/// Dependencies that only the package itself sees, not its dependents.
const PRIVATE_DEPENDENCIES: [&str; 4] = [
    "dev-dependencies",
    "dev_dependencies",
    "build-dependencies",
    "build_dependencies",
];

/// The package that every crate can use without a dependency.
const STANDARD_LIBRARY: &str = "std";

/// Dependencies of [`STANDARD_LIBRARY`] that every crate can use as well.
const STANDARD_LIBRARY_PARTS: [&str; 2] = [CORE, "alloc"];

/// The part that every other part is built on.
const CORE: &str = "core";

/// The package that depends on everything that ships with the compiler.
const SYSROOT: &str = "sysroot";

/// Dependencies of [`SYSROOT`] that a file can use without a dependency once it
/// names them, usually in a `use` declaration.
pub(crate) const NAMED_PARTS: [&str; 2] = ["proc_macro", "test"];

/// Top-level parts of a package that its library and other packages cannot use,
/// unless the manifest places the library or a program outside of `src`.
const PRIVATE_TARGETS: [&str; 4] = ["tests", "benches", "examples", "build.rs"];

/// The packages of a project and which of them can use which.
///
/// Every package can use the standard library when the project contains it: a
/// package `std`, and the packages `core` and `alloc` next to it that it depends
/// on. Without such a `std`, `core` and `alloc` are names like any other.
///
/// A package `std` counts if it has no dependencies or if it depends on a `core`
/// next to it. With other dependencies only, it is an unrelated package with
/// that name. This also excludes the real `std` when the project or the index
/// does not contain its `core`: crates then have to declare it. The
/// remaining dependencies of `std` stay hidden, and the packages that make up
/// the standard library cannot use the parts that are built on them.
///
/// `proc_macro` and `test` need no dependency either, but their names are too
/// common to go by. They count if the package `sysroot` next to that `std`
/// depends on them and on `std`, and only for what a file names of them.
///
/// Dependencies are followed only through packages of the project. A package
/// reached through a crate outside the project counts as unreachable. A file
/// without a readable package manifest is never restricted, and neither is a
/// package with a dependency whose name cannot be determined. A `#[path]`
/// attribute that reaches across these borders is not taken into account.
#[derive(Debug, Default)]
pub(crate) struct RustCrates {
    files: HashMap<String, FilePackage>,
    package_names: Vec<String>,
    /// For each package, itself and the packages that it can use. `None` when
    /// they are not known.
    reachable: Vec<Option<HashSet<usize>>>,
    /// The packages that every crate can use without a dependency.
    standard_library: Vec<LibraryPart>,
    /// The packages that a file can use without a dependency if it names them.
    named_parts: Vec<LibraryPart>,
    fingerprint: String,
}

#[derive(Debug, Clone, Copy)]
struct FilePackage {
    package: usize,
    is_private_target: bool,
}

/// A package that crates can use without a dependency.
#[derive(Debug)]
struct LibraryPart {
    package: usize,
    dir: String,
    name: String,
    /// Itself and its normal dependencies, direct or not.
    built_on: HashSet<usize>,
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
        let by_name = packages_by_name(&packages);
        let standard_library = standard_library(&packages, &by_name);
        let named_parts = named_parts(&packages, &by_name);
        Self {
            files,
            package_names: packages
                .iter()
                .map(|package| normalized(&package.name))
                .collect(),
            reachable: reachable_packages(&packages, &by_name, &standard_library),
            standard_library,
            named_parts,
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
        !to.is_private_target && self.can_use(from.package, to.package)
    }

    pub(super) fn package_name(&self, file: &str) -> Option<&str> {
        self.package_names
            .get(self.files.get(file)?.package)
            .map(String::as_str)
    }

    pub(super) fn same_package(&self, from: &str, to: &str) -> bool {
        self.files
            .get(from)
            .zip(self.files.get(to))
            .is_none_or(|(a, b)| a.package == b.package)
    }

    fn can_use(&self, from: usize, to: usize) -> bool {
        self.reachable[from]
            .as_ref()
            .is_none_or(|reachable| reachable.contains(&to))
    }

    /// The path of the file `to` inside its package if code in `from` can name
    /// its items through a path that starts with `root`, which is `std`, `core`
    /// or `alloc`. `None` for a file outside of the standard library.
    ///
    /// `std` exports items of `core` and `alloc`, and `alloc` items of `core`,
    /// so `to` can also be in a part that `root` is built on.
    pub(crate) fn library_path<'p>(
        &self,
        from: &str,
        root: &str,
        to: &'p str,
    ) -> Option<LibraryPath<'p>> {
        let package = self.files.get(to)?.package;
        let part = self.library_part(package)?;
        let is_visible = self.standard_library.iter().any(|named| {
            named.name == root
                && named.built_on.contains(&package)
                && self
                    .files
                    .get(from)
                    .is_none_or(|from| self.can_use(from.package, named.package))
        });
        (is_visible && self.can_reach(from, to)).then(|| LibraryPath {
            in_package: to[part.dir.len()..].trim_start_matches('/'),
            is_in_root: part.name == root,
        })
    }

    /// The name of the crate that `to` belongs to if code in `from` can use it
    /// without a dependency, but only by naming it: `proc_macro` or `test`.
    pub(crate) fn part_to_name(&self, from: &str, to: &str) -> Option<&str> {
        let to = self.files.get(to).filter(|to| !to.is_private_target)?;
        let part = self
            .named_parts
            .iter()
            .find(|part| part.package == to.package)?;
        let is_built_on = self
            .files
            .get(from)
            .is_some_and(|from| part.built_on.contains(&from.package));
        (!is_built_on).then_some(part.name.as_str())
    }

    fn library_part(&self, package: usize) -> Option<&LibraryPart> {
        self.standard_library
            .iter()
            .find(|part| part.package == package)
    }

    /// Identifies the packages and their dependencies. Empty without packages.
    /// References have to be resolved again when it changes.
    pub(crate) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

/// Where a file of the standard library is.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct LibraryPath<'p> {
    /// Relative to the package.
    pub(crate) in_package: &'p str,
    /// Whether the package is the one that the path starts with, and not one
    /// whose items it exports.
    pub(crate) is_in_root: bool,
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

/// The indices of the packages with each name.
type PackagesByName<'p> = HashMap<&'p str, Vec<usize>>;

fn packages_by_name(packages: &[Package]) -> PackagesByName<'_> {
    let mut by_name = PackagesByName::new();
    for (index, package) in packages.iter().enumerate() {
        by_name.entry(&package.name).or_default().push(index);
    }
    by_name
}

fn reachable_packages(
    packages: &[Package],
    by_name: &PackagesByName<'_>,
    standard_library: &[LibraryPart],
) -> Vec<Option<HashSet<usize>>> {
    packages
        .iter()
        .enumerate()
        .map(|(index, package)| {
            let mut reachable = with_dependencies(packages, by_name, index, &package.private);
            if !reachable.iter().all(|&found| packages[found].is_complete) {
                return None;
            }
            for part in standard_library {
                if !part.built_on.contains(&index) {
                    reachable.insert(part.package);
                }
            }
            Some(reachable)
        })
        .collect()
}

/// The package at `start`, its normal dependencies and those named in `more`,
/// each with its own normal dependencies.
fn with_dependencies(
    packages: &[Package],
    by_name: &PackagesByName<'_>,
    start: usize,
    more: &BTreeSet<String>,
) -> HashSet<usize> {
    let mut found = HashSet::from([start]);
    let mut pending: Vec<&String> = packages[start].normal.iter().chain(more).collect();
    while let Some(name) = pending.pop() {
        for &index in by_name.get(name.as_str()).into_iter().flatten() {
            if found.insert(index) {
                pending.extend(&packages[index].normal);
            }
        }
    }
    found
}

/// The packages that every crate can use without a dependency.
fn standard_library(packages: &[Package], by_name: &PackagesByName<'_>) -> Vec<LibraryPart> {
    let mut found = BTreeSet::new();
    for &index in by_name.get(STANDARD_LIBRARY).into_iter().flatten() {
        if !is_standard_library(packages, by_name, index) {
            continue;
        }
        found.insert(index);
        for name in STANDARD_LIBRARY_PARTS {
            found.extend(dependencies_beside(packages, by_name, index, name));
        }
    }
    library_parts(packages, by_name, found)
}

/// Whether the package `std` at `index` is the standard library, by its
/// dependencies. One that cannot be determined counts as unrelated.
fn is_standard_library(packages: &[Package], by_name: &PackagesByName<'_>, index: usize) -> bool {
    let package = &packages[index];
    (package.is_complete && package.normal.is_empty())
        || dependencies_beside(packages, by_name, index, CORE)
            .next()
            .is_some()
}

/// The packages that a file can use without a dependency if it names them.
fn named_parts(packages: &[Package], by_name: &PackagesByName<'_>) -> Vec<LibraryPart> {
    let mut found = BTreeSet::new();
    for &index in by_name.get(SYSROOT).into_iter().flatten() {
        let mut std = dependencies_beside(packages, by_name, index, STANDARD_LIBRARY);
        if !std.any(|std| is_standard_library(packages, by_name, std)) {
            continue;
        }
        for name in NAMED_PARTS {
            found.extend(dependencies_beside(packages, by_name, index, name));
        }
    }
    library_parts(packages, by_name, found)
}

fn library_parts(
    packages: &[Package],
    by_name: &PackagesByName<'_>,
    indices: BTreeSet<usize>,
) -> Vec<LibraryPart> {
    indices
        .into_iter()
        .map(|index| LibraryPart {
            package: index,
            dir: packages[index].dir.clone(),
            name: packages[index].name.clone(),
            built_on: with_dependencies(packages, by_name, index, &BTreeSet::new()),
        })
        .collect()
}

/// The packages called `name` in the directory next to the package at `index`,
/// if that is one of its normal dependencies.
fn dependencies_beside<'p>(
    packages: &'p [Package],
    by_name: &'p PackagesByName<'_>,
    index: usize,
    name: &str,
) -> impl Iterator<Item = usize> + 'p {
    let package = &packages[index];
    let named = package.normal.contains(name).then(|| by_name.get(name));
    let named = named.flatten().into_iter().flatten().copied();
    named.filter(move |&found| parent_dir(&packages[found].dir) == parent_dir(&package.dir))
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
    format!("{REVISION}:{}", content_hash(&lines.join("\n")))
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

#[cfg(test)]
#[allow(clippy::expect_used, reason = "a failed fixture has to stop the test")]
mod tests {
    use super::*;

    /// The packages of a project, each as its directory (which ends in its
    /// name) and its dependency sections, with one library file each.
    fn crates(packages: &[(&str, &str)]) -> RustCrates {
        let dir = tempfile::tempdir().expect("create temp dir");
        for (package, sections) in packages {
            let name = package.rsplit('/').next().expect("package name");
            let root = dir.path().join(package);
            std::fs::create_dir_all(&root).expect("create package dir");
            let manifest = format!("[package]\nname = \"{name}\"\n{sections}");
            std::fs::write(root.join(MANIFEST), manifest).expect("write manifest");
        }
        let files: Vec<String> = packages.iter().map(|(package, _)| lib(package)).collect();
        RustCrates::load(dir.path(), files.iter().map(String::as_str))
    }

    fn lib(package: &str) -> String {
        format!("{package}/src/lib.rs")
    }

    /// The directories of the packages in `packages` that `from` can use.
    fn usable<'p>(packages: &[(&'p str, &str)], from: &str) -> Vec<&'p str> {
        let crates = crates(packages);
        packages
            .iter()
            .map(|(package, _)| *package)
            .filter(|package| *package != from && crates.can_reach(&lib(from), &lib(package)))
            .collect()
    }

    /// The dependencies between the crates of the real standard library.
    const LIBRARY: [(&str, &str); 6] = [
        (
            "library/std",
            "[dependencies]\nalloc = { path = \"../alloc\" }\n\
             core = { path = \"../core\" }\nunwind = { path = \"../unwind\" }\n\
             [dev-dependencies]\nrand = \"0.9\"\n",
        ),
        (
            "library/alloc",
            "[dependencies]\ncore = { path = \"../core\" }\n\
             compiler_builtins = { path = \"../compiler_builtins\" }\n",
        ),
        ("library/core", ""),
        ("library/unwind", ""),
        ("library/compiler_builtins", ""),
        ("library/core_simd", ""),
    ];

    #[test]
    fn every_crate_can_use_the_standard_library_of_the_project() {
        let mut packages = LIBRARY.to_vec();
        packages.push(("tool", ""));
        packages.push(("other", ""));
        assert_eq!(
            usable(&packages, "tool"),
            ["library/std", "library/alloc", "library/core"]
        );
    }

    #[test]
    fn the_standard_library_does_not_use_the_crates_built_on_it() {
        for (from, expected) in [
            (
                "library/std",
                &[
                    "library/alloc",
                    "library/core",
                    "library/unwind",
                    "library/compiler_builtins",
                ][..],
            ),
            (
                "library/alloc",
                &["library/core", "library/compiler_builtins"][..],
            ),
            ("library/core", &[][..]),
            ("library/unwind", &["library/alloc", "library/core"][..]),
            ("library/compiler_builtins", &["library/core"][..]),
        ] {
            assert_eq!(usable(&LIBRARY, from), expected, "{from}");
        }
    }

    #[test]
    fn a_crate_named_like_a_part_of_the_standard_library_must_be_declared() {
        let std = "[dependencies]\ncore = { path = \"../core\" }\n";
        for (packages, expected) in [
            (&[("tool", ""), ("core", ""), ("alloc", "")][..], &[][..]),
            // `std` has no such dependency.
            (
                &[("tool", ""), ("library/std", ""), ("library/core", "")][..],
                &["library/std"][..],
            ),
            // The one that `std` means is in the directory next to it.
            (
                &[
                    ("tool", ""),
                    ("library/std", std),
                    ("library/core", ""),
                    ("engine/core", ""),
                ][..],
                &["library/std", "library/core"][..],
            ),
            (
                &[
                    ("tool", "[dependencies]\ncore = { path = \"../core\" }\n"),
                    ("core", ""),
                ][..],
                &["core"][..],
            ),
        ] {
            assert_eq!(usable(packages, "tool"), expected, "{packages:?}");
        }
    }

    /// The rule goes by the name, so it cannot tell which one is meant.
    #[test]
    fn every_package_named_std_can_be_used() {
        let packages = [("tool", ""), ("library/std", ""), ("vendor/std", "")];
        assert_eq!(usable(&packages, "tool"), ["library/std", "vendor/std"]);
    }

    #[test]
    fn a_package_named_std_with_unrelated_dependencies_must_be_declared() {
        for (dependencies, core) in [
            ("serde = \"1\"\n", "library/core"),
            ("helper = { path = \"../helper\" }\n", "library/core"),
            ("unknown.workspace = true\n", "library/core"),
            // `core` is not in the project, or is another one.
            ("core = { path = \"../core\" }\n", "library/other"),
            ("core = { path = \"../../engine/core\" }\n", "engine/core"),
        ] {
            let std = format!("[dependencies]\n{dependencies}");
            let packages = [
                ("tool", ""),
                (
                    "user",
                    "[dependencies]\nstd = { path = \"../library/std\" }\n",
                ),
                ("library/std", std.as_str()),
                ("library/helper", ""),
                (core, ""),
            ];
            assert!(usable(&packages, "tool").is_empty(), "{dependencies}");
            let declared = usable(&packages, "user");
            assert!(declared.contains(&"library/std"), "{dependencies}");
        }
    }

    #[test]
    fn an_unknown_dependency_of_std_does_not_lift_the_limits_of_other_crates() {
        let packages = [
            ("tool", ""),
            (
                "library/std",
                "[dependencies]\ncore = { path = \"../core\" }\nunknown.workspace = true\n",
            ),
            ("library/core", ""),
            ("unrelated", ""),
        ];
        assert_eq!(usable(&packages, "tool"), ["library/std", "library/core"]);
    }

    /// The name that a file of `from` needs to use the package at `to`.
    fn part_to_name(packages: &[(&str, &str)], from: &str, to: &str) -> Option<String> {
        let crates = crates(packages);
        crates
            .part_to_name(&lib(from), &lib(to))
            .map(str::to_string)
    }

    #[test]
    fn proc_macro_and_test_can_be_used_by_name_with_a_sysroot() {
        let std = "std = { path = \"../std\" }\n";
        let sysroot = format!(
            "[dependencies]\n{std}test = {{ path = \"../test\" }}\n\
             proc_macro = {{ path = \"../proc_macro\" }}\nextra = \"1\"\n"
        );
        let on_std = format!("[dependencies]\n{std}");
        let mut packages = LIBRARY.to_vec();
        packages.extend([
            ("library/sysroot", sysroot.as_str()),
            ("library/test", on_std.as_str()),
            ("library/proc_macro", on_std.as_str()),
            ("library/extra", ""),
            ("engine/test", ""),
            ("tool", ""),
        ]);
        for (to, expected) in [
            ("library/test", Some("test")),
            ("library/proc_macro", Some("proc_macro")),
            ("library/extra", None),
            ("library/unwind", None),
            ("engine/test", None),
        ] {
            let found = part_to_name(&packages, "tool", to);
            assert_eq!(found.as_deref(), expected, "{to}");
        }
        assert_eq!(part_to_name(&packages, "library/std", "library/test"), None);
        // Without its name in the file it stays out of reach.
        assert!(!usable(&packages, "tool").contains(&"library/test"));

        packages.retain(|(package, _)| *package != "library/sysroot");
        assert_eq!(part_to_name(&packages, "tool", "library/test"), None);
    }

    #[test]
    fn a_sysroot_without_std_makes_nothing_usable() {
        let packages = [
            ("tool", ""),
            ("sysroot", "[dependencies]\ntest = { path = \"../test\" }\n"),
            ("test", ""),
        ];
        assert_eq!(part_to_name(&packages, "tool", "test"), None);
    }
}

//! The one evaluator of ignore rules. The scan, directory enumeration, both
//! watcher modes and targeted refreshes all use it, so they agree on which
//! paths a project's ignore files admit.
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use ignore::gitignore::{gitconfig_excludes_path, Gitignore, GitignoreBuilder};

use super::project_exclusion::excludes_contents;
use super::{is_checkout_root, MAX_PENDING_PATHS};

const MAX_RULE_BYTES: usize = 1024 * 1024;

/// Which rule files apply to a project.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Outside any repository, `.gitignore` files apply from every level.
    Standalone,
    /// Git rules apply up to the nearest repository boundary.
    Repository,
    /// Rules above the project ignore it as a whole. Indexing it was an
    /// explicit choice, so only the rules inside the project apply.
    ProjectOnly,
}

struct Project {
    root: PathBuf,
    /// `None` when the root cannot be resolved. Its rules are then unknown,
    /// so nothing is admitted.
    resolved: Option<(PathBuf, Reach)>,
}

/// The rules that apply directly inside one directory, nearest first and
/// without empty files, so that checking an entry does not visit every
/// directory above it.
#[derive(Default)]
struct Chain {
    gitignore: Vec<Arc<Gitignore>>,
    ignore: Vec<Arc<Gitignore>>,
    exclude: Vec<Arc<Gitignore>>,
    repository: bool,
}

pub(super) struct IgnoreScope {
    project: Option<Project>,
    directories: HashMap<PathBuf, Rules>,
    /// Keyed by directory. Valid for `project` only.
    chains: HashMap<PathBuf, Arc<Chain>>,
    global: Option<Gitignore>,
    remaining_directories: usize,
    remaining_rule_bytes: usize,
    pub(super) exhausted: bool,
}

struct Rules {
    ignore: Arc<Gitignore>,
    /// Loaded on first use, so that rules above the nearest repository
    /// boundary never count against the shared budget.
    git: Option<GitRules>,
    repository: bool,
}

struct GitRules {
    gitignore: Arc<Gitignore>,
    exclude: Arc<Gitignore>,
}

impl IgnoreScope {
    /// A scope without limits, matching what a full scan reads.
    pub(super) fn unbounded() -> Self {
        Self::with_budget(usize::MAX, usize::MAX)
    }

    /// A scope that gives up once a batch reads too many rule files.
    pub(super) fn bounded() -> Self {
        Self::with_budget(MAX_PENDING_PATHS, MAX_RULE_BYTES)
    }

    fn with_budget(directories: usize, rule_bytes: usize) -> Self {
        Self {
            project: None,
            directories: HashMap::new(),
            chains: HashMap::new(),
            global: None,
            remaining_directories: directories,
            remaining_rule_bytes: rule_bytes,
            exhausted: false,
        }
    }

    /// Whether the rules that apply to the project at `root` admit `path`
    /// itself. Callers check the directories above `path` separately, as a
    /// walk does by not entering an ignored one.
    pub(super) fn allows(&mut self, root: &Path, path: &Path, is_dir: bool) -> bool {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let Some((canonical_root, reach)) = self.resolve(root) else {
            return false;
        };
        // Below the root the path stays as the walk spells it, so rules apply
        // to a symlink's location in the project and not to its target.
        let candidate = canonical_root.join(relative);
        let Some(chain) = candidate.parent().and_then(|dir| self.chain(dir, reach)) else {
            return false;
        };
        let first_match = |rules: &[Arc<Gitignore>]| {
            rules
                .iter()
                .find_map(|rules| decision(rules, &candidate, is_dir))
        };
        if let Some(allowed) = first_match(&chain.gitignore)
            .or_else(|| first_match(&chain.ignore))
            .or_else(|| first_match(&chain.exclude))
        {
            return allowed;
        }
        !chain.repository
            || self
                .global_rules()
                .is_some_and(|rules| !rules.matched(&candidate, is_dir).is_ignore())
    }

    /// Resolves `root` once, and drops the chains of any other project.
    fn resolve(&mut self, root: &Path) -> Option<(&Path, Reach)> {
        if self
            .project
            .as_ref()
            .is_none_or(|project| project.root != root)
        {
            self.chains.clear();
            self.project = Some(Project {
                root: root.to_path_buf(),
                resolved: root.canonicalize().ok().map(|canonical| {
                    let reach = Reach::of(&canonical);
                    (canonical, reach)
                }),
            });
        }
        let (canonical, reach) = self.project.as_ref()?.resolved.as_ref()?;
        Some((canonical, *reach))
    }

    /// The rules that apply inside `dir`, or `None` once the budget runs out.
    fn chain(&mut self, dir: &Path, reach: Reach) -> Option<Arc<Chain>> {
        if let Some(chain) = self.chains.get(dir) {
            return Some(Arc::clone(chain));
        }
        let mut chain = Chain::default();
        for level in dir.ancestors() {
            if reach == Reach::Standalone || !chain.repository {
                let git = self.git_rules(level)?;
                push_rules(&mut chain.gitignore, &git.gitignore);
                if !chain.repository {
                    push_rules(&mut chain.exclude, &git.exclude);
                }
            }
            let rules = self.rules(level)?;
            push_rules(&mut chain.ignore, &rules.ignore);
            chain.repository |= rules.repository;
            if reach == Reach::ProjectOnly && self.is_project_root(level) {
                break;
            }
        }
        let chain = Arc::new(chain);
        self.chains.insert(dir.to_path_buf(), Arc::clone(&chain));
        Some(chain)
    }

    fn is_project_root(&self, dir: &Path) -> bool {
        self.project
            .as_ref()
            .and_then(|project| project.resolved.as_ref())
            .is_some_and(|(root, _)| root == dir)
    }

    fn rules(&mut self, dir: &Path) -> Option<&Rules> {
        if !self.directories.contains_key(dir) {
            if self.exhausted || self.remaining_directories == 0 {
                self.exhausted = true;
                return None;
            }
            let Some(rules) = Rules::read(dir, &mut self.remaining_rule_bytes) else {
                self.exhausted = true;
                return None;
            };
            self.remaining_directories -= 1;
            self.directories.insert(dir.to_path_buf(), rules);
        }
        self.directories.get(dir)
    }

    fn git_rules(&mut self, dir: &Path) -> Option<&GitRules> {
        let rules = self.rules(dir)?;
        if rules.git.is_none() {
            let repository = rules.repository;
            if self.exhausted {
                return None;
            }
            let Some(git) = GitRules::read(dir, repository, &mut self.remaining_rule_bytes) else {
                self.exhausted = true;
                return None;
            };
            self.directories.get_mut(dir)?.git = Some(git);
        }
        self.directories.get(dir)?.git.as_ref()
    }

    fn global_rules(&mut self) -> Option<&Gitignore> {
        if self.global.is_none() && !self.exhausted {
            let source = std::env::current_dir()
                .ok()
                .and_then(|cwd| gitconfig_excludes_path().map(|path| (cwd, path)));
            self.global = match source {
                Some((cwd, path)) => read_rules(&cwd, &path, &mut self.remaining_rule_bytes),
                None => Some(Gitignore::empty()),
            };
            self.exhausted = self.global.is_none();
        }
        self.global.as_ref()
    }
}

impl Reach {
    /// `root` must be canonical, so that its ancestors are the real ones.
    fn of(root: &Path) -> Self {
        let in_repository = root.ancestors().any(is_checkout_root);
        if !is_checkout_root(root) && excludes_contents(root, in_repository) {
            Self::ProjectOnly
        } else if in_repository {
            Self::Repository
        } else {
            Self::Standalone
        }
    }
}

/// An [`IgnoreScope`] a walker's filter can share between calls.
pub(in crate::tokensave) struct ScanIgnore {
    root: PathBuf,
    /// `None` when the project does not honor ignore files.
    scope: Option<Mutex<IgnoreScope>>,
}

impl ScanIgnore {
    pub(in crate::tokensave) fn new(root: &Path, enabled: bool) -> Self {
        Self {
            root: root.to_path_buf(),
            scope: enabled.then(|| Mutex::new(IgnoreScope::unbounded())),
        }
    }

    pub(in crate::tokensave) fn allows(&self, path: &Path, is_dir: bool) -> bool {
        self.scope.as_ref().is_none_or(|scope| {
            scope
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .allows(&self.root, path, is_dir)
        })
    }
}

impl Rules {
    fn read(dir: &Path, remaining: &mut usize) -> Option<Self> {
        Some(Self {
            ignore: Arc::new(read_rules(dir, &dir.join(".ignore"), remaining)?),
            git: None,
            repository: is_checkout_root(dir),
        })
    }
}

impl GitRules {
    fn read(dir: &Path, repository: bool, remaining: &mut usize) -> Option<Self> {
        let exclude = match repository.then(|| exclude_path(dir)).flatten() {
            Some(path) => read_rules(dir, &path, remaining)?,
            None => Gitignore::empty(),
        };
        Some(Self {
            gitignore: Arc::new(read_rules(dir, &dir.join(".gitignore"), remaining)?),
            exclude: Arc::new(exclude),
        })
    }
}

/// The `info/exclude` file for a checkout rooted at `dir`. Linked worktrees
/// share the one in their common directory.
pub(super) fn exclude_path(dir: &Path) -> Option<PathBuf> {
    let git = dir.join(".git");
    let common_dir = if git.is_file() {
        gix::open(dir).ok()?.common_dir().to_path_buf()
    } else {
        git
    };
    Some(common_dir.join("info").join("exclude"))
}

fn read_rules(dir: &Path, path: &Path, remaining: &mut usize) -> Option<Gitignore> {
    if !path.is_file() {
        return Some(Gitignore::empty());
    }
    let Ok(file) = File::open(path) else {
        return Some(Gitignore::empty());
    };
    // The extra byte distinguishes an exact fit from an incomplete rule file.
    let mut bytes = Vec::new();
    let read = file
        .take((*remaining as u64).saturating_add(1))
        .read_to_end(&mut bytes);
    *remaining = remaining.checked_sub(bytes.len())?;
    if read.is_err() {
        let complete_lines = bytes
            .iter()
            .rposition(|&byte| byte == b'\n')
            .map_or(0, |index| index + 1);
        bytes.truncate(complete_lines);
    }

    let mut builder = GitignoreBuilder::new(dir);
    for (index, line) in bytes.as_slice().lines().enumerate() {
        let Ok(line) = line else { break };
        let rule = if index == 0 {
            line.trim_start_matches('\u{feff}')
        } else {
            &line
        };
        let _ = builder.add_line(Some(path.to_path_buf()), rule);
    }
    Some(builder.build().unwrap_or_else(|_| Gitignore::empty()))
}

fn push_rules(chain: &mut Vec<Arc<Gitignore>>, rules: &Arc<Gitignore>) {
    if !rules.is_empty() {
        chain.push(Arc::clone(rules));
    }
}

fn decision(rules: &Gitignore, candidate: &Path, is_dir: bool) -> Option<bool> {
    let result = rules.matched(candidate, is_dir);
    (!result.is_none()).then_some(!result.is_ignore())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io;

    use super::{read_rules, IgnoreScope};

    #[test]
    fn ignore_rule_budget_is_shared_and_rejects_partial_files() -> io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        assert!(gix::init(root).is_ok());
        let child = root.join("child");
        fs::create_dir(&child)?;

        let local = b"skip.rs\n";
        let exclude = b"omit.rs\n";
        let info = root.join(".git").join("info");
        fs::create_dir_all(&info)?;
        fs::write(info.join("exclude"), exclude)?;
        let root_rules = b"\xef\xbb\xbf!keep.rs\r\n#";
        let mut padded = root_rules.to_vec();
        padded.resize(1024 * 1024 - local.len() - exclude.len(), b'x');
        fs::write(root.join(".gitignore"), padded)?;
        fs::write(root.join(".ignore"), local)?;
        fs::write(child.join(".gitignore"), b"!keep.rs\nkeep.rs\n")?;

        let mut scope = IgnoreScope::bounded();
        assert!(scope.allows(root, &root.join("keep.rs"), false));
        assert!(!scope.exhausted);
        assert!(scope.allows(root, &root.join("keep.rs"), false));
        assert!(!scope.allows(root, &child.join("keep.rs"), false));
        assert!(
            scope.exhausted,
            "the next rule file exceeds the shared budget"
        );
        assert!(!scope.allows(root, &child.join("keep.rs"), false));
        assert!(scope.allows(root, &root.join("keep.rs"), false));
        Ok(())
    }

    #[test]
    fn ignore_rule_budget_does_not_compile_a_truncated_prefix() -> io::Result<()> {
        let fixture = tempfile::tempdir()?;
        let root = fixture.path();
        let rules = root.join(".gitignore");
        fs::write(&rules, b"!keep.rs\nkeep.rs\n")?;
        let mut remaining = b"!keep.rs\n".len();

        assert!(read_rules(root, &rules, &mut remaining).is_none());
        Ok(())
    }
}

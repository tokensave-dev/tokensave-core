//! Tells a project that is ignored as a whole from one whose files are
//! ignored selectively.
use std::ffi::OsStr;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use ignore::gitignore::{gitconfig_excludes_path, GitignoreBuilder};

use super::ignore_scope::exclude_path;
use super::is_checkout_root;

/// Stands for any child of the project when matching a rule whose last segment
/// accepts every name, so the name itself does not affect the result.
const ANY_CHILD: &str = "child";

/// Whether rules above `root` exclude everything in it, as `project/**` does,
/// rather than only some of its files, as `*.rs` or `*` with `!*.toml` does.
/// `root` must be canonical and must not be a checkout root itself.
///
/// Rules are visited from the highest precedence to the lowest. An exception
/// overrides only the rules visited after it, so whichever comes first
/// decides: an exception that can apply inside `root`, or a rule that covers
/// all of its contents.
///
/// The project's own rule files take part because their exceptions can
/// override rules from above. If they cover all of its contents themselves,
/// the project asked for an empty scan. Rule files deeper in the project need
/// no check: Git does not enter a directory unless an exception readmits it.
pub(super) fn excludes_contents(root: &Path, in_repository: bool) -> bool {
    for (dir, file) in rule_files(root, in_repository) {
        for line in read_lines(&file).iter().rev() {
            match effect(&dir, line, root) {
                Effect::Readmits => return false,
                Effect::ExcludesAll => return dir != root,
                Effect::Other => {}
            }
        }
    }
    false
}

enum Effect {
    /// An exception that can apply to something inside the project.
    Readmits,
    /// Ignores everything inside the project.
    ExcludesAll,
    /// Does not concern the project, or ignores only part of it.
    Other,
}

/// Rule files that apply directly inside `root`, each with the directory its
/// patterns are relative to, from the highest precedence to the lowest.
fn rule_files(root: &Path, in_repository: bool) -> Vec<(PathBuf, PathBuf)> {
    let mut files = Vec::new();
    let mut checkout = None;
    for dir in root.ancestors() {
        files.push((dir.to_path_buf(), dir.join(".gitignore")));
        // Git rules stop at the nearest repository boundary.
        if is_checkout_root(dir) {
            checkout = Some(dir);
            break;
        }
    }
    files.extend(
        root.ancestors()
            .map(|dir| (dir.to_path_buf(), dir.join(".ignore"))),
    );
    if let Some((dir, exclude)) = checkout.and_then(|dir| Some((dir, exclude_path(dir)?))) {
        files.push((dir.to_path_buf(), exclude));
    }
    if in_repository {
        // Global rules are resolved against the current directory.
        files.extend(std::env::current_dir().ok().zip(gitconfig_excludes_path()));
    }
    files
}

fn read_lines(file: &Path) -> Vec<String> {
    let Ok(file) = File::open(file) else {
        return Vec::new();
    };
    let mut lines: Vec<String> = BufReader::new(file).lines().map_while(Result::ok).collect();
    if let Some(first) = lines.first_mut() {
        *first = first.trim_start_matches('\u{feff}').to_owned();
    }
    lines
}

fn effect(dir: &Path, line: &str, root: &Path) -> Effect {
    if line.trim().is_empty() || line.starts_with('#') {
        return Effect::Other;
    }
    if let Some(pattern) = line.strip_prefix('!') {
        return if can_match_inside(pattern, dir, root) {
            Effect::Readmits
        } else {
            Effect::Other
        };
    }
    if !accepts_every_name(line) {
        return Effect::Other;
    }
    let mut builder = GitignoreBuilder::new(dir);
    if builder.add_line(None, line).is_err() {
        return Effect::Other;
    }
    let Ok(rule) = builder.build() else {
        return Effect::Other;
    };
    if rule.matched(root.join(ANY_CHILD), false).is_ignore() {
        Effect::ExcludesAll
    } else {
        Effect::Other
    }
}

/// Whether the last segment of `pattern` is a bare `*` or `**`. Any other glob,
/// such as `[a-z]*`, may leave out some names. Patterns ending in a slash match
/// only directories and never cover files.
fn accepts_every_name(pattern: &str) -> bool {
    let pattern = pattern.trim_end();
    let name = pattern.rsplit_once('/').map_or(pattern, |(_, name)| name);
    !name.is_empty() && name.bytes().all(|byte| byte == b'*')
}

/// Whether `pattern`, relative to `dir`, can match a path below `root`.
/// Errs towards `true`, which keeps the ignore rules in force.
fn can_match_inside(pattern: &str, dir: &Path, root: &Path) -> bool {
    let pattern = pattern.trim_end();
    let pattern = pattern.strip_suffix('/').unwrap_or(pattern);
    if !pattern.contains('/') {
        // Without an inner slash, a pattern matches at any depth.
        return true;
    }
    let Ok(project) = root.strip_prefix(dir) else {
        return true;
    };
    let pattern = pattern.strip_prefix('/').unwrap_or(pattern);
    let mut segments = pattern.split('/');
    for component in project.components() {
        match segments.next() {
            None => return false,
            Some("**") => return true,
            Some(segment) => {
                if !segment_matches(segment, component.as_os_str()) {
                    return false;
                }
            }
        }
    }
    segments.next().is_some()
}

/// Whether one `segment` of a pattern matches the directory `name`, with the
/// semantics of the rules themselves. A segment that is not a valid glob on
/// its own, such as half of a brace group, counts as a match.
fn segment_matches(segment: &str, name: &OsStr) -> bool {
    let mut builder = GitignoreBuilder::new("");
    // The slash anchors the segment and keeps a leading `!` or `#` literal.
    if builder.add_line(None, &format!("/{segment}")).is_err() {
        return true;
    }
    builder
        .build()
        .map_or(true, |rule| rule.matched(name, true).is_ignore())
}

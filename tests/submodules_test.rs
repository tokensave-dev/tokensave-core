//! Real Git fixtures for recursive project discovery.
use std::fs;
use std::path::Path;
use std::process::Command;

use tokensave_core::tokensave::{EnsureOutcome, TokenSave};
use tokensave_core::worktree::{self, SubmoduleState};

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(root)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "protocol.file.allow=always",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repo(path: &Path) {
    fs::create_dir_all(path).unwrap();
    git(path, &["init", "-q"]);
    git(path, &["commit", "--allow-empty", "-qm", "base"]);
}

#[tokio::test]
async fn recursive_gitlinks_distinguish_unpopulated_and_unrelated_checkouts() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let parent = base.join("parent");
    let alpha = base.join("alpha");
    let leaf = base.join("leaf");
    for root in [&parent, &alpha, &leaf] {
        repo(root);
    }
    git(&alpha, &["submodule", "add", "../leaf", "deps/nested"]);
    git(&alpha, &["commit", "-qm", "nested"]);
    git(&parent, &["submodule", "add", "../alpha", "modules/a one"]);
    git(&parent, &["submodule", "add", "../leaf", "modules/b"]);
    git(&parent, &["commit", "-qm", "children"]);
    repo(&parent.join("unrelated"));
    let nested = parent.join("modules/a one/deps/nested");
    let found = worktree::discover_submodules(&parent).unwrap();
    assert_eq!(found.len(), 3);
    assert!(found
        .iter()
        .any(|s| s.path == nested && s.state == SubmoduleState::Unpopulated));
    git(&parent, &["submodule", "update", "--init", "--recursive"]);
    let ready = worktree::discover_submodules(&parent).unwrap();
    assert_eq!(ready.len(), 3);
    for path in [
        parent.join("modules/a one"),
        parent.join("modules/b"),
        nested,
    ] {
        assert!(
            ready
                .iter()
                .any(|s| s.path == path && s.state == SubmoduleState::CheckedOut),
            "{ready:?}"
        );
        assert!(!path.join(".tokensave").exists());
    }
    for child in &ready {
        let (project, outcome) = TokenSave::ensure_initialized(&child.path).await.unwrap();
        assert_eq!(outcome, EnsureOutcome::Indexed);
        assert!(worktree::same_path(project.project_root(), &child.path));
    }
    assert!(!TokenSave::is_initialized(&parent));
    assert!(!TokenSave::is_initialized(&parent.join("unrelated")));
    for child in worktree::discover_submodules(&parent).unwrap() {
        let (_, outcome) = TokenSave::ensure_initialized(&child.path).await.unwrap();
        assert_eq!(outcome, EnsureOutcome::Existing);
    }
    let clone = base.join("clone");
    git(
        &base,
        &["clone", "--no-recurse-submodules", "parent", "clone"],
    );
    let empty = worktree::discover_submodules(&clone).unwrap();
    assert_eq!(empty.len(), 2);
    assert!(empty.iter().all(|s| s.state == SubmoduleState::Unpopulated));
    assert!(worktree::discover_submodules(&base).unwrap().is_empty());
    assert!(worktree::discover_submodules(&parent.join("modules"))
        .unwrap()
        .is_empty());
}

#[cfg(unix)]
#[test]
fn never_follow_a_replaced_parent_directory() {
    use std::os::unix::fs as unix_fs;
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent");
    repo(&parent);
    repo(&tmp.path().join("leaf"));
    git(&parent, &["submodule", "add", "../leaf", "modules/a"]);
    let outside = tmp.path().join("moved");
    fs::rename(parent.join("modules"), &outside).unwrap();
    unix_fs::symlink(outside, parent.join("modules")).unwrap();
    let found = worktree::discover_submodules(&parent).unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].state, SubmoduleState::Unavailable);
}

#[test]
fn missing_and_corrupt_indexes_do_not_hide_healthy_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let parent = base.join("parent");
    repo(&parent);
    repo(&base.join("leaf"));
    for name in ["broken", "healthy", "missing"] {
        git(&parent, &["submodule", "add", "../leaf", name]);
    }
    let modules = parent.join(".git/modules");
    fs::write(modules.join("broken/index"), b"invalid index").unwrap();
    fs::remove_file(modules.join("missing/index")).unwrap();

    let children = worktree::discover_submodules(&parent).unwrap();
    assert_eq!(children.len(), 3);
    for child in children {
        let expected = if child.path == parent.join("healthy") {
            SubmoduleState::CheckedOut
        } else {
            SubmoduleState::Unavailable
        };
        assert_eq!(child.state, expected, "{child:?}");
    }
    fs::write(parent.join(".git/index"), b"invalid index").unwrap();
    assert!(worktree::discover_submodules(&parent).is_err());
}

#[test]
fn configured_worktree_must_match_the_requested_root() {
    let tmp = tempfile::tempdir().unwrap();
    let parent = tmp.path().join("parent");
    repo(&parent);
    repo(&tmp.path().join("leaf"));
    git(&parent, &["submodule", "add", "../leaf", "child"]);
    fs::create_dir(tmp.path().join("elsewhere")).unwrap();
    git(&parent, &["config", "core.worktree", "../../elsewhere"]);
    assert!(worktree::discover_submodules(&parent).unwrap().is_empty());
}

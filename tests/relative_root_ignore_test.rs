//! Kept in its own test binary because it changes the working directory.
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use tokensave_core::tokensave::TokenSave;

#[tokio::test]
async fn every_form_of_the_root_finds_the_enclosing_repository() {
    let outer = tempfile::tempdir().expect("outer repository");
    let outer = outer.path().canonicalize().expect("absolute fixture path");
    gix::init(&outer).expect("initialize outer repository");
    fs::write(outer.join(".gitignore"), "secret.rs\n*.py\n").expect("ignore rules");
    let project = outer.join("project");
    fs::create_dir(&project).expect("project directory");
    fs::write(project.join("secret.rs"), "pub fn secret() {}").expect("ignored source");
    env::set_current_dir(&project).expect("enter project");

    let mut roots: Vec<PathBuf> = vec![Path::new(".").into(), project.clone()];
    #[cfg(unix)]
    let links = tempfile::tempdir().expect("link directory");
    #[cfg(unix)]
    {
        let link = links.path().join("link");
        std::os::unix::fs::symlink(&project, &link).expect("symlinked root");
        roots.push(link);
    }
    for root in roots {
        let index = TokenSave::init(&root).await.expect("initialize index");
        index.index_all().await.expect("index project");
        let files = index.get_all_files().await.expect("list indexed files");
        assert!(files.is_empty(), "{}: {files:?}", root.display());

        fs::write(project.join("app.rs"), "pub fn app() {}").expect("application source");
        let targets = ["app.rs".to_string(), "secret.rs".to_string()];
        let stale = index.check_file_staleness(&targets).await;
        assert_eq!(stale, ["app.rs"], "{}", root.display());
        index.sync().await.expect("sync project");
        let files = index.get_all_files().await.expect("list indexed files");
        assert_eq!(files.len(), 1, "{}: {files:?}", root.display());
        drop(index);
        fs::remove_file(project.join("app.rs")).expect("remove application source");
    }
}

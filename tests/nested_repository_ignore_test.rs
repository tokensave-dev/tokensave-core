use std::fs;

use tokensave_core::tokensave::TokenSave;

#[tokio::test]
async fn nested_repository_honors_its_own_ignore_rules() {
    let outer = tempfile::tempdir().expect("outer repository");
    let outer = outer.path().canonicalize().expect("absolute fixture path");
    gix::init(&outer).expect("initialize outer repository");
    let parent = outer.join("sub");
    let root = parent.join("project");
    let generated = root.join("reports");
    let source = root.join("src");
    fs::create_dir_all(&generated).expect("nested repository directories");
    fs::create_dir(&source).expect("source directory");
    gix::init(&root).expect("initialize nested repository");

    fs::write(parent.join(".gitignore"), "*\n").expect("outer ignore rules");
    let rules = root.join(".gitignore");
    fs::write(&rules, "reports/\n").expect("nested ignore rules");
    fs::write(root.join("app.rs"), "pub fn app() {}").expect("application source");
    fs::write(generated.join("report.rs"), "pub fn report() {}").expect("ignored report");

    let index = TokenSave::init(&root).await.expect("initialize index");
    index.index_all().await.expect("index nested repository");
    assert!(index.db().get_file("app.rs").await.unwrap().is_some());
    assert!(index
        .db()
        .get_file("reports/report.rs")
        .await
        .unwrap()
        .is_none());

    let watched = index
        .watch_directories(&root, 100)
        .expect("watch directories");
    assert!(watched.contains(&source));
    assert!(!watched.contains(&generated));

    fs::write(source.join("new.rs"), "pub fn new() {}").expect("new application source");
    index
        .sync_if_stale(&["src/new.rs".into(), "reports/report.rs".into()])
        .await
        .expect("sync selected paths");
    assert!(index.db().get_file("src/new.rs").await.unwrap().is_some());
    assert!(index
        .db()
        .get_file("reports/report.rs")
        .await
        .unwrap()
        .is_none());

    fs::write(rules, "*.rs\nreports/\n").expect("ignore all source files");
    index.sync().await.expect("sync with changed ignore rules");
    assert!(index.db().get_file("app.rs").await.unwrap().is_none());
    assert!(index.db().get_file("src/new.rs").await.unwrap().is_none());
    assert!(index
        .db()
        .get_file("reports/report.rs")
        .await
        .unwrap()
        .is_none());
}

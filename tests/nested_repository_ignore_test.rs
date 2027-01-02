use std::fs;

use tokensave_core::tokensave::{TokenSave, WatchIgnore, WatchedChange};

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

#[tokio::test]
async fn ignored_project_without_its_own_checkout_uses_the_fallback_scan() {
    // Exceptions that are overridden, or that cannot apply inside the
    // project, leave it excluded as a whole.
    let excluding = [
        ("project/**\n", ""),
        ("*.log\n!keep.log\nproject/**\n", ""),
        ("project/**\n!docs/guide.md\n", ""),
        ("*\n!/project/\n", ""),
        ("project/**\n", "target/\n*.log\n"),
        ("/project/*\n", ""),
        ("**/project/**/*\n", ""),
        ("[a-z]*/**\n", ""),
    ];
    for (rules, local_rules) in excluding {
        let outer = tempfile::tempdir().expect("outer repository");
        let outer = outer.path().canonicalize().expect("absolute fixture path");
        gix::init(&outer).expect("initialize outer repository");
        fs::write(outer.join(".gitignore"), rules).expect("outer ignore rules");
        let root = outer.join("project");
        fs::create_dir(&root).expect("project directory");
        fs::write(root.join(".gitignore"), local_rules).expect("project ignore rules");
        fs::write(root.join("app.rs"), "pub fn app() {}").expect("application source");

        let index = TokenSave::init(&root).await.expect("initialize index");
        index.index_all().await.expect("index ignored project");
        assert!(
            index.db().get_file("app.rs").await.unwrap().is_some(),
            "{rules:?} with {local_rules:?} excludes the whole project"
        );
    }
}

#[tokio::test]
async fn outer_git_rules_do_not_exhaust_the_nested_kqueue_budget() {
    const OVERSIZED_RULES: usize = 1024 * 1024 + 1;

    let outer = tempfile::tempdir().expect("outer repository");
    let outer = outer.path().canonicalize().expect("absolute fixture path");
    gix::init(&outer).expect("initialize outer repository");
    let oversized = format!("#{}\n", "x".repeat(OVERSIZED_RULES));
    fs::write(outer.join(".gitignore"), &oversized).expect("outer ignore rules");
    let info = outer.join(".git").join("info");
    fs::create_dir_all(&info).expect("outer info directory");
    fs::write(info.join("exclude"), &oversized).expect("outer exclude rules");
    fs::write(outer.join(".ignore"), "blocked.rs\n").expect("outer .ignore rules");

    let root = outer.join("project");
    fs::create_dir(&root).expect("project directory");
    gix::init(&root).expect("initialize nested repository");
    fs::write(root.join(".gitignore"), "!app.rs\n").expect("nested ignore rules");
    let app = root.join("app.rs");
    let blocked = root.join("blocked.rs");
    fs::write(&app, "pub fn app() {}").expect("application source");
    fs::write(&blocked, "pub fn blocked() {}").expect("ignored source");

    let index = TokenSave::init(&root).await.expect("initialize index");
    let changes = [app, blocked].map(|path| WatchedChange {
        path,
        structural: false,
    });
    let ordinary = index.plan_watch_batch(&changes).await;
    let mut ignore = WatchIgnore::kqueue();
    let kqueue = index
        .plan_watch_batch_with_ignore(&changes, &mut ignore)
        .await;
    assert!(!ignore.exhausted(), "outer Git rules are out of scope");
    assert_eq!(kqueue, ordinary);
    assert_eq!(kqueue.files, ["app.rs"]);
}

#[tokio::test]
async fn project_inside_a_nested_checkout_keeps_an_empty_scan() {
    // Exceptions make a rule set selective even when `*` covers everything.
    // Each case pairs the checkout's rules with the project's own.
    let selective = [
        ("*.rs\n", ""),
        ("*\n!*/\n!*.toml\n", ""),
        ("*\n!workspace/\n!*.toml\n", ""),
        ("*\n!/workspace/\n!/workspace/*.toml\n", ""),
        ("workspace/**\n!workspace/**/*.toml\n", ""),
        ("workspace/**\n", "!*.toml\n"),
        ("workspace/**\n", "!/config/*.toml\n"),
        ("workspace/**\n", "*\n"),
        ("workspace/[0-9a-z]*\n", ""),
        ("workspace/*.*\n", ""),
        ("workspace/**/[!K]*\n", ""),
    ];
    for (rules, local_rules) in selective {
        let outer = tempfile::tempdir().expect("outer repository");
        let outer = outer.path().canonicalize().expect("absolute fixture path");
        gix::init(&outer).expect("initialize outer repository");
        let nested = outer.join("nested");
        fs::create_dir(&nested).expect("nested directory");
        gix::init(&nested).expect("initialize nested repository");
        fs::write(nested.join(".gitignore"), rules).expect("nested ignore rules");
        let root = nested.join("workspace");
        fs::create_dir(&root).expect("project directory");
        fs::write(root.join(".gitignore"), local_rules).expect("project ignore rules");
        let report = root.join("report.rs");
        fs::write(&report, "pub fn report() {}").expect("ignored report");

        let index = TokenSave::init(&root).await.expect("initialize index");
        index.index_all().await.expect("index nested project");
        assert!(
            index.db().get_file("report.rs").await.unwrap().is_none(),
            "{rules:?} with {local_rules:?} explains the empty scan"
        );
        let changes = [WatchedChange {
            path: report,
            structural: false,
        }];
        assert!(index.plan_watch_batch(&changes).await.files.is_empty());
    }
}

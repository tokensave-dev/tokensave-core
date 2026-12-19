//! Local issue archive shared by external tracker adapters.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use libsql::{params, Builder, Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::errors::{Result, TokenSaveError};

const ARCHIVE_FILENAME: &str = "issues.db";
const SCHEMA_VERSION: i64 = 1;
const INITIAL_SCHEMA: &str = "
    CREATE TABLE issue_sources (
        provider TEXT NOT NULL,
        project TEXT NOT NULL,
        generation INTEGER NOT NULL,
        cursor TEXT,
        page_token TEXT,
        PRIMARY KEY (provider, project)
    );
    CREATE TABLE issues (
        provider TEXT NOT NULL,
        project TEXT NOT NULL,
        external_id TEXT NOT NULL,
        updated_at_ms INTEGER NOT NULL,
        payload TEXT NOT NULL,
        PRIMARY KEY (provider, project, external_id)
    );
    CREATE INDEX issues_recent ON issues(provider, project, updated_at_ms DESC, external_id);
";

/// A stable scope for imports. The `project` key includes the tracker instance,
/// repository or project ID, and any filter that changes the set of imported issues.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssueSource {
    pub provider: String,
    pub project: String,
}

/// A provider's current view of an issue. Text fields are untrusted tracker data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Issue {
    /// Stable provider identifier within the source.
    pub external_id: String,
    /// Display identifier, which can change independently of the external ID.
    pub key: String,
    pub title: String,
    pub body: Option<String>,
    /// Provider status name, including custom workflow states.
    pub status: String,
    pub labels: Vec<String>,
    pub url: String,
    /// Unix timestamps in milliseconds.
    pub created_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncCheckpoint {
    source: IssueSource,
    generation: i64,
    cursor: Option<String>,
    page_token: Option<String>,
}

impl SyncCheckpoint {
    /// The provider's last completed incremental cursor.
    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    /// The provider's continuation for an unfinished sync, if any.
    pub fn page_token(&self) -> Option<&str> {
        self.page_token.as_deref()
    }
}

/// Progress after successfully applying a page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageProgress {
    /// Continue with this token and the same incremental cursor.
    More { page_token: String },
    /// Begin the next sync with this cursor. `None` starts a full fetch.
    Complete { cursor: Option<String> },
}

/// Upserts and confirmed deletions for one source. A deletion takes precedence
/// over an upsert with the same external ID in this page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuePage {
    pub issues: Vec<Issue>,
    pub deleted_ids: Vec<String>,
    pub progress: PageProgress,
}

/// Provider-specific errors are available to hosts for retry and reporting.
pub type ProviderFuture<'a, T> = Pin<
    Box<
        dyn Future<Output = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>>
            + Send
            + 'a,
    >,
>;

/// Implemented by the host's read-only tracker adapter.
pub trait IssueProvider: Send + Sync {
    /// Fetch one page for the given scope. No cursor and no page token indicates
    /// an initial import. Tokens are persisted and must exclude credentials.
    /// A page must emit deletions explicitly. Omission from a page carries no
    /// deletion signal.
    fn fetch_page<'a>(
        &'a self,
        source: &'a IssueSource,
        cursor: Option<&'a str>,
        page_token: Option<&'a str>,
    ) -> ProviderFuture<'a, IssuePage>;
}

/// An explicit remote mutation. An adapter may support a subset of operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IssueWrite {
    Create {
        title: String,
        body: Option<String>,
        labels: Vec<String>,
    },
    SetStatus {
        external_id: String,
        status: String,
    },
}

/// Optional tracker capability that a host exposes after authorizing writes.
/// The returned issue represents the provider's authoritative response.
pub trait IssueWriter: IssueProvider {
    fn write<'a>(
        &'a self,
        source: &'a IssueSource,
        change: IssueWrite,
    ) -> ProviderFuture<'a, Issue>;
}

#[derive(Debug, thiserror::Error)]
pub enum IssueSyncError {
    #[error(transparent)]
    Archive(#[from] TokenSaveError),
    #[error("issue provider error: {0}")]
    Provider(#[source] Box<dyn std::error::Error + Send + Sync>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyResult {
    Committed(SyncCheckpoint),
    /// A concurrent sync advanced this source. Reload the checkpoint before retrying.
    StaleCheckpoint,
}

/// A separate database under the selected project's state directory.
pub struct IssueArchive {
    database: libsql::Database,
}

impl IssueArchive {
    /// Create the archive in an existing project state directory, or reopen it
    /// after validating its schema version.
    pub async fn open(project_state: &Path) -> Result<Self> {
        let database = Builder::new_local(project_state.join(ARCHIVE_FILENAME))
            .build()
            .await?;
        let archive = Self { database };
        let connection = archive.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;
        let version = schema_version(&transaction).await?;
        if version == 0 {
            transaction.execute_batch(INITIAL_SCHEMA).await?;
            transaction
                .execute(&format!("PRAGMA user_version = {SCHEMA_VERSION}"), ())
                .await?;
        }
        transaction.commit().await?;
        Ok(archive)
    }

    /// Open an existing archive for offline reads without creating project state.
    pub async fn open_read_only(project_state: &Path) -> Result<Self> {
        let database = Builder::new_local(project_state.join(ARCHIVE_FILENAME))
            .flags(OpenFlags::SQLITE_OPEN_READ_ONLY)
            .build()
            .await?;
        let archive = Self { database };
        if schema_version(&archive.connect()?).await? != SCHEMA_VERSION {
            return Err(schema_error(
                "open the archive for writing to initialize or upgrade its schema",
            ));
        }
        Ok(archive)
    }

    fn connect(&self) -> Result<Connection> {
        let connection = self.database.connect()?;
        connection.busy_timeout(Duration::from_secs(5))?;
        Ok(connection)
    }

    pub async fn checkpoint(&self, source: &IssueSource) -> Result<SyncCheckpoint> {
        read_checkpoint(&self.connect()?, source).await
    }

    /// Fetch and commit one page. The caller can continue after a commit with
    /// a page token, or reload the checkpoint after a concurrent commit.
    pub async fn sync_next_page(
        &self,
        source: &IssueSource,
        provider: &dyn IssueProvider,
    ) -> std::result::Result<ApplyResult, IssueSyncError> {
        let expected = self.checkpoint(source).await?;
        let page = provider
            .fetch_page(source, expected.cursor(), expected.page_token())
            .await
            .map_err(IssueSyncError::Provider)?;
        Ok(self.apply(source, &expected, &page).await?)
    }

    /// Write a page and advance its checkpoint in a single transaction.
    pub async fn apply(
        &self,
        source: &IssueSource,
        expected: &SyncCheckpoint,
        page: &IssuePage,
    ) -> Result<ApplyResult> {
        let connection = self.connect()?;
        let transaction = connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .await?;
        if read_checkpoint(&transaction, source).await? != *expected {
            transaction.rollback().await?;
            return Ok(ApplyResult::StaleCheckpoint);
        }
        let (cursor, page_token) = match &page.progress {
            PageProgress::More { page_token } => (expected.cursor(), Some(page_token.as_str())),
            PageProgress::Complete { cursor } => (cursor.as_deref(), None),
        };
        let next = SyncCheckpoint {
            source: source.clone(),
            generation: expected.generation + 1,
            cursor: cursor.map(str::to_owned),
            page_token: page_token.map(str::to_owned),
        };
        for issue in &page.issues {
            transaction
                .execute(
                    "INSERT INTO issues (provider, project, external_id, updated_at_ms, payload)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(provider, project, external_id) DO UPDATE SET
                       updated_at_ms = excluded.updated_at_ms, payload = excluded.payload
                     WHERE excluded.updated_at_ms >= issues.updated_at_ms",
                    params![
                        source.provider.as_str(),
                        source.project.as_str(),
                        issue.external_id.as_str(),
                        issue.updated_at_ms,
                        serde_json::to_string(issue)?
                    ],
                )
                .await?;
        }
        for id in &page.deleted_ids {
            transaction
                .execute(
                    "DELETE FROM issues WHERE provider = ?1 AND project = ?2 AND external_id = ?3",
                    params![
                        source.provider.as_str(),
                        source.project.as_str(),
                        id.as_str()
                    ],
                )
                .await?;
        }
        transaction
            .execute(
                "INSERT INTO issue_sources (provider, project, generation, cursor, page_token)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(provider, project) DO UPDATE SET generation = excluded.generation,
                   cursor = excluded.cursor, page_token = excluded.page_token",
                params![
                    source.provider.as_str(),
                    source.project.as_str(),
                    next.generation,
                    cursor,
                    page_token
                ],
            )
            .await?;
        transaction.commit().await?;
        Ok(ApplyResult::Committed(next))
    }

    /// Read one issue by its stable provider identifier.
    pub async fn get(&self, source: &IssueSource, external_id: &str) -> Result<Option<Issue>> {
        let connection = self.connect()?;
        let mut rows = connection
            .query(
                "SELECT payload FROM issues WHERE provider = ?1 AND project = ?2 AND external_id = ?3",
                params![source.provider.as_str(), source.project.as_str(), external_id],
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(&row.get::<String>(0)?)?))
    }

    /// Read the most recently updated issues from a single tracker project.
    pub async fn recent(&self, source: &IssueSource, limit: u32) -> Result<Vec<Issue>> {
        let connection = self.connect()?;
        let mut rows = connection
            .query(
                "SELECT payload FROM issues WHERE provider = ?1 AND project = ?2
                 ORDER BY updated_at_ms DESC, external_id LIMIT ?3",
                params![
                    source.provider.as_str(),
                    source.project.as_str(),
                    i64::from(limit)
                ],
            )
            .await?;
        let mut issues = Vec::new();
        while let Some(row) = rows.next().await? {
            issues.push(serde_json::from_str(&row.get::<String>(0)?)?);
        }
        Ok(issues)
    }
}

async fn read_checkpoint(connection: &Connection, source: &IssueSource) -> Result<SyncCheckpoint> {
    let mut rows = connection
        .query(
            "SELECT generation, cursor, page_token FROM issue_sources WHERE provider = ?1 AND project = ?2",
            params![source.provider.as_str(), source.project.as_str()],
        )
        .await?;
    let (generation, cursor, page_token) = match rows.next().await? {
        Some(row) => (row.get(0)?, row.get(1)?, row.get(2)?),
        None => (0, None, None),
    };
    Ok(SyncCheckpoint {
        source: source.clone(),
        generation,
        cursor,
        page_token,
    })
}

async fn schema_version(connection: &Connection) -> Result<i64> {
    let mut rows = connection.query("PRAGMA user_version", ()).await?;
    let version = rows
        .next()
        .await?
        .ok_or_else(|| schema_error("missing archive schema version"))?
        .get(0)?;
    if version > SCHEMA_VERSION {
        return Err(schema_error("archive needs a newer version of TokenSave"));
    }
    Ok(version)
}

fn schema_error(message: &str) -> TokenSaveError {
    TokenSaveError::Database {
        message: message.into(),
        operation: "open issue archive".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(provider: &str, project: &str) -> IssueSource {
        IssueSource {
            provider: provider.into(),
            project: project.into(),
        }
    }

    fn issue(id: &str, updated_at_ms: i64) -> Issue {
        Issue {
            external_id: id.into(),
            key: format!("#{id}"),
            title: "Local archive".into(),
            body: None,
            status: "open".into(),
            labels: vec!["enhancement".into()],
            url: format!("https://example.org/org/repo/issues/{id}"),
            created_at_ms: None,
            updated_at_ms,
        }
    }

    fn complete(cursor: &str, issues: Vec<Issue>, deleted_ids: Vec<String>) -> IssuePage {
        IssuePage {
            issues,
            deleted_ids,
            progress: PageProgress::Complete {
                cursor: Some(cursor.into()),
            },
        }
    }

    #[tokio::test]
    async fn deduplicates_replays_and_isolates_offline_reads(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        assert!(IssueArchive::open_read_only(dir.path()).await.is_err());
        assert!(!dir.path().join(ARCHIVE_FILENAME).exists());
        let archive = IssueArchive::open(dir.path()).await?;
        let github = source("github", "example.org/org/repo");
        let other_project = source("github", "example.org/org/other");
        let other_provider = source("jira", "example.org/org/repo");
        let first = complete("next", vec![issue("42", 10), issue("43", 20)], vec![]);
        let start = archive.checkpoint(&github).await?;
        assert!(matches!(
            archive.apply(&github, &start, &first).await?,
            ApplyResult::Committed(_)
        ));
        assert_eq!(
            archive.apply(&github, &start, &first).await?,
            ApplyResult::StaleCheckpoint
        );

        for other in [&other_project, &other_provider] {
            assert_eq!(
                archive.apply(other, &start, &first).await?,
                ApplyResult::StaleCheckpoint
            );
            let checkpoint = archive.checkpoint(other).await?;
            let separate = complete("separate", vec![issue("42", 30)], vec![]);
            assert!(matches!(
                archive.apply(other, &checkpoint, &separate).await?,
                ApplyResult::Committed(_)
            ));
        }

        let checkpoint = archive.checkpoint(&github).await?;
        let replay = complete("done", vec![issue("42", 9), issue("43", 20)], vec![]);
        assert!(matches!(
            archive.apply(&github, &checkpoint, &replay).await?,
            ApplyResult::Committed(_)
        ));
        let reader = IssueArchive::open_read_only(dir.path()).await?;
        assert_eq!(reader.checkpoint(&github).await?.cursor(), Some("done"));
        assert_eq!(
            reader.recent(&github, 10).await?,
            vec![issue("43", 20), issue("42", 10)]
        );
        assert_eq!(
            reader.get(&other_project, "42").await?,
            Some(issue("42", 30))
        );

        let checkpoint = archive.checkpoint(&github).await?;
        let deletion = complete("deleted", vec![issue("42", 40)], vec!["42".into()]);
        assert!(matches!(
            archive.apply(&github, &checkpoint, &deletion).await?,
            ApplyResult::Committed(_)
        ));
        assert_eq!(reader.recent(&github, 10).await?, vec![issue("43", 20)]);
        assert_eq!(
            reader.get(&other_project, "42").await?,
            Some(issue("42", 30))
        );
        assert_eq!(
            reader.get(&other_provider, "42").await?,
            Some(issue("42", 30))
        );
        assert_eq!(
            reader.checkpoint(&other_project).await?.cursor(),
            Some("separate")
        );
        assert_eq!(
            reader.checkpoint(&other_provider).await?.cursor(),
            Some("separate")
        );
        Ok(())
    }

    struct MockProvider {
        fail: bool,
    }

    impl IssueProvider for MockProvider {
        fn fetch_page<'a>(
            &'a self,
            _source: &'a IssueSource,
            cursor: Option<&'a str>,
            page_token: Option<&'a str>,
        ) -> ProviderFuture<'a, IssuePage> {
            Box::pin(async move {
                assert_eq!(cursor, Some("previous"));
                match page_token {
                    None => Ok(IssuePage {
                        issues: vec![issue("42", 10)],
                        deleted_ids: vec![],
                        progress: PageProgress::More {
                            page_token: "page-2".into(),
                        },
                    }),
                    Some("page-2") if self.fail => {
                        Err(std::io::Error::other("temporary provider failure").into())
                    }
                    Some("page-2") => {
                        Ok(complete("next", vec![issue("43", 20)], vec!["42".into()]))
                    }
                    _ => panic!("unexpected page token"),
                }
            })
        }
    }

    #[tokio::test]
    async fn resumes_after_provider_and_database_failures(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let archive = IssueArchive::open(dir.path()).await?;
        let source = source("github", "example.org/org/repo");
        let checkpoint = archive.checkpoint(&source).await?;
        archive
            .apply(&source, &checkpoint, &complete("previous", vec![], vec![]))
            .await?;
        let provider = MockProvider { fail: false };
        let ApplyResult::Committed(first_page) = archive.sync_next_page(&source, &provider).await?
        else {
            panic!("expected successful first page");
        };
        assert_eq!(first_page.cursor(), Some("previous"));
        assert_eq!(first_page.page_token(), Some("page-2"));
        drop(archive);

        let archive = IssueArchive::open(dir.path()).await?;
        assert_eq!(archive.checkpoint(&source).await?, first_page);
        assert!(matches!(
            archive
                .sync_next_page(&source, &MockProvider { fail: true })
                .await,
            Err(IssueSyncError::Provider(_))
        ));
        let connection = archive.connect()?;
        connection
            .execute_batch(
                "CREATE TRIGGER fail_checkpoint BEFORE UPDATE ON issue_sources
             BEGIN SELECT RAISE(ABORT, 'forced checkpoint failure'); END;",
            )
            .await?;
        assert!(matches!(
            archive.sync_next_page(&source, &provider).await,
            Err(IssueSyncError::Archive(_))
        ));
        let reader = IssueArchive::open_read_only(dir.path()).await?;
        assert_eq!(reader.checkpoint(&source).await?, first_page);
        assert_eq!(reader.recent(&source, 10).await?, vec![issue("42", 10)]);
        connection
            .execute("DROP TRIGGER fail_checkpoint", ())
            .await?;

        let ApplyResult::Committed(final_page) = archive.sync_next_page(&source, &provider).await?
        else {
            panic!("expected successful final page");
        };
        assert_eq!(final_page.cursor(), Some("next"));
        assert_eq!(final_page.page_token(), None);
        assert_eq!(reader.checkpoint(&source).await?, final_page);
        assert_eq!(reader.recent(&source, 10).await?, vec![issue("43", 20)]);
        Ok(())
    }

    #[tokio::test]
    async fn reopening_an_archive_preserves_rows_and_cursors(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let source = source("github", "example.org/org/repo");
        let existing = issue("42", 10);
        {
            let archive = IssueArchive::open(dir.path()).await?;
            let start = archive.checkpoint(&source).await?;
            archive
                .apply(
                    &source,
                    &start,
                    &complete("saved", vec![existing.clone()], vec![]),
                )
                .await?;
        }
        // Reopening must not recreate the schema or lose committed state.
        IssueArchive::open(dir.path()).await?;
        let reader = IssueArchive::open_read_only(dir.path()).await?;
        assert_eq!(reader.get(&source, "42").await?, Some(existing));
        let checkpoint = reader.checkpoint(&source).await?;
        assert_eq!(checkpoint.cursor(), Some("saved"));
        assert_eq!(checkpoint.page_token(), None);
        Ok(())
    }

    #[tokio::test]
    async fn rejects_an_archive_from_a_newer_schema(
    ) -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let archive = IssueArchive::open(dir.path()).await?;
        archive
            .connect()?
            .execute(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1), ())
            .await?;
        assert!(IssueArchive::open(dir.path()).await.is_err());
        assert!(IssueArchive::open_read_only(dir.path()).await.is_err());
        Ok(())
    }
}

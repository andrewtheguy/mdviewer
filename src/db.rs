//! The SQLite search index, shared by `server` (reads, plus job requests) and
//! `job-runner` (all document writes). Text content is searched through an
//! FTS5 trigram table kept in step with `documents` by triggers.

use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use log::{info, warn};
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous};
use sqlx::{QueryBuilder, Sqlite, SqlitePool};

use crate::text::{escape_like, extract_snippet, highlight, natural_sort_key, query_matcher};

/// Bump when the schema or how documents are indexed changes; the server then
/// answers 503 "Reindex required" until a full reindex has run.
pub const SCHEMA_VERSION: i64 = 7;

/// The `title` collections group untitled documents under; the frontend sends
/// it back to ask for them.
pub const NO_TITLE: &str = "__NO_TITLE_e4f7b2c9__";

const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OFFSET: i64 = 10_000;

const DOCUMENTS_DDL: &str = r"
CREATE TABLE IF NOT EXISTS documents (
  rowid INTEGER PRIMARY KEY AUTOINCREMENT,
  id TEXT NOT NULL UNIQUE,
  key TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  name_sort TEXT NOT NULL,
  extension TEXT NOT NULL,
  size INTEGER NOT NULL,
  last_modified INTEGER NOT NULL,
  last_modified_iso TEXT NOT NULL,
  content TEXT NOT NULL,
  content_preview TEXT NOT NULL,
  collection TEXT,
  collection_sort TEXT,
  title TEXT,
  title_sort TEXT NOT NULL,
  creation_date INTEGER,
  creation_date_iso TEXT
);

CREATE VIRTUAL TABLE IF NOT EXISTS documents_fts USING fts5(
  content,
  content='documents',
  content_rowid='rowid',
  tokenize='trigram'
);

CREATE TRIGGER IF NOT EXISTS documents_ai AFTER INSERT ON documents BEGIN
  INSERT INTO documents_fts(rowid, content) VALUES (new.rowid, new.content);
END;

CREATE TRIGGER IF NOT EXISTS documents_ad AFTER DELETE ON documents BEGIN
  INSERT INTO documents_fts(documents_fts, rowid, content) VALUES ('delete', old.rowid, old.content);
END;

CREATE TRIGGER IF NOT EXISTS documents_au AFTER UPDATE ON documents BEGIN
  INSERT INTO documents_fts(documents_fts, rowid, content) VALUES ('delete', old.rowid, old.content);
  INSERT INTO documents_fts(rowid, content) VALUES (new.rowid, new.content);
END;

CREATE INDEX IF NOT EXISTS idx_documents_last_modified ON documents(last_modified DESC);
CREATE INDEX IF NOT EXISTS idx_documents_extension_last_modified ON documents(extension, last_modified DESC);
CREATE INDEX IF NOT EXISTS idx_documents_collection_creation_date ON documents(collection, creation_date DESC);
CREATE INDEX IF NOT EXISTS idx_documents_collection_title ON documents(collection, title);
";

/// Incremental sync state. `needs_full_reindex` is 1 (or the row is missing,
/// as after a reset) while the index must be rebuilt before use.
const SYNC_STATUS_DDL: &str = r"
CREATE TABLE IF NOT EXISTS sync_status (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  last_source_timestamp INTEGER,
  last_synced_at INTEGER,
  needs_full_reindex INTEGER NOT NULL DEFAULT 0
);
";

/// Survive full reindexes: the schema version, and the job queue between the
/// server and the job runner (`jobs.rs`).
const PERSISTENT_DDL: &str = r"
CREATE TABLE IF NOT EXISTS schema_version (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  version INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS job_state (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  requested TEXT CHECK (requested IN ('reindex', 'sync')),
  running TEXT CHECK (running IN ('reindex', 'sync')),
  progress_current INTEGER NOT NULL DEFAULT 0,
  progress_total INTEGER NOT NULL DEFAULT 0,
  last_result TEXT,
  runner_heartbeat_ms INTEGER
);

INSERT OR IGNORE INTO job_state (id) VALUES (1);
";

#[derive(Clone)]
pub struct Db {
    pub(crate) pool: SqlitePool,
}

/// Validated pagination: `limit` already capped by the route.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Page {
    pub limit: i64,
    pub offset: i64,
}

impl Page {
    fn offset(self) -> i64 {
        self.offset.min(MAX_OFFSET)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum SortField {
    Name,
    #[default]
    Date,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum SortOrder {
    Asc,
    #[default]
    Desc,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Sort {
    pub by: SortField,
    pub order: SortOrder,
}

impl Sort {
    /// `ORDER BY` over a natural-sort column for names, a date expression for
    /// dates. Both come from fixed strings, never from the request.
    fn order_by(self, name_column: &str, date_expr: &str) -> String {
        let column = match self.by {
            SortField::Name => name_column,
            SortField::Date => date_expr,
        };
        let direction = match self.order {
            SortOrder::Asc => "ASC",
            SortOrder::Desc => "DESC",
        };
        format!("{column} {direction}")
    }
}

/// A document as the indexer writes it.
#[derive(Clone, Debug, PartialEq)]
pub struct NewDocument {
    pub key: String,
    pub name: String,
    pub extension: String,
    pub size: i64,
    pub last_modified: i64,
    pub last_modified_iso: String,
    pub content: String,
    pub content_preview: String,
    pub collection: Option<String>,
    pub title: Option<String>,
    pub creation_date: Option<i64>,
    pub creation_date_iso: Option<String>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct ListedFile {
    pub key: String,
    pub size: i64,
    pub last_modified: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowseResult {
    pub folders: Vec<String>,
    pub files: Vec<ListedFile>,
    pub total_folders: i64,
    pub total_files: i64,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct RecentDocument {
    pub key: String,
    pub name: String,
    pub size: i64,
    pub last_modified: i64,
    #[serde(rename = "lastModifiedISO")]
    pub last_modified_iso: String,
    pub collection: Option<String>,
    pub title: Option<String>,
    pub creation_date: Option<i64>,
    #[serde(rename = "creationDateISO")]
    pub creation_date_iso: Option<String>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct Document {
    pub id: String,
    pub key: String,
    pub name: String,
    pub extension: String,
    pub size: i64,
    pub last_modified: i64,
    #[serde(rename = "lastModifiedISO")]
    pub last_modified_iso: String,
    pub content: String,
    pub content_preview: String,
    pub collection: Option<String>,
    pub title: Option<String>,
    pub creation_date: Option<i64>,
    #[serde(rename = "creationDateISO")]
    pub creation_date_iso: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct Formatted {
    pub name: String,
    pub content: String,
}

#[derive(Debug, Serialize)]
pub struct SearchHit {
    #[serde(flatten)]
    pub document: Document,
    #[serde(rename = "_formatted")]
    pub formatted: Formatted,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct CollectionSummary {
    pub name: String,
    pub latest_creation_date: Option<String>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct CollectionTitle {
    pub title: String,
    pub latest_creation_date: Option<String>,
}

#[derive(Debug, Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct CollectionDocument {
    pub key: String,
    pub name: String,
    pub title: Option<String>,
    pub creation_date: Option<i64>,
    #[serde(rename = "creationDateISO")]
    pub creation_date_iso: Option<String>,
    pub size: i64,
}

/// Which documents of a collection to list.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TitleFilter<'a> {
    Untitled,
    Title(&'a str),
}

#[derive(Debug, sqlx::FromRow)]
pub struct StoredDocument {
    pub extension: String,
    pub content: String,
    pub collection: Option<String>,
    pub title: Option<String>,
    pub creation_date: Option<i64>,
    pub creation_date_iso: Option<String>,
}

impl Db {
    /// Open (creating the file and its folder if needed) and create any
    /// missing tables.
    pub async fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .with_context(|| format!("failed to create {}", dir.display()))?;
        }
        let options = SqliteConnectOptions::new()
            .filename(path)
            .create_if_missing(true)
            .journal_mode(SqliteJournalMode::Wal)
            .synchronous(SqliteSynchronous::Normal)
            .busy_timeout(BUSY_TIMEOUT)
            .pragma("cache_size", "-64000");
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .with_context(|| format!("failed to open {}", path.display()))?;
        let db = Self { pool };
        db.create_schema().await?;
        Ok(db)
    }

    async fn create_schema(&self) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        sqlx::raw_sql(PERSISTENT_DDL).execute(&mut *tx).await?;
        sqlx::raw_sql(SYNC_STATUS_DDL).execute(&mut *tx).await?;
        // An index from an older schema keeps its tables until the reindex
        // the version check asks for rebuilds them.
        if self.schema_version_in(&mut tx).await? == Some(SCHEMA_VERSION) {
            sqlx::raw_sql(DOCUMENTS_DDL).execute(&mut *tx).await?;
        }
        tx.commit().await.context("failed to create the schema")
    }

    pub async fn close(&self) {
        self.pool.close().await;
    }

    async fn schema_version_in(
        &self,
        conn: &mut sqlx::SqliteConnection,
    ) -> sqlx::Result<Option<i64>> {
        sqlx::query_scalar("SELECT version FROM schema_version WHERE id = 1")
            .fetch_optional(conn)
            .await
    }

    /// Whether the index must be rebuilt before it can be used: built by
    /// another schema version, never built, or flagged by a sync that fell
    /// too far behind.
    pub async fn needs_full_reindex(&self) -> sqlx::Result<bool> {
        let version: Option<i64> =
            sqlx::query_scalar("SELECT version FROM schema_version WHERE id = 1")
                .fetch_optional(&self.pool)
                .await?;
        if version != Some(SCHEMA_VERSION) {
            return Ok(true);
        }
        let flag: Option<i64> =
            sqlx::query_scalar("SELECT needs_full_reindex FROM sync_status WHERE id = 1")
                .fetch_optional(&self.pool)
                .await?;
        Ok(flag.is_none_or(|flag| flag != 0))
    }

    pub async fn set_needs_full_reindex(&self, value: bool) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO sync_status (id, needs_full_reindex) VALUES (1, ?)
             ON CONFLICT(id) DO UPDATE SET needs_full_reindex = excluded.needs_full_reindex",
        )
        .bind(i64::from(value))
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// The newest manifest timestamp (unix seconds) the index has caught up to.
    pub async fn last_source_timestamp(&self) -> sqlx::Result<Option<i64>> {
        Ok(
            sqlx::query_scalar("SELECT last_source_timestamp FROM sync_status WHERE id = 1")
                .fetch_optional(&self.pool)
                .await?
                .flatten(),
        )
    }

    pub async fn set_last_source_timestamp(&self, seconds: i64, now_ms: i64) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO sync_status (id, last_source_timestamp, last_synced_at) VALUES (1, ?, ?)
             ON CONFLICT(id) DO UPDATE SET
               last_source_timestamp = excluded.last_source_timestamp,
               last_synced_at = excluded.last_synced_at",
        )
        .bind(seconds)
        .bind(now_ms)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Drop and recreate the documents and sync state (the schema version
    /// stays), so the index reads as needing a reindex until it is rebuilt.
    pub async fn clear_documents(&self) -> sqlx::Result<()> {
        let mut tx = self.pool.begin().await?;
        // Dropping beats deleting: no delete trigger per row.
        sqlx::raw_sql(
            "DROP TRIGGER IF EXISTS documents_ai;
             DROP TRIGGER IF EXISTS documents_ad;
             DROP TRIGGER IF EXISTS documents_au;
             DROP TABLE IF EXISTS documents_fts;
             DROP TABLE IF EXISTS documents;
             DROP TABLE IF EXISTS sync_status;",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::raw_sql(DOCUMENTS_DDL).execute(&mut *tx).await?;
        sqlx::raw_sql(SYNC_STATUS_DDL).execute(&mut *tx).await?;
        tx.commit().await
    }

    pub async fn set_schema_version(&self) -> sqlx::Result<()> {
        sqlx::query(
            "INSERT INTO schema_version (id, version) VALUES (1, ?)
             ON CONFLICT(id) DO UPDATE SET version = excluded.version",
        )
        .bind(SCHEMA_VERSION)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Insert or update documents by key in one transaction. An update keeps
    /// the row (and so its FTS entry, through the update trigger).
    pub async fn upsert_documents(&self, docs: &[NewDocument]) -> sqlx::Result<()> {
        let mut tx = self.pool.begin().await?;
        for doc in docs {
            sqlx::query(
                "INSERT INTO documents
                   (id, key, name, name_sort, extension, size, last_modified, last_modified_iso,
                    content, content_preview, collection, collection_sort, title, title_sort,
                    creation_date, creation_date_iso)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                 ON CONFLICT(key) DO UPDATE SET
                   name = excluded.name, name_sort = excluded.name_sort,
                   extension = excluded.extension, size = excluded.size,
                   last_modified = excluded.last_modified,
                   last_modified_iso = excluded.last_modified_iso,
                   content = excluded.content, content_preview = excluded.content_preview,
                   collection = excluded.collection, collection_sort = excluded.collection_sort,
                   title = excluded.title, title_sort = excluded.title_sort,
                   creation_date = excluded.creation_date,
                   creation_date_iso = excluded.creation_date_iso",
            )
            .bind(crate::text::key_to_id(&doc.key))
            .bind(&doc.key)
            .bind(&doc.name)
            .bind(natural_sort_key(&doc.name))
            .bind(&doc.extension)
            .bind(doc.size)
            .bind(doc.last_modified)
            .bind(&doc.last_modified_iso)
            .bind(&doc.content)
            .bind(&doc.content_preview)
            .bind(&doc.collection)
            .bind(doc.collection.as_deref().map(natural_sort_key))
            .bind(&doc.title)
            .bind(natural_sort_key(doc.title.as_deref().unwrap_or(NO_TITLE)))
            .bind(doc.creation_date)
            .bind(&doc.creation_date_iso)
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await
    }

    /// Give documents that share a name within one (collection, title) group
    /// distinct names: `name_<md5(key)[..8]>.ext`. Returns how many were renamed.
    pub async fn deduplicate_names(&self) -> sqlx::Result<usize> {
        let mut tx = self.pool.begin().await?;
        let duplicates: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT d.rowid, d.key, d.name FROM documents d
             JOIN (
               SELECT collection, title, name FROM documents
               GROUP BY collection, title, name HAVING COUNT(*) > 1
             ) dup
               ON d.collection IS dup.collection AND d.title IS dup.title AND d.name = dup.name",
        )
        .fetch_all(&mut *tx)
        .await?;
        for (rowid, key, name) in &duplicates {
            let renamed = dedup_name(name, key);
            sqlx::query("UPDATE documents SET name = ?, name_sort = ? WHERE rowid = ?")
                .bind(&renamed)
                .bind(natural_sort_key(&renamed))
                .bind(rowid)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        if !duplicates.is_empty() {
            info!(
                "renamed {} documents to resolve duplicate names",
                duplicates.len()
            );
        }
        Ok(duplicates.len())
    }

    pub async fn document_count(&self) -> sqlx::Result<i64> {
        sqlx::query_scalar("SELECT COUNT(*) FROM documents")
            .fetch_one(&self.pool)
            .await
    }

    pub async fn list_documents(&self, page: Page) -> sqlx::Result<(Vec<ListedFile>, i64)> {
        let total = self.document_count().await?;
        let objects = sqlx::query_as(
            "SELECT key, size, last_modified_iso AS last_modified FROM documents
             ORDER BY key ASC LIMIT ? OFFSET ?",
        )
        .bind(page.limit)
        .bind(page.offset())
        .fetch_all(&self.pool)
        .await?;
        Ok((objects, total))
    }

    /// The subfolders of `path` and a page of the files directly in it.
    pub async fn browse_folder(&self, path: &str, page: Page) -> sqlx::Result<BrowseResult> {
        let prefix = if path.is_empty() {
            String::new()
        } else {
            format!("{path}/")
        };
        let prefix_len = i64::try_from(prefix.chars().count()).unwrap_or(i64::MAX);
        let like_prefix = format!("{}%", escape_like(&prefix));
        let like_nested = format!("{}%/_%", escape_like(&prefix));

        let total_files: i64 = sqlx::query_scalar(
            r"SELECT COUNT(*) FROM documents
              WHERE key LIKE ? ESCAPE '\' AND key NOT LIKE ? ESCAPE '\'",
        )
        .bind(&like_prefix)
        .bind(&like_nested)
        .fetch_one(&self.pool)
        .await?;
        let files = sqlx::query_as(
            r"SELECT key, size, last_modified_iso AS last_modified FROM documents
              WHERE key LIKE ? ESCAPE '\' AND key NOT LIKE ? ESCAPE '\'
              ORDER BY key ASC LIMIT ? OFFSET ?",
        )
        .bind(&like_prefix)
        .bind(&like_nested)
        .bind(page.limit)
        .bind(page.offset())
        .fetch_all(&self.pool)
        .await?;
        let folders: Vec<String> = sqlx::query_scalar(
            r"SELECT DISTINCT substr(key, ?1 + 1, instr(substr(key, ?1 + 1), '/') - 1) AS folder
              FROM documents
              WHERE key LIKE ?2 ESCAPE '\' AND instr(substr(key, ?1 + 1), '/') > 0
              ORDER BY folder ASC",
        )
        .bind(prefix_len)
        .bind(&like_prefix)
        .fetch_all(&self.pool)
        .await?;
        Ok(BrowseResult {
            total_folders: i64::try_from(folders.len()).unwrap_or(i64::MAX),
            folders,
            files,
            total_files,
        })
    }

    /// Documents by last modified, newest first, optionally of one extension.
    pub async fn recent_documents(
        &self,
        extension: Option<&str>,
        page: Page,
    ) -> sqlx::Result<(Vec<RecentDocument>, i64)> {
        let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM documents");
        let mut select = QueryBuilder::<Sqlite>::new(
            "SELECT key, name, size, last_modified, last_modified_iso, collection, title,
                    creation_date, creation_date_iso
             FROM documents",
        );
        if let Some(extension) = extension {
            count.push(" WHERE extension = ").push_bind(extension);
            select.push(" WHERE extension = ").push_bind(extension);
        }
        select
            .push(" ORDER BY last_modified DESC LIMIT ")
            .push_bind(page.limit)
            .push(" OFFSET ")
            .push_bind(page.offset());
        let total = count.build_query_scalar().fetch_one(&self.pool).await?;
        let files = select.build_query_as().fetch_all(&self.pool).await?;
        Ok((files, total))
    }

    pub async fn document(&self, key: &str) -> sqlx::Result<Option<StoredDocument>> {
        sqlx::query_as(
            "SELECT extension, content, collection, title, creation_date, creation_date_iso
             FROM documents WHERE key = ?",
        )
        .bind(key)
        .fetch_optional(&self.pool)
        .await
    }

    /// Case-insensitive substring search over content (through the trigram
    /// index), names, titles and collections, newest first.
    pub async fn search(&self, query: &str, page: Page) -> sqlx::Result<(Vec<SearchHit>, i64)> {
        let pattern = format!("%{}%", escape_like(query));
        const WHERE: &str = r"
            WHERE d.rowid IN (SELECT rowid FROM documents_fts WHERE content LIKE ?1 ESCAPE '\')
               OR d.name LIKE ?1 ESCAPE '\'
               OR d.title LIKE ?1 ESCAPE '\'
               OR d.collection LIKE ?1 ESCAPE '\'";
        let total: i64 = sqlx::query_scalar(&format!("SELECT COUNT(*) FROM documents d {WHERE}"))
            .bind(&pattern)
            .fetch_one(&self.pool)
            .await?;
        let documents: Vec<Document> = sqlx::query_as(&format!(
            "SELECT d.id, d.key, d.name, d.extension, d.size, d.last_modified,
                    d.last_modified_iso, d.content, d.content_preview, d.collection, d.title,
                    d.creation_date, d.creation_date_iso
             FROM documents d {WHERE}
             ORDER BY d.last_modified DESC LIMIT ?2 OFFSET ?3"
        ))
        .bind(&pattern)
        .bind(page.limit)
        .bind(page.offset())
        .fetch_all(&self.pool)
        .await?;
        let matcher = query_matcher(query);
        let hits = documents
            .into_iter()
            .map(|document| SearchHit {
                formatted: Formatted {
                    name: highlight(&document.name, &matcher),
                    content: highlight(&extract_snippet(&document.content, &matcher), &matcher),
                },
                document,
            })
            .collect();
        Ok((hits, total))
    }

    pub async fn collections(
        &self,
        sort: Sort,
        page: Page,
    ) -> sqlx::Result<(Vec<CollectionSummary>, i64)> {
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT collection) FROM documents WHERE collection IS NOT NULL",
        )
        .fetch_one(&self.pool)
        .await?;
        let collections = sqlx::query_as(&format!(
            "SELECT collection AS name, MAX(creation_date_iso) AS latest_creation_date
             FROM documents WHERE collection IS NOT NULL
             GROUP BY collection
             ORDER BY {}
             LIMIT ? OFFSET ?",
            sort.order_by("MAX(collection_sort)", "MAX(creation_date)")
        ))
        .bind(page.limit)
        .bind(page.offset())
        .fetch_all(&self.pool)
        .await?;
        Ok((collections, total))
    }

    /// The titles in a collection; untitled documents group under [`NO_TITLE`].
    pub async fn collection_titles(
        &self,
        collection: &str,
        sort: Sort,
        page: Page,
    ) -> sqlx::Result<(Vec<CollectionTitle>, i64)> {
        // Counts the groups the query below returns: titles that share a sort
        // key (`Ep 1`, `ep 01`) are still separate groups.
        let total: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT COALESCE(title, ?)) FROM documents WHERE collection = ?",
        )
        .bind(NO_TITLE)
        .bind(collection)
        .fetch_one(&self.pool)
        .await?;
        let titles = sqlx::query_as(&format!(
            "SELECT COALESCE(title, ?) AS title, MAX(creation_date_iso) AS latest_creation_date
             FROM documents WHERE collection = ?
             GROUP BY COALESCE(title, ?)
             ORDER BY {}
             LIMIT ? OFFSET ?",
            sort.order_by("MAX(title_sort)", "MAX(creation_date)")
        ))
        .bind(NO_TITLE)
        .bind(collection)
        .bind(NO_TITLE)
        .bind(page.limit)
        .bind(page.offset())
        .fetch_all(&self.pool)
        .await?;
        Ok((titles, total))
    }

    pub async fn collection_documents(
        &self,
        collection: &str,
        title: TitleFilter<'_>,
        sort: Sort,
        page: Page,
    ) -> sqlx::Result<(Vec<CollectionDocument>, i64)> {
        let filter = |builder: &mut QueryBuilder<'_, Sqlite>| {
            builder
                .push(" WHERE collection = ")
                .push_bind(collection.to_string());
            match title {
                TitleFilter::Untitled => {
                    builder.push(" AND title IS NULL");
                }
                TitleFilter::Title(title) => {
                    builder.push(" AND title = ").push_bind(title.to_string());
                }
            }
        };
        let mut count = QueryBuilder::<Sqlite>::new("SELECT COUNT(*) FROM documents");
        filter(&mut count);
        let mut select = QueryBuilder::<Sqlite>::new(
            "SELECT key, name, title, creation_date, creation_date_iso, size FROM documents",
        );
        filter(&mut select);
        select
            .push(" ORDER BY ")
            .push(sort.order_by("name_sort", "creation_date"))
            .push(" LIMIT ")
            .push_bind(page.limit)
            .push(" OFFSET ")
            .push_bind(page.offset());
        let total = count.build_query_scalar().fetch_one(&self.pool).await?;
        let documents = select.build_query_as().fetch_all(&self.pool).await?;
        Ok((documents, total))
    }
}

fn dedup_name(name: &str, key: &str) -> String {
    use md5::{Digest, Md5};
    let checksum = hex::encode(Md5::digest(key.as_bytes()));
    let checksum = &checksum[..8];
    match name.rsplit_once('.') {
        Some((base, ext)) => format!("{base}_{checksum}.{ext}"),
        None => format!("{name}_{checksum}"),
    }
}

/// Log once per process when the index was built by another schema version.
pub async fn warn_if_outdated(db: &Db) -> sqlx::Result<()> {
    let version: Option<i64> =
        sqlx::query_scalar("SELECT version FROM schema_version WHERE id = 1")
            .fetch_optional(&db.pool)
            .await?;
    if version != Some(SCHEMA_VERSION) {
        warn!(
            "search index schema version is {version:?}, expected {SCHEMA_VERSION}: a full reindex is required"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub async fn open_temp() -> (tempfile::TempDir, Db) {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("nested/search.sqlite"))
            .await
            .unwrap();
        (dir, db)
    }

    /// A fresh index: cleared, current schema, sync state written.
    pub async fn open_ready() -> (tempfile::TempDir, Db) {
        let (dir, db) = open_temp().await;
        db.clear_documents().await.unwrap();
        db.set_schema_version().await.unwrap();
        db.set_needs_full_reindex(false).await.unwrap();
        (dir, db)
    }

    pub fn doc(key: &str, collection: &str, title: Option<&str>, date: i64) -> NewDocument {
        NewDocument {
            key: key.to_string(),
            name: crate::text::basename(key).to_string(),
            extension: crate::text::extension(key),
            size: 10,
            last_modified: date,
            last_modified_iso: format!("iso-{date}"),
            content: format!("content of {key}"),
            content_preview: format!("content of {key}"),
            collection: Some(collection.to_string()),
            title: title.map(str::to_string),
            creation_date: Some(date),
            creation_date_iso: Some(format!("iso-{date}")),
        }
    }

    const PAGE: Page = Page {
        limit: 50,
        offset: 0,
    };

    #[tokio::test]
    async fn fresh_index_needs_reindex_until_built() {
        let (_dir, db) = open_temp().await;
        assert!(db.needs_full_reindex().await.unwrap());
        db.clear_documents().await.unwrap();
        db.set_schema_version().await.unwrap();
        // Cleared sync state still reads as needing a reindex.
        assert!(db.needs_full_reindex().await.unwrap());
        db.set_needs_full_reindex(false).await.unwrap();
        assert!(!db.needs_full_reindex().await.unwrap());
        db.set_needs_full_reindex(true).await.unwrap();
        assert!(db.needs_full_reindex().await.unwrap());
    }

    #[tokio::test]
    async fn outdated_schema_version_needs_reindex_and_keeps_old_tables() {
        let (dir, db) = open_ready().await;
        sqlx::query("UPDATE schema_version SET version = 1")
            .execute(&db.pool)
            .await
            .unwrap();
        db.close().await;
        let db = Db::open(&dir.path().join("nested/search.sqlite"))
            .await
            .unwrap();
        assert!(db.needs_full_reindex().await.unwrap());
        // Job state survives everything.
        let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM job_state")
            .fetch_one(&db.pool)
            .await
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[tokio::test]
    async fn upsert_updates_in_place_and_keeps_fts_in_step() {
        let (_dir, db) = open_ready().await;
        let mut first = doc("show/ep1/a.md", "Show", Some("Ep 1"), 1);
        first.content = "alpha bravo".into();
        db.upsert_documents(&[first.clone()]).await.unwrap();
        first.content = "charlie delta".into();
        db.upsert_documents(&[first]).await.unwrap();
        assert_eq!(db.document_count().await.unwrap(), 1);
        let (hits, total) = db.search("bravo", PAGE).await.unwrap();
        assert_eq!((hits.len(), total), (0, 0));
        let (hits, total) = db.search("CHARLIE", PAGE).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(hits[0].formatted.content, "<mark>charlie</mark> delta");
        // The integrity check fails on FTS entries left behind by a replace.
        sqlx::query("INSERT INTO documents_fts(documents_fts) VALUES ('integrity-check')")
            .execute(&db.pool)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn search_matches_names_titles_collections_and_escapes_wildcards() {
        let (_dir, db) = open_ready().await;
        db.upsert_documents(&[
            doc("a/x.md", "Radio", Some("Morning"), 1),
            doc("b/100%.txt", "Other", Some("Evening"), 2),
        ])
        .await
        .unwrap();
        assert_eq!(db.search("radio", PAGE).await.unwrap().1, 1);
        assert_eq!(db.search("evening", PAGE).await.unwrap().1, 1);
        assert_eq!(db.search("%", PAGE).await.unwrap().1, 1);
        let (hits, _) = db.search("100%", PAGE).await.unwrap();
        assert_eq!(hits[0].formatted.name, "<mark>100%</mark>.txt");
        let (hits, total) = db.search("content", PAGE).await.unwrap();
        assert_eq!(total, 2);
        assert_eq!(hits[0].document.key, "b/100%.txt", "newest first");
    }

    #[tokio::test]
    async fn browse_lists_folders_and_direct_files() {
        let (_dir, db) = open_ready().await;
        db.upsert_documents(&[
            doc("root.md", "C", None, 1),
            doc("a/one.md", "C", None, 1),
            doc("a/b/two.md", "C", None, 1),
            doc("a/c/three.md", "C", None, 1),
            doc("a_x/four.md", "C", None, 1),
        ])
        .await
        .unwrap();
        let root = db.browse_folder("", PAGE).await.unwrap();
        assert_eq!(root.folders, ["a", "a_x"]);
        assert_eq!(root.total_files, 1);
        assert_eq!(root.files[0].key, "root.md");
        let a = db.browse_folder("a", PAGE).await.unwrap();
        assert_eq!(a.folders, ["b", "c"]);
        assert_eq!(a.total_folders, 2);
        assert_eq!(
            a.files.iter().map(|f| f.key.as_str()).collect::<Vec<_>>(),
            ["a/one.md"]
        );
    }

    #[tokio::test]
    async fn collections_titles_and_documents_sort_naturally() {
        let (_dir, db) = open_ready().await;
        db.upsert_documents(&[
            doc("s/ep10/a.md", "Show 10", Some("Ep 10"), 1),
            doc("s/ep2/a.md", "Show 2", Some("Ep 2"), 3),
            doc("s/ep2/b.md", "Show 2", Some("Ep 10"), 2),
            doc("s/none/c10.md", "Show 2", None, 4),
            doc("s/none/c9.md", "Show 2", None, 5),
        ])
        .await
        .unwrap();
        let by_name = Sort {
            by: SortField::Name,
            order: SortOrder::Asc,
        };
        let (collections, total) = db.collections(by_name, PAGE).await.unwrap();
        assert_eq!(total, 2);
        assert_eq!(
            collections
                .iter()
                .map(|c| c.name.as_str())
                .collect::<Vec<_>>(),
            ["Show 2", "Show 10"]
        );
        let (collections, _) = db.collections(Sort::default(), PAGE).await.unwrap();
        assert_eq!(collections[0].name, "Show 2", "newest first");

        let (titles, total) = db.collection_titles("Show 2", by_name, PAGE).await.unwrap();
        assert_eq!(total, 3);
        assert_eq!(
            titles.iter().map(|t| t.title.as_str()).collect::<Vec<_>>(),
            // The placeholder's leading `_` sorts before letters.
            [NO_TITLE, "Ep 2", "Ep 10"]
        );

        // Titles with the same sort key are separate groups, and counted so.
        db.upsert_documents(&[
            doc("t/a/a.md", "Show 3", Some("Episode 1"), 1),
            doc("t/b/a.md", "Show 3", Some("Episode 01"), 2),
        ])
        .await
        .unwrap();
        let (titles, total) = db.collection_titles("Show 3", by_name, PAGE).await.unwrap();
        assert_eq!((titles.len(), total), (2, 2));

        let (docs, total) = db
            .collection_documents("Show 2", TitleFilter::Untitled, by_name, PAGE)
            .await
            .unwrap();
        assert_eq!(total, 2);
        assert_eq!(
            docs.iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
            ["c9.md", "c10.md"]
        );
        let (docs, total) = db
            .collection_documents("Show 2", TitleFilter::Title("Ep 2"), Sort::default(), PAGE)
            .await
            .unwrap();
        assert_eq!((total, docs[0].key.as_str()), (1, "s/ep2/a.md"));
    }

    #[tokio::test]
    async fn recent_filters_by_extension_and_pages() {
        let (_dir, db) = open_ready().await;
        db.upsert_documents(&[
            doc("a.md", "C", None, 1),
            doc("b.txt", "C", None, 2),
            doc("c.md", "C", None, 3),
        ])
        .await
        .unwrap();
        let (files, total) = db.recent_documents(Some("md"), PAGE).await.unwrap();
        assert_eq!(total, 2);
        assert_eq!(files[0].key, "c.md");
        let (files, total) = db
            .recent_documents(
                None,
                Page {
                    limit: 1,
                    offset: 1,
                },
            )
            .await
            .unwrap();
        assert_eq!((total, files[0].key.as_str()), (3, "b.txt"));
    }

    #[tokio::test]
    async fn duplicate_names_in_a_group_get_checksums() {
        let (_dir, db) = open_ready().await;
        db.upsert_documents(&[
            doc("x/notes.md", "C", Some("T"), 1),
            doc("y/notes.md", "C", Some("T"), 1),
            doc("z/notes.md", "C", Some("Other"), 1),
        ])
        .await
        .unwrap();
        assert_eq!(db.deduplicate_names().await.unwrap(), 2);
        let (docs, _) = db
            .collection_documents("C", TitleFilter::Title("T"), Sort::default(), PAGE)
            .await
            .unwrap();
        for d in docs {
            assert_eq!(d.name, dedup_name("notes.md", &d.key));
            assert_ne!(d.name, "notes.md");
        }
        assert_eq!(db.deduplicate_names().await.unwrap(), 0);
    }

    #[test]
    fn dedup_names_keep_the_extension() {
        assert_eq!(dedup_name("a.b.md", "k"), "a.b_8ce4b16b.md");
        assert_eq!(dedup_name("README", "k"), "README_8ce4b16b");
    }
}

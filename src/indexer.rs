//! Builds the search index from the bucket: a full reindex, and the
//! incremental sync driven by `{prefix}timestamp_v1.json`.
//!
//! Only `.txt` and `.md` files are indexed, and only in folders whose
//! `metadata.json` is valid: it names the collection and title every file in
//! the folder belongs to.

use std::collections::{BTreeMap, HashMap};

use anyhow::{Context, bail};
use futures::{StreamExt, stream};
use jiff::Timestamp;
use log::{error, info, warn};
use serde::Deserialize;

use crate::db::{Db, NewDocument};
use crate::jobs::{Progress, ReindexResult, now_ms};
use crate::s3::{Bucket, ObjectInfo};
use crate::text::{basename, extension, folder, iso_millis, parse_date};

const INDEXABLE_EXTENSIONS: [&str; 2] = ["txt", "md"];
const CONTENT_PREVIEW_CHARS: usize = 500;
const INSERT_BATCH: usize = 100;
const METADATA_FETCH_CONCURRENCY: usize = 10;
/// Report progress at most this often (in files) during a reindex.
const PROGRESS_EVERY: i64 = 10;

/// What the indexer needs: the index, the bucket and the key prefix to index.
pub struct Indexer {
    pub db: Db,
    pub bucket: Bucket,
    pub prefix: String,
}

/// A folder's `metadata.json`.
#[derive(Clone, Debug, PartialEq)]
pub struct FolderMetadata {
    pub collection: String,
    pub title: String,
    /// Unparsed; empty when missing.
    pub creation_date: String,
}

/// The metadata of a folder, or why it has none usable.
fn parse_metadata(json: &str) -> Result<FolderMetadata, String> {
    let value: serde_json::Value =
        serde_json::from_str(json).map_err(|e| format!("invalid JSON: {e}"))?;
    if value["type"] != "transcribefoldermetadata" {
        return Err(format!(
            "expected type \"transcribefoldermetadata\", got {}",
            value["type"]
        ));
    }
    // The number 1, however it is written (`1`, `1.0`); never a string.
    if value["version"].as_f64() != Some(1.0) {
        return Err(format!("expected version 1, got {}", value["version"]));
    }
    let (Some(collection), Some(title)) = (value["collection"].as_str(), value["title"].as_str())
    else {
        return Err("missing collection or title".to_string());
    };
    Ok(FolderMetadata {
        collection: collection.to_string(),
        title: title.to_string(),
        creation_date: value["creation_date"]
            .as_str()
            .unwrap_or_default()
            .to_string(),
    })
}

/// One entry of the timestamp manifest.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct ManifestEntry {
    pub storage_prefix: String,
    pub chapter_updated_date: String,
}

fn parse_manifest(json: &str) -> anyhow::Result<Vec<(ManifestEntry, i64)>> {
    let entries: Vec<ManifestEntry> =
        serde_json::from_str(json).context("timestamp manifest is not an array of entries")?;
    entries
        .into_iter()
        .enumerate()
        .map(|(i, entry)| {
            let Some(ts) = parse_date(&entry.chapter_updated_date) else {
                bail!(
                    "timestamp manifest entry {i}: unparseable chapter_updated_date {:?}",
                    entry.chapter_updated_date
                );
            };
            Ok((entry, ts.as_second()))
        })
        .collect()
}

/// What a sync check decided.
#[derive(Debug, PartialEq)]
pub enum SyncPlan {
    NothingToDo(&'static str),
    /// The index is older than anything the manifest still lists.
    NeedsFullReindex,
    Reindex {
        prefixes: Vec<String>,
        /// The newest timestamp among them, unix seconds.
        newest: i64,
    },
}

/// Entries updated at or after `indexed_up_to` (equal ones again, in case
/// more entries share that second) are re-crawled.
fn plan_sync(
    manifest: Vec<(ManifestEntry, i64)>,
    index_prefix: &str,
    indexed_up_to: Option<i64>,
) -> SyncPlan {
    let entries: Vec<_> = manifest
        .into_iter()
        .filter(|(entry, _)| entry.storage_prefix.starts_with(index_prefix))
        .collect();
    let Some(earliest) = entries.iter().map(|(_, ts)| *ts).min() else {
        return SyncPlan::NothingToDo("no manifest entries under the index prefix");
    };
    let Some(indexed_up_to) = indexed_up_to.filter(|&ts| ts >= earliest) else {
        return SyncPlan::NeedsFullReindex;
    };
    let due: Vec<_> = entries
        .into_iter()
        .filter(|(_, ts)| *ts >= indexed_up_to)
        .collect();
    let Some(newest) = due.iter().map(|(_, ts)| *ts).max() else {
        return SyncPlan::NothingToDo("no entries need syncing");
    };
    SyncPlan::Reindex {
        prefixes: due.into_iter().map(|(e, _)| e.storage_prefix).collect(),
        newest,
    }
}

fn is_indexable(key: &str) -> bool {
    INDEXABLE_EXTENSIONS.contains(&extension(key).as_str())
}

/// Combine an object, its folder's metadata and its content. The metadata's
/// creation date wins when it parses; the last-modified time is kept at or
/// after it, so ordering by last modified reflects the newest activity.
fn build_document(object: &ObjectInfo, metadata: &FolderMetadata, content: String) -> NewDocument {
    let modified = object
        .last_modified_ms
        .and_then(|ms| Timestamp::from_millisecond(ms).ok())
        .unwrap_or_else(Timestamp::now);
    let (created, created_iso) = match parse_date(&metadata.creation_date) {
        Some(ts) => (ts, metadata.creation_date.clone()),
        None => {
            if !metadata.creation_date.is_empty() {
                warn!(
                    "invalid metadata creation_date {:?} for {}, using its last modified time",
                    metadata.creation_date, object.key
                );
            }
            (modified, iso_millis(modified))
        }
    };
    let modified = modified.max(created);
    NewDocument {
        key: object.key.clone(),
        name: basename(&object.key).to_string(),
        extension: extension(&object.key),
        size: object.size,
        last_modified: modified.as_millisecond(),
        last_modified_iso: iso_millis(modified),
        content_preview: content.chars().take(CONTENT_PREVIEW_CHARS).collect(),
        content,
        collection: Some(metadata.collection.clone()),
        title: Some(metadata.title.clone()),
        creation_date: Some(created.as_millisecond()),
        creation_date_iso: Some(created_iso),
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct PathsResult {
    pub indexed: i64,
    pub errors: i64,
}

impl Indexer {
    fn manifest_key(&self) -> String {
        if self.prefix.is_empty() || self.prefix.ends_with('/') {
            format!("{}timestamp_v1.json", self.prefix)
        } else {
            format!("{}/timestamp_v1.json", self.prefix)
        }
    }

    /// The manifest with each entry's timestamp in unix seconds; `None` when
    /// the bucket has none.
    async fn fetch_manifest(&self) -> anyhow::Result<Option<Vec<(ManifestEntry, i64)>>> {
        let key = self.manifest_key();
        match self.bucket.get_text(&key).await? {
            Some(json) => parse_manifest(&json)
                .with_context(|| format!("invalid {key}"))
                .map(Some),
            None => Ok(None),
        }
    }

    async fn fetch_metadata(&self, folder: &str) -> Option<FolderMetadata> {
        let key = if folder.is_empty() {
            "metadata.json".to_string()
        } else {
            format!("{folder}/metadata.json")
        };
        match self.bucket.get_text(&key).await {
            Ok(Some(json)) => parse_metadata(&json)
                .inspect_err(|reason| warn!("ignoring {key}: {reason}"))
                .ok(),
            Ok(None) => None,
            Err(e) => {
                warn!("failed to fetch {key}: {e:#}");
                None
            }
        }
    }

    /// The indexable objects whose folder has valid metadata, with that
    /// metadata, plus how many indexable objects were skipped for lacking it.
    async fn with_metadata(
        &self,
        objects: Vec<ObjectInfo>,
    ) -> (Vec<(ObjectInfo, FolderMetadata)>, usize) {
        let mut by_folder: BTreeMap<String, Vec<ObjectInfo>> = BTreeMap::new();
        for object in objects.into_iter().filter(|o| is_indexable(&o.key)) {
            by_folder
                .entry(folder(&object.key).to_string())
                .or_default()
                .push(object);
        }
        let metadata: HashMap<String, Option<FolderMetadata>> =
            stream::iter(by_folder.keys().cloned())
                .map(|folder| async move {
                    let metadata = self.fetch_metadata(&folder).await;
                    (folder, metadata)
                })
                .buffer_unordered(METADATA_FETCH_CONCURRENCY)
                .collect()
                .await;
        info!(
            "metadata.json found in {}/{} folders",
            metadata.values().filter(|m| m.is_some()).count(),
            by_folder.len()
        );
        let mut valid = Vec::new();
        let mut skipped = 0;
        for (folder, objects) in by_folder {
            match &metadata[&folder] {
                Some(metadata) => {
                    valid.extend(objects.into_iter().map(|o| (o, metadata.clone())));
                }
                None => skipped += objects.len(),
            }
        }
        (valid, skipped)
    }

    /// Fetch and store `objects`, in batches. Returns (indexed, errors);
    /// `on_file` sees the number of files processed so far.
    async fn index_objects(
        &self,
        objects: Vec<(ObjectInfo, FolderMetadata)>,
        mut on_file: impl AsyncFnMut(i64),
    ) -> (i64, i64) {
        let (mut indexed, mut errors) = (0, 0);
        let mut pending = Vec::with_capacity(INSERT_BATCH);
        let mut processed = 0;
        let total = objects.len();
        for (object, metadata) in objects {
            match self.bucket.get_text(&object.key).await {
                Ok(Some(content)) => pending.push(build_document(&object, &metadata, content)),
                Ok(None) => {
                    error!("failed to fetch {:?}: it no longer exists", object.key);
                    errors += 1;
                }
                Err(e) => {
                    error!("failed to fetch {:?}: {e:#}", object.key);
                    errors += 1;
                }
            }
            processed += 1;
            if pending.len() >= INSERT_BATCH || processed == total {
                let count = i64::try_from(pending.len()).unwrap_or(i64::MAX);
                match self.db.upsert_documents(&pending).await {
                    Ok(()) => indexed += count,
                    Err(e) => {
                        error!("failed to store {count} documents: {e}");
                        errors += count;
                    }
                }
                pending.clear();
            }
            on_file(i64::try_from(processed).unwrap_or(i64::MAX)).await;
        }
        (indexed, errors)
    }

    /// Re-crawl the folders under each prefix, updating documents in place.
    pub async fn reindex_paths(&self, prefixes: &[String]) -> anyhow::Result<PathsResult> {
        let mut result = PathsResult::default();
        for prefix in prefixes {
            let objects = match self.bucket.list(prefix).await {
                Ok(objects) => objects,
                Err(e) => {
                    error!("failed to list {prefix:?}: {e:#}");
                    result.errors += 1;
                    continue;
                }
            };
            let (valid, _) = self.with_metadata(objects).await;
            let (indexed, errors) = self.index_objects(valid, async |_| {}).await;
            info!("synced {prefix:?}: indexed {indexed}, errors {errors}");
            result.indexed += indexed;
            result.errors += errors;
        }
        self.db.deduplicate_names().await?;
        Ok(result)
    }

    /// One sync check: re-crawl what the manifest says changed, or flag the
    /// index for a full reindex when it is too far behind. The index's
    /// timestamp only advances after an error-free sync, so failures retry.
    pub async fn sync(&self) -> anyhow::Result<()> {
        if self.db.needs_full_reindex().await? {
            info!("sync skipped: a full reindex is required first");
            return Ok(());
        }
        let Some(manifest) = self.fetch_manifest().await? else {
            info!("sync skipped: no {}", self.manifest_key());
            return Ok(());
        };
        let indexed_up_to = self.db.last_source_timestamp().await?;
        match plan_sync(manifest, &self.prefix, indexed_up_to) {
            SyncPlan::NothingToDo(reason) => info!("sync: {reason}"),
            SyncPlan::NeedsFullReindex => {
                warn!(
                    "sync: the index (up to {indexed_up_to:?}) is older than the manifest; a full reindex is required"
                );
                self.db.set_needs_full_reindex(true).await?;
            }
            SyncPlan::Reindex { prefixes, newest } => {
                info!("sync: {} entries to re-crawl", prefixes.len());
                let result = self.reindex_paths(&prefixes).await?;
                if result.errors == 0 {
                    self.db.set_last_source_timestamp(newest, now_ms()).await?;
                    info!(
                        "sync complete: indexed {}, now up to {newest}",
                        result.indexed
                    );
                } else {
                    warn!(
                        "sync finished with {} errors (indexed {}); it will be retried",
                        result.errors, result.indexed
                    );
                }
            }
        }
        Ok(())
    }

    /// Rebuild the whole index. While it runs the index reads as needing a
    /// reindex, so the API answers 503 until it is complete.
    pub async fn reindex(&self) -> ReindexResult {
        let mut result = ReindexResult {
            success: false,
            total: 0,
            indexed: 0,
            skipped: 0,
            errors: 0,
            completed_at: String::new(),
        };
        match self.try_reindex(&mut result).await {
            Ok(()) => {
                result.success = true;
                info!("reindex complete: {result:?}");
            }
            Err(e) => error!("reindex failed: {e:#}"),
        }
        result.completed_at = iso_millis(Timestamp::now());
        result
    }

    async fn try_reindex(&self, result: &mut ReindexResult) -> anyhow::Result<()> {
        info!("reindex: clearing the index");
        self.db.clear_documents().await?;
        let objects = self.bucket.list(&self.prefix).await?;
        let listed = objects.len();
        let indexable = objects.iter().filter(|o| is_indexable(&o.key)).count();
        info!(
            "reindex: {listed} objects under {:?}, {indexable} indexable",
            self.prefix
        );
        let (valid, skipped) = self.with_metadata(objects).await;
        let to_index = i64::try_from(valid.len()).unwrap_or(i64::MAX);
        result.total = i64::try_from(indexable).unwrap_or(i64::MAX);
        result.skipped = i64::try_from(skipped).unwrap_or(i64::MAX);
        self.report(0, to_index).await;
        let (indexed, errors) = self
            .index_objects(valid, async |done| {
                if done % PROGRESS_EVERY == 0 || done == to_index {
                    self.report(done, to_index).await;
                }
            })
            .await;
        result.indexed = indexed;
        result.errors = errors;

        self.db.deduplicate_names().await?;
        self.db.set_schema_version().await?;
        self.db.set_needs_full_reindex(false).await?;
        match self.fetch_manifest().await {
            Ok(Some(manifest)) => {
                if let Some(newest) = manifest.iter().map(|(_, ts)| *ts).max() {
                    self.db.set_last_source_timestamp(newest, now_ms()).await?;
                    info!("reindex: index is up to manifest timestamp {newest}");
                }
            }
            Ok(None) => {}
            Err(e) => warn!("reindex: failed to read the timestamp manifest: {e:#}"),
        }
        Ok(())
    }

    async fn report(&self, current: i64, total: i64) {
        if let Err(e) = self.db.set_progress(Progress { current, total }).await {
            warn!("failed to record reindex progress: {e}");
        }
        if current == total || current % 100 == 0 {
            info!("reindex: processed {current}/{total} files");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(prefix: &str, ts: i64) -> (ManifestEntry, i64) {
        (
            ManifestEntry {
                storage_prefix: prefix.to_string(),
                chapter_updated_date: String::new(),
            },
            ts,
        )
    }

    #[test]
    fn metadata_must_be_the_known_type_and_version() {
        let valid = r#"{"type":"transcribefoldermetadata","version":1,"collection":"C","title":"T","creation_date":"2024-01-15"}"#;
        assert_eq!(
            parse_metadata(valid).unwrap(),
            FolderMetadata {
                collection: "C".into(),
                title: "T".into(),
                creation_date: "2024-01-15".into()
            }
        );
        let no_date =
            r#"{"type":"transcribefoldermetadata","version":1,"collection":"C","title":"T"}"#;
        assert_eq!(parse_metadata(no_date).unwrap().creation_date, "");
        let float_version =
            r#"{"type":"transcribefoldermetadata","version":1.0,"collection":"C","title":"T"}"#;
        assert!(parse_metadata(float_version).is_ok());
        for invalid in [
            "not json",
            r#"{"type":"other","version":1,"collection":"C","title":"T"}"#,
            r#"{"type":"transcribefoldermetadata","version":2,"collection":"C","title":"T"}"#,
            r#"{"type":"transcribefoldermetadata","version":1.5,"collection":"C","title":"T"}"#,
            r#"{"type":"transcribefoldermetadata","version":"1","collection":"C","title":"T"}"#,
            r#"{"type":"transcribefoldermetadata","version":1,"collection":"C"}"#,
        ] {
            assert!(parse_metadata(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn manifest_entries_need_parseable_dates() {
        let parsed = parse_manifest(
            r#"[{"storage_prefix":"a/","chapter_updated_date":"2024-01-15T10:30:00.500Z"}]"#,
        )
        .unwrap();
        assert_eq!(parsed[0].1, 1_705_314_600);
        assert!(parse_manifest(r#"[{"storage_prefix":"a/","chapter_updated_date":"x"}]"#).is_err());
        assert!(parse_manifest(r#"{"storage_prefix":"a/"}"#).is_err());
        assert!(parse_manifest("[]").unwrap().is_empty());
    }

    #[test]
    fn sync_plans() {
        let manifest = || {
            vec![
                entry("docs/a/", 100),
                entry("docs/b/", 200),
                entry("other/", 50),
            ]
        };
        assert_eq!(
            plan_sync(manifest(), "docs/", Some(200)),
            SyncPlan::Reindex {
                prefixes: vec!["docs/b/".into()],
                newest: 200
            }
        );
        assert_eq!(
            plan_sync(manifest(), "docs/", Some(100)),
            SyncPlan::Reindex {
                prefixes: vec!["docs/a/".into(), "docs/b/".into()],
                newest: 200
            }
        );
        assert_eq!(
            plan_sync(manifest(), "docs/", Some(300)),
            SyncPlan::NothingToDo("no entries need syncing")
        );
        assert_eq!(
            plan_sync(manifest(), "docs/", Some(99)),
            SyncPlan::NeedsFullReindex
        );
        assert_eq!(
            plan_sync(manifest(), "docs/", None),
            SyncPlan::NeedsFullReindex
        );
        // Without a prefix, `other/` (50) is the earliest entry.
        assert!(matches!(
            plan_sync(manifest(), "", Some(60)),
            SyncPlan::Reindex { .. }
        ));
        assert!(matches!(
            plan_sync(manifest(), "none/", Some(60)),
            SyncPlan::NothingToDo(_)
        ));
    }

    #[test]
    fn documents_take_dates_from_metadata() {
        let object = ObjectInfo {
            key: "show/ep1/Notes.MD".into(),
            size: 42,
            last_modified_ms: Some(1_705_314_600_000),
        };
        let metadata = FolderMetadata {
            collection: "Show".into(),
            title: "Ep 1".into(),
            creation_date: "2024-01-10T00:00:00Z".into(),
        };
        let doc = build_document(&object, &metadata, "字".repeat(600));
        assert_eq!(doc.name, "Notes.MD");
        assert_eq!(doc.extension, "md");
        assert_eq!(doc.content_preview.chars().count(), 500);
        assert_eq!(
            doc.creation_date_iso.as_deref(),
            Some("2024-01-10T00:00:00Z")
        );
        assert_eq!(doc.creation_date, Some(1_704_844_800_000));
        assert_eq!(doc.last_modified, 1_705_314_600_000);
        assert_eq!(doc.last_modified_iso, "2024-01-15T10:30:00.000Z");

        // Created after the upload time: last modified moves up to it.
        let later = FolderMetadata {
            creation_date: "2024-02-01T00:00:00Z".into(),
            ..metadata.clone()
        };
        let doc = build_document(&object, &later, String::new());
        assert_eq!(Some(doc.last_modified), doc.creation_date);

        // Unparseable: the upload time stands in.
        let invalid = FolderMetadata {
            creation_date: "soon".into(),
            ..metadata
        };
        let doc = build_document(&object, &invalid, String::new());
        assert_eq!(doc.creation_date, Some(1_705_314_600_000));
        assert_eq!(
            doc.creation_date_iso.as_deref(),
            Some("2024-01-15T10:30:00.000Z")
        );
    }

    #[test]
    fn only_text_and_markdown_are_indexed() {
        assert!(is_indexable("a/b.md"));
        assert!(is_indexable("a/b.TXT"));
        assert!(!is_indexable("a/metadata.json"));
        assert!(!is_indexable("a/md"));
    }
}

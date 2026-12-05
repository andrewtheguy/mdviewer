//! The job queue between `server` and `job-runner`: one `job_state` row in the
//! shared database.
//!
//! - The server queues a job (`request`) only while nothing is queued or
//!   running and the runner's heartbeat is fresh, so a click never waits on a
//!   runner that isn't there.
//! - The runner claims the queued job (`claim_requested`) or starts its own
//!   periodic sync (`claim_periodic_sync`), reports progress, and records the
//!   outcome (`finish`). It is the only writer of `running`.
//! - Status (`status`) reports a queued job as already running, so the UI's
//!   overlay appears as soon as the click is accepted.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::db::Db;

/// The runner refreshes its heartbeat this often…
pub const HEARTBEAT_INTERVAL_MS: i64 = 2_000;
/// …and is taken for dead after this long without one.
const HEARTBEAT_STALE_MS: i64 = 10_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JobKind {
    Reindex,
    Sync,
}

impl JobKind {
    fn as_str(self) -> &'static str {
        match self {
            Self::Reindex => "reindex",
            Self::Sync => "sync",
        }
    }

    fn parse(value: &str) -> Option<Self> {
        match value {
            "reindex" => Some(Self::Reindex),
            "sync" => Some(Self::Sync),
            _ => None,
        }
    }
}

/// The outcome of the last full reindex.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReindexResult {
    pub success: bool,
    pub total: i64,
    pub indexed: i64,
    pub skipped: i64,
    pub errors: i64,
    pub completed_at: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct Progress {
    pub current: i64,
    pub total: i64,
}

/// What `GET /api/app/search/reindex/status` returns.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JobStatus {
    /// A full reindex is queued or running.
    pub running: bool,
    /// A sync (requested or periodic) is queued or running.
    pub syncing: bool,
    pub progress: Progress,
    pub last_result: Option<ReindexResult>,
    pub runner_alive: bool,
}

#[derive(Debug, PartialEq)]
pub enum RequestError {
    /// No heartbeat from a job runner recently.
    RunnerDown,
    /// Something is already queued or running.
    Busy,
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or_default()
}

#[derive(sqlx::FromRow)]
struct Row {
    requested: Option<String>,
    running: Option<String>,
    progress_current: i64,
    progress_total: i64,
    last_result: Option<String>,
    runner_heartbeat_ms: Option<i64>,
}

fn alive(heartbeat_ms: Option<i64>, now: i64) -> bool {
    heartbeat_ms.is_some_and(|beat| now - beat < HEARTBEAT_STALE_MS)
}

impl Db {
    /// Queue `kind` for the runner. The outer error is a database failure.
    pub async fn request_job(&self, kind: JobKind) -> sqlx::Result<Result<(), RequestError>> {
        let now = now_ms();
        let queued = sqlx::query(
            "UPDATE job_state SET requested = ?
             WHERE id = 1 AND requested IS NULL AND running IS NULL
               AND runner_heartbeat_ms > ?",
        )
        .bind(kind.as_str())
        .bind(now - HEARTBEAT_STALE_MS)
        .execute(&self.pool)
        .await?
        .rows_affected();
        if queued == 1 {
            return Ok(Ok(()));
        }
        let heartbeat: Option<i64> =
            sqlx::query_scalar("SELECT runner_heartbeat_ms FROM job_state WHERE id = 1")
                .fetch_one(&self.pool)
                .await?;
        Ok(Err(if alive(heartbeat, now) {
            RequestError::Busy
        } else {
            RequestError::RunnerDown
        }))
    }

    pub async fn job_status(&self) -> sqlx::Result<JobStatus> {
        let row: Row = sqlx::query_as("SELECT * FROM job_state WHERE id = 1")
            .fetch_one(&self.pool)
            .await?;
        let active = |kind: JobKind| {
            [&row.requested, &row.running]
                .into_iter()
                .any(|job| job.as_deref().and_then(JobKind::parse) == Some(kind))
        };
        Ok(JobStatus {
            running: active(JobKind::Reindex),
            syncing: active(JobKind::Sync),
            progress: Progress {
                current: row.progress_current,
                total: row.progress_total,
            },
            last_result: row
                .last_result
                .as_deref()
                .and_then(|json| serde_json::from_str(json).ok()),
            runner_alive: alive(row.runner_heartbeat_ms, now_ms()),
        })
    }

    /// Runner start-up and exit: a job marked running belongs to a runner
    /// that died or is stopping, and so does the heartbeat.
    pub async fn reset_running_job(&self) -> sqlx::Result<()> {
        sqlx::query(
            "UPDATE job_state
             SET running = NULL, progress_current = 0, progress_total = 0,
                 runner_heartbeat_ms = NULL
             WHERE id = 1",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    pub async fn heartbeat(&self) -> sqlx::Result<()> {
        sqlx::query("UPDATE job_state SET runner_heartbeat_ms = ? WHERE id = 1")
            .bind(now_ms())
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// Take the queued job, if any, and mark it running.
    pub async fn claim_requested(&self) -> sqlx::Result<Option<JobKind>> {
        let claimed: Option<String> = sqlx::query_scalar(
            "UPDATE job_state
             SET running = requested, requested = NULL, progress_current = 0, progress_total = 0
             WHERE id = 1 AND requested IS NOT NULL AND running IS NULL
             RETURNING running",
        )
        .fetch_optional(&self.pool)
        .await?;
        Ok(claimed.as_deref().and_then(JobKind::parse))
    }

    /// Start a periodic sync unless a job is queued or running.
    pub async fn claim_periodic_sync(&self) -> sqlx::Result<bool> {
        let claimed = sqlx::query(
            "UPDATE job_state SET running = 'sync', progress_current = 0, progress_total = 0
             WHERE id = 1 AND requested IS NULL AND running IS NULL",
        )
        .execute(&self.pool)
        .await?
        .rows_affected();
        Ok(claimed == 1)
    }

    pub async fn set_progress(&self, progress: Progress) -> sqlx::Result<()> {
        sqlx::query("UPDATE job_state SET progress_current = ?, progress_total = ? WHERE id = 1")
            .bind(progress.current)
            .bind(progress.total)
            .execute(&self.pool)
            .await?;
        Ok(())
    }

    /// End the running job; a reindex also records its result.
    pub async fn finish_job(&self, reindex_result: Option<&ReindexResult>) -> sqlx::Result<()> {
        let result_json =
            reindex_result.map(|r| serde_json::to_string(r).expect("serializable result"));
        sqlx::query(
            "UPDATE job_state
             SET running = NULL, progress_current = 0, progress_total = 0,
                 last_result = COALESCE(?, last_result)
             WHERE id = 1",
        )
        .bind(result_json)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::open_temp;

    #[tokio::test]
    async fn requests_need_a_live_runner() {
        let (_dir, db) = open_temp().await;
        assert_eq!(
            db.request_job(JobKind::Reindex).await.unwrap(),
            Err(RequestError::RunnerDown)
        );
        sqlx::query("UPDATE job_state SET runner_heartbeat_ms = ?")
            .bind(now_ms() - HEARTBEAT_STALE_MS - 1)
            .execute(&db.pool)
            .await
            .unwrap();
        assert_eq!(
            db.request_job(JobKind::Sync).await.unwrap(),
            Err(RequestError::RunnerDown)
        );
        let status = db.job_status().await.unwrap();
        assert!(!status.runner_alive);
        assert!(!status.running && !status.syncing);
    }

    #[tokio::test]
    async fn one_job_at_a_time_from_request_to_finish() {
        let (_dir, db) = open_temp().await;
        db.heartbeat().await.unwrap();
        assert_eq!(db.request_job(JobKind::Reindex).await.unwrap(), Ok(()));
        assert_eq!(
            db.request_job(JobKind::Sync).await.unwrap(),
            Err(RequestError::Busy)
        );
        let status = db.job_status().await.unwrap();
        assert!(status.running && !status.syncing && status.runner_alive);

        assert!(!db.claim_periodic_sync().await.unwrap(), "request first");
        assert_eq!(db.claim_requested().await.unwrap(), Some(JobKind::Reindex));
        assert_eq!(db.claim_requested().await.unwrap(), None);
        assert_eq!(
            db.request_job(JobKind::Reindex).await.unwrap(),
            Err(RequestError::Busy)
        );
        db.set_progress(Progress {
            current: 3,
            total: 10,
        })
        .await
        .unwrap();
        let status = db.job_status().await.unwrap();
        assert!(status.running);
        assert_eq!(
            status.progress,
            Progress {
                current: 3,
                total: 10
            }
        );

        let result = ReindexResult {
            success: true,
            total: 10,
            indexed: 9,
            skipped: 1,
            errors: 0,
            completed_at: "2026-01-01T00:00:00.000Z".into(),
        };
        db.finish_job(Some(&result)).await.unwrap();
        let status = db.job_status().await.unwrap();
        assert!(!status.running);
        assert_eq!(status.last_result, Some(result.clone()));

        // A sync keeps the last reindex result.
        assert!(db.claim_periodic_sync().await.unwrap());
        assert!(db.job_status().await.unwrap().syncing);
        db.finish_job(None).await.unwrap();
        let status = db.job_status().await.unwrap();
        assert!(!status.syncing);
        assert_eq!(status.last_result, Some(result));
    }

    #[tokio::test]
    async fn restart_clears_a_dead_runners_job() {
        let (_dir, db) = open_temp().await;
        assert!(db.claim_periodic_sync().await.unwrap());
        db.reset_running_job().await.unwrap();
        assert!(!db.job_status().await.unwrap().syncing);
        assert!(db.claim_periodic_sync().await.unwrap());
    }
}

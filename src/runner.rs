//! `mdviewer job-runner`: the only process that writes documents. It runs
//! the periodic sync and the reindex/sync jobs the UI queues (`jobs.rs`),
//! one at a time, and keeps a heartbeat so the server knows it is there.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::Context;
use log::{error, info, warn};
use tokio::time::{MissedTickBehavior, interval, interval_at};

use crate::cli::JobRunnerArgs;
use crate::db::Db;
use crate::indexer::Indexer;
use crate::jobs::{HEARTBEAT_INTERVAL_MS, JobKind};
use crate::lock::FileLock;
use crate::s3::Bucket;
use crate::server::shutdown_signal;

/// How quickly a job queued from the UI starts.
const REQUEST_POLL: Duration = Duration::from_secs(1);
/// The first periodic sync waits this long after start-up.
const FIRST_SYNC_DELAY: Duration = Duration::from_secs(5);

fn lock_path(db: &std::path::Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(".runner.lock");
    PathBuf::from(name)
}

pub async fn run(args: JobRunnerArgs) -> anyhow::Result<()> {
    let db = Db::open(&args.db.path).await?;
    let _lock = FileLock::acquire(&lock_path(&args.db.path))?;
    crate::db::warn_if_outdated(&db).await?;
    db.reset_running_job().await?;
    db.heartbeat().await?;
    let indexer = Indexer {
        db: db.clone(),
        bucket: Bucket::new(&args.s3),
        prefix: args.s3_index_prefix,
    };
    match args.sync_every.0 {
        Some(every) => info!("job runner started; sync check every {}s", every.as_secs()),
        None => info!("job runner started; periodic sync is off"),
    }
    if !indexer.prefix.is_empty() {
        info!("indexing only keys under {:?}", indexer.prefix);
    }

    // Beats on its own task so a long reindex keeps the runner looking alive.
    let heartbeat_db = db.clone();
    let heartbeat = tokio::spawn(async move {
        let millis = u64::try_from(HEARTBEAT_INTERVAL_MS).unwrap_or(2_000);
        let mut ticks = interval(Duration::from_millis(millis));
        loop {
            ticks.tick().await;
            if let Err(e) = heartbeat_db.heartbeat().await {
                warn!("heartbeat failed: {e}");
            }
        }
    });

    let result = tokio::select! {
        result = work(&indexer, args.sync_every.0) => result,
        () = shutdown_signal() => Ok(()),
    };
    heartbeat.abort();
    // An orderly exit leaves no job marked running and no live heartbeat.
    if let Err(e) = db.reset_running_job().await {
        warn!("failed to clear the running job on exit: {e}");
    }
    db.close().await;
    result
}

async fn work(indexer: &Indexer, sync_every: Option<Duration>) -> anyhow::Result<()> {
    let mut requests = interval(REQUEST_POLL);
    requests.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut syncs = sync_every.map(|every| {
        let mut ticks = interval_at(tokio::time::Instant::now() + FIRST_SYNC_DELAY, every);
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        ticks
    });
    loop {
        let periodic = tokio::select! {
            _ = requests.tick() => false,
            _ = async { syncs.as_mut().expect("guarded").tick().await }, if syncs.is_some() => true,
        };
        let job = if periodic {
            if indexer
                .db
                .claim_periodic_sync()
                .await
                .context("failed to start a periodic sync")?
            {
                Some(JobKind::Sync)
            } else {
                info!("periodic sync skipped: another job is queued");
                None
            }
        } else {
            indexer
                .db
                .claim_requested()
                .await
                .context("failed to read queued jobs")?
        };
        if let Some(job) = job {
            run_job(indexer, job).await?;
        }
    }
}

async fn run_job(indexer: &Indexer, job: JobKind) -> anyhow::Result<()> {
    match job {
        JobKind::Reindex => {
            info!("reindex started");
            let result = indexer.reindex().await;
            indexer
                .db
                .finish_job(Some(&result))
                .await
                .context("failed to record the reindex result")?;
        }
        JobKind::Sync => {
            if let Err(e) = indexer.sync().await {
                error!("sync failed: {e:#}");
            }
            indexer
                .db
                .finish_job(None)
                .await
                .context("failed to record the end of a sync")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_sits_next_to_the_database() {
        assert_eq!(
            lock_path(std::path::Path::new("data/search.sqlite")),
            PathBuf::from("data/search.sqlite.runner.lock")
        );
    }
}

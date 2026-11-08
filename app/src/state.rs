use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Mutex, RwLock, Semaphore};

use crate::config::Config;
use crate::easynews::EasynewsClient;
use crate::models::{Job, JobStatus, SearchRecord, Ticket};

const TICKET_TTL_SECS: i64 = 48 * 3600;
const MAX_PARALLEL_DOWNLOADS: usize = 2;
/// Caps for the web UI's history views. Independent of `tickets`/`jobs`, which stay short-lived
/// for their own operational reasons (ticket TTL, SABnzbd clients deleting their own history).
const SEARCH_LOG_CAP: usize = 5000;
const DOWNLOAD_LOG_CAP: usize = 5000;

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Store {
    #[serde(default)]
    pub tickets: HashMap<String, Ticket>,
    #[serde(default)]
    pub jobs: HashMap<String, Job>,
    #[serde(default)]
    pub cached_get_config: Option<Value>,
    #[serde(default)]
    pub cached_get_cats: Option<Value>,
    /// Durable history for the web UI. `download_log` mirrors every `Job` ever created, keyed
    /// by `nzo_id`, and survives `sab::handle_delete` removing the job from `jobs` once the
    /// SABnzbd client (Sonarr/Radarr/DroppedNeedle) has imported it and asks us to forget it.
    #[serde(default)]
    pub search_log: VecDeque<SearchRecord>,
    #[serde(default)]
    pub download_log: HashMap<String, Job>,
}

impl Store {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        if !path.exists() {
            return Ok(Store::default());
        }
        let data = std::fs::read(path)?;
        if data.is_empty() {
            return Ok(Store::default());
        }
        Ok(serde_json::from_slice(&data)?)
    }

    /// Atomic write: write to a sibling temp file, then rename over the target.
    pub fn save(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp_path = path.with_extension("json.tmp");
        {
            let mut f = std::fs::File::create(&tmp_path)?;
            let data = serde_json::to_vec_pretty(self)?;
            f.write_all(&data)?;
            f.sync_all()?;
        }
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }

    pub fn prune_expired_tickets(&mut self, now: i64) {
        self.tickets
            .retain(|_, t| now - t.created < TICKET_TTL_SECS);
    }

    /// Insert `job` unless a job with the same `nzo_id` is still queued or downloading; returns
    /// whether it was inserted (and so needs a task). The nzo_id is derived from the ticket, so a
    /// client re-adding the same release gets the same id; a second task would resume into the
    /// same partial file and race the first one's move to COMPLETE_DIR (seen live: the loser hit
    /// ENOENT and flipped a finished download to Failed, orphaning the completed folder).
    pub fn claim_job(&mut self, job: &Job) -> bool {
        let already_running = self
            .jobs
            .get(&job.nzo_id)
            .is_some_and(|j| matches!(j.status, JobStatus::Queued | JobStatus::Downloading));
        if already_running {
            return false;
        }
        self.jobs.insert(job.nzo_id.clone(), job.clone());
        self.record_download(job);
        true
    }

    pub fn push_search(&mut self, record: SearchRecord) {
        self.search_log.push_back(record);
        while self.search_log.len() > SEARCH_LOG_CAP {
            self.search_log.pop_front();
        }
    }

    /// Mirror a job's current state into the durable download log. Called at every status
    /// change so `download_log` stays current even though `jobs` can be cleared out from under
    /// it by `sab::handle_delete`.
    pub fn record_download(&mut self, job: &Job) {
        self.download_log.insert(job.nzo_id.clone(), job.clone());
        if self.download_log.len() > DOWNLOAD_LOG_CAP
            && let Some(oldest_id) = self
                .download_log
                .values()
                .min_by_key(|j| j.completed.unwrap_or(j.created))
                .map(|j| j.nzo_id.clone())
        {
            self.download_log.remove(&oldest_id);
        }
    }
}

/// Live, in-memory-only per-file byte counters for jobs that are currently downloading.
/// Not persisted: on restart, `queue` progress just resumes from the last persisted
/// `bytes_done` until fresh chunks arrive.
#[derive(Default)]
pub struct LiveProgress {
    inner: RwLock<HashMap<String, HashMap<String, u64>>>,
}

impl LiveProgress {
    pub async fn set(&self, nzo_id: &str, file_name: &str, bytes: u64) {
        let mut map = self.inner.write().await;
        map.entry(nzo_id.to_string())
            .or_default()
            .insert(file_name.to_string(), bytes);
    }

    pub async fn get(&self, nzo_id: &str, file_name: &str) -> Option<u64> {
        let map = self.inner.read().await;
        map.get(nzo_id).and_then(|m| m.get(file_name)).copied()
    }

    pub async fn clear_job(&self, nzo_id: &str) {
        self.inner.write().await.remove(nzo_id);
    }
}

pub struct AppState {
    pub config: Config,
    pub easynews: EasynewsClient,
    pub http: reqwest::Client,
    pub store: RwLock<Store>,
    pub progress: LiveProgress,
    download_semaphore: Semaphore,
    last_search: Mutex<Instant>,
    save_lock: Mutex<()>,
}

impl AppState {
    pub fn new(config: Config, http: reqwest::Client, store: Store) -> Self {
        let easynews = EasynewsClient::new(
            http.clone(),
            config.easynews_username.clone(),
            config.easynews_password.clone(),
        );
        AppState {
            config,
            easynews,
            http,
            store: RwLock::new(store),
            progress: LiveProgress::default(),
            download_semaphore: Semaphore::new(MAX_PARALLEL_DOWNLOADS),
            last_search: Mutex::new(Instant::now() - Duration::from_secs(2)),
            save_lock: Mutex::new(()),
        }
    }

    pub async fn read_store<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&Store) -> R,
    {
        let guard = self.store.read().await;
        f(&guard)
    }

    /// Mutate the in-memory store then persist the resulting snapshot to disk.
    ///
    /// Saves are serialised by `save_lock`: without it two concurrent calls could both write
    /// the shared `state.json.tmp`, and an older snapshot could be renamed into place after a
    /// newer one. A failed save is logged, not returned — the in-memory change has already
    /// happened and callers must act on `R` regardless (e.g. spawn the job they just queued).
    pub async fn mutate_store<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Store) -> R,
        R: Send + 'static,
    {
        let _save = self.save_lock.lock().await;
        let (result, snapshot) = {
            let mut guard = self.store.write().await;
            let result = f(&mut guard);
            (result, guard.clone())
        };
        let path = PathBuf::from(&self.config.state_file);
        match tokio::task::spawn_blocking(move || snapshot.save(&path)).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => tracing::warn!(error = %e, "could not persist state"),
            Err(e) => tracing::warn!(error = %e, "state persistence task failed"),
        }
        result
    }

    /// Easynews politeness: at most one search per second, process-wide.
    pub async fn throttle_search(&self) {
        let mut last = self.last_search.lock().await;
        let elapsed = last.elapsed();
        if elapsed < Duration::from_secs(1) {
            tokio::time::sleep(Duration::from_secs(1) - elapsed).await;
        }
        *last = Instant::now();
    }

    pub async fn acquire_download_permit(&self) -> tokio::sync::SemaphorePermit<'_> {
        self.download_semaphore
            .acquire()
            .await
            .expect("download semaphore never closed")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(nzo_id: &str, status: JobStatus) -> Job {
        Job {
            nzo_id: nzo_id.to_string(),
            ticket_token: "t".into(),
            title: "Some.Release".into(),
            category: "tv".into(),
            folder: "Some.Release".into(),
            files: Vec::new(),
            total_bytes: 0,
            status,
            priority: String::new(),
            created: 0,
            completed: None,
            storage: None,
            fail_message: None,
            requested_by: String::new(),
        }
    }

    #[test]
    fn claim_job_refuses_a_second_task_while_the_first_is_running() {
        let mut store = Store::default();
        assert!(store.claim_job(&job("ez_a", JobStatus::Queued)));
        for running in [JobStatus::Queued, JobStatus::Downloading] {
            store.jobs.get_mut("ez_a").unwrap().status = running;
            assert!(!store.claim_job(&job("ez_a", JobStatus::Queued)));
        }
    }

    #[test]
    fn claim_job_allows_a_re_add_once_the_previous_run_has_finished() {
        let mut store = Store::default();
        for finished in [JobStatus::Completed, JobStatus::Failed] {
            store.jobs.insert("ez_a".into(), job("ez_a", finished));
            assert!(store.claim_job(&job("ez_a", JobStatus::Queued)));
            assert_eq!(store.jobs["ez_a"].status, JobStatus::Queued);
        }
    }
}

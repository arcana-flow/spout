use std::collections::hash_map::RandomState;
use std::fmt;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::hash::{BuildHasher, Hasher};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const WORKER_READY_ENV: &str = "SPOUT_QUEUE_READY_FILE";

const LOCKS_DIR: &str = "locks";
const READY_DIR: &str = "ready";
const DB_FILENAME: &str = "queue.db";
const WORKER_LOCK_FILENAME: &str = "worker.lock";
const HANDOFF_LOCK_FILENAME: &str = "handoff.lock";
const LAUNCH_LOCK_FILENAME: &str = "launch.lock";
const FG_RECOVERY_LOCK_FILENAME: &str = "fg-recovery.lock";
const FG_LOCK_PREFIX: &str = "fg-";
const DEFAULT_READY_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(10);
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const SQLITE_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

static ID_COUNTER: AtomicU64 = AtomicU64::new(0);

pub type Result<T> = std::result::Result<T, QueueError>;

#[derive(Debug)]
pub enum QueueError {
    Io(io::Error),
    Sqlite(rusqlite::Error),
    Json(serde_json::Error),
    JobNotFound(String),
    NotCancellable {
        job_id: String,
        status: JobStatus,
    },
    NotRetryable {
        job_id: String,
        status: JobStatus,
    },
    UnconfirmedCreation {
        job_id: String,
    },
    LineageConflict {
        job_id: String,
        root_job_id: String,
        reason: String,
    },
    InvalidInput(String),
    WaitTimeout {
        job_id: String,
        last_status: JobStatus,
    },
    CorruptData(String),
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Sqlite(err) => write!(f, "SQLite error: {err}"),
            Self::Json(err) => write!(f, "JSON error: {err}"),
            Self::JobNotFound(id) => write!(f, "job not found: {id}"),
            Self::NotCancellable { job_id, status } => {
                write!(
                    f,
                    "job {job_id} cannot be cancelled in status {}",
                    status.as_str()
                )
            }
            Self::NotRetryable { job_id, status } => {
                write!(
                    f,
                    "job {job_id} cannot be retried in status {}",
                    status.as_str()
                )
            }
            Self::UnconfirmedCreation { job_id } => {
                write!(
                    f,
                    "job {job_id} has unconfirmed video creation; verify platform state and use checked retry"
                )
            }
            Self::LineageConflict {
                job_id,
                root_job_id,
                reason,
            } => write!(
                f,
                "job {job_id} retry blocked in lineage {root_job_id}: {reason}"
            ),
            Self::InvalidInput(msg) => write!(f, "invalid input: {msg}"),
            Self::WaitTimeout {
                job_id,
                last_status,
            } => write!(
                f,
                "timed out waiting for job {job_id} (last status: {})",
                last_status.as_str()
            ),
            Self::CorruptData(msg) => write!(f, "corrupt queue record: {msg}"),
        }
    }
}

impl std::error::Error for QueueError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Sqlite(err) => Some(err),
            Self::Json(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for QueueError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<rusqlite::Error> for QueueError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Sqlite(err)
    }
}

impl From<serde_json::Error> for QueueError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobMode {
    Background,
    Foreground,
}

impl JobMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Foreground => "foreground",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "background" => Ok(Self::Background),
            "foreground" => Ok(Self::Foreground),
            other => Err(QueueError::CorruptData(format!(
                "unknown job mode: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    Paused,
    PendingConfirmation,
    Succeeded,
    Partial,
    Failed,
    Cancelled,
    Interrupted,
}

impl JobStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::PendingConfirmation => "pending_confirmation",
            Self::Succeeded => "succeeded",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Interrupted => "interrupted",
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Paused
                | Self::PendingConfirmation
                | Self::Succeeded
                | Self::Partial
                | Self::Failed
                | Self::Cancelled
                | Self::Interrupted
        )
    }

    pub fn is_active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }

    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Paused
                | Self::PendingConfirmation
                | Self::Partial
                | Self::Failed
                | Self::Cancelled
                | Self::Interrupted
        )
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "queued" => Ok(Self::Queued),
            "running" => Ok(Self::Running),
            "paused" => Ok(Self::Paused),
            "pending_confirmation" => Ok(Self::PendingConfirmation),
            "succeeded" => Ok(Self::Succeeded),
            "partial" => Ok(Self::Partial),
            "failed" => Ok(Self::Failed),
            "cancelled" => Ok(Self::Cancelled),
            "interrupted" => Ok(Self::Interrupted),
            other => Err(QueueError::CorruptData(format!(
                "unknown job status: {other}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "state", content = "id", rename_all = "snake_case")]
pub enum CreationState {
    #[default]
    None,
    Unconfirmed,
    Known(String),
}

impl CreationState {
    pub fn is_none(&self) -> bool {
        matches!(self, Self::None)
    }

    pub fn is_unconfirmed(&self) -> bool {
        matches!(self, Self::Unconfirmed)
    }

    pub fn known_id(&self) -> Option<&str> {
        match self {
            Self::Known(id) => Some(id.as_str()),
            _ => None,
        }
    }

    fn as_db_parts(&self) -> Result<(&'static str, Option<&str>)> {
        match self {
            Self::None => Ok(("none", None)),
            Self::Unconfirmed => Ok(("unconfirmed", None)),
            Self::Known(id) => {
                let trimmed = id.trim();
                if trimmed.is_empty() {
                    return Err(QueueError::InvalidInput(
                        "creation id must not be empty".to_string(),
                    ));
                }
                if trimmed != id {
                    return Err(QueueError::InvalidInput(
                        "creation id must not have leading or trailing whitespace".to_string(),
                    ));
                }
                Ok(("known", Some(trimmed)))
            }
        }
    }

    fn from_db_parts(state: &str, id: Option<String>) -> Result<Self> {
        match (state, id) {
            ("none", None) => Ok(Self::None),
            ("unconfirmed", None) => Ok(Self::Unconfirmed),
            ("known", Some(id)) if !id.trim().is_empty() => Ok(Self::Known(id)),
            _ => Err(QueueError::CorruptData(format!(
                "invalid creation state: {state}"
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", content = "id", rename_all = "snake_case")]
pub enum CheckedCreation {
    NotCreated,
    Known(String),
    /// Resumes an existing unconfirmed Studio draft bound to its original tab without
    /// resetting `CreationState::Unconfirmed` back to `None`.
    ResumeUnconfirmed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct JobProgress {
    pub acknowledged_bytes: u64,
    pub total_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub seq: i64,
    pub id: String,
    pub mode: JobMode,
    pub status: JobStatus,
    pub payload: Value,
    pub checkpoint: Option<Value>,
    pub result: Option<Value>,
    pub error: Option<String>,
    pub progress: JobProgress,
    pub creation: CreationState,
    pub cancel_requested: bool,
    pub retry_of: Option<String>,
    pub root_job_id: String,
    pub attempt: u32,
    pub created_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum JobOutcome {
    Succeeded {
        result: Option<Value>,
        creation: Option<CreationState>,
    },
    Paused {
        result: Option<Value>,
        error: Option<String>,
        creation: Option<CreationState>,
    },
    PendingConfirmation {
        result: Option<Value>,
        error: Option<String>,
        creation: Option<CreationState>,
    },
    Partial {
        result: Option<Value>,
        error: Option<String>,
        creation: Option<CreationState>,
    },
    Failed {
        error: String,
        result: Option<Value>,
        creation: Option<CreationState>,
    },
    Cancelled {
        result: Option<Value>,
        creation: Option<CreationState>,
    },
    Interrupted {
        error: Option<String>,
        result: Option<Value>,
        creation: Option<CreationState>,
    },
}

impl JobOutcome {
    pub fn succeeded(result: Option<Value>) -> Self {
        Self::Succeeded {
            result,
            creation: None,
        }
    }

    pub fn paused(result: Option<Value>, error: Option<String>) -> Self {
        Self::Paused {
            result,
            error,
            creation: None,
        }
    }

    pub fn pending_confirmation(result: Option<Value>, error: Option<String>) -> Self {
        Self::PendingConfirmation {
            result,
            error,
            creation: None,
        }
    }

    pub fn partial(result: Option<Value>, error: Option<String>) -> Self {
        Self::Partial {
            result,
            error,
            creation: None,
        }
    }

    pub fn failed(error: impl Into<String>) -> Self {
        Self::Failed {
            error: error.into(),
            result: None,
            creation: None,
        }
    }

    pub fn cancelled(result: Option<Value>) -> Self {
        Self::Cancelled {
            result,
            creation: None,
        }
    }

    pub fn interrupted(error: Option<String>) -> Self {
        Self::Interrupted {
            error,
            result: None,
            creation: None,
        }
    }

    pub fn with_creation(mut self, new_creation: CreationState) -> Self {
        match &mut self {
            Self::Succeeded { creation, .. }
            | Self::Paused { creation, .. }
            | Self::PendingConfirmation { creation, .. }
            | Self::Partial { creation, .. }
            | Self::Failed { creation, .. }
            | Self::Cancelled { creation, .. }
            | Self::Interrupted { creation, .. } => {
                *creation = Some(new_creation);
            }
        }
        self
    }

    pub fn with_result(mut self, new_result: Value) -> Self {
        match &mut self {
            Self::Succeeded { result, .. }
            | Self::Paused { result, .. }
            | Self::PendingConfirmation { result, .. }
            | Self::Partial { result, .. }
            | Self::Failed { result, .. }
            | Self::Cancelled { result, .. }
            | Self::Interrupted { result, .. } => {
                *result = Some(new_result);
            }
        }
        self
    }

    fn status(&self) -> JobStatus {
        match self {
            Self::Succeeded { .. } => JobStatus::Succeeded,
            Self::Paused { .. } => JobStatus::Paused,
            Self::PendingConfirmation { .. } => JobStatus::PendingConfirmation,
            Self::Partial { .. } => JobStatus::Partial,
            Self::Failed { .. } => JobStatus::Failed,
            Self::Cancelled { .. } => JobStatus::Cancelled,
            Self::Interrupted { .. } => JobStatus::Interrupted,
        }
    }

    fn parts(
        self,
    ) -> (
        JobStatus,
        Option<Value>,
        Option<String>,
        Option<CreationState>,
    ) {
        match self {
            Self::Succeeded { result, creation } => (JobStatus::Succeeded, result, None, creation),
            Self::Paused {
                result,
                error,
                creation,
            } => (JobStatus::Paused, result, error, creation),
            Self::PendingConfirmation {
                result,
                error,
                creation,
            } => (JobStatus::PendingConfirmation, result, error, creation),
            Self::Partial {
                result,
                error,
                creation,
            } => (JobStatus::Partial, result, error, creation),
            Self::Failed {
                error,
                result,
                creation,
            } => (JobStatus::Failed, result, Some(error), creation),
            Self::Cancelled { result, creation } => (JobStatus::Cancelled, result, None, creation),
            Self::Interrupted {
                error,
                result,
                creation,
            } => (JobStatus::Interrupted, result, error, creation),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WorkerStartStatus {
    AlreadyRunning,
    Started,
    AlreadyFinished,
    Idle { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnsureWorkerResult {
    pub job_id: String,
    pub status: WorkerStartStatus,
}

impl EnsureWorkerResult {
    pub fn is_ready(&self) -> bool {
        matches!(
            self.status,
            WorkerStartStatus::AlreadyRunning
                | WorkerStartStatus::Started
                | WorkerStartStatus::AlreadyFinished
        )
    }

    pub fn is_idle(&self) -> bool {
        matches!(self.status, WorkerStartStatus::Idle { .. })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerRunSummary {
    pub acquired_lock: bool,
    pub jobs_processed: usize,
}

#[derive(Debug, Clone)]
pub struct Queue {
    dir: PathBuf,
    db_path: PathBuf,
    locks_dir: PathBuf,
    ready_dir: PathBuf,
}

struct ForegroundLock {
    file: Option<File>,
    path: PathBuf,
}

impl ForegroundLock {
    fn release_and_remove(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

impl Drop for ForegroundLock {
    fn drop(&mut self) {
        self.release_and_remove();
    }
}

struct ReadyFlagGuard {
    path: PathBuf,
}

impl Drop for ReadyFlagGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

pub struct RunningJob {
    queue: Queue,
    initial_job: Job,
    foreground_lock: Option<ForegroundLock>,
    finished: bool,
}

impl RunningJob {
    /// Returns the initial job snapshot captured when execution started.
    ///
    /// Use [`RunningJob::current_job`] when you need durable updates written via
    /// [`RunningJob::save`] or [`RunningJob::confirm_not_created`].
    pub fn job(&self) -> &Job {
        &self.initial_job
    }

    pub fn id(&self) -> &str {
        &self.initial_job.id
    }

    /// Reads the latest durable job record from SQLite.
    pub fn current_job(&self) -> Result<Job> {
        let conn = self.queue.open_conn()?;
        load_job_conn(&conn, &self.initial_job.id)?
            .ok_or_else(|| QueueError::JobNotFound(self.initial_job.id.clone()))
    }

    /// Persists progress, checkpoint, and creation state monotonically.
    ///
    /// Once `CreationState::Unconfirmed` or `CreationState::Known` is stored,
    /// passing `CreationState::None` will not clear it; use
    /// [`RunningJob::confirm_not_created`] to clear `Unconfirmed` after
    /// explicitly confirming the platform did not create a video.
    pub fn save(
        &self,
        checkpoint: Option<Value>,
        acknowledged: u64,
        total: Option<u64>,
        creation: CreationState,
    ) -> Result<()> {
        let ack_i64 = u64_to_i64(acknowledged, "acknowledged")?;
        let total_i64 = total.map(|v| u64_to_i64(v, "total")).transpose()?;
        let _ = creation.as_db_parts()?;
        let checkpoint_json = serialize_opt_json(&checkpoint)?;

        let mut conn = self.queue.open_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let existing = load_job_tx(&tx, &self.initial_job.id)?
            .ok_or_else(|| QueueError::JobNotFound(self.initial_job.id.clone()))?;
        if existing.status != JobStatus::Running {
            return Err(QueueError::InvalidInput(format!(
                "job {} is not running (status: {})",
                existing.id,
                existing.status.as_str()
            )));
        }

        let next_creation = merge_creation(&existing.creation, creation)?;
        let (creation_state, creation_id) = next_creation.as_db_parts()?;
        let now = now_rfc3339();

        tx.execute(
            "UPDATE jobs
             SET checkpoint = ?2,
                 acknowledged_bytes = ?3,
                 total_bytes = ?4,
                 creation_state = ?5,
                 creation_id = ?6,
                 updated_at = ?7
             WHERE id = ?1 AND status = 'running'",
            params![
                self.initial_job.id,
                checkpoint_json,
                ack_i64,
                total_i64,
                creation_state,
                creation_id,
                now,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Explicitly transitions `CreationState::Unconfirmed` back to `None`
    /// after verifying with the platform that no video was created.
    pub fn confirm_not_created(&self) -> Result<()> {
        let mut conn = self.queue.open_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = load_job_tx(&tx, &self.initial_job.id)?
            .ok_or_else(|| QueueError::JobNotFound(self.initial_job.id.clone()))?;
        if existing.status != JobStatus::Running {
            return Err(QueueError::InvalidInput(format!(
                "job {} is not running (status: {})",
                existing.id,
                existing.status.as_str()
            )));
        }

        match existing.creation {
            CreationState::None => {
                tx.commit()?;
                Ok(())
            }
            CreationState::Unconfirmed => {
                let now = now_rfc3339();
                tx.execute(
                    "UPDATE jobs
                     SET creation_state = 'none',
                         creation_id = NULL,
                         updated_at = ?2
                     WHERE id = ?1 AND status = 'running'",
                    params![self.initial_job.id, now],
                )?;
                tx.commit()?;
                Ok(())
            }
            CreationState::Known(id) => Err(QueueError::InvalidInput(format!(
                "job {} already has known creation id {id}; cannot confirm not created",
                existing.id
            ))),
        }
    }

    pub fn cancel_requested(&self) -> Result<bool> {
        let conn = self.queue.open_conn()?;
        let requested: Option<i64> = conn
            .query_row(
                "SELECT cancel_requested FROM jobs WHERE id = ?1",
                params![self.initial_job.id],
                |row| row.get(0),
            )
            .optional()?;
        match requested {
            Some(0) => Ok(false),
            Some(1) => Ok(true),
            Some(other) => Err(QueueError::CorruptData(format!(
                "invalid cancel_requested flag: {other}"
            ))),
            None => Err(QueueError::JobNotFound(self.initial_job.id.clone())),
        }
    }

    pub fn execute<F>(mut self, f: F) -> Result<Job>
    where
        F: FnOnce(&RunningJob) -> Result<JobOutcome>,
    {
        match f(&self) {
            Ok(outcome) => match self.finalize(outcome) {
                Ok(job) => {
                    self.finished = true;
                    self.release_foreground_lock();
                    Ok(job)
                }
                Err(err) => {
                    if self
                        .finalize(JobOutcome::interrupted(Some(format!(
                            "failed to finalize job outcome: {err}"
                        ))))
                        .is_ok()
                    {
                        self.finished = true;
                    }
                    self.release_foreground_lock();
                    Err(err)
                }
            },
            Err(err) => {
                if self
                    .finalize(JobOutcome::interrupted(Some(err.to_string())))
                    .is_ok()
                {
                    self.finished = true;
                }
                self.release_foreground_lock();
                Err(err)
            }
        }
    }

    fn finalize(&self, outcome: JobOutcome) -> Result<Job> {
        let target_status = outcome.status();
        let (_, result, error, creation_update) = outcome.parts();
        if let Some(ref c) = creation_update {
            let _ = c.as_db_parts()?;
        }
        let result_json = serialize_opt_json(&result)?;

        let mut conn = self.queue.open_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = load_job_tx(&tx, &self.initial_job.id)?
            .ok_or_else(|| QueueError::JobNotFound(self.initial_job.id.clone()))?;

        if existing.status != JobStatus::Running {
            tx.commit()?;
            return Ok(existing);
        }

        let next_creation = match creation_update {
            Some(c) => merge_creation(&existing.creation, c)?,
            None => existing.creation,
        };
        let (creation_state, creation_id) = next_creation.as_db_parts()?;
        let now = now_rfc3339();
        let next_result_json = match result_json {
            Some(json) => Some(json),
            None => serialize_opt_json(&existing.result)?,
        };
        let next_error = error.or(existing.error);

        tx.execute(
            "UPDATE jobs
             SET status = ?2,
                 result = ?3,
                 error = ?4,
                 creation_state = ?5,
                 creation_id = ?6,
                 finished_at = ?7,
                 updated_at = ?7
             WHERE id = ?1 AND status = 'running'",
            params![
                self.initial_job.id,
                target_status.as_str(),
                next_result_json,
                next_error,
                creation_state,
                creation_id,
                now,
            ],
        )?;

        let updated = load_job_tx(&tx, &self.initial_job.id)?
            .ok_or_else(|| QueueError::JobNotFound(self.initial_job.id.clone()))?;
        tx.commit()?;
        Ok(updated)
    }

    fn release_foreground_lock(&mut self) {
        if let Some(mut lock) = self.foreground_lock.take() {
            lock.release_and_remove();
        }
    }
}

impl Drop for RunningJob {
    fn drop(&mut self) {
        if !self.finished {
            self.finished = true;
            let _ = self.finalize(JobOutcome::interrupted(Some(
                "running job dropped before completion".to_string(),
            )));
            self.release_foreground_lock();
        }
    }
}

impl Queue {
    pub fn open(dir: impl AsRef<Path>) -> Result<Self> {
        let dir = dir.as_ref().to_path_buf();
        let locks_dir = dir.join(LOCKS_DIR);
        let ready_dir = dir.join(READY_DIR);
        fs::create_dir_all(&locks_dir)?;
        fs::create_dir_all(&ready_dir)?;

        let queue = Self {
            db_path: dir.join(DB_FILENAME),
            dir,
            locks_dir,
            ready_dir,
        };

        let mut conn = queue.open_conn_init()?;
        conn.execute_batch(SCHEMA_SQL)?;
        migrate_jobs_schema_if_needed(&mut conn)?;
        drop(conn);

        queue.recover_crashed_jobs()?;
        Ok(queue)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn enqueue(&self, payload: Value) -> Result<Job> {
        self.insert_job(JobInsert {
            mode: JobMode::Background,
            status: JobStatus::Queued,
            payload,
            checkpoint: None,
            progress: JobProgress::default(),
            creation: CreationState::None,
            retry_of: None,
            root_job_id: None,
            attempt: 1,
            started_at: None,
        })
    }

    pub fn start_foreground(&self, payload: Value) -> Result<RunningJob> {
        let job_id = generate_job_id();
        let lock_path = self.foreground_lock_path(&job_id);
        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&lock_path)?;
        if let Err(err) = lock_file.try_lock() {
            drop(lock_file);
            let _ = fs::remove_file(&lock_path);
            return Err(match err {
                TryLockError::WouldBlock => {
                    io::Error::new(io::ErrorKind::WouldBlock, "foreground lock contended").into()
                }
                TryLockError::Error(e) => e.into(),
            });
        }
        let foreground_lock = ForegroundLock {
            file: Some(lock_file),
            path: lock_path,
        };

        let now = now_rfc3339();
        let initial_job = match self.insert_job_with_id(
            &job_id,
            JobInsert {
                mode: JobMode::Foreground,
                status: JobStatus::Running,
                payload,
                checkpoint: None,
                progress: JobProgress::default(),
                creation: CreationState::None,
                retry_of: None,
                root_job_id: None,
                attempt: 1,
                started_at: Some(now),
            },
        ) {
            Ok(job) => job,
            Err(err) => {
                drop(foreground_lock);
                return Err(err);
            }
        };

        Ok(RunningJob {
            queue: self.clone(),
            initial_job,
            foreground_lock: Some(foreground_lock),
            finished: false,
        })
    }

    pub fn list(&self) -> Result<Vec<Job>> {
        self.recover_crashed_jobs()?;
        let conn = self.open_conn()?;
        let mut stmt = conn.prepare(&format!("{SELECT_JOB_SQL} ORDER BY seq ASC"))?;
        let rows = stmt.query_map([], row_to_job)?;
        let mut jobs = Vec::new();
        for row in rows {
            jobs.push(row??);
        }
        Ok(jobs)
    }

    pub fn get(&self, job_id: &str) -> Result<Option<Job>> {
        self.recover_crashed_jobs()?;
        let conn = self.open_conn()?;
        load_job_conn(&conn, job_id)
    }

    pub fn retry_lineage(&self, job_id: &str) -> Result<Vec<Job>> {
        self.recover_crashed_jobs()?;
        let conn = self.open_conn()?;
        let root_id: Option<String> = conn
            .query_row(
                "SELECT root_job_id FROM jobs WHERE id = ?1",
                params![job_id],
                |row| row.get(0),
            )
            .optional()?;
        let root_id = root_id.ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))?;
        let mut stmt = conn.prepare(&format!(
            "{SELECT_JOB_SQL} WHERE root_job_id = ?1 ORDER BY seq ASC"
        ))?;
        let rows = stmt.query_map(params![root_id], row_to_job)?;
        let mut lineage = Vec::new();
        for row in rows {
            lineage.push(row??);
        }
        Ok(lineage)
    }

    pub fn wait(&self, job_id: &str, timeout: Option<Duration>) -> Result<Job> {
        let deadline = timeout.map(|d| Instant::now() + d);
        loop {
            let job = self
                .get(job_id)?
                .ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))?;
            if job.status.is_terminal() {
                return Ok(job);
            }
            match deadline {
                Some(dl) => {
                    let now = Instant::now();
                    if now >= dl {
                        return Err(QueueError::WaitTimeout {
                            job_id: job.id,
                            last_status: job.status,
                        });
                    }
                    thread::sleep(WAIT_POLL_INTERVAL.min(dl - now));
                }
                None => thread::sleep(WAIT_POLL_INTERVAL),
            }
        }
    }

    pub fn cancel(&self, job_id: &str) -> Result<Job> {
        self.recover_crashed_jobs()?;
        let mut conn = self.open_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing =
            load_job_tx(&tx, job_id)?.ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))?;

        match existing.status {
            JobStatus::Queued | JobStatus::Paused | JobStatus::PendingConfirmation => {
                let now = now_rfc3339();
                tx.execute(
                    "UPDATE jobs
                     SET status = 'cancelled',
                         cancel_requested = 1,
                         finished_at = ?2,
                         updated_at = ?2
                     WHERE id = ?1",
                    params![job_id, now],
                )?;
            }
            JobStatus::Running => {
                let now = now_rfc3339();
                tx.execute(
                    "UPDATE jobs
                     SET cancel_requested = 1,
                         updated_at = ?2
                     WHERE id = ?1",
                    params![job_id, now],
                )?;
            }
            JobStatus::Cancelled => {
                tx.commit()?;
                return Ok(existing);
            }
            status => {
                return Err(QueueError::NotCancellable {
                    job_id: existing.id,
                    status,
                });
            }
        }

        let updated =
            load_job_tx(&tx, job_id)?.ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Enqueues a retry for a retryable terminal job.
    ///
    /// Lineage rules enforced atomically:
    /// 1. Target job must be `partial`, `failed`, `cancelled`, or `interrupted`.
    /// 2. No job sharing `root_job_id` may be `queued`, `running`, or `succeeded`.
    /// 3. Only the latest attempt (highest `seq`) in the lineage may be retried.
    /// 4. An `unconfirmed` creation state requires [`Queue::retry_checked`]; any `known`
    ///    creation ID recorded in the lineage is preserved across retries.
    /// 5. `attempt` increments monotonically across `root_job_id`.
    pub fn retry(&self, job_id: &str) -> Result<Job> {
        self.retry_inner(job_id, None, |_, _, _, cp| Ok(cp))
    }

    /// Enqueues a retry after checking remote creation state with the platform.
    ///
    /// Enforces the same linear lineage rules as [`Queue::retry`], plus rejects
    /// `CheckedCreation::NotCreated` or conflicting IDs once any job in the
    /// lineage has recorded a `Known` creation ID.
    pub fn retry_checked(&self, job_id: &str, checked: CheckedCreation) -> Result<Job> {
        self.retry_inner(job_id, Some(checked), |_, _, _, cp| Ok(cp))
    }

    /// Enqueues a retry while validating lineage and computing the initial checkpoint
    /// atomically inside the SQLite `IMMEDIATE` write transaction.
    pub fn retry_with<F>(
        &self,
        job_id: &str,
        checked: Option<CheckedCreation>,
        prepare: F,
    ) -> Result<Job>
    where
        F: FnOnce(&Job, &[Job], &CreationState, Option<Value>) -> Result<Option<Value>>,
    {
        self.retry_inner(job_id, checked, prepare)
    }

    pub fn ensure_worker(&self, job_id: &str, command: &mut Command) -> Result<EnsureWorkerResult> {
        self.ensure_worker_with_timeout(job_id, command, DEFAULT_READY_TIMEOUT)
    }

    pub fn ensure_worker_with_timeout(
        &self,
        job_id: &str,
        command: &mut Command,
        timeout: Duration,
    ) -> Result<EnsureWorkerResult> {
        self.recover_crashed_foreground_jobs()?;

        // Serialize worker launches without holding handoff.lock across spawn/readiness polling,
        // so child Queue::open / run_worker startup cannot deadlock waiting on handoff.lock.
        let _launch_lock = self.acquire_launch_lock()?;

        {
            let _handoff_lock = self.acquire_handoff_lock()?;
            let worker_lock_file = self.open_worker_lock_file()?;
            match worker_lock_file.try_lock() {
                Err(TryLockError::WouldBlock) => {
                    drop(worker_lock_file);
                    drop(_handoff_lock);
                    if self.get_raw(job_id)?.is_none() {
                        return Err(QueueError::JobNotFound(job_id.to_string()));
                    }
                    return Ok(EnsureWorkerResult {
                        job_id: job_id.to_string(),
                        status: WorkerStartStatus::AlreadyRunning,
                    });
                }
                Err(TryLockError::Error(err)) => return Err(err.into()),
                Ok(()) => {
                    self.recover_crashed_background_jobs_locked()?;
                    drop(worker_lock_file);
                }
            }
        }

        let job = self
            .get_raw(job_id)?
            .ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))?;
        if job.status.is_terminal() && !self.has_queued_background_jobs()? {
            return Ok(EnsureWorkerResult {
                job_id: job.id,
                status: WorkerStartStatus::AlreadyFinished,
            });
        }

        let ready_path = self
            .ready_dir
            .join(format!("ready-{}.flag", generate_job_id()));
        let _ready_guard = ReadyFlagGuard {
            path: ready_path.clone(),
        };

        configure_detached_command(command, &ready_path);

        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => {
                return Ok(EnsureWorkerResult {
                    job_id: job.id,
                    status: WorkerStartStatus::Idle {
                        reason: format!("failed to spawn worker: {err}"),
                    },
                });
            }
        };

        let deadline = Instant::now() + timeout;
        loop {
            if ready_path.exists() {
                if child.try_wait()?.is_none() {
                    reap_in_background(child);
                }
                return Ok(EnsureWorkerResult {
                    job_id: job.id,
                    status: WorkerStartStatus::Started,
                });
            }
            if let Some(status) = child.try_wait()? {
                if ready_path.exists() {
                    return Ok(EnsureWorkerResult {
                        job_id: job.id,
                        status: WorkerStartStatus::Started,
                    });
                }
                return Ok(EnsureWorkerResult {
                    job_id: job.id,
                    status: WorkerStartStatus::Idle {
                        reason: format!("worker exited before reporting readiness ({status})"),
                    },
                });
            }

            let now = Instant::now();
            if now >= deadline {
                if ready_path.exists() {
                    if child.try_wait()?.is_none() {
                        reap_in_background(child);
                    }
                    return Ok(EnsureWorkerResult {
                        job_id: job.id,
                        status: WorkerStartStatus::Started,
                    });
                }
                let _ = child.kill();
                let _ = child.wait();
                if let Ok(_handoff) = self.acquire_handoff_lock()
                    && let Ok(wl) = self.open_worker_lock_file()
                    && wl.try_lock().is_ok()
                {
                    let _ = self.recover_crashed_background_jobs_locked();
                    drop(wl);
                }
                return Ok(EnsureWorkerResult {
                    job_id: job.id,
                    status: WorkerStartStatus::Idle {
                        reason: format!(
                            "worker did not report readiness within {}ms",
                            timeout.as_millis()
                        ),
                    },
                });
            }
            thread::sleep(POLL_INTERVAL.min(deadline - now));
        }
    }

    pub fn run_worker<F>(&self, mut executor: F) -> Result<WorkerRunSummary>
    where
        F: FnMut(&RunningJob) -> Result<JobOutcome>,
    {
        // Coordinate startup worker.lock probe with handoff.lock so a transient reader recovery
        // probe is never mistaken for a live worker.
        let mut worker_lock = {
            let handoff_lock = self.acquire_handoff_lock()?;
            let lock_file = self.open_worker_lock_file()?;
            match lock_file.try_lock() {
                Ok(()) => {
                    self.recover_crashed_background_jobs_locked()?;
                    drop(handoff_lock);
                    Some(lock_file)
                }
                Err(TryLockError::WouldBlock) => {
                    drop(lock_file);
                    drop(handoff_lock);
                    signal_ready_from_env();
                    return Ok(WorkerRunSummary {
                        acquired_lock: false,
                        jobs_processed: 0,
                    });
                }
                Err(TryLockError::Error(err)) => return Err(err.into()),
            }
        };
        signal_ready_from_env();

        let mut jobs_processed = 0usize;
        loop {
            if let Some(job) = self.claim_next_background_job()? {
                let job_id = job.id.clone();
                let running = RunningJob {
                    queue: self.clone(),
                    initial_job: job,
                    foreground_lock: None,
                    finished: false,
                };
                if let Err(err) = running.execute(|running_job| executor(running_job)) {
                    let _ = self.mark_job_interrupted(&job_id, &err.to_string());
                }
                jobs_processed += 1;
                continue;
            }

            let handoff_lock = self.acquire_handoff_lock()?;
            if self.has_queued_background_jobs()? {
                drop(handoff_lock);
                continue;
            }

            drop(worker_lock.take());
            drop(handoff_lock);
            return Ok(WorkerRunSummary {
                acquired_lock: true,
                jobs_processed,
            });
        }
    }

    fn retry_inner<F>(
        &self,
        job_id: &str,
        checked: Option<CheckedCreation>,
        prepare: F,
    ) -> Result<Job>
    where
        F: FnOnce(&Job, &[Job], &CreationState, Option<Value>) -> Result<Option<Value>>,
    {
        self.recover_crashed_jobs()?;

        let mut conn = self.open_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let source =
            load_job_tx(&tx, job_id)?.ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))?;

        if !source.status.is_retryable() {
            return Err(QueueError::NotRetryable {
                job_id: source.id,
                status: source.status,
            });
        }

        let lineage = load_lineage_tx(&tx, &source.root_job_id)?;
        for member in &lineage {
            if member.status.is_active() {
                return Err(QueueError::LineageConflict {
                    job_id: source.id,
                    root_job_id: source.root_job_id,
                    reason: format!(
                        "lineage already has active job {} ({})",
                        member.id,
                        member.status.as_str()
                    ),
                });
            }
            if member.status == JobStatus::Succeeded {
                return Err(QueueError::LineageConflict {
                    job_id: source.id,
                    root_job_id: source.root_job_id,
                    reason: format!("lineage already succeeded in job {}", member.id),
                });
            }
        }

        if let Some(latest) = lineage.last()
            && latest.id != source.id
        {
            let reason = format!(
                "job {} is superseded by latest attempt {}; retry {} instead",
                source.id, latest.id, latest.id
            );
            return Err(QueueError::LineageConflict {
                job_id: source.id,
                root_job_id: source.root_job_id,
                reason,
            });
        }

        let mut lineage_known: Option<&str> = None;
        for member in &lineage {
            if let CreationState::Known(id) = &member.creation {
                match lineage_known {
                    Some(prev) if prev != id.as_str() => {
                        return Err(QueueError::CorruptData(format!(
                            "lineage {} contains conflicting known ids: {prev} vs {id}",
                            source.root_job_id
                        )));
                    }
                    None => lineage_known = Some(id.as_str()),
                    _ => {}
                }
            }
        }

        let (next_creation, next_checkpoint, next_progress) = match checked {
            None => match &source.creation {
                CreationState::Unconfirmed => {
                    return Err(QueueError::UnconfirmedCreation { job_id: source.id });
                }
                CreationState::Known(video_id) => (
                    CreationState::Known(video_id.clone()),
                    source.checkpoint.clone(),
                    source.progress,
                ),
                CreationState::None => match lineage_known {
                    Some(video_id) => (
                        CreationState::Known(video_id.to_string()),
                        source.checkpoint.clone(),
                        source.progress,
                    ),
                    None => (CreationState::None, None, JobProgress::default()),
                },
            },
            Some(CheckedCreation::NotCreated) => {
                if let Some(existing_id) = lineage_known {
                    return Err(QueueError::InvalidInput(format!(
                        "lineage {} already has known creation id {existing_id}; cannot retry as not_created",
                        source.root_job_id
                    )));
                }
                (CreationState::None, None, JobProgress::default())
            }
            Some(CheckedCreation::Known(video_id)) => {
                let candidate = CreationState::Known(video_id);
                let _ = candidate.as_db_parts()?;
                if let Some(existing_id) = lineage_known
                    && candidate.known_id() != Some(existing_id)
                {
                    return Err(QueueError::InvalidInput(format!(
                        "lineage {} already has known creation id {existing_id}",
                        source.root_job_id
                    )));
                }
                (candidate, source.checkpoint.clone(), source.progress)
            }
            Some(CheckedCreation::ResumeUnconfirmed) => match lineage_known {
                Some(existing_id) => (
                    CreationState::Known(existing_id.to_string()),
                    source.checkpoint.clone(),
                    source.progress,
                ),
                None => (
                    CreationState::Unconfirmed,
                    source.checkpoint.clone(),
                    source.progress,
                ),
            },
        };

        let next_checkpoint = prepare(&source, &lineage, &next_creation, next_checkpoint)?;

        let max_attempt = lineage
            .iter()
            .map(|member| member.attempt)
            .max()
            .unwrap_or(source.attempt);
        let next_attempt = max_attempt
            .checked_add(1)
            .ok_or_else(|| QueueError::InvalidInput("attempt count overflow".to_string()))?;
        let new_id = generate_job_id();
        let insert = JobInsert {
            mode: JobMode::Background,
            status: JobStatus::Queued,
            payload: source.payload,
            checkpoint: next_checkpoint,
            progress: next_progress,
            creation: next_creation,
            retry_of: Some(source.id),
            root_job_id: Some(source.root_job_id),
            attempt: next_attempt,
            started_at: None,
        };
        let created = insert_job_tx(&tx, &new_id, &insert)?;
        tx.commit()?;
        Ok(created)
    }

    fn insert_job(&self, spec: JobInsert) -> Result<Job> {
        let mut conn = self.open_conn()?;
        for _ in 0..8 {
            let job_id = generate_job_id();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            match insert_job_tx(&tx, &job_id, &spec) {
                Ok(job) => {
                    tx.commit()?;
                    return Ok(job);
                }
                Err(QueueError::Sqlite(err)) if is_unique_violation(&err) => {
                    tx.rollback()?;
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
        Err(QueueError::CorruptData(
            "failed to allocate unique job id".to_string(),
        ))
    }

    fn insert_job_with_id(&self, job_id: &str, spec: JobInsert) -> Result<Job> {
        let mut conn = self.open_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let job = insert_job_tx(&tx, job_id, &spec)?;
        tx.commit()?;
        Ok(job)
    }

    fn claim_next_background_job(&self) -> Result<Option<Job>> {
        let mut conn = self.open_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let next_id: Option<String> = tx
            .query_row(
                "SELECT id FROM jobs
                 WHERE mode = 'background' AND status = 'queued'
                 ORDER BY seq ASC
                 LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(job_id) = next_id else {
            tx.commit()?;
            return Ok(None);
        };

        let now = now_rfc3339();
        let changed = tx.execute(
            "UPDATE jobs
             SET status = 'running',
                 started_at = ?2,
                 updated_at = ?2
             WHERE id = ?1 AND status = 'queued'",
            params![job_id, now],
        )?;
        if changed == 0 {
            tx.commit()?;
            return Ok(None);
        }

        let job =
            load_job_tx(&tx, &job_id)?.ok_or_else(|| QueueError::JobNotFound(job_id.clone()))?;
        tx.commit()?;
        Ok(Some(job))
    }

    fn recover_crashed_jobs(&self) -> Result<()> {
        let active = self.list_running_jobs_raw()?;
        if active.is_empty() {
            return Ok(());
        }

        let mut has_bg = false;
        let mut has_fg_jobs = false;
        for (_, mode) in active {
            match mode {
                JobMode::Background => has_bg = true,
                JobMode::Foreground => has_fg_jobs = true,
            }
        }

        if has_bg {
            let handoff_lock = self.acquire_handoff_lock()?;
            let worker_lock = self.open_worker_lock_file()?;
            match worker_lock.try_lock() {
                Ok(()) => {
                    self.recover_crashed_background_jobs_locked()?;
                    drop(worker_lock);
                }
                Err(TryLockError::WouldBlock) => {
                    drop(worker_lock);
                }
                Err(TryLockError::Error(err)) => return Err(err.into()),
            }
            drop(handoff_lock);
        }

        if has_fg_jobs {
            self.recover_crashed_foreground_jobs_serialized()?;
        }
        Ok(())
    }

    fn recover_crashed_foreground_jobs(&self) -> Result<()> {
        let active = self.list_running_jobs_raw()?;
        let has_fg = active.iter().any(|(_, mode)| *mode == JobMode::Foreground);
        if !has_fg {
            return Ok(());
        }
        self.recover_crashed_foreground_jobs_serialized()
    }

    fn recover_crashed_foreground_jobs_serialized(&self) -> Result<()> {
        let _fg_recovery_lock = self.acquire_fg_recovery_lock()?;
        // Re-query while holding fg-recovery.lock so concurrent callers do not re-check
        // already-recovered jobs or mistake another recovery pass's lock for a live process.
        let active = self.list_running_jobs_raw()?;
        for (job_id, mode) in active {
            if mode == JobMode::Foreground {
                self.probe_and_recover_foreground_job(&job_id)?;
            }
        }
        Ok(())
    }

    fn probe_and_recover_foreground_job(&self, job_id: &str) -> Result<()> {
        let lock_path = self.foreground_lock_path(job_id);
        let max_attempts = if cfg!(windows) { 6 } else { 1 };
        for attempt in 0..max_attempts {
            match OpenOptions::new().read(true).write(true).open(&lock_path) {
                Ok(file) => match file.try_lock() {
                    Ok(()) => {
                        self.mark_job_interrupted(
                            job_id,
                            "foreground job terminated unexpectedly",
                        )?;
                        drop(file);
                        let _ = fs::remove_file(&lock_path);
                        return Ok(());
                    }
                    Err(TryLockError::WouldBlock) => {
                        drop(file);
                        return Ok(());
                    }
                    Err(TryLockError::Error(err)) => return Err(err.into()),
                },
                Err(err) if err.kind() == io::ErrorKind::NotFound => {
                    self.mark_job_interrupted(job_id, "foreground job lock missing")?;
                    return Ok(());
                }
                Err(err) if is_delete_pending_or_closing(&err) => {
                    if let Some(job) = self.get_raw(job_id)?
                        && !job.status.is_active()
                    {
                        return Ok(());
                    }
                    if attempt + 1 < max_attempts {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    }
                    return Err(err.into());
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    fn recover_crashed_background_jobs_locked(&self) -> Result<()> {
        let mut conn = self.open_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_rfc3339();
        tx.execute(
            "UPDATE jobs
             SET status = 'interrupted',
                 error = COALESCE(error, 'background worker terminated unexpectedly'),
                 finished_at = COALESCE(finished_at, ?1),
                 updated_at = ?1
             WHERE mode = 'background' AND status = 'running'",
            params![now],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn mark_job_interrupted(&self, job_id: &str, default_error: &str) -> Result<()> {
        let mut conn = self.open_conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_rfc3339();
        tx.execute(
            "UPDATE jobs
             SET status = 'interrupted',
                 error = COALESCE(error, ?2),
                 finished_at = COALESCE(finished_at, ?3),
                 updated_at = ?3
             WHERE id = ?1 AND status = 'running'",
            params![job_id, default_error, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn list_running_jobs_raw(&self) -> Result<Vec<(String, JobMode)>> {
        let conn = self.open_conn()?;
        let mut stmt = conn.prepare("SELECT id, mode FROM jobs WHERE status = 'running'")?;
        let rows = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let mode_raw: String = row.get(1)?;
            Ok((id, mode_raw))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, mode_raw) = row?;
            out.push((id, JobMode::parse(&mode_raw)?));
        }
        Ok(out)
    }

    fn get_raw(&self, job_id: &str) -> Result<Option<Job>> {
        let conn = self.open_conn()?;
        load_job_conn(&conn, job_id)
    }

    fn has_queued_background_jobs(&self) -> Result<bool> {
        let conn = self.open_conn()?;
        let exists: Option<i64> = conn
            .query_row(
                "SELECT 1 FROM jobs WHERE mode = 'background' AND status = 'queued' LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;
        Ok(exists.is_some())
    }

    fn open_conn_init(&self) -> Result<Connection> {
        let conn = self.open_conn()?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        Ok(conn)
    }

    fn open_conn(&self) -> Result<Connection> {
        let conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(SQLITE_BUSY_TIMEOUT)?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(conn)
    }

    fn open_worker_lock_file(&self) -> Result<File> {
        open_persistent_lock_file(&self.locks_dir.join(WORKER_LOCK_FILENAME))
    }

    fn acquire_handoff_lock(&self) -> Result<File> {
        let file = open_persistent_lock_file(&self.locks_dir.join(HANDOFF_LOCK_FILENAME))?;
        file.lock()?;
        Ok(file)
    }

    fn acquire_launch_lock(&self) -> Result<File> {
        let file = open_persistent_lock_file(&self.locks_dir.join(LAUNCH_LOCK_FILENAME))?;
        file.lock()?;
        Ok(file)
    }

    fn acquire_fg_recovery_lock(&self) -> Result<File> {
        let file = open_persistent_lock_file(&self.locks_dir.join(FG_RECOVERY_LOCK_FILENAME))?;
        file.lock()?;
        Ok(file)
    }

    fn foreground_lock_path(&self, job_id: &str) -> PathBuf {
        self.locks_dir
            .join(format!("{FG_LOCK_PREFIX}{job_id}.lock"))
    }
}

struct JobInsert {
    mode: JobMode,
    status: JobStatus,
    payload: Value,
    checkpoint: Option<Value>,
    progress: JobProgress,
    creation: CreationState,
    retry_of: Option<String>,
    root_job_id: Option<String>,
    attempt: u32,
    started_at: Option<String>,
}

fn insert_job_tx(tx: &rusqlite::Transaction<'_>, job_id: &str, spec: &JobInsert) -> Result<Job> {
    let payload_json = serde_json::to_string(&spec.payload)?;
    let checkpoint_json = serialize_opt_json(&spec.checkpoint)?;
    let ack_i64 = u64_to_i64(spec.progress.acknowledged_bytes, "acknowledged_bytes")?;
    let total_i64 = spec
        .progress
        .total_bytes
        .map(|v| u64_to_i64(v, "total_bytes"))
        .transpose()?;
    let (creation_state, creation_id) = spec.creation.as_db_parts()?;
    let root_job_id = spec.root_job_id.as_deref().unwrap_or(job_id);
    let now = now_rfc3339();

    tx.execute(
        "INSERT INTO jobs (
            id, mode, status, payload, checkpoint, result, error,
            acknowledged_bytes, total_bytes, creation_state, creation_id,
            cancel_requested, retry_of, root_job_id, attempt,
            created_at, started_at, finished_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, ?6, ?7, ?8, ?9, 0, ?10, ?11, ?12, ?13, ?14, NULL, ?13)",
        params![
            job_id,
            spec.mode.as_str(),
            spec.status.as_str(),
            payload_json,
            checkpoint_json,
            ack_i64,
            total_i64,
            creation_state,
            creation_id,
            spec.retry_of,
            root_job_id,
            i64::from(spec.attempt),
            now,
            spec.started_at,
        ],
    )?;

    load_job_tx(tx, job_id)?.ok_or_else(|| QueueError::JobNotFound(job_id.to_string()))
}

fn load_job_conn(conn: &Connection, job_id: &str) -> Result<Option<Job>> {
    let sql = format!("{SELECT_JOB_SQL} WHERE id = ?1");
    conn.query_row(&sql, params![job_id], row_to_job)
        .optional()?
        .transpose()
}

fn load_job_tx(tx: &rusqlite::Transaction<'_>, job_id: &str) -> Result<Option<Job>> {
    let sql = format!("{SELECT_JOB_SQL} WHERE id = ?1");
    tx.query_row(&sql, params![job_id], row_to_job)
        .optional()?
        .transpose()
}

fn load_lineage_tx(tx: &rusqlite::Transaction<'_>, root_job_id: &str) -> Result<Vec<Job>> {
    let sql = format!("{SELECT_JOB_SQL} WHERE root_job_id = ?1 ORDER BY seq ASC");
    let mut stmt = tx.prepare(&sql)?;
    let rows = stmt.query_map(params![root_job_id], row_to_job)?;
    let mut lineage = Vec::new();
    for row in rows {
        lineage.push(row??);
    }
    Ok(lineage)
}

fn row_to_job(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<Job>> {
    let seq: i64 = row.get(0)?;
    let id: String = row.get(1)?;
    let mode_raw: String = row.get(2)?;
    let status_raw: String = row.get(3)?;
    let payload_raw: String = row.get(4)?;
    let checkpoint_raw: Option<String> = row.get(5)?;
    let result_raw: Option<String> = row.get(6)?;
    let error: Option<String> = row.get(7)?;
    let ack_raw: i64 = row.get(8)?;
    let total_raw: Option<i64> = row.get(9)?;
    let creation_state_raw: String = row.get(10)?;
    let creation_id_raw: Option<String> = row.get(11)?;
    let cancel_raw: i64 = row.get(12)?;
    let retry_of: Option<String> = row.get(13)?;
    let root_job_id: String = row.get(14)?;
    let attempt_raw: i64 = row.get(15)?;
    let created_at: String = row.get(16)?;
    let started_at: Option<String> = row.get(17)?;
    let finished_at: Option<String> = row.get(18)?;
    let updated_at: String = row.get(19)?;

    Ok((|| -> Result<Job> {
        let mode = JobMode::parse(&mode_raw)?;
        let status = JobStatus::parse(&status_raw)?;
        let payload: Value = serde_json::from_str(&payload_raw)?;
        let checkpoint = deserialize_opt_json(checkpoint_raw.as_deref())?;
        let result = deserialize_opt_json(result_raw.as_deref())?;
        let acknowledged_bytes = i64_to_u64(ack_raw, "acknowledged_bytes")?;
        let total_bytes = total_raw
            .map(|v| i64_to_u64(v, "total_bytes"))
            .transpose()?;
        let creation = CreationState::from_db_parts(&creation_state_raw, creation_id_raw)?;
        let cancel_requested = match cancel_raw {
            0 => false,
            1 => true,
            other => {
                return Err(QueueError::CorruptData(format!(
                    "invalid cancel_requested: {other}"
                )));
            }
        };
        let attempt = u32::try_from(attempt_raw).map_err(|_| {
            QueueError::CorruptData(format!("invalid attempt value: {attempt_raw}"))
        })?;

        Ok(Job {
            seq,
            id,
            mode,
            status,
            payload,
            checkpoint,
            result,
            error,
            progress: JobProgress {
                acknowledged_bytes,
                total_bytes,
            },
            creation,
            cancel_requested,
            retry_of,
            root_job_id,
            attempt,
            created_at,
            started_at,
            finished_at,
            updated_at,
        })
    })())
}

fn merge_creation(existing: &CreationState, incoming: CreationState) -> Result<CreationState> {
    let _ = incoming.as_db_parts()?;
    match (existing, incoming) {
        (CreationState::Known(existing_id), CreationState::Known(new_id)) => {
            if new_id == *existing_id {
                Ok(CreationState::Known(existing_id.clone()))
            } else {
                Err(QueueError::InvalidInput(format!(
                    "conflicting creation id: existing {existing_id}, incoming {new_id}"
                )))
            }
        }
        // Once Known, never downgrade to None or Unconfirmed.
        (CreationState::Known(existing_id), CreationState::None | CreationState::Unconfirmed) => {
            Ok(CreationState::Known(existing_id.clone()))
        }
        // Once Unconfirmed, stale None saves must not downgrade it; use confirm_not_created().
        (CreationState::Unconfirmed, CreationState::None | CreationState::Unconfirmed) => {
            Ok(CreationState::Unconfirmed)
        }
        (CreationState::Unconfirmed, CreationState::Known(new_id)) => {
            Ok(CreationState::Known(new_id))
        }
        (CreationState::None, next) => Ok(next),
    }
}

fn is_delete_pending_or_closing(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        const ERROR_ACCESS_DENIED: i32 = 5;
        const ERROR_SHARING_VIOLATION: i32 = 32;
        if matches!(
            err.raw_os_error(),
            Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
        ) {
            return true;
        }
    }
    err.kind() == io::ErrorKind::PermissionDenied
}

fn open_persistent_lock_file(path: &Path) -> Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(Into::into)
}

fn configure_detached_command(command: &mut Command, ready_path: &Path) {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env(WORKER_READY_ENV, ready_path);

    #[cfg(unix)]
    {
        // SAFETY: getsid/setsid are async-signal-safe POSIX calls executed between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::getsid(0) != libc::getpid() && libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    #[cfg(windows)]
    {
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
}

fn reap_in_background(mut child: std::process::Child) {
    let _ = thread::Builder::new()
        .name("spout-worker-reap".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
}

fn signal_ready_from_env() {
    let Some(ready_path) = std::env::var_os(WORKER_READY_ENV) else {
        return;
    };
    let ready_path = PathBuf::from(ready_path);
    let tmp_name = format!(
        "{}.tmp.{}.{}",
        ready_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("ready"),
        std::process::id(),
        ID_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let tmp_path = ready_path.with_file_name(tmp_name);
    if let Ok(mut file) = File::create(&tmp_path) {
        let _ = file.write_all(b"ready\n");
        let _ = file.flush();
        drop(file);
        if fs::rename(&tmp_path, &ready_path).is_err() {
            let _ = fs::remove_file(&tmp_path);
        }
    }
}

fn serialize_opt_json(value: &Option<Value>) -> Result<Option<String>> {
    value
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(Into::into)
}

fn deserialize_opt_json(raw: Option<&str>) -> Result<Option<Value>> {
    raw.map(serde_json::from_str)
        .transpose()
        .map_err(Into::into)
}

fn u64_to_i64(value: u64, field: &str) -> Result<i64> {
    i64::try_from(value)
        .map_err(|_| QueueError::InvalidInput(format!("{field} exceeds i64::MAX: {value}")))
}

fn i64_to_u64(value: i64, field: &str) -> Result<u64> {
    u64::try_from(value).map_err(|_| QueueError::CorruptData(format!("negative {field}: {value}")))
}

fn is_unique_violation(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(ffi_err, _)
            if ffi_err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                || ffi_err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_PRIMARYKEY
    )
}

fn generate_job_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = ID_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u64(seq);
    let rand = hasher.finish() as u32;
    format!("job_{nanos:x}_{seq:x}_{rand:08x}")
}

fn now_rfc3339() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = i64::try_from(dur.as_secs()).unwrap_or(0);
    let millis = dur.subsec_millis();
    let days = total_secs.div_euclid(86_400);
    let secs_of_day = total_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

// Howard Hinnant's civil-from-days algorithm (UTC proleptic Gregorian calendar).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

const SELECT_JOB_SQL: &str = "
SELECT
    seq, id, mode, status, payload, checkpoint, result, error,
    acknowledged_bytes, total_bytes, creation_state, creation_id,
    cancel_requested, retry_of, root_job_id, attempt,
    created_at, started_at, finished_at, updated_at
FROM jobs";

fn migrate_jobs_schema_if_needed(conn: &mut Connection) -> Result<()> {
    conn.pragma_update(None, "foreign_keys", "OFF")?;
    let migration_res = (|| -> Result<()> {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let table_sql: Option<String> = tx
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'jobs'",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(sql) = table_sql else {
            return Ok(());
        };
        if sql.contains("'paused'") && sql.contains("'pending_confirmation'") {
            return Ok(());
        }
        tx.execute_batch(
            "CREATE TABLE jobs_new (
                seq                INTEGER PRIMARY KEY AUTOINCREMENT,
                id                 TEXT NOT NULL UNIQUE,
                mode               TEXT NOT NULL CHECK (mode IN ('background', 'foreground')),
                status             TEXT NOT NULL CHECK (status IN ('queued', 'running', 'paused', 'pending_confirmation', 'succeeded', 'partial', 'failed', 'cancelled', 'interrupted')),
                payload            TEXT NOT NULL,
                checkpoint         TEXT,
                result             TEXT,
                error              TEXT,
                acknowledged_bytes INTEGER NOT NULL DEFAULT 0 CHECK (acknowledged_bytes >= 0),
                total_bytes        INTEGER CHECK (total_bytes IS NULL OR total_bytes >= 0),
                creation_state     TEXT NOT NULL DEFAULT 'none' CHECK (creation_state IN ('none', 'unconfirmed', 'known')),
                creation_id        TEXT,
                cancel_requested   INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
                retry_of           TEXT REFERENCES jobs_new(id),
                root_job_id        TEXT NOT NULL REFERENCES jobs_new(id),
                attempt            INTEGER NOT NULL DEFAULT 1 CHECK (attempt >= 1),
                created_at         TEXT NOT NULL,
                started_at         TEXT,
                finished_at        TEXT,
                updated_at         TEXT NOT NULL,
                CHECK (
                    (creation_state = 'known' AND creation_id IS NOT NULL AND length(trim(creation_id)) > 0)
                    OR (creation_state IN ('none', 'unconfirmed') AND creation_id IS NULL)
                )
            );
            INSERT INTO jobs_new SELECT * FROM jobs;
            DROP TABLE jobs;
            ALTER TABLE jobs_new RENAME TO jobs;
            CREATE INDEX IF NOT EXISTS idx_jobs_mode_status_seq ON jobs(mode, status, seq);
            CREATE INDEX IF NOT EXISTS idx_jobs_status ON jobs(status);
            CREATE INDEX IF NOT EXISTS idx_jobs_root_seq ON jobs(root_job_id, seq);
            CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_root_attempt ON jobs(root_job_id, attempt);",
        )?;
        tx.commit()?;
        Ok(())
    })();
    let _ = conn.pragma_update(None, "foreign_keys", "ON");
    migration_res
}

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS jobs (
    seq                INTEGER PRIMARY KEY AUTOINCREMENT,
    id                 TEXT NOT NULL UNIQUE,
    mode               TEXT NOT NULL CHECK (mode IN ('background', 'foreground')),
    status             TEXT NOT NULL CHECK (status IN ('queued', 'running', 'paused', 'pending_confirmation', 'succeeded', 'partial', 'failed', 'cancelled', 'interrupted')),
    payload            TEXT NOT NULL,
    checkpoint         TEXT,
    result             TEXT,
    error              TEXT,
    acknowledged_bytes INTEGER NOT NULL DEFAULT 0 CHECK (acknowledged_bytes >= 0),
    total_bytes        INTEGER CHECK (total_bytes IS NULL OR total_bytes >= 0),
    creation_state     TEXT NOT NULL DEFAULT 'none' CHECK (creation_state IN ('none', 'unconfirmed', 'known')),
    creation_id        TEXT,
    cancel_requested   INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
    retry_of           TEXT REFERENCES jobs(id),
    root_job_id        TEXT NOT NULL REFERENCES jobs(id),
    attempt            INTEGER NOT NULL DEFAULT 1 CHECK (attempt >= 1),
    created_at         TEXT NOT NULL,
    started_at         TEXT,
    finished_at        TEXT,
    updated_at         TEXT NOT NULL,
    CHECK (
        (creation_state = 'known' AND creation_id IS NOT NULL AND length(trim(creation_id)) > 0)
        OR (creation_state IN ('none', 'unconfirmed') AND creation_id IS NULL)
    )
);

CREATE INDEX IF NOT EXISTS idx_jobs_mode_status_seq
    ON jobs(mode, status, seq);
CREATE INDEX IF NOT EXISTS idx_jobs_status
    ON jobs(status);
CREATE INDEX IF NOT EXISTS idx_jobs_root_seq
    ON jobs(root_job_id, seq);
CREATE UNIQUE INDEX IF NOT EXISTS idx_jobs_root_attempt
    ON jobs(root_job_id, attempt);
";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_conn_enforces_full_sync_wal_and_foreign_keys() {
        let dir = tempfile::tempdir().expect("tempdir");
        let queue = Queue::open(dir.path()).expect("open queue");
        let conn = queue.open_conn().expect("open_conn");

        let sync_mode: i64 = conn
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .expect("query synchronous");
        let fk_enabled: i64 = conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .expect("query foreign_keys");
        let journal_mode: String = conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .expect("query journal_mode");

        assert_eq!(
            sync_mode, 2,
            "WAL synchronous=FULL maps to PRAGMA synchronous=2"
        );
        assert_eq!(fk_enabled, 1);
        assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
    }
}

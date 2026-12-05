//! Background task manager: runs archive / filesystem jobs on worker threads and
//! exposes their progress to the UI thread through atomics and a channel.

use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, bounded, unbounded};

use crate::core::error::{ArchiveError, cancelled_io};

/// Shared, lock-free (mostly) progress counters of one task.
pub struct Progress {
    /// Total amount of work in bytes (0 = unknown).
    pub total: AtomicU64,
    /// Processed bytes.
    pub done: AtomicU64,
    /// Size of the file currently being processed.
    pub file_total: AtomicU64,
    /// Processed bytes of the current file.
    pub file_done: AtomicU64,
    /// Compressed bytes (written while packing).
    pub packed: Arc<AtomicU64>,
    pub files_done: AtomicU64,
    pub files_total: AtomicU64,
    current: Mutex<String>,
    phase: Mutex<String>,
    cancel: AtomicBool,
    paused: AtomicBool,
    started: Instant,
    pause_state: Mutex<PauseState>,
}

#[derive(Default)]
struct PauseState {
    since: Option<Instant>,
    accumulated: Duration,
}

/// Snapshot of [`Progress`] for rendering.
#[derive(Clone, Debug, Default)]
pub struct ProgressSnapshot {
    pub total: u64,
    pub done: u64,
    pub file_total: u64,
    pub file_done: u64,
    pub packed: u64,
    pub files_done: u64,
    pub files_total: u64,
    pub current: String,
    pub phase: String,
    pub elapsed: Duration,
    pub paused: bool,
}

impl ProgressSnapshot {
    pub fn fraction(&self) -> Option<f32> {
        (self.total > 0).then(|| (self.done as f64 / self.total as f64).clamp(0.0, 1.0) as f32)
    }

    pub fn file_fraction(&self) -> Option<f32> {
        (self.file_total > 0)
            .then(|| (self.file_done as f64 / self.file_total as f64).clamp(0.0, 1.0) as f32)
    }

    /// Bytes per second.
    pub fn speed(&self) -> f64 {
        let secs = self.elapsed.as_secs_f64();
        if secs > 0.05 {
            self.done as f64 / secs
        } else {
            0.0
        }
    }

    pub fn remaining(&self) -> Option<Duration> {
        let speed = self.speed();
        if self.total == 0 || speed < 1.0 || self.done == 0 {
            return None;
        }
        let left = self.total.saturating_sub(self.done) as f64 / speed;
        Some(Duration::from_secs_f64(left))
    }
}

impl Progress {
    pub fn new() -> Self {
        Self {
            total: AtomicU64::new(0),
            done: AtomicU64::new(0),
            file_total: AtomicU64::new(0),
            file_done: AtomicU64::new(0),
            packed: Arc::new(AtomicU64::new(0)),
            files_done: AtomicU64::new(0),
            files_total: AtomicU64::new(0),
            current: Mutex::new(String::new()),
            phase: Mutex::new(String::new()),
            cancel: AtomicBool::new(false),
            paused: AtomicBool::new(false),
            started: Instant::now(),
            pause_state: Mutex::new(PauseState::default()),
        }
    }

    pub fn snapshot(&self) -> ProgressSnapshot {
        ProgressSnapshot {
            total: self.total.load(Ordering::Relaxed),
            done: self.done.load(Ordering::Relaxed),
            file_total: self.file_total.load(Ordering::Relaxed),
            file_done: self.file_done.load(Ordering::Relaxed),
            packed: self.packed.load(Ordering::Relaxed),
            files_done: self.files_done.load(Ordering::Relaxed),
            files_total: self.files_total.load(Ordering::Relaxed),
            current: self.current.lock().map(|s| s.clone()).unwrap_or_default(),
            phase: self.phase.lock().map(|s| s.clone()).unwrap_or_default(),
            elapsed: self.elapsed(),
            paused: self.is_paused(),
        }
    }

    pub fn elapsed(&self) -> Duration {
        let st = self.pause_state.lock();
        let (acc, since) = match &st {
            Ok(s) => (s.accumulated, s.since),
            Err(_) => (Duration::ZERO, None),
        };
        let mut paused = acc;
        if let Some(since) = since {
            paused += since.elapsed();
        }
        self.started.elapsed().saturating_sub(paused)
    }

    pub fn set_current(&self, name: impl Into<String>, size: u64) {
        if let Ok(mut c) = self.current.lock() {
            *c = name.into();
        }
        self.file_total.store(size, Ordering::Relaxed);
        self.file_done.store(0, Ordering::Relaxed);
    }

    pub fn set_phase(&self, phase: impl Into<String>) {
        if let Ok(mut p) = self.phase.lock() {
            *p = phase.into();
        }
    }

    pub fn add_done(&self, n: u64) {
        self.done.fetch_add(n, Ordering::Relaxed);
        self.file_done.fetch_add(n, Ordering::Relaxed);
    }

    pub fn file_finished(&self) {
        self.files_done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.set_paused(false);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }

    pub fn set_paused(&self, paused: bool) {
        let was = self.paused.swap(paused, Ordering::Relaxed);
        if was == paused {
            return;
        }
        if let Ok(mut st) = self.pause_state.lock() {
            if paused {
                st.since = Some(Instant::now());
            } else if let Some(since) = st.since.take() {
                st.accumulated += since.elapsed();
            }
        }
    }

    /// Blocks while paused; returns an error if the task was cancelled.
    pub fn checkpoint(&self) -> io::Result<()> {
        while self.is_paused() && !self.is_cancelled() {
            thread::sleep(Duration::from_millis(40));
        }
        if self.is_cancelled() {
            return Err(cancelled_io());
        }
        Ok(())
    }
}

impl Default for Progress {
    fn default() -> Self {
        Self::new()
    }
}

/// What to do with a file that already exists at the destination.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum OverwriteMode {
    #[default]
    Ask,
    Overwrite,
    Skip,
    AutoRename,
}

impl OverwriteMode {
    pub const ALL: [OverwriteMode; 4] = [
        OverwriteMode::Ask,
        OverwriteMode::Overwrite,
        OverwriteMode::Skip,
        OverwriteMode::AutoRename,
    ];

    pub fn key(self) -> &'static str {
        match self {
            OverwriteMode::Ask => "ask",
            OverwriteMode::Overwrite => "overwrite",
            OverwriteMode::Skip => "skip",
            OverwriteMode::AutoRename => "rename",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.key() == s)
    }

    pub fn label(self) -> &'static str {
        match self {
            OverwriteMode::Ask => tr!("Питати", "Ask before overwrite"),
            OverwriteMode::Overwrite => tr!("Перезаписувати без підтвердження", "Overwrite without prompt"),
            OverwriteMode::Skip => tr!("Пропускати існуючі", "Skip existing files"),
            OverwriteMode::AutoRename => tr!("Автоматично перейменовувати", "Auto rename"),
        }
    }
}

/// Answer of the user to an overwrite question.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverwriteAnswer {
    Yes,
    YesToAll,
    No,
    NoToAll,
    Rename,
    RenameAll,
    Cancel,
}

/// A question a worker asks the UI (the worker blocks until answered).
#[derive(Debug)]
pub enum Question {
    Overwrite {
        path: PathBuf,
        existing_size: Option<u64>,
        existing_modified: Option<std::time::SystemTime>,
        new_size: u64,
        new_modified: Option<std::time::SystemTime>,
    },
}

pub enum TaskEvent {
    Ask(Question, Sender<OverwriteAnswer>),
    Finished(Result<TaskOutput, ArchiveError>),
}

/// Result payload of a finished task.
pub enum TaskOutput {
    /// Nothing special; refresh the current view.
    Done { message: Option<String> },
    /// An archive was listed.
    Listed(Box<crate::core::OpenedArchive>),
    /// A file was extracted to a temporary location and should be opened.
    OpenFile(PathBuf),
    /// Hash sums were computed.
    Hashes(Vec<crate::core::hash::FileHash>),
    /// Recursive size statistics.
    DirStats(crate::fs::DirStats),
}

/// Context handed to the job closure on the worker thread.
#[derive(Clone)]
pub struct TaskCtx {
    pub progress: Arc<Progress>,
    events: Sender<TaskEvent>,
    repaint: egui::Context,
    /// Sticky overwrite decision (after "Yes to all"/"No to all").
    sticky: Arc<Mutex<Option<OverwriteMode>>>,
}

impl TaskCtx {
    pub fn checkpoint(&self) -> Result<(), ArchiveError> {
        self.progress.checkpoint().map_err(ArchiveError::from)
    }

    /// Resolve what to do with an existing destination file.
    pub fn resolve_overwrite(
        &self,
        mode: OverwriteMode,
        question: Question,
    ) -> Result<OverwriteMode, ArchiveError> {
        if let Ok(s) = self.sticky.lock()
            && let Some(m) = *s
        {
            return Ok(m);
        }
        if mode != OverwriteMode::Ask {
            return Ok(mode);
        }
        let (tx, rx) = bounded(1);
        self.events
            .send(TaskEvent::Ask(question, tx))
            .map_err(|_| ArchiveError::Cancelled)?;
        self.repaint.request_repaint();
        // Elapsed time should not include waiting for the user.
        self.progress.set_paused(true);
        let answer = rx.recv().unwrap_or(OverwriteAnswer::Cancel);
        self.progress.set_paused(false);
        let set_sticky = |m: OverwriteMode| {
            if let Ok(mut s) = self.sticky.lock() {
                *s = Some(m);
            }
        };
        Ok(match answer {
            OverwriteAnswer::Yes => OverwriteMode::Overwrite,
            OverwriteAnswer::No => OverwriteMode::Skip,
            OverwriteAnswer::Rename => OverwriteMode::AutoRename,
            OverwriteAnswer::YesToAll => {
                set_sticky(OverwriteMode::Overwrite);
                OverwriteMode::Overwrite
            }
            OverwriteAnswer::NoToAll => {
                set_sticky(OverwriteMode::Skip);
                OverwriteMode::Skip
            }
            OverwriteAnswer::RenameAll => {
                set_sticky(OverwriteMode::AutoRename);
                OverwriteMode::AutoRename
            }
            OverwriteAnswer::Cancel => {
                self.progress.cancel();
                return Err(ArchiveError::Cancelled);
            }
        })
    }

    /// Wrap a reader so that consumed bytes are counted and pause/cancel are honoured.
    pub fn reader<R: Read>(&self, inner: R) -> ProgressReader<R> {
        ProgressReader {
            inner,
            progress: self.progress.clone(),
        }
    }

    /// A context without a progress window (tests, synchronous extraction for drag-out).
    pub fn detached() -> Self {
        let (tx, _rx) = unbounded();
        TaskCtx {
            progress: Arc::new(Progress::new()),
            events: tx,
            repaint: egui::Context::default(),
            sticky: Arc::new(Mutex::new(None)),
        }
    }
}

/// Reader adapter that reports progress and supports pause / cancel.
pub struct ProgressReader<R> {
    inner: R,
    progress: Arc<Progress>,
}

impl<R: Read> Read for ProgressReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.progress.checkpoint()?;
        let n = self.inner.read(buf)?;
        self.progress.add_done(n as u64);
        Ok(n)
    }
}

/// Kind of a task, used by the UI to decide how to present it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskKind {
    List,
    Extract,
    Create,
    Test,
    Copy,
    Move,
    Delete,
    Hash,
    Stats,
    Preview,
}

impl TaskKind {
    /// Quick tasks are shown only as a spinner in the status bar.
    pub fn is_quiet(self) -> bool {
        matches!(self, TaskKind::List | TaskKind::Stats | TaskKind::Delete)
    }

    pub fn shows_ratio(self) -> bool {
        matches!(self, TaskKind::Create)
    }
}

/// Handle of a running task, owned by the UI.
pub struct TaskHandle {
    pub id: u64,
    pub kind: TaskKind,
    pub title: String,
    pub progress: Arc<Progress>,
    pub events: Receiver<TaskEvent>,
    pub background: bool,
    /// Pending question from the worker, if any.
    pub pending: Option<(Question, Sender<OverwriteAnswer>)>,
}

/// Spawns jobs on worker threads.
pub struct WorkerPool {
    next_id: u64,
    repaint: egui::Context,
}

impl WorkerPool {
    pub fn new(repaint: egui::Context) -> Self {
        Self {
            next_id: 1,
            repaint,
        }
    }

    pub fn spawn<F>(&mut self, kind: TaskKind, title: impl Into<String>, job: F) -> TaskHandle
    where
        F: FnOnce(&TaskCtx) -> Result<TaskOutput, ArchiveError> + Send + 'static,
    {
        let (tx, rx) = unbounded();
        let progress = Arc::new(Progress::new());
        let ctx = TaskCtx {
            progress: progress.clone(),
            events: tx.clone(),
            repaint: self.repaint.clone(),
            sticky: Arc::new(Mutex::new(None)),
        };
        let repaint = self.repaint.clone();
        let title = title.into();
        let thread_name = format!("packcraft-task-{}", self.next_id);
        let spawn_result = thread::Builder::new().name(thread_name).spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&ctx)))
                .unwrap_or_else(|panic| {
                    let msg = panic
                        .downcast_ref::<String>()
                        .cloned()
                        .or_else(|| panic.downcast_ref::<&str>().map(|s| (*s).to_owned()))
                        .unwrap_or_else(|| tr!("невідома помилка", "unknown error").into());
                    Err(ArchiveError::other(trf!("Внутрішня помилка: {msg}", "Internal error: {msg}")))
                });
            let result = match result {
                Err(_) if ctx.progress.is_cancelled() => Err(ArchiveError::Cancelled),
                r => r,
            };
            let _ = tx.send(TaskEvent::Finished(result));
            repaint.request_repaint();
        });
        if let Err(e) = spawn_result {
            let (tx2, rx2) = unbounded();
            let _ = tx2.send(TaskEvent::Finished(Err(ArchiveError::io(
                tr!("Не вдалося створити потік", "Cannot create thread"),
                e,
            ))));
            let id = self.next_id;
            self.next_id += 1;
            return TaskHandle {
                id,
                kind,
                title,
                progress,
                events: rx2,
                background: false,
                pending: None,
            };
        }
        let id = self.next_id;
        self.next_id += 1;
        TaskHandle {
            id,
            kind,
            title,
            progress,
            events: rx,
            background: false,
            pending: None,
        }
    }
}

//! A single worker thread that runs blocking storage jobs from a bounded queue,
//! plus helpers for private files and, with the `redb` feature, a private redb
//! database.
//!
//! [`Worker::start`] spawns the thread and runs an initializer on it. The
//! initializer opens its resources (files, a database) and then calls
//! [`Inbox::run`], so the resources never leave the worker thread. Clients submit
//! jobs without blocking; each job carries its own reply channel. A job that was
//! accepted runs even if its submitter stops waiting for the reply.
//!
//! [`Worker::close`] stops accepting jobs, waits for every accepted job, drops the
//! initializer's resources and joins the thread. A [`ScopeOwner`] groups the jobs
//! of one user of the worker so that they can be stopped and waited for without
//! closing the worker for everyone else.

#![forbid(unsafe_code)]

mod completion;
#[cfg(feature = "redb")]
pub mod database;
pub mod files;
pub use completion::Completion;

use std::{
    collections::VecDeque,
    fmt,
    num::NonZeroUsize,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Condvar, Mutex, MutexGuard, Weak,
    },
    task::{Context, Wake, Waker},
    thread::{self, JoinHandle, ThreadId},
};

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The worker did not start. The thread has already exited, and every resource
/// the initializer opened has been dropped.
#[derive(Debug)]
pub enum StartError<E> {
    Spawn(std::io::Error),
    Initialization(E),
    /// The initializer returned `Ok` without calling [`Inbox::run`].
    NotReady,
    Panicked,
}
impl<E: fmt::Display> fmt::Display for StartError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(error) => write!(formatter, "cannot spawn the storage worker: {error}"),
            Self::Initialization(error) => {
                write!(formatter, "storage worker initialization failed: {error}")
            }
            Self::NotReady => {
                formatter.write_str("storage worker initializer returned without running its inbox")
            }
            Self::Panicked => formatter.write_str("storage worker panicked during startup"),
        }
    }
}
impl<E: fmt::Debug + fmt::Display> std::error::Error for StartError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(error) => Some(error),
            Self::Initialization(_) | Self::NotReady | Self::Panicked => None,
        }
    }
}

/// How the worker finished. Every call to [`Worker::close`] and every
/// [`Completion`] observer receives the same value.
#[derive(Debug)]
pub enum CloseError<E> {
    /// The initializer returned this error after its inbox stopped.
    Failed(Arc<E>),
    /// A job or the initializer panicked. Jobs still queued were dropped.
    Panicked,
    /// The worker cannot wait for itself.
    Reentrant,
}
impl<E> Clone for CloseError<E> {
    fn clone(&self) -> Self {
        match self {
            Self::Failed(error) => Self::Failed(Arc::clone(error)),
            Self::Panicked => Self::Panicked,
            Self::Reentrant => Self::Reentrant,
        }
    }
}
impl<E: fmt::Display> fmt::Display for CloseError<E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Failed(error) => write!(formatter, "storage worker failed: {error}"),
            Self::Panicked => formatter.write_str("storage worker panicked"),
            Self::Reentrant => {
                formatter.write_str("storage worker cannot wait for itself to close")
            }
        }
    }
}
impl<E: fmt::Debug + fmt::Display> std::error::Error for CloseError<E> {}

/// The job was not accepted and is returned to the caller.
pub enum SubmitError<J> {
    Full(J),
    Closed(J),
    /// A job cannot be submitted from the worker's own thread: waiting for it
    /// there would deadlock.
    Reentrant(J),
}
impl<J> fmt::Debug for SubmitError<J> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let variant = match self {
            Self::Full(_) => "Full",
            Self::Closed(_) => "Closed",
            Self::Reentrant(_) => "Reentrant",
        };
        formatter.debug_tuple(variant).finish_non_exhaustive()
    }
}
impl<J> fmt::Display for SubmitError<J> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Full(_) => "storage worker queue is full",
            Self::Closed(_) => "storage worker or scope is closed",
            Self::Reentrant(_) => "storage worker cannot submit a job to itself",
        })
    }
}
impl<J> std::error::Error for SubmitError<J> {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrainError {
    /// The worker cannot wait for its own scope.
    Reentrant,
    /// The worker panicked before running every job of the scope.
    WorkerFailed,
}
impl fmt::Display for DrainError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Reentrant => "storage worker cannot wait for its own scope",
            Self::WorkerFailed => "storage worker panicked before finishing the scope's jobs",
        })
    }
}
impl std::error::Error for DrainError {}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Slot {
    Ordinary,
    Control,
}

#[derive(Default)]
struct ScopeState {
    closed: bool,
    pending: usize,
    failed: bool,
}
#[derive(Default)]
struct Scope {
    state: Mutex<ScopeState>,
    drained: Condvar,
}
struct Queued<J> {
    job: J,
    scope: Arc<Scope>,
}
struct Queue<J> {
    jobs: VecDeque<Queued<J>>,
    control: Option<Queued<J>>,
    closed: bool,
    progress: bool,
    thread: Option<ThreadId>,
}
/// Reports whether the worker has stopped accepting jobs. It is set before
/// `request_close`, `close` or dropping the [`Worker`] returns, even while a job
/// is still running, and when the worker thread exits. It keeps nothing alive
/// and cannot submit jobs.
#[derive(Clone)]
pub struct CloseSignal(Arc<AtomicBool>);
impl CloseSignal {
    pub fn is_closed(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

struct Shared<J> {
    queue: Mutex<Queue<J>>,
    available: Condvar,
    capacity: NonZeroUsize,
    close: CloseSignal,
}
impl<J> Shared<J> {
    fn request_close(&self) {
        {
            let mut queue = lock(&self.queue);
            queue.closed = true;
            self.close.0.store(true, Ordering::Release);
        }
        self.available.notify_all();
    }
    fn is_current_thread(&self) -> bool {
        lock(&self.queue).thread == Some(thread::current().id())
    }
}

/// Submits jobs. Dropping a client never closes the worker.
pub struct Client<J> {
    shared: Weak<Shared<J>>,
    scope: Arc<Scope>,
}
impl<J> Clone for Client<J> {
    fn clone(&self) -> Self {
        Self {
            shared: self.shared.clone(),
            scope: Arc::clone(&self.scope),
        }
    }
}
impl<J> Client<J> {
    /// Queue a job without blocking. At most `capacity` jobs wait in the queue,
    /// in addition to the one that is running.
    pub fn try_submit(&self, job: J) -> Result<(), SubmitError<J>> {
        self.submit(job, Slot::Ordinary)
    }
    fn submit(&self, job: J, slot: Slot) -> Result<(), SubmitError<J>> {
        let Some(shared) = self.shared.upgrade() else {
            return Err(SubmitError::Closed(job));
        };
        let mut queue = lock(&shared.queue);
        if queue.thread == Some(thread::current().id()) {
            return Err(SubmitError::Reentrant(job));
        }
        let mut scope = lock(&self.scope.state);
        if queue.closed || scope.closed {
            return Err(SubmitError::Closed(job));
        }
        let full = match slot {
            Slot::Ordinary => queue.jobs.len() >= shared.capacity.get(),
            Slot::Control => queue.control.is_some(),
        };
        if full {
            return Err(SubmitError::Full(job));
        }
        scope.pending += 1;
        let queued = Queued {
            job,
            scope: Arc::clone(&self.scope),
        };
        match slot {
            Slot::Ordinary => queue.jobs.push_back(queued),
            Slot::Control => queue.control = Some(queued),
        }
        shared.available.notify_one();
        Ok(())
    }
}

/// Submits to the worker's single control slot, which is separate from the
/// ordinary queue.
///
/// A control job can be queued when the ordinary queue is full, so give this
/// client only to code that manages the worker's lifecycle. A control job runs
/// ahead of queued ordinary jobs. After each control job, one ordinary job runs
/// before the next control job, so a stream of control jobs cannot starve
/// ordinary work. A control job never interrupts the job that is running.
pub struct ControlClient<J>(Client<J>);
impl<J> Clone for ControlClient<J> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}
impl<J> ControlClient<J> {
    /// Queue a control job. `Full` means another control job is waiting.
    pub fn try_submit(&self, job: J) -> Result<(), SubmitError<J>> {
        self.0.submit(job, Slot::Control)
    }
}

/// The jobs of one user of a shared worker. Closing a scope stops its own
/// clients and waits for its own jobs; other scopes keep running.
pub struct ScopeOwner<J> {
    client: Client<J>,
}
impl<J> ScopeOwner<J> {
    pub fn client(&self) -> Client<J> {
        self.client.clone()
    }
    /// A client for the worker's control slot whose jobs belong to this scope.
    pub fn control_client(&self) -> ControlClient<J> {
        ControlClient(self.client())
    }
    /// Stop accepting jobs for this scope without waiting. Accepted jobs still run.
    pub fn request_close(&self) {
        lock(&self.client.scope.state).closed = true;
    }
    /// Stop accepting jobs for this scope and wait until its accepted jobs have
    /// run. There is no timeout: this waits as long as those jobs take.
    pub fn close(&mut self) -> Result<(), DrainError> {
        if self
            .client
            .shared
            .upgrade()
            .is_some_and(|shared| shared.is_current_thread())
        {
            return Err(DrainError::Reentrant);
        }
        let scope = &self.client.scope;
        let mut state = lock(&scope.state);
        state.closed = true;
        while state.pending != 0 {
            state = scope
                .drained
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        if state.failed {
            Err(DrainError::WorkerFailed)
        } else {
            Ok(())
        }
    }
}
impl<J> Drop for ScopeOwner<J> {
    fn drop(&mut self) {
        lock(&self.client.scope.state).closed = true;
    }
}

/// The worker thread. Dropping it stops accepting jobs but does not wait: the
/// thread keeps running until its accepted jobs finish. Call [`Worker::close`] to
/// wait and to learn how the worker finished.
pub struct Worker<J, E> {
    shared: Arc<Shared<J>>,
    root: Arc<Scope>,
    thread: Option<JoinHandle<()>>,
    completion: Completion<E>,
}
impl<J: Send + 'static, E: Send + Sync + 'static> Worker<J, E> {
    /// Spawn the worker and run `initialize` on it. Returns once the initializer
    /// calls [`Inbox::run`] or [`Inbox::run_owned`]. If it fails or panics
    /// instead, the thread is joined before the error is returned.
    ///
    /// There is no timeout: if the initializer blocks, `start` blocks with it.
    /// Callers that need a deadline must bound the initializer's own work.
    pub fn start(
        name: impl Into<String>,
        capacity: NonZeroUsize,
        initialize: impl FnOnce(Inbox<J>) -> Result<(), E> + Send + 'static,
    ) -> Result<Self, StartError<E>> {
        let shared = Arc::new(Shared {
            queue: Mutex::new(Queue {
                jobs: VecDeque::new(),
                control: None,
                closed: false,
                progress: false,
                thread: None,
            }),
            available: Condvar::new(),
            capacity,
            close: CloseSignal(Arc::new(AtomicBool::new(false))),
        });
        let (ready, readiness) = mpsc::sync_channel(1);
        let worker_shared = Arc::clone(&shared);
        let completion = Completion::new();
        let completed = completion.clone();
        let thread = thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                lock(&worker_shared.queue).thread = Some(thread::current().id());
                completed.set_thread(thread::current().id());
                // Everything the initializer owns is dropped before the result
                // is published to `Completion` observers.
                let outcome = catch_unwind(AssertUnwindSafe(|| {
                    let _exit = ExitGuard(Arc::clone(&worker_shared));
                    initialize(Inbox {
                        shared: worker_shared,
                        ready,
                    })
                }));
                let result = match outcome {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(error)) => Err(CloseError::Failed(Arc::new(error))),
                    Err(_) => Err(CloseError::Panicked),
                };
                completed.finish(result);
            })
            .map_err(StartError::Spawn)?;
        if readiness.recv().is_err() {
            if thread.join().is_err() {
                return Err(StartError::Panicked);
            }
            return match completion.take_startup_result() {
                Some(Err(CloseError::Failed(error))) => match Arc::try_unwrap(error) {
                    Ok(error) => Err(StartError::Initialization(error)),
                    Err(_) => Err(StartError::Panicked),
                },
                Some(Ok(())) => Err(StartError::NotReady),
                _ => Err(StartError::Panicked),
            };
        }
        Ok(Self {
            shared,
            root: Arc::default(),
            thread: Some(thread),
            completion,
        })
    }
}
impl<J, E> Worker<J, E> {
    pub fn client(&self) -> Client<J> {
        Client {
            shared: Arc::downgrade(&self.shared),
            scope: Arc::clone(&self.root),
        }
    }
    /// A client for the worker's control slot. See [`ControlClient`].
    pub fn control_client(&self) -> ControlClient<J> {
        ControlClient(self.client())
    }
    /// A new scope on this worker. On a closed worker the scope is closed too.
    pub fn scope(&self) -> ScopeOwner<J> {
        ScopeOwner {
            client: Client {
                shared: Arc::downgrade(&self.shared),
                scope: Arc::default(),
            },
        }
    }
    /// Stop accepting jobs without waiting. This works even when the queue is full.
    pub fn request_close(&self) {
        self.shared.request_close();
    }
    pub fn close_signal(&self) -> CloseSignal {
        self.shared.close.clone()
    }
    /// A future that resolves once the worker has finished and dropped its
    /// resources. It does not close the worker: call `request_close` first. It
    /// needs no async runtime, and dropping it or the [`Worker`] changes nothing.
    pub fn closed(&self) -> Completion<E> {
        self.completion.clone()
    }
    /// Stop accepting jobs, wait for the accepted ones, drop the initializer's
    /// resources and join the thread. Repeated calls return the same result.
    ///
    /// There is no timeout: this waits as long as the accepted jobs take. To
    /// wait with a deadline, call `request_close` and wait on [`Worker::closed`]
    /// with the caller's own timer.
    pub fn close(&mut self) -> Result<(), CloseError<E>> {
        if self.shared.is_current_thread() {
            return Err(CloseError::Reentrant);
        }
        self.request_close();
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                self.completion.finish(Err(CloseError::Panicked));
            }
        }
        self.completion
            .status()
            .unwrap_or(Err(CloseError::Panicked))
    }
}
impl<J, E> Drop for Worker<J, E> {
    fn drop(&mut self) {
        self.shared.request_close();
    }
}

/// The worker's side of the queue, passed to the initializer. Calling
/// [`Inbox::run`] or [`Inbox::run_owned`] signals that startup succeeded.
pub struct Inbox<J> {
    shared: Arc<Shared<J>>,
    ready: mpsc::SyncSender<()>,
}
/// An event for an [`Inbox::run_owned`] handler.
pub enum OwnerEvent<J> {
    Job(J),
    /// A waker from the handler's [`Context`] or [`Inbox::progress_waker`] was
    /// woken. Several wakes before the handler runs arrive as one event.
    Progress,
    /// The worker stopped accepting jobs. Delivered once, before any further
    /// queued job, even when the queue is full.
    Closing,
}

/// Whether an [`Inbox::run_owned`] handler still has unfinished work of its own.
/// The worker exits only after closing, once the queue is empty and the handler
/// last returned `Drained`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OwnerProgress {
    Pending,
    Drained,
}

struct ProgressWake<J>(Weak<Shared<J>>);
impl<J: Send + 'static> Wake for ProgressWake<J> {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(shared) = self.0.upgrade() {
            lock(&shared.queue).progress = true;
            shared.available.notify_one();
        }
    }
}

enum Next<J> {
    Job(Queued<J>, Slot),
    Progress,
    Closing,
}

impl<J: Send + 'static> Inbox<J> {
    /// An ordinary client for resources built during initialization. It does not
    /// keep the worker alive. Submitting from the worker thread returns
    /// `Reentrant`.
    pub fn client(&self) -> Client<J> {
        Client {
            shared: Arc::downgrade(&self.shared),
            scope: Arc::default(),
        }
    }

    pub fn close_signal(&self) -> CloseSignal {
        self.shared.close.clone()
    }

    /// A waker that delivers [`OwnerEvent::Progress`], for resources built
    /// before [`Inbox::run_owned`] starts. It does not keep the worker alive;
    /// waking it after the worker exits does nothing.
    pub fn progress_waker(&self) -> Waker {
        Waker::from(Arc::new(ProgressWake(Arc::downgrade(&self.shared))))
    }

    /// Signal that startup succeeded, then run jobs in submission order. Returns
    /// after the worker is closed and every accepted job has run.
    pub fn run(self, mut execute: impl FnMut(J)) {
        self.run_owned(|event, _| {
            if let OwnerEvent::Job(job) = event {
                execute(job);
            }
            OwnerProgress::Drained
        });
    }

    /// Like [`Inbox::run`], for a handler that keeps futures of its own between
    /// jobs. The handler polls them with the supplied [`Context`]; waking that
    /// context delivers [`OwnerEvent::Progress`] without using queue capacity.
    /// Progress events and queued jobs alternate, so a future that wakes itself
    /// continuously cannot starve queued jobs. Each handler call must return
    /// promptly; no executor or extra thread is created.
    ///
    /// After [`OwnerEvent::Closing`], accepted jobs are still delivered. Return
    /// [`OwnerProgress::Pending`] until the handler's own work has finished.
    /// [`ScopeOwner::close`] waits only for queued jobs, not for that work.
    /// A panic drops the remaining jobs and fails the worker, as for `run`.
    pub fn run_owned(
        self,
        mut handle: impl FnMut(OwnerEvent<J>, &mut Context<'_>) -> OwnerProgress,
    ) {
        let waker = self.progress_waker();
        let mut context = Context::from_waker(&waker);
        // Poll the handler's futures once even if no job ever arrives.
        lock(&self.shared.queue).progress = true;
        if self.ready.send(()).is_err() {
            self.shared.request_close();
        }
        let mut close_delivered = false;
        let mut last_progress = false;
        let mut last_control = false;
        let mut progress = OwnerProgress::Pending;
        loop {
            let next = {
                let mut queue = lock(&self.shared.queue);
                loop {
                    if queue.closed && !close_delivered {
                        close_delivered = true;
                        break Some(Next::Closing);
                    }
                    if queue.closed
                        && queue.jobs.is_empty()
                        && queue.control.is_none()
                        && progress == OwnerProgress::Drained
                    {
                        break None;
                    }
                    if !last_control || (queue.jobs.is_empty() && !queue.progress) {
                        if let Some(job) = queue.control.take() {
                            break Some(Next::Job(job, Slot::Control));
                        }
                    }
                    if queue.progress && (!last_progress || queue.jobs.is_empty()) {
                        queue.progress = false;
                        break Some(Next::Progress);
                    }
                    if let Some(job) = queue.jobs.pop_front() {
                        break Some(Next::Job(job, Slot::Ordinary));
                    }
                    queue = self
                        .shared
                        .available
                        .wait(queue)
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                }
            };
            match next {
                Some(Next::Job(Queued { job, scope }, slot)) => {
                    let mut completion = JobCompletion {
                        scope,
                        finished: false,
                    };
                    progress = handle(OwnerEvent::Job(job), &mut context);
                    completion.finished = true;
                    last_control = slot == Slot::Control;
                    if slot == Slot::Ordinary {
                        last_progress = false;
                    }
                }
                Some(Next::Progress) => {
                    progress = handle(OwnerEvent::Progress, &mut context);
                    last_progress = true;
                    last_control = false;
                }
                Some(Next::Closing) => {
                    progress = handle(OwnerEvent::Closing, &mut context);
                    last_progress = false;
                    last_control = false;
                }
                None => return,
            }
        }
    }
}

struct JobCompletion {
    scope: Arc<Scope>,
    finished: bool,
}
impl Drop for JobCompletion {
    fn drop(&mut self) {
        let mut state = lock(&self.scope.state);
        state.pending -= 1;
        state.failed |= !self.finished;
        self.scope.drained.notify_all();
    }
}
struct ExitGuard<J>(Arc<Shared<J>>);
impl<J> Drop for ExitGuard<J> {
    fn drop(&mut self) {
        let abandoned = {
            let mut queue = lock(&self.0.queue);
            queue.closed = true;
            self.0.close.0.store(true, Ordering::Release);
            (std::mem::take(&mut queue.jobs), queue.control.take())
        };
        // Dropped jobs may run arbitrary code; keep that outside the queue lock.
        for Queued { job, scope } in abandoned.0.into_iter().chain(abandoned.1) {
            let _completion = JobCompletion {
                scope,
                finished: false,
            };
            drop(job);
        }
        self.0.available.notify_all();
    }
}

#[cfg(test)]
mod tests;

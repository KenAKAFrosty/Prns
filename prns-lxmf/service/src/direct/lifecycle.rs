//! Ownership of the worker and in-flight send tasks, and their bounded join.

use std::collections::BTreeMap;
use std::future::Future;
use std::mem;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::Poll;
use std::vec::Vec;

use tokio::sync::{watch, Mutex as AsyncMutex};
use tokio::task::{JoinError, JoinHandle};
use tokio::time::Instant;

use crate::record::LocalRecordId;

/// Why [`crate::DirectLxmfService::stop`] did not confirm a clean stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DirectServiceStopError {
    /// A task did not finish within the stop deadline; calling `stop` again resumes the join.
    #[error("service tasks did not finish before the stop deadline")]
    JoinTimedOut,
    /// A service task panicked; cleanup is not proven.
    #[error("a service task failed")]
    WorkerFailed,
}

pub(crate) struct Lifecycle {
    pub(crate) shutdown: watch::Sender<bool>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    attempts: Mutex<BTreeMap<LocalRecordId, JoinHandle<()>>>,
    pub(crate) admission: AsyncMutex<()>,
    task_failed: AtomicBool,
}

impl Lifecycle {
    pub(crate) fn new(shutdown: watch::Sender<bool>, tasks: Vec<JoinHandle<()>>) -> Self {
        Self {
            shutdown,
            tasks: Mutex::new(tasks),
            attempts: Mutex::new(BTreeMap::new()),
            admission: AsyncMutex::new(()),
            task_failed: AtomicBool::new(false),
        }
    }

    /// The worker and other long-running tasks not yet joined.
    pub(crate) fn tasks(&self) -> MutexGuard<'_, Vec<JoinHandle<()>>> {
        self.tasks.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn attempts(&self) -> MutexGuard<'_, BTreeMap<LocalRecordId, JoinHandle<()>>> {
        self.attempts.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn observe_join(&self, result: Result<(), JoinError>) {
        if result.is_err_and(|error| !error.is_cancelled()) {
            self.task_failed.store(true, Ordering::Release);
        }
    }

    pub(crate) fn abort_all(&self) {
        for attempt in self.attempts().values() {
            attempt.abort();
        }
        for task in self.tasks().iter() {
            task.abort();
        }
    }

    /// Join the long-running tasks, then every attempt. The handles stay owned
    /// here while awaited, so a cancelled or timed-out stop can resume the same join.
    pub(crate) async fn join(&self, deadline: Instant) -> Result<(), DirectServiceStopError> {
        while tokio::time::timeout_at(
            deadline,
            std::future::poll_fn(|context| {
                let mut tasks = self.tasks();
                let Some(task) = tasks.last_mut() else {
                    return Poll::Ready(false);
                };
                match Pin::new(task).poll(context) {
                    Poll::Ready(result) => {
                        self.observe_join(result);
                        tasks.pop();
                        Poll::Ready(true)
                    }
                    Poll::Pending => Poll::Pending,
                }
            }),
        )
        .await
        .map_err(|_| DirectServiceStopError::JoinTimedOut)?
        {}
        while tokio::time::timeout_at(
            deadline,
            std::future::poll_fn(|context| {
                let mut attempts = self.attempts();
                let Some(mut entry) = attempts.first_entry() else {
                    return Poll::Ready(false);
                };
                match Pin::new(entry.get_mut()).poll(context) {
                    Poll::Ready(result) => {
                        self.observe_join(result);
                        entry.remove();
                        Poll::Ready(true)
                    }
                    Poll::Pending => Poll::Pending,
                }
            }),
        )
        .await
        .map_err(|_| DirectServiceStopError::JoinTimedOut)?
        {}
        if self.task_failed.load(Ordering::Acquire) {
            return Err(DirectServiceStopError::WorkerFailed);
        }
        Ok(())
    }
}

impl Drop for Lifecycle {
    fn drop(&mut self) {
        let tasks = mem::take(&mut *self.tasks());
        for task in tasks {
            task.abort();
        }
        let attempts = mem::take(&mut *self.attempts());
        for attempt in attempts.into_values() {
            attempt.abort();
        }
    }
}

//! Deleting the installation on the user's request.
//!
//! A reset review names one installation: the platform's root, the
//! installation directory and its marker, by device and inode. JavaScript
//! never passes a path. The reset closes the runtime and the saved
//! connections before it removes any file.
use super::error::{AppBootstrapError, Result};
use super::installation::{self, DIRECTORY};
use super::marker;
use super::{releases_files, Claim, Registry, Slot, State, PROCESS};
use prns_service_runtime_uniffi::ServiceRuntime;
use prns_storage::files;
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};

/// A file's device and inode, which a rename or replacement changes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}
impl FileIdentity {
    #[cfg(unix)]
    fn read(path: &Path) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = std::fs::symlink_metadata(path)?;
        Ok(Self {
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }

    #[cfg(not(unix))]
    fn read(_path: &Path) -> Result<Self> {
        Err(AppBootstrapError::InvalidPath)
    }
}

/// The marker as the review saw it. A missing marker is allowed: a reset can
/// remove an installation whose marker was never written.
#[derive(PartialEq, Eq)]
struct MarkerIdentity {
    file: FileIdentity,
    length: u64,
    modified: std::time::SystemTime,
}
impl MarkerIdentity {
    fn read(path: &Path) -> Result<Option<Self>> {
        let metadata = match std::fs::symlink_metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // A damaged marker file can be reset; a directory in its place is not
        // an installation this app made.
        if metadata.is_dir() {
            return Err(AppBootstrapError::MarkerNotAFile);
        }
        Ok(Some(Self {
            file: FileIdentity::read(path)?,
            length: metadata.len(),
            modified: metadata.modified()?,
        }))
    }
}

/// One reviewed installation. Keeping it closes nothing and holds no key.
#[derive(uniffi::Object)]
pub struct AppResetReview {
    root: PathBuf,
    root_identity: FileIdentity,
    directory: FileIdentity,
    marker: Option<MarkerIdentity>,
    runtime: Option<Arc<ServiceRuntime>>,
    generation: u64,
    deletion_started: AtomicBool,
    marker_removed: AtomicBool,
    directory_removed: AtomicBool,
    completed: AtomicBool,
}
#[uniffi::export]
impl AppResetReview {
    /// Whether a reset with this review has removed any file. Until then the
    /// installation is intact and can be opened again.
    pub fn deletion_started(&self) -> bool {
        self.deletion_started.load(Ordering::Acquire)
    }
}
impl AppResetReview {
    fn matches(&self, state: &State) -> bool {
        let runtime = match &state.slot {
            Slot::Open(installation) => Some(&installation.runtime),
            Slot::Empty | Slot::Failed { .. } => None,
        };
        state.root.as_ref() == Some(&self.root)
            && state.generation == self.generation
            && match (&self.runtime, runtime) {
                (Some(reviewed), Some(current)) => Arc::ptr_eq(reviewed, current),
                (None, None) => true,
                _ => false,
            }
    }

    fn verify(&self) -> Result<()> {
        files::check_private_directory(&self.root)?;
        if FileIdentity::read(&self.root)? != self.root_identity {
            return Err(AppBootstrapError::StaleResetReview);
        }
        let directory = self.root.join(DIRECTORY);
        if self.directory_removed.load(Ordering::Acquire) {
            let removed = std::fs::symlink_metadata(directory)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);
            return if removed {
                Ok(())
            } else {
                Err(AppBootstrapError::StaleResetReview)
            };
        }
        files::check_private_directory(&directory)?;
        if FileIdentity::read(&directory)? != self.directory {
            return Err(AppBootstrapError::StaleResetReview);
        }
        let marker = MarkerIdentity::read(&directory.join(marker::FILE))?;
        let expected = if self.marker_removed.load(Ordering::Acquire) {
            None
        } else {
            self.marker.as_ref()
        };
        if marker.as_ref() != expected {
            return Err(AppBootstrapError::StaleResetReview);
        }
        Ok(())
    }

    /// Remove every entry but the marker, then the marker, then the directory.
    /// After a failure the same review can resume; it never recreates what it
    /// removed.
    fn remove_files(&self) -> Result<()> {
        self.verify()?;
        if !self.directory_removed.load(Ordering::Acquire) {
            let directory = self.root.join(DIRECTORY);
            self.deletion_started.store(true, Ordering::Release);
            for entry in std::fs::read_dir(&directory)? {
                let entry = entry?;
                if entry.file_name() == marker::FILE {
                    continue;
                }
                if entry.file_type()?.is_dir() {
                    std::fs::remove_dir_all(entry.path())?;
                } else {
                    // Also symlinks: remove the link, never its target.
                    std::fs::remove_file(entry.path())?;
                }
            }
            files::sync_directory(&directory)?;
            if !self.marker_removed.load(Ordering::Acquire) {
                if self.marker.is_some() {
                    std::fs::remove_file(directory.join(marker::FILE))?;
                }
                self.marker_removed.store(true, Ordering::Release);
            }
            files::sync_directory(&directory)?;
            std::fs::remove_dir(&directory)?;
            self.directory_removed.store(true, Ordering::Release);
        }
        files::sync_directory(&self.root)?;
        Ok(())
    }
}

impl Registry {
    /// Name the platform's root for a reset, without opening anything. The
    /// platform calls this when an installation exists but no start was made
    /// in this process, for example because opening it fails.
    pub fn capture_reset_root(&self, root: impl AsRef<Path>) -> Result<()> {
        let root = root.as_ref();
        files::check_private_directory(root)?;
        let root = std::fs::canonicalize(root)?;
        files::check_private_directory(&installation::directory(&root))?;
        let mut state = self.lock();
        if state.claimed {
            return Err(AppBootstrapError::StartInProgress);
        }
        if state.root.as_ref().is_some_and(|known| known != &root) {
            return Err(AppBootstrapError::DifferentInstallation);
        }
        state.root = Some(root);
        Ok(())
    }

    /// Review the installation under the root a start or capture named. This
    /// works after a failed start too, when no runtime is registered.
    pub fn prepare_reset(&self) -> Result<Arc<AppResetReview>> {
        let (root, runtime, generation) = {
            let state = self.lock();
            if state.claimed {
                return Err(AppBootstrapError::StartInProgress);
            }
            let runtime = match &state.slot {
                Slot::Open(installation) => Some(Arc::clone(&installation.runtime)),
                Slot::Empty | Slot::Failed { .. } => None,
            };
            (
                state.root.clone().ok_or(AppBootstrapError::NotStarted)?,
                runtime,
                state.generation,
            )
        };
        files::check_private_directory(&root)?;
        let directory = installation::directory(&root);
        files::check_private_directory(&directory)?;
        Ok(Arc::new(AppResetReview {
            root_identity: FileIdentity::read(&root)?,
            directory: FileIdentity::read(&directory)?,
            marker: MarkerIdentity::read(&directory.join(marker::FILE))?,
            root,
            runtime,
            generation,
            deletion_started: AtomicBool::new(false),
            marker_removed: AtomicBool::new(false),
            directory_removed: AtomicBool::new(false),
            completed: AtomicBool::new(false),
        }))
    }

    /// Close the reviewed runtime and the saved connections, then delete the
    /// installation.
    ///
    /// Files stay while the runtime has not shown that it released them. A
    /// runtime that failed to open holds nothing and does not block the
    /// reset. Dropping this future can leave the runtime closed but never
    /// continues the deletion. After a filesystem error, some entries may be
    /// gone; calling `reset` again with the same review finishes the job.
    pub async fn reset(&self, review: Arc<AppResetReview>) -> Result<()> {
        let (profiles, completed) = {
            let mut state = self.lock();
            if state.claimed {
                return Err(AppBootstrapError::StartInProgress);
            }
            let completed = review.completed.load(Ordering::Acquire);
            let current = if completed {
                state.root.as_ref() == Some(&review.root)
                    && state.generation == review.generation
                    && matches!(state.slot, Slot::Empty)
            } else {
                review.matches(&state)
            };
            if !current {
                return Err(AppBootstrapError::StaleResetReview);
            }
            state.claimed = true;
            let profiles = state.slot.profiles().cloned();
            (profiles, completed)
        };
        let _claim = Claim { registry: self };
        review.verify()?;
        if completed {
            return Ok(());
        }
        if let Some(runtime) = &review.runtime {
            let closed = if releases_files(&runtime.status().local) {
                Ok(())
            } else {
                runtime.shutdown().wait().await
            };
            let local = runtime.status().local;
            if !releases_files(&local) {
                return Err(match closed {
                    Err(error) => error.into(),
                    Ok(()) => AppBootstrapError::CleanupPending { local },
                });
            }
        }
        if let Some(profiles) = profiles {
            profiles.close().await?;
        }
        review.remove_files()?;
        let retired = {
            let mut state = self.lock();
            // The claim has kept every other start and reset out since the
            // review was checked.
            (
                std::mem::replace(&mut state.slot, Slot::Empty),
                state.remote_operations.take(),
                state.pending_import.take(),
            )
        };
        drop(retired);
        review.completed.store(true, Ordering::Release);
        Ok(())
    }
}

/// Review the installation for deletion. The platform has named its root by
/// starting the installation or with `app_capture_reset_root`.
#[uniffi::export]
pub fn app_prepare_reset() -> std::result::Result<Arc<AppResetReview>, AppBootstrapError> {
    PROCESS.prepare_reset()
}

#[uniffi::export]
pub async fn app_reset(review: Arc<AppResetReview>) -> std::result::Result<(), AppBootstrapError> {
    PROCESS.reset(review).await
}

/// For the platform only: name its private root so that a reset can be
/// reviewed without opening the installation.
#[uniffi::export]
pub fn app_capture_reset_root(storage_root: String) -> std::result::Result<(), AppBootstrapError> {
    PROCESS.capture_reset_root(storage_root)
}

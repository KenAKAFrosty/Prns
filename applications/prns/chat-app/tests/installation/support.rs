//! Temporary roots and a thread-parking executor for the installation tests.
use prns_core::identity::IdentityHash;
use prns_host_runtime::connections::{Error, Profile};
use prns_service_runtime_uniffi::{ServiceLocalStatus, ServiceNetworkStatus, ServiceRuntime};
use prns_storage::files;
use std::{
    future::Future,
    path::PathBuf,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll, Wake, Waker},
    time::{Duration, Instant},
};

const WAIT: Duration = Duration::from_secs(15);

struct ThreadWake(std::thread::Thread);
impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
}

/// Poll `future` on this thread until it completes, failing after 15 seconds.
pub fn wait<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
    let deadline = Instant::now() + WAIT;
    loop {
        if let Poll::Ready(value) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
            return value;
        }
        assert!(Instant::now() < deadline, "the installation stalled");
        std::thread::park_timeout(Duration::from_millis(5));
    }
}

/// A private platform root, removed when dropped.
pub struct Root(pub PathBuf);
impl Root {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "prns-app-installation-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        files::create_private_directory(&path).unwrap();
        Self(path)
    }

    pub fn installation(&self) -> PathBuf {
        self.0.join("v2")
    }

    pub fn staging(&self) -> PathBuf {
        self.0.join("v2.partial")
    }

    pub fn marker(&self) -> PathBuf {
        self.0.join("v2/installation")
    }

    pub fn controller(&self) -> PathBuf {
        self.0.join("v2/controller")
    }

    pub fn target(&self) -> PathBuf {
        self.0.join("v2/management-target")
    }

    pub fn controller_hash(&self) -> IdentityHash {
        let marker = std::fs::read(self.marker()).unwrap();
        IdentityHash::new(marker[12..28].try_into().unwrap())
    }

    pub fn target_hash(&self) -> IdentityHash {
        let marker = std::fs::read(self.marker()).unwrap();
        IdentityHash::new(marker[28..44].try_into().unwrap())
    }

    pub fn review(&self, bytes: &[u8]) -> Arc<prns_chat_app::bootstrap::PhoneIdentityImport> {
        let path = self.0.join("selected.key");
        std::fs::write(&path, bytes).unwrap();
        prns_chat_app::bootstrap::app_review_phone_identity_file(path.to_str().unwrap().to_owned())
            .unwrap()
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// No connection profiles, so that no test reaches the network.
pub fn no_profiles() -> Result<Vec<Profile>, Error> {
    Ok(vec![])
}

/// The app's initial profiles, all disabled.
pub fn disabled_profiles() -> Result<Vec<Profile>, Error> {
    let mut profiles = prns_chat_app::policy::initial_connection_profiles()?;
    for profile in &mut profiles {
        profile.enabled = false;
    }
    Ok(profiles)
}

pub fn local(runtime: &ServiceRuntime) -> ServiceLocalStatus {
    runtime.status().local
}

/// The generation of the running host, or 0 when none has started.
pub fn generation(runtime: &ServiceRuntime) -> u64 {
    match runtime.status().network {
        ServiceNetworkStatus::Offline => 0,
        ServiceNetworkStatus::Starting { generation }
        | ServiceNetworkStatus::Ready { generation }
        | ServiceNetworkStatus::Stopping { generation }
        | ServiceNetworkStatus::Failed { generation, .. }
        | ServiceNetworkStatus::Unresolved { generation, .. } => generation,
    }
}

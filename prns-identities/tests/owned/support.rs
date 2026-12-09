//! Helpers shared by the owner tests.
use prns_identities::api::{
    Command, CreateKey, CreateRequestId, IdentityCatalogClient, IdentityClient, PreparedTransition,
};
use prns_identities::owned::{IdentityOnly, Options, Owner};
use prns_identities_core::{
    CommandDigest, IdentityReference, Metadata, OperationResult, OperationState, OperationToken,
    ServiceSet, TransitionTarget,
};
use prns_identities_runtime as rt;
use std::{
    future::Future,
    num::NonZeroUsize,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    task::{Context, Poll, Wake, Waker},
    time::{Duration, Instant},
};

/// How long a test waits for something that should happen.
pub const TIMEOUT: Duration = Duration::from_secs(5);

struct ThreadWake(std::thread::Thread);
impl Wake for ThreadWake {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Block the test thread on `future`, failing after [`TIMEOUT`].
pub fn wait<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    let waker = Waker::from(Arc::new(ThreadWake(std::thread::current())));
    let mut cx = Context::from_waker(&waker);
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Poll::Ready(result) = future.as_mut().poll(&mut cx) {
            return result;
        }
        assert!(Instant::now() < deadline, "completion did not arrive");
        std::thread::park_timeout(Duration::from_millis(10));
    }
}

/// Poll `future` once, so its request is queued, and return the rest of it.
/// Dropping the result then drops only the reply.
pub fn admit<F: Future>(future: F) -> impl Future<Output = F::Output> {
    let mut future = Box::pin(future);
    let first = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    async move {
        match first {
            Poll::Ready(result) => result,
            Poll::Pending => future.await,
        }
    }
}

pub fn pending<F: Future>(future: Pin<&mut F>) -> bool {
    let waker = Waker::noop();
    matches!(future.poll(&mut Context::from_waker(waker)), Poll::Pending)
}

/// Poll `condition` until it holds, failing with `message` after [`TIMEOUT`].
pub fn eventually(message: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + TIMEOUT;
    while !condition() {
        assert!(Instant::now() < deadline, "{message}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Give the worker time to do something it must not do, before checking that
/// it did not. A pass cannot prove the absence; a failure is a real bug.
pub fn settle() {
    std::thread::sleep(Duration::from_millis(50));
}

static SEQUENCE: AtomicUsize = AtomicUsize::new(0);

/// A fresh path under the temporary directory, removed on drop.
pub struct Root(pub PathBuf);
impl Root {
    pub fn new() -> Self {
        Self(std::env::temp_dir().join(format!(
            "identity-owned-{}-{}",
            std::process::id(),
            SEQUENCE.fetch_add(1, Ordering::SeqCst)
        )))
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

pub fn options() -> Options {
    Options {
        queue_capacity: NonZeroUsize::new(8).unwrap(),
        budget: rt::Budget {
            capacity: rt::Resources {
                held_keys: 4,
                destinations: 4,
                request_handlers: 4,
                links: 4,
                queue_slots: 16,
            },
            infrastructure_reserve: rt::Resources::ZERO,
        },
    }
}

pub type Only = Owner<4, 32, 4, 16, IdentityOnly>;

pub fn create(
    client: &IdentityCatalogClient,
    request_number: u8,
    services: ServiceSet<4>,
) -> IdentityClient {
    let scope = wait(client.creation_scope()).unwrap();
    let outcome = wait(client.create_or_recover(
        CreateRequestId {
            scope,
            nonce: [request_number; 32],
        },
        CreateKey::Generate,
        Metadata::new("test", None).unwrap(),
        services.iter().collect(),
    ))
    .unwrap();
    let OperationResult::Created { identity } = outcome.result else {
        panic!("not created: {:?}", outcome.result)
    };
    let record = wait(client.identities())
        .unwrap()
        .into_iter()
        .find(|record| record.id == identity)
        .unwrap();
    client.identity(record.reference()).unwrap()
}

pub fn begin(
    client: &IdentityCatalogClient,
    identity: &IdentityClient,
    target: TransitionTarget,
) -> (OperationToken, PreparedTransition) {
    let prepared = wait(identity.prepare(target)).unwrap();
    let token = wait(client.reserve(prepared.clone(), CommandDigest([3; 32]))).unwrap();
    wait(identity.begin(token, prepared.clone())).unwrap();
    (token, prepared)
}

/// Poll the operation until it completes, failing after [`TIMEOUT`] with the
/// identity's state.
pub fn completed(
    client: &IdentityCatalogClient,
    token: OperationToken,
    prepared: PreparedTransition,
) -> OperationResult {
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let OperationState::Completed(result) =
            wait(client.operation(token, Command::Transition(prepared.clone()))).unwrap()
        {
            return result;
        }
        if Instant::now() >= deadline {
            let snapshot = wait(
                client
                    .identity(IdentityReference {
                        id: prepared.identity.id,
                        public_hash: prepared.identity.public_hash,
                    })
                    .unwrap()
                    .snapshot(),
            )
            .unwrap();
            panic!(
                "operation {:?} stalled: {:?}, {:?}",
                prepared.target, snapshot.identity, snapshot.last_error
            );
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

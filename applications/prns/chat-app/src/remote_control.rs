//! Configures the host's Remote Control service for PRNS Chat.
//!
//! The bootstrap opens the two keys and checks them against the installation
//! marker; this module only hands them to the host. The host keeps the leases,
//! and with them the key directories' locks, until it has finished cleaning up.
use prns_core::remote_control::{RemoteControlCapabilities, RemoteControlSelfAnnouncement};
use prns_host::{IdentityConfig, IdentitySecret};
use prns_host_runtime::{remote_control_service::HostRemoteControlConfig, HostEmbedding};
use prns_service_runtime_uniffi::identity::keys::KeyOwnerLease;

/// The phone controls itself and answers describe requests only. No other
/// controller is granted anything.
pub(crate) fn configure(
    embedding: &mut HostEmbedding,
    controller: KeyOwnerLease,
    target: KeyOwnerLease,
) {
    embedding.remote_control_config = Some(HostRemoteControlConfig {
        controller_identity: existing(&controller),
        target_identity: existing(&target),
        initial_controller_grants: vec![],
        self_announcement: RemoteControlSelfAnnouncement::Unavailable,
        capabilities: RemoteControlCapabilities::describe_only(),
    });
    let mut previous = embedding.on_event.take();
    embedding.on_event = Some(Box::new(move |event| {
        // The host keeps this callback until its cleanup has finished, also
        // after a partial start, so the key directories stay locked as long
        // as the host may use the keys.
        let _keys = (&controller, &target);
        if let Some(callback) = &mut previous {
            callback(event);
        }
    }));
}

fn existing(lease: &KeyOwnerLease) -> IdentityConfig {
    IdentityConfig::Existing(IdentitySecret::new(*lease.material().as_bytes()))
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::configure;
    use prns_core::remote_control::{RemoteControlCapabilities, RemoteControlSelfAnnouncement};
    use prns_host::IdentityConfig;
    use prns_host_runtime::HostEmbedding;
    use prns_service_runtime_uniffi::identity::{keys::KeyOwner, Error};
    use prns_storage::files;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    #[test]
    fn the_embedding_keeps_both_keys_and_the_earlier_callback() {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "prns-app-remote-control-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        files::create_private_directory(&root).unwrap();
        let controller_path = root.join("controller");
        let target_path = root.join("target");
        let controller = KeyOwner::create_new(&controller_path).unwrap();
        let target = KeyOwner::create_new(&target_path).unwrap();
        let hashes = (controller.identity_hash(), target.identity_hash());
        assert_ne!(hashes.0, hashes.1);
        let previous = Arc::new(());
        let retained = Arc::clone(&previous);
        let mut embedding = HostEmbedding {
            on_event: Some(Box::new(move |_| {
                let _retained = &retained;
            })),
            ..HostEmbedding::default()
        };
        configure(&mut embedding, controller.lease(), target.lease());
        drop((controller, target));
        let config = embedding.remote_control_config.as_ref().unwrap();
        assert!(config.initial_controller_grants.is_empty());
        assert_eq!(
            config.capabilities,
            RemoteControlCapabilities::describe_only()
        );
        assert!(matches!(
            config.self_announcement,
            RemoteControlSelfAnnouncement::Unavailable
        ));
        assert!(matches!(
            config.controller_identity,
            IdentityConfig::Existing(_)
        ));
        assert!(matches!(
            config.target_identity,
            IdentityConfig::Existing(_)
        ));
        assert_eq!(Arc::strong_count(&previous), 2);
        assert!(matches!(
            KeyOwner::open_existing(&controller_path, hashes.0),
            Err(Error::Busy)
        ));
        assert!(matches!(
            KeyOwner::open_existing(&target_path, hashes.1),
            Err(Error::Busy)
        ));
        drop(embedding);
        assert_eq!(Arc::strong_count(&previous), 1);
        let controller = KeyOwner::open_existing(&controller_path, hashes.0).unwrap();
        let target = KeyOwner::open_existing(&target_path, hashes.1).unwrap();
        drop((controller, target));
        std::fs::remove_dir_all(root).unwrap();
    }
}

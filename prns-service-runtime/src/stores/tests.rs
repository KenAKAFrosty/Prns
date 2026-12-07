#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
use super::*;
use prns_identities_core::{IdentityHash, LocalIdentityId};

const CACHE: physical::Options = physical::Options {
    cache_bytes: physical::MIN_CACHE_BYTES,
};

fn options() -> StoreOptions {
    StoreOptions {
        per_identity: CACHE,
        total_cache_bytes: MAX_IDENTITIES * CACHE.cache_bytes,
    }
}

fn reference(sequence: u64, hash: u8) -> IdentityReference {
    IdentityReference {
        id: LocalIdentityId {
            incarnation: [7; 16],
            sequence,
        },
        public_hash: IdentityHash::new([hash; 16]),
    }
}

fn private_root() -> (tempfile::TempDir, PathBuf) {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("domains");
    files::create_private_directory(&root).unwrap();
    (parent, root)
}

#[test]
fn a_bound_file_reopens_only_for_its_own_identity() {
    let (_parent, root) = private_root();
    let owner = reference(1, 8);
    let mut stores = Stores::open(&root, options()).unwrap();
    stores
        .prepare::<StoreError>(owner, |_| Ok(()), |_| Ok(()))
        .unwrap();
    drop(stores);

    let mut stores = Stores::open(&root, options()).unwrap();
    assert!(matches!(
        stores.with_existing(reference(1, 9), |_| Ok::<_, StoreError>(())),
        Err(StoreError::WrongBinding)
    ));
    stores
        .with_existing(owner, |_| Ok::<_, StoreError>(()))
        .unwrap();
    assert!(matches!(
        stores.with_existing(
            IdentityReference {
                public_hash: IdentityHash::new([9; 16]),
                ..owner
            },
            |_| Ok::<_, StoreError>(())
        ),
        Err(StoreError::WrongBinding)
    ));
}

#[test]
fn a_moved_file_is_rejected_for_another_identity() {
    let (_parent, root) = private_root();
    let first = reference(1, 8);
    let second = reference(2, 8);
    let mut stores = Stores::open(&root, options()).unwrap();
    stores
        .prepare::<StoreError>(first, |_| Ok(()), |_| Ok(()))
        .unwrap();
    drop(stores);
    std::fs::rename(
        binding::path_under(first, &root).unwrap(),
        binding::path_under(second, &root).unwrap(),
    )
    .unwrap();

    let mut stores = Stores::open(&root, options()).unwrap();
    assert!(matches!(
        stores.with_existing(second, |_| Ok::<_, StoreError>(())),
        Err(StoreError::WrongBinding)
    ));
}

#[test]
fn caches_for_every_identity_must_fit_the_total() {
    let too_small = StoreOptions {
        total_cache_bytes: MAX_IDENTITIES * CACHE.cache_bytes - 1,
        ..options()
    };
    assert!(matches!(
        too_small.validate(),
        Err(StoreError::InvalidOptions)
    ));
}

#[test]
fn a_reference_without_a_local_id_has_no_file() {
    let (_parent, root) = private_root();
    assert!(matches!(
        binding::path_under(reference(0, 8), &root),
        Err(StoreError::InvalidReference)
    ));
}

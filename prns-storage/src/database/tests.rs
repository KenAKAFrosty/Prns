#![allow(clippy::unwrap_used, clippy::panic)]

use super::*;
use redb::TableDefinition;
use std::sync::atomic::{AtomicU64, Ordering};

const A: TableDefinition<u8, u64> = TableDefinition::new("test_domain_a");
const B: TableDefinition<u8, u64> = TableDefinition::new("test_domain_b");
const OPTIONS: Options = Options {
    cache_bytes: MIN_CACHE_BYTES,
};

struct Root(PathBuf);
impl Root {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "prns-storage-database-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        files::create_private_directory(&path).unwrap();
        Self(path)
    }
    fn file(&self) -> PathBuf {
        self.0.join("state.redb")
    }
}
impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn initialize(transaction: &WriteTransaction) -> Result<(), redb::Error> {
    transaction.open_table(A)?.insert(0, 7)?;
    transaction.open_table(B)?.insert(0, 9)?;
    Ok(())
}
fn validate(read: &ReadTransaction) -> Result<(), redb::Error> {
    assert_eq!(read.open_table(A)?.get(0)?.unwrap().value(), 7);
    assert_eq!(read.open_table(B)?.get(0)?.unwrap().value(), 9);
    Ok(())
}

#[test]
fn tables_commit_together_and_reopen_under_one_lock() {
    let root = Root::new();
    let owner = Owner::create_new(&root.file(), OPTIONS, initialize).unwrap();
    // The open owner holds the file lock.
    assert!(Owner::open_existing(&root.file(), OPTIONS, validate).is_err());
    assert!(Owner::create_new(&root.file(), OPTIONS, initialize).is_err());
    // After creation, jobs open their own write transactions.
    let transaction = owner.database().begin_write().unwrap();
    transaction.open_table(A).unwrap().insert(1, 11).unwrap();
    transaction.commit().unwrap();
    drop(owner);
    let owner = Owner::open_existing(&root.file(), OPTIONS, validate).unwrap();
    let read = owner.database().begin_read().unwrap();
    assert_eq!(
        read.open_table(A).unwrap().get(1).unwrap().unwrap().value(),
        11
    );
}

#[test]
fn a_shared_handle_keeps_the_same_database_and_its_lock_until_dropped() {
    let root = Root::new();
    let owner = Owner::create_new(&root.file(), OPTIONS, initialize).unwrap();
    let handle = owner.database_handle();
    assert!(std::ptr::eq(owner.database(), handle.as_ref()));
    drop(owner);
    assert!(Owner::open_existing(&root.file(), OPTIONS, validate).is_err());
    drop(handle);
    Owner::open_existing(&root.file(), OPTIONS, validate).unwrap();
}

#[test]
fn a_failed_initializer_commits_nothing_and_the_file_is_never_recreated() {
    let root = Root::new();
    let result = Owner::create_new(&root.file(), OPTIONS, |transaction| {
        transaction.open_table(A).unwrap().insert(0, 7).unwrap();
        Err("second domain failed")
    });
    assert!(matches!(result, Err(Error::Domain("second domain failed"))));
    assert!(root.file().exists());
    assert!(Owner::create_new(&root.file(), OPTIONS, initialize).is_err());
    assert!(matches!(
        Owner::open_existing(&root.file(), OPTIONS, validate),
        Err(Error::Domain(_))
    ));
    let raw = Database::open(root.file()).unwrap();
    assert_eq!(raw.begin_read().unwrap().list_tables().unwrap().count(), 0);
}

#[test]
fn missing_empty_and_rejected_files_are_left_as_they_were() {
    let root = Root::new();
    match Owner::open_existing(&root.file(), OPTIONS, validate) {
        Err(Error::File(files::Error::Io(error))) => {
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        }
        other => panic!("expected a missing file, got {:?}", other.err()),
    }
    assert!(!root.file().exists());

    drop(files::create_private_file(&root.file()).unwrap());
    assert!(Owner::open_existing(&root.file(), OPTIONS, validate).is_err());
    assert_eq!(std::fs::metadata(root.file()).unwrap().len(), 0);

    let valid = root.0.join("valid.redb");
    drop(Owner::create_new(&valid, OPTIONS, initialize).unwrap());
    assert!(matches!(
        Owner::open_existing(&valid, OPTIONS, |_| Err("wrong tables")),
        Err(Error::Domain("wrong tables"))
    ));
    drop(Owner::open_existing(&valid, OPTIONS, validate).unwrap());

    let invalid = root.0.join("invalid.redb");
    assert!(matches!(
        Owner::create_new(&invalid, Options { cache_bytes: 0 }, initialize),
        Err(Error::InvalidOptions)
    ));
    assert!(!invalid.exists());
}

#[test]
fn files_other_users_could_read_are_refused() {
    use std::os::unix::fs::PermissionsExt;
    let root = Root::new();
    drop(Owner::create_new(&root.file(), OPTIONS, initialize).unwrap());
    std::fs::set_permissions(root.file(), std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        Owner::open_existing(&root.file(), OPTIONS, validate),
        Err(Error::File(files::Error::UnsafePermissions))
    ));

    let shared = root.0.join("shared");
    std::fs::create_dir(&shared).unwrap();
    std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        Owner::create_new(&shared.join("state.redb"), OPTIONS, initialize),
        Err(Error::File(files::Error::UnsafePermissions))
    ));
    assert!(!shared.join("state.redb").exists());
}

#[test]
fn errors_name_their_cause() {
    let error: Error<&str> = Error::InvalidOptions;
    assert_eq!(
        error.to_string(),
        "the redb cache must be between 1 MiB and 1 GiB"
    );
    let error: Error<&str> = Error::Domain("missing table");
    assert_eq!(error.to_string(), "database contents: missing table");
    assert!(std::error::Error::source(&error).is_none());
    let error: Error<&str> = Error::File(files::Error::UnsafePath);
    assert!(std::error::Error::source(&error).is_some());
}

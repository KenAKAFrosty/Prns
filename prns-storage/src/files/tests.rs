#![allow(clippy::unwrap_used)]

use super::{
    check_private_directory, create_private_directory, create_private_file, open_private_file,
    sync_directory, Access, Error,
};
use std::{
    fs,
    io::{ErrorKind, Read, Write},
    os::unix::fs::{symlink, PermissionsExt},
    path::{Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "prns-storage-files-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        create_private_directory(&path).unwrap();
        Self(path)
    }
    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn read(path: &Path) -> String {
    let mut content = String::new();
    open_private_file(path, Access::ReadOnly)
        .unwrap()
        .unwrap()
        .read_to_string(&mut content)
        .unwrap();
    content
}

#[test]
fn created_files_and_directories_are_private_and_reopen() {
    let directory = Directory::new();
    assert_eq!(mode(&directory.0), 0o700);
    let path = directory.join("state");
    assert!(open_private_file(&path, Access::ReadOnly)
        .unwrap()
        .is_none());
    let mut file = create_private_file(&path).unwrap();
    file.write_all(b"saved").unwrap();
    file.sync_all().unwrap();
    sync_directory(&directory.0).unwrap();
    assert_eq!(mode(&path), 0o600);
    assert_eq!(read(&path), "saved");
    let mut writable = open_private_file(&path, Access::ReadWrite)
        .unwrap()
        .unwrap();
    writable.write_all(b"SAVED").unwrap();
    assert_eq!(read(&path), "SAVED");
    check_private_directory(&directory.0).unwrap();
}

#[test]
fn creation_never_replaces_an_existing_path() {
    let directory = Directory::new();
    let path = directory.join("state");
    create_private_file(&path)
        .unwrap()
        .write_all(b"kept")
        .unwrap();
    assert!(matches!(
        create_private_file(&path),
        Err(Error::Io(error)) if error.kind() == ErrorKind::AlreadyExists
    ));
    let dangling = directory.join("dangling");
    symlink(directory.join("absent"), &dangling).unwrap();
    assert!(matches!(
        create_private_file(&dangling),
        Err(Error::Io(error)) if error.kind() == ErrorKind::AlreadyExists
    ));
    assert!(!directory.join("absent").exists());
    assert!(matches!(
        create_private_directory(&directory.0),
        Err(Error::Io(error)) if error.kind() == ErrorKind::AlreadyExists
    ));
    assert_eq!(read(&path), "kept");
}

#[test]
fn symlinks_are_rejected_without_following_them() {
    let directory = Directory::new();
    let path = directory.join("state");
    create_private_file(&path).unwrap();
    let link = directory.join("link");
    symlink(&path, &link).unwrap();
    assert!(matches!(
        open_private_file(&link, Access::ReadOnly),
        Err(Error::UnsafePath)
    ));
    let directory_link = directory.join("directory-link");
    symlink(&directory.0, &directory_link).unwrap();
    assert!(matches!(
        check_private_directory(&directory_link),
        Err(Error::UnsafePath)
    ));
}

#[test]
fn wrong_file_types_are_rejected() {
    let directory = Directory::new();
    let path = directory.join("state");
    create_private_file(&path).unwrap();
    assert!(matches!(
        open_private_file(&directory.0, Access::ReadOnly),
        Err(Error::UnsafePath)
    ));
    assert!(matches!(
        check_private_directory(&path),
        Err(Error::UnsafePath)
    ));
}

#[test]
fn shared_access_and_hard_links_are_rejected_without_repair() {
    let directory = Directory::new();
    let path = directory.join("state");
    create_private_file(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        open_private_file(&path, Access::ReadOnly),
        Err(Error::UnsafePermissions)
    ));
    assert_eq!(mode(&path), 0o644);

    let linked = directory.join("linked");
    create_private_file(&linked).unwrap();
    fs::hard_link(&linked, directory.join("second-name")).unwrap();
    assert!(matches!(
        open_private_file(&linked, Access::ReadOnly),
        Err(Error::UnsafePermissions)
    ));

    fs::set_permissions(&directory.0, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(
        check_private_directory(&directory.0),
        Err(Error::UnsafePermissions)
    ));
    assert_eq!(mode(&directory.0), 0o755);
}

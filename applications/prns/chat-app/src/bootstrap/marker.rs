//! The installation marker: the file that makes a directory an installation
//! and records the public hashes of its two keys.
//!
//! Layout: the 8-byte signature `PRNSAPP\0`, the format version as a
//! little-endian `u32`, the controller's identity hash and the management
//! target's identity hash.
use super::error::{AppBootstrapError, Result};
use prns_core::identity::IdentityHash;
use prns_storage::files;
use std::{
    io::{Read, Write},
    path::Path,
};

pub(super) const FILE: &str = "installation";
const SIGNATURE: &[u8; 8] = b"PRNSAPP\0";
/// The installation format. Version 3 holds the service runtime's identity
/// catalog; version 2 was written by alpha builds whose group data this build
/// cannot read.
pub(super) const VERSION: u32 = 3;
const HASH_BYTES: usize = 16;
const LENGTH: usize = SIGNATURE.len() + 4 + 2 * HASH_BYTES;

/// The two keys an installation is bound to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Marker {
    pub controller: IdentityHash,
    pub management_target: IdentityHash,
}

impl Marker {
    /// Write the marker into `directory` and make it and its directory entry
    /// durable.
    pub(super) fn write(&self, directory: &Path) -> Result<()> {
        let mut bytes = Vec::with_capacity(LENGTH);
        bytes.extend_from_slice(SIGNATURE);
        bytes.extend_from_slice(&VERSION.to_le_bytes());
        bytes.extend_from_slice(self.controller.as_bytes());
        bytes.extend_from_slice(self.management_target.as_bytes());
        let mut file = files::create_private_file(&directory.join(FILE))?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        files::sync_directory(directory)?;
        Ok(())
    }

    pub(super) fn read(directory: &Path) -> Result<Self> {
        let path = directory.join(FILE);
        let mut file = match files::open_private_file(&path, files::Access::ReadOnly) {
            Ok(Some(file)) => file,
            Ok(None) => return Err(AppBootstrapError::MissingMarker),
            Err(files::Error::UnsafePath) => return Err(AppBootstrapError::MarkerNotAFile),
            Err(error) => return Err(error.into()),
        };
        let length = file.metadata()?.len();
        if length != LENGTH as u64 {
            return Err(AppBootstrapError::MarkerWrongLength { length });
        }
        let mut bytes = [0_u8; LENGTH];
        file.read_exact(&mut bytes)?;
        Self::decode(&bytes)
    }

    fn decode(bytes: &[u8; LENGTH]) -> Result<Self> {
        let (signature, rest) = bytes.split_at(SIGNATURE.len());
        if signature != SIGNATURE {
            return Err(AppBootstrapError::MarkerUnrecognized);
        }
        let (version, hashes) = rest.split_at(4);
        let version = u32::from_le_bytes([version[0], version[1], version[2], version[3]]);
        if version != VERSION {
            return Err(AppBootstrapError::UnsupportedInstallation { version });
        }
        let (controller, management_target) = hashes.split_at(HASH_BYTES);
        Ok(Self {
            controller: hash(controller)?,
            management_target: hash(management_target)?,
        })
    }
}

fn hash(bytes: &[u8]) -> Result<IdentityHash> {
    let bytes: [u8; HASH_BYTES] = bytes
        .try_into()
        .map_err(|_| AppBootstrapError::MarkerUnrecognized)?;
    Ok(IdentityHash::new(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encoded(version: u32) -> [u8; LENGTH] {
        let mut bytes = [0_u8; LENGTH];
        bytes[..8].copy_from_slice(SIGNATURE);
        bytes[8..12].copy_from_slice(&version.to_le_bytes());
        bytes[12..28].copy_from_slice(&[1; HASH_BYTES]);
        bytes[28..].copy_from_slice(&[2; HASH_BYTES]);
        bytes
    }

    #[test]
    fn a_marker_decodes_its_two_hashes() -> Result<()> {
        let marker = Marker::decode(&encoded(VERSION))?;
        assert_eq!(marker.controller, IdentityHash::new([1; HASH_BYTES]));
        assert_eq!(marker.management_target, IdentityHash::new([2; HASH_BYTES]));
        Ok(())
    }

    #[test]
    fn an_alpha_marker_reports_its_version() {
        assert!(matches!(
            Marker::decode(&encoded(2)),
            Err(AppBootstrapError::UnsupportedInstallation { version: 2 })
        ));
        let mut foreign = encoded(VERSION);
        foreign[0] = b'X';
        assert!(matches!(
            Marker::decode(&foreign),
            Err(AppBootstrapError::MarkerUnrecognized)
        ));
    }
}

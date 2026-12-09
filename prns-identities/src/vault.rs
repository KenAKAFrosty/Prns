use crate::files::{self, Boundary, Family, Interrupt};
use crate::{
    unwrap, wrap, Error, IdentitySecretKey, IdentityStore, OsEntropy, Result, ENVELOPE_OVERHEAD,
    KEYS_DIRECTORY, RETAINED_DIRECTORY,
};
use prns_core::crypto::sha256;
use prns_core::entropy::RuntimeEntropy;
use prns_core::identity::{PrivateIdentityMaterial, Zeroizing};
use prns_identities_core::{
    Action, AdmissionClass, AdmissionGuard, Command, Coordinator, CreateRequest, EffectTicket,
    IdentityHash, KeyReference, KeySource, OperationResult, OperationState, OperationToken,
    VerifiedKey,
};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

const KEY_MAGIC: &[u8; 8] = b"PNIKEY01";
/// Magic, reference, identity hash, secret and SHA-256.
const KEY_BYTES: usize = 8 + 32 + 16 + 64 + 32;
const KEY_EXTENSION: &str = "key";
const KEY_STAGE_EXTENSION: &str = "pending";
const RETAINED_MAGIC: &[u8; 8] = b"PNIKEEP1";
/// Reference, identity hash, token incarnation, sequence and digest.
const RETAINED_BODY_BYTES: usize = 32 + 16 + 16 + 8 + 32;
const RETAINED_EXTENSION: &str = "keep";
const RETAINED_STAGE_EXTENSION: &str = "next";

/// The private key for a new identity.
#[derive(Clone, Copy)]
pub enum NewKey<'a> {
    /// Draw a new key from the operating system's random source.
    Generate,
    /// Store a copy of this existing key.
    Import(&'a IdentitySecretKey),
}

impl NewKey<'_> {
    /// How the catalog records this key. An imported key is recorded by its
    /// identity hash, never by its bytes.
    pub fn source(self) -> KeySource {
        match self {
            Self::Generate => KeySource::Generate,
            Self::Import(secret) => KeySource::Import {
                expected_hash: hash(secret),
            },
        }
    }

    fn expected_hash(self) -> Option<IdentityHash> {
        match self {
            Self::Generate => None,
            Self::Import(secret) => Some(hash(secret)),
        }
    }

    fn check(self, recorded: KeySource) -> Result<()> {
        match (self, recorded) {
            (Self::Generate, KeySource::Generate) => Ok(()),
            (Self::Import(secret), KeySource::Import { expected_hash }) => {
                if hash(secret) == expected_hash {
                    Ok(())
                } else {
                    Err(Error::KeyMismatch)
                }
            }
            (Self::Generate, KeySource::Import { .. }) | (Self::Import(_), KeySource::Generate) => {
                Err(Error::KeySourceMismatch)
            }
        }
    }
}

/// A published key file and the stage it is written through.
pub(crate) struct KeyPaths {
    published: PathBuf,
    stage: PathBuf,
}

impl KeyPaths {
    pub(crate) fn new(published: PathBuf) -> Self {
        let stage = published.with_extension(KEY_STAGE_EXTENSION);
        Self { published, stage }
    }
}

impl<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>
    IdentityStore<IDENTITIES, OPERATIONS, SERVICES>
{
    fn key_paths(&self, reference: KeyReference) -> KeyPaths {
        KeyPaths::new(
            self.root
                .join(KEYS_DIRECTORY)
                .join(reference_name(reference))
                .with_extension(KEY_EXTENSION),
        )
    }

    /// Publish the key for the creation `ticket` belongs to. A complete stage
    /// left by an interrupted call is reused. For a generated key, a torn
    /// stage is discarded and a new key is generated: nothing has seen it. For
    /// an imported key a torn stage is an error; abandon the creation instead.
    pub fn publish_key(
        &mut self,
        authority: &Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        ticket: EffectTicket,
        key: NewKey<'_>,
    ) -> Result<VerifiedKey> {
        self.validate_effect(authority, ticket)?;
        self.verify_durable()?;
        let token = ticket.operation.ok_or(Error::WrongAction)?;
        let Some(Action::PublishKey {
            ticket: current,
            key_reference,
            source,
        }) = authority.action(token).map_err(Error::Authority)?
        else {
            return Err(Error::WrongAction);
        };
        if current != ticket {
            return Err(Error::WrongAction);
        }
        key.check(source)?;
        let secret = publish(
            &self.key_paths(key_reference),
            key_reference,
            key,
            &self.interrupt,
        )?;
        Ok(VerifiedKey {
            key_reference,
            public_hash: hash(&secret),
        })
    }

    /// Read the key for the activation `ticket` belongs to. A missing key is
    /// an error; this never generates one.
    pub fn activate_key(
        &self,
        authority: &Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        ticket: EffectTicket,
    ) -> Result<IdentitySecretKey> {
        self.validate_effect(authority, ticket)?;
        let action = match ticket.operation {
            Some(token) => authority.action(token),
            None => authority.recovery_action(ticket.identity),
        }
        .map_err(Error::Authority)?;
        let Some(Action::Activate {
            ticket: current,
            identity,
            key_reference,
            ..
        }) = action
        else {
            return Err(Error::WrongAction);
        };
        if current != ticket {
            return Err(Error::WrongAction);
        }
        read_key(
            &self.key_paths(key_reference).published,
            key_reference,
            Some(identity.public_hash),
        )?
        .ok_or(Error::MissingKey)
    }

    /// Read the key for the service-initialization `ticket` belongs to.
    pub fn initialization_key(
        &self,
        authority: &Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        ticket: EffectTicket,
    ) -> Result<IdentitySecretKey> {
        self.validate_effect(authority, ticket)?;
        let token = ticket.operation.ok_or(Error::WrongAction)?;
        let Some(Action::InitializeService {
            ticket: current,
            identity,
            key_reference,
            ..
        }) = authority.action(token).map_err(Error::Authority)?
        else {
            return Err(Error::WrongAction);
        };
        if current != ticket {
            return Err(Error::WrongAction);
        }
        read_key(
            &self.key_paths(key_reference).published,
            key_reference,
            Some(identity.public_hash),
        )?
        .ok_or(Error::MissingKey)
    }

    /// Read an identity's key for local signing, such as a contact card. The
    /// guard must be a current `History` or `OfflineSigning` admission.
    pub fn local_key(
        &self,
        authority: &Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        guard: AdmissionGuard,
    ) -> Result<IdentitySecretKey> {
        self.validate_owner(authority)?;
        authority
            .validate_admission(guard)
            .map_err(Error::Authority)?;
        match guard.class {
            AdmissionClass::History | AdmissionClass::OfflineSigning => {}
            AdmissionClass::Recovery
            | AdmissionClass::LocalMutation
            | AdmissionClass::ServiceMutation
            | AdmissionClass::Network => return Err(Error::WrongAction),
        }
        let record = authority
            .identity(guard.identity.id)
            .map_err(Error::Authority)?;
        read_key(
            &self.key_paths(record.key_reference).published,
            record.key_reference,
            Some(record.public_hash),
        )?
        .ok_or(Error::MissingKey)
    }

    /// Record durably that an imported key duplicating an existing identity
    /// stays on disk, before the coordinator forgets it. No key is deleted.
    /// Repeating the call is safe before and after the coordinator's
    /// acknowledgement.
    pub fn account_retained_key(
        &mut self,
        authority: &Coordinator<'_, IDENTITIES, OPERATIONS, SERVICES>,
        token: OperationToken,
        reference: KeyReference,
    ) -> Result<()> {
        self.validate_owner(authority)?;
        let operation = authority.operation(token).map_err(Error::Authority)?;
        let OperationState::Completed(OperationResult::Existing { .. }) = operation.state else {
            return Err(Error::WrongAction);
        };
        let Command::Create(CreateRequest {
            source: KeySource::Import { expected_hash },
            ..
        }) = operation.command
        else {
            return Err(Error::WrongAction);
        };
        if operation
            .unpublished_key
            .is_some_and(|value| value != reference)
        {
            return Err(Error::KeyMismatch);
        }
        let path = self
            .root
            .join(RETAINED_DIRECTORY)
            .join(reference_name(reference))
            .with_extension(RETAINED_EXTENSION);
        let mut body = Vec::with_capacity(RETAINED_BODY_BYTES);
        body.extend_from_slice(reference.as_bytes());
        body.extend_from_slice(expected_hash.as_bytes());
        body.extend_from_slice(&token.incarnation);
        body.extend_from_slice(&token.sequence.to_be_bytes());
        body.extend_from_slice(&token.digest.0);
        let maximum = RETAINED_BODY_BYTES + ENVELOPE_OVERHEAD;
        if let Some(bytes) = files::read_bounded(&path, maximum)? {
            if unwrap(&bytes, RETAINED_MAGIC, RETAINED_BODY_BYTES)? != body {
                return Err(Error::KeyMismatch);
            }
            files::sync_published(&path)?;
            return Ok(());
        }
        if operation.unpublished_key != Some(reference) {
            return Err(Error::WrongAction);
        }
        self.verify_durable()?;
        read_key(
            &self.key_paths(reference).published,
            reference,
            Some(expected_hash),
        )?
        .ok_or(Error::MissingKey)?;
        let bytes = wrap(RETAINED_MAGIC, &body)?;
        files::replace(
            &path,
            &path.with_extension(RETAINED_STAGE_EXTENSION),
            &bytes,
            Family::RetainedKey,
            &self.interrupt,
        )?;
        let stored = files::read_bounded(&path, maximum)?.ok_or(Error::Corrupt)?;
        if unwrap(&stored, RETAINED_MAGIC, RETAINED_BODY_BYTES)? != body {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    /// Delete the published key and any stage for a creation that never
    /// recorded its key, so that the creation can be abandoned.
    pub(crate) fn discard_unrecorded_key(&self, reference: KeyReference) -> Result<()> {
        self.verify_durable()?;
        let paths = self.key_paths(reference);
        files::remove(&paths.stage)?;
        files::remove(&paths.published)
    }
}

/// Publish a key file while the caller holds the root's lock. A published
/// file is never replaced.
pub(crate) fn publish(
    paths: &KeyPaths,
    reference: KeyReference,
    key: NewKey<'_>,
    interrupt: &Interrupt,
) -> Result<IdentitySecretKey> {
    let expected = key.expected_hash();
    if let Some(published) = read_key(&paths.published, reference, expected)? {
        if let NewKey::Import(secret) = key {
            if secret.as_ref() != published.as_ref() {
                return Err(Error::KeyMismatch);
            }
        }
        files::sync_published(&paths.published)?;
        return Ok(published);
    }
    let staged = match (read_key(&paths.stage, reference, expected), key) {
        (Ok(staged), _) => staged,
        (Err(Error::Corrupt), NewKey::Generate) => {
            files::remove(&paths.stage)?;
            None
        }
        (Err(error), NewKey::Generate | NewKey::Import(_)) => return Err(error),
    };
    match staged {
        Some(secret) => {
            if let NewKey::Import(imported) = key {
                if imported.as_ref() != secret.as_ref() {
                    return Err(Error::KeyMismatch);
                }
            }
            files::sync_published(&paths.stage)?;
        }
        None => {
            let secret = match key {
                NewKey::Import(secret) => secret.clone(),
                NewKey::Generate => {
                    let mut entropy = RuntimeEntropy::try_new(OsEntropy).map_err(Error::Entropy)?;
                    let mut secret = IdentitySecretKey::new([0; 64]);
                    entropy.fill_random(secret.as_mut());
                    secret
                }
            };
            let bytes = encode_key(reference, &secret);
            let mut file = files::new_file(&paths.stage)?;
            file.write_all(bytes.as_ref())?;
            interrupt.check(Family::Key, Boundary::StageWritten)?;
            file.sync_all()?;
            interrupt.check(Family::Key, Boundary::StageSynced)?;
        }
    }
    files::rename_new(&paths.stage, &paths.published)?;
    interrupt.check(Family::Key, Boundary::Renamed)?;
    files::sync_directory(parent(&paths.published)?)?;
    interrupt.check(Family::Key, Boundary::DirectorySynced)?;
    read_key(&paths.published, reference, expected)?.ok_or(Error::MissingKey)
}

pub(crate) fn hash(secret: &IdentitySecretKey) -> IdentityHash {
    PrivateIdentityMaterial::from(secret.clone()).identity_hash()
}

fn encode_key(reference: KeyReference, secret: &IdentitySecretKey) -> Zeroizing<[u8; KEY_BYTES]> {
    let mut bytes = Zeroizing::new([0; KEY_BYTES]);
    bytes[..8].copy_from_slice(KEY_MAGIC);
    bytes[8..40].copy_from_slice(reference.as_bytes());
    bytes[40..56].copy_from_slice(hash(secret).as_bytes());
    bytes[56..120].copy_from_slice(secret.as_ref());
    let checksum = sha256(&bytes[..120]);
    bytes[120..].copy_from_slice(&checksum);
    bytes
}

/// Read a key file through a handle opened without following symlinks.
/// Returns `None` when nothing exists at `path`. A short, long or
/// checksum-failing file is `Corrupt`; a valid file for another reference or
/// identity is `KeyMismatch`.
pub(crate) fn read_key(
    path: &Path,
    reference: KeyReference,
    expected: Option<IdentityHash>,
) -> Result<Option<IdentitySecretKey>> {
    let Some(mut file) = files::open_file(path, prns_storage::files::Access::ReadOnly)? else {
        return Ok(None);
    };
    if file.metadata()?.len() != KEY_BYTES as u64 {
        return Err(Error::Corrupt);
    }
    let mut bytes = Zeroizing::new([0; KEY_BYTES]);
    file.read_exact(bytes.as_mut())?;
    let mut trailing = [0; 1];
    if file.read(&mut trailing)? != 0
        || &bytes[..8] != KEY_MAGIC
        || sha256(&bytes[..120]).as_slice() != &bytes[120..]
    {
        return Err(Error::Corrupt);
    }
    if bytes[8..40] != *reference.as_bytes() {
        return Err(Error::KeyMismatch);
    }
    let mut secret = IdentitySecretKey::new([0; 64]);
    secret.copy_from_slice(&bytes[56..120]);
    let derived = hash(&secret);
    if bytes[40..56] != *derived.as_bytes() || expected.is_some_and(|value| value != derived) {
        return Err(Error::KeyMismatch);
    }
    Ok(Some(secret))
}

fn reference_name(reference: KeyReference) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(64);
    for byte in reference.as_bytes() {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 15) as usize] as char);
    }
    result
}

fn parent(path: &Path) -> Result<&Path> {
    path.parent().ok_or(Error::UnsafePath)
}

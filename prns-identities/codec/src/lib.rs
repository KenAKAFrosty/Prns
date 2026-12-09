//! Explicit, bounded persistence encoding for identity catalogs.
//!
//! This is a local storage format, not a Reticulum packet or contact card. All
//! integers are big-endian; enum/option tags and lengths have explicit encodings.
//! The storage adapter supplies integrity, atomicity and rollback protection.
#![no_std]
#![forbid(unsafe_code)]

use core::fmt;
use prns_identities_core::{
    validate_catalog, validate_create_request, BoundedText, Catalog, CatalogFields, Command,
    CommandDigest, CreateRequest, DependencyReport, DesiredState, Fault, IdentityGuard,
    IdentityHash, IdentityRecord, KeyReference, KeySource, LocalIdentityId, Metadata,
    OperationRecord, OperationResult, OperationState, OperationToken, OverwriteError,
    PendingTransition, PreparedTransition, RetirementBlock, ServiceDependency, ServiceFailure,
    ServiceId, ServiceSet, TransitionPhase, TransitionTarget, LOCAL_LABEL_BYTES,
    PUBLISHED_NAME_BYTES,
};

const MAGIC: [u8; 8] = *b"PRNSIDC1";
const VERSION: u16 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    BufferTooSmall,
    Truncated,
    InvalidEncoding,
    UnsupportedVersion,
    CapacityMismatch,
    TrailingBytes,
    /// The value decoded, or was about to be encoded, but failed validation.
    Invalid(Fault),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BufferTooSmall => formatter.write_str("the output buffer is too small"),
            Self::Truncated => formatter.write_str("the encoding ends early"),
            Self::InvalidEncoding => formatter.write_str("the encoding is malformed"),
            Self::UnsupportedVersion => {
                formatter.write_str("the encoding version is not supported")
            }
            Self::CapacityMismatch => {
                formatter.write_str("the encoded capacities differ from this build's")
            }
            Self::TrailingBytes => formatter.write_str("the encoding has trailing bytes"),
            Self::Invalid(fault) => write!(formatter, "the encoded value is invalid: {fault}"),
        }
    }
}

impl core::error::Error for Error {}

/// Conservative upper bound for allocating/placing an encoding buffer. `None`
/// means the dimensions or size cannot be represented on this target.
pub const fn max_encoded_len<
    const IDENTITIES: usize,
    const OPERATIONS: usize,
    const SERVICES: usize,
>() -> Option<usize> {
    if IDENTITIES > u32::MAX as usize
        || OPERATIONS > u32::MAX as usize
        || SERVICES > u32::MAX as usize
    {
        return None;
    }
    let Some(services) = SERVICES.checked_mul(32) else {
        return None;
    };
    let Some(record) = 512usize.checked_add(services) else {
        return None;
    };
    let Some(slots) = IDENTITIES.checked_add(OPERATIONS) else {
        return None;
    };
    let Some(records) = record.checked_mul(slots) else {
        return None;
    };
    records.checked_add(128)
}

/// Encode a validated catalog into caller memory. Output is usable only on
/// success; an undersized output may contain a partial encoding.
pub fn encode<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
    catalog: &Catalog<IDENTITIES, OPERATIONS, SERVICES>,
    output: &mut [u8],
) -> Result<usize, Error> {
    validate_catalog(catalog).map_err(Error::Invalid)?;
    let mut w = Writer {
        bytes: output,
        at: 0,
    };
    MAGIC.encode(&mut w)?;
    VERSION.encode(&mut w)?;
    for capacity in [IDENTITIES, OPERATIONS, SERVICES] {
        u32::try_from(capacity)
            .map_err(|_| Error::CapacityMismatch)?
            .encode(&mut w)?;
    }
    catalog.format().encode(&mut w)?;
    catalog.incarnation().encode(&mut w)?;
    catalog.revision().encode(&mut w)?;
    catalog.session().encode(&mut w)?;
    catalog.issued_sequence().encode(&mut w)?;
    catalog.completed_floor().encode(&mut w)?;
    for identity in catalog.identity_slots() {
        identity.encode(&mut w)?;
    }
    for operation in catalog.operation_slots() {
        operation.encode(&mut w)?;
    }
    Ok(w.at)
}

/// Decode directly into caller memory, then validate the catalog. On any error
/// `into` is left unloaded and grants nothing. No catalog is built on the
/// stack. Trailing bytes and capacities that differ from this build's are
/// rejected rather than silently dropping records.
pub fn decode<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
    input: &[u8],
    into: &mut Catalog<IDENTITIES, OPERATIONS, SERVICES>,
) -> Result<(), Error> {
    into.overwrite(|fields| decode_fields(input, fields))
        .map_err(|error| match error {
            OverwriteError::Fill(error) => error,
            OverwriteError::Invalid(fault) => Error::Invalid(fault),
        })
}

fn decode_fields<const IDENTITIES: usize, const OPERATIONS: usize, const SERVICES: usize>(
    input: &[u8],
    fields: &mut CatalogFields<'_, IDENTITIES, OPERATIONS, SERVICES>,
) -> Result<(), Error> {
    let mut r = Reader {
        bytes: input,
        at: 0,
    };
    if <[u8; 8]>::decode(&mut r)? != MAGIC {
        return Err(Error::InvalidEncoding);
    }
    if u16::decode(&mut r)? != VERSION {
        return Err(Error::UnsupportedVersion);
    }
    for expected in [IDENTITIES, OPERATIONS, SERVICES] {
        let capacity = u32::decode(&mut r)?;
        if usize::try_from(capacity).ok() != Some(expected) {
            return Err(Error::CapacityMismatch);
        }
    }
    *fields.format = Codec::decode(&mut r)?;
    *fields.incarnation = Codec::decode(&mut r)?;
    *fields.revision = Codec::decode(&mut r)?;
    *fields.session = Codec::decode(&mut r)?;
    *fields.issued_sequence = Codec::decode(&mut r)?;
    *fields.completed_floor = Codec::decode(&mut r)?;
    for identity in fields.identities.iter_mut() {
        *identity = Codec::decode(&mut r)?;
    }
    for operation in fields.operations.iter_mut() {
        *operation = Codec::decode(&mut r)?;
    }
    if r.at != input.len() {
        return Err(Error::TrailingBytes);
    }
    Ok(())
}

/// Bound for a standalone canonical creation intent, including all service slots.
pub const fn max_create_request_encoded_len<const SERVICES: usize>() -> Option<usize> {
    match SERVICES.checked_mul(5) {
        Some(services) => services.checked_add(256),
        None => None,
    }
}

/// Encode the same creation datatype used by the portable catalog. Native
/// envelopes use this instead of maintaining a second intent encoding.
pub fn encode_create_request<const SERVICES: usize>(
    request: &CreateRequest<SERVICES>,
    output: &mut [u8],
) -> Result<usize, Error> {
    validate_create_request(request).map_err(Error::Invalid)?;
    encode_value(request, output)
}

pub fn decode_create_request<const SERVICES: usize>(
    input: &[u8],
) -> Result<CreateRequest<SERVICES>, Error> {
    let request = decode_value(input)?;
    validate_create_request(&request).map_err(Error::Invalid)?;
    Ok(request)
}

/// Standalone result encoding shares the catalog's tags and canonical values.
pub fn encode_operation_result(
    result: &OperationResult,
    output: &mut [u8],
) -> Result<usize, Error> {
    encode_value(result, output)
}

pub fn decode_operation_result(input: &[u8]) -> Result<OperationResult, Error> {
    decode_value(input)
}

fn encode_value<T: Codec>(value: &T, output: &mut [u8]) -> Result<usize, Error> {
    let mut writer = Writer {
        bytes: output,
        at: 0,
    };
    value.encode(&mut writer)?;
    Ok(writer.at)
}

fn decode_value<T: Codec>(input: &[u8]) -> Result<T, Error> {
    let mut reader = Reader {
        bytes: input,
        at: 0,
    };
    let value = T::decode(&mut reader)?;
    if reader.at != input.len() {
        return Err(Error::TrailingBytes);
    }
    Ok(value)
}

struct Writer<'a> {
    bytes: &'a mut [u8],
    at: usize,
}
impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) -> Result<(), Error> {
        let end = self
            .at
            .checked_add(bytes.len())
            .ok_or(Error::BufferTooSmall)?;
        self.bytes
            .get_mut(self.at..end)
            .ok_or(Error::BufferTooSmall)?
            .copy_from_slice(bytes);
        self.at = end;
        Ok(())
    }
}
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}
impl<'a> Reader<'a> {
    fn take(&mut self, length: usize) -> Result<&'a [u8], Error> {
        let end = self.at.checked_add(length).ok_or(Error::Truncated)?;
        let result = self.bytes.get(self.at..end).ok_or(Error::Truncated)?;
        self.at = end;
        Ok(result)
    }
}
trait Codec: Sized {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error>;
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error>;
}
impl<const LENGTH: usize> Codec for [u8; LENGTH] {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        w.put(self)
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        r.take(LENGTH)?.try_into().map_err(|_| Error::Truncated)
    }
}
macro_rules! integer {
    ($($t:ty),*) => {$ (
        impl Codec for $t {
            fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> { w.put(&self.to_be_bytes()) }
            fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
                Ok(Self::from_be_bytes(Codec::decode(r)?))
            }
        }
    )*};
}
integer!(u8, u16, u32, u64);
impl Codec for bool {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        u8::from(*self).encode(w)
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::decode(r)? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::InvalidEncoding),
        }
    }
}
impl<T: Codec> Codec for Option<T> {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        match self {
            None => 0u8.encode(w),
            Some(v) => {
                1u8.encode(w)?;
                v.encode(w)
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::decode(r)? {
            0 => Ok(None),
            1 => Ok(Some(T::decode(r)?)),
            _ => Err(Error::InvalidEncoding),
        }
    }
}
fn encode_entries<T: Codec, const SLOTS: usize>(
    values: &[Option<T>; SLOTS],
    w: &mut Writer<'_>,
) -> Result<(), Error> {
    for value in values {
        value.encode(w)?;
    }
    Ok(())
}
fn decode_entries<T: Codec + Copy, const SLOTS: usize>(
    r: &mut Reader<'_>,
) -> Result<[Option<T>; SLOTS], Error> {
    let mut values = [None; SLOTS];
    for value in &mut values {
        *value = Codec::decode(r)?;
    }
    Ok(values)
}
macro_rules! product {
    ($t:ty, $($field:ident),+ $(,)?) => {
        impl Codec for $t {
            fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> { $( self.$field.encode(w)?; )+ Ok(()) }
            fn decode(r: &mut Reader<'_>) -> Result<Self, Error> { Ok(Self { $( $field: Codec::decode(r)?, )+ }) }
        }
    };
}
macro_rules! generic_product {
    ($t:ident, $($field:ident),+ $(,)?) => {
        impl<const SERVICES: usize> Codec for $t<SERVICES> {
            fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> { $( self.$field.encode(w)?; )+ Ok(()) }
            fn decode(r: &mut Reader<'_>) -> Result<Self, Error> { Ok(Self { $( $field: Codec::decode(r)?, )+ }) }
        }
    };
}
macro_rules! newtype {
    ($t:ident) => {
        impl Codec for $t {
            fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
                self.0.encode(w)
            }
            fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
                Ok(Self(Codec::decode(r)?))
            }
        }
    };
}
macro_rules! tagged {
    ($t:ty, $($tag:literal => $variant:ident),+ $(,)?) => {
        impl Codec for $t {
            fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
                let tag: u8 = match self { $( Self::$variant => $tag, )+ }; tag.encode(w)
            }
            fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
                match u8::decode(r)? { $( $tag => Ok(Self::$variant), )+ _ => Err(Error::InvalidEncoding) }
            }
        }
    };
}
impl Codec for KeyReference {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        self.as_bytes().encode(w)
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(Self::from_bytes(Codec::decode(r)?))
    }
}
impl Codec for IdentityHash {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        self.as_bytes().encode(w)
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(Self::new(Codec::decode(r)?))
    }
}
impl Codec for Metadata {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        BoundedText::<LOCAL_LABEL_BYTES>::new(self.local_label())
            .map_err(Error::Invalid)?
            .encode(w)?;
        self.published_name()
            .map(BoundedText::<PUBLISHED_NAME_BYTES>::new)
            .transpose()
            .map_err(Error::Invalid)?
            .encode(w)
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        let local_label = BoundedText::<LOCAL_LABEL_BYTES>::decode(r)?;
        let published_name = Option::<BoundedText<PUBLISHED_NAME_BYTES>>::decode(r)?;
        Metadata::new(
            local_label.as_str(),
            published_name.as_ref().map(BoundedText::as_str),
        )
        .map_err(Error::Invalid)
    }
}
newtype!(CommandDigest);
newtype!(ServiceId);
product!(LocalIdentityId, incarnation, sequence);
product!(OperationToken, incarnation, sequence, digest);
product!(
    ServiceDependency,
    service,
    revision,
    pending_messages,
    unsettled_control,
    authority_count,
    recovery_pending,
    quiescence_supported
);
product!(IdentityGuard, id, public_hash, lifecycle_revision);
product!(PendingTransition, operation, target, phase);
generic_product!(PreparedTransition, identity, target, review);
generic_product!(CreateRequest, source, metadata, services);
generic_product!(OperationRecord, token, command, state, unpublished_key);
generic_product!(
    IdentityRecord,
    id,
    public_hash,
    key_reference,
    metadata,
    metadata_revision,
    lifecycle_revision,
    desired,
    initial_services,
    services,
    pending,
    recovery_cleanup
);
tagged!(DesiredState, 0 => Enabled, 1 => Paused, 2 => Retired);
impl Codec for TransitionTarget {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        match self {
            Self::Enable => 0u8.encode(w),
            Self::Pause => 1u8.encode(w),
            Self::Retire => 2u8.encode(w),
            Self::AddService(service) => {
                3u8.encode(w)?;
                service.encode(w)
            }
            Self::RemoveService(service) => {
                4u8.encode(w)?;
                service.encode(w)
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::decode(r)? {
            0 => Ok(Self::Enable),
            1 => Ok(Self::Pause),
            2 => Ok(Self::Retire),
            3 => Ok(Self::AddService(Codec::decode(r)?)),
            4 => Ok(Self::RemoveService(Codec::decode(r)?)),
            _ => Err(Error::InvalidEncoding),
        }
    }
}
tagged!(RetirementBlock, 0 => ChangedDependencies, 1 => IncompleteReport, 2 => UnqualifiedService, 3 => RecoveryPending, 4 => AuthorityOwned, 5 => UnsettledControl, 6 => PendingMessages);

impl<const BYTES: usize> Codec for BoundedText<BYTES> {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        let text = self.as_str().as_bytes();
        u16::try_from(text.len())
            .map_err(|_| Error::InvalidEncoding)?
            .encode(w)?;
        w.put(text)
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        let length = usize::from(u16::decode(r)?);
        if length > BYTES {
            return Err(Error::InvalidEncoding);
        }
        let text = core::str::from_utf8(r.take(length)?).map_err(|_| Error::InvalidEncoding)?;
        Self::new(text).map_err(|_| Error::InvalidEncoding)
    }
}
impl<const SERVICES: usize> Codec for ServiceSet<SERVICES> {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        encode_entries(&self.entries, w)
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(Self {
            entries: decode_entries(r)?,
        })
    }
}
impl<const SERVICES: usize> Codec for DependencyReport<SERVICES> {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        encode_entries(&self.entries, w)?;
        self.complete.encode(w)?;
        self.other_key_uses.encode(w)
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        Ok(Self {
            entries: decode_entries(r)?,
            complete: Codec::decode(r)?,
            other_key_uses: Codec::decode(r)?,
        })
    }
}
impl Codec for KeySource {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        match self {
            Self::Generate => 0u8.encode(w),
            Self::Import { expected_hash } => {
                1u8.encode(w)?;
                expected_hash.encode(w)
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::decode(r)? {
            0 => Ok(Self::Generate),
            1 => Ok(Self::Import {
                expected_hash: Codec::decode(r)?,
            }),
            _ => Err(Error::InvalidEncoding),
        }
    }
}
impl<const SERVICES: usize> Codec for Command<SERVICES> {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        match self {
            Self::Create(v) => {
                0u8.encode(w)?;
                v.encode(w)
            }
            Self::Transition(v) => {
                1u8.encode(w)?;
                v.encode(w)
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::decode(r)? {
            0 => Ok(Self::Create(Codec::decode(r)?)),
            1 => Ok(Self::Transition(Codec::decode(r)?)),
            _ => Err(Error::InvalidEncoding),
        }
    }
}
impl Codec for ServiceFailure {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        match self {
            Self::CapacityExceeded => 0u8.encode(w),
            Self::StorageUnavailable => 1u8.encode(w),
            Self::Unavailable(v) => {
                2u8.encode(w)?;
                v.encode(w)
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::decode(r)? {
            0 => Ok(Self::CapacityExceeded),
            1 => Ok(Self::StorageUnavailable),
            2 => Ok(Self::Unavailable(Codec::decode(r)?)),
            _ => Err(Error::InvalidEncoding),
        }
    }
}
impl Codec for OperationResult {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        match self {
            Self::Created { identity } => {
                0u8.encode(w)?;
                identity.encode(w)
            }
            Self::Existing { identity } => {
                1u8.encode(w)?;
                identity.encode(w)
            }
            Self::Enabled { identity } => {
                2u8.encode(w)?;
                identity.encode(w)
            }
            Self::Paused { identity } => {
                3u8.encode(w)?;
                identity.encode(w)
            }
            Self::Retired { identity } => {
                4u8.encode(w)?;
                identity.encode(w)
            }
            Self::RetirementBlocked { identity, reason } => {
                5u8.encode(w)?;
                identity.encode(w)?;
                reason.encode(w)
            }
            Self::ActivationFailed { identity, reason } => {
                6u8.encode(w)?;
                identity.encode(w)?;
                reason.encode(w)
            }
            Self::Cancelled => 7u8.encode(w),
            Self::ServiceAdded { identity, service } => {
                8u8.encode(w)?;
                identity.encode(w)?;
                service.encode(w)
            }
            Self::ServiceRemoved { identity, service } => {
                9u8.encode(w)?;
                identity.encode(w)?;
                service.encode(w)
            }
            Self::ServiceRemovalBlocked {
                identity,
                service,
                reason,
            } => {
                10u8.encode(w)?;
                identity.encode(w)?;
                service.encode(w)?;
                reason.encode(w)
            }
            Self::Abandoned => 11u8.encode(w),
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::decode(r)? {
            0 => Ok(Self::Created {
                identity: Codec::decode(r)?,
            }),
            1 => Ok(Self::Existing {
                identity: Codec::decode(r)?,
            }),
            2 => Ok(Self::Enabled {
                identity: Codec::decode(r)?,
            }),
            3 => Ok(Self::Paused {
                identity: Codec::decode(r)?,
            }),
            4 => Ok(Self::Retired {
                identity: Codec::decode(r)?,
            }),
            5 => Ok(Self::RetirementBlocked {
                identity: Codec::decode(r)?,
                reason: Codec::decode(r)?,
            }),
            6 => Ok(Self::ActivationFailed {
                identity: Codec::decode(r)?,
                reason: Codec::decode(r)?,
            }),
            7 => Ok(Self::Cancelled),
            8 => Ok(Self::ServiceAdded {
                identity: Codec::decode(r)?,
                service: Codec::decode(r)?,
            }),
            9 => Ok(Self::ServiceRemoved {
                identity: Codec::decode(r)?,
                service: Codec::decode(r)?,
            }),
            10 => Ok(Self::ServiceRemovalBlocked {
                identity: Codec::decode(r)?,
                service: Codec::decode(r)?,
                reason: Codec::decode(r)?,
            }),
            11 => Ok(Self::Abandoned),
            _ => Err(Error::InvalidEncoding),
        }
    }
}
impl Codec for OperationState {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        match self {
            Self::Reserved => 0u8.encode(w),
            Self::AwaitingKey => 1u8.encode(w),
            Self::Transitioning => 2u8.encode(w),
            Self::Completed(v) => {
                3u8.encode(w)?;
                v.encode(w)
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::decode(r)? {
            0 => Ok(Self::Reserved),
            1 => Ok(Self::AwaitingKey),
            2 => Ok(Self::Transitioning),
            3 => Ok(Self::Completed(Codec::decode(r)?)),
            _ => Err(Error::InvalidEncoding),
        }
    }
}
impl Codec for TransitionPhase {
    fn encode(&self, w: &mut Writer<'_>) -> Result<(), Error> {
        match self {
            Self::Activating => 0u8.encode(w),
            Self::InitializingService => 3u8.encode(w),
            Self::Quiescing => 1u8.encode(w),
            Self::ActivationCleanup(v) => {
                2u8.encode(w)?;
                v.encode(w)
            }
        }
    }
    fn decode(r: &mut Reader<'_>) -> Result<Self, Error> {
        match u8::decode(r)? {
            0 => Ok(Self::Activating),
            1 => Ok(Self::Quiescing),
            2 => Ok(Self::ActivationCleanup(Codec::decode(r)?)),
            3 => Ok(Self::InitializingService),
            _ => Err(Error::InvalidEncoding),
        }
    }
}

#[cfg(test)]
mod tests;

//! Signing `prns-contact-card` cards with an identity held by this crate.
//!
//! A card says that the identity uses one service under a display name the
//! signer chose. Issuing one does not register the service or make the
//! identity reachable.
use prns_contact_card::{CardError, EncodeError};
use prns_core::identity::PrivateIdentityMaterial;
use prns_identities_core::{ApiError, StorageFailure};

/// A Reticulum service name hash, as `prns_contact_card::service_name_hash`
/// returns it.
pub type ServiceNameHash = [u8; prns_contact_card::SERVICE_NAME_HASH_BYTES];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueError {
    /// The display name or another field is not valid in a card.
    InvalidCard(CardError),
    /// The card's bytes could not be allocated.
    Bounds,
}

impl std::fmt::Display for IssueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidCard(error) => write!(f, "the contact card is not valid: {error}"),
            Self::Bounds => f.write_str("the contact card could not be allocated"),
        }
    }
}
impl std::error::Error for IssueError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::InvalidCard(error) => Some(error),
            Self::Bounds => None,
        }
    }
}

impl From<IssueError> for ApiError {
    fn from(error: IssueError) -> Self {
        match error {
            IssueError::InvalidCard(_) => Self::InvalidInput,
            IssueError::Bounds => Self::Storage {
                reason: StorageFailure::Bounds,
            },
        }
    }
}

/// Check a display name against the card format's rules.
pub fn validate_name(display_name: &str) -> Result<(), IssueError> {
    prns_contact_card::validate_display_name(display_name).map_err(IssueError::InvalidCard)
}

/// Sign a card with `material`. The returned bytes hold only public fields.
pub(crate) fn issue(
    material: &PrivateIdentityMaterial,
    service_name_hash: ServiceNameHash,
    display_name: &str,
) -> Result<Vec<u8>, IssueError> {
    let mut wire = [0; prns_contact_card::MAX_CARD_BYTES];
    let length =
        prns_contact_card::encode_identity(material, &service_name_hash, display_name, &mut wire)
            .map_err(|error| match error {
            EncodeError::InvalidCard(error) => IssueError::InvalidCard(error),
            EncodeError::OutputTooSmall { .. } => IssueError::Bounds,
            EncodeError::Signer(never) => match never {},
        })?;
    let mut result = Vec::new();
    result
        .try_reserve_exact(length)
        .map_err(|_| IssueError::Bounds)?;
    result.extend_from_slice(&wire[..length]);
    Ok(result)
}

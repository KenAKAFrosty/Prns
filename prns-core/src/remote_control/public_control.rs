//! Public radio construction and request-policy conveniences.
//!
//! These functions delegate the owning models and validators. They neither
//! configure hardware nor infer that a remote interface supports a band.
use super::{RemoteControlLoRaProfile, RemoteControlRequestKind};
use crate::interfaces::lora::{
    Frequency, Modulation, PreambleSymbols, RadioProfile, RadioProfileError, SubGRegion, TxPower,
};

/// Construct a checked Sub-GHz profile using the canonical regional validation.
pub fn remote_control_radio_profile(
    region: SubGRegion,
    frequency: Frequency,
    modulation: Modulation,
    tx_power: TxPower,
    preamble: PreambleSymbols,
) -> Result<RadioProfile, RadioProfileError> {
    RadioProfile::new(region, frequency, modulation, tx_power, preamble)
}

/// Convert a checked profile into the existing bounded wire representation.
#[must_use]
pub fn remote_control_lora_profile_from_radio(
    profile: RadioProfile,
) -> Option<RemoteControlLoRaProfile> {
    RemoteControlLoRaProfile::from_profile(profile)
}

/// Decode the canonical profile model; callers need not parse its compact grammar.
#[must_use]
pub fn remote_control_lora_profile_radio(
    profile: RemoteControlLoRaProfile,
) -> Option<RadioProfile> {
    profile.profile()
}

/// Whether this request is reserved to administrators by the owning protocol.
#[must_use]
pub fn remote_control_request_requires_administrator(kind: RemoteControlRequestKind) -> bool {
    kind.requires_administrator()
}

#[cfg(test)]
mod tests {
    #![allow(clippy::panic)]
    use super::*;
    use crate::interfaces::lora::{CodingRate, LoraBandwidth, RegulatoryRegion, SpreadingFactor};

    #[test]
    fn checked_region_profile_roundtrips_without_exposing_the_wire_grammar() {
        let modulation = Modulation::Lora {
            spreading_factor: SpreadingFactor::Sf7,
            bandwidth: LoraBandwidth::Bw125kHz,
            coding_rate: CodingRate::Cr45,
        };
        let region = SubGRegion::Regulated(RegulatoryRegion::Us915);
        let profile = remote_control_radio_profile(
            region,
            Frequency::new(915_000_000),
            modulation,
            TxPower::new(10),
            PreambleSymbols::new(8),
        );
        let Ok(profile) = profile else {
            panic!("valid regional profile rejected")
        };
        assert_eq!(
            remote_control_lora_profile_from_radio(profile)
                .and_then(remote_control_lora_profile_radio),
            Some(profile)
        );
        assert!(
            matches!(remote_control_radio_profile(region, Frequency::new(868_000_000),
            modulation, TxPower::new(10), PreambleSymbols::new(8)),
            Err(RadioProfileError::NominalChannelOutsideRegion { region: actual, .. }) if actual == region)
        );
        assert_eq!(
            remote_control_radio_profile(
                region,
                Frequency::new(915_000_000),
                modulation,
                TxPower::new(10),
                PreambleSymbols::new(0)
            ),
            Err(RadioProfileError::EmptyPreamble)
        );
    }
}

use prns_core::interfaces::bluetooth_auto::{
    AdvertisingMode, BleBackend, BleEvent, DialOutcome, Origin, RadioMode, ScanningMode,
    SessionLiveness,
};
use prns_core::interfaces::bluetooth_auto::{BleAddress, LinkCapabilities, Psm};

use super::bridge::{AndroidBleBridge, Event, PEER_CAPACITY};
use super::link::{AndroidBleControl, AndroidBleLink, LinkLease};
use super::AndroidBleError;

pub struct AndroidBleBackend {
    bridge: AndroidBleBridge,
}

impl AndroidBleBackend {
    pub const MAX_PEERS: usize = PEER_CAPACITY;

    #[must_use]
    pub fn new(bridge: AndroidBleBridge) -> Self {
        Self { bridge }
    }
}

impl BleBackend<{ AndroidBleBackend::MAX_PEERS }> for AndroidBleBackend {
    type Error = AndroidBleError;
    type Link = AndroidBleLink;

    async fn set_session_liveness(
        &mut self,
        liveness: SessionLiveness,
    ) -> Result<(), AndroidBleError> {
        self.bridge
            .set_session_liveness(liveness == SessionLiveness::Negotiated);
        Ok(())
    }

    async fn set_radio_mode(&mut self, mode: RadioMode) -> Result<(), AndroidBleError> {
        self.bridge.set_radio_mode(mode);
        Ok(())
    }

    async fn local_capabilities(
        &mut self,
        mut configured: LinkCapabilities,
    ) -> Result<LinkCapabilities, AndroidBleError> {
        let psm = self.bridge.await_psm().await;
        configured.l2cap = Psm::new(psm);
        Ok(configured)
    }

    async fn set_advertising(&mut self, mode: AdvertisingMode) -> Result<(), AndroidBleError> {
        self.bridge.set_advertising(mode);
        Ok(())
    }

    async fn set_scanning(&mut self, mode: ScanningMode) -> Result<(), AndroidBleError> {
        self.bridge.set_scanning(mode);
        Ok(())
    }

    async fn next_event(&mut self) -> BleEvent<AndroidBleLink> {
        loop {
            let event = self
                .bridge
                .shared
                .events
                .lock()
                .ok()
                .and_then(|mut events| events.pop_front());
            match event {
                Some(Event::Sighting { address, rssi }) => {
                    return BleEvent::Sighting { address, rssi };
                }
                Some(Event::DialFailed { address }) => {
                    return BleEvent::DialFailed { address };
                }
                Some(Event::Link(pending)) => {
                    let dialed = pending.dialed;
                    let peer_rssi = pending.rssi;
                    let link = AndroidBleLink {
                        control: AndroidBleControl {
                            lease: LinkLease::new(
                                self.bridge.clone(),
                                pending.conn_id,
                                pending.data_out.clone(),
                            ),
                            inbound: pending.control_in,
                            outbound: pending.control_out,
                            work: pending.work.clone(),
                            liveness_mode: pending.liveness_mode,
                        },
                        conn_id: pending.conn_id,
                        address: pending.address,
                        peer_protocol: pending.peer_protocol,
                        peer_identity: pending.peer_identity,
                        l2cap_in: Some(pending.l2cap_in),
                        data_in: Some(pending.data_in),
                        l2cap_out: pending.l2cap_out,
                        data_out: pending.data_out,
                        l2cap_up: pending.l2cap_up,
                        l2cap_opens: pending.l2cap_opens,
                        work: pending.work,
                    };
                    if dialed {
                        return BleEvent::LinkReady {
                            link,
                            origin: Origin::Dialed,
                            peer_rssi,
                        };
                    }
                    return BleEvent::Inbound(link);
                }
                None => self.bridge.shared.events_ready.notified().await,
            }
        }
    }

    async fn dial(&mut self, address: BleAddress) -> DialOutcome {
        if self.bridge.push_dial(*address.octets()) {
            DialOutcome::Started
        } else {
            DialOutcome::Busy
        }
    }

    // Physical cleanup belongs to LinkLease, not an address-level policy notice:
    // an incumbent and a rejected challenger can share the same Bluetooth address.
}

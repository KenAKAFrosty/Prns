//! A [`DirectNetwork`] whose results tests script and whose calls tests read back.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Mutex;
use std::vec::Vec;

use personal_rns::routing::links::LinkId;
use personal_rns::wire::DestinationHash;
use tokio::sync::Notify;

use crate::direct::network::{
    DirectDeliveryReceipt, DirectNetwork, DirectNetworkFuture, NetworkAnnounceFailure,
    RouteKnowledge,
};
use crate::direct::LocalLxmfIdentity;
use crate::record::DirectSendFailure;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Call {
    Establish(DestinationHash),
    Send(LinkId, Vec<u8>),
    Close(LinkId),
}

#[derive(Default)]
pub(crate) struct FakeNetwork {
    keys: Mutex<BTreeMap<[u8; 16], [u8; 64]>>,
    send_results: Mutex<VecDeque<Result<DirectDeliveryReceipt, DirectSendFailure>>>,
    calls: Mutex<Vec<Call>>,
    next_link: AtomicU8,
    pub(crate) hold_sends: AtomicBool,
    pub(crate) released: Notify,
    pub(crate) panic_on_send: AtomicBool,
}

pub(crate) const RECEIPT: DirectDeliveryReceipt = DirectDeliveryReceipt { rtt_millis: 1 };

impl FakeNetwork {
    pub(crate) fn learn_key(&self, identity: &LocalLxmfIdentity) {
        self.keys
            .lock()
            .unwrap()
            .insert(*identity.destination().as_bytes(), identity.public_key());
    }

    pub(crate) fn learn_foreign_key(&self, destination: DestinationHash, key: [u8; 64]) {
        self.keys
            .lock()
            .unwrap()
            .insert(*destination.as_bytes(), key);
    }

    pub(crate) fn script_sends(
        &self,
        results: impl IntoIterator<Item = Result<DirectDeliveryReceipt, DirectSendFailure>>,
    ) {
        self.send_results.lock().unwrap().extend(results);
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    pub(crate) fn link(index: u8) -> LinkId {
        LinkId::new([index; 16])
    }

    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }
}

impl DirectNetwork for FakeNetwork {
    fn route(&self, _destination: DestinationHash) -> DirectNetworkFuture<'_, RouteKnowledge> {
        Box::pin(async { RouteKnowledge::Known })
    }

    fn request_path(
        &self,
        _destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<(), DirectSendFailure>> {
        Box::pin(async { Ok(()) })
    }

    fn establish_link(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<LinkId, DirectSendFailure>> {
        Box::pin(async move {
            self.record(Call::Establish(destination));
            let index = self.next_link.fetch_add(1, Ordering::SeqCst) + 1;
            Ok(Self::link(index))
        })
    }

    fn send_link_packet(
        &self,
        link: LinkId,
        packet: Vec<u8>,
    ) -> DirectNetworkFuture<'_, Result<DirectDeliveryReceipt, DirectSendFailure>> {
        Box::pin(async move {
            self.record(Call::Send(link, packet));
            assert!(
                !self.panic_on_send.load(Ordering::SeqCst),
                "scripted send panic"
            );
            while self.hold_sends.load(Ordering::SeqCst) {
                self.released.notified().await;
            }
            self.send_results
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(RECEIPT))
        })
    }

    fn close_link(&self, link: LinkId) -> DirectNetworkFuture<'_, ()> {
        Box::pin(async move { self.record(Call::Close(link)) })
    }

    fn destination_public_key(
        &self,
        destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Option<[u8; 64]>> {
        Box::pin(async move {
            self.keys
                .lock()
                .unwrap()
                .get(destination.as_bytes())
                .copied()
        })
    }

    fn mark_destination_used(&self, _destination: DestinationHash) -> DirectNetworkFuture<'_, ()> {
        Box::pin(async {})
    }

    fn announce(
        &self,
        _destination: DestinationHash,
    ) -> DirectNetworkFuture<'_, Result<(), NetworkAnnounceFailure>> {
        Box::pin(async { Ok(()) })
    }
}

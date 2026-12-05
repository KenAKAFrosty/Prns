use personal_rns::interfaces::InterfaceId;
use personal_rns::wire::DestinationHash;
use prns_lxmf_wire::{LxmfMessageId, MAX_LINK_PACKET_WIRE_BYTES};

use super::{DeleteMessageOutcome, History, InboundAdmission, MessageContent, OutboundAdmission};
use crate::direct::limits::{largest_record_bytes, HistoryLimits};
use crate::direct::tests::LIMITS;
use crate::health::InboundRejection;
use crate::record::{
    InboundCarrier, InboundReceipt, LocalRecordId, LxmfDelivery, LxmfDirection, LxmfTimestamp,
    LxmfVerification,
};

fn content(id: u8) -> MessageContent {
    MessageContent {
        message_id: LxmfMessageId::new([id; 32]),
        source: DestinationHash::new([1; 16]),
        destination: DestinationHash::new([2; 16]),
        timestamp: LxmfTimestamp::UnixMillis(u64::from(id)),
        title: Vec::new(),
        content: vec![id],
        exact_wire: vec![id; 120],
    }
}

fn largest(id: u8) -> MessageContent {
    MessageContent {
        title: vec![id; MAX_LINK_PACKET_WIRE_BYTES],
        content: vec![id; MAX_LINK_PACKET_WIRE_BYTES],
        exact_wire: vec![id; MAX_LINK_PACKET_WIRE_BYTES],
        ..content(id)
    }
}

fn receipt(verification: LxmfVerification) -> InboundReceipt {
    InboundReceipt {
        verification,
        carrier: InboundCarrier::Link,
        source_interface: InterfaceId::new([0; 8]),
    }
}

fn ids(history: &History) -> Vec<u64> {
    history
        .messages()
        .iter()
        .map(|message| message.local_record_id.get())
        .collect()
}

#[test]
fn sending_records_cannot_be_deleted_or_pruned() {
    let mut history = History::new(LIMITS.history);
    let OutboundAdmission::Admitted(sending) = history.admit_outbound(content(1)) else {
        panic!("first outbound record fits");
    };
    let OutboundAdmission::Admitted(delivered) = history.admit_outbound(content(2)) else {
        panic!("second outbound record fits");
    };
    history.settle(delivered, LxmfDelivery::Delivered);
    assert_eq!(history.delete(sending), DeleteMessageOutcome::Sending);
    assert_eq!(history.prune(LxmfDirection::Outbound, 0), 1);
    assert_eq!(ids(&history), [sending.get()]);
    assert_eq!(
        history.delete(LocalRecordId::new(9)),
        DeleteMessageOutcome::NotFound
    );
}

#[test]
fn prune_keeps_the_newest_records_of_one_direction() {
    let mut history = History::new(LIMITS.history);
    for id in 1..=3 {
        assert!(matches!(
            history.admit_inbound(content(id), receipt(LxmfVerification::Verified)),
            InboundAdmission::Admitted
        ));
    }
    let OutboundAdmission::Admitted(outbound) = history.admit_outbound(content(9)) else {
        panic!("outbound record fits");
    };
    history.settle(outbound, LxmfDelivery::Delivered);
    assert_eq!(history.prune(LxmfDirection::Inbound, 1), 2);
    assert_eq!(ids(&history), [3, 4]);
}

#[test]
fn byte_budget_refuses_records_that_do_not_fit() {
    let mut history = History::new(HistoryLimits {
        max_retained_bytes: largest_record_bytes(),
        ..LIMITS.history
    });
    assert!(matches!(
        history.admit_inbound(largest(1), receipt(LxmfVerification::Verified)),
        InboundAdmission::Admitted
    ));
    assert!(matches!(
        history.admit_inbound(content(2), receipt(LxmfVerification::Verified)),
        InboundAdmission::Rejected(InboundRejection::RetainedBytesFull)
    ));
    assert!(matches!(
        history.admit_outbound(content(3)),
        OutboundAdmission::HistoryFull
    ));
    assert_eq!(
        history.delete(LocalRecordId::new(1)),
        DeleteMessageOutcome::Deleted
    );
    assert!(matches!(
        history.admit_outbound(largest(3)),
        OutboundAdmission::Admitted(_)
    ));
}

#[test]
fn inbound_quota_counts_unverified_records_once() {
    let mut history = History::new(HistoryLimits {
        max_inbound_messages: 2,
        max_unverified_inbound_messages: 1,
        ..LIMITS.history
    });
    let admissions = [
        history.admit_inbound(content(1), receipt(LxmfVerification::SourceUnknown)),
        history.admit_inbound(content(2), receipt(LxmfVerification::SourceUnknown)),
        history.admit_inbound(content(3), receipt(LxmfVerification::Verified)),
        history.admit_inbound(content(4), receipt(LxmfVerification::Verified)),
    ]
    .map(|admission| match admission {
        InboundAdmission::Admitted => None,
        InboundAdmission::Duplicate | InboundAdmission::VerifiedReplacement => {
            panic!("distinct IDs are never duplicates")
        }
        InboundAdmission::Rejected(reason) => Some(reason),
    });
    assert_eq!(
        admissions,
        [
            None,
            Some(InboundRejection::UnverifiedHistoryFull),
            None,
            Some(InboundRejection::InboundHistoryFull),
        ]
    );
}

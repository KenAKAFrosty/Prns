#[cfg(feature = "runtime-metrics")]
use crate::engine::AnnounceOrigin;
use prns_core::lemire_index::IndexRow;

use crate::engine::{EngineReaction, FanTarget, InstantMillis, Journaled, NoOwedWork};
use crate::interfaces::InterfaceIfac;
use crate::interfaces::{ConnectionView, InterfaceDescriptor, InterfaceId, InterfaceKind};
use crate::manifold::announce_pacer::{
    AnnouncePacer, BoundedHeapPacerQueue, PacerDelivery, PacerRetryPolicy,
};
#[cfg(feature = "runtime-metrics")]
use crate::manifold::announce_pacer::{PacerEntry, PacerEvent, PacerOffer};
use crate::manifold::interface_seam::MAX_WIRE_FRAME_LEN;
use crate::manifold::reaction_routing::{
    route_reaction as route_engine_reaction, AnnounceDirective, DirectiveEgress,
};
#[cfg(feature = "runtime-metrics")]
use crate::runtime::{
    AnnounceBackpressureEvent, AnnounceEgressOutcome, EgressLaneMetricsSnapshot,
    EgressMetricsSnapshot,
};
use crate::wire::{WireContext, WirePacketHeader, HEADER_MAX_LEN};

use super::indexed_rows::IndexedRows;
use super::{HeapFrameSlot, TokioGrantProducer};
use pending::PendingEgressQueue;

mod handshake;
mod pending;
#[cfg(feature = "link-diagnostics")]
pub use handshake::{
    EgressHandshakeEvent, EgressHandshakeObserver, EgressHandshakeSnapshot,
    EGRESS_HANDSHAKE_EVENT_LIMIT,
};
pub use handshake::{EgressHandshakePacket, EgressHandshakePhase};
use handshake::{HandshakeDiagnostics, HandshakePacket, PendingHandshake};

struct IndexedIfac {
    id: InterfaceId,
    value: InterfaceIfac,
}

impl IndexRow for IndexedIfac {
    type Key = InterfaceId;

    fn index_key(&self) -> &Self::Key {
        &self.id
    }
}

#[derive(Default)]
pub(super) struct InterfaceIfacs {
    rows: IndexedRows<IndexedIfac>,
}

impl InterfaceIfacs {
    pub(super) fn push(&mut self, value: InterfaceIfac) -> bool {
        self.rows.push(IndexedIfac {
            id: value.id,
            value,
        })
    }

    pub(super) fn remove(&mut self, id: InterfaceId) {
        self.rows.remove(&id);
    }

    fn get(&self, id: InterfaceId) -> Option<&InterfaceIfac> {
        self.rows.get(&id).map(|row| &row.value)
    }
}

impl From<std::vec::Vec<InterfaceIfac>> for InterfaceIfacs {
    fn from(ifacs: std::vec::Vec<InterfaceIfac>) -> Self {
        let mut indexed = Self::default();
        for ifac in ifacs {
            let inserted = indexed.push(ifac);
            debug_assert!(inserted, "IFAC rows require unique live interface ids");
        }
        indexed
    }
}

pub struct Egress {
    lanes: IndexedRows<EgressLane>,
    pending_frames: usize,
    pending_cursor: usize,
    handshake: HandshakeDiagnostics,

    #[cfg(feature = "runtime-metrics")]
    metrics: EgressMetricsSnapshot,
}

const TOKIO_ANNOUNCE_PACER_DEPTH: usize = 256;
const TOKIO_ANNOUNCE_RETRY_POLICY: PacerRetryPolicy = PacerRetryPolicy::new(50, 1_000);
const TOKIO_EGRESS_PENDING_DEPTH: usize = 256;

struct EgressLane {
    id: InterfaceId,
    producer: TokioGrantProducer,
    connection: Option<ConnectionView>,
    pending: PendingEgressQueue,
    was_available: bool,

    logical_interface: InterfaceId,
}

impl EgressLane {
    fn is_available(&self) -> bool {
        self.connection
            .as_ref()
            .is_none_or(|connection| connection.connection().is_online())
    }
}

impl IndexRow for EgressLane {
    type Key = InterfaceId;

    fn index_key(&self) -> &Self::Key {
        &self.id
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EgressEnqueueOutcome {
    Enqueued,
    Deferred,
    Unavailable,
    DroppedFull,
    LaneMissing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EgressTryEnqueueOutcome {
    Enqueued,
    Unavailable,
    LaneFull(usize),
    LaneMissing,
}

pub(super) enum ForwardedSlotOutcome {
    Moved { vacated: HeapFrameSlot },
    CopyRequired { source: HeapFrameSlot },
}

#[derive(Clone, Copy)]
enum EgressQueue {
    Expedited,
    Bulk,
}

fn egress_queue(frame: &[u8]) -> EgressQueue {
    match WirePacketHeader::parse(frame) {
        Ok((header, _)) if header.context == WireContext::Resource => EgressQueue::Bulk,
        Ok(_) | Err(_) => EgressQueue::Expedited,
    }
}

impl Egress {
    pub(super) fn drain_fences(&mut self) -> Vec<crate::manifold::grant_lane::FrameDrainFence> {
        (0..self.lanes.len())
            .map(|index| self.lanes.row_mut(index).producer.drain_fence())
            .collect()
    }

    #[must_use]
    pub fn new(lanes: std::vec::Vec<(InterfaceId, TokioGrantProducer)>) -> Self {
        let lanes = lanes
            .into_iter()
            .map(|(id, producer)| EgressLane {
                id,
                producer,
                connection: None,
                pending: PendingEgressQueue::new(),
                was_available: true,
                logical_interface: id,
            })
            .collect::<std::vec::Vec<_>>();

        #[cfg(feature = "runtime-metrics")]
        let metrics = {
            let mut metrics = EgressMetricsSnapshot::default();
            for lane in &lanes {
                metrics.announces.register_interface(lane.logical_interface);
            }
            metrics
        };

        Self {
            lanes: lanes.into(),
            pending_frames: 0,
            pending_cursor: 0,
            handshake: HandshakeDiagnostics::new(),
            #[cfg(feature = "runtime-metrics")]
            metrics,
        }
    }

    /// Install a bounded observer without resetting any event counters. Defaults to disabled.
    #[cfg(feature = "link-diagnostics")]
    pub fn set_handshake_observer(&mut self, observer: Option<EgressHandshakeObserver>) {
        self.handshake.set_observer(observer);
    }

    #[cfg(feature = "link-diagnostics")]
    pub fn handshake_snapshot(&self) -> EgressHandshakeSnapshot {
        self.handshake.snapshot()
    }

    pub(super) fn enqueue(&mut self, target: InterfaceId, bytes: &[u8]) -> EgressEnqueueOutcome {
        self.enqueue_as(target, bytes, egress_queue(bytes))
    }

    fn enqueue_as(
        &mut self,
        target: InterfaceId,
        bytes: &[u8],
        queue: EgressQueue,
    ) -> EgressEnqueueOutcome {
        let handshake = self.handshake.classify(bytes);
        self.enqueue_as_observed(target, bytes, queue, handshake)
    }

    fn enqueue_as_observed(
        &mut self,
        target: InterfaceId,
        bytes: &[u8],
        queue: EgressQueue,
        handshake: Option<HandshakePacket>,
    ) -> EgressEnqueueOutcome {
        let outcome = match self.try_enqueue_as(target, bytes, queue) {
            EgressTryEnqueueOutcome::Enqueued => EgressEnqueueOutcome::Enqueued,
            EgressTryEnqueueOutcome::Unavailable => EgressEnqueueOutcome::Unavailable,
            EgressTryEnqueueOutcome::LaneFull(index) => self.defer(index, bytes, queue, handshake),
            EgressTryEnqueueOutcome::LaneMissing => EgressEnqueueOutcome::LaneMissing,
        };
        self.record_generic_enqueue_outcome(outcome);
        self.handshake.observe(
            handshake,
            target,
            match outcome {
                EgressEnqueueOutcome::Enqueued => EgressHandshakePhase::Enqueued,
                EgressEnqueueOutcome::Deferred => EgressHandshakePhase::Deferred,
                EgressEnqueueOutcome::Unavailable => EgressHandshakePhase::Unavailable,
                EgressEnqueueOutcome::DroppedFull => EgressHandshakePhase::DroppedFull,
                EgressEnqueueOutcome::LaneMissing => EgressHandshakePhase::LaneMissing,
            },
            None,
        );
        outcome
    }

    fn try_enqueue(&mut self, target: InterfaceId, bytes: &[u8]) -> EgressTryEnqueueOutcome {
        self.try_enqueue_as(target, bytes, egress_queue(bytes))
    }

    fn try_enqueue_as(
        &mut self,
        target: InterfaceId,
        bytes: &[u8],
        queue: EgressQueue,
    ) -> EgressTryEnqueueOutcome {
        let Some(index) = self.lanes.index_of(&target) else {
            return EgressTryEnqueueOutcome::LaneMissing;
        };
        if !self.reconcile_lane(index) {
            return EgressTryEnqueueOutcome::Unavailable;
        }

        let lane = self.lanes.row_mut(index);
        if !lane.pending.is_empty() {
            return EgressTryEnqueueOutcome::LaneFull(index);
        }

        let Some(slot) = lane.producer.try_grant() else {
            return EgressTryEnqueueOutcome::LaneFull(index);
        };
        slot.fill(bytes);
        match queue {
            EgressQueue::Expedited => lane.producer.commit_expedited(),
            EgressQueue::Bulk => lane.producer.commit(),
        }

        #[cfg(feature = "runtime-metrics")]
        {
            self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);
        }

        EgressTryEnqueueOutcome::Enqueued
    }

    pub(super) fn try_move_forwarded_slot(
        &mut self,
        target: InterfaceId,
        header: WirePacketHeader,
        payload: std::ops::Range<usize>,
        mut source: HeapFrameSlot,
    ) -> ForwardedSlotOutcome {
        if payload.start > payload.end
            || payload.end > source.len
            || header.wire_len() != payload.start
        {
            return ForwardedSlotOutcome::CopyRequired { source };
        }
        let Some(index) = self.lanes.index_of(&target) else {
            return ForwardedSlotOutcome::CopyRequired { source };
        };
        if !self.reconcile_lane(index) {
            return ForwardedSlotOutcome::CopyRequired { source };
        }
        let lane = self.lanes.row_mut(index);
        if !lane.pending.is_empty() {
            return ForwardedSlotOutcome::CopyRequired { source };
        }
        let Some(destination) = lane.producer.try_grant() else {
            return ForwardedSlotOutcome::CopyRequired { source };
        };
        if payload.end > destination.cap {
            return ForwardedSlotOutcome::CopyRequired { source };
        }
        let Ok(header_len) = header.write(&mut source.bytes[..payload.start]) else {
            return ForwardedSlotOutcome::CopyRequired { source };
        };
        debug_assert_eq!(header_len, payload.start);

        source.bytes.truncate(payload.end);
        std::mem::swap(&mut destination.bytes, &mut source.bytes);
        destination.len = payload.end;
        destination.packet_phy = Default::default();
        source.bytes.clear();
        source.len = 0;
        source.packet_phy = Default::default();
        let handshake = self.handshake.classify(destination.frame());
        match egress_queue(destination.frame()) {
            EgressQueue::Expedited => lane.producer.commit_expedited(),
            EgressQueue::Bulk => lane.producer.commit(),
        }
        #[cfg(feature = "runtime-metrics")]
        {
            self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);
        }
        self.handshake
            .observe(handshake, target, EgressHandshakePhase::Enqueued, None);
        ForwardedSlotOutcome::Moved { vacated: source }
    }

    #[cold]
    fn defer(
        &mut self,
        index: usize,
        bytes: &[u8],
        queue: EgressQueue,
        handshake: Option<HandshakePacket>,
    ) -> EgressEnqueueOutcome {
        if !self.reconcile_lane(index) {
            return EgressEnqueueOutcome::Unavailable;
        }
        let lane = self.lanes.row_mut(index);
        if lane.pending.len() >= TOKIO_EGRESS_PENDING_DEPTH {
            return EgressEnqueueOutcome::DroppedFull;
        }
        lane.pending.push(
            queue,
            bytes.to_vec(),
            handshake.map(PendingHandshake::new),
            lane.producer.reserve_completion(),
        );
        self.pending_frames += 1;
        lane.producer.arm_release_wake();
        #[cfg(feature = "runtime-metrics")]
        {
            self.metrics.backpressured_frames = self.metrics.backpressured_frames.saturating_add(1);
            self.metrics.maximum_pending_frames = self
                .metrics
                .maximum_pending_frames
                .max(self.pending_len_u32());
        }
        EgressEnqueueOutcome::Deferred
    }

    pub(super) fn flush_pending(&mut self, budget: usize) -> usize {
        for index in 0..self.lanes.len() {
            self.reconcile_lane(index);
        }
        if self.pending_frames == 0 {
            return 0;
        }
        self.flush_pending_frames(budget)
    }

    #[cold]
    fn flush_pending_frames(&mut self, budget: usize) -> usize {
        let lane_count = self.lanes.len();
        if lane_count == 0 || budget == 0 {
            return 0;
        }

        let mut flushed = 0usize;
        let mut visits_without_progress = 0usize;
        while flushed < budget && visits_without_progress < lane_count {
            let index = self.pending_cursor % lane_count;
            self.pending_cursor = (index + 1) % lane_count;
            let lane = self.lanes.row_mut(index);
            let producer = &mut lane.producer;
            let pending_frames = &mut lane.pending;
            if pending_frames.is_empty() {
                producer.disarm_release_wake();
                visits_without_progress += 1;
                continue;
            }
            let Some(slot) = producer.try_grant() else {
                producer.arm_release_wake();
                visits_without_progress += 1;
                continue;
            };
            let Some((queue, bytes, handshake, completion)) = pending_frames.pop() else {
                producer.disarm_release_wake();
                visits_without_progress += 1;
                continue;
            };
            self.pending_frames -= 1;
            slot.fill(&bytes);
            slot.completion = Some(completion);
            match queue {
                EgressQueue::Expedited => producer.commit_expedited(),
                EgressQueue::Bulk => producer.commit(),
            }
            if pending_frames.is_empty() {
                producer.disarm_release_wake();
            } else {
                producer.arm_release_wake();
            }
            if let Some(handshake) = handshake {
                self.handshake.observe(
                    Some(handshake.packet),
                    lane.id,
                    EgressHandshakePhase::Flushed,
                    Some(handshake.age_ms()),
                );
            }
            flushed = flushed.saturating_add(1);
            visits_without_progress = 0;
            #[cfg(feature = "runtime-metrics")]
            {
                self.metrics.enqueued_frames = self.metrics.enqueued_frames.saturating_add(1);
                self.metrics.flushed_pending_frames =
                    self.metrics.flushed_pending_frames.saturating_add(1);
            }
        }
        flushed
    }

    #[cfg(test)]
    pub(super) fn has_pending(&self) -> bool {
        self.pending_frames > 0
    }

    /// Reconcile one lane's connection epoch with its queued work. Pending frames are owned by
    /// the manifold and can be retired immediately. Committed ring frames are consumer-owned, so
    /// an online-to-offline transition marks them for reclamation before the next session accepts
    /// fresh traffic.
    fn reconcile_lane(&mut self, index: usize) -> bool {
        let lane = self.lanes.row_mut(index);
        let available = lane.is_available();
        if !available {
            if lane.was_available {
                lane.producer.request_consumer_discard();
            }
            lane.was_available = false;
        }

        let recovering = lane.producer.consumer_discard_pending();
        if !available || recovering {
            let dropped = lane.pending.clear_observed(|handshake| {
                self.handshake.observe(
                    Some(handshake.packet),
                    lane.id,
                    EgressHandshakePhase::PendingDiscarded,
                    Some(handshake.age_ms()),
                );
            });
            self.pending_frames = self.pending_frames.saturating_sub(dropped);
            lane.producer.disarm_release_wake();
            #[cfg(feature = "runtime-metrics")]
            {
                self.metrics.unavailable_pending_drops = self
                    .metrics
                    .unavailable_pending_drops
                    .saturating_add(u64::try_from(dropped).unwrap_or(u64::MAX));
            }
            return false;
        }

        lane.was_available = true;
        true
    }

    #[cfg(feature = "runtime-metrics")]
    fn pending_len_u32(&self) -> u32 {
        u32::try_from(self.pending_frames).unwrap_or(u32::MAX)
    }

    #[cfg(feature = "runtime-metrics")]
    fn record_generic_enqueue_outcome(&mut self, outcome: EgressEnqueueOutcome) {
        match outcome {
            EgressEnqueueOutcome::Enqueued => {}
            EgressEnqueueOutcome::Deferred => {}
            EgressEnqueueOutcome::Unavailable => {
                self.metrics.unavailable_frame_skips =
                    self.metrics.unavailable_frame_skips.saturating_add(1);
            }
            EgressEnqueueOutcome::DroppedFull => {
                self.metrics.full_lane_drops = self.metrics.full_lane_drops.saturating_add(1);
            }
            EgressEnqueueOutcome::LaneMissing => {
                self.metrics.missing_lane_drops = self.metrics.missing_lane_drops.saturating_add(1);
            }
        }
    }

    #[cfg(not(feature = "runtime-metrics"))]
    fn record_generic_enqueue_outcome(&mut self, _outcome: EgressEnqueueOutcome) {}

    fn record_full_lane_drop(&mut self) {
        #[cfg(feature = "runtime-metrics")]
        {
            self.metrics.full_lane_drops = self.metrics.full_lane_drops.saturating_add(1);
        }
    }

    fn record_ifac_rejection(&mut self) {
        #[cfg(feature = "runtime-metrics")]
        {
            self.metrics.ifac_rejected_frames = self.metrics.ifac_rejected_frames.saturating_add(1);
        }
    }

    fn skip_unavailable(&mut self, target: InterfaceId) -> bool {
        let unavailable = match self.lanes.index_of(&target) {
            Some(index) => !self.reconcile_lane(index),
            None => false,
        };

        #[cfg(feature = "runtime-metrics")]
        if unavailable {
            self.metrics.unavailable_frame_skips =
                self.metrics.unavailable_frame_skips.saturating_add(1);
        }

        unavailable
    }

    #[cfg(feature = "runtime-metrics")]
    fn record_announce(
        &mut self,
        target: InterfaceId,
        bytes: usize,
        origin: AnnounceOrigin,
        outcome: AnnounceEgressOutcome,
    ) {
        let logical_interface = self
            .lanes
            .get(&target)
            .map_or(target, |lane| lane.logical_interface);
        self.metrics
            .announces
            .record(origin, logical_interface, outcome, bytes);
    }

    #[cfg(feature = "runtime-metrics")]
    fn record_backpressure(
        &mut self,
        target: InterfaceId,
        origin: AnnounceOrigin,
        event: AnnounceBackpressureEvent,
    ) {
        let logical_interface = self
            .lanes
            .get(&target)
            .map_or(target, |lane| lane.logical_interface);
        self.metrics
            .announces
            .record_backpressure(origin, logical_interface, event);
    }

    /// Every lane of the supervisor's member kind that `fan` selects.
    fn broadcast_targets(
        &self,
        supervisor: InterfaceKind,
        fan: FanTarget,
    ) -> std::vec::Vec<InterfaceId> {
        self.lanes
            .iter()
            .map(|lane| lane.id)
            .filter(|id| id.kind().and_then(InterfaceKind::fanout_kind) == Some(supervisor))
            .filter(|id| !id.kind().is_some_and(InterfaceKind::is_shared_broadcast))
            .filter(|id| match fan {
                FanTarget::All => true,
                FanTarget::Only(only) => *id == only,
                FanTarget::AllExcept(except) => *id != except,
            })
            .collect()
    }

    fn announce_targets(&self, supervisor: InterfaceKind, fan: FanTarget) -> Vec<InterfaceId> {
        let selected = |id| match fan {
            FanTarget::All => true,
            FanTarget::Only(only) => id == only,
            FanTarget::AllExcept(except) => id != except,
        };
        let family: Vec<_> = self
            .lanes
            .iter()
            .filter(|lane| lane.id.kind().and_then(InterfaceKind::fanout_kind) == Some(supervisor))
            .collect();
        let broadcasts: Vec<_> = family
            .iter()
            .copied()
            .filter(|lane| {
                lane.id
                    .kind()
                    .is_some_and(InterfaceKind::is_shared_broadcast)
            })
            .filter(|lane| selected(lane.id))
            .filter(|lane| match fan {
                FanTarget::All => true,
                FanTarget::Only(only) => lane.id == only,
                FanTarget::AllExcept(except) => !family.iter().any(|peer| {
                    peer.logical_interface == lane.logical_interface && peer.id == except
                }),
            })
            .collect();
        family
            .iter()
            .filter_map(|lane| {
                if !selected(lane.id) {
                    return None;
                }
                if lane
                    .id
                    .kind()
                    .is_some_and(InterfaceKind::is_shared_broadcast)
                {
                    return broadcasts
                        .iter()
                        .any(|broadcast| broadcast.id == lane.id)
                        .then_some(lane.id);
                }
                (!broadcasts
                    .iter()
                    .any(|broadcast| broadcast.logical_interface == lane.logical_interface))
                .then_some(lane.id)
            })
            .collect()
    }

    fn emit(
        &mut self,
        target: InterfaceId,
        size_hint: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> Option<usize>,
        discard: &mut [u8],
    ) {
        let Some(index) = self.lanes.index_of(&target) else {
            if let Some(len) = fill(discard) {
                self.record_generic_enqueue_outcome(EgressEnqueueOutcome::LaneMissing);
                let packet = self.handshake.classify(&discard[..len.min(discard.len())]);
                self.handshake
                    .observe(packet, target, EgressHandshakePhase::LaneMissing, None);
            }
            return;
        };
        if !self.reconcile_lane(index) {
            if let Some(len) = fill(discard) {
                self.record_generic_enqueue_outcome(EgressEnqueueOutcome::Unavailable);
                let packet = self.handshake.classify(&discard[..len.min(discard.len())]);
                self.handshake
                    .observe(packet, target, EgressHandshakePhase::Unavailable, None);
            }
            return;
        }

        let lane = self.lanes.row_mut(index);
        if lane.pending.is_empty() {
            if let Some(slot) = lane.producer.try_grant() {
                let hint = size_hint.clamp(1, MAX_WIRE_FRAME_LEN);
                if slot.bytes.len() < hint {
                    slot.bytes.resize(hint, 0);
                }
                if let Some(len) = fill(&mut slot.bytes[..hint]) {
                    slot.len = len.min(hint);
                    let packet = self.handshake.classify(slot.frame());
                    match egress_queue(slot.frame()) {
                        EgressQueue::Expedited => lane.producer.commit_expedited(),
                        EgressQueue::Bulk => lane.producer.commit(),
                    }
                    self.handshake
                        .observe(packet, target, EgressHandshakePhase::Enqueued, None);
                    #[cfg(feature = "runtime-metrics")]
                    {
                        self.metrics.enqueued_frames =
                            self.metrics.enqueued_frames.saturating_add(1);
                    }
                }
                return;
            }
        }
        let fill_result = fill(discard);
        if let Some(len) = fill_result {
            let len = len.min(discard.len());
            let queue = egress_queue(&discard[..len]);
            let packet = self.handshake.classify(&discard[..len]);
            // Keep the original admission decision after a failed grant. A consumer may
            // release a slot while `fill` runs, but this path still enters the pending queue.
            let outcome = self.defer(index, &discard[..len], queue, packet);
            self.record_generic_enqueue_outcome(outcome);
            self.handshake.observe(
                packet,
                target,
                match outcome {
                    EgressEnqueueOutcome::Enqueued => EgressHandshakePhase::Enqueued,
                    EgressEnqueueOutcome::Deferred => EgressHandshakePhase::Deferred,
                    EgressEnqueueOutcome::Unavailable => EgressHandshakePhase::Unavailable,
                    EgressEnqueueOutcome::DroppedFull => EgressHandshakePhase::DroppedFull,
                    EgressEnqueueOutcome::LaneMissing => EgressHandshakePhase::LaneMissing,
                },
                None,
            );
        }
    }

    pub(super) fn add_lane(
        &mut self,
        id: InterfaceId,
        logical_interface: InterfaceId,
        producer: TokioGrantProducer,
        connection: Option<ConnectionView>,
    ) {
        let was_available = connection
            .as_ref()
            .is_none_or(|view| view.connection().is_online());
        let inserted = self.lanes.push(EgressLane {
            id,
            producer,
            connection,
            pending: PendingEgressQueue::new(),
            was_available,
            logical_interface,
        });
        debug_assert!(inserted, "egress lanes require unique live interface ids");

        #[cfg(feature = "runtime-metrics")]
        if inserted {
            self.metrics.announces.register_interface(logical_interface);
        }
    }

    pub(super) fn remove_lane(&mut self, id: InterfaceId) {
        let Some(mut removed) = self.lanes.remove(&id) else {
            return;
        };
        let dropped = removed.pending.clear_observed(|handshake| {
            self.handshake.observe(
                Some(handshake.packet),
                id,
                EgressHandshakePhase::PendingDiscarded,
                Some(handshake.age_ms()),
            );
        });
        self.pending_frames = self.pending_frames.saturating_sub(dropped);
        self.pending_cursor = if self.lanes.is_empty() {
            0
        } else {
            self.pending_cursor % self.lanes.len()
        };
    }

    #[cfg(feature = "runtime-metrics")]
    pub(super) fn metrics_snapshot(
        &self,
        pacers: &InterfacePacers,
        now: InstantMillis,
    ) -> EgressMetricsSnapshot {
        let mut snapshot = self.metrics.clone();
        snapshot.announces.reset_pacer_gauges();
        for entry in pacers.iter() {
            let oldest_deferred_age_ms = entry
                .pacer
                .oldest_deferred_at()
                .map_or(0, |at| now.0.saturating_sub(at.0));
            snapshot.announces.add_pacer_gauges(
                entry.logical_interface,
                entry.pacer.queued_len(),
                entry.pacer.deferred_len(),
                oldest_deferred_age_ms,
            );
        }
        snapshot.lanes = self
            .lanes
            .iter()
            .map(|lane| EgressLaneMetricsSnapshot {
                physical_interface: lane.id,
                logical_interface: lane.logical_interface,
                capacity: u32::try_from(lane.producer.capacity()).unwrap_or(u32::MAX),
                occupancy: u32::try_from(lane.producer.occupancy()).unwrap_or(u32::MAX),
                pending: u32::try_from(lane.pending.len()).unwrap_or(u32::MAX),
            })
            .collect();
        snapshot.pending_frames = self.pending_len_u32();
        snapshot
    }
}

#[cfg(feature = "runtime-metrics")]
pub(super) type TokioAnnouncePacer = AnnouncePacer<
    BoundedHeapPacerQueue<TOKIO_ANNOUNCE_PACER_DEPTH, AnnounceOrigin>,
    AnnounceOrigin,
>;
#[cfg(not(feature = "runtime-metrics"))]
pub(super) type TokioAnnouncePacer =
    AnnouncePacer<BoundedHeapPacerQueue<TOKIO_ANNOUNCE_PACER_DEPTH>>;

pub(super) struct InterfacePacer {
    pub(super) id: InterfaceId,
    #[cfg(feature = "runtime-metrics")]
    pub(super) logical_interface: InterfaceId,
    pub(super) pacer: TokioAnnouncePacer,
}

impl IndexRow for InterfacePacer {
    type Key = InterfaceId;

    fn index_key(&self) -> &Self::Key {
        &self.id
    }
}

pub(super) type InterfacePacers = IndexedRows<InterfacePacer>;

impl InterfacePacer {
    pub(super) fn from_descriptor(
        descriptor: &InterfaceDescriptor,
        logical_interface: InterfaceId,
    ) -> Self {
        #[cfg(not(feature = "runtime-metrics"))]
        let _ = logical_interface;

        Self {
            id: descriptor.id,
            #[cfg(feature = "runtime-metrics")]
            logical_interface,
            pacer: AnnouncePacer::new(
                descriptor.announce_bandwidth_cap,
                descriptor.bitrate,
                TOKIO_ANNOUNCE_RETRY_POLICY,
            ),
        }
    }
}

/// Heap-parked wire scratch for every emission that can't land straight in a granted slot: `emit` carries a discarded or pre-mask frame, `masked` the IFAC mask output. Boxed once per manifold — wire-sized buffers never live on a task stack.
pub(super) struct WireScratch {
    emit: std::boxed::Box<[u8]>,
    masked: std::boxed::Box<[u8]>,
}

impl WireScratch {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            emit: std::vec![0u8; cap].into_boxed_slice(),
            masked: std::vec![0u8; cap].into_boxed_slice(),
        }
    }

    pub(super) fn grow(&mut self, cap: usize) {
        if self.emit.len() < cap {
            self.emit = std::vec![0u8; cap].into_boxed_slice();
            self.masked = std::vec![0u8; cap].into_boxed_slice();
        }
    }
}

pub(super) fn route_reaction<A>(
    reaction: EngineReaction<'_>,
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    pacers: &mut InterfacePacers,
    scratch: &mut WireScratch,
    now: InstantMillis,
    app: &mut A,
) where
    A: FnMut(Journaled<'_>),
{
    route_reaction_with_work(
        reaction,
        egress,
        ifacs,
        pacers,
        scratch,
        now,
        app,
        &mut |work: NoOwedWork| match work {},
    );
}

// This is the common bow-tie seam. Its borrowed arguments make all routing
// destinations visible without allocating or manufacturing a state owner.
#[allow(clippy::too_many_arguments)]
pub(super) fn route_reaction_with_work<A, Work, W>(
    reaction: EngineReaction<'_, Work>,
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    pacers: &mut InterfacePacers,
    scratch: &mut WireScratch,
    now: InstantMillis,
    app: &mut A,
    fulfill: &mut W,
) where
    A: FnMut(Journaled<'_>),
    W: FnMut(Work),
{
    let mut directive_egress = TokioDirectiveEgress {
        egress,
        ifacs,
        pacers,
        scratch,
        now,
    };
    route_engine_reaction(reaction, &mut directive_egress, app, fulfill);
}

struct TokioDirectiveEgress<'a> {
    egress: &'a mut Egress,
    ifacs: &'a InterfaceIfacs,
    pacers: &'a mut InterfacePacers,
    scratch: &'a mut WireScratch,
    now: InstantMillis,
}

impl DirectiveEgress for TokioDirectiveEgress<'_> {
    fn send(&mut self, target: InterfaceId, bytes: &[u8]) {
        enqueue_for_wire(
            self.egress,
            self.ifacs,
            target,
            bytes,
            &mut self.scratch.masked,
        );
    }

    fn send_if_online(&mut self, target: InterfaceId, bytes: &[u8], on_send: &mut dyn FnMut()) {
        if self.egress.skip_unavailable(target) {
            return;
        }
        on_send();
        self.send(target, bytes);
    }

    fn send_announce(&mut self, target: InterfaceId, announce: AnnounceDirective<'_>) {
        offer_to_pacer(
            self.pacers,
            target,
            PacedAnnounce {
                bytes: announce.bytes(),
                hops: announce.hops(),
                #[cfg(feature = "runtime-metrics")]
                origin: announce.origin(),
            },
            self.now,
            self.egress,
            self.ifacs,
        );
    }

    fn send_to_fleet(&mut self, supervisor: InterfaceKind, fan: FanTarget, bytes: &[u8]) {
        for target in self.egress.broadcast_targets(supervisor, fan) {
            enqueue_for_wire(
                self.egress,
                self.ifacs,
                target,
                bytes,
                &mut self.scratch.masked,
            );
        }
    }

    fn send_announce_to_fleet(
        &mut self,
        supervisor: InterfaceKind,
        fan: FanTarget,
        announce: AnnounceDirective<'_>,
    ) {
        let bytes = announce.bytes();
        let hops = announce.hops();
        #[cfg(feature = "runtime-metrics")]
        let origin = announce.origin();
        for target in self.egress.announce_targets(supervisor, fan) {
            offer_to_pacer(
                self.pacers,
                target,
                PacedAnnounce {
                    bytes,
                    hops,
                    #[cfg(feature = "runtime-metrics")]
                    origin,
                },
                self.now,
                self.egress,
                self.ifacs,
            );
        }
    }

    fn emit_frame(
        &mut self,
        target: InterfaceId,
        size_hint: usize,
        fill: &mut dyn FnMut(&mut [u8]) -> Option<usize>,
    ) {
        emit_for_wire(
            self.egress,
            self.ifacs,
            target,
            size_hint,
            fill,
            self.scratch,
        );
    }

    fn forward_frame(&mut self, target: InterfaceId, header: WirePacketHeader, payload: &[u8]) {
        forward_for_wire(
            self.egress,
            self.ifacs,
            target,
            header,
            payload,
            self.scratch,
        );
    }

    #[cfg(feature = "runtime-metrics")]
    fn send_measured_local_announce(&mut self, target: InterfaceId, bytes: &[u8]) {
        enqueue_pacerless_announce_for_wire(
            self.egress,
            self.ifacs,
            target,
            bytes,
            &mut self.scratch.masked,
            AnnounceOrigin::Local,
        );
    }

    #[cfg(feature = "runtime-metrics")]
    fn send_measured_local_announce_to_fleet(
        &mut self,
        supervisor: InterfaceKind,
        fan: FanTarget,
        bytes: &[u8],
    ) {
        for target in self.egress.announce_targets(supervisor, fan) {
            enqueue_pacerless_announce_for_wire(
                self.egress,
                self.ifacs,
                target,
                bytes,
                &mut self.scratch.masked,
                AnnounceOrigin::Local,
            );
        }
    }
}

fn emit_for_wire(
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    target: InterfaceId,
    size_hint: usize,
    fill: &mut dyn FnMut(&mut [u8]) -> Option<usize>,
    scratch: &mut WireScratch,
) {
    match ifac_for(ifacs, target) {
        Some(entry) => {
            if let Some(len) = fill(&mut scratch.emit) {
                let queue = egress_queue(&scratch.emit[..len]);
                let packet = egress.handshake.classify(&scratch.emit[..len]);
                if let Ok(masked_len) = entry
                    .context
                    .try_mask_outbound(&scratch.emit[..len], &mut scratch.masked)
                {
                    egress.enqueue_as_observed(
                        target,
                        &scratch.masked[..masked_len],
                        queue,
                        packet,
                    );
                } else {
                    egress.record_ifac_rejection();
                    egress.handshake.observe(
                        packet,
                        target,
                        EgressHandshakePhase::IfacRejected,
                        None,
                    );
                }
            }
        }
        None => egress.emit(target, size_hint, fill, &mut scratch.emit),
    }
}

fn forward_for_wire(
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    target: InterfaceId,
    header: WirePacketHeader,
    payload: &[u8],
    scratch: &mut WireScratch,
) {
    emit_for_wire(
        egress,
        ifacs,
        target,
        HEADER_MAX_LEN + payload.len(),
        &mut |slot| {
            let header_len = header.write(slot).ok()?;
            let frame_len = header_len.checked_add(payload.len())?;
            let destination = slot.get_mut(header_len..frame_len)?;
            destination.copy_from_slice(payload);
            Some(frame_len)
        },
        scratch,
    );
}

pub(super) fn forward_from_ingress(
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    target: InterfaceId,
    header: WirePacketHeader,
    payload: &[u8],
    scratch: &mut WireScratch,
) {
    forward_for_wire(egress, ifacs, target, header, payload, scratch);
}

pub(super) fn ifac_for(ifacs: &InterfaceIfacs, id: InterfaceId) -> Option<&InterfaceIfac> {
    ifacs.get(id)
}

/// The one egress choke: a target with an access code never sees clean bytes on its wire, and a frame the mask refuses (oversize) is dropped rather than leaked open.
fn enqueue_for_wire(
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    target: InterfaceId,
    bytes: &[u8],
    masked: &mut [u8],
) {
    let handshake = egress.handshake.classify(bytes);
    match ifac_for(ifacs, target) {
        Some(entry) => match entry.context.try_mask_outbound(bytes, masked) {
            Ok(masked_len) => {
                egress.enqueue_as_observed(
                    target,
                    &masked[..masked_len],
                    egress_queue(bytes),
                    handshake,
                );
            }
            Err(_) => {
                egress.record_ifac_rejection();
                egress.handshake.observe(
                    handshake,
                    target,
                    EgressHandshakePhase::IfacRejected,
                    None,
                );
            }
        },
        None => {
            egress.enqueue(target, bytes);
        }
    }
}

#[cfg(feature = "runtime-metrics")]
pub(super) fn enqueue_announce_for_wire(
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    target: InterfaceId,
    bytes: &[u8],
    masked: &mut [u8],
    origin: AnnounceOrigin,
) -> PacerDelivery {
    let (outcome, wire_bytes) = match ifac_for(ifacs, target) {
        Some(entry) => {
            let Ok(masked_len) = entry.context.try_mask_outbound(bytes, masked) else {
                egress.record_ifac_rejection();
                egress.record_announce(
                    target,
                    bytes.len(),
                    origin,
                    AnnounceEgressOutcome::IfacRejected,
                );
                return PacerDelivery::Discarded;
            };
            (
                egress.try_enqueue(target, &masked[..masked_len]),
                masked_len,
            )
        }
        None => (egress.try_enqueue(target, bytes), bytes.len()),
    };
    match outcome {
        EgressTryEnqueueOutcome::Enqueued => {
            egress.record_announce(target, wire_bytes, origin, AnnounceEgressOutcome::Enqueued);
            PacerDelivery::Admitted
        }
        EgressTryEnqueueOutcome::Unavailable => {
            egress.record_generic_enqueue_outcome(EgressEnqueueOutcome::Unavailable);
            egress.record_announce(
                target,
                wire_bytes,
                origin,
                AnnounceEgressOutcome::InterfaceUnavailable,
            );
            PacerDelivery::Discarded
        }
        EgressTryEnqueueOutcome::LaneFull(_) => PacerDelivery::Backpressured,
        EgressTryEnqueueOutcome::LaneMissing => {
            egress.record_generic_enqueue_outcome(EgressEnqueueOutcome::LaneMissing);
            egress.record_announce(
                target,
                wire_bytes,
                origin,
                AnnounceEgressOutcome::LaneMissing,
            );
            PacerDelivery::Discarded
        }
    }
}

#[cfg(not(feature = "runtime-metrics"))]
fn enqueue_announce_for_wire(
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    target: InterfaceId,
    bytes: &[u8],
    masked: &mut [u8],
) -> PacerDelivery {
    let outcome = match ifac_for(ifacs, target) {
        Some(entry) => {
            let Some(masked_len) = entry.context.mask_outbound(bytes, masked) else {
                return PacerDelivery::Discarded;
            };
            egress.try_enqueue(target, &masked[..masked_len])
        }
        None => egress.try_enqueue(target, bytes),
    };
    match outcome {
        EgressTryEnqueueOutcome::Enqueued => PacerDelivery::Admitted,
        EgressTryEnqueueOutcome::Unavailable => PacerDelivery::Discarded,
        EgressTryEnqueueOutcome::LaneFull(_) => PacerDelivery::Backpressured,
        EgressTryEnqueueOutcome::LaneMissing => PacerDelivery::Discarded,
    }
}

#[cfg(feature = "runtime-metrics")]
fn enqueue_pacerless_announce_for_wire(
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    target: InterfaceId,
    bytes: &[u8],
    masked: &mut [u8],
    origin: AnnounceOrigin,
) {
    if enqueue_announce_for_wire(egress, ifacs, target, bytes, masked, origin)
        == PacerDelivery::Backpressured
    {
        egress.record_full_lane_drop();
        egress.record_announce(target, bytes.len(), origin, AnnounceEgressOutcome::LaneFull);
    }
}

#[cfg(not(feature = "runtime-metrics"))]
fn enqueue_pacerless_announce_for_wire(
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    target: InterfaceId,
    bytes: &[u8],
    masked: &mut [u8],
) {
    if enqueue_announce_for_wire(egress, ifacs, target, bytes, masked)
        == PacerDelivery::Backpressured
    {
        egress.record_full_lane_drop();
    }
}

/// A paced announce is broadcast-sized by construction, so its mask scratch fits on the stack — the wire-sized [`WireScratch`] is reserved for the frame paths.
const PACED_MASK_LEN: usize = crate::wire::BROADCAST_MTU + crate::interfaces::IFAC_MAX_SIZE;

pub(super) struct PacedAnnounce<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) hops: u8,
    #[cfg(feature = "runtime-metrics")]
    pub(super) origin: AnnounceOrigin,
}

#[cfg(feature = "runtime-metrics")]
fn record_pacer_events(
    egress: &mut Egress,
    target: InterfaceId,
    events: impl IntoIterator<Item = PacerEvent<AnnounceOrigin>>,
) {
    for event in events {
        match event {
            PacerEvent::Deferred(entry) => egress.record_backpressure(
                target,
                entry.metadata,
                AnnounceBackpressureEvent::Deferred,
            ),
            PacerEvent::Retry(entry) => {
                egress.record_backpressure(target, entry.metadata, AnnounceBackpressureEvent::Retry)
            }
            PacerEvent::Recovered(entry) => egress.record_backpressure(
                target,
                entry.metadata,
                AnnounceBackpressureEvent::Recovered,
            ),
            PacerEvent::Evicted(entry) => {
                record_shed_entry(egress, target, entry, AnnounceEgressOutcome::PacerEvicted)
            }
            PacerEvent::Expired(entry) => {
                record_shed_entry(egress, target, entry, AnnounceEgressOutcome::PacerExpired)
            }
        }
    }
}

#[cfg(feature = "runtime-metrics")]
fn record_shed_entry(
    egress: &mut Egress,
    target: InterfaceId,
    entry: PacerEntry<AnnounceOrigin>,
    outcome: AnnounceEgressOutcome,
) {
    egress.record_announce(target, entry.frame_bytes, entry.metadata, outcome);
}

#[cfg(feature = "runtime-metrics")]
pub(super) fn offer_to_pacer(
    pacers: &mut InterfacePacers,
    target: InterfaceId,
    announce: PacedAnnounce<'_>,
    now: InstantMillis,
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
) {
    if egress.skip_unavailable(target) {
        egress.record_announce(
            target,
            announce.bytes.len(),
            announce.origin,
            AnnounceEgressOutcome::InterfaceUnavailable,
        );
        return;
    }
    let mut events = std::vec::Vec::new();
    let offer = match pacers.get_mut(&target) {
        Some(entry) => entry.pacer.offer_tagged_observed(
            announce.bytes,
            announce.hops,
            now,
            announce.origin,
            |frame, frame_origin| {
                let mut masked = [0u8; PACED_MASK_LEN];
                enqueue_announce_for_wire(egress, ifacs, target, frame, &mut masked, frame_origin)
            },
            |event| events.push(event),
        ),
        None => {
            let mut masked = [0u8; PACED_MASK_LEN];
            enqueue_pacerless_announce_for_wire(
                egress,
                ifacs,
                target,
                announce.bytes,
                &mut masked,
                announce.origin,
            );
            PacerOffer::Admitted
        }
    };
    record_pacer_events(egress, target, events);
    if matches!(offer, PacerOffer::Rejected(_)) {
        egress.record_announce(
            target,
            announce.bytes.len(),
            announce.origin,
            AnnounceEgressOutcome::PacerRejected,
        );
    }
}

#[cfg(not(feature = "runtime-metrics"))]
pub(super) fn offer_to_pacer(
    pacers: &mut InterfacePacers,
    target: InterfaceId,
    announce: PacedAnnounce<'_>,
    now: InstantMillis,
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
) {
    if egress.skip_unavailable(target) {
        return;
    }
    match pacers.get_mut(&target) {
        Some(entry) => {
            entry
                .pacer
                .offer(announce.bytes, announce.hops, now, |frame| {
                    let mut masked = [0u8; PACED_MASK_LEN];
                    enqueue_announce_for_wire(egress, ifacs, target, frame, &mut masked)
                });
        }
        None => {
            let mut masked = [0u8; PACED_MASK_LEN];
            enqueue_pacerless_announce_for_wire(egress, ifacs, target, announce.bytes, &mut masked);
        }
    }
}

#[cfg(feature = "runtime-metrics")]
pub(super) fn flush_due_pacers(
    pacers: &mut InterfacePacers,
    now: InstantMillis,
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
) {
    for entry in pacers.iter_mut() {
        let target = entry.id;
        let mut events = std::vec::Vec::new();
        entry.pacer.release_due_tagged_observed(
            now,
            |frame, origin| {
                if egress.skip_unavailable(target) {
                    egress.record_announce(
                        target,
                        frame.len(),
                        origin,
                        AnnounceEgressOutcome::InterfaceUnavailable,
                    );
                    return PacerDelivery::Discarded;
                }
                let mut masked = [0u8; PACED_MASK_LEN];
                enqueue_announce_for_wire(egress, ifacs, target, frame, &mut masked, origin)
            },
            |event| events.push(event),
        );
        record_pacer_events(egress, target, events);
    }
}

#[cfg(not(feature = "runtime-metrics"))]
pub(super) fn flush_due_pacers(
    pacers: &mut InterfacePacers,
    now: InstantMillis,
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
) {
    for entry in pacers.iter_mut() {
        let target = entry.id;
        entry.pacer.release_due(now, |frame| {
            if egress.skip_unavailable(target) {
                return PacerDelivery::Discarded;
            }
            let mut masked = [0u8; PACED_MASK_LEN];
            enqueue_announce_for_wire(egress, ifacs, target, frame, &mut masked)
        });
    }
}

pub(super) fn soonest_pacer_release(pacers: &InterfacePacers) -> Option<InstantMillis> {
    pacers
        .iter()
        .filter_map(|entry| entry.pacer.next_release())
        .min_by_key(|deadline| deadline.0)
}

pub(super) fn clear_announce_queues(pacers: &mut InterfacePacers) -> usize {
    pacers.iter_mut().fold(0, |dropped, entry| {
        dropped.saturating_add(entry.pacer.clear_queue())
    })
}

#[cfg(test)]
mod tests;

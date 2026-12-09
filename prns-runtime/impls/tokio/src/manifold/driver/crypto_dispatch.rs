use crate::engine::{
    AnnounceVerification, EngineReaction, EngineState, InstantMillis, Journaled,
    OpenedResourceSpan, OwedWork, ProofRequest, ResourceDecompressionCompleted,
    ResourceOpenCompleted, ResourceOpenOwed, ResourceOpenSpanResidence, WakeSchedules,
    WholeResourceOpenCompleted, WholeResourceOpenOutcome,
};
use crate::identity::OpenedToken;
use crate::interfaces::FrameAccountingEvent;
use crate::manifold::Host;
use crate::routing::links::resources::send::{
    ResourceBuildCompleted, ResourceSealBuffers, ResourceSealCompleted, ResourceSealOutcome,
};
use crate::routing::links::resources::table::ResourceBuildTransfer;
use crate::storage::StorageLayout;

use super::crypto_pool::{CryptoCompletion, CryptoPool, CryptoResult, OpenedSpanResult};
use super::egress::{
    route_reaction, route_reaction_with_work, Egress, InterfaceIfacs, InterfacePacers, WireScratch,
};
use super::inbound_dispatch::InboundDispatch;
use super::interface_topology::InterfaceTopology;
use super::journal_delivery::JournalDispatch;
use super::owed_work::{DeferredTransferOpen, PendingOwedWork, ResourceOpenExecution};
use crate::remote_control::RemoteControlPairingAvailabilityVerification;

// Completion routing deliberately exposes every borrowed data-plane component;
// no wrapper owns or extends the lifetime of engine output.
#[allow(clippy::too_many_arguments)]
fn route_completion_reaction<J>(
    reaction: EngineReaction<'_, OwedWork<'_>>,
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    pacers: &mut InterfacePacers,
    wire_scratch: &mut WireScratch,
    journal: &mut JournalDispatch<J>,
    owed_work: &mut PendingOwedWork,
    crypto_pool: Option<&CryptoPool>,
    now: InstantMillis,
) where
    J: for<'a> FnMut(Journaled<'a>),
{
    route_reaction_with_work(
        reaction,
        egress,
        ifacs,
        pacers,
        wire_scratch,
        now,
        &mut |journaled| journal.route(journaled),
        &mut |work| owed_work.push(work, crypto_pool),
    );
}

fn route_completed_reaction_without_work<J>(
    reaction: EngineReaction<'_>,
    egress: &mut Egress,
    ifacs: &InterfaceIfacs,
    pacers: &mut InterfacePacers,
    wire_scratch: &mut WireScratch,
    journal: &mut JournalDispatch<J>,
    now: InstantMillis,
) where
    J: for<'a> FnMut(Journaled<'a>),
{
    route_reaction(
        reaction,
        egress,
        ifacs,
        pacers,
        wire_scratch,
        now,
        &mut |journaled| journal.route(journaled),
    );
}

pub(super) enum CryptoCompletionEffect {
    NoWakeChange,
    WakeSchedules(WakeSchedules),
    OpenSpanAdvanced(WakeSchedules),
}

pub(super) struct CryptoDispatch<'a, S, H, J>
where
    S: StorageLayout,
    H: Host,
    J: for<'b> FnMut(Journaled<'b>),
{
    pub(super) engine: &'a mut EngineState<S>,
    pub(super) host: &'a mut H,
    pub(super) topology: &'a mut InterfaceTopology,
    pub(super) wire_scratch: &'a mut WireScratch,
    pub(super) journal: &'a mut JournalDispatch<J>,
    pub(super) crypto_pool: Option<&'a CryptoPool>,
    pub(super) owed_work: &'a mut PendingOwedWork,
    pub(super) inbound: &'a mut InboundDispatch,
}

impl<S, H, J> CryptoDispatch<'_, S, H, J>
where
    S: StorageLayout,
    H: Host,
    J: for<'a> FnMut(Journaled<'a>),
{
    fn complete_resource_open(
        self,
        completed: ResourceOpenCompleted<'_>,
        now: InstantMillis,
    ) -> CryptoCompletionEffect {
        let Self {
            engine,
            host,
            topology,
            wire_scratch,
            journal,
            crypto_pool,
            owed_work,
            ..
        } = self;
        let mut deferred = None;
        let wake = engine.resume_resource_open(
            completed,
            now,
            &mut |entropy| host.fill_random(entropy),
            &mut |reaction| {
                route_reaction_with_work(
                    reaction,
                    &mut topology.egress,
                    &topology.ifacs,
                    &mut topology.pacers,
                    wire_scratch,
                    now,
                    &mut |journaled| journal.route(journaled),
                    &mut |work| {
                        let OwedWork::ResourceOpen(owed) = work else {
                            owed_work.push(work, crypto_pool);
                            return;
                        };
                        let ResourceOpenSpanResidence::Transferable(reservation) = owed.residence
                        else {
                            owed_work.push_resource_open(owed, crypto_pool);
                            return;
                        };
                        if crypto_pool.is_none()
                            || deferred.is_some()
                            || ResourceOpenExecution::for_sealed_byte_len(
                                owed.state.sealed_byte_len(),
                            ) == ResourceOpenExecution::Manifold
                        {
                            owed_work.push_resource_open(owed, crypto_pool);
                            return;
                        }
                        let ResourceOpenOwed {
                            link_id,
                            hash,
                            span_start,
                            state,
                            bytes: _,
                            residence: _,
                            other_transfers_in_flight: _,
                        } = owed;
                        deferred = Some(DeferredTransferOpen {
                            link_id,
                            hash,
                            span_start,
                            state,
                            reservation,
                        });
                    },
                );
            },
        );
        if let Some(deferred) = deferred {
            let workspace = engine.take_resource_open_workspace(deferred.reservation);
            owed_work.push_deferred_transfer_open(deferred, workspace);
        }
        CryptoCompletionEffect::OpenSpanAdvanced(wake)
    }

    pub(super) fn complete<P>(
        self,
        completion: CryptoCompletion,
        now: InstantMillis,
        seal_buf: &mut [u8; crate::wire::BROADCAST_MTU],
        should_prove: &mut P,
    ) -> CryptoCompletionEffect
    where
        P: FnMut(&ProofRequest) -> bool,
    {
        let Self {
            engine,
            host,
            topology,
            wire_scratch,
            journal,
            crypto_pool,
            owed_work,
            inbound,
        } = self;
        let CryptoCompletion {
            worker,
            result,
            class,
            work,
            timing,
        } = completion;
        if let (Some(pool), Some(worker)) = (crypto_pool, worker) {
            pool.record_completed(worker, class, work, &timing);
            if matches!(&result, CryptoResult::ResourcePartHashed(_)) {
                pool.resource_part_hash_completed();
            }
            if result.settles_packet_verdict() {
                pool.packet_verdict_settled();
            }
        }
        match result {
            CryptoResult::ReceiptProofVerified { owed, verification } => {
                CryptoCompletionEffect::WakeSchedules(engine.resume_receipt_proof(
                    owed,
                    verification,
                    &mut |reaction| {
                        route_completed_reaction_without_work(
                            reaction,
                            &mut topology.egress,
                            &topology.ifacs,
                            &mut topology.pacers,
                            wire_scratch,
                            journal,
                            now,
                        )
                    },
                ))
            }
            CryptoResult::ChannelAckVerified { owed, verification } => {
                CryptoCompletionEffect::WakeSchedules(engine.resume_channel_ack_verify(
                    owed,
                    verification,
                    &mut |reaction| {
                        route_completed_reaction_without_work(
                            reaction,
                            &mut topology.egress,
                            &topology.ifacs,
                            &mut topology.pacers,
                            wire_scratch,
                            journal,
                            now,
                        )
                    },
                ))
            }
            CryptoResult::LinkIdentityVerified { owed, verification } => {
                let link_id = owed.link_id;
                engine.resume_link_identity_verify(owed, verification, &mut |reaction| {
                    route_completed_reaction_without_work(
                        reaction,
                        &mut topology.egress,
                        &topology.ifacs,
                        &mut topology.pacers,
                        wire_scratch,
                        journal,
                        now,
                    )
                });
                inbound.release_link_identity_barrier(link_id);
                CryptoCompletionEffect::NoWakeChange
            }
            CryptoResult::TunnelSynthesizeVerified { owed, verification } => {
                CryptoCompletionEffect::WakeSchedules(
                    engine.resume_tunnel_synthesize_verify(owed, verification),
                )
            }
            CryptoResult::Encrypted(completed) => {
                CryptoCompletionEffect::WakeSchedules(engine.resume_encrypt(
                    completed,
                    topology.interfaces.view(),
                    seal_buf,
                    &mut |reaction| {
                        route_completed_reaction_without_work(
                            reaction,
                            &mut topology.egress,
                            &topology.ifacs,
                            &mut topology.pacers,
                            wire_scratch,
                            journal,
                            now,
                        )
                    },
                ))
            }
            CryptoResult::ProofSigned(completed) => {
                engine.resume_proof_sign(completed, &mut |reaction| {
                    route_completed_reaction_without_work(
                        reaction,
                        &mut topology.egress,
                        &topology.ifacs,
                        &mut topology.pacers,
                        wire_scratch,
                        journal,
                        now,
                    )
                });
                CryptoCompletionEffect::NoWakeChange
            }
            CryptoResult::LinkReceiptSigned(completed) => {
                engine.resume_link_receipt_sign(completed, now, &mut |reaction| {
                    route_completed_reaction_without_work(
                        reaction,
                        &mut topology.egress,
                        &topology.ifacs,
                        &mut topology.pacers,
                        wire_scratch,
                        journal,
                        now,
                    )
                });
                CryptoCompletionEffect::NoWakeChange
            }
            CryptoResult::ChannelAckSigned(completed) => {
                engine.resume_channel_ack_sign(completed, now, &mut |reaction| {
                    route_completed_reaction_without_work(
                        reaction,
                        &mut topology.egress,
                        &topology.ifacs,
                        &mut topology.pacers,
                        wire_scratch,
                        journal,
                        now,
                    )
                });
                CryptoCompletionEffect::NoWakeChange
            }
            CryptoResult::IdentifySigned(completed) => CryptoCompletionEffect::WakeSchedules(
                engine.resume_identify_sign(completed, now, &mut |reaction| {
                    route_completed_reaction_without_work(
                        reaction,
                        &mut topology.egress,
                        &topology.ifacs,
                        &mut topology.pacers,
                        wire_scratch,
                        journal,
                        now,
                    )
                }),
            ),
            CryptoResult::TunnelSynthesizeSigned(completed) => {
                let _ = engine.resume_tunnel_synthesize_sign(completed, &mut |reaction| {
                    route_completed_reaction_without_work(
                        reaction,
                        &mut topology.egress,
                        &topology.ifacs,
                        &mut topology.pacers,
                        wire_scratch,
                        journal,
                        now,
                    )
                });
                CryptoCompletionEffect::NoWakeChange
            }
            CryptoResult::LinkEstablished(completed) => {
                CryptoCompletionEffect::WakeSchedules(engine.resume_establish_link(
                    completed,
                    topology.interfaces.view(),
                    &mut |reaction| {
                        route_completed_reaction_without_work(
                            reaction,
                            &mut topology.egress,
                            &topology.ifacs,
                            &mut topology.pacers,
                            wire_scratch,
                            journal,
                            now,
                        )
                    },
                ))
            }
            CryptoResult::AnnounceSigned(completed) => {
                engine.resume_announce_sign(
                    completed,
                    topology.interfaces.view(),
                    &mut |reaction| {
                        route_completed_reaction_without_work(
                            reaction,
                            &mut topology.egress,
                            &topology.ifacs,
                            &mut topology.pacers,
                            wire_scratch,
                            journal,
                            now,
                        )
                    },
                );
                CryptoCompletionEffect::NoWakeChange
            }
            CryptoResult::Decrypted { owed, shared } => {
                engine.resume_decrypt(
                    owed,
                    shared,
                    topology.interfaces.view(),
                    should_prove,
                    &mut |reaction| {
                        route_completion_reaction(
                            reaction,
                            &mut topology.egress,
                            &topology.ifacs,
                            &mut topology.pacers,
                            wire_scratch,
                            journal,
                            owed_work,
                            crypto_pool,
                            now,
                        )
                    },
                );
                CryptoCompletionEffect::NoWakeChange
            }
            CryptoResult::RatchetDecrypted { owed, opened } => {
                if let Some((opened_by, plaintext)) = opened {
                    engine.resume_ratchet_decrypt(
                        *owed,
                        OpenedToken {
                            opened_by,
                            plaintext: &plaintext,
                        },
                        topology.interfaces.view(),
                        should_prove,
                        &mut |reaction| {
                            route_completion_reaction(
                                reaction,
                                &mut topology.egress,
                                &topology.ifacs,
                                &mut topology.pacers,
                                wire_scratch,
                                journal,
                                owed_work,
                                crypto_pool,
                                now,
                            )
                        },
                    );
                }
                CryptoCompletionEffect::NoWakeChange
            }
            CryptoResult::LinkProofVerified { owed, shared } => match shared {
                Some(shared) => CryptoCompletionEffect::WakeSchedules(engine.resume_link_proof(
                    owed,
                    shared,
                    topology.interfaces.view(),
                    now,
                    &mut |entropy| host.fill_random(entropy),
                    &mut |reaction| {
                        route_completed_reaction_without_work(
                            reaction,
                            &mut topology.egress,
                            &topology.ifacs,
                            &mut topology.pacers,
                            wire_scratch,
                            journal,
                            now,
                        )
                    },
                )),
                None => {
                    #[cfg(feature = "link-diagnostics")]
                    engine.observe_link_proof_rejected(owed.link_id, owed.source_interface, now);
                    if let Some(recorder) =
                        topology.frame_accounting_recorder(owed.source_interface)
                    {
                        recorder.record(FrameAccountingEvent::ProtocolViolation);
                    }
                    CryptoCompletionEffect::NoWakeChange
                }
            },
            CryptoResult::LinkProofSigned {
                owed,
                responder_encryption,
                shared,
                signature,
            } => CryptoCompletionEffect::WakeSchedules(engine.resume_link_proof_sign(
                owed,
                responder_encryption,
                shared,
                signature,
                topology.interfaces.view(),
                &mut |reaction| {
                    route_completed_reaction_without_work(
                        reaction,
                        &mut topology.egress,
                        &topology.ifacs,
                        &mut topology.pacers,
                        wire_scratch,
                        journal,
                        now,
                    )
                },
            )),
            CryptoResult::ResourceBuilt {
                reservation,
                request_data,
                transfer,
                names,
                outcome,
            } => CryptoCompletionEffect::WakeSchedules(engine.resume_resource_build(
                ResourceBuildCompleted {
                    reservation,
                    transfer: ResourceBuildTransfer::Owned(transfer),
                    names: &names,
                    request_data: request_data.as_slice(),
                    outcome,
                },
                now,
                &mut |entropy| host.fill_random(entropy),
                &mut |reaction| {
                    route_completed_reaction_without_work(
                        reaction,
                        &mut topology.egress,
                        &topology.ifacs,
                        &mut topology.pacers,
                        wire_scratch,
                        journal,
                        now,
                    )
                },
            )),
            CryptoResult::ResourcePartHashed(result) => {
                let (wake, buffer) = result.complete_with(|completed| {
                    engine.resume_resource_part_hash(
                        completed,
                        now,
                        &mut |entropy| host.fill_random(entropy),
                        &mut |reaction| {
                            route_completion_reaction(
                                reaction,
                                &mut topology.egress,
                                &topology.ifacs,
                                &mut topology.pacers,
                                wire_scratch,
                                journal,
                                owed_work,
                                crypto_pool,
                                now,
                            )
                        },
                    )
                });
                if let Some((source, frame)) = buffer.return_target() {
                    topology.return_inbound_slot(source, frame);
                }
                CryptoCompletionEffect::WakeSchedules(wake)
            }
            CryptoResult::ResourceDecompressed {
                link_id,
                hash,
                plaintext,
            } => CryptoCompletionEffect::WakeSchedules(engine.resume_resource_decompression(
                ResourceDecompressionCompleted {
                    link_id,
                    hash,
                    plaintext: &plaintext,
                },
                now,
                &mut |entropy| host.fill_random(entropy),
                &mut |reaction| {
                    route_completion_reaction(
                        reaction,
                        &mut topology.egress,
                        &topology.ifacs,
                        &mut topology.pacers,
                        wire_scratch,
                        journal,
                        owed_work,
                        crypto_pool,
                        now,
                    )
                },
            )),
            CryptoResult::StagedSealed {
                reservation,
                transfer,
                names,
                outcome,
            } => {
                engine.resume_resource_seal(
                    ResourceSealCompleted {
                        reservation,
                        outcome: ResourceSealOutcome::Built {
                            buffers: ResourceSealBuffers::Owned {
                                sealed: transfer,
                                names,
                            },
                            outcome,
                        },
                    },
                    now,
                    &mut |entropy| host.fill_random(entropy),
                    &mut |reaction| {
                        route_completion_reaction(
                            reaction,
                            &mut topology.egress,
                            &topology.ifacs,
                            &mut topology.pacers,
                            wire_scratch,
                            journal,
                            owed_work,
                            crypto_pool,
                            now,
                        )
                    },
                );
                CryptoCompletionEffect::WakeSchedules(WakeSchedules {
                    resource_deadlines: engine.resource_deadlines_wake(),
                    ..WakeSchedules::UNCHANGED
                })
            }
            CryptoResult::WholeResourceOpenUnavailable { reservation } => {
                engine.resume_whole_resource_open(
                    WholeResourceOpenCompleted {
                        reservation,
                        outcome: WholeResourceOpenOutcome::Unavailable,
                    },
                    now,
                    &mut |entropy| host.fill_random(entropy),
                    &mut |reaction| {
                        route_completion_reaction(
                            reaction,
                            &mut topology.egress,
                            &topology.ifacs,
                            &mut topology.pacers,
                            wire_scratch,
                            journal,
                            owed_work,
                            crypto_pool,
                            now,
                        )
                    },
                );
                CryptoCompletionEffect::WakeSchedules(WakeSchedules {
                    resource_deadlines: engine.resource_deadlines_wake(),
                    ..WakeSchedules::UNCHANGED
                })
            }
            CryptoResult::AnnounceVerification(verification) => match verification {
                AnnounceVerification::Verified(verified) => {
                    CryptoCompletionEffect::WakeSchedules(engine.resume_announce(
                        verified,
                        topology.interfaces.view(),
                        &mut |entropy| host.fill_random(entropy),
                        &mut |reaction| {
                            route_completed_reaction_without_work(
                                reaction,
                                &mut topology.egress,
                                &topology.ifacs,
                                &mut topology.pacers,
                                wire_scratch,
                                journal,
                                now,
                            )
                        },
                    ))
                }
                AnnounceVerification::Invalid(invalid) => {
                    if let Some(recorder) =
                        topology.frame_accounting_recorder(invalid.source_interface())
                    {
                        recorder.record(FrameAccountingEvent::ProtocolViolation);
                    }
                    CryptoCompletionEffect::NoWakeChange
                }
            },
            CryptoResult::RemoteControlPairingAvailabilityVerification(verification) => {
                match verification {
                    RemoteControlPairingAvailabilityVerification::Verified(verified) => {
                        CryptoCompletionEffect::WakeSchedules(
                            engine.resume_remote_control_pairing_availability(
                                verified,
                                topology.interfaces.view(),
                                &mut |reaction| {
                                    route_completed_reaction_without_work(
                                        reaction,
                                        &mut topology.egress,
                                        &topology.ifacs,
                                        &mut topology.pacers,
                                        wire_scratch,
                                        journal,
                                        now,
                                    )
                                },
                            ),
                        )
                    }
                    RemoteControlPairingAvailabilityVerification::Invalid(invalid) => {
                        if let Some(recorder) =
                            topology.frame_accounting_recorder(invalid.source_interface())
                        {
                            recorder.record(FrameAccountingEvent::ProtocolViolation);
                        }
                        CryptoCompletionEffect::NoWakeChange
                    }
                }
            }
            #[cfg(test)]
            CryptoResult::ScheduledTest(_) => CryptoCompletionEffect::NoWakeChange,
            CryptoResult::SpanOpened {
                link_id,
                hash,
                span_start,
                state,
                residence,
                opened,
            } => {
                let dispatch = CryptoDispatch {
                    engine,
                    host,
                    topology,
                    wire_scratch,
                    journal,
                    crypto_pool,
                    owed_work,
                    inbound,
                };
                let completed = |opened| ResourceOpenCompleted {
                    link_id,
                    hash,
                    span_start,
                    state,
                    opened,
                    residence,
                };
                match opened {
                    OpenedSpanResult::InPlace { byte_len } => dispatch.complete_resource_open(
                        completed(OpenedResourceSpan::InPlace { byte_len }),
                        now,
                    ),
                    OpenedSpanResult::Owned(bytes) => dispatch.complete_resource_open(
                        completed(OpenedResourceSpan::Returned(&bytes)),
                        now,
                    ),
                    OpenedSpanResult::Transfer {
                        bytes,
                        span_byte_len,
                    } => dispatch.complete_resource_open(
                        completed(OpenedResourceSpan::ReturnedTransfer {
                            transfer: bytes,
                            span_byte_len,
                        }),
                        now,
                    ),
                }
            }
        }
    }
}

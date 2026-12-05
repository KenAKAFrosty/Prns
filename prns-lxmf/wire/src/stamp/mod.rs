//! The receiver's stamp policy and the stamp checks behind it.

mod pow;
mod ticket;

use core::fmt;

use crate::layout::TICKET_LENGTH;
use crate::message::{DestinationBinding, LxmfMessageId, MessageView, StampView};
use crate::signature::SignatureVerifiedMessage;

pub use pow::{validate_pow_stamp, PowBudget, StampError, StampValidation, POW_EXPAND_ROUNDS};
pub use ticket::ticket_stamp_matches;

/// A stamp cost the receiver requires, in Python LXMF's enabled range `1..=254`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RequiredStampCost(u8);

impl RequiredStampCost {
    /// Smallest enabled cost.
    pub const MIN: u16 = 1;
    /// Largest enabled cost.
    pub const MAX: u16 = 254;

    /// Validate a cost.
    pub const fn new(cost: u16) -> Result<Self, StampCostError> {
        if cost < Self::MIN || cost > Self::MAX {
            return Err(StampCostError { actual: cost });
        }
        Ok(Self(cost as u8))
    }

    /// Numeric cost.
    pub const fn get(self) -> u16 {
        self.0 as u16
    }
}

/// A stamp cost outside `1..=254`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("stamp cost {actual} is outside 1..=254")]
pub struct StampCostError {
    /// Rejected value.
    pub actual: u16,
}

/// The receiver's rule for accepting stamps.
pub enum StampPolicy<'a> {
    /// No stamp is required. Like Python LXMF, an attached stamp is ignored.
    NotRequired,
    /// Require a stamp derived from one of these tickets the receiver issued.
    IssuedTickets(&'a [[u8; TICKET_LENGTH]]),
    /// Require a proof-of-work stamp.
    ProofOfWork {
        /// Required cost.
        target_cost: RequiredStampCost,
        /// CPU work the receiver authorizes.
        budget: PowBudget,
    },
    /// Accept a ticket-derived stamp or a proof-of-work stamp, chosen by stamp width.
    IssuedTicketsOrProofOfWork {
        /// Tickets the receiver issued; never tickets carried in the message.
        tickets: &'a [[u8; TICKET_LENGTH]],
        /// Required proof-of-work cost.
        target_cost: RequiredStampCost,
        /// CPU work the receiver authorizes for a 32-byte stamp.
        budget: PowBudget,
    },
}

impl fmt::Debug for StampPolicy<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRequired => formatter.write_str("NotRequired"),
            Self::IssuedTickets(tickets) => formatter
                .debug_struct("IssuedTickets")
                .field("ticket_count", &tickets.len())
                .finish(),
            Self::ProofOfWork {
                target_cost,
                budget,
            } => formatter
                .debug_struct("ProofOfWork")
                .field("target_cost", target_cost)
                .field("budget", budget)
                .finish(),
            Self::IssuedTicketsOrProofOfWork {
                tickets,
                target_cost,
                budget,
            } => formatter
                .debug_struct("IssuedTicketsOrProofOfWork")
                .field("ticket_count", &tickets.len())
                .field("target_cost", target_cost)
                .field("budget", budget)
                .finish(),
        }
    }
}

/// Stamp kind, inferred from the stamp's width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampKind {
    /// 16-byte ticket-derived stamp.
    Ticket,
    /// 32-byte proof-of-work stamp.
    ProofOfWork,
}

/// How a message satisfied the receiver's stamp policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StampAdmission {
    /// No stamp was required and none was attached.
    NotRequired,
    /// No stamp was required; the attached stamp was not checked.
    NotRequiredStampIgnored,
    /// The stamp derives from a ticket the receiver issued.
    IssuedTicket,
    /// The proof-of-work stamp met the required cost.
    ProofOfWork {
        /// Required cost.
        target_cost: RequiredStampCost,
        /// Leading zero bits of the digest.
        value: u16,
    },
}

/// A message that passed signature verification and the receiver's stamp policy.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ValidatedMessage<'a> {
    message: MessageView<'a>,
    admission: StampAdmission,
}

impl<'a> ValidatedMessage<'a> {
    /// The authenticated message.
    pub const fn message(self) -> MessageView<'a> {
        self.message
    }

    /// How the stamp policy was satisfied.
    pub const fn stamp_admission(self) -> StampAdmission {
        self.admission
    }
}

impl fmt::Debug for ValidatedMessage<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ValidatedMessage")
            .field("message", &self.message)
            .field("stamp_admission", &self.admission)
            .finish()
    }
}

/// Why a verified message failed the receiver's stamp policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StampPolicyError {
    /// The message was parsed without a carrier, so its destination is unchecked.
    #[error("message destination was not checked against a receiving destination")]
    DestinationUnchecked,
    /// A stamp is required and the payload has no fifth item.
    #[error("required stamp is missing")]
    MissingStamp,
    /// A stamp is required and the fifth item is not 16 or 32 bytes of binary.
    #[error("stamp is neither a 16-byte ticket stamp nor a 32-byte proof-of-work stamp")]
    UnrecognizedStamp,
    /// The stamp's width selects a kind the policy does not accept.
    #[error("expected a {expected:?} stamp, found a {actual:?} stamp")]
    WrongStampKind {
        expected: StampKind,
        actual: StampKind,
    },
    /// The stamp was checked and does not satisfy the policy.
    #[error("{kind:?} stamp does not satisfy the policy")]
    Rejected { kind: StampKind },
    /// The stamp could not be checked within the policy's budget.
    #[error(transparent)]
    Validation(#[from] StampError),
}

enum RecognizedStamp<'a> {
    Ticket(&'a [u8; TICKET_LENGTH]),
    ProofOfWork(&'a [u8; crate::layout::POW_STAMP_LENGTH]),
}

impl RecognizedStamp<'_> {
    const fn kind(&self) -> StampKind {
        match self {
            Self::Ticket(_) => StampKind::Ticket,
            Self::ProofOfWork(_) => StampKind::ProofOfWork,
        }
    }
}

impl<'a> SignatureVerifiedMessage<'a> {
    /// Apply the receiver's stamp policy.
    pub fn apply_stamp_policy(
        self,
        policy: StampPolicy<'_>,
    ) -> Result<ValidatedMessage<'a>, StampPolicyError> {
        let message = self.message();
        match message.destination_binding() {
            DestinationBinding::Receiving => {}
            DestinationBinding::Unchecked => return Err(StampPolicyError::DestinationUnchecked),
        }
        let stamp = message.payload().stamp();
        let message_id = message.message_id();
        let admission = match policy {
            StampPolicy::NotRequired => match stamp {
                None => StampAdmission::NotRequired,
                Some(_) => StampAdmission::NotRequiredStampIgnored,
            },
            StampPolicy::IssuedTickets(tickets) => match recognized(stamp)? {
                RecognizedStamp::Ticket(stamp) => check_tickets(stamp, &message_id, tickets)?,
                other @ RecognizedStamp::ProofOfWork(_) => {
                    return Err(StampPolicyError::WrongStampKind {
                        expected: StampKind::Ticket,
                        actual: other.kind(),
                    })
                }
            },
            StampPolicy::ProofOfWork {
                target_cost,
                budget,
            } => match recognized(stamp)? {
                RecognizedStamp::ProofOfWork(stamp) => {
                    check_proof_of_work(stamp, &message_id, target_cost, budget)?
                }
                other @ RecognizedStamp::Ticket(_) => {
                    return Err(StampPolicyError::WrongStampKind {
                        expected: StampKind::ProofOfWork,
                        actual: other.kind(),
                    })
                }
            },
            StampPolicy::IssuedTicketsOrProofOfWork {
                tickets,
                target_cost,
                budget,
            } => match recognized(stamp)? {
                RecognizedStamp::Ticket(stamp) => check_tickets(stamp, &message_id, tickets)?,
                RecognizedStamp::ProofOfWork(stamp) => {
                    check_proof_of_work(stamp, &message_id, target_cost, budget)?
                }
            },
        };
        Ok(ValidatedMessage { message, admission })
    }
}

fn recognized(stamp: Option<StampView<'_>>) -> Result<RecognizedStamp<'_>, StampPolicyError> {
    match stamp {
        None => Err(StampPolicyError::MissingStamp),
        Some(StampView::Unrecognized(_)) => Err(StampPolicyError::UnrecognizedStamp),
        Some(StampView::Ticket(stamp)) => Ok(RecognizedStamp::Ticket(stamp)),
        Some(StampView::ProofOfWork(stamp)) => Ok(RecognizedStamp::ProofOfWork(stamp)),
    }
}

fn check_tickets(
    stamp: &[u8; TICKET_LENGTH],
    message_id: &LxmfMessageId,
    tickets: &[[u8; TICKET_LENGTH]],
) -> Result<StampAdmission, StampPolicyError> {
    let mut matched = 0_u8;
    for ticket in tickets {
        matched |= u8::from(ticket_stamp_matches(stamp, message_id, ticket));
    }
    if matched == 0 {
        return Err(StampPolicyError::Rejected {
            kind: StampKind::Ticket,
        });
    }
    Ok(StampAdmission::IssuedTicket)
}

fn check_proof_of_work(
    stamp: &[u8; crate::layout::POW_STAMP_LENGTH],
    message_id: &LxmfMessageId,
    target_cost: RequiredStampCost,
    budget: PowBudget,
) -> Result<StampAdmission, StampPolicyError> {
    match validate_pow_stamp(stamp, message_id, target_cost, budget)? {
        StampValidation::MeetsCost { value } => {
            Ok(StampAdmission::ProofOfWork { target_cost, value })
        }
        StampValidation::BelowCost { .. } => Err(StampPolicyError::Rejected {
            kind: StampKind::ProofOfWork,
        }),
    }
}

//! The signed contact card in the enrollment destination's announce data.
//! Signing belongs to the identity's key lease in `prns-identities`; this
//! module only keeps the published card in step with the identity's name.
use super::*;
use prns_core::routing::announce::emit::AnnounceAppDataBytes;
use prns_host_runtime::owner::SessionError;

/// What the card shows. The local label is never published.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CardName {
    /// The identity publishes no name, so it announces no card.
    Hidden,
    Shown(core::PublishedName),
}
impl CardName {
    pub fn of(metadata: &core::Metadata) -> Self {
        match metadata.published_name().map(core::PublishedName::new) {
            Some(Ok(name)) => Self::Shown(name),
            Some(Err(_)) | None => Self::Hidden,
        }
    }
}

/// First wait after the host refused the update for lack of capacity.
const PUBLISH_FIRST_WAIT: Duration = Duration::from_millis(50);
/// Longest wait between attempts.
const PUBLISH_MAX_WAIT: Duration = Duration::from_secs(2);
/// How long the host may stay busy before publication fails.
const PUBLISH_DEADLINE: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Advertisement {
    /// The name from the identity's metadata, once it is bound.
    pub name: Option<CardName>,
    pub installed: Option<CardName>,
    pub task: Option<Publication>,
}

pub(super) struct Publication {
    name: CardName,
    pub task: Task,
    current: Arc<AtomicBool>,
    published: Arc<AtomicBool>,
}
impl Publication {
    pub fn supersede(&self) {
        self.current.store(false, Ordering::Release);
    }
}

impl Advertisement {
    pub fn current(&self) -> bool {
        self.name.is_some() && self.name == self.installed && self.task.is_none()
    }
}

/// The card for the identity's published name. No published name, or one
/// the card format cannot carry, gives empty announce data: messaging still
/// works and no name is truncated or invented.
pub(super) fn card(entry: &Resources) -> Result<Vec<u8>, GroupDriverError> {
    let key = entry.key.as_ref().ok_or(GroupDriverError::MissingOwner)?;
    let identity = entry.identity.ok_or(GroupDriverError::MissingOwner)?;
    if key.material().identity_hash().as_bytes() != identity.public_hash.as_bytes() {
        return Err(GroupDriverError::WrongOwner);
    }
    let name = match entry.contact.name.ok_or(GroupDriverError::MissingOwner)? {
        CardName::Hidden => return Ok(Vec::new()),
        CardName::Shown(name) => name,
    };
    if prns_identities::contact_card::validate_name(name.as_str()).is_err() {
        return Ok(Vec::new());
    }
    key.contact_card(
        transport::contact_card::enrollment_service_name_hash(),
        name.as_str(),
    )
    .map_err(GroupDriverError::Contact)
}

async fn publish(
    scope: HostServiceScope,
    destination: prns_core::wire::DestinationHash,
    app_data: AnnounceAppDataBytes,
    key: CatalogKeyLease,
    dispatch: DispatchLease,
    current: Arc<AtomicBool>,
    published: Arc<AtomicBool>,
) -> Result<(), EffectFailure> {
    let _key = key;
    let deadline = tokio::time::Instant::now() + PUBLISH_DEADLINE;
    let mut wait = PUBLISH_FIRST_WAIT;
    loop {
        if !dispatch.is_open() || !current.load(Ordering::Acquire) {
            return Ok(());
        }
        let app_data = app_data.clone();
        let current = current.clone();
        let published = published.clone();
        let result = scope
            .protocol_operation(move |handle| async move {
                if !current.load(Ordering::Acquire) {
                    return Ok(());
                }
                let result = handle
                    .set_registered_announce_app_data(
                        prns_core::engine::SetRegisteredAnnounceAppData {
                            destination,
                            app_data,
                        },
                    )
                    .await;
                if result.is_ok() {
                    published.store(true, Ordering::Release);
                }
                result
            })
            .await;
        match result {
            Ok(result) => return result.map_err(EffectFailure::AnnounceData),
            // The host admitted nothing. Keep the queued announce while sync
            // work frees capacity.
            Err(
                HostServiceScopeError::Capacity
                | HostServiceScopeError::Session(SessionError::Busy),
            ) => {
                if tokio::time::Instant::now() >= deadline {
                    return Err(EffectFailure::PublicationTimedOut);
                }
                tokio::time::sleep(wait).await;
                wait = (wait * 2).min(PUBLISH_MAX_WAIT);
            }
            Err(HostServiceScopeError::Fenced) if !dispatch.is_open() => return Ok(()),
            Err(error) => return Err(EffectFailure::Scope(error)),
        }
    }
}

impl GroupDriver {
    pub(super) fn poll_contact_publications(&mut self) {
        for entry in &mut self.owners {
            if let Some(publication) = &mut entry.contact.task {
                match publication.task.poll(&self.wake) {
                    None => continue,
                    Some(Ok(())) => {
                        if publication.published.load(Ordering::Acquire) {
                            entry.contact.installed = Some(publication.name);
                        }
                    }
                    Some(Err(error)) => {
                        entry.failure = Some(error);
                        entry.fence();
                    }
                }
                entry.contact.task = None;
            }
            if entry.contact.current()
                || !entry.opened
                || !entry.dispatch.is_open()
                || entry.quiesced
                || entry.failure.is_some()
                || !entry.ingress_ready.load(Ordering::Acquire)
            {
                continue;
            }
            let (Some(context), Some(route), Some(key), Some(name)) =
                (&self.network, &entry.route, &entry.key, entry.contact.name)
            else {
                continue;
            };
            let bytes = match card(entry) {
                Ok(bytes) => bytes,
                Err(GroupDriverError::Contact(error)) => {
                    entry.failure = Some(Arc::new(EffectFailure::Contact(error)));
                    entry.fence();
                    continue;
                }
                Err(_) => {
                    entry.failure = Some(Arc::new(EffectFailure::WrongDestination));
                    entry.fence();
                    continue;
                }
            };
            let Ok(app_data) = AnnounceAppDataBytes::from_slice(&bytes) else {
                entry.failure = Some(Arc::new(EffectFailure::CardTooLarge));
                entry.fence();
                continue;
            };
            let destination =
                prns_core::wire::DestinationHash::new(route.enrollment_destination().into_bytes());
            let current = Arc::new(AtomicBool::new(true));
            let published = Arc::new(AtomicBool::new(false));
            let task = Task::spawn(
                context,
                entry.owner,
                Effect::ContactPublication,
                publish(
                    route.scope().clone(),
                    destination,
                    app_data,
                    key.clone(),
                    entry.dispatch.clone(),
                    current.clone(),
                    published.clone(),
                ),
            );
            entry.contact.task = Some(Publication {
                name,
                task,
                current,
                published,
            });
        }
    }
}

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::io;
use std::net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6};
use std::num::NonZeroU8;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::{watch, Mutex as AsyncMutex};

pub use crate::network_device::AutoWifiDevicePolicy;
use crate::reconnect::ReconnectPolicy;
use crate::tcp::{tune, TcpClientInterface, TcpServerConnection};
use prns_core::engine::InstantMillis;
use prns_core::interfaces::local_network::is_same_subnet;
use prns_core::interfaces::wifi_auto as contract;
use prns_core::interfaces::wifi_auto::{
    DiscoveryEndpoint, DiscoveryServiceName, DiscoverySnapshot, DiscoveryTransport,
};
use prns_core::interfaces::BitrateBps;
use prns_core::interfaces::{
    ConnectionState, DiscoveryGroupApplyOutcome, DiscoveryGroupId, DiscoveryGroupSet,
    EffectiveInterfacePolicy, InterfaceDescriptor, InterfaceId, InterfaceKind, InterfaceStatus,
    TransferRates,
};
use prns_runtime::manifold::airtime::{frame_airtime_us, AirtimeLedger};
use prns_runtime::manifold::driver::TokioInterfaceStatus;
use prns_runtime::manifold::interface_seam::{Interface, InterfaceSeam};
use prns_runtime::manifold::throughput::ThroughputLedger;
use prns_runtime::runtime::{AttachedInterface, Fleet, InterfaceSupervisor};

#[cfg(all(
    feature = "wifi-auto-apple",
    any(target_os = "macos", target_os = "ios")
))]
mod apple;
mod discovery;
mod service_bridge;
pub use service_bridge::{
    PlatformServiceDiscoveryBridge, PublicationNameError, PublicationRegistrationOutcome,
    ServiceRecordRejection, ServiceRemovalOutcome, ServiceResolutionOutcome, SnapshotClearOutcome,
    TakeServiceDiscoveryError, DISCOVERY_CAPACITY, RESOLVED_CANDIDATE_INPUT_CAPACITY,
};
mod host_lan;
mod rendezvous;
use rendezvous::{
    bind_rendezvous, canonical_rendezvous_peer, rendezvous_peer_is_local, RendezvousListeners,
};
#[cfg(feature = "wifi-auto-mdns")]
mod mdns;
#[cfg(feature = "wifi-auto-mdns")]
mod publication_absence;

#[cfg(all(
    feature = "wifi-auto-apple",
    any(target_os = "macos", target_os = "ios")
))]
pub use apple::{apple_service_discovery, apple_service_discovery_managed};
pub use discovery::{
    DiscoveryLifecycleError, DiscoveryParticipation, ServiceDiscovery, ServiceDiscoveryPublisher,
    ServiceDiscoveryTask, SnapshotPublication,
};
pub use host_lan::{
    HostLanAddress, HostLanInterface, HostLanInterfaceError, HostLanInventory,
    HostLanReplaceOutcome,
};
#[cfg(feature = "wifi-auto-mdns")]
pub use mdns::{
    native_service_discovery, native_service_discovery_with_host_lan, NativeHostDiscovery,
};

const BEACON_INTERVAL: Duration = Duration::from_millis(1600);
const UNICAST_REPEER_EVERY: u32 = 3;
const RENDEZVOUS_RECONNECT: ReconnectPolicy = ReconnectPolicy::STANDARD;
const REBIND_BEACON_CYCLES: u32 = 3;
/// A full peer lane drops new datagrams rather than allowing one peer to grow process memory
/// unbounded. Keep enough slots to bridge host scheduler bursts: at depth 32, a saturated
/// loopback receiver spent most of its time dropping between peer-task turns; 128 retained the
/// offered datagram rate while remaining bounded to about 150 KiB of payload per peer.
const TOKIO_PEER_INBOUND_DEPTH: usize = 128;
/// Amortize socket readiness and supervisor selection without monopolizing the shared interface
/// driver. A half-full peer lane leaves room for two maximum drains before backpressure.
const TOKIO_DATA_BURST_MAX: usize = TOKIO_PEER_INBOUND_DEPTH / 4;
const TOKIO_DATA_YIELD_HEADROOM: usize = TOKIO_PEER_INBOUND_DEPTH / 2;
const TCP_RENDEZVOUS_ACCEPTED_CAPACITY: u8 = u8::MAX;
const UDP_PEER_CAPACITY: NonZeroU8 = contract::DEFAULT_DISCOVERY_SERVICE_CAPACITY;
type AutoWifiBrain =
    contract::FixedMultiAutoInterfaceProtocol<{ UDP_PEER_CAPACITY.get() as usize }>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InboundRoute {
    Admitted { remaining_capacity: usize },
    Backpressured,
    Ignored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DataDrainStop {
    BudgetExhausted,
    SocketEmpty,
    Backpressured,
    Unroutable,
    SocketUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DataDrainReport {
    received: usize,
    minimum_headroom: usize,
    stop: DataDrainStop,
}

impl DataDrainReport {
    const fn empty(stop: DataDrainStop) -> Self {
        Self {
            received: 0,
            minimum_headroom: usize::MAX,
            stop,
        }
    }

    fn record_route(&mut self, route: InboundRoute) -> bool {
        match route {
            InboundRoute::Admitted { remaining_capacity } => {
                self.minimum_headroom = self.minimum_headroom.min(remaining_capacity);
                if remaining_capacity == 0 {
                    self.stop = DataDrainStop::Backpressured;
                    false
                } else {
                    true
                }
            }
            InboundRoute::Backpressured => {
                self.stop = DataDrainStop::Backpressured;
                false
            }
            InboundRoute::Ignored => {
                self.stop = DataDrainStop::Unroutable;
                false
            }
        }
    }

    const fn should_yield(&self) -> bool {
        self.minimum_headroom <= TOKIO_DATA_YIELD_HEADROOM
            || matches!(self.stop, DataDrainStop::Backpressured)
    }
}

pub struct AutoWifiPeer {
    id: InterfaceId,
    socket: Arc<UdpSocket>,
    peer: SocketAddrV6,
    inbound: Receiver<std::vec::Vec<u8>>,
    policy: EffectiveInterfacePolicy,
    channel_tag: std::vec::Vec<u8>,
    status: TokioInterfaceStatus,
}

impl AutoWifiPeer {
    /// EUI-64 keeps the id stable across a peer reconnect so it rebinds its routes.
    pub fn new(
        socket: Arc<UdpSocket>,
        peer: SocketAddrV6,
        inbound: Receiver<std::vec::Vec<u8>>,
        bitrate: BitrateBps,
    ) -> Self {
        Self::with_policy(socket, peer, inbound, contract::policy_for_bitrate(bitrate))
    }

    pub fn with_policy(
        socket: Arc<UdpSocket>,
        peer: SocketAddrV6,
        inbound: Receiver<std::vec::Vec<u8>>,
        policy: EffectiveInterfacePolicy,
    ) -> Self {
        Self::with_policy_and_instance_tag(socket, peer, inbound, policy, &[])
    }

    fn with_policy_and_instance_tag(
        socket: Arc<UdpSocket>,
        peer: SocketAddrV6,
        inbound: Receiver<std::vec::Vec<u8>>,
        policy: EffectiveInterfacePolicy,
        instance_tag: &[u8],
    ) -> Self {
        let mut channel_tag = if instance_tag.is_empty() {
            std::vec::Vec::new()
        } else {
            let mut tag = (instance_tag.len() as u64).to_be_bytes().to_vec();
            tag.extend_from_slice(instance_tag);
            tag
        };
        channel_tag.extend_from_slice(&peer.ip().octets());
        channel_tag.extend_from_slice(&peer.scope_id().to_be_bytes());
        let id = InterfaceId::from_channel_tag(InterfaceKind::WifiPeer, &channel_tag);
        let status = TokioInterfaceStatus::new_unaccounted(id, ConnectionState::Connected);
        status.set_endpoint(Some(core::net::SocketAddr::V6(peer)));
        Self {
            id,
            socket,
            peer,
            inbound,
            policy,
            channel_tag,
            status,
        }
    }

    #[must_use]
    pub fn id(&self) -> InterfaceId {
        self.id
    }
    #[must_use]
    pub fn status(&self) -> TokioInterfaceStatus {
        self.status.clone()
    }
}

impl Interface for AutoWifiPeer {
    const HW_MTU: usize = contract::WIFI_HW_MTU_CAP;
    const KIND: InterfaceKind = InterfaceKind::WifiPeer;

    fn descriptor(&self) -> InterfaceDescriptor {
        contract::descriptor(self.id, self.policy)
    }

    fn channel_tag(&self) -> &[u8] {
        &self.channel_tag
    }

    async fn run<Seam: InterfaceSeam>(mut self, mut seam: Seam) {
        let mut airtime = AirtimeLedger::new();
        let mut throughput = ThroughputLedger::new();
        let started = tokio::time::Instant::now();
        loop {
            tokio::select! {
                inbound = self.inbound.recv() => {
                    let Some(frame) = inbound else { return };
                    if frame.is_empty() {
                        continue;
                    }
                    self.status.add_rx(frame.len() as u64);
                    #[cfg(feature = "tracing")]
                    tracing::debug!(
                        target: "prns_interfaces_tokio::wifi_auto",
                        "wifi-auto: peer data rx from {} len={}",
                        self.peer,
                        frame.len()
                    );
                    let now = InstantMillis(started.elapsed().as_millis() as u64);
                    throughput.record_rx(now, frame.len() as u64);
                    self.status.set_transfer_rates(throughput.rates());
                    seam.next_inbound(&frame).await;
                }
                outbound = seam.next_outbound() => {
                    if outbound.is_empty() || outbound.len() > contract::HARDWARE_MTU {
                        continue;
                    }
                    let Ok(sent) = self.socket.send_to(outbound, SocketAddr::V6(self.peer)).await
                    else {
                        #[cfg(feature = "tracing")]
                        tracing::warn!(
                            target: "prns_interfaces_tokio::wifi_auto",
                            "wifi-auto: peer data tx fail to {}",
                            self.peer
                        );
                        continue;
                    };
                    self.status.add_tx(sent as u64);
                    #[cfg(feature = "tracing")]
                    tracing::debug!(
                        target: "prns_interfaces_tokio::wifi_auto",
                        "wifi-auto: peer data tx ok to {} bytes={}",
                        self.peer,
                        sent
                    );
                    let now = InstantMillis(started.elapsed().as_millis() as u64);
                    throughput.record_tx(now, sent as u64);
                    self.status.set_transfer_rates(throughput.rates());
                    let frame_airtime = frame_airtime_us(sent, self.policy.bitrate);
                    self.status.set_airtime(airtime.record_tx(now, frame_airtime));
                }
            }
        }
    }
}

pub struct AutoWifi {
    policy: EffectiveInterfacePolicy,
    settings: AutoWifiSettings,
    status: AutoWifiStatus,
    service_discovery: Option<ServiceDiscovery>,
    rendezvous_listener: Option<TcpListener>,
    network_discovery_owner: NetworkDiscoveryOwner,
    host_lan: HostLanInventory,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkDiscoveryOwner {
    Host,
    Platform,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutoInterfaceNetworkParticipation {
    Active,
    Dormant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RendezvousClaimSchedule {
    Due,
    Waiting,
}

impl RendezvousClaimSchedule {
    fn when_unbound(
        settings: &AutoWifiSettings,
        rendezvous_listener: &Option<RendezvousListeners>,
    ) -> Self {
        match (
            settings.stock_service_discovery_enabled(),
            rendezvous_listener,
        ) {
            (true, None) => Self::Due,
            (false, _) | (true, Some(_)) => Self::Waiting,
        }
    }

    fn after_beacon(
        settings: &AutoWifiSettings,
        rendezvous_listener: &Option<RendezvousListeners>,
        rebind_schedule: RebindSchedule,
    ) -> Self {
        match (
            Self::when_unbound(settings, rendezvous_listener),
            rebind_schedule,
        ) {
            (Self::Due, RebindSchedule::Due) => Self::Due,
            (Self::Due | Self::Waiting, RebindSchedule::Waiting)
            | (Self::Waiting, RebindSchedule::Due) => Self::Waiting,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RebindSchedule {
    Due,
    Waiting,
}

impl RebindSchedule {
    fn for_beacon(beacon_cycle: u32) -> Self {
        if beacon_cycle.is_multiple_of(REBIND_BEACON_CYCLES) {
            Self::Due
        } else {
            Self::Waiting
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeeringRefresh {
    Due,
    Waiting,
}

impl PeeringRefresh {
    fn for_beacon(beacon_cycle: u32) -> Self {
        if beacon_cycle.is_multiple_of(UNICAST_REPEER_EVERY) {
            Self::Due
        } else {
            Self::Waiting
        }
    }
}

fn auto_interface_network_participation(
    settings: &AutoWifiSettings,
    discovery_participation: DiscoveryParticipation,
) -> AutoInterfaceNetworkParticipation {
    match (
        settings.stock_service_discovery_enabled(),
        discovery_participation,
    ) {
        (false, _) | (true, DiscoveryParticipation::Central) => {
            AutoInterfaceNetworkParticipation::Active
        }
        (true, DiscoveryParticipation::Inactive | DiscoveryParticipation::Satellite) => {
            AutoInterfaceNetworkParticipation::Dormant
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoWifiSettingsError {
    InvalidDiscoveryPort,
    InvalidDataPort,
    InvalidDiscoveryGroup,
}

impl std::fmt::Display for AutoWifiSettingsError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidDiscoveryPort => {
                formatter.write_str("AutoInterface discovery port must be between 1 and 65534")
            }
            Self::InvalidDataPort => {
                formatter.write_str("AutoInterface data port must be between 1 and 65535")
            }
            Self::InvalidDiscoveryGroup => formatter
                .write_str("AutoInterface discovery group must be valid UTF-8 of 1 to 32 bytes"),
        }
    }
}

impl std::error::Error for AutoWifiSettingsError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutoWifiSettings {
    instance_tag: std::vec::Vec<u8>,
    discovery_groups: DiscoveryGroupSet,
    discovery_scope: contract::DiscoveryScope,
    multicast_address_type: contract::MulticastAddressType,
    discovery_port: u16,
    data_port: u16,
    devices: AutoWifiDevicePolicy,
}

impl AutoWifiSettings {
    pub fn new(
        group_id: impl Into<std::vec::Vec<u8>>,
        discovery_scope: contract::DiscoveryScope,
        multicast_address_type: contract::MulticastAddressType,
        discovery_port: u16,
        data_port: u16,
        devices: AutoWifiDevicePolicy,
    ) -> Result<Self, AutoWifiSettingsError> {
        let group_id = group_id.into();
        let group = DiscoveryGroupId::from_bytes(&group_id)
            .map_err(|_| AutoWifiSettingsError::InvalidDiscoveryGroup)?;
        let groups = DiscoveryGroupSet::singleton(group)
            .map_err(|_| AutoWifiSettingsError::InvalidDiscoveryGroup)?;
        Self::with_discovery_groups(
            groups,
            discovery_scope,
            multicast_address_type,
            discovery_port,
            data_port,
            devices,
        )
    }

    pub fn with_discovery_groups(
        discovery_groups: DiscoveryGroupSet,
        discovery_scope: contract::DiscoveryScope,
        multicast_address_type: contract::MulticastAddressType,
        discovery_port: u16,
        data_port: u16,
        devices: AutoWifiDevicePolicy,
    ) -> Result<Self, AutoWifiSettingsError> {
        if discovery_port == 0 || discovery_port == u16::MAX {
            return Err(AutoWifiSettingsError::InvalidDiscoveryPort);
        }
        if data_port == 0 {
            return Err(AutoWifiSettingsError::InvalidDataPort);
        }
        Ok(Self {
            instance_tag: b"auto-wifi".to_vec(),
            discovery_groups,
            discovery_scope,
            multicast_address_type,
            discovery_port,
            data_port,
            devices,
        })
    }

    pub fn group_id(&self) -> &[u8] {
        self.discovery_groups
            .iter()
            .next()
            .map_or(contract::GROUP_ID, DiscoveryGroupId::as_bytes)
    }

    pub const fn discovery_groups(&self) -> &DiscoveryGroupSet {
        &self.discovery_groups
    }

    pub fn with_instance_tag(mut self, instance_tag: impl Into<std::vec::Vec<u8>>) -> Self {
        self.instance_tag = instance_tag.into();
        self
    }

    pub const fn discovery_scope(&self) -> contract::DiscoveryScope {
        self.discovery_scope
    }

    pub const fn multicast_address_type(&self) -> contract::MulticastAddressType {
        self.multicast_address_type
    }

    pub const fn discovery_port(&self) -> u16 {
        self.discovery_port
    }

    pub const fn data_port(&self) -> u16 {
        self.data_port
    }

    pub const fn devices(&self) -> &AutoWifiDevicePolicy {
        &self.devices
    }

    fn discovery_groups_multicast(&self) -> impl Iterator<Item = Ipv6Addr> + '_ {
        self.discovery_groups.iter().map(|group| {
            contract::discovery_group(
                group.as_bytes(),
                self.discovery_scope,
                self.multicast_address_type,
            )
        })
    }

    const fn reverse_discovery_port(&self) -> u16 {
        self.discovery_port + 1
    }

    pub(crate) fn stock_service_discovery_enabled(&self) -> bool {
        self.discovery_groups.contains_reticulum()
            && self.discovery_scope == contract::DiscoveryScope::Link
            && self.multicast_address_type == contract::MulticastAddressType::Temporary
            && self.discovery_port == contract::DEFAULT_DISCOVERY_PORT
            && self.data_port == contract::DEFAULT_DATA_PORT
    }
}

impl Default for AutoWifiSettings {
    fn default() -> Self {
        Self {
            instance_tag: b"auto-wifi".to_vec(),
            discovery_groups: DiscoveryGroupSet::reticulum(),
            discovery_scope: contract::DiscoveryScope::Link,
            multicast_address_type: contract::MulticastAddressType::Temporary,
            discovery_port: contract::DEFAULT_DISCOVERY_PORT,
            data_port: contract::DEFAULT_DATA_PORT,
            devices: AutoWifiDevicePolicy::default(),
        }
    }
}

impl AutoWifi {
    #[must_use]
    pub fn new() -> Self {
        Self::with_policy(contract::configured_policy(Default::default()))
    }

    #[must_use]
    pub fn with_bitrate(bitrate: BitrateBps) -> Self {
        Self::with_policy(contract::policy_for_bitrate(bitrate))
    }

    #[must_use]
    pub fn with_policy(policy: EffectiveInterfacePolicy) -> Self {
        Self::with_policy_and_settings(policy, AutoWifiSettings::default())
    }

    #[must_use]
    pub fn with_policy_and_settings(
        policy: EffectiveInterfacePolicy,
        settings: AutoWifiSettings,
    ) -> Self {
        let id = InterfaceId::from_channel_tag(InterfaceKind::AutoWifi, &settings.instance_tag);
        let discovery_groups = settings.discovery_groups;
        Self {
            policy,
            settings,
            status: AutoWifiStatus::new(id, discovery_groups),
            service_discovery: None,
            rendezvous_listener: None,
            network_discovery_owner: NetworkDiscoveryOwner::Host,
            host_lan: HostLanInventory::default(),
        }
    }

    #[must_use]
    pub fn with_host_lan_inventory(mut self, host_lan: HostLanInventory) -> Self {
        self.host_lan = host_lan;
        self
    }

    #[must_use]
    pub fn with_host_discovery(mut self, service_discovery: ServiceDiscovery) -> Self {
        self.service_discovery = Some(service_discovery);
        self
    }

    #[cfg(feature = "wifi-auto-mdns")]
    #[must_use]
    pub fn with_native_host_discovery(mut self, native_discovery: NativeHostDiscovery) -> Self {
        let (service_discovery, host_lan) = native_discovery.into_parts();
        self.service_discovery = Some(service_discovery);
        self.host_lan = host_lan;
        self.network_discovery_owner = NetworkDiscoveryOwner::Host;
        self
    }

    /// Supplies a rendezvous listener that was bound during an outer lifecycle's startup transaction.
    ///
    /// This lets applications prove the local port is owned before publishing a running state,
    /// while retaining AutoWifi's normal accept and rebind behavior afterwards.
    #[must_use]
    pub fn with_rendezvous_listener(mut self, rendezvous_listener: TcpListener) -> Self {
        self.rendezvous_listener = Some(rendezvous_listener);
        self
    }

    #[must_use]
    pub fn with_platform_discovery(mut self, service_discovery: ServiceDiscovery) -> Self {
        self.service_discovery = Some(service_discovery);
        self.network_discovery_owner = NetworkDiscoveryOwner::Platform;
        self
    }

    #[must_use]
    pub fn status(&self) -> AutoWifiStatus {
        self.status.clone()
    }
}

impl Default for AutoWifi {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone)]
pub struct AutoWifiStatus {
    shared: Arc<AutoWifiShared>,
}

struct AutoWifiShared {
    id: InterfaceId,
    enabled: watch::Sender<bool>,
    network_changes: watch::Sender<u64>,
    member_updates: watch::Sender<std::vec::Vec<TokioInterfaceStatus>>,
    discovery_groups: watch::Sender<DiscoveryGroupSet>,
    applied_discovery_groups: watch::Sender<DiscoveryGroupSettlement>,
    discovery_group_replacement: AsyncMutex<()>,
    accounting: Mutex<AutoWifiAccounting>,
    activation_errors: Mutex<ActivationErrors>,
}

#[derive(Default)]
struct ActivationErrors {
    listener: Option<io::ErrorKind>,
    datagram: Option<io::ErrorKind>,
    listener_ready: bool,
    datagram_ready: bool,
    multicast: MulticastActivation,
    no_eligible_interfaces: bool,
}

#[derive(Default)]
enum MulticastActivation {
    #[default]
    Inactive,
    Ready,
    Failed(io::ErrorKind),
}

#[derive(Clone)]
struct DiscoveryGroupSettlement {
    groups: DiscoveryGroupSet,
    outcome: DiscoveryGroupApplyOutcome,
}

#[derive(Default)]
struct CompletedTraffic {
    rx: u64,
    tx: u64,
}

struct AutoWifiAccounting {
    completed: CompletedTraffic,
    members: std::vec::Vec<TokioInterfaceStatus>,
    local_addresses: std::vec::Vec<(IpAddr, u32)>,
}

impl CompletedTraffic {
    fn retain(&mut self, member: &TokioInterfaceStatus) {
        self.rx = self.rx.saturating_add(member.rx_bytes());
        self.tx = self.tx.saturating_add(member.tx_bytes());
    }
}

impl AutoWifiStatus {
    fn new(id: InterfaceId, discovery_groups: DiscoveryGroupSet) -> Self {
        let (enabled, _) = watch::channel(true);
        let (network_changes, _) = watch::channel(0u64);
        let (member_updates, _) = watch::channel(std::vec::Vec::new());
        let (applied_discovery_groups, _) = watch::channel(DiscoveryGroupSettlement {
            groups: discovery_groups,
            outcome: DiscoveryGroupApplyOutcome::Applied,
        });
        let (discovery_groups, _) = watch::channel(discovery_groups);
        Self {
            shared: Arc::new(AutoWifiShared {
                id,
                enabled,
                network_changes,
                member_updates,
                discovery_groups,
                applied_discovery_groups,
                discovery_group_replacement: AsyncMutex::new(()),
                accounting: Mutex::new(AutoWifiAccounting {
                    completed: CompletedTraffic::default(),
                    members: std::vec::Vec::new(),
                    local_addresses: std::vec::Vec::new(),
                }),
                activation_errors: Mutex::new(ActivationErrors::default()),
            }),
        }
    }

    pub fn set_group_id(&self, group: &[u8]) -> bool {
        let Ok(group) = DiscoveryGroupId::from_bytes(group) else {
            return false;
        };
        let Ok(groups) = DiscoveryGroupSet::singleton(group) else {
            return false;
        };
        self.replace_discovery_groups(groups);
        true
    }

    /// Native network callbacks wake this existing supervisor; they never create sockets.
    pub fn network_changed(&self) {
        self.shared
            .network_changes
            .send_modify(|revision| *revision = revision.saturating_add(1));
    }

    /// Actual local socket activation failures, independent of reconnecting peers.
    pub fn activation_error(&self) -> Option<String> {
        let errors = self.shared.activation_errors.lock().ok()?;
        if let Some(error) = errors.listener {
            Some(format!(
                "Local network listener is unavailable ({error:?}). Discovery will retry."
            ))
        } else {
            errors.datagram.map(|error| format!("Local network datagram sockets are unavailable ({error:?}). Discovery will retry.")).or_else(|| match errors.multicast {
                MulticastActivation::Failed(error) => Some(format!("Local multicast discovery is unavailable ({error:?}). Bonjour and unicast can work independently. Discovery will retry.")),
                MulticastActivation::Inactive | MulticastActivation::Ready => errors.no_eligible_interfaces.then(|| "IPv6 Reticulum multicast is unavailable without an eligible IPv6 interface. Bonjour and TCP can work independently.".into()),
            })
        }
    }

    /// Local listener and datagram resources are ready, regardless of peer health.
    pub fn discovery_ready(&self) -> bool {
        self.shared
            .activation_errors
            .lock()
            .is_ok_and(|state| state.listener_ready && state.datagram_ready)
    }

    /// Host multicast discovery requires its own joined socket, independently of TCP rendezvous.
    pub fn multicast_discovery_ready(&self) -> bool {
        self.shared.activation_errors.lock().is_ok_and(|state| {
            state.datagram_ready && matches!(state.multicast, MulticastActivation::Ready)
        })
    }

    /// The TCP rendezvous lane can remain usable independently of UDP sockets.
    pub fn rendezvous_ready(&self) -> bool {
        self.shared
            .activation_errors
            .lock()
            .is_ok_and(|state| state.listener_ready)
    }

    fn set_listener_ready(&self, ready: bool) {
        if let Ok(mut state) = self.shared.activation_errors.lock() {
            state.listener_ready = ready;
        }
    }

    fn set_datagram_ready(&self, ready: bool) {
        if let Ok(mut state) = self.shared.activation_errors.lock() {
            state.datagram_ready = ready;
            if !ready {
                state.multicast = MulticastActivation::Inactive;
            }
        }
    }

    fn set_multicast_activation(&self, activation: MulticastActivation) {
        if let Ok(mut state) = self.shared.activation_errors.lock() {
            state.multicast = activation;
        }
    }

    fn set_listener_error(&self, error: Option<io::ErrorKind>) {
        if let Ok(mut errors) = self.shared.activation_errors.lock() {
            errors.listener = error;
        }
    }

    fn set_datagram_error(&self, error: Option<io::ErrorKind>) {
        if let Ok(mut errors) = self.shared.activation_errors.lock() {
            errors.datagram = error;
        }
    }

    fn set_no_eligible_interfaces(&self, unavailable: bool) {
        if let Ok(mut errors) = self.shared.activation_errors.lock() {
            errors.no_eligible_interfaces = unavailable;
        }
    }

    pub fn replace_discovery_groups(&self, groups: DiscoveryGroupSet) {
        let changed = self.shared.discovery_groups.send_if_modified(|current| {
            if current == &groups {
                return false;
            }
            *current = groups;
            true
        });
        if changed && (!self.is_enabled() || self.shared.discovery_groups.receiver_count() == 0) {
            self.acknowledge_discovery_groups(groups, DiscoveryGroupApplyOutcome::Applied);
        }
    }

    /// Requests a complete live replacement and waits until the supervisor has torn down the old
    /// discovery state and attempted to activate the new group set.
    pub async fn replace_discovery_groups_and_wait(
        &self,
        groups: DiscoveryGroupSet,
    ) -> DiscoveryGroupApplyOutcome {
        let _replacement = self.shared.discovery_group_replacement.lock().await;
        if self.discovery_groups() == groups {
            return DiscoveryGroupApplyOutcome::Unchanged;
        }
        let mut applied = self.shared.applied_discovery_groups.subscribe();
        self.replace_discovery_groups(groups);
        loop {
            let settlement = applied.borrow_and_update().clone();
            if settlement.groups == groups {
                return settlement.outcome;
            }
            if applied.changed().await.is_err() {
                return DiscoveryGroupApplyOutcome::Failed;
            }
        }
    }

    #[must_use]
    pub fn discovery_groups(&self) -> DiscoveryGroupSet {
        *self.shared.discovery_groups.borrow()
    }

    fn subscribe_group(&self) -> watch::Receiver<DiscoveryGroupSet> {
        self.shared.discovery_groups.subscribe()
    }

    fn acknowledge_discovery_groups(
        &self,
        groups: DiscoveryGroupSet,
        outcome: DiscoveryGroupApplyOutcome,
    ) {
        self.shared
            .applied_discovery_groups
            .send_replace(DiscoveryGroupSettlement { groups, outcome });
    }

    pub fn enable(&self) {
        self.update_enabled(true);
    }

    pub fn disable(&self) {
        self.update_enabled(false);
    }

    pub fn toggle_enabled(&self) {
        self.shared.enabled.send_if_modified(|current| {
            *current = !*current;
            true
        });
    }

    fn update_enabled(&self, enabled: bool) {
        self.shared.enabled.send_if_modified(|current| {
            let changed = *current != enabled;
            *current = enabled;
            changed
        });
    }

    #[must_use]
    pub fn is_enabled(&self) -> bool {
        *self.shared.enabled.borrow()
    }

    async fn wait_until_enabled(&self) {
        self.wait_for_enabled_state(true).await;
    }

    async fn wait_until_disabled(&self) {
        self.wait_for_enabled_state(false).await;
    }

    async fn wait_for_enabled_state(&self, enabled: bool) {
        let mut changed = self.shared.enabled.subscribe();
        let _ = changed.wait_for(|current| *current == enabled).await;
    }

    fn publish(&self, completed: &CompletedTraffic, members: std::vec::Vec<TokioInterfaceStatus>) {
        let members_changed = {
            let current = self.shared.member_updates.borrow();
            current.len() != members.len()
                || current
                    .iter()
                    .zip(&members)
                    .any(|(current, updated)| current.id() != updated.id())
        };
        if let Ok(mut accounting) = self.shared.accounting.lock() {
            accounting.completed.rx = completed.rx;
            accounting.completed.tx = completed.tx;
            accounting.members = members;
            if members_changed {
                self.shared
                    .member_updates
                    .send_replace(accounting.members.clone());
            }
        }
    }

    /// Subscribes to complete, deterministically ordered member-set replacements.
    #[must_use]
    pub fn subscribe_members(&self) -> watch::Receiver<std::vec::Vec<TokioInterfaceStatus>> {
        self.shared.member_updates.subscribe()
    }

    #[must_use]
    pub fn members(&self) -> std::vec::Vec<TokioInterfaceStatus> {
        match self.shared.accounting.lock() {
            Ok(accounting) => accounting.members.clone(),
            Err(_) => std::vec::Vec::new(),
        }
    }

    /// Addresses this supervisor is currently using on allowed NICs.
    #[must_use]
    pub fn local_addresses(&self) -> std::vec::Vec<(IpAddr, u32)> {
        match self.shared.accounting.lock() {
            Ok(accounting) => accounting.local_addresses.clone(),
            Err(_) => std::vec::Vec::new(),
        }
    }

    fn set_local_addresses(&self, addresses: std::vec::Vec<(IpAddr, u32)>) {
        if let Ok(mut accounting) = self.shared.accounting.lock() {
            accounting.local_addresses = addresses;
        }
    }
}

impl InterfaceStatus for AutoWifiStatus {
    fn id(&self) -> InterfaceId {
        self.shared.id
    }

    fn connection(&self) -> ConnectionState {
        if !self.is_enabled() {
            return ConnectionState::Disabled;
        }
        self.shared
            .accounting
            .lock()
            .ok()
            .and_then(|accounting| {
                accounting
                    .members
                    .iter()
                    .map(InterfaceStatus::connection)
                    .min_by_key(|state| auto_wifi_connection_rank(*state))
            })
            .unwrap_or(ConnectionState::Disconnected)
    }

    fn rx_bytes(&self) -> u64 {
        self.shared
            .accounting
            .lock()
            .map(|accounting| {
                accounting
                    .members
                    .iter()
                    .fold(accounting.completed.rx, |total, member| {
                        total.saturating_add(member.rx_bytes())
                    })
            })
            .unwrap_or(0)
    }

    fn tx_bytes(&self) -> u64 {
        self.shared
            .accounting
            .lock()
            .map(|accounting| {
                accounting
                    .members
                    .iter()
                    .fold(accounting.completed.tx, |total, member| {
                        total.saturating_add(member.tx_bytes())
                    })
            })
            .unwrap_or(0)
    }

    fn transfer_rates(&self) -> Option<TransferRates> {
        let accounting = self.shared.accounting.lock().ok()?;
        accounting
            .members
            .iter()
            .filter_map(InterfaceStatus::transfer_rates)
            .reduce(|acc, rates| TransferRates {
                rx_bps: acc.rx_bps.saturating_add(rates.rx_bps),
                tx_bps: acc.tx_bps.saturating_add(rates.tx_bps),
            })
    }
}

fn auto_wifi_connection_rank(state: ConnectionState) -> u8 {
    match state {
        ConnectionState::Connected => 0,
        ConnectionState::Degraded => 1,
        ConnectionState::Initializing => 2,
        ConnectionState::Reconnecting => 3,
        ConnectionState::Failed => 4,
        ConnectionState::Disconnected => 5,
        ConnectionState::Disabled => 6,
        ConnectionState::Unknown => 7,
    }
}

impl InterfaceSupervisor for AutoWifi {
    const KIND: InterfaceKind = InterfaceKind::AutoWifi;

    fn channel_tag(&self) -> &[u8] {
        &self.settings.instance_tag
    }

    fn policy(&self) -> EffectiveInterfacePolicy {
        self.policy
    }

    async fn run(self, fleet: Fleet) {
        // RNS AutoInterface is multi-interface: each eligible link-local NIC owns its token and peer table, and inbound datagrams demultiplex by source scope. Multicast is best-effort so rendezvous, gateway, and mDNS still run when it is unavailable.
        let AutoWifi {
            policy,
            settings,
            status,
            mut service_discovery,
            rendezvous_listener: supplied_rendezvous_listener,
            network_discovery_owner,
            host_lan,
        } = self;
        let mut nics = std::vec::Vec::new();
        let mut sockets = None;
        let prefixes = local_prefixes(&settings.devices, &host_lan);
        let mut supervisor = Supervisor {
            brains: HashMap::new(),
            members: HashMap::new(),
            gateways: HashMap::new(),
            discovered_services: DiscoveredServices::new(),
            loopback: None,
            accepted: std::vec::Vec::new(),
            prefixes,
            fleet,
            data: None,
            policy,
            settings: settings.clone(),
            status,
            completed: CompletedTraffic::default(),
            host_lan,
        };
        supervisor.publish_status();
        let mut group_rx = supervisor.status.subscribe_group();
        let mut network_changes = supervisor.status.shared.network_changes.subscribe();

        let runtime_started_at = tokio::time::Instant::now();
        let mut beacon_interval = tokio::time::interval(BEACON_INTERVAL);
        let mut beacon_cycle: u32 = 0;
        let mut discovery_buffer = [0u8; 64];
        let mut unicast_discovery_buffer = [0u8; 64];
        let mut data_buffer = [0u8; contract::HARDWARE_MTU];
        let mut rendezvous_listener = settings
            .stock_service_discovery_enabled()
            .then_some(supplied_rendezvous_listener)
            .flatten()
            .map(RendezvousListeners::Supplied);
        let mut discovery_participation = if rendezvous_listener.is_some() {
            DiscoveryParticipation::Central
        } else {
            DiscoveryParticipation::Inactive
        };
        supervisor
            .status
            .set_listener_ready(rendezvous_listener.is_some());
        let mut rendezvous_claim_schedule =
            RendezvousClaimSchedule::when_unbound(&settings, &rendezvous_listener);
        if let Some(service_discovery) = service_discovery.as_ref() {
            service_discovery.set_participation(discovery_participation);
        }
        if auto_interface_network_participation(&settings, discovery_participation)
            == AutoInterfaceNetworkParticipation::Active
        {
            match supervisor.ensure_network_active(&mut nics, &mut sockets, network_discovery_owner)
            {
                NetworkActivation::SocketUnavailable(error_kind) => {
                    crate::diagnostic_log::debug!(
                        "wifi-auto: UDP sockets unavailable ({error_kind:?}); retrying"
                    );
                }
                NetworkActivation::AlreadyActive
                | NetworkActivation::Activated
                | NetworkActivation::NoEligibleInterfaces => {}
            }
        }

        loop {
            if !supervisor.status.is_enabled() {
                discovery_participation = DiscoveryParticipation::Inactive;
                supervisor
                    .suspend_until_enabled(
                        &mut rendezvous_listener,
                        service_discovery.as_ref(),
                        &mut nics,
                        &mut sockets,
                        network_discovery_owner,
                    )
                    .await;
                rendezvous_claim_schedule = RendezvousClaimSchedule::when_unbound(
                    &supervisor.settings,
                    &rendezvous_listener,
                );
                continue;
            }
            if rendezvous_claim_schedule == RendezvousClaimSchedule::Due {
                discovery_participation = supervisor.apply_rendezvous_claim(
                    claim_local_rendezvous().await,
                    &mut rendezvous_listener,
                    &mut nics,
                    &mut sockets,
                    network_discovery_owner,
                );
                if let Some(service_discovery) = service_discovery.as_ref() {
                    service_discovery.set_participation(discovery_participation);
                }
                rendezvous_claim_schedule = RendezvousClaimSchedule::Waiting;
            }
            tokio::select! {
                changed = network_changes.changed() => {
                    if changed.is_ok() {
                        if let Some(discovery) = service_discovery.as_ref() { discovery.network_changed(); }
                        if auto_interface_network_participation(&supervisor.settings, discovery_participation) == AutoInterfaceNetworkParticipation::Active {
                            let _ = supervisor.ensure_network_active(&mut nics, &mut sockets, network_discovery_owner);
                            supervisor.reconcile_active_network(&mut nics, &mut sockets, network_discovery_owner);
                        }
                    }
                }
                changed = group_rx.changed() => {
                    if changed.is_ok() {
                        let group = *group_rx.borrow_and_update();
                        let mut outcome = DiscoveryGroupApplyOutcome::Applied;
                        if supervisor.settings.discovery_groups != group {
                            supervisor.begin_discovery_group_replacement(
                                group,
                                &mut nics,
                                &mut sockets,
                            );
                            if supervisor.settings.stock_service_discovery_enabled() {
                                if discovery_participation == DiscoveryParticipation::Central
                                    && rendezvous_listener.is_some()
                                {
                                    outcome = supervisor.activate_network_after_group_replacement(
                                        &mut nics,
                                        &mut sockets,
                                        network_discovery_owner,
                                    );
                                } else {
                                    discovery_participation = supervisor.apply_rendezvous_claim(
                                        claim_local_rendezvous().await,
                                        &mut rendezvous_listener,
                                        &mut nics,
                                        &mut sockets,
                                        network_discovery_owner,
                                    );
                                    outcome = match discovery_participation {
                                        DiscoveryParticipation::Central
                                            if sockets.is_some() || nics.is_empty() =>
                                        {
                                            DiscoveryGroupApplyOutcome::Applied
                                        }
                                        DiscoveryParticipation::Satellite => {
                                            DiscoveryGroupApplyOutcome::Applied
                                        }
                                        DiscoveryParticipation::Central
                                        | DiscoveryParticipation::Inactive => {
                                            DiscoveryGroupApplyOutcome::Failed
                                        }
                                    };
                                }
                            } else {
                                rendezvous_listener = None;
                                supervisor.status.set_listener_ready(false);
                                discovery_participation = DiscoveryParticipation::Inactive;
                                outcome = supervisor.activate_network_after_group_replacement(
                                    &mut nics,
                                    &mut sockets,
                                    network_discovery_owner,
                                );
                            }
                            if let Some(service_discovery) = service_discovery.as_ref() {
                                service_discovery.set_participation(discovery_participation);
                            }
                            rendezvous_claim_schedule = RendezvousClaimSchedule::when_unbound(
                                &supervisor.settings,
                                &rendezvous_listener,
                            );
                        }
                        supervisor.status.acknowledge_discovery_groups(group, outcome);
                    }
                }
                accepted_connection = accept_maybe(&rendezvous_listener) => {
                    supervisor.accept_rendezvous_connection(accepted_connection);
                }
                received_discovery_datagram = recv_maybe(
                    sockets
                        .as_ref()
                        .and_then(|sockets| sockets.discovery.as_ref()),
                    &mut discovery_buffer,
                ) => {
                    if let Some((received_bytes, source_address)) = received_discovery_datagram {
                        let elapsed_millis = runtime_started_at.elapsed().as_millis() as u64;
                        supervisor.ingest_beacon(
                            source_address,
                            &discovery_buffer[..received_bytes],
                            elapsed_millis,
                            BeaconChannel::Multicast,
                        );
                    }
                }
                received_unicast_datagram = recv_maybe(
                    sockets.as_ref().map(|sockets| &sockets.unicast_discovery),
                    &mut unicast_discovery_buffer,
                ) => {
                    if let Some((received_bytes, source_address)) = received_unicast_datagram {
                        let elapsed_millis = runtime_started_at.elapsed().as_millis() as u64;
                        let peering_token_reply = supervisor.ingest_beacon(
                            source_address,
                            &unicast_discovery_buffer[..received_bytes],
                            elapsed_millis,
                            BeaconChannel::Unicast,
                        );
                        send_peering_token_reply(
                            sockets.as_ref().map(|sockets| &sockets.unicast_discovery),
                            peering_token_reply,
                        ).await;
                    }
                }
                received_data_datagram = recv_maybe(
                    sockets.as_ref().map(|sockets| sockets.data.as_ref()),
                    &mut data_buffer,
                ) => {
                    if let Some((received_bytes, source_address)) = received_data_datagram {
                        let report = drain_ready_data(
                            &supervisor,
                            sockets.as_ref().map(|sockets| sockets.data.as_ref()),
                            &mut data_buffer,
                            Some((received_bytes, source_address)),
                        );
                        if report.should_yield() {
                            tokio::task::yield_now().await;
                        }
                    }
                }
                discovery_snapshot = next_discovery_snapshot(
                    service_discovery.as_mut(),
                    discovery_participation,
                ) => {
                    let elapsed_millis = runtime_started_at.elapsed().as_millis() as u64;
                    supervisor.apply_discovery_snapshot(
                        discovery_snapshot,
                        &mut service_discovery,
                        sockets.as_ref().map(|sockets| &sockets.unicast_discovery),
                        network_discovery_owner,
                        elapsed_millis,
                    ).await;
                }
                () = supervisor.status.wait_until_disabled() => continue,
                _ = beacon_interval.tick() => {
                    beacon_cycle = beacon_cycle.wrapping_add(1);
                    supervisor.run_beacon_cycle(
                        beacon_cycle,
                        &runtime_started_at,
                        discovery_participation,
                        &mut nics,
                        &mut sockets,
                        network_discovery_owner,
                    ).await;
                    let rebind_schedule = RebindSchedule::for_beacon(beacon_cycle);
                    rendezvous_claim_schedule = RendezvousClaimSchedule::after_beacon(
                        &supervisor.settings,
                        &rendezvous_listener,
                        rebind_schedule,
                    );
                }
            }
        }
    }
}

struct PeerMember {
    attached: AttachedInterface,
    inbound: Sender<std::vec::Vec<u8>>,
    status: TokioInterfaceStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ScopedPeer {
    ip_address: Ipv6Addr,
    scope_id: u32,
}

impl ScopedPeer {
    const fn from_socket_address(socket_address: SocketAddrV6) -> Self {
        Self {
            ip_address: *socket_address.ip(),
            scope_id: socket_address.scope_id(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerMemberAdmission {
    Existing,
    Available,
    AtCapacity,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeerMembership {
    Existing,
    New,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BeaconChannel {
    Multicast,
    Unicast,
}

fn peer_member_admission(
    peer_membership: PeerMembership,
    current_member_count: usize,
) -> PeerMemberAdmission {
    match peer_membership {
        PeerMembership::Existing => PeerMemberAdmission::Existing,
        PeerMembership::New if current_member_count < usize::from(UDP_PEER_CAPACITY.get()) => {
            PeerMemberAdmission::Available
        }
        PeerMembership::New => PeerMemberAdmission::AtCapacity,
    }
}

struct AttachedStatus {
    attached: AttachedInterface,
    status: TokioInterfaceStatus,
}

struct DiscoveryReconcile<'a> {
    discovery_snapshot: &'a DiscoverySnapshot,
    network_discovery_owner: NetworkDiscoveryOwner,
    local_prefixes: &'a [LocalPrefix],
    fleet: &'a Fleet,
    policy: EffectiveInterfacePolicy,
    completed_traffic: &'a mut CompletedTraffic,
    udp_peer_members: &'a std::collections::HashMap<ScopedPeer, PeerMember>,
    known_udp_peer_addresses: &'a BTreeSet<Ipv6Addr>,
}

struct DiscoveredServices {
    tcp_dials: DiscoveredTcpDials,
    udp_targets: DiscoveredUdpTargets,
}

impl DiscoveredServices {
    const fn new() -> Self {
        Self {
            tcp_dials: DiscoveredTcpDials::new(),
            udp_targets: DiscoveredUdpTargets::new(),
        }
    }

    fn reconcile(&mut self, request: DiscoveryReconcile<'_>) -> NewlyActiveUdpTargets {
        let selected_tcp_endpoints = selected_discovery_endpoints(
            request.discovery_snapshot,
            DiscoveryTransport::Tcp,
            request.network_discovery_owner,
            request.local_prefixes,
        );
        self.tcp_dials.reconcile(
            selected_tcp_endpoints.values().copied().collect(),
            request.fleet,
            request.policy,
            request.completed_traffic,
            request.udp_peer_members,
            request.known_udp_peer_addresses,
        );

        let selected_udp_endpoints = selected_discovery_endpoints(
            request.discovery_snapshot,
            DiscoveryTransport::Udp,
            request.network_discovery_owner,
            request.local_prefixes,
        );
        self.udp_targets.reconcile(selected_udp_endpoints)
    }

    fn clear(&mut self, completed_traffic: &mut CompletedTraffic) {
        self.tcp_dials.clear(completed_traffic);
        self.udp_targets.clear();
    }
}

struct DiscoveredTcpDials {
    members: BTreeMap<DiscoveryEndpoint, AttachedStatus>,
}

impl DiscoveredTcpDials {
    const fn new() -> Self {
        Self {
            members: BTreeMap::new(),
        }
    }

    fn reconcile(
        &mut self,
        desired_endpoints: BTreeSet<DiscoveryEndpoint>,
        fleet: &Fleet,
        policy: EffectiveInterfacePolicy,
        completed_traffic: &mut CompletedTraffic,
        udp_peer_members: &std::collections::HashMap<ScopedPeer, PeerMember>,
        known_udp_peer_addresses: &BTreeSet<Ipv6Addr>,
    ) {
        let removed_endpoints: std::vec::Vec<DiscoveryEndpoint> = self
            .members
            .keys()
            .filter(|endpoint| !desired_endpoints.contains(endpoint))
            .copied()
            .collect();
        for removed_endpoint in removed_endpoints {
            if let Some(removed_dial) = self.members.remove(&removed_endpoint) {
                completed_traffic.retain(&removed_dial.status);
                removed_dial.attached.teardown();
            }
        }
        for desired_endpoint in desired_endpoints {
            if self.members.contains_key(&desired_endpoint) {
                continue;
            }
            if tcp_endpoint_covered_by_udp_peer(
                desired_endpoint,
                udp_peer_members,
                known_udp_peer_addresses,
            ) {
                crate::diagnostic_log::debug!(
                    "wifi-auto: TCP dial skipped for {desired_endpoint}; UDP peer already present"
                );
                continue;
            }
            crate::diagnostic_log::debug!(
                "wifi-auto: dialing discovered service {desired_endpoint}"
            );
            let tcp_client = TcpClientInterface::with_policy(
                desired_endpoint.to_string(),
                policy,
                RENDEZVOUS_RECONNECT,
            );
            let client_status = tcp_client.status();
            let attached_client = fleet.add(tcp_client);
            self.members.insert(
                desired_endpoint,
                AttachedStatus {
                    attached: attached_client,
                    status: client_status,
                },
            );
        }
    }

    fn drop_dials_matching_udp_peer(
        &mut self,
        peer: ScopedPeer,
        completed_traffic: &mut CompletedTraffic,
    ) {
        let matching_endpoints: std::vec::Vec<DiscoveryEndpoint> = self
            .members
            .keys()
            .copied()
            .filter(|endpoint| discovery_endpoint_matches_scoped_peer(*endpoint, peer))
            .collect();
        for endpoint in matching_endpoints {
            if let Some(removed_dial) = self.members.remove(&endpoint) {
                crate::diagnostic_log::debug!(
                    "wifi-auto: tearing down TCP dial {endpoint}; UDP peer {peer:?} connected"
                );
                completed_traffic.retain(&removed_dial.status);
                removed_dial.attached.teardown();
            }
        }
    }

    fn clear(&mut self, completed_traffic: &mut CompletedTraffic) {
        for (_discovery_endpoint, removed_dial) in std::mem::take(&mut self.members) {
            completed_traffic.retain(&removed_dial.status);
            removed_dial.attached.teardown();
        }
    }
}

struct DiscoveredUdpTargets {
    by_service: BTreeMap<DiscoveryServiceName, DiscoveryEndpoint>,
}

impl DiscoveredUdpTargets {
    const fn new() -> Self {
        Self {
            by_service: BTreeMap::new(),
        }
    }

    fn reconcile(
        &mut self,
        selected_endpoints: BTreeMap<DiscoveryServiceName, DiscoveryEndpoint>,
    ) -> NewlyActiveUdpTargets {
        let previously_active = self.active_endpoints();
        self.by_service = selected_endpoints;
        let currently_active = self.active_endpoints();
        NewlyActiveUdpTargets(
            currently_active
                .difference(&previously_active)
                .copied()
                .collect(),
        )
    }

    fn active_endpoints(&self) -> BTreeSet<DiscoveryEndpoint> {
        self.by_service.values().copied().collect()
    }

    fn clear(&mut self) {
        self.by_service.clear();
    }
}

struct NewlyActiveUdpTargets(BTreeSet<DiscoveryEndpoint>);

impl NewlyActiveUdpTargets {
    fn iter(&self) -> impl Iterator<Item = DiscoveryEndpoint> + '_ {
        self.0.iter().copied()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UdpPeeringProbe {
    target: SocketAddrV6,
    peering_token: [u8; contract::PEERING_TOKEN_BYTES],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PeeringTokenReply {
    NotRequired,
    Send(UdpPeeringProbe),
}

enum UdpPeeringProbePreparation {
    Ready(UdpPeeringProbe),
    LocalInterfaceUnavailable,
    PeerAlreadyKnown,
    EndpointContractMismatch,
}

fn selected_discovery_endpoints(
    discovery_snapshot: &DiscoverySnapshot,
    transport: DiscoveryTransport,
    network_discovery_owner: NetworkDiscoveryOwner,
    local_prefixes: &[LocalPrefix],
) -> BTreeMap<DiscoveryServiceName, DiscoveryEndpoint> {
    discovery_snapshot
        .iter()
        .filter(|service_advertisement| service_advertisement.service().transport() == transport)
        .filter_map(|service_advertisement| {
            let selected_endpoint =
                service_advertisement
                    .endpoints()
                    .iter()
                    .copied()
                    .find(|discovery_endpoint| {
                        endpoint_is_eligible(
                            *discovery_endpoint,
                            network_discovery_owner,
                            local_prefixes,
                        )
                    })?;
            Some((service_advertisement.service().clone(), selected_endpoint))
        })
        .collect()
}

struct Supervisor {
    brains: HashMap<u32, AutoWifiBrain>,
    members: HashMap<ScopedPeer, PeerMember>,
    gateways: HashMap<u32, GatewayDial>,
    discovered_services: DiscoveredServices,
    loopback: Option<AttachedStatus>,
    accepted: std::vec::Vec<AttachedStatus>,
    prefixes: std::vec::Vec<LocalPrefix>,
    fleet: Fleet,
    data: Option<Arc<UdpSocket>>,
    policy: EffectiveInterfacePolicy,
    settings: AutoWifiSettings,
    status: AutoWifiStatus,
    completed: CompletedTraffic,
    host_lan: HostLanInventory,
}

struct GatewayDial {
    gateway: IpAddr,
    attached: AttachedInterface,
    status: TokioInterfaceStatus,
}

struct GatewayInventoryUnavailable;

type GatewayInventory = Result<HashMap<u32, IpAddr>, GatewayInventoryUnavailable>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkActivation {
    AlreadyActive,
    Activated,
    NoEligibleInterfaces,
    SocketUnavailable(io::ErrorKind),
}

impl Supervisor {
    fn ensure_network_active(
        &mut self,
        nics: &mut std::vec::Vec<Nic>,
        sockets: &mut Option<Sockets>,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) -> NetworkActivation {
        if let Some(_active_sockets) = sockets {
            self.status.set_datagram_ready(true);
            self.status.set_datagram_error(None);
            self.status.set_no_eligible_interfaces(false);
            return NetworkActivation::AlreadyActive;
        }
        let fresh_nics = link_local_nics(&self.settings.devices, &self.host_lan);
        if fresh_nics.is_empty() {
            self.status.set_datagram_ready(false);
            self.status.set_datagram_error(None);
            self.status.set_no_eligible_interfaces(true);
            nics.clear();
            self.prefixes = local_prefixes(&self.settings.devices, &self.host_lan);
            self.publish_local_addresses(nics);
            return NetworkActivation::NoEligibleInterfaces;
        }
        self.status.set_no_eligible_interfaces(false);
        let mut opened_sockets = match open_sockets(&self.settings) {
            Ok(opened_sockets) => opened_sockets,
            Err(socket_error) => {
                self.status.set_datagram_ready(false);
                self.status.set_datagram_error(Some(socket_error.kind()));
                *nics = fresh_nics;
                return NetworkActivation::SocketUnavailable(socket_error.kind());
            }
        };
        opened_sockets.refresh_multicast_discovery(
            &fresh_nics,
            &self.settings,
            network_discovery_owner,
            &self.status,
            discovery_socket,
        );
        *nics = fresh_nics;
        *sockets = Some(opened_sockets);
        self.status.set_datagram_ready(true);
        self.status.set_datagram_error(None);
        self.activate_network(nics, sockets.as_ref());
        if network_discovery_owner == NetworkDiscoveryOwner::Host {
            self.dial_initial_gateways(nics);
        }
        NetworkActivation::Activated
    }

    async fn suspend_until_enabled(
        &mut self,
        rendezvous_listener: &mut Option<RendezvousListeners>,
        service_discovery: Option<&ServiceDiscovery>,
        nics: &mut std::vec::Vec<Nic>,
        sockets: &mut Option<Sockets>,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) {
        *rendezvous_listener = None;
        self.status.set_listener_ready(false);
        self.status.set_datagram_ready(false);
        if let Some(service_discovery) = service_discovery {
            service_discovery.set_participation(DiscoveryParticipation::Inactive);
        }
        self.disable_members();
        drop(sockets.take());
        nics.clear();
        self.status.wait_until_enabled().await;
        if auto_interface_network_participation(&self.settings, DiscoveryParticipation::Inactive)
            == AutoInterfaceNetworkParticipation::Active
        {
            let _network_activation =
                self.ensure_network_active(nics, sockets, network_discovery_owner);
        }
    }

    fn apply_rendezvous_claim(
        &mut self,
        rendezvous_claim: RendezvousClaim,
        rendezvous_listener: &mut Option<RendezvousListeners>,
        nics: &mut std::vec::Vec<Nic>,
        sockets: &mut Option<Sockets>,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) -> DiscoveryParticipation {
        match rendezvous_claim {
            RendezvousClaim::Central(claimed_rendezvous_listener) => {
                self.status.set_listener_ready(true);
                self.status.set_listener_error(None);
                *rendezvous_listener = Some(claimed_rendezvous_listener);
                self.remove_loopback();
                if let NetworkActivation::SocketUnavailable(error_kind) =
                    self.ensure_network_active(nics, sockets, network_discovery_owner)
                {
                    crate::diagnostic_log::debug!(
                        "wifi-auto: UDP sockets unavailable ({error_kind:?}); retrying"
                    );
                }
                DiscoveryParticipation::Central
            }
            RendezvousClaim::Satellite => {
                self.status.set_listener_ready(false);
                self.status.set_datagram_ready(false);
                self.status.set_listener_error(None);
                self.status.set_datagram_error(None);
                self.status.set_no_eligible_interfaces(false);
                *rendezvous_listener = None;
                self.teardown_auto_interface_network();
                drop(sockets.take());
                nics.clear();
                self.ensure_loopback();
                self.clear_discovered_services();
                DiscoveryParticipation::Satellite
            }
            RendezvousClaim::Unavailable(error_kind) => {
                self.status.set_listener_ready(false);
                self.status.set_datagram_ready(false);
                self.status.set_listener_error(Some(error_kind));
                self.status.set_datagram_error(None);
                self.status.set_no_eligible_interfaces(false);
                *rendezvous_listener = None;
                self.teardown_auto_interface_network();
                drop(sockets.take());
                nics.clear();
                self.remove_loopback();
                self.clear_discovered_services();
                crate::diagnostic_log::debug!(
                    "wifi-auto: rendezvous listener unavailable ({error_kind:?}); retrying"
                );
                DiscoveryParticipation::Inactive
            }
        }
    }

    fn accept_rendezvous_connection(
        &mut self,
        accepted_connection: io::Result<(TcpStream, SocketAddr)>,
    ) {
        let accepted_connection = accepted_connection
            .map(|(stream, address)| (stream, canonical_rendezvous_peer(address)));
        match accepted_connection {
            Ok((tcp_stream, peer_address))
                if rendezvous_peer_is_local(peer_address, &self.prefixes) =>
            {
                if let SocketAddr::V6(peer_v6) = peer_address {
                    let peer = ScopedPeer::from_socket_address(peer_v6);
                    if self.members.contains_key(&peer)
                        || self.brains.get(&peer.scope_id).is_some_and(|brain| {
                            brain
                                .known_peer_addresses()
                                .any(|known| known == peer.ip_address)
                        })
                    {
                        crate::diagnostic_log::debug!(
                            "wifi-auto: rejecting rendezvous connection from {peer_address}; UDP peer already present"
                        );
                        return;
                    }
                }
                self.reap_accepted_rendezvous();
                if self.accepted.len() >= usize::from(TCP_RENDEZVOUS_ACCEPTED_CAPACITY) {
                    crate::diagnostic_log::debug!(
                        "wifi-auto: rejecting rendezvous connection from {peer_address}; capacity reached"
                    );
                } else {
                    tune(&tcp_stream);
                    let tcp_connection = TcpServerConnection::with_policy(
                        peer_address.to_string().into_bytes(),
                        tcp_stream,
                        self.policy,
                    );
                    let connection_status = tcp_connection.status();
                    connection_status.set_endpoint(Some(peer_address));
                    let attached_connection = self.fleet.add(tcp_connection);
                    self.accepted.push(AttachedStatus {
                        attached: attached_connection,
                        status: connection_status,
                    });
                    self.publish_status();
                }
            }
            Ok(_) | Err(_) => {}
        }
    }

    async fn apply_discovery_snapshot(
        &mut self,
        discovery_snapshot: Result<DiscoverySnapshot, discovery::DiscoverySnapshotError>,
        service_discovery: &mut Option<ServiceDiscovery>,
        unicast_discovery_socket: Option<&UdpSocket>,
        network_discovery_owner: NetworkDiscoveryOwner,
        now_ms: u64,
    ) {
        match discovery_snapshot {
            Ok(discovery_snapshot) => {
                self.refresh_known_peers_from_discovery_snapshot(&discovery_snapshot, now_ms);
                let newly_active_udp_targets =
                    self.reconcile_discovery(&discovery_snapshot, network_discovery_owner);
                let probes = self.prepare_udp_peering_probes(newly_active_udp_targets.iter());
                send_udp_peering_probes(unicast_discovery_socket, probes).await;
            }
            Err(discovery::DiscoverySnapshotError::PublisherClosed) => {
                *service_discovery = None;
                self.clear_discovered_services();
            }
        }
    }

    fn refresh_known_peers_from_discovery_snapshot(
        &mut self,
        discovery_snapshot: &DiscoverySnapshot,
        now_ms: u64,
    ) {
        for advertisement in discovery_snapshot.iter() {
            for endpoint in advertisement.endpoints() {
                if endpoint.transport() != DiscoveryTransport::Udp {
                    continue;
                }
                let SocketAddr::V6(v6) = endpoint.socket_addr() else {
                    continue;
                };
                let Some(brain) = self.brains.get_mut(&v6.scope_id()) else {
                    continue;
                };
                let _ = brain.refresh_known_peer(*v6.ip(), now_ms);
            }
        }
    }

    async fn run_beacon_cycle(
        &mut self,
        beacon_cycle: u32,
        runtime_started_at: &tokio::time::Instant,
        discovery_participation: DiscoveryParticipation,
        nics: &mut std::vec::Vec<Nic>,
        sockets: &mut Option<Sockets>,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) {
        let rebind_schedule = RebindSchedule::for_beacon(beacon_cycle);
        self.recover_network_for_beacon(
            rebind_schedule,
            discovery_participation,
            nics,
            sockets,
            network_discovery_owner,
        )
        .await;
        self.send_periodic_peering(sockets.as_ref(), PeeringRefresh::for_beacon(beacon_cycle))
            .await;
        let elapsed_millis = runtime_started_at.elapsed().as_millis() as u64;
        self.reconcile_network_for_beacon(rebind_schedule, nics, sockets, network_discovery_owner);
        self.retire_stale(elapsed_millis);
        self.publish_status();
    }

    async fn recover_network_for_beacon(
        &mut self,
        rebind_schedule: RebindSchedule,
        discovery_participation: DiscoveryParticipation,
        nics: &mut std::vec::Vec<Nic>,
        sockets: &mut Option<Sockets>,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) {
        if let (None, AutoInterfaceNetworkParticipation::Active, RebindSchedule::Due) = (
            sockets.as_ref(),
            auto_interface_network_participation(&self.settings, discovery_participation),
            rebind_schedule,
        ) {
            match self.ensure_network_active(nics, sockets, network_discovery_owner) {
                NetworkActivation::Activated => {
                    let active_udp_targets =
                        self.discovered_services.udp_targets.active_endpoints();
                    let probes = self.prepare_udp_peering_probes(active_udp_targets);
                    send_udp_peering_probes(
                        sockets.as_ref().map(|sockets| &sockets.unicast_discovery),
                        probes,
                    )
                    .await;
                }
                NetworkActivation::SocketUnavailable(error_kind) => {
                    crate::diagnostic_log::debug!(
                        "wifi-auto: UDP sockets unavailable ({error_kind:?}); retrying"
                    );
                }
                NetworkActivation::AlreadyActive | NetworkActivation::NoEligibleInterfaces => {}
            }
        }
    }

    async fn send_periodic_peering(
        &self,
        sockets: Option<&Sockets>,
        peering_refresh: PeeringRefresh,
    ) {
        if let Some(sockets) = sockets {
            for (&interface_index, auto_interface_protocol) in &self.brains {
                for (_, group, peering_token) in auto_interface_protocol.lanes() {
                    if let Some(multicast_discovery_socket) = sockets.discovery.as_ref() {
                        let multicast = contract::discovery_group(
                            group.as_bytes(),
                            self.settings.discovery_scope,
                            self.settings.multicast_address_type,
                        );
                        let _ = multicast_discovery_socket
                            .send_to(
                                peering_token.as_bytes(),
                                scoped(multicast, self.settings.discovery_port, interface_index),
                            )
                            .await;
                    }
                }
                if peering_refresh == PeeringRefresh::Due {
                    let known_peers: std::vec::Vec<_> =
                        auto_interface_protocol.known_peer_addresses().collect();
                    crate::diagnostic_log::debug!(
                        "wifi-auto: unicast peering refresh cycle ifindex={interface_index} known_peers={}",
                        known_peers.len()
                    );
                    for peer_address in known_peers {
                        let target = scoped(
                            peer_address,
                            self.settings.reverse_discovery_port(),
                            interface_index,
                        );
                        for (_, _, peering_token) in auto_interface_protocol.lanes() {
                            match sockets
                                .unicast_discovery
                                .send_to(peering_token.as_bytes(), target)
                                .await
                            {
                                Ok(bytes) => crate::diagnostic_log::debug!(
                                    "wifi-auto: unicast peering tx ok to {target} bytes={bytes}"
                                ),
                                Err(error) => crate::diagnostic_log::warn!(
                                    "wifi-auto: unicast peering tx fail to {target}: {error}"
                                ),
                            }
                        }
                    }
                }
            }
            if peering_refresh == PeeringRefresh::Due {
                let active_udp_targets = self.discovered_services.udp_targets.active_endpoints();
                let probes = self.prepare_udp_peering_probes(active_udp_targets);
                send_udp_peering_probes(Some(&sockets.unicast_discovery), probes).await;
            }
        }
    }

    fn reconcile_network_for_beacon(
        &mut self,
        rebind_schedule: RebindSchedule,
        nics: &mut std::vec::Vec<Nic>,
        sockets: &mut Option<Sockets>,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) {
        if sockets.is_some() && rebind_schedule == RebindSchedule::Due {
            self.reconcile_active_network(nics, sockets, network_discovery_owner);
        }
    }

    fn reconcile_active_network(
        &mut self,
        nics: &mut std::vec::Vec<Nic>,
        sockets: &mut Option<Sockets>,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) {
        let topology_changed = self.reconcile_nics(
            sockets
                .as_ref()
                .and_then(|sockets| sockets.discovery.as_ref()),
            nics,
            network_discovery_owner,
        );
        if nics.is_empty() {
            self.deactivate_network();
            drop(sockets.take());
        } else if let Some(sockets) = sockets {
            if topology_changed && network_discovery_owner == NetworkDiscoveryOwner::Host {
                // A retained socket may no longer have any successful current membership.
                // Reopen only this lane; working unicast and Bonjour resources remain owned.
                sockets.discovery = None;
                self.status
                    .set_multicast_activation(MulticastActivation::Inactive);
            }
            sockets.refresh_multicast_discovery(
                nics,
                &self.settings,
                network_discovery_owner,
                &self.status,
                discovery_socket,
            );
        }
    }

    fn begin_discovery_group_replacement(
        &mut self,
        discovery_groups: DiscoveryGroupSet,
        nics: &mut std::vec::Vec<Nic>,
        sockets: &mut Option<Sockets>,
    ) {
        if self.settings.discovery_groups == discovery_groups {
            return;
        }
        self.settings.discovery_groups = discovery_groups;
        self.disable_members();
        drop(sockets.take());
        nics.clear();
    }

    fn activate_network_after_group_replacement(
        &mut self,
        nics: &mut std::vec::Vec<Nic>,
        sockets: &mut Option<Sockets>,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) -> DiscoveryGroupApplyOutcome {
        match self.ensure_network_active(nics, sockets, network_discovery_owner) {
            NetworkActivation::AlreadyActive
            | NetworkActivation::Activated
            | NetworkActivation::NoEligibleInterfaces => DiscoveryGroupApplyOutcome::Applied,
            NetworkActivation::SocketUnavailable(error_kind) => {
                crate::diagnostic_log::debug!(
                    "wifi-auto: replacement UDP sockets unavailable ({error_kind:?}); retrying"
                );
                DiscoveryGroupApplyOutcome::Failed
            }
        }
    }

    fn activate_network(&mut self, nics: &[Nic], sockets: Option<&Sockets>) {
        self.brains = if sockets.is_some() {
            nics.iter()
                .map(|nic| {
                    (
                        nic.index,
                        AutoWifiBrain::from_link_local(
                            nic.link_local,
                            &self.settings.discovery_groups,
                        ),
                    )
                })
                .collect()
        } else {
            HashMap::new()
        };
        self.data = sockets.map(|sockets| sockets.data.clone());
        self.prefixes = local_prefixes(&self.settings.devices, &self.host_lan);
        self.publish_local_addresses(nics);
    }

    fn deactivate_network(&mut self) {
        self.status.set_datagram_ready(false);
        self.brains.clear();
        self.data = None;
        // Bonjour TCP eligibility depends on current local subnets, even when
        // IPv6 link-local UDP discovery cannot activate on this connection.
        self.prefixes = local_prefixes(&self.settings.devices, &self.host_lan);
        self.publish_local_addresses(&[]);
    }

    fn publish_local_addresses(&self, nics: &[Nic]) {
        self.status
            .set_local_addresses(supervisor_local_addresses(&self.prefixes, nics));
    }

    fn teardown_auto_interface_network(&mut self) {
        self.status.set_datagram_ready(false);
        for (_peer_address, member) in self.members.drain() {
            self.completed.retain(&member.status);
            member.attached.teardown();
        }
        for (_interface_index, gateway) in self.gateways.drain() {
            self.completed.retain(&gateway.status);
            gateway.attached.teardown();
        }
        self.deactivate_network();
    }

    fn ingest_beacon(
        &mut self,
        src: SocketAddr,
        bytes: &[u8],
        now_ms: u64,
        beacon_channel: BeaconChannel,
    ) -> PeeringTokenReply {
        let SocketAddr::V6(v6) = src else {
            return PeeringTokenReply::NotRequired;
        };
        let scope = v6.scope_id();
        let peer = ScopedPeer::from_socket_address(v6);
        let member_admission = self.peer_member_admission(peer);
        if member_admission == PeerMemberAdmission::AtCapacity {
            if matches!(beacon_channel, BeaconChannel::Unicast) {
                crate::diagnostic_log::debug!(
                    "wifi-auto: unicast peering rx dropped {}%{} reason=member_capacity",
                    v6.ip(),
                    scope
                );
            }
            return PeeringTokenReply::NotRequired;
        }
        let Some(brain) = self.brains.get_mut(&scope) else {
            if matches!(beacon_channel, BeaconChannel::Unicast) {
                crate::diagnostic_log::debug!(
                    "wifi-auto: unicast peering rx dropped {}%{} reason=no_brain_for_scope",
                    v6.ip(),
                    scope
                );
            }
            return PeeringTokenReply::NotRequired;
        };
        let observation = brain.observe_discovery_datagram(*v6.ip(), bytes, now_ms);
        let contract::GroupBeaconObservation::AuthenticatedPeer {
            address,
            peer_observation,
            lane,
        } = observation
        else {
            if matches!(beacon_channel, BeaconChannel::Unicast) {
                crate::diagnostic_log::debug!(
                    "wifi-auto: unicast peering rx rejected {}%{} observation={observation:?} len={}",
                    v6.ip(),
                    scope,
                    bytes.len()
                );
            }
            return PeeringTokenReply::NotRequired;
        };
        if matches!(beacon_channel, BeaconChannel::Unicast) {
            crate::diagnostic_log::debug!(
                "wifi-auto: unicast peering rx ok {address}%{scope} observation={peer_observation:?} members={}",
                self.members.len()
            );
        }
        if peer_observation == contract::PeerObservation::TableFull {
            return PeeringTokenReply::NotRequired;
        }
        let Some(peering_token) = brain.peering_token(lane).map(|token| *token.as_bytes()) else {
            return PeeringTokenReply::NotRequired;
        };
        if member_admission == PeerMemberAdmission::Available {
            self.spawn_member(ScopedPeer {
                ip_address: address,
                scope_id: scope,
            });
        }
        match (beacon_channel, peer_observation) {
            (BeaconChannel::Unicast, contract::PeerObservation::NewlyDiscovered) => {
                PeeringTokenReply::Send(UdpPeeringProbe {
                    target: SocketAddrV6::new(
                        address,
                        self.settings.reverse_discovery_port(),
                        0,
                        scope,
                    ),
                    peering_token,
                })
            }
            (
                BeaconChannel::Multicast | BeaconChannel::Unicast,
                contract::PeerObservation::Refreshed | contract::PeerObservation::TableFull,
            )
            | (BeaconChannel::Multicast, contract::PeerObservation::NewlyDiscovered) => {
                PeeringTokenReply::NotRequired
            }
        }
    }

    fn peer_member_admission(&self, peer: ScopedPeer) -> PeerMemberAdmission {
        let peer_membership = match self.members.get(&peer) {
            Some(_existing_member) => PeerMembership::Existing,
            None => PeerMembership::New,
        };
        peer_member_admission(peer_membership, self.members.len())
    }

    fn spawn_member(&mut self, peer_address: ScopedPeer) {
        let Some(data) = self.data.clone() else {
            return;
        };
        if self.members.contains_key(&peer_address) {
            return;
        }
        let (inbound_tx, inbound_rx) = mpsc::channel(TOKIO_PEER_INBOUND_DEPTH);
        let peer = SocketAddrV6::new(
            peer_address.ip_address,
            self.settings.data_port,
            0,
            peer_address.scope_id,
        );
        let member = AutoWifiPeer::with_policy_and_instance_tag(
            data,
            peer,
            inbound_rx,
            self.policy,
            &self.settings.instance_tag,
        );
        let status = member.status();
        let attached = self.fleet.add(member);
        crate::diagnostic_log::debug!(
            "wifi-auto: peer {}%{} discovered",
            peer_address.ip_address,
            peer_address.scope_id
        );
        self.members.insert(
            peer_address,
            PeerMember {
                attached,
                inbound: inbound_tx,
                status,
            },
        );
        self.discovered_services
            .tcp_dials
            .drop_dials_matching_udp_peer(peer_address, &mut self.completed);
        self.publish_status();
    }

    fn publish_status(&mut self) {
        self.reap_accepted_rendezvous();
        let mut statuses: std::vec::Vec<TokioInterfaceStatus> = self
            .members
            .values()
            .map(|member| member.status.clone())
            .collect();
        statuses.extend(self.gateways.values().map(|dial| dial.status.clone()));
        statuses.extend(self.accepted.iter().map(|member| member.status.clone()));
        statuses.extend(
            self.discovered_services
                .tcp_dials
                .members
                .values()
                .map(|dial| dial.status.clone()),
        );
        statuses.extend(self.loopback.iter().map(|dial| dial.status.clone()));
        statuses.sort_by_key(InterfaceStatus::id);
        self.status.publish(&self.completed, statuses);
    }

    fn disable_members(&mut self) {
        self.teardown_auto_interface_network();
        self.discovered_services.clear(&mut self.completed);
        self.remove_loopback();
        for member in self.accepted.drain(..) {
            self.completed.retain(&member.status);
            member.attached.teardown();
        }
        self.status.publish(&self.completed, std::vec::Vec::new());
    }

    fn reconcile_discovery(
        &mut self,
        discovery_snapshot: &DiscoverySnapshot,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) -> NewlyActiveUdpTargets {
        let known_udp_peer_addresses = self
            .brains
            .values()
            .flat_map(|brain| brain.known_peer_addresses())
            .collect::<BTreeSet<_>>();
        let newly_active_udp_targets = self.discovered_services.reconcile(DiscoveryReconcile {
            discovery_snapshot,
            network_discovery_owner,
            local_prefixes: &self.prefixes,
            fleet: &self.fleet,
            policy: self.policy,
            completed_traffic: &mut self.completed,
            udp_peer_members: &self.members,
            known_udp_peer_addresses: &known_udp_peer_addresses,
        });
        self.publish_status();
        newly_active_udp_targets
    }

    fn prepare_udp_peering_probes(
        &self,
        discovery_endpoints: impl IntoIterator<Item = DiscoveryEndpoint>,
    ) -> std::vec::Vec<UdpPeeringProbe> {
        discovery_endpoints
            .into_iter()
            .filter_map(|discovery_endpoint| {
                match self.prepare_udp_peering_probe(discovery_endpoint) {
                    UdpPeeringProbePreparation::Ready(probe) => Some(probe),
                    UdpPeeringProbePreparation::LocalInterfaceUnavailable
                    | UdpPeeringProbePreparation::PeerAlreadyKnown
                    | UdpPeeringProbePreparation::EndpointContractMismatch => None,
                }
            })
            .collect()
    }

    fn prepare_udp_peering_probe(
        &self,
        discovery_endpoint: DiscoveryEndpoint,
    ) -> UdpPeeringProbePreparation {
        if discovery_endpoint.transport() != DiscoveryTransport::Udp {
            return UdpPeeringProbePreparation::EndpointContractMismatch;
        }
        let SocketAddr::V6(target) = discovery_endpoint.socket_addr() else {
            return UdpPeeringProbePreparation::EndpointContractMismatch;
        };
        let scoped_peer = ScopedPeer::from_socket_address(target);
        if self.members.contains_key(&scoped_peer) {
            crate::diagnostic_log::debug!(
                "wifi-auto: UDP probe skipped for {discovery_endpoint}; peer member already present"
            );
            return UdpPeeringProbePreparation::PeerAlreadyKnown;
        }
        let Some(auto_interface_protocol) = self.brains.get(&target.scope_id()) else {
            crate::diagnostic_log::debug!(
                "wifi-auto: UDP probe skipped for {discovery_endpoint}; no brain for ifindex {}",
                target.scope_id()
            );
            return UdpPeeringProbePreparation::LocalInterfaceUnavailable;
        };
        if auto_interface_protocol
            .known_peer_addresses()
            .any(|peer_address| peer_address == *target.ip())
        {
            crate::diagnostic_log::debug!(
                "wifi-auto: UDP probe skipped for {discovery_endpoint}; peer already known"
            );
            return UdpPeeringProbePreparation::PeerAlreadyKnown;
        }
        crate::diagnostic_log::debug!(
            "wifi-auto: UDP probing discovered service {discovery_endpoint}"
        );
        let default_groups = DiscoveryGroupSet::reticulum();
        let Some(default_group) = default_groups.iter().next() else {
            return UdpPeeringProbePreparation::EndpointContractMismatch;
        };
        let Some(peering_token) = auto_interface_protocol.peering_token_for_group(default_group)
        else {
            return UdpPeeringProbePreparation::EndpointContractMismatch;
        };
        UdpPeeringProbePreparation::Ready(UdpPeeringProbe {
            target,
            peering_token: *peering_token.as_bytes(),
        })
    }

    fn clear_discovered_services(&mut self) {
        self.discovered_services.clear(&mut self.completed);
        self.publish_status();
    }

    fn reap_accepted_rendezvous(&mut self) {
        let mut retained = std::vec::Vec::with_capacity(self.accepted.len());
        for accepted in std::mem::take(&mut self.accepted) {
            if matches!(
                accepted.status.connection(),
                ConnectionState::Disconnected | ConnectionState::Failed | ConnectionState::Disabled
            ) {
                self.completed.retain(&accepted.status);
                accepted.attached.teardown();
            } else {
                retained.push(accepted);
            }
        }
        self.accepted = retained;
    }

    fn ensure_loopback(&mut self) {
        if self.loopback.is_some() || !self.settings.stock_service_discovery_enabled() {
            return;
        }
        let target = std::format!("127.0.0.1:{}", contract::TCP_RENDEZVOUS_PORT);
        let client =
            TcpClientInterface::with_policy(target.clone(), self.policy, RENDEZVOUS_RECONNECT);
        let status = client.status();
        let attached = self.fleet.add(client);
        self.loopback = Some(AttachedStatus { attached, status });
        self.publish_status();
    }

    fn remove_loopback(&mut self) {
        let Some(loopback) = self.loopback.take() else {
            return;
        };
        self.completed.retain(&loopback.status);
        loopback.attached.teardown();
        self.publish_status();
    }

    fn route_inbound(&self, src: SocketAddr, bytes: &[u8]) -> InboundRoute {
        if bytes.is_empty() {
            return InboundRoute::Ignored;
        }
        let SocketAddr::V6(v6) = src else {
            return InboundRoute::Ignored;
        };
        let peer = ScopedPeer::from_socket_address(v6);
        let Some(member) = self.members.get(&peer) else {
            return InboundRoute::Ignored;
        };
        match member.inbound.try_reserve() {
            Ok(permit) => {
                permit.send(bytes.to_vec());
                InboundRoute::Admitted {
                    remaining_capacity: member.inbound.capacity(),
                }
            }
            Err(tokio::sync::mpsc::error::TrySendError::Full(())) => InboundRoute::Backpressured,
            Err(tokio::sync::mpsc::error::TrySendError::Closed(())) => InboundRoute::Ignored,
        }
    }

    fn retire_stale(&mut self, now_ms: u64) {
        let pruned: usize = self
            .brains
            .values_mut()
            .map(|brain| brain.prune_stale_peers(now_ms))
            .sum();
        if pruned == 0 {
            return;
        }
        self.reap_orphaned_members();
    }

    fn reap_orphaned_members(&mut self) {
        let live: HashSet<ScopedPeer> = self
            .brains
            .iter()
            .flat_map(|(&scope_id, brain)| {
                brain
                    .known_peer_addresses()
                    .map(move |ip_address| ScopedPeer {
                        ip_address,
                        scope_id,
                    })
            })
            .collect();
        let gone: std::vec::Vec<ScopedPeer> = self
            .members
            .keys()
            .filter(|addr| !live.contains(*addr))
            .copied()
            .collect();
        if gone.is_empty() {
            return;
        }
        for peer_address in gone {
            if let Some(member) = self.members.remove(&peer_address) {
                crate::diagnostic_log::debug!(
                    "wifi-auto: peer {}%{} retired after missed beacons",
                    peer_address.ip_address,
                    peer_address.scope_id
                );
                self.completed.retain(&member.status);
                member.attached.teardown();
            }
        }
        self.publish_status();
    }

    fn dial_initial_gateways(&mut self, nics: &[Nic]) {
        let Ok(routes) = platform_gateway_inventory() else {
            return;
        };
        for nic in nics {
            self.refresh_gateway(nic.index, gateway_for(&routes, nic.index));
        }
    }

    fn refresh_gateway(&mut self, index: u32, gateway: Option<IpAddr>) {
        if !self.settings.stock_service_discovery_enabled() {
            if let Some(old) = self.gateways.remove(&index) {
                self.completed.retain(&old.status);
                old.attached.teardown();
            }
            return;
        }
        if self.gateways.get(&index).map(|dial| dial.gateway) == gateway {
            return;
        }
        if let Some(old) = self.gateways.remove(&index) {
            crate::diagnostic_log::debug!(
                "wifi-auto: gateway rendezvous removed on ifindex {index} ({})",
                old.gateway
            );
            self.completed.retain(&old.status);
            old.attached.teardown();
        }
        if let Some(gateway) = gateway {
            let target = SocketAddr::new(gateway, contract::TCP_RENDEZVOUS_PORT).to_string();
            crate::diagnostic_log::debug!(
                "wifi-auto: dialing gateway rendezvous {target} on ifindex {index}"
            );
            let client =
                TcpClientInterface::with_policy(target.clone(), self.policy, RENDEZVOUS_RECONNECT);
            let status = client.status();
            let attached = self.fleet.add(client);
            self.gateways.insert(
                index,
                GatewayDial {
                    gateway,
                    attached,
                    status,
                },
            );
        }
    }

    fn reconcile_nics(
        &mut self,
        discovery: Option<&UdpSocket>,
        nics: &mut std::vec::Vec<Nic>,
        network_discovery_owner: NetworkDiscoveryOwner,
    ) -> bool {
        let gateways = match network_discovery_owner {
            NetworkDiscoveryOwner::Host => platform_gateway_inventory(),
            NetworkDiscoveryOwner::Platform => Err(GatewayInventoryUnavailable),
        };
        let fresh = link_local_nics(&self.settings.devices, &self.host_lan);
        let topology_changed =
            fresh.len() != nics.len() || fresh.iter().any(|nic| !nics.contains(nic));
        self.status.set_no_eligible_interfaces(fresh.is_empty());
        if fresh.is_empty() {
            self.status.set_datagram_ready(false);
        }
        self.prefixes = local_prefixes(&self.settings.devices, &self.host_lan);
        self.apply_reconcile(discovery, nics, fresh, gateways);
        self.publish_local_addresses(nics);
        topology_changed
    }

    fn apply_reconcile(
        &mut self,
        discovery: Option<&UdpSocket>,
        nics: &mut std::vec::Vec<Nic>,
        fresh: std::vec::Vec<Nic>,
        gateways: GatewayInventory,
    ) {
        let plan = plan_reconcile(nics, &fresh);
        let discovery_groups: std::vec::Vec<_> =
            self.settings.discovery_groups_multicast().collect();
        for index in plan.removed {
            if let Some(discovery) = discovery {
                for discovery_group in &discovery_groups {
                    let _ = discovery.leave_multicast_v6(discovery_group, index);
                }
            }
            self.brains.remove(&index);
            if let Some(dial) = self.gateways.remove(&index) {
                self.completed.retain(&dial.status);
                dial.attached.teardown();
            }
        }
        for nic in plan.added {
            if let Some(discovery) = discovery {
                for discovery_group in &discovery_groups {
                    match discovery.join_multicast_v6(discovery_group, nic.index) {
                        Ok(()) => crate::diagnostic_log::debug!(
                            "wifi-auto: joined classic discovery group {discovery_group} on ifindex {}",
                            nic.index
                        ),
                        Err(join_error) => crate::diagnostic_log::debug!(
                            "wifi-auto: classic discovery group join failed on ifindex {}: {join_error}",
                            nic.index
                        ),
                    }
                }
            }
            self.brains.insert(
                nic.index,
                AutoWifiBrain::from_link_local(nic.link_local, &self.settings.discovery_groups),
            );
        }
        for nic in plan.rebound {
            self.brains.insert(
                nic.index,
                AutoWifiBrain::from_link_local(nic.link_local, &self.settings.discovery_groups),
            );
        }
        if let Ok(routes) = gateways {
            for nic in &fresh {
                self.refresh_gateway(nic.index, gateway_for(&routes, nic.index));
            }
        }
        self.reap_orphaned_members();
        *nics = fresh;
    }
}

#[derive(Default, PartialEq, Debug)]
struct ReconcilePlan {
    removed: std::vec::Vec<u32>,
    added: std::vec::Vec<Nic>,
    rebound: std::vec::Vec<Nic>,
}

fn plan_reconcile(current: &[Nic], fresh: &[Nic]) -> ReconcilePlan {
    let mut plan = ReconcilePlan::default();
    for old in current {
        if !fresh.iter().any(|nic| nic.index == old.index) {
            plan.removed.push(old.index);
        }
    }
    for nic in fresh {
        match current.iter().find(|old| old.index == nic.index) {
            None => plan.added.push(*nic),
            Some(old) if old.link_local != nic.link_local => plan.rebound.push(*nic),
            Some(_) => {}
        }
    }
    plan
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct Nic {
    link_local: Ipv6Addr,
    index: u32,
}

struct Sockets {
    discovery: Option<UdpSocket>,
    unicast_discovery: UdpSocket,
    data: Arc<UdpSocket>,
}

impl Sockets {
    fn refresh_multicast_discovery(
        &mut self,
        nics: &[Nic],
        settings: &AutoWifiSettings,
        owner: NetworkDiscoveryOwner,
        status: &AutoWifiStatus,
        open: impl FnOnce(&[Nic], &AutoWifiSettings) -> io::Result<UdpSocket>,
    ) {
        if owner == NetworkDiscoveryOwner::Platform {
            status.set_multicast_activation(MulticastActivation::Inactive);
            return;
        }
        if self.discovery.is_none() {
            match open(nics, settings) {
                Ok(discovery) => self.discovery = Some(discovery),
                Err(error) => {
                    status.set_multicast_activation(MulticastActivation::Failed(error.kind()));
                    return;
                }
            }
        }
        status.set_multicast_activation(MulticastActivation::Ready);
    }
}

/// The per-scope probe obtains the kernel's send-source link-local address so the beacon token matches what peers recompute from the datagram source.
fn link_local_nics(
    devices: &AutoWifiDevicePolicy,
    host_lan: &HostLanInventory,
) -> std::vec::Vec<Nic> {
    link_local_nics_with_native(devices, host_lan, || native_link_local_nics(devices))
}

fn link_local_nics_with_native(
    devices: &AutoWifiDevicePolicy,
    host_lan: &HostLanInventory,
    native: impl FnOnce() -> std::vec::Vec<Nic>,
) -> std::vec::Vec<Nic> {
    let mut nics = if host_lan.is_authoritative() {
        std::vec::Vec::new()
    } else {
        native()
    };
    let seen = nics.iter().map(|nic| nic.index).collect();
    nics.extend(host_link_local_nics(devices, host_lan, seen));
    nics
}

fn native_link_local_nics(devices: &AutoWifiDevicePolicy) -> std::vec::Vec<Nic> {
    let Ok(ifaces) = if_addrs::get_if_addrs() else {
        return std::vec::Vec::new();
    };
    let mut nics = std::vec::Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();
    for iface in ifaces {
        // Some platforms omit a NIC's link-local address from if_addrs, so the per-scope probe is authoritative and each interface is considered once by index.
        if !devices.allows(&iface.name, iface.is_loopback()) {
            continue;
        }
        let Some(index) = iface.index else { continue };
        if seen.contains(&index) {
            continue;
        }
        let Some(link_local) = link_local_for_scope(index) else {
            continue;
        };
        seen.insert(index);
        nics.push(Nic { link_local, index });
    }
    nics
}

fn host_link_local_nics(
    devices: &AutoWifiDevicePolicy,
    host_lan: &HostLanInventory,
    mut seen: HashSet<u32>,
) -> std::vec::Vec<Nic> {
    let mut nics = std::vec::Vec::new();
    for interface in host_lan.allowed_interfaces(devices) {
        let Some(link_local) = interface.link_local() else {
            continue;
        };
        if !seen.insert(interface.index()) {
            continue;
        }
        nics.push(Nic {
            link_local,
            index: interface.index(),
        });
    }
    nics
}

#[derive(Clone, Copy, PartialEq, Debug)]
struct LocalPrefix {
    addr: IpAddr,
    netmask: IpAddr,
    index: u32,
}

fn supervisor_local_addresses(
    prefixes: &[LocalPrefix],
    nics: &[Nic],
) -> std::vec::Vec<(IpAddr, u32)> {
    let mut addresses: std::vec::Vec<(IpAddr, u32)> = prefixes
        .iter()
        .filter(|prefix| !prefix.addr.is_loopback() && !prefix.addr.is_unspecified())
        .map(|prefix| (prefix.addr, prefix.index))
        .collect();
    for nic in nics {
        if !nic.link_local.is_unicast_link_local() {
            continue;
        }
        let addr = IpAddr::V6(nic.link_local);
        if !addresses
            .iter()
            .any(|(existing, index)| *existing == addr && *index == nic.index)
        {
            addresses.push((addr, nic.index));
        }
    }
    addresses.sort_by(compare_local_address);
    addresses
}

fn compare_local_address(left: &(IpAddr, u32), right: &(IpAddr, u32)) -> Ordering {
    match (left.0, right.0) {
        (IpAddr::V4(_), IpAddr::V6(_)) => Ordering::Less,
        (IpAddr::V6(_), IpAddr::V4(_)) => Ordering::Greater,
        (IpAddr::V4(a), IpAddr::V4(b)) => a.cmp(&b).then(left.1.cmp(&right.1)),
        (IpAddr::V6(a), IpAddr::V6(b)) => a.cmp(&b).then(left.1.cmp(&right.1)),
    }
}

fn local_prefixes(
    auto_wifi_device_policy: &AutoWifiDevicePolicy,
    host_lan: &HostLanInventory,
) -> std::vec::Vec<LocalPrefix> {
    local_prefixes_with_native(auto_wifi_device_policy, host_lan, || {
        native_local_prefixes(auto_wifi_device_policy)
    })
}

fn local_prefixes_with_native(
    auto_wifi_device_policy: &AutoWifiDevicePolicy,
    host_lan: &HostLanInventory,
    native: impl FnOnce() -> std::vec::Vec<LocalPrefix>,
) -> std::vec::Vec<LocalPrefix> {
    let mut prefixes = if host_lan.is_authoritative() {
        std::vec::Vec::new()
    } else {
        native()
    };
    let present: HashSet<(IpAddr, u32)> = prefixes
        .iter()
        .map(|prefix| (prefix.addr, prefix.index))
        .collect();
    for interface in host_lan.allowed_interfaces(auto_wifi_device_policy) {
        for address in interface.addresses() {
            if present.contains(&(address.addr(), interface.index())) {
                continue;
            }
            prefixes.push(LocalPrefix {
                addr: address.addr(),
                netmask: address.netmask(),
                index: interface.index(),
            });
        }
    }
    prefixes
}

fn native_local_prefixes(
    auto_wifi_device_policy: &AutoWifiDevicePolicy,
) -> std::vec::Vec<LocalPrefix> {
    match if_addrs::get_if_addrs() {
        Ok(network_interfaces) => network_interfaces
            .iter()
            .filter(|network_interface| {
                auto_wifi_device_policy
                    .allows(&network_interface.name, network_interface.is_loopback())
            })
            .map(|network_interface| match &network_interface.addr {
                if_addrs::IfAddr::V4(ipv4_address) => LocalPrefix {
                    addr: IpAddr::V4(ipv4_address.ip),
                    netmask: IpAddr::V4(ipv4_address.netmask),
                    index: network_interface.index.unwrap_or(0),
                },
                if_addrs::IfAddr::V6(ipv6_address) => LocalPrefix {
                    addr: IpAddr::V6(ipv6_address.ip),
                    netmask: IpAddr::V6(ipv6_address.netmask),
                    index: network_interface.index.unwrap_or(0),
                },
            })
            .collect(),
        Err(_) => std::vec::Vec::new(),
    }
}

fn is_local_peer(peer_address: IpAddr, local_prefixes: &[LocalPrefix]) -> bool {
    peer_address.is_loopback()
        || local_prefixes.iter().any(|local_prefix| {
            is_same_subnet(local_prefix.addr, local_prefix.netmask, peer_address)
        })
}

fn is_own_address(ip_address: IpAddr, local_prefixes: &[LocalPrefix]) -> bool {
    ip_address.is_loopback()
        || local_prefixes
            .iter()
            .any(|local_prefix| local_prefix.addr == ip_address)
}

fn endpoint_is_eligible(
    discovery_endpoint: DiscoveryEndpoint,
    network_discovery_owner: NetworkDiscoveryOwner,
    local_prefixes: &[LocalPrefix],
) -> bool {
    let socket_address = discovery_endpoint.socket_addr();
    if is_own_address(socket_address.ip(), local_prefixes) {
        return false;
    }
    if network_discovery_owner == NetworkDiscoveryOwner::Platform {
        return true;
    }
    // Link-local UDP peers are scoped to an interface: same ifindex means same link.
    // Do not also require an IPv6 prefix/netmask match — some hosts omit usable LL netmasks
    // from if_addrs, which would falsely reject mDNS-discovered LL targets.
    if let SocketAddr::V6(ipv6_socket_address) = socket_address {
        if ipv6_socket_address.ip().is_unicast_link_local() {
            let scope_id = ipv6_socket_address.scope_id();
            return scope_id != 0
                && local_prefixes
                    .iter()
                    .any(|local_prefix| local_prefix.index == scope_id);
        }
    }
    local_prefixes.iter().any(|local_prefix| {
        is_same_subnet(local_prefix.addr, local_prefix.netmask, socket_address.ip())
    })
}

fn discovery_endpoint_matches_scoped_peer(
    discovery_endpoint: DiscoveryEndpoint,
    peer: ScopedPeer,
) -> bool {
    let SocketAddr::V6(socket_address) = discovery_endpoint.socket_addr() else {
        return false;
    };
    *socket_address.ip() == peer.ip_address && socket_address.scope_id() == peer.scope_id
}

fn tcp_endpoint_covered_by_udp_peer(
    discovery_endpoint: DiscoveryEndpoint,
    udp_peer_members: &HashMap<ScopedPeer, PeerMember>,
    known_udp_peer_addresses: &BTreeSet<Ipv6Addr>,
) -> bool {
    let SocketAddr::V6(socket_address) = discovery_endpoint.socket_addr() else {
        return false;
    };
    if !socket_address.ip().is_unicast_link_local() {
        return false;
    }
    let peer = ScopedPeer::from_socket_address(socket_address);
    udp_peer_members.contains_key(&peer) || known_udp_peer_addresses.contains(&peer.ip_address)
}

fn gateway_for(routes: &HashMap<u32, IpAddr>, index: u32) -> Option<IpAddr> {
    routes.get(&index).copied()
}

#[cfg(not(target_os = "ios"))]
fn platform_gateway_inventory() -> GatewayInventory {
    Ok(netdev::get_interfaces()
        .iter()
        .filter_map(|interface| gateway_addr(interface).map(|address| (interface.index, address)))
        .collect())
}

#[cfg(target_os = "ios")]
fn platform_gateway_inventory() -> GatewayInventory {
    Err(GatewayInventoryUnavailable)
}

enum RendezvousClaim {
    Central(RendezvousListeners),
    Satellite,
    Unavailable(io::ErrorKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RendezvousBindFailure {
    Satellite,
    Unavailable(io::ErrorKind),
}

fn classify_rendezvous_bind_error(bind_error: &io::Error) -> RendezvousBindFailure {
    if bind_error.kind() == io::ErrorKind::AddrInUse {
        RendezvousBindFailure::Satellite
    } else {
        RendezvousBindFailure::Unavailable(bind_error.kind())
    }
}

async fn claim_local_rendezvous() -> RendezvousClaim {
    match bind_rendezvous(contract::TCP_RENDEZVOUS_PORT) {
        Ok(rendezvous_listener) => RendezvousClaim::Central(rendezvous_listener),
        Err(bind_error) => match classify_rendezvous_bind_error(&bind_error) {
            RendezvousBindFailure::Satellite => RendezvousClaim::Satellite,
            RendezvousBindFailure::Unavailable(error_kind) => {
                RendezvousClaim::Unavailable(error_kind)
            }
        },
    }
}

async fn accept_maybe(
    rendezvous_listener: &Option<RendezvousListeners>,
) -> io::Result<(TcpStream, SocketAddr)> {
    match rendezvous_listener {
        Some(rendezvous_listener) => rendezvous_listener.accept().await,
        None => std::future::pending().await,
    }
}

async fn recv_maybe(socket: Option<&UdpSocket>, buf: &mut [u8]) -> Option<(usize, SocketAddr)> {
    match socket {
        Some(socket) => socket.recv_from(buf).await.ok(),
        None => std::future::pending().await,
    }
}

fn drain_ready_data(
    supervisor: &Supervisor,
    socket: Option<&UdpSocket>,
    buf: &mut [u8],
    first: Option<(usize, SocketAddr)>,
) -> DataDrainReport {
    let mut report = DataDrainReport::empty(DataDrainStop::BudgetExhausted);
    if let Some((received_bytes, source_address)) = first {
        report.received = 1;
        if !report.record_route(supervisor.route_inbound(source_address, &buf[..received_bytes])) {
            return report;
        }
    }
    let Some(socket) = socket else {
        report.stop = DataDrainStop::SocketUnavailable;
        return report;
    };
    while report.received < TOKIO_DATA_BURST_MAX {
        match socket.try_recv_from(buf) {
            Ok((received_bytes, source_address)) => {
                report.received += 1;
                if !report
                    .record_route(supervisor.route_inbound(source_address, &buf[..received_bytes]))
                {
                    return report;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                report.stop = DataDrainStop::SocketEmpty;
                return report;
            }
            Err(_) => {
                report.stop = DataDrainStop::SocketUnavailable;
                return report;
            }
        }
    }
    report
}

async fn send_udp_peering_probes(
    unicast_discovery_socket: Option<&UdpSocket>,
    probes: std::vec::Vec<UdpPeeringProbe>,
) {
    let Some(unicast_discovery_socket) = unicast_discovery_socket else {
        return;
    };
    for probe in probes {
        let target = SocketAddr::V6(probe.target);
        match unicast_discovery_socket
            .send_to(&probe.peering_token, target)
            .await
        {
            Ok(bytes) => crate::diagnostic_log::debug!(
                "wifi-auto: unicast peering probe tx ok to {target} bytes={bytes}"
            ),
            Err(error) => crate::diagnostic_log::warn!(
                "wifi-auto: unicast peering probe tx fail to {target}: {error}"
            ),
        }
    }
}

async fn send_peering_token_reply(
    unicast_discovery_socket: Option<&UdpSocket>,
    peering_token_reply: PeeringTokenReply,
) {
    let (Some(unicast_discovery_socket), PeeringTokenReply::Send(reply)) =
        (unicast_discovery_socket, peering_token_reply)
    else {
        return;
    };
    let target = SocketAddr::V6(reply.target);
    match unicast_discovery_socket
        .send_to(&reply.peering_token, target)
        .await
    {
        Ok(bytes) => crate::diagnostic_log::debug!(
            "wifi-auto: unicast peering reciprocal tx ok to {target} bytes={bytes}"
        ),
        Err(error) => crate::diagnostic_log::warn!(
            "wifi-auto: unicast peering reciprocal tx fail to {target}: {error}"
        ),
    }
}

async fn next_discovery_snapshot(
    service_discovery: Option<&mut ServiceDiscovery>,
    discovery_participation: DiscoveryParticipation,
) -> Result<DiscoverySnapshot, discovery::DiscoverySnapshotError> {
    match discovery_participation {
        DiscoveryParticipation::Inactive | DiscoveryParticipation::Satellite => {
            return std::future::pending().await;
        }
        DiscoveryParticipation::Central => {}
    }
    match service_discovery {
        Some(service_discovery) => service_discovery.next_snapshot().await,
        None => std::future::pending().await,
    }
}

/// Prefer an IPv4 default gateway, then IPv6; a hosted AP with no default route is skipped.
#[cfg(not(target_os = "ios"))]
fn gateway_addr(iface: &netdev::Interface) -> Option<IpAddr> {
    let gateway = iface.gateway.as_ref()?;
    gateway
        .ipv4
        .first()
        .copied()
        .map(IpAddr::V4)
        .or_else(|| gateway.ipv6.first().copied().map(IpAddr::V6))
}

fn link_local_for_scope(index: u32) -> Option<Ipv6Addr> {
    let probe =
        std::net::UdpSocket::bind(SocketAddrV6::new(Ipv6Addr::UNSPECIFIED, 0, 0, 0)).ok()?;
    let target = SocketAddrV6::new(Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1), 9999, 0, index);
    probe.connect(SocketAddr::V6(target)).ok()?;
    let SocketAddr::V6(local) = probe.local_addr().ok()? else {
        return None;
    };
    let link_local = *local.ip();
    ((link_local.segments()[0] & 0xffc0) == 0xfe80).then_some(link_local)
}

fn open_sockets(settings: &AutoWifiSettings) -> io::Result<Sockets> {
    Ok(Sockets {
        discovery: None,
        unicast_discovery: bound_v6(settings.reverse_discovery_port())?,
        data: Arc::new(bound_v6(settings.data_port)?),
    })
}

/// Joins every eligible interface and sends with an explicit scope rather than a default multicast interface.
fn discovery_socket(nics: &[Nic], settings: &AutoWifiSettings) -> io::Result<UdpSocket> {
    let socket = reusable_socket2(settings.discovery_port)?;
    // A failed multicast join is skipped so one interface cannot take AutoWifi down on every other interface.
    let mut joined = 0usize;
    for nic in nics {
        for discovery_group in settings.discovery_groups_multicast() {
            if socket
                .join_multicast_v6(&discovery_group, nic.index)
                .is_ok()
            {
                joined = joined.saturating_add(1);
            }
        }
    }
    if joined == 0 {
        return Err(io::Error::other("no interface joined a discovery group"));
    }
    crate::diagnostic_log::debug!("wifi-auto: completed {joined} discovery-group joins");
    into_tokio(socket)
}

fn bound_v6(port: u16) -> io::Result<UdpSocket> {
    into_tokio(reusable_socket2(port)?)
}

fn reusable_socket2(port: u16) -> io::Result<Socket> {
    let socket = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_only_v6(true)?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    socket.set_reuse_port(true)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SockAddr::from(SocketAddr::V6(SocketAddrV6::new(
        Ipv6Addr::UNSPECIFIED,
        port,
        0,
        0,
    ))))?;
    Ok(socket)
}

fn into_tokio(socket: Socket) -> io::Result<UdpSocket> {
    let socket: std::net::UdpSocket = socket.into();
    socket.set_nonblocking(true)?;
    UdpSocket::from_std(socket)
}

fn scoped(addr: Ipv6Addr, port: u16, index: u32) -> SocketAddr {
    SocketAddr::V6(SocketAddrV6::new(addr, port, 0, index))
}

impl prns_core::interfaces::ReportsStatus for AutoWifi {
    fn status_view(&self) -> Option<prns_core::interfaces::StatusView> {
        let status = self.status();
        Some(std::sync::Arc::new(move || {
            std::vec![prns_core::interfaces::InterfaceVitals::of(&status)]
        }))
    }
}

impl prns_core::interfaces::ReportsStatus for AutoWifiPeer {
    fn status_view(&self) -> Option<prns_core::interfaces::StatusView> {
        let status = self.status();
        Some(std::sync::Arc::new(move || {
            std::vec![prns_core::interfaces::InterfaceVitals::of(&status)]
        }))
    }

    fn connection_view(&self) -> Option<prns_core::interfaces::ConnectionView> {
        Some(prns_core::interfaces::ConnectionView::of(self.status()))
    }
}

#[cfg(test)]
mod without_ipv6_ll_multicast;

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroU8;

    use prns_runtime::manifold::driver::{tokio_grant_lane, TokioGrantConsumer};

    const TEST_DISCOVERY_CAPACITY: NonZeroU8 = NonZeroU8::new(8).unwrap();
    const TEST_FRAME_CAP: usize = 2_048;

    fn data_report(
        received: usize,
        minimum_headroom: usize,
        stop: DataDrainStop,
    ) -> DataDrainReport {
        DataDrainReport {
            received,
            minimum_headroom,
            stop,
        }
    }

    #[test]
    fn bounded_data_drain_yields_only_under_peer_pressure() {
        assert_eq!(TOKIO_DATA_BURST_MAX, 32);
        assert_eq!(TOKIO_DATA_YIELD_HEADROOM, 64);
        assert!(!data_report(16, 112, DataDrainStop::SocketEmpty).should_yield());
        assert!(!data_report(32, 96, DataDrainStop::BudgetExhausted).should_yield());
        assert!(data_report(32, 64, DataDrainStop::BudgetExhausted).should_yield());
        assert!(data_report(1, usize::MAX, DataDrainStop::Backpressured).should_yield());
    }

    fn nic(index: u32, link_local_tail: u16) -> Nic {
        Nic {
            index,
            link_local: Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, link_local_tail),
        }
    }

    #[test]
    fn authoritative_inventory_overrides_stale_native_nics_and_prefixes() {
        let devices = AutoWifiDevicePolicy::default();
        let stale_nic = nic(17, 0x17);
        let stale_prefix = prefix([192, 168, 9, 1], [255, 255, 255, 0]);
        let augmented = HostLanInventory::new();
        assert_eq!(
            link_local_nics_with_native(&devices, &augmented, || vec![stale_nic]),
            vec![stale_nic]
        );
        assert_eq!(
            local_prefixes_with_native(&devices, &augmented, || vec![stale_prefix]),
            vec![stale_prefix]
        );

        let authoritative = HostLanInventory::authoritative();
        assert!(link_local_nics_with_native(&devices, &authoritative, || {
            panic!("authoritative connectivity must bypass stale native NIC enumeration")
        })
        .is_empty());
        assert!(local_prefixes_with_native(&devices, &authoritative, || {
            panic!("authoritative connectivity must bypass stale native prefix enumeration")
        })
        .is_empty());
        authoritative.replace(vec![HostLanInterface::new(
            "wlan0",
            7,
            vec![
                HostLanAddress::new("fe80::7".parse().unwrap(), 64).unwrap(),
                HostLanAddress::new("192.168.1.7".parse().unwrap(), 24).unwrap(),
            ],
        )
        .unwrap()]);
        assert_eq!(link_local_nics(&devices, &authoritative), vec![nic(7, 7)]);
        assert_eq!(local_prefixes(&devices, &authoritative).len(), 2);

        authoritative.replace(Vec::new());
        assert!(link_local_nics(&devices, &authoritative).is_empty());
        assert!(local_prefixes(&devices, &authoritative).is_empty());
    }

    #[test]
    fn configured_device_allow_and_ignore_lists_have_stock_precedence() {
        let default = AutoWifiDevicePolicy::default();
        assert!(!default.allows("awdl0", false));
        assert!(default.allows("en0", false));

        let configured = AutoWifiDevicePolicy::new(
            std::vec![String::from("awdl0"), String::from("en0")],
            std::vec![String::from("en0")],
        );
        assert!(configured.allows("awdl0", false));
        assert!(!configured.allows("en0", false));
        assert!(!configured.allows("wlan0", false));
        assert!(!configured.allows("awdl0", true));
    }

    #[test]
    fn platform_discovery_selects_platform_network_ownership() {
        let (service_discovery, _service_discovery_publisher) =
            ServiceDiscovery::channel(TEST_DISCOVERY_CAPACITY);
        let auto_wifi = AutoWifi::new().with_platform_discovery(service_discovery);

        auto_wifi
            .service_discovery
            .as_ref()
            .expect("platform discovery is retained");
        assert!(matches!(
            auto_wifi.network_discovery_owner,
            NetworkDiscoveryOwner::Platform
        ));
    }

    #[test]
    fn stock_satellites_are_network_dormant_while_custom_auto_interface_remains_standalone() {
        let stock_settings = AutoWifiSettings::default();
        assert_eq!(
            auto_interface_network_participation(&stock_settings, DiscoveryParticipation::Central),
            AutoInterfaceNetworkParticipation::Active
        );
        assert_eq!(
            auto_interface_network_participation(
                &stock_settings,
                DiscoveryParticipation::Satellite
            ),
            AutoInterfaceNetworkParticipation::Dormant
        );
        assert_eq!(
            auto_interface_network_participation(&stock_settings, DiscoveryParticipation::Inactive),
            AutoInterfaceNetworkParticipation::Dormant
        );

        let custom_settings = AutoWifiSettings::new(
            b"field-mesh".to_vec(),
            contract::DiscoveryScope::Site,
            contract::MulticastAddressType::Permanent,
            30_000,
            40_000,
            AutoWifiDevicePolicy::default(),
        )
        .expect("custom settings are valid");
        assert_eq!(
            auto_interface_network_participation(
                &custom_settings,
                DiscoveryParticipation::Inactive
            ),
            AutoInterfaceNetworkParticipation::Active
        );
    }

    #[test]
    fn configured_auto_interface_settings_drive_the_rns_discovery_socket() {
        let settings = AutoWifiSettings::new(
            b"field-mesh".to_vec(),
            contract::DiscoveryScope::Site,
            contract::MulticastAddressType::Permanent,
            30_000,
            40_000,
            AutoWifiDevicePolicy::default(),
        )
        .expect("ports are valid");

        assert_eq!(
            settings
                .discovery_groups_multicast()
                .next()
                .expect("default discovery group"),
            contract::discovery_group(
                b"field-mesh",
                contract::DiscoveryScope::Site,
                contract::MulticastAddressType::Permanent,
            )
        );
        assert_eq!(settings.discovery_port(), 30_000);
        assert_eq!(settings.reverse_discovery_port(), 30_001);
        assert_eq!(settings.data_port(), 40_000);
        assert!(!settings.stock_service_discovery_enabled());

        let custom_port = AutoWifiSettings::new(
            contract::GROUP_ID.to_vec(),
            contract::DiscoveryScope::Link,
            contract::MulticastAddressType::Temporary,
            30_000,
            contract::DEFAULT_DATA_PORT,
            AutoWifiDevicePolicy::default(),
        )
        .expect("ports are valid");
        assert!(AutoWifiSettings::default().stock_service_discovery_enabled());
        assert!(!custom_port.stock_service_discovery_enabled());
    }

    #[tokio::test]
    async fn configured_auto_interface_instances_cannot_collapse_into_one_runtime_identity() {
        let policy = contract::configured_policy(Default::default());
        let first_settings = AutoWifiSettings::default().with_instance_tag(b"LAN one".to_vec());
        let second_settings = AutoWifiSettings::default().with_instance_tag(b"LAN two".to_vec());
        let first = AutoWifi::with_policy_and_settings(policy, first_settings.clone());
        let second = AutoWifi::with_policy_and_settings(policy, second_settings.clone());
        assert_ne!(first.status().id(), second.status().id());

        let socket = Arc::new(UdpSocket::bind("[::1]:0").await.expect("bind peer socket"));
        let peer = SocketAddrV6::new(Ipv6Addr::LOCALHOST, 42_671, 0, 0);
        let (_, first_inbound) = mpsc::channel(1);
        let (_, second_inbound) = mpsc::channel(1);
        let first_peer = AutoWifiPeer::with_policy_and_instance_tag(
            Arc::clone(&socket),
            peer,
            first_inbound,
            policy,
            &first_settings.instance_tag,
        );
        let second_peer = AutoWifiPeer::with_policy_and_instance_tag(
            socket,
            peer,
            second_inbound,
            policy,
            &second_settings.instance_tag,
        );
        assert_ne!(first_peer.id(), second_peer.id());
    }

    #[test]
    fn auto_interface_settings_reject_ports_the_runtime_cannot_represent() {
        let settings = |discovery_port, data_port| {
            AutoWifiSettings::new(
                contract::GROUP_ID.to_vec(),
                contract::DiscoveryScope::Link,
                contract::MulticastAddressType::Temporary,
                discovery_port,
                data_port,
                AutoWifiDevicePolicy::default(),
            )
        };

        assert_eq!(
            settings(0, contract::DEFAULT_DATA_PORT),
            Err(AutoWifiSettingsError::InvalidDiscoveryPort)
        );
        assert_eq!(
            settings(u16::MAX, contract::DEFAULT_DATA_PORT),
            Err(AutoWifiSettingsError::InvalidDiscoveryPort)
        );
        assert_eq!(
            settings(contract::DEFAULT_DISCOVERY_PORT, 0),
            Err(AutoWifiSettingsError::InvalidDataPort)
        );
    }

    #[test]
    fn reconcile_plan_is_empty_when_the_nic_set_is_unchanged() {
        let current = [nic(1, 0x10), nic(2, 0x20)];
        let plan = plan_reconcile(&current, &current);
        assert_eq!(plan, ReconcilePlan::default());
    }

    #[test]
    fn reconcile_plan_adds_a_brand_new_nic() {
        let plan = plan_reconcile(&[nic(1, 0x10)], &[nic(1, 0x10), nic(2, 0x20)]);
        assert_eq!(plan.added, std::vec![nic(2, 0x20)]);
        assert!(plan.removed.is_empty());
        assert!(plan.rebound.is_empty());
    }

    #[test]
    fn reconcile_plan_removes_a_vanished_nic_by_index() {
        let plan = plan_reconcile(&[nic(1, 0x10), nic(2, 0x20)], &[nic(1, 0x10)]);
        assert_eq!(plan.removed, std::vec![2]);
        assert!(plan.added.is_empty());
        assert!(plan.rebound.is_empty());
    }

    #[test]
    fn reconcile_plan_rebinds_a_nic_whose_link_local_changed() {
        let plan = plan_reconcile(&[nic(1, 0x10)], &[nic(1, 0x99)]);
        assert_eq!(plan.rebound, std::vec![nic(1, 0x99)]);
        assert!(plan.added.is_empty());
        assert!(plan.removed.is_empty());
    }

    #[test]
    fn reconcile_plan_handles_add_remove_and_rebind_at_once() {
        let current = [nic(1, 0x10), nic(2, 0x20)];
        let fresh = [nic(2, 0x99), nic(3, 0x30)];
        let plan = plan_reconcile(&current, &fresh);
        assert_eq!(plan.removed, std::vec![1]);
        assert_eq!(plan.added, std::vec![nic(3, 0x30)]);
        assert_eq!(plan.rebound, std::vec![nic(2, 0x99)]);
    }

    #[test]
    fn reconcile_plan_drops_every_nic_when_the_link_goes_away() {
        let plan = plan_reconcile(&[nic(1, 0x10), nic(2, 0x20)], &[]);
        assert_eq!(plan.removed, std::vec![1, 2]);
        assert!(plan.added.is_empty());
        assert!(plan.rebound.is_empty());
    }

    fn prefix(addr: [u8; 4], mask: [u8; 4]) -> LocalPrefix {
        LocalPrefix {
            addr: IpAddr::V4(std::net::Ipv4Addr::new(addr[0], addr[1], addr[2], addr[3])),
            netmask: IpAddr::V4(std::net::Ipv4Addr::new(mask[0], mask[1], mask[2], mask[3])),
            index: 1,
        }
    }

    fn v4(addr: [u8; 4]) -> IpAddr {
        IpAddr::V4(std::net::Ipv4Addr::new(addr[0], addr[1], addr[2], addr[3]))
    }

    #[test]
    fn a_hotspot_client_on_our_subnet_is_a_local_peer() {
        let prefixes = [prefix([192, 168, 137, 1], [255, 255, 255, 0])];
        assert!(is_local_peer(v4([192, 168, 137, 128]), &prefixes));
    }

    #[test]
    fn a_routed_internet_peer_is_not_local() {
        let prefixes = [prefix([192, 168, 137, 1], [255, 255, 255, 0])];
        assert!(!is_local_peer(v4([8, 8, 8, 8]), &prefixes));
    }

    #[test]
    fn a_peer_on_a_different_private_subnet_is_not_local() {
        let prefixes = [prefix([192, 168, 137, 1], [255, 255, 255, 0])];
        assert!(!is_local_peer(v4([192, 168, 1, 50]), &prefixes));
    }

    #[test]
    fn loopback_is_always_local_even_with_no_prefixes() {
        assert!(is_local_peer(v4([127, 0, 0, 1]), &[]));
        assert!(is_local_peer(IpAddr::V6(Ipv6Addr::LOCALHOST), &[]));
    }

    #[test]
    fn a_peer_matches_any_one_of_several_attached_prefixes() {
        let prefixes = [
            prefix([192, 168, 137, 1], [255, 255, 255, 0]),
            prefix([10, 0, 0, 2], [255, 0, 0, 0]),
        ];
        assert!(is_local_peer(v4([10, 55, 4, 9]), &prefixes));
        assert!(!is_local_peer(v4([172, 16, 0, 1]), &prefixes));
    }

    #[test]
    fn supervisor_local_addresses_list_each_ipv4_and_ipv6_and_skip_loopback() {
        let prefixes = [
            prefix([192, 168, 1, 18], [255, 255, 255, 0]),
            LocalPrefix {
                addr: IpAddr::V6(Ipv6Addr::LOCALHOST),
                netmask: IpAddr::V6(Ipv6Addr::from([0xff; 16])),
                index: 1,
            },
            LocalPrefix {
                addr: v4([127, 0, 0, 1]),
                netmask: v4([255, 0, 0, 0]),
                index: 1,
            },
        ];
        let nics = [nic(47, 0x3321)];
        assert_eq!(
            supervisor_local_addresses(&prefixes, &nics),
            vec![
                (v4([192, 168, 1, 18]), 1),
                (IpAddr::V6(nics[0].link_local), 47),
            ]
        );
    }

    #[test]
    fn auto_wifi_status_stores_local_addresses() {
        let id = InterfaceId::from_channel_tag(InterfaceKind::AutoWifi, contract::GROUP_ID);
        let status = AutoWifiStatus::new(id, DiscoveryGroupSet::reticulum());
        status.set_local_addresses(std::vec![(v4([192, 168, 1, 18]), 47)]);
        assert_eq!(status.local_addresses(), vec![(v4([192, 168, 1, 18]), 47)]);
    }

    #[tokio::test]
    async fn group_replacement_settles_without_a_running_supervisor_and_is_idempotent() {
        let id = InterfaceId::from_channel_tag(InterfaceKind::AutoWifi, b"stable-instance");
        let status = AutoWifiStatus::new(id, DiscoveryGroupSet::reticulum());
        let replacement = DiscoveryGroupSet::try_from_slice(&[
            DiscoveryGroupId::parse("field").expect("valid group"),
            DiscoveryGroupId::parse("relay").expect("valid group"),
        ])
        .expect("valid set");

        assert_eq!(
            status.replace_discovery_groups_and_wait(replacement).await,
            DiscoveryGroupApplyOutcome::Applied
        );
        assert_eq!(status.discovery_groups(), replacement);
        assert_eq!(
            status.replace_discovery_groups_and_wait(replacement).await,
            DiscoveryGroupApplyOutcome::Unchanged
        );
        assert_eq!(status.id(), id);
    }

    #[tokio::test]
    async fn concurrent_group_replacements_settle_in_request_order() {
        fn groups(name: &str) -> DiscoveryGroupSet {
            let id = DiscoveryGroupId::parse(name).expect("valid group");
            DiscoveryGroupSet::singleton(id).expect("valid set")
        }

        let id = InterfaceId::from_channel_tag(InterfaceKind::AutoWifi, b"stable-instance");
        let status = AutoWifiStatus::new(id, DiscoveryGroupSet::reticulum());
        let mut requested = status.subscribe_group();
        let first = groups("alpha");
        let second = groups("bravo");
        let first_task = {
            let status = status.clone();
            tokio::spawn(async move { status.replace_discovery_groups_and_wait(first).await })
        };
        tokio::task::yield_now().await;
        let second_task = {
            let status = status.clone();
            tokio::spawn(async move { status.replace_discovery_groups_and_wait(second).await })
        };

        requested.changed().await.expect("first request");
        assert_eq!(*requested.borrow_and_update(), first);
        status.acknowledge_discovery_groups(first, DiscoveryGroupApplyOutcome::Applied);
        requested.changed().await.expect("second request");
        assert_eq!(*requested.borrow_and_update(), second);
        status.acknowledge_discovery_groups(second, DiscoveryGroupApplyOutcome::Applied);

        assert_eq!(
            first_task.await.expect("first task"),
            DiscoveryGroupApplyOutcome::Applied
        );
        assert_eq!(
            second_task.await.expect("second task"),
            DiscoveryGroupApplyOutcome::Applied
        );
    }

    #[tokio::test]
    async fn group_replacement_preserves_the_supervisors_exact_failure() {
        let id = InterfaceId::from_channel_tag(InterfaceKind::AutoWifi, b"stable-instance");
        let status = AutoWifiStatus::new(id, DiscoveryGroupSet::reticulum());
        let mut requested = status.subscribe_group();
        let desired =
            DiscoveryGroupSet::singleton(DiscoveryGroupId::parse("field").expect("valid group"))
                .expect("valid set");
        let replacement = {
            let status = status.clone();
            tokio::spawn(async move { status.replace_discovery_groups_and_wait(desired).await })
        };

        requested.changed().await.expect("replacement request");
        assert_eq!(*requested.borrow_and_update(), desired);
        status.acknowledge_discovery_groups(desired, DiscoveryGroupApplyOutcome::Failed);

        assert_eq!(
            replacement.await.expect("replacement task"),
            DiscoveryGroupApplyOutcome::Failed
        );
    }

    fn test_supervisor() -> (Supervisor, prns_runtime::runtime::DetachedFleet) {
        let id = InterfaceId::from_channel_tag(InterfaceKind::AutoWifi, contract::GROUP_ID);
        let settings = AutoWifiSettings::default();
        let (fleet, guard) = Fleet::detached(id);
        let data = std::net::UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).expect("bind data socket");
        data.set_nonblocking(true).expect("nonblocking");
        let supervisor = Supervisor {
            brains: HashMap::new(),
            members: HashMap::new(),
            gateways: HashMap::new(),
            discovered_services: DiscoveredServices::new(),
            loopback: None,
            accepted: std::vec::Vec::new(),
            prefixes: std::vec::Vec::new(),
            fleet,
            data: Some(Arc::new(UdpSocket::from_std(data).expect("into tokio"))),
            policy: contract::configured_policy(Default::default()),
            settings: settings.clone(),
            status: AutoWifiStatus::new(id, settings.discovery_groups),
            completed: CompletedTraffic::default(),
            host_lan: HostLanInventory::default(),
        };
        (supervisor, guard)
    }

    fn gateway_inventory<const N: usize>(routes: [(u32, IpAddr); N]) -> GatewayInventory {
        Ok(routes.into_iter().collect())
    }

    fn discovery_snapshot(service_name: &str, socket_address: SocketAddr) -> DiscoverySnapshot {
        let discovery_endpoint =
            DiscoveryEndpoint::tcp(socket_address).expect("test endpoint is valid");
        let mut service_advertisement = contract::ServiceAdvertisement::new(
            contract::DiscoveryServiceName::from_instance(
                service_name,
                contract::DiscoveryTransport::Tcp,
            )
            .expect("test service name is valid"),
        );
        let _ = service_advertisement.insert(discovery_endpoint);
        let mut discovery_snapshot = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        let _ = discovery_snapshot.insert(service_advertisement);
        discovery_snapshot
    }

    fn udp_discovery_endpoint(address_suffix: u16, scope_id: u32) -> DiscoveryEndpoint {
        DiscoveryEndpoint::udp(SocketAddr::V6(SocketAddrV6::new(
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, address_suffix),
            contract::UNICAST_DISCOVERY_PORT,
            0,
            scope_id,
        )))
        .expect("test UDP endpoint is valid")
    }

    fn service_advertisement(
        service_name: &str,
        discovery_endpoint: DiscoveryEndpoint,
    ) -> contract::ServiceAdvertisement {
        let discovery_service_name = contract::DiscoveryServiceName::from_instance(
            service_name,
            discovery_endpoint.transport(),
        )
        .expect("test service name is valid");
        let mut service_advertisement = contract::ServiceAdvertisement::new(discovery_service_name);
        service_advertisement
            .insert(discovery_endpoint)
            .expect("endpoint transport matches the service");
        service_advertisement
    }

    fn insert_advertisement(
        discovery_snapshot: &mut DiscoverySnapshot,
        service_name: &str,
        discovery_endpoint: DiscoveryEndpoint,
    ) {
        assert_eq!(
            discovery_snapshot.insert(service_advertisement(service_name, discovery_endpoint,)),
            contract::AdvertisementInsertion::Inserted
        );
    }

    #[tokio::test]
    async fn a_peer_inherits_the_auto_wifi_effective_policy() {
        let socket = Arc::new(UdpSocket::bind("[::1]:0").await.unwrap());
        let (_inbound_tx, inbound_rx) = mpsc::channel(1);
        let policy =
            contract::configured_policy(prns_core::interfaces::ConfiguredInterfacePolicy {
                mode: Some(prns_core::interfaces::InterfaceMode::Gateway),
                bitrate: Some(BitrateBps::guess(900_000_000)),
                ..prns_core::interfaces::ConfiguredInterfacePolicy::default()
            });
        let peer = AutoWifiPeer::with_policy(
            socket,
            SocketAddrV6::new(Ipv6Addr::LOCALHOST, 1, 0, 0),
            inbound_rx,
            policy,
        );

        assert_eq!(peer.descriptor(), policy.descriptor(peer.id()));
    }

    #[tokio::test]
    async fn a_disconnected_multicast_member_does_not_make_the_aggregate_live() {
        let (mut supervisor, _guard) = test_supervisor();
        let peer = ScopedPeer {
            ip_address: Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 0x867c),
            scope_id: 0,
        };

        supervisor.spawn_member(peer);
        assert_eq!(supervisor.status.connection(), ConnectionState::Connected);

        let member = supervisor.members.get(&peer).expect("peer was registered");
        member.status.set_connection(ConnectionState::Disconnected);
        supervisor.publish_status();

        assert_eq!(
            supervisor.status.connection(),
            ConnectionState::Disconnected,
            "the aggregate follows the live child state",
        );
    }

    #[tokio::test]
    async fn accepted_rendezvous_retains_its_actual_loopback_endpoint() {
        let (mut supervisor, _guard) = test_supervisor();
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("test listener");
        let client = TcpStream::connect(listener.local_addr().expect("listener address"))
            .await
            .expect("test client");
        let expected = client.local_addr().expect("client address");
        supervisor.accept_rendezvous_connection(listener.accept().await);
        assert_eq!(supervisor.accepted.len(), 1);
        assert_eq!(supervisor.accepted[0].status.endpoint(), Some(expected));
        assert!(supervisor.accepted[0]
            .status
            .endpoint()
            .unwrap()
            .ip()
            .is_loopback());
    }

    #[tokio::test]
    async fn local_activation_error_is_independent_of_peer_retry_and_clears_on_owner_change() {
        let (mut supervisor, _guard) = test_supervisor();
        let mut listener = None;
        let mut nics = Vec::new();
        let mut sockets = None;
        supervisor.apply_rendezvous_claim(
            RendezvousClaim::Unavailable(io::ErrorKind::PermissionDenied),
            &mut listener,
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Platform,
        );
        assert!(supervisor
            .status
            .activation_error()
            .unwrap()
            .contains("PermissionDenied"));
        assert!(!supervisor.status.discovery_ready());
        supervisor.apply_rendezvous_claim(
            RendezvousClaim::Satellite,
            &mut listener,
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Platform,
        );
        assert_eq!(supervisor.status.activation_error(), None);
        assert!(!supervisor.status.discovery_ready());
        supervisor.settings.devices =
            AutoWifiDevicePolicy::new(vec!["prns-validation-no-such-interface".into()], Vec::new());
        let tcp_listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("TCP-only listener");
        supervisor.apply_rendezvous_claim(
            RendezvousClaim::Central(RendezvousListeners::Supplied(tcp_listener)),
            &mut listener,
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Platform,
        );
        assert!(supervisor.status.rendezvous_ready());
        assert!(!supervisor.status.discovery_ready());
        assert!(supervisor
            .status
            .activation_error()
            .unwrap()
            .contains("IPv6 Reticulum multicast is unavailable"));
    }

    async fn multicast_test_sockets() -> Sockets {
        Sockets {
            discovery: None,
            unicast_discovery: UdpSocket::bind("[::1]:0").await.unwrap(),
            data: Arc::new(UdpSocket::bind("[::1]:0").await.unwrap()),
        }
    }

    #[tokio::test]
    async fn failed_host_multicast_retries_without_losing_rendezvous_or_unicast() {
        let (mut supervisor, _guard) = test_supervisor();
        let inventory = HostLanInventory::authoritative();
        // An impossible interface index deterministically rejects every group join.
        inventory.replace(vec![HostLanInterface::new(
            "unavailable-test-interface",
            u32::MAX,
            vec![HostLanAddress::new("fe80::7".parse().unwrap(), 64).unwrap()],
        )
        .unwrap()]);
        supervisor.host_lan = inventory;
        supervisor.status.set_listener_ready(true);
        supervisor.status.set_datagram_ready(true);
        let mut sockets = Some(multicast_test_sockets().await);
        let unicast_address = sockets
            .as_ref()
            .unwrap()
            .unicast_discovery
            .local_addr()
            .unwrap();
        let data = sockets.as_ref().unwrap().data.clone();
        let mut nics = Vec::new();

        supervisor.reconcile_network_for_beacon(
            RebindSchedule::Waiting,
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Host,
        );
        assert_eq!(supervisor.status.activation_error(), None);
        supervisor.reconcile_network_for_beacon(
            RebindSchedule::Due,
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Host,
        );
        assert!(supervisor.status.rendezvous_ready());
        assert!(supervisor.status.discovery_ready());
        assert!(!supervisor.status.multicast_discovery_ready());
        assert!(supervisor
            .status
            .activation_error()
            .unwrap()
            .contains("multicast discovery"));

        // The network-change path retries the same missing socket as the timer.
        supervisor
            .status
            .set_multicast_activation(MulticastActivation::Inactive);
        supervisor.reconcile_active_network(&mut nics, &mut sockets, NetworkDiscoveryOwner::Host);
        assert!(supervisor.status.activation_error().is_some());
        let sockets = sockets.unwrap();
        assert!(sockets.discovery.is_none());
        assert_eq!(
            sockets.unicast_discovery.local_addr().unwrap(),
            unicast_address
        );
        assert!(Arc::ptr_eq(&sockets.data, &data));
    }

    #[tokio::test]
    async fn host_multicast_recovers_without_replacing_working_unicast_sockets() {
        let (supervisor, _guard) = test_supervisor();
        supervisor.status.set_listener_ready(true);
        supervisor.status.set_datagram_ready(true);
        let mut sockets = multicast_test_sockets().await;
        let unicast_address = sockets.unicast_discovery.local_addr().unwrap();
        let data = sockets.data.clone();
        let nics = [nic(7, 7)];
        sockets.refresh_multicast_discovery(
            &nics,
            &supervisor.settings,
            NetworkDiscoveryOwner::Host,
            &supervisor.status,
            |_, _| Err(io::Error::from(io::ErrorKind::PermissionDenied)),
        );
        assert!(!supervisor.status.multicast_discovery_ready());
        assert!(supervisor.status.rendezvous_ready());

        let recovered = UdpSocket::bind("[::1]:0").await.unwrap();
        sockets.refresh_multicast_discovery(
            &nics,
            &supervisor.settings,
            NetworkDiscoveryOwner::Host,
            &supervisor.status,
            |actual_nics, _| {
                assert_eq!(actual_nics, &nics);
                Ok(recovered)
            },
        );
        assert!(supervisor.status.multicast_discovery_ready());
        assert_eq!(supervisor.status.activation_error(), None);
        assert_eq!(
            sockets.unicast_discovery.local_addr().unwrap(),
            unicast_address
        );
        assert!(Arc::ptr_eq(&sockets.data, &data));
        sockets.refresh_multicast_discovery(
            &nics,
            &supervisor.settings,
            NetworkDiscoveryOwner::Host,
            &supervisor.status,
            |_, _| panic!("a healthy multicast socket must be retained"),
        );
        // Non-stock discovery groups do not run a TCP rendezvous listener.
        supervisor.status.set_listener_ready(false);
        assert!(supervisor.status.multicast_discovery_ready());
        assert!(!supervisor.status.rendezvous_ready());
        supervisor.status.set_datagram_ready(false);
        assert!(!supervisor.status.multicast_discovery_ready());
    }

    #[tokio::test]
    async fn platform_discovery_never_opens_a_host_multicast_socket() {
        let (supervisor, _guard) = test_supervisor();
        supervisor.status.set_listener_ready(true);
        supervisor.status.set_datagram_ready(true);
        let mut sockets = multicast_test_sockets().await;
        for _ in 0..2 {
            sockets.refresh_multicast_discovery(
                &[nic(7, 7)],
                &supervisor.settings,
                NetworkDiscoveryOwner::Platform,
                &supervisor.status,
                |_, _| panic!("platform-owned discovery must never open multicast"),
            );
        }
        assert!(sockets.discovery.is_none());
        assert!(supervisor.status.rendezvous_ready());
        assert!(supervisor.status.discovery_ready());
        assert!(!supervisor.status.multicast_discovery_ready());
        assert_eq!(supervisor.status.activation_error(), None);
    }

    #[tokio::test]
    async fn changed_topology_cannot_reuse_stale_multicast_readiness() {
        let (mut supervisor, _guard) = test_supervisor();
        let inventory = HostLanInventory::authoritative();
        inventory.replace(vec![HostLanInterface::new(
            "unavailable-replacement-interface",
            u32::MAX,
            vec![HostLanAddress::new("fe80::8".parse().unwrap(), 64).unwrap()],
        )
        .unwrap()]);
        supervisor.host_lan = inventory;
        supervisor.status.set_listener_ready(true);
        supervisor.status.set_datagram_ready(true);
        let mut current = multicast_test_sockets().await;
        let unicast_address = current.unicast_discovery.local_addr().unwrap();
        let data = current.data.clone();
        let mut nics = vec![nic(7, 7)];
        let joined = UdpSocket::bind("[::1]:0").await.unwrap();
        current.refresh_multicast_discovery(
            &nics,
            &supervisor.settings,
            NetworkDiscoveryOwner::Host,
            &supervisor.status,
            |_, _| Ok(joined),
        );
        assert!(supervisor.status.multicast_discovery_ready());
        let mut sockets = Some(current);

        supervisor.reconcile_network_for_beacon(
            RebindSchedule::Due,
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Host,
        );
        assert_eq!(nics, vec![nic(u32::MAX, 8)]);
        assert!(!supervisor.status.multicast_discovery_ready());
        assert!(supervisor
            .status
            .activation_error()
            .unwrap()
            .contains("multicast discovery"));
        assert!(supervisor.status.rendezvous_ready());
        assert!(supervisor.status.discovery_ready());
        let sockets = sockets.unwrap();
        assert!(sockets.discovery.is_none());
        assert_eq!(
            sockets.unicast_discovery.local_addr().unwrap(),
            unicast_address
        );
        assert!(Arc::ptr_eq(&sockets.data, &data));
    }

    #[tokio::test]
    async fn authoritative_network_loss_retires_connected_udp_peers_and_recovers() {
        let (mut supervisor, _guard) = test_supervisor();
        let inventory = HostLanInventory::authoritative();
        let interface = HostLanInterface::new(
            "wlan0",
            7,
            vec![
                HostLanAddress::new("fe80::7".parse().unwrap(), 64).unwrap(),
                HostLanAddress::new("192.168.1.7".parse().unwrap(), 24).unwrap(),
            ],
        )
        .unwrap();
        inventory.replace(vec![interface.clone()]);
        supervisor.host_lan = inventory.clone();
        let data = supervisor.data.clone().unwrap();
        let mut sockets = Some(Sockets {
            discovery: None,
            unicast_discovery: UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await.unwrap(),
            data: data.clone(),
        });
        let mut nics = Vec::new();
        let members = supervisor.status.subscribe_members();
        supervisor.status.set_listener_ready(true);
        supervisor.reconcile_active_network(
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Platform,
        );
        assert_eq!(nics, vec![nic(7, 7)]);
        assert_eq!(
            supervisor.ensure_network_active(
                &mut nics,
                &mut sockets,
                NetworkDiscoveryOwner::Platform
            ),
            NetworkActivation::AlreadyActive
        );
        assert!(supervisor.status.discovery_ready());
        let peer = ScopedPeer {
            ip_address: "fe80::8".parse().unwrap(),
            scope_id: 7,
        };
        let peer_socket = SocketAddr::V6(SocketAddrV6::new(
            peer.ip_address,
            contract::UNICAST_DISCOVERY_PORT,
            0,
            peer.scope_id,
        ));
        let token = contract::peering_token(&peer.ip_address);
        supervisor.ingest_beacon(peer_socket, token.as_bytes(), 1, BeaconChannel::Unicast);
        assert_eq!(supervisor.members.len(), 1);
        assert_eq!(members.borrow().len(), 1);
        assert_eq!(supervisor.status.connection(), ConnectionState::Connected);
        supervisor.reconcile_active_network(
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Platform,
        );
        assert_eq!(
            supervisor.members.len(),
            1,
            "the unchanged link keeps its peer"
        );

        // This is the same reconciliation boundary used by native network
        // callbacks. A disconnected wlan0 still present in getifaddrs cannot
        // survive the authoritative empty host publication.
        inventory.replace(Vec::new());
        supervisor.reconcile_active_network(
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Platform,
        );
        assert!(nics.is_empty());
        assert!(supervisor.prefixes.is_empty());
        assert!(supervisor.brains.is_empty());
        assert!(supervisor.members.is_empty());
        assert!(members.borrow().is_empty());
        assert!(sockets.is_none());
        assert!(supervisor.data.is_none());
        assert!(!supervisor.status.discovery_ready());
        assert!(supervisor.status.local_addresses().is_empty());
        assert!(supervisor
            .status
            .activation_error()
            .unwrap()
            .contains("Bonjour and TCP can work independently"));

        inventory.replace(vec![interface]);
        supervisor.data = Some(data.clone());
        sockets = Some(Sockets {
            discovery: None,
            unicast_discovery: UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await.unwrap(),
            data,
        });
        supervisor.reconcile_active_network(
            &mut nics,
            &mut sockets,
            NetworkDiscoveryOwner::Platform,
        );
        supervisor.ensure_network_active(&mut nics, &mut sockets, NetworkDiscoveryOwner::Platform);
        supervisor.ingest_beacon(peer_socket, token.as_bytes(), 2, BeaconChannel::Unicast);
        assert_eq!(nics, vec![nic(7, 7)]);
        assert_eq!(supervisor.members.len(), 1);
        assert_eq!(members.borrow().len(), 1);
        assert!(supervisor.status.discovery_ready());
        assert_eq!(supervisor.status.activation_error(), None);
    }

    #[tokio::test]
    async fn ipv4_bonjour_eligibility_survives_missing_ipv6_udp_and_clears_on_network_loss() {
        let (mut supervisor, _guard) = test_supervisor();
        let inventory = HostLanInventory::authoritative();
        inventory.replace(vec![HostLanInterface::new(
            "wlan0",
            7,
            vec![HostLanAddress::new("192.168.1.7".parse().unwrap(), 24).unwrap()],
        )
        .unwrap()]);
        supervisor.host_lan = inventory.clone();
        let mut nics = Vec::new();
        let mut sockets = None;
        supervisor.status.set_listener_ready(true);
        assert_eq!(
            supervisor.ensure_network_active(&mut nics, &mut sockets, NetworkDiscoveryOwner::Host),
            NetworkActivation::NoEligibleInterfaces
        );
        supervisor.reconcile_active_network(&mut nics, &mut sockets, NetworkDiscoveryOwner::Host);
        assert!(nics.is_empty());
        assert!(sockets.is_none());
        assert!(!supervisor.status.discovery_ready());
        assert!(supervisor.status.rendezvous_ready());
        assert_eq!(
            supervisor.status.local_addresses(),
            vec![("192.168.1.7".parse().unwrap(), 7)]
        );
        let snapshot = discovery_snapshot("ipv4-peer", "192.168.1.8:42699".parse().unwrap());
        supervisor.reconcile_discovery(&snapshot, NetworkDiscoveryOwner::Host);
        assert_eq!(supervisor.discovered_services.tcp_dials.members.len(), 1);

        inventory.replace(Vec::new());
        supervisor.reconcile_active_network(&mut nics, &mut sockets, NetworkDiscoveryOwner::Host);
        supervisor.reconcile_discovery(&snapshot, NetworkDiscoveryOwner::Host);
        assert!(supervisor.prefixes.is_empty());
        assert!(supervisor.status.local_addresses().is_empty());
        assert!(supervisor.discovered_services.tcp_dials.members.is_empty());
    }

    #[tokio::test]
    async fn a_disconnected_rendezvous_dial_does_not_make_the_aggregate_live() {
        use std::net::Ipv4Addr;
        let (mut supervisor, _guard) = test_supervisor();
        let peer = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 77)),
            contract::TCP_RENDEZVOUS_PORT,
        );
        supervisor.prefixes = std::vec![prefix([192, 168, 1, 50], [255, 255, 255, 0])];

        supervisor.reconcile_discovery(
            &discovery_snapshot("peer", peer),
            NetworkDiscoveryOwner::Host,
        );
        let endpoint = DiscoveryEndpoint::tcp(peer).unwrap();
        let status = &supervisor
            .discovered_services
            .tcp_dials
            .members
            .get(&endpoint)
            .expect("peer was dialed")
            .status;
        status.set_connection(ConnectionState::Disconnected);
        supervisor.publish_status();

        assert_eq!(
            supervisor.status.connection(),
            ConnectionState::Disconnected,
            "an unsuccessful gateway dial remains dormant",
        );
    }

    #[tokio::test]
    async fn reconcile_applies_nic_churn_and_repoints_gateways_against_a_real_fleet() {
        let (mut supervisor, _guard) = test_supervisor();
        let discovery = UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))
            .await
            .expect("bind discovery socket");
        let mut nics = std::vec::Vec::new();

        supervisor.apply_reconcile(
            Some(&discovery),
            &mut nics,
            std::vec![nic(1, 0x10), nic(2, 0x20)],
            gateway_inventory([(1, IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 1)))]),
        );
        assert_eq!(supervisor.brains.len(), 2, "both NICs got a brain");
        assert!(supervisor.brains.contains_key(&1) && supervisor.brains.contains_key(&2));
        assert_eq!(
            supervisor.gateways.get(&1).map(|dial| dial.gateway),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(192, 168, 1, 1))),
            "the NIC with a gateway got a dial",
        );
        assert_eq!(
            supervisor.gateways.len(),
            1,
            "the gateway-less NIC dialed nothing"
        );

        supervisor.apply_reconcile(
            Some(&discovery),
            &mut nics,
            std::vec![nic(1, 0x10), nic(3, 0x30)],
            gateway_inventory([
                (1, IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1))),
                (3, IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 3))),
            ]),
        );
        assert!(
            !supervisor.brains.contains_key(&2),
            "the vanished NIC's brain was dropped",
        );
        assert!(
            supervisor.brains.contains_key(&3),
            "the new NIC got a brain"
        );
        assert_eq!(
            supervisor.gateways.get(&1).map(|dial| dial.gateway),
            Some(IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 1))),
            "the surviving NIC's gateway was re-pointed after the roam",
        );
        assert!(
            supervisor.gateways.contains_key(&3),
            "the new NIC's gateway was dialed",
        );
        assert!(
            !supervisor.gateways.contains_key(&2),
            "the vanished NIC's gateway dial was torn down",
        );

        supervisor.apply_reconcile(
            Some(&discovery),
            &mut nics,
            std::vec![],
            Err(GatewayInventoryUnavailable),
        );
        assert!(
            supervisor.brains.is_empty(),
            "the brains drained when the link left"
        );
        assert!(
            supervisor.gateways.is_empty(),
            "every gateway dial was torn down"
        );
        assert!(nics.is_empty());
    }

    #[tokio::test]
    async fn discovery_snapshots_are_idempotent_remove_stale_peers_and_never_dial_ourselves() {
        use std::net::Ipv4Addr;
        let (mut supervisor, _guard) = test_supervisor();
        supervisor.prefixes = std::vec![prefix([192, 168, 1, 50], [255, 255, 255, 0])];

        let peer = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 77)),
            contract::TCP_RENDEZVOUS_PORT,
        );
        let snapshot = discovery_snapshot("peer", peer);
        supervisor.reconcile_discovery(&snapshot, NetworkDiscoveryOwner::Host);
        assert_eq!(
            supervisor.discovered_services.tcp_dials.members.len(),
            1,
            "a fresh snapshot becomes a dial"
        );

        supervisor.reconcile_discovery(&snapshot, NetworkDiscoveryOwner::Host);
        assert_eq!(
            supervisor.discovered_services.tcp_dials.members.len(),
            1,
            "a repeat snapshot does not stack a second dial",
        );

        let ours = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 50)),
            contract::TCP_RENDEZVOUS_PORT,
        );
        supervisor.reconcile_discovery(
            &discovery_snapshot("ours", ours),
            NetworkDiscoveryOwner::Host,
        );
        assert_eq!(
            supervisor.discovered_services.tcp_dials.members.len(),
            0,
            "we never dial our own advertised rendezvous",
        );

        supervisor.reconcile_discovery(
            &DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY),
            NetworkDiscoveryOwner::Host,
        );
        assert!(supervisor.discovered_services.tcp_dials.members.is_empty());
    }

    #[tokio::test]
    async fn one_snapshot_activates_tcp_and_prepares_group_matched_udp_probing() {
        let (mut supervisor, _guard) = test_supervisor();
        let scope_id = 7;
        let our_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        supervisor.brains.insert(
            scope_id,
            AutoWifiBrain::from_link_local(our_link_local, &DiscoveryGroupSet::reticulum()),
        );
        let tcp_endpoint = DiscoveryEndpoint::tcp("192.168.1.8:42699".parse().unwrap()).unwrap();
        let udp_endpoint = udp_discovery_endpoint(8, scope_id);
        let mut discovery_snapshot = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        insert_advertisement(&mut discovery_snapshot, "peer-tcp", tcp_endpoint);
        insert_advertisement(&mut discovery_snapshot, "peer-udp", udp_endpoint);

        let newly_active_udp_targets =
            supervisor.reconcile_discovery(&discovery_snapshot, NetworkDiscoveryOwner::Platform);
        assert_eq!(supervisor.discovered_services.tcp_dials.members.len(), 1);
        assert_eq!(
            supervisor.discovered_services.udp_targets.by_service.len(),
            1
        );
        let probes = supervisor.prepare_udp_peering_probes(newly_active_udp_targets.iter());
        assert_eq!(
            probes,
            vec![UdpPeeringProbe {
                target: match udp_endpoint.socket_addr() {
                    SocketAddr::V6(target) => target,
                    SocketAddr::V4(_) => unreachable!("validated UDP endpoints are IPv6"),
                },
                peering_token: *contract::peering_token(&our_link_local).as_bytes(),
            }]
        );
    }

    #[tokio::test]
    async fn udp_records_reconcile_independently_while_duplicate_targets_probe_once() {
        let (mut supervisor, _guard) = test_supervisor();
        let first_endpoint = udp_discovery_endpoint(8, 7);
        let replacement_endpoint = udp_discovery_endpoint(9, 7);
        let mut initial_snapshot = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        insert_advertisement(&mut initial_snapshot, "first", first_endpoint);
        insert_advertisement(&mut initial_snapshot, "second", first_endpoint);

        let initially_active =
            supervisor.reconcile_discovery(&initial_snapshot, NetworkDiscoveryOwner::Platform);
        assert_eq!(
            initially_active.iter().collect::<Vec<_>>(),
            vec![first_endpoint]
        );
        assert_eq!(
            supervisor.discovered_services.udp_targets.by_service.len(),
            2
        );
        assert_eq!(
            supervisor
                .discovered_services
                .udp_targets
                .active_endpoints(),
            BTreeSet::from([first_endpoint])
        );

        let repeated =
            supervisor.reconcile_discovery(&initial_snapshot, NetworkDiscoveryOwner::Platform);
        assert!(repeated.iter().next().is_none());

        let mut one_record_removed = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        insert_advertisement(&mut one_record_removed, "second", first_endpoint);
        let still_active =
            supervisor.reconcile_discovery(&one_record_removed, NetworkDiscoveryOwner::Platform);
        assert!(still_active.iter().next().is_none());
        assert_eq!(
            supervisor
                .discovered_services
                .udp_targets
                .active_endpoints(),
            BTreeSet::from([first_endpoint])
        );

        let mut replaced = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        insert_advertisement(&mut replaced, "second", replacement_endpoint);
        let newly_active =
            supervisor.reconcile_discovery(&replaced, NetworkDiscoveryOwner::Platform);
        assert_eq!(
            newly_active.iter().collect::<Vec<_>>(),
            vec![replacement_endpoint]
        );
        assert_eq!(
            supervisor
                .discovered_services
                .udp_targets
                .active_endpoints(),
            BTreeSet::from([replacement_endpoint])
        );

        supervisor.reconcile_discovery(
            &DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY),
            NetworkDiscoveryOwner::Platform,
        );
        assert!(supervisor
            .discovered_services
            .udp_targets
            .by_service
            .is_empty());
    }

    #[tokio::test]
    async fn an_established_udp_peer_stops_dns_sd_retries_without_owning_target_liveness() {
        let (mut supervisor, _guard) = test_supervisor();
        let scope_id = 7;
        let our_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let peer_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 8);
        supervisor.brains.insert(
            scope_id,
            AutoWifiBrain::from_link_local(our_link_local, &DiscoveryGroupSet::reticulum()),
        );
        let udp_endpoint = udp_discovery_endpoint(8, scope_id);
        let mut snapshot = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        insert_advertisement(&mut snapshot, "peer", udp_endpoint);
        let newly_active =
            supervisor.reconcile_discovery(&snapshot, NetworkDiscoveryOwner::Platform);
        assert_eq!(
            supervisor
                .prepare_udp_peering_probes(newly_active.iter())
                .len(),
            1
        );

        let peer_token = contract::peering_token(&peer_link_local);
        assert!(matches!(
            supervisor.ingest_beacon(
                SocketAddr::V6(SocketAddrV6::new(
                    peer_link_local,
                    contract::UNICAST_DISCOVERY_PORT,
                    0,
                    scope_id,
                )),
                peer_token.as_bytes(),
                1,
                BeaconChannel::Unicast,
            ),
            PeeringTokenReply::Send(_)
        ));
        assert_eq!(
            supervisor.ingest_beacon(
                SocketAddr::V6(SocketAddrV6::new(
                    peer_link_local,
                    contract::UNICAST_DISCOVERY_PORT,
                    0,
                    scope_id,
                )),
                peer_token.as_bytes(),
                2,
                BeaconChannel::Unicast,
            ),
            PeeringTokenReply::NotRequired
        );
        assert_eq!(supervisor.members.len(), 1);
        assert!(supervisor
            .prepare_udp_peering_probes(
                supervisor
                    .discovered_services
                    .udp_targets
                    .active_endpoints()
            )
            .is_empty());

        supervisor.reconcile_discovery(
            &DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY),
            NetworkDiscoveryOwner::Platform,
        );
        assert!(supervisor
            .discovered_services
            .udp_targets
            .by_service
            .is_empty());
        assert_eq!(
            supervisor.members.len(),
            1,
            "group-matched peer liveness remains owned by AutoInterface"
        );
    }

    #[tokio::test]
    async fn classic_beacon_then_mdns_udp_converges_to_one_member_without_second_probe() {
        let (mut supervisor, _guard) = test_supervisor();
        let scope_id = 7;
        let our_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let peer_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 8);
        supervisor.brains.insert(
            scope_id,
            AutoWifiBrain::from_link_local(our_link_local, &DiscoveryGroupSet::reticulum()),
        );
        let peer_token = contract::peering_token(&peer_link_local);
        assert!(matches!(
            supervisor.ingest_beacon(
                SocketAddr::V6(SocketAddrV6::new(
                    peer_link_local,
                    contract::DEFAULT_DISCOVERY_PORT,
                    0,
                    scope_id,
                )),
                peer_token.as_bytes(),
                1,
                BeaconChannel::Multicast,
            ),
            PeeringTokenReply::NotRequired
        ));
        assert_eq!(supervisor.members.len(), 1);

        let udp_endpoint = udp_discovery_endpoint(8, scope_id);
        let mut snapshot = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        insert_advertisement(&mut snapshot, "peer-mdns", udp_endpoint);
        let newly_active =
            supervisor.reconcile_discovery(&snapshot, NetworkDiscoveryOwner::Platform);
        assert!(supervisor
            .prepare_udp_peering_probes(newly_active.iter())
            .is_empty());
        assert_eq!(supervisor.members.len(), 1);
    }

    #[tokio::test]
    async fn mdns_sighting_refreshes_known_peer_liveness() {
        let (mut supervisor, _guard) = test_supervisor();
        let scope_id = 7;
        let our_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let peer_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 8);
        supervisor.brains.insert(
            scope_id,
            AutoWifiBrain::from_link_local(our_link_local, &DiscoveryGroupSet::reticulum()),
        );
        let peer_token = contract::peering_token(&peer_link_local);
        assert!(matches!(
            supervisor.ingest_beacon(
                SocketAddr::V6(SocketAddrV6::new(
                    peer_link_local,
                    contract::DEFAULT_DISCOVERY_PORT,
                    0,
                    scope_id,
                )),
                peer_token.as_bytes(),
                1,
                BeaconChannel::Multicast,
            ),
            PeeringTokenReply::NotRequired
        ));

        let udp_endpoint = udp_discovery_endpoint(8, scope_id);
        let mut snapshot = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        insert_advertisement(&mut snapshot, "peer-mdns", udp_endpoint);
        supervisor.refresh_known_peers_from_discovery_snapshot(&snapshot, 20_000);

        assert_eq!(
            supervisor
                .brains
                .get_mut(&scope_id)
                .expect("brain")
                .prune_stale_peers(20_000 + contract::PEERING_TIMEOUT_MS),
            0,
            "mDNS sighting must refresh last_heard past the original beacon time"
        );
        assert_eq!(
            supervisor
                .brains
                .get_mut(&scope_id)
                .expect("brain")
                .prune_stale_peers(20_000 + contract::PEERING_TIMEOUT_MS + 1),
            1
        );
    }

    #[tokio::test]
    async fn mdns_tcp_dial_is_skipped_when_udp_member_already_exists() {
        let (mut supervisor, _guard) = test_supervisor();
        let scope_id = 7;
        let our_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1);
        let peer_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 8);
        supervisor.brains.insert(
            scope_id,
            AutoWifiBrain::from_link_local(our_link_local, &DiscoveryGroupSet::reticulum()),
        );
        supervisor.spawn_member(ScopedPeer {
            ip_address: peer_link_local,
            scope_id,
        });
        assert_eq!(supervisor.members.len(), 1);

        let tcp_endpoint = DiscoveryEndpoint::tcp(SocketAddr::V6(SocketAddrV6::new(
            peer_link_local,
            contract::TCP_RENDEZVOUS_PORT,
            0,
            scope_id,
        )))
        .unwrap();
        let mut snapshot = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        insert_advertisement(&mut snapshot, "peer-tcp", tcp_endpoint);
        supervisor.reconcile_discovery(&snapshot, NetworkDiscoveryOwner::Platform);
        assert!(
            supervisor.discovered_services.tcp_dials.members.is_empty(),
            "TCP rendezvous must not duplicate an existing UDP peer"
        );
        assert_eq!(supervisor.members.len(), 1);
    }

    #[tokio::test]
    async fn spawning_udp_member_tears_down_matching_tcp_dial() {
        let (mut supervisor, _guard) = test_supervisor();
        let scope_id = 7;
        let peer_link_local = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 8);
        let tcp_endpoint = DiscoveryEndpoint::tcp(SocketAddr::V6(SocketAddrV6::new(
            peer_link_local,
            contract::TCP_RENDEZVOUS_PORT,
            0,
            scope_id,
        )))
        .unwrap();
        let mut snapshot = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        insert_advertisement(&mut snapshot, "peer-tcp", tcp_endpoint);
        supervisor.reconcile_discovery(&snapshot, NetworkDiscoveryOwner::Platform);
        assert_eq!(supervisor.discovered_services.tcp_dials.members.len(), 1);

        supervisor.spawn_member(ScopedPeer {
            ip_address: peer_link_local,
            scope_id,
        });
        assert!(supervisor.discovered_services.tcp_dials.members.is_empty());
        assert_eq!(supervisor.members.len(), 1);
    }

    #[test]
    fn udp_peer_and_target_state_have_the_shared_u8_ceiling() {
        assert_eq!(
            peer_member_admission(
                PeerMembership::New,
                usize::from(UDP_PEER_CAPACITY.get()) - 1
            ),
            PeerMemberAdmission::Available
        );
        assert_eq!(
            peer_member_admission(PeerMembership::New, usize::from(UDP_PEER_CAPACITY.get())),
            PeerMemberAdmission::AtCapacity
        );
        assert_eq!(
            peer_member_admission(
                PeerMembership::Existing,
                usize::from(UDP_PEER_CAPACITY.get())
            ),
            PeerMemberAdmission::Existing
        );

        let mut auto_interface_protocol = AutoWifiBrain::from_link_local(
            "fe80::ffff".parse().unwrap(),
            &DiscoveryGroupSet::reticulum(),
        );
        for suffix in 1..=u16::from(UDP_PEER_CAPACITY.get()) + 1 {
            let peer = Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, suffix);
            let token = contract::peering_token(&peer);
            auto_interface_protocol.observe_discovery_datagram(peer, token.as_bytes(), 1);
        }
        assert_eq!(
            auto_interface_protocol.peer_count(),
            usize::from(UDP_PEER_CAPACITY.get())
        );

        let one_target = udp_discovery_endpoint(8, 7);
        let mut snapshot = DiscoverySnapshot::new(contract::DEFAULT_DISCOVERY_SERVICE_CAPACITY);
        for index in 0..u8::MAX {
            insert_advertisement(&mut snapshot, &format!("peer-{index}"), one_target);
        }
        let mut targets = DiscoveredUdpTargets::new();
        let selected = selected_discovery_endpoints(
            &snapshot,
            DiscoveryTransport::Udp,
            NetworkDiscoveryOwner::Platform,
            &[],
        );
        targets.reconcile(selected);
        assert_eq!(targets.by_service.len(), usize::from(u8::MAX));
        assert_eq!(targets.active_endpoints(), BTreeSet::from([one_target]));
    }

    #[tokio::test]
    async fn peer_admission_reports_the_exact_tokio_channel_pressure_boundary() {
        let (mut supervisor, _guard) = test_supervisor();
        let peer = ScopedPeer {
            ip_address: Ipv6Addr::LOCALHOST,
            scope_id: 0,
        };
        supervisor.spawn_member(peer);
        let source = SocketAddr::V6(SocketAddrV6::new(peer.ip_address, 9, 0, peer.scope_id));

        for expected_remaining in (0..TOKIO_PEER_INBOUND_DEPTH).rev() {
            assert_eq!(
                supervisor.route_inbound(source, b"frame"),
                InboundRoute::Admitted {
                    remaining_capacity: expected_remaining,
                }
            );
        }
        assert_eq!(
            supervisor.route_inbound(source, b"backpressured"),
            InboundRoute::Backpressured
        );
    }

    #[tokio::test]
    async fn udp_probes_use_one_shared_socket() {
        let receiver = UdpSocket::bind("[::1]:0").await.unwrap();
        let sender = UdpSocket::bind("[::1]:0").await.unwrap();
        let SocketAddr::V6(target) = receiver.local_addr().unwrap() else {
            panic!("test receiver is IPv6");
        };
        let peering_token = [0xa5; 32];
        send_udp_peering_probes(
            Some(&sender),
            vec![UdpPeeringProbe {
                target,
                peering_token,
            }],
        )
        .await;

        let mut received = [0u8; 32];
        let (received_bytes, _source) = receiver.recv_from(&mut received).await.unwrap();
        assert_eq!(received_bytes, peering_token.len());
        assert_eq!(received, peering_token);
    }

    #[test]
    fn multihomed_services_choose_the_shared_subnet_and_deduplicate_endpoints() {
        let wrong = DiscoveryEndpoint::tcp("10.0.0.7:42699".parse().unwrap()).unwrap();
        let right = DiscoveryEndpoint::tcp("192.168.50.7:42699".parse().unwrap()).unwrap();
        let mut first = contract::ServiceAdvertisement::new(
            contract::DiscoveryServiceName::from_instance(
                "first",
                contract::DiscoveryTransport::Tcp,
            )
            .unwrap(),
        );
        let _ = first.insert(wrong);
        let _ = first.insert(right);
        let mut second = contract::ServiceAdvertisement::new(
            contract::DiscoveryServiceName::from_instance(
                "second",
                contract::DiscoveryTransport::Tcp,
            )
            .unwrap(),
        );
        let _ = second.insert(right);
        let mut snapshot = DiscoverySnapshot::new(TEST_DISCOVERY_CAPACITY);
        let _ = snapshot.insert(first);
        let _ = snapshot.insert(second);
        let prefixes = [prefix([192, 168, 50, 2], [255, 255, 255, 0])];

        let selected = selected_discovery_endpoints(
            &snapshot,
            DiscoveryTransport::Tcp,
            NetworkDiscoveryOwner::Host,
            &prefixes,
        );
        assert_eq!(
            selected.values().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([right])
        );
    }

    #[test]
    fn link_local_candidates_must_match_the_local_interface_scope() {
        let prefix = LocalPrefix {
            addr: "fe80::1".parse().unwrap(),
            netmask: "ffff:ffff:ffff:ffff::".parse().unwrap(),
            index: 7,
        };
        let matching = DiscoveryEndpoint::tcp(SocketAddr::V6(SocketAddrV6::new(
            "fe80::2".parse().unwrap(),
            contract::TCP_RENDEZVOUS_PORT,
            0,
            7,
        )))
        .unwrap();
        let other_interface = DiscoveryEndpoint::tcp(SocketAddr::V6(SocketAddrV6::new(
            "fe80::2".parse().unwrap(),
            contract::TCP_RENDEZVOUS_PORT,
            0,
            8,
        )))
        .unwrap();
        assert!(endpoint_is_eligible(
            matching,
            NetworkDiscoveryOwner::Host,
            &[prefix]
        ));
        assert!(!endpoint_is_eligible(
            other_interface,
            NetworkDiscoveryOwner::Host,
            &[prefix]
        ));
    }

    #[test]
    fn link_local_udp_is_eligible_from_matching_ifindex_even_without_v6_prefix() {
        // Host NICs often expose only IPv4 in local_prefixes for a given ifindex, or
        // report an unusable LL netmask. Scope match alone is enough for LL UDP peers.
        let v4_only = LocalPrefix {
            addr: "192.168.1.36".parse().unwrap(),
            netmask: "255.255.255.0".parse().unwrap(),
            index: 14,
        };
        let peer = DiscoveryEndpoint::udp(SocketAddr::V6(SocketAddrV6::new(
            "fe80::12bd:a3ff:fe9d:f90c".parse().unwrap(),
            contract::UNICAST_DISCOVERY_PORT,
            0,
            14,
        )))
        .unwrap();
        assert!(endpoint_is_eligible(
            peer,
            NetworkDiscoveryOwner::Host,
            &[v4_only]
        ));
        assert!(!endpoint_is_eligible(
            peer,
            NetworkDiscoveryOwner::Host,
            &[]
        ));
    }

    #[tokio::test]
    async fn custom_group_nodes_never_dial_the_stock_loopback_rendezvous() {
        let (mut supervisor, _guard) = test_supervisor();
        let custom = AutoWifiSettings::new(
            b"field-mesh".to_vec(),
            contract::DiscoveryScope::Site,
            contract::MulticastAddressType::Permanent,
            30_000,
            40_000,
            AutoWifiDevicePolicy::default(),
        )
        .expect("ports are valid");
        supervisor.settings = custom;
        supervisor.ensure_loopback();
        assert!(supervisor.loopback.is_none());

        supervisor.settings = AutoWifiSettings::default();
        supervisor.ensure_loopback();
        assert!(supervisor.loopback.is_some());
        supervisor.remove_loopback();
    }

    #[test]
    fn only_address_in_use_is_classified_as_a_local_satellite() {
        assert_eq!(
            classify_rendezvous_bind_error(&io::Error::from(io::ErrorKind::AddrInUse)),
            RendezvousBindFailure::Satellite
        );
        assert_eq!(
            classify_rendezvous_bind_error(&io::Error::from(io::ErrorKind::PermissionDenied)),
            RendezvousBindFailure::Unavailable(io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn the_parent_connection_follows_the_best_live_child_state() {
        let id = InterfaceId::from_channel_tag(InterfaceKind::AutoWifi, contract::GROUP_ID);
        let status = AutoWifiStatus::new(id, DiscoveryGroupSet::reticulum());
        let first = TokioInterfaceStatus::new_unaccounted(
            InterfaceId::from_channel_tag(InterfaceKind::WifiPeer, b"first"),
            ConnectionState::Initializing,
        );
        let second = TokioInterfaceStatus::new_unaccounted(
            InterfaceId::from_channel_tag(InterfaceKind::TcpClient, b"second"),
            ConnectionState::Disconnected,
        );
        let completed = CompletedTraffic::default();

        assert_eq!(status.connection(), ConnectionState::Disconnected);
        status.publish(&completed, vec![first.clone(), second.clone()]);
        assert_eq!(status.connection(), ConnectionState::Initializing);
        first.set_connection(ConnectionState::Connected);
        assert_eq!(status.connection(), ConnectionState::Connected);
        first.set_connection(ConnectionState::Disconnected);
        second.set_connection(ConnectionState::Reconnecting);
        assert_eq!(status.connection(), ConnectionState::Reconnecting);
        second.set_connection(ConnectionState::Disconnected);
        assert_eq!(status.connection(), ConnectionState::Disconnected);
        status.disable();
        assert_eq!(status.connection(), ConnectionState::Disabled);
    }

    #[test]
    fn set_group_id_rejects_empty_and_oversized_names() {
        let id = InterfaceId::from_channel_tag(InterfaceKind::AutoWifi, b"group");
        let status = AutoWifiStatus::new(id, DiscoveryGroupSet::reticulum());
        assert!(!status.set_group_id(b""));
        assert!(!status.set_group_id(&[b'a'; 33]));
        assert!(status.set_group_id(b"field-mesh"));
        assert_eq!(
            status
                .subscribe_group()
                .borrow()
                .iter()
                .next()
                .map(DiscoveryGroupId::as_bytes),
            Some(b"field-mesh".as_slice())
        );
        assert!(status.set_group_id(b"field-mesh"));
    }

    #[test]
    fn completed_and_reconnected_member_traffic_is_monotonic() {
        let id = InterfaceId::from_channel_tag(InterfaceKind::AutoWifi, b"accounting");
        let status = AutoWifiStatus::new(id, DiscoveryGroupSet::reticulum());
        let first = TokioInterfaceStatus::new_unaccounted(
            InterfaceId::from_channel_tag(InterfaceKind::WifiPeer, b"peer"),
            ConnectionState::Connected,
        );
        first.add_rx(90);
        first.add_tx(45);
        let mut completed = CompletedTraffic::default();

        status.publish(&completed, vec![first.clone()]);
        assert_eq!((status.rx_bytes(), status.tx_bytes()), (90, 45));
        completed.retain(&first);
        status.publish(&completed, vec![]);
        assert_eq!((status.rx_bytes(), status.tx_bytes()), (90, 45));

        let reconnected = TokioInterfaceStatus::new_unaccounted(
            InterfaceId::from_channel_tag(InterfaceKind::WifiPeer, b"peer"),
            ConnectionState::Connected,
        );
        reconnected.add_rx(30);
        reconnected.add_tx(15);
        status.publish(&completed, vec![reconnected.clone()]);
        assert_eq!((status.rx_bytes(), status.tx_bytes()), (120, 60));
        completed.retain(&reconnected);
        status.publish(&completed, vec![]);
        assert_eq!((status.rx_bytes(), status.tx_bytes()), (120, 60));
    }

    struct MockSeam {
        inbound: mpsc::UnboundedSender<std::vec::Vec<u8>>,
        sink: std::vec::Vec<u8>,
        outbound: TokioGrantConsumer,
    }

    use prns_core::interfaces::FrameSink;

    impl InterfaceSeam for MockSeam {
        fn fill_random(&mut self, bytes: &mut [u8]) {
            bytes.fill(0);
        }

        async fn inbound_sink(&mut self) -> &mut dyn FrameSink {
            &mut self.sink
        }

        async fn commit_inbound(&mut self) {
            if !self.sink.is_empty() {
                let _ = self.inbound.send(std::mem::take(&mut self.sink));
            }
        }

        async fn next_outbound(&mut self) -> &[u8] {
            self.outbound.release();
            self.outbound.peek().await.frame()
        }
    }

    fn v6(addr: SocketAddr) -> SocketAddrV6 {
        match addr {
            SocketAddr::V6(a) => a,
            SocketAddr::V4(_) => unreachable!("bound an IPv6 socket"),
        }
    }

    #[tokio::test]
    async fn frames_ride_the_shared_socket_out_and_the_demux_channel_in() {
        let loopback = SocketAddr::from((Ipv6Addr::LOCALHOST, 0));

        let peer = UdpSocket::bind(loopback)
            .await
            .expect("binds the test peer");
        let peer_addr = v6(peer.local_addr().expect("the peer address is known"));

        let shared = Arc::new(
            UdpSocket::bind(loopback)
                .await
                .expect("binds the shared socket"),
        );
        let shared_addr = shared.local_addr().expect("the shared address is known");

        let (demux_tx, demux_rx) = mpsc::channel::<std::vec::Vec<u8>>(TOKIO_PEER_INBOUND_DEPTH);
        let member = AutoWifiPeer::new(
            shared.clone(),
            peer_addr,
            demux_rx,
            contract::WIFI_BITRATE_GUESS_BPS,
        );

        let (in_tx, mut in_rx) = mpsc::unbounded_channel::<std::vec::Vec<u8>>();
        let (mut out_tx, out_rx) = tokio_grant_lane(TEST_FRAME_CAP, 2);
        let seam = MockSeam {
            inbound: in_tx,
            sink: std::vec::Vec::new(),
            outbound: out_rx,
        };
        tokio::spawn(member.run(seam));

        let payload = [0x7Eu8, 0x01, 0x7D, 0x02, 0x7E];
        demux_tx
            .try_send(payload.to_vec())
            .expect("the member is receiving");
        let received = tokio::time::timeout(Duration::from_secs(2), in_rx.recv())
            .await
            .expect("the member hands the frame up within the window")
            .expect("the member task is alive");
        assert_eq!(received, payload, "raw bytes, exactly as demuxed");

        let out_payload = [0xAAu8, 0x7E, 0xBB];
        out_tx
            .try_grant()
            .expect("the outbound lane has a free slot")
            .fill(&out_payload);
        out_tx.commit();
        let mut buf = [0u8; 64];
        let (len, from) = tokio::time::timeout(Duration::from_secs(2), peer.recv_from(&mut buf))
            .await
            .expect("the datagram arrives within the window")
            .expect("the test peer receives");
        assert_eq!(&buf[..len], out_payload, "raw bytes, exactly as granted");
        assert_eq!(
            from, shared_addr,
            "sent from the supervisor's shared data socket"
        );
    }
}

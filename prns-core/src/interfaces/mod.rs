mod descriptor;
mod discovery_groups;
mod framing;
mod identity;
mod packet;
mod policy;
mod status;

pub mod ax25_kiss;
pub mod backbone;
pub mod bluetooth_auto;
pub mod browser_rendezvous;
pub mod channel_rendezvous;
pub mod esp_now;
pub mod i2p;
pub mod kiss;
pub mod local_network;
pub mod lora;
pub mod pipe;
pub mod rnode;
#[cfg(feature = "rns-management-wire")]
pub mod rns_management;
pub mod serial;
pub mod shared_instance;
pub mod subghz;
pub mod tcp;
pub mod udp;
pub mod usb_auto;
pub mod weave;
pub mod websocket;
pub mod wifi_auto;
pub mod wifi_aware;
pub mod wifi_direct;
pub mod wifi_halow;

#[cfg(feature = "alloc")]
pub use descriptor::IndexedAttachedInterfaces;
pub use descriptor::{
    hardware_mtu_for_bitrate, AttachedInterfaces, BitrateBps, Egress, InterfaceDescriptor,
    InterfaceGeneration,
};
pub use discovery_groups::{
    DiscoveryGroupApplyOutcome, DiscoveryGroupConfigurationEntry,
    DiscoveryGroupConfigurationSnapshot, DiscoveryGroupConfigurationSnapshotError,
    DiscoveryGroupHash, DiscoveryGroupHashSet, DiscoveryGroupHashSetError, DiscoveryGroupId,
    DiscoveryGroupIdError, DiscoveryGroupSet, DiscoveryGroupSetError, DEFAULT_DISCOVERY_GROUP_HASH,
    DEFAULT_DISCOVERY_GROUP_NAME, DISCOVERY_GROUP_CONFIGURATION_SNAPSHOT_MAX_LEN,
    DISCOVERY_GROUP_CONFIGURATION_SNAPSHOT_VERSION, MAX_DISCOVERY_GROUPS,
    MAX_DISCOVERY_GROUP_ID_LEN, MAX_DISCOVERY_GROUP_INTERFACES,
};
pub use identity::{InterfaceId, InterfaceKind, InterfaceOriginKind, MacAddress, INTERFACE_ID_LEN};
pub use packet::{
    frame_cap_for, IfacContext, IfacMaskError, IfacSize, IfacSizeError, IfacUnmaskError,
    InboundPacket, InterfaceIfac, OutboundPacket, PacketPhyStats, RssiDbm,
    SignalQualityTenthsPercent, SnrQuarterDb, BROADCAST_WIRE_FRAME_LEN, DEFAULT_IFAC_SIZE,
    EMBEDDED_MAX_LINK_MTU, EMBEDDED_MAX_WIRE_FRAME_LEN, IFAC_MAX_SIZE, MAX_WIRE_FRAME_LEN,
};
pub use policy::{
    AirtimeDutyCycle, AnnounceBandwidthCap, AnnounceRateLimit, Capabilities,
    ConfiguredInterfacePolicy, EffectiveInterfacePolicy, EgressCapability, FrequencyMilliHertz,
    IngressCapability, IngressControlPolicy, InterfaceCapabilities, InterfaceCapabilitiesError,
    InterfaceCommonPolicy, InterfaceDefaults, InterfaceForwardingPolicy, InterfaceGravity,
    InterfaceGravityDefault, InterfaceMode, MtuBytes, MtuPolicy, PathRequestEgressControl,
    RecursivePathRequestPolicy, TransportCapability, LOCAL_INTERFACE_BITRATE_ESTIMATE,
    TRAVERSED_NETWORK_BITRATE_ESTIMATE,
};
#[cfg(feature = "tokio-host")]
pub use status::PeerDetailsNotify;
pub use status::{
    AirtimeUtilization, BluetoothIndication, ConnectionState, FrameAccounting, InterfaceSnapshot,
    InterfaceStatus, InterfaceVitals, LoRaIndication, Membership, PeerDetails, RadioFamily,
    RadioIndication, TransferRates, WifiIndication,
};
#[cfg(feature = "tokio-host")]
pub use status::{
    ConnectionView, FrameAccountingEvent, FrameAccountingRecorder, RecordsFrameAccounting,
    ReportsStatus, StatusView,
};

pub use framing::{kiss_framing, rns_serial_framing, FrameSink, FrameSinkError};

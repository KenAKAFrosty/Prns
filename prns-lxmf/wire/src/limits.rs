//! Caller-chosen resource ceilings for parsing one LXMF message.

/// Resource ceilings applied while parsing one LXMF message.
///
/// There is no default. The caller chooses these from its memory budget and
/// from how much work it will spend on bytes from an unauthenticated peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireLimits {
    /// Maximum complete wire length, counting the destination hash an
    /// opportunistic packet omits.
    pub max_wire_bytes: usize,
    /// Maximum payload bytes in one MessagePack string, binary or extension.
    pub max_value_bytes: usize,
    /// Maximum entries in one map or items in one array.
    pub max_container_items: usize,
    /// Maximum MessagePack values visited, including container roots.
    pub max_total_values: usize,
    /// Maximum scanner steps, including the rescans that detect duplicate map keys.
    pub max_scan_steps: usize,
    /// Maximum MessagePack nesting depth, with the payload array at depth one.
    pub max_nesting_depth: usize,
}

/// Which parsing resource was exceeded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitKind {
    /// Complete LXMF bytes.
    WireBytes,
    /// Bytes in one MessagePack string, binary or extension payload.
    ValueBytes,
    /// Items or entries in one MessagePack container.
    ContainerItems,
    /// Values visited across the payload.
    TotalValues,
    /// Scan operations, including map-key comparison rescans.
    ScanSteps,
    /// Nested MessagePack value depth.
    NestingDepth,
}

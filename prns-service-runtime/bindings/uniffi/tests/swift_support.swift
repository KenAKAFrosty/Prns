import Foundation
import PrnsServiceRuntimeImage

private enum Failure: Error { case failed(String) }
private func require(_ value: Bool, _ message: String) throws {
    if !value { throw Failure.failed(message) }
}
private func expect(_ expected: ServiceRuntimeError, _ body: () async throws -> Void) async throws {
    do { try await body(); throw Failure.failed("expected \(expected), but it succeeded") }
    catch let error as ServiceRuntimeError { try require(error == expected, "expected \(expected), got \(error)") }
}
private func host() -> HostConfig {
    HostConfig(identity: .generateEphemeral, persistence: .ephemeral, role: .endpoint,
        destinations: [], requiredCapabilities: [], limits: PrnsLimits(
            pendingCommands: 64, applicationEvents: 64, retainedEventBytes: 1_048_576, diagnostics: 32))
}
private func identityBudget() -> IdentityBudget {
    IdentityBudget(capacity: IdentityResources(heldKeys: 4, destinations: 8, requestHandlers: 8,
        links: 32, queueSlots: 256), infrastructureReserve: IdentityResources(heldKeys: 0,
        destinations: 0, requestHandlers: 0, links: 0, queueSlots: 0))
}
private func catalogLimits() -> GroupCatalogLimits {
    GroupCatalogLimits(maxGroups: 4, maxCatalogBytes: 2 << 20, maxEnrollmentFrameBytes: 131_072,
        maxRowBytes: 16 << 10, maxTransactionRows: 128, maxTransactionBytes: 4 << 20,
        maxMaintenanceRows: 32, maxIncomingInvitations: 4, maxIncomingPerPeer: 2,
        namespace: GroupStoreLimits(maxChanges: 128, maxKeyBytes: 256, maxValueBytes: 2 << 20,
            maxStagedBytes: 4 << 20, maxLiveObjects: 8192, maxLiveBytes: 16 << 20, maxReceipts: 4096))
}
private func carrier() -> ServiceCarrierOptions {
    ServiceCarrierOptions(operations: 16, outgoingLinks: 8, syncFrameBytes: 131_072,
        syncPageItems: 8, syncPeers: 4, syncInboundJobs: 16, syncTimeoutMillis: 5000,
        enrollmentFrameBytes: 131_072, enrollmentInboundJobs: 4, enrollmentTimeoutMillis: 5000)
}
private func syncPolicy() -> GroupSyncPolicy {
    GroupSyncPolicy(minExchangeMillis: 10_000, maxExchangeMillis: 600_000,
        unknownBitrateBps: 1200, unknownRttMillis: 2000, fastBitrateBps: 64_000,
        fastRttMillis: 500, fastPollMillis: 2000, constrainedPollMillis: 15_000,
        maxFastIdleMillis: 10_000, maxIdleMillis: 300_000, announceIntervalMillis: 21_600_000)
}
private func retention() -> GroupRetentionLimits {
    GroupRetentionLimits(maxOperations: 32, maxBytes: 2 << 20, maxRowBytes: 128 << 10,
        maxOperationBytes: 128 << 10, maxPruneRows: 32)
}
private func clientLimits() -> GroupClientLimits {
    GroupClientLimits(maxJobBytes: 1 << 20, maxPendingJobBytes: 8 << 20)
}
// The identity catalog has no completion notification for lifecycle
// operations, so the fixture reads the operation until it completes.
private func transition(_ catalog: IdentityCatalogClient, _ identity: IdentityClient,
                        _ target: IdentityTransitionTarget, _ digest: UInt8) async throws -> IdentityOperationResult {
    let prepared = try await identity.prepare(target: target)
    let token = try await catalog.reserve(prepared: prepared, digest: Data(repeating: digest, count: 32))
    _ = try await identity.begin(token: token, prepared: prepared)
    for _ in 0..<500 {
        if case .completed(let result) = try await catalog.operation(token: token, command: .transition(prepared)) {
            return result
        }
        try await Task.sleep(nanoseconds: 10_000_000)
    }
    throw Failure.failed("\(target) did not complete")
}

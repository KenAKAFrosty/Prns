// Runs after swift_support.swift and the host's connections_journey.swift, with
// every feature.
private func options(_ connections: ServiceSavedConnections) -> ServiceRuntimeOptions {
    ServiceRuntimeOptions(startupRecovery: .dormant, queueCapacity: 32,
        identityBudget: identityBudget(), cacheBytesPerIdentity: 1 << 20, totalCacheBytes: 4 << 20,
        groupClient: clientLimits(), validationCacheEntries: 4, retention: retention(),
        catalog: catalogLimits(), archive: .off, carrier: carrier(), syncPolicy: syncPolicy(),
        announce: .manualOnly, connections: connections)
}

@main
struct ConnectionsConformance {
    static func main() async throws {
        let files = FileManager.default
        let root = files.temporaryDirectory.appendingPathComponent("prns-service-connections-swift-" + UUID().uuidString)
        try files.createDirectory(at: root, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? files.removeItem(at: root) }
        let profilePath = root.appendingPathComponent("profiles.redb").path
        var (profiles, renamed, firstGeneration) = try await prepareConnectionsConformance(path: profilePath)
        let settings = profiles!.client()
        let path = root.appendingPathComponent("runtime").path

        // Without saved connections there is no binding to hand out.
        var runtime: ServiceRuntime? = try ServiceRuntime.open(path: path, mode: .createNew,
            networking: .start(start: try ServiceNetworkStart(host: connectionHost())), options: options(.off))
        _ = try await runtime!.networkReady()
        try await expect(.NoSavedConnections) { _ = try runtime!.connectionBinding() }
        try await runtime!.shutdown().wait()

        runtime = try ServiceRuntime.open(path: path, mode: .openExisting,
            networking: .start(start: try ServiceNetworkStart(host: connectionHost())),
            options: options(.bind(profiles: profiles!)))
        _ = try await runtime!.networkReady()
        let binding = try runtime!.connectionBinding()
        let applied = try await connectionApplied(binding, renamed.guard.revision)
        try require(applied.generation != firstGeneration, "a new host reused an old binding generation")

        // A network stop unbinds the profiles; the next start binds them again.
        try await runtime!.stopNetworking().wait()
        try require(binding.status().phase == .closed, "stop left the binding open")
        try await expect(.Offline) { _ = try runtime!.connectionBinding() }
        try await runtime!.startNetworking(start: try ServiceNetworkStart(host: connectionHost())).wait()
        let rebound = try runtime!.connectionBinding()
        try require(try await connectionApplied(rebound, renamed.guard.revision).generation != applied.generation,
            "restart reused the binding generation")

        // Shutdown closes the binding before the host stops.
        let close = runtime!.shutdown()
        runtime = nil
        try await close.wait()
        try require(rebound.status().phase == .closed, "shutdown finished before the binding closed")

        // The profile store outlives the runtime and stays editable.
        let removed = try await settings.replace(expected: renamed.guard, profiles: [])
        try await finishConnectionsConformance(profiles: &profiles, path: profilePath, expected: removed)
        print("PRNS_SERVICE_RUNTIME_CONNECTIONS_SWIFT_OK: no profiles, binding per host, stop and restart, shutdown order, separate profile store")
    }
}

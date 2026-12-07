// Runs after swift_support.swift with the archive, text and contact-card features.
private func options() -> ServiceRuntimeOptions {
    ServiceRuntimeOptions(startupRecovery: .dormant, queueCapacity: 32,
        identityBudget: identityBudget(), cacheBytesPerIdentity: 1 << 20, totalCacheBytes: 4 << 20,
        groupClient: clientLimits(), validationCacheEntries: 4, retention: retention(),
        catalog: catalogLimits(), archive: .keep(limits: GroupArchiveLimits(maxRecords: 256, maxBytes: 8 << 20)),
        carrier: carrier(), syncPolicy: syncPolicy(), announce: .manualOnly)
}

@main
struct ServiceRuntimeConformance {
    static func main() async throws {
        let files = FileManager.default
        let root = files.temporaryDirectory.appendingPathComponent("prns-service-runtime-swift-" + UUID().uuidString)
        try files.createDirectory(at: root, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer { try? files.removeItem(at: root) }
        let path = root.appendingPathComponent("runtime").path

        // Refused input touches nothing. Host input is checked by the host's
        // own error; runtime options by the runtime's.
        var invalid = options()
        invalid.queueCapacity = 0
        try await expect(.OpenFailed(cause: .invalidOptions(option: .identities, detail: "queue_capacity is zero"))) {
            _ = try ServiceRuntime.open(path: path, mode: .createNew, networking: .offline, options: invalid)
        }
        var malformed = host()
        malformed.identity = .existing(secret: Data([1]))
        do {
            _ = try ServiceNetworkStart(host: malformed)
            throw Failure.failed("malformed host input accepted")
        } catch BindingError.InvalidInput { }
        try require(!files.fileExists(atPath: path), "refused input touched the filesystem")

        // Open with networking, then use the identity and group clients.
        var runtime: ServiceRuntime? = try ServiceRuntime.open(path: path, mode: .createNew,
            networking: .start(start: try ServiceNetworkStart(host: host())), options: options())
        try await runtime!.ready()
        try require(try await runtime!.networkReady() == 1, "first host generation")
        let status = runtime!.status()
        try require(status.local == .ready && status.network == .ready(generation: 1), "ready status")
        let borrowedHost = try runtime!.host()
        try require(try await borrowedHost.snapshot().interfaces.isEmpty, "unexpected interfaces")
        try await expect(.NetworkAlreadyStarted(generation: 1)) {
            _ = try runtime!.startNetworking(start: try ServiceNetworkStart(host: host()))
        }

        let catalog = try runtime!.identities()
        let scope = try await catalog.creationScope()
        _ = try await catalog.createOrRecover(id: IdentityCreateRequestId(scope: scope, nonce: Data(repeating: 1, count: 32)),
            key: .generate, metadata: IdentityMetadata(localLabel: "Roof sensor", publishedName: "Roof"), services: [])
        let record = try await catalog.identities()[0]
        let reference = IdentityReference(id: record.id, publicHash: record.publicHash)
        let identity = try catalog.identity(reference: reference)
        do {
            _ = try runtime!.groups(identity: IdentityReference(id: record.id, publicHash: Data([1])))
            throw Failure.failed("malformed identity reference accepted")
        } catch IdentityApiError.InvalidInput { }
        do {
            _ = try await identity.updateMetadata(expected: IdentityMetadataGuard(id: record.id,
                publicHash: record.publicHash, metadataRevision: record.metadataRevision + 1), metadata: record.metadata)
            throw Failure.failed("stale metadata guard accepted")
        } catch IdentityApiError.Authority(let reason) { try require(reason == .staleMetadata, "metadata guard reason") }
        try require(runtime!.status().latestIdentityDiagnostic == ServiceIdentityDiagnostic(identity: reference,
            error: .Authority(reason: .staleMetadata)), "identity diagnostic")
        let card = try await identity.contactCard(serviceNameHash: serviceNameHash(dottedName: "prns.groups.enrollment"), displayName: "Roof")
        try require(try verifyContactCard(wire: card).identityHash == record.publicHash, "signed contact card")
        try require(try await transition(catalog, identity, .addService(groupService()), 2) ==
            .serviceAdded(identity: record.id, service: groupService()), "group service added")
        try require(try await transition(catalog, identity, .enable, 3) == .enabled(identity: record.id), "identity enabled")

        let groups = try runtime!.groups(identity: reference)
        let observation = try await groups.subscribe()
        let page = GroupPageLimits(maxRows: 8, maxBytes: 16 << 10)
        let now = UInt64(Date().timeIntervalSince1970)
        let context = GroupExecutionContext(clock: .trusted(GroupClockBounds(lower: now, upper: now + 30)))
        let create = GroupRequest(id: try createRequestId(), intent: .create(title: "Telemetry peers", profile: defaultGroupProfile()), originalScope: nil)
        guard case let .created(group) = try await groups.execute(request: create, context: context) else {
            throw Failure.failed("create outcome")
        }
        try await observation.next()
        try require(try await groups.conversations(after: nil, limit: page).items.count == 1, "group created")
        let text = try textPublication(group: group, text: "Roof 🌡️")
        try require(text.group == group && text.namespace == 0x74657874, "text profile")
        try require(try await groups.messages(group: group, before: nil, limit: 10, clock: context.clock).messages.isEmpty, "text view")

        // Stopping networking keeps local data open.
        let stop = try runtime!.stopNetworking()
        try require(stop.generation() == 1, "stop generation")
        try await stop.wait()
        try await expect(.Offline) { _ = try await runtime!.networkReady() }
        try require(try await groups.conversations(after: nil, limit: page).items.count == 1, "offline history")
        let restart = try runtime!.startNetworking(start: try ServiceNetworkStart(host: host()))
        try await restart.wait()
        try require(try await runtime!.networkReady() == 2, "second host generation")
        let used = try ServiceNetworkStart(host: host())
        try await expect(.NetworkAlreadyStarted(generation: 2)) { _ = try runtime!.startNetworking(start: used) }
        try await expect(.NetworkStartUsed) { _ = try runtime!.startNetworking(start: used) }

        // Shutdown fences every client at once and drains before the host stops.
        let secondHost = try runtime!.host()
        let close = runtime!.shutdown()
        do {
            _ = try await secondHost.execute(command: .attachTcpServer(bind: "127.0.0.1:0", bitrate: .auto))
            throw Failure.failed("shutdown did not fence the host")
        } catch BindingError.Stopped { }
        do { _ = try await catalog.identities(); throw Failure.failed("shutdown did not fence the catalog") }
        catch IdentityApiError.Submission(let reason) { try require(reason == .closed, "catalog fence") }
        try await close.wait()
        try await close.wait()
        try require(runtime!.status().local == .closed, "closed status")
        try await expect(.Closed) { _ = try runtime!.identities() }
        do { _ = try runtime!.groups(identity: reference); throw Failure.failed("closed runtime gave groups") }
        catch IdentityApiError.Submission(let reason) { try require(reason == .closed, "closed groups error") }
        runtime = nil

        // Reopen offline: saved state is kept and nothing activates.
        runtime = try ServiceRuntime.open(path: path, mode: .openExisting, networking: .offline, options: options())
        try await runtime!.ready()
        try await expect(.Offline) { _ = try await runtime!.networkReady() }
        let snapshot = try await runtime!.identities().identity(reference: reference).snapshot()
        try require(snapshot.identity.desired == .enabled && snapshot.runtime == .unavailable, "reopen activated an identity")
        try require(try await runtime!.groups(identity: reference).conversations(after: nil, limit: page).items.count == 1, "history lost on reopen")

        // Releasing the runtime closes it without a handle; the reopened
        // directory proves the close finished.
        let reopened = try runtime!.identities()
        weak var released = runtime
        runtime = nil
        try require(released == nil, "a client kept the runtime alive")
        released = nil
        do { _ = try await reopened.identities(); throw Failure.failed("release did not fence the catalog") }
        catch IdentityApiError.Submission(let reason) { try require(reason == .closed, "release fence") }
        for _ in 0..<500 {
            do {
                runtime = try ServiceRuntime.open(path: path, mode: .openExisting, networking: .offline, options: options())
                try await runtime!.ready()
                break
            } catch ServiceRuntimeError.OpenFailed {
                runtime = nil
                try await Task.sleep(nanoseconds: 10_000_000)
            }
        }
        try require(runtime != nil, "released runtime kept its directory")
        let finalClose = runtime!.shutdown()
        runtime = nil
        try await finalClose.wait()
        print("PRNS_SERVICE_RUNTIME_SWIFT_OK: checked input, networking restart, identity and group clients, shutdown, reopen, release")
    }
}

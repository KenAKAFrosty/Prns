import Foundation
import PrnsChatAppImage

enum ImageFailure: Error {
    case versionMismatch, unexpectedIdentity, controllerChanged, retainedResultMissing
    case invalidGroupProfile, unexpectedNetwork, unexpectedProfiles
}

/// Calls the app image through its generated Swift bindings, as the platform
/// module does: create offline, start networking, borrow the runtime after the
/// caller's handle is gone, stop, reopen and reset. The test removes the
/// default connection profiles before networking starts, so it contacts no
/// relay.
@main struct ImageConformance {
    static func main() async throws {
        guard CommandLine.arguments.count == 2,
              let expected = UInt32(CommandLine.arguments[1]),
              appApiVersion() == expected else {
            throw ImageFailure.versionMismatch
        }
        let profile = try applicationGroupProfile(maxMembers: 256)
        guard profile.maxMembers == 256 else { throw ImageFailure.invalidGroupProfile }
        do {
            _ = try applicationGroupProfile(maxMembers: 0)
            throw ImageFailure.invalidGroupProfile
        } catch GroupApiError.InvalidInput { }

        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("prns-app-image-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
            attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: root) }

        let prepared = try appPrepareNew(storageRoot: root.path)
        try await prepared.ready()
        guard case .offline = prepared.status().network else { throw ImageFailure.unexpectedNetwork }
        guard try await prepared.identities().identities().isEmpty else {
            throw ImageFailure.unexpectedIdentity
        }
        let settings = try appConnectionProfiles()
        let defaults = try await settings.snapshot()
        guard defaults.profiles.count == 2 else { throw ImageFailure.unexpectedProfiles }
        _ = try await settings.replace(expected: defaults.guard, profiles: [])

        let started = try appOpenExisting(storageRoot: root.path)
        _ = try await started.networkReady()
        let controller = try started.host().identityHash()
        // The handle that started the runtime is released; the process still
        // owns the runtime, as it does across a JavaScript reload.
        let borrowed = try appOwner()
        guard try borrowed.host().identityHash() == controller else {
            throw ImageFailure.controllerChanged
        }
        let operations = try appRemoteControlOperations()
        let operation = try operations.submitLink(client: borrowed.host(),
            linkId: Data(repeating: 0xAA, count: 16), request: .describe)
        guard let submitted = await operations.wait(operationId: operation),
              case .notSubmitted = submitted.state else {
            throw ImageFailure.retainedResultMissing
        }
        // Results stay with the process across a network stop.
        try await appStop().wait()
        guard case .offline = borrowed.status().network else { throw ImageFailure.unexpectedNetwork }
        guard try await borrowed.identities().identities().isEmpty else {
            throw ImageFailure.unexpectedIdentity
        }
        guard let kept = try appRemoteControlOperations().operation(operationId: operation),
              case .notSubmitted = kept.state else {
            throw ImageFailure.retainedResultMissing
        }

        try await appShutdown().wait()
        let reopened = try appOpenExisting(storageRoot: root.path)
        try await reopened.ready()
        _ = try await reopened.networkReady()
        guard try reopened.host().identityHash() == controller else {
            throw ImageFailure.controllerChanged
        }
        guard try await appConnectionProfiles().snapshot().profiles.isEmpty else {
            throw ImageFailure.unexpectedProfiles
        }
        try await appStop().wait()
        guard try appRemoteControlOperations().retire(operationId: operation) == .retired else {
            throw ImageFailure.retainedResultMissing
        }
        let review = try appPrepareReset()
        try await appReset(review: review)
        guard review.deletionStarted(),
              !FileManager.default.fileExists(atPath: root.appendingPathComponent(appInstallationDirectory()).path) else {
            throw ImageFailure.unexpectedIdentity
        }
        print("App image: API version, group profile, offline creation, saved connections, borrowed runtime, Remote Control results, reopen and reset passed.")
    }
}

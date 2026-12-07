import Foundation
import PrnsHostExpo

/// Product path selection only. Rust validates the installation and owns every
/// marker, controller key and domain file below this private platform root.
enum PrnsAppStorage {
  /// The private root in Application Support, excluded from device backups.
  static func root(create: Bool) throws -> URL {
    try PrnsPrivateRoot.prepare(in: applicationSupport(create: create), create: create)
  }

  /// Presence is a path fact, not proof that the installation is healthy.
  static func installationPresent() throws -> Bool {
    try PrnsPrivateRoot.contains(appInstallationDirectory(), in: applicationSupport(create: false))
  }

  private static func applicationSupport(create: Bool) throws -> URL {
    try FileManager.default.url(for: .applicationSupportDirectory, in: .userDomainMask,
      appropriateFor: nil, create: create)
  }
}

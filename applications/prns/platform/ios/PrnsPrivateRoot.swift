import Foundation

/// The app's private storage root. This only finds, creates and protects the
/// folder; Rust checks it and owns the installation and every file below it.
enum PrnsPrivateRoot {
  /// The root's name in Application Support.
  static let name = "prns-app"

  /// The root under `parent`. With `create`, a missing root is made readable by
  /// this app only; an existing one is reused, and Rust checks it before use.
  /// Whenever the root is a directory it is excluded from device backups: the
  /// keys and message stores below it are not encrypted by the app.
  static func prepare(in parent: URL, create: Bool, fileManager: FileManager = .default) throws -> URL {
    let root = parent.appendingPathComponent(name, isDirectory: true)
    if create {
      do {
        try fileManager.createDirectory(at: root, withIntermediateDirectories: false, attributes: attributes)
      } catch let error as CocoaError where error.code == .fileWriteFileExists { }
    }
    // Something else in the root's place is left for Rust to refuse.
    if try kind(of: root, fileManager: fileManager) == .typeDirectory {
      try excludeFromBackup(root)
    }
    return root
  }

  /// Whether `entry` exists in the root under `parent`. A final symbolic link
  /// counts as present and is not followed; opening the installation checks it.
  static func contains(_ entry: String, in parent: URL, fileManager: FileManager = .default) throws -> Bool {
    let path = parent.appendingPathComponent(name, isDirectory: true).appendingPathComponent(entry)
    return try kind(of: path, fileManager: fileManager) != nil
  }

  private static func excludeFromBackup(_ root: URL) throws {
    var root = root
    var values = URLResourceValues()
    values.isExcludedFromBackup = true
    try root.setResourceValues(values)
  }

  /// The type of the item at `url` without following a final symbolic link,
  /// or nil when nothing is there.
  private static func kind(of url: URL, fileManager: FileManager) throws -> FileAttributeType? {
    do {
      let attributes = try fileManager.attributesOfItem(atPath: url.path)
      return attributes[.type] as? FileAttributeType ?? .typeUnknown
    } catch let error as CocoaError where error.code == .fileReadNoSuchFile {
      return nil
    }
  }

  private static var attributes: [FileAttributeKey: Any] {
    #if os(iOS)
    [.posixPermissions: 0o700, .protectionKey: FileProtectionType.completeUntilFirstUserAuthentication]
    #else
    [.posixPermissions: 0o700]
    #endif
  }
}

import Foundation

@main
struct PrnsPrivateRootTests {
  enum Failure: Error, CustomStringConvertible {
    case check(String)
    var description: String { switch self { case .check(let message): return message } }
  }

  static func main() throws {
    try check("a created root is private and excluded from backups", creates)
    try check("an existing root is reused and excluded when it is opened", reusesAndExcludes)
    try check("opening without a root creates nothing", missingStaysMissing)
    try check("a file in the root's place is left for Rust to refuse", leavesAnObstruction)
    try check("presence is read without creating or following anything", presence)
    print("private root: 5 creation, backup and presence checks passed")
  }

  private static func check(_ name: String, _ body: (URL) throws -> Void) throws {
    let parent = FileManager.default.temporaryDirectory
      .appendingPathComponent("prns-private-root-\(UUID().uuidString)", isDirectory: true)
    try FileManager.default.createDirectory(at: parent, withIntermediateDirectories: false)
    defer { try? FileManager.default.removeItem(at: parent) }
    do { try body(parent) } catch { throw Failure.check("\(name): \(error)") }
  }

  private static func require(_ condition: Bool, _ message: String) throws {
    if !condition { throw Failure.check(message) }
  }

  private static func excluded(_ url: URL) throws -> Bool {
    try url.resourceValues(forKeys: [.isExcludedFromBackupKey]).isExcludedFromBackup ?? false
  }

  private static func creates(_ parent: URL) throws {
    let root = try PrnsPrivateRoot.prepare(in: parent, create: true)
    try require(root.lastPathComponent == PrnsPrivateRoot.name, "unexpected root name")
    let permissions = try FileManager.default.attributesOfItem(atPath: root.path)[.posixPermissions] as? NSNumber
    try require(permissions?.intValue == 0o700, "root permissions are \(String(describing: permissions))")
    try require(try excluded(root), "a created root is backed up")
    // A second create reuses the root.
    try FileManager.default.createDirectory(at: root.appendingPathComponent("v2"), withIntermediateDirectories: false)
    _ = try PrnsPrivateRoot.prepare(in: parent, create: true)
    try require(FileManager.default.fileExists(atPath: root.appendingPathComponent("v2").path), "a create replaced the root")
  }

  private static func reusesAndExcludes(_ parent: URL) throws {
    // A root made before backups were excluded.
    let earlier = parent.appendingPathComponent(PrnsPrivateRoot.name, isDirectory: true)
    try FileManager.default.createDirectory(at: earlier, withIntermediateDirectories: false)
    try require(!(try excluded(earlier)), "the fixture root is already excluded")
    let root = try PrnsPrivateRoot.prepare(in: parent, create: false)
    try require(try excluded(root), "an opened root is backed up")
  }

  private static func missingStaysMissing(_ parent: URL) throws {
    let root = try PrnsPrivateRoot.prepare(in: parent, create: false)
    try require(!FileManager.default.fileExists(atPath: root.path), "opening created the root")
  }

  private static func leavesAnObstruction(_ parent: URL) throws {
    let path = parent.appendingPathComponent(PrnsPrivateRoot.name)
    try Data("in the way".utf8).write(to: path)
    for create in [true, false] {
      let root = try PrnsPrivateRoot.prepare(in: parent, create: create)
      try require(try Data(contentsOf: root) == Data("in the way".utf8), "the obstruction changed")
      try require(!(try excluded(root)), "the obstruction was marked")
    }
  }

  private static func presence(_ parent: URL) throws {
    try require(!(try PrnsPrivateRoot.contains("v2", in: parent)), "a missing root reports an installation")
    let root = try PrnsPrivateRoot.prepare(in: parent, create: true)
    try require(!(try PrnsPrivateRoot.contains("v2", in: parent)), "an empty root reports an installation")
    try FileManager.default.createSymbolicLink(at: root.appendingPathComponent("v2"),
      withDestinationURL: parent.appendingPathComponent("elsewhere"))
    try require(try PrnsPrivateRoot.contains("v2", in: parent), "a dangling link is not reported")
    try FileManager.default.removeItem(at: root.appendingPathComponent("v2"))
    try FileManager.default.createDirectory(at: root.appendingPathComponent("v2"), withIntermediateDirectories: false)
    try require(try PrnsPrivateRoot.contains("v2", in: parent), "an installation is not reported")
    try require(!FileManager.default.fileExists(atPath: parent.appendingPathComponent("elsewhere").path),
      "presence created the link target")
  }
}

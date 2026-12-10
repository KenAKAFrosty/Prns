import Foundation
import PrnsHostExpo

/// The promise rejection for a failed start. Saved data written by another app
/// build gets its own code and a message with its format version, so the app
/// can offer a reset without parsing a Swift error description.
enum PrnsStartRejection {
  static let unsupportedInstallation = "ERR_PRNS_UNSUPPORTED_INSTALLATION"
  static let start = "ERR_PRNS_START"

  static func of(_ error: Error) -> (code: String, message: String) {
    if case AppBootstrapError.UnsupportedInstallation(let version) = error {
      return (unsupportedInstallation,
        "Saved data uses installation format \(version), which this build cannot open")
    }
    return (start, error.localizedDescription)
  }
}

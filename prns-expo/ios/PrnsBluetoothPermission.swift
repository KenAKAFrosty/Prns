import CoreBluetooth
import Foundation

/// Explicit OS permission request; ordinary status reads never construct a manager.
@MainActor
public final class PrnsBluetoothPermission: NSObject, @preconcurrency CBCentralManagerDelegate {
  private var manager: AnyObject?
  private var waiter: (request: UInt64, continuation: CheckedContinuation<Void, Never>)?
  private var requests: UInt64 = 0
  var authorization: () -> CBManagerAuthorization = { CBManager.authorization }
  var makeManager: (PrnsBluetoothPermission) -> AnyObject = { delegate in
    CBCentralManager(delegate: delegate, queue: .main, options: [CBCentralManagerOptionShowPowerAlertKey: false])
  }
  public enum Failure: Error { case requestInProgress }

  /// Returns once the user answered or the radio settled without asking, or throws
  /// `CancellationError` when the calling task is cancelled first.
  public func request() async throws {
    guard authorization() == .notDetermined else { return }
    guard waiter == nil else { throw Failure.requestInProgress }
    requests &+= 1
    let request = requests
    await withTaskCancellationHandler {
      await withCheckedContinuation { continuation in
        waiter = (request, continuation)
        if Task.isCancelled {
          finish(request)
        } else if manager == nil {
          manager = makeManager(self)
        }
      }
    } onCancel: {
      // This can run after the request settled and a newer one started waiting,
      // so it finishes only the request it belongs to.
      Task { @MainActor [weak self] in self?.finish(request) }
    }
    try Task.checkCancellation()
  }

  public func centralManagerDidUpdateState(_ central: CBCentralManager) {
    managerDidUpdate(state: central.state)
  }

  func managerDidUpdate(state: CBManagerState) {
    if let request = waiter?.request, Self.settles(authorization: authorization(), state: state) {
      finish(request)
    }
  }

  /// Unsupported or restricted hardware can settle while authorization stays undetermined.
  nonisolated static func settles(authorization: CBManagerAuthorization, state: CBManagerState) -> Bool {
    authorization != .notDetermined || (state != .unknown && state != .resetting)
  }

  private func finish(_ request: UInt64) {
    guard let current = waiter, current.request == request else { return }
    manager = nil
    waiter = nil
    current.continuation.resume()
  }
}

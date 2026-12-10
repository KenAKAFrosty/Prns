import CoreBluetooth

@main
struct PrnsBluetoothPermissionTests {
  @MainActor
  final class Fixture {
    let permission = PrnsBluetoothPermission()
    var authorization = CBManagerAuthorization.notDetermined
    var managers: [NSObject] = []
    var events: [String] = []

    init() {
      permission.authorization = { [unowned self] in authorization }
      permission.makeManager = { [unowned self] _ in
        let manager = NSObject()
        managers.append(manager)
        return manager
      }
    }

    func request(_ name: String) -> Task<Void, Error> {
      Task { @MainActor in
        do {
          try await permission.request()
          events.append("\(name) settled")
        } catch {
          events.append("\(name) \(error is CancellationError ? "cancelled" : "\(error)")")
          throw error
        }
      }
    }

    func waitForManagers(_ count: Int) async {
      for _ in 0..<100 where managers.count < count { await Task.yield() }
      precondition(managers.count == count, "expected \(count) managers, created \(managers.count)")
    }
  }

  @MainActor
  static func main() async {
    checkSettlementTable()
    await checkDecidedAuthorizationReturnsAtOnce()
    await checkSettlementResumesTheRequest()
    await checkCancellationResumesTheRequest()
    await checkStaleCancellationLeavesTheNextRequestWaiting()
    print("bluetooth permission: 9 settlement checks and 4 request lifecycle checks passed")
  }

  static func checkSettlementTable() {
    let states: [CBManagerState] = [.unknown, .resetting, .unsupported, .unauthorized, .poweredOff, .poweredOn]
    let undetermined = states.map { PrnsBluetoothPermission.settles(authorization: .notDetermined, state: $0) }
    precondition(undetermined == [false, false, true, true, true, true], "undetermined: \(undetermined)")
    for authorization in [CBManagerAuthorization.allowedAlways, .denied, .restricted] {
      precondition(states.allSatisfy { PrnsBluetoothPermission.settles(authorization: authorization, state: $0) })
    }
  }

  @MainActor
  static func checkDecidedAuthorizationReturnsAtOnce() async {
    let fixture = Fixture()
    fixture.authorization = .denied
    _ = await fixture.request("decided").result
    precondition(fixture.events == ["decided settled"] && fixture.managers.isEmpty, "\(fixture.events)")
  }

  @MainActor
  static func checkSettlementResumesTheRequest() async {
    let fixture = Fixture()
    let first = fixture.request("first")
    await fixture.waitForManagers(1)
    let concurrent = await fixture.request("concurrent").result
    guard case .failure(PrnsBluetoothPermission.Failure.requestInProgress) = concurrent else {
      fatalError("a second request did not report the one in progress")
    }
    fixture.permission.managerDidUpdate(state: .unknown)
    await Task.yield()
    fixture.authorization = .allowedAlways
    fixture.permission.managerDidUpdate(state: .unknown)
    _ = await first.result
    precondition(fixture.events == ["concurrent requestInProgress", "first settled"], "\(fixture.events)")
    weak let released = fixture.managers.removeFirst()
    precondition(released == nil, "the settled request kept its manager")
  }

  @MainActor
  static func checkCancellationResumesTheRequest() async {
    let fixture = Fixture()
    let cancelled = fixture.request("cancelled")
    await fixture.waitForManagers(1)
    cancelled.cancel()
    _ = await cancelled.result
    weak let released = fixture.managers.removeFirst()
    precondition(released == nil, "the cancelled request kept its manager")
    let next = fixture.request("next")
    await fixture.waitForManagers(1)
    fixture.permission.managerDidUpdate(state: .poweredOff)
    _ = await next.result
    precondition(fixture.events == ["cancelled cancelled", "next settled"], "\(fixture.events)")
  }

  /// A cancellation that arrives after its request settled must not resume a newer request.
  @MainActor
  static func checkStaleCancellationLeavesTheNextRequestWaiting() async {
    let fixture = Fixture()
    let first = fixture.request("first")
    await fixture.waitForManagers(1)
    fixture.permission.managerDidUpdate(state: .poweredOn)
    first.cancel()
    let settleLater = Task { @MainActor in
      for _ in 0..<10 { await Task.yield() }
      fixture.events.append("second still waiting")
      fixture.permission.managerDidUpdate(state: .poweredOn)
    }
    do {
      try await fixture.permission.request()
      fixture.events.append("second settled")
    } catch {
      fatalError("the second request failed: \(error)")
    }
    await settleLater.value
    _ = await first.result
    precondition(fixture.events == ["first cancelled", "second still waiting", "second settled"], "\(fixture.events)")
  }
}

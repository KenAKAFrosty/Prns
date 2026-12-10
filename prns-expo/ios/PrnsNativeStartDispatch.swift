import Foundation

/// Queue work only: startup authority and generation remain with the Bluetooth
/// coordinator. Restoration is scheduled directly by native launch, before JS.
public enum PrnsNativeStartDispatch {
  /// Validates on the main actor once the work queued before this call has run,
  /// then runs `prepare` and `start` on `queue`, validating again after
  /// `prepare`. Each validation and the queueing of the step it admits happen in
  /// one main-actor turn, so a Stop on the main actor either fails the validation
  /// or is ordered after that step. Nothing waits synchronously, so the main
  /// thread may itself wait on `queue`. `queue` must not target the main queue:
  /// filesystem preparation, supervisor locking and manager creation may block.
  public static func enqueue<Output>(
    on queue: DispatchQueue,
    validate: @escaping @MainActor () throws -> Void,
    prepare: (() throws -> Void)?,
    start: @escaping () throws -> Output,
    completion: @escaping @MainActor (Result<Output, Error>) -> Void
  ) {
    Task { @MainActor in
      let result: Result<Output, Error>
      do {
        try await perform(on: queue) {}
        try validate()
        if let prepare {
          try await perform(on: queue, prepare)
          try validate()
        }
        result = .success(try await perform(on: queue, start))
      } catch {
        result = .failure(error)
      }
      completion(result)
    }
  }

  @MainActor
  private static func perform<Value>(on queue: DispatchQueue, _ body: @escaping () throws -> Value) async throws -> Value {
    try await withCheckedThrowingContinuation { continuation in
      queue.async(flags: .barrier) { continuation.resume(with: Result { try body() }) }
    }
  }
}

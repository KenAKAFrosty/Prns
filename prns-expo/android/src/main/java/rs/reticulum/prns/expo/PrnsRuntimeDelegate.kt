package rs.reticulum.prns.expo

import android.app.Notification
import android.app.PendingIntent
import android.app.Service
import android.content.pm.ServiceInfo

/** How native startup settled. Responses stay opaque; codecs belong to the caller. */
sealed interface PrnsRuntimeStart {
  /** The native owner is ready; the start request resolves with [response]. */
  data class Running(val response: Any?) : PrnsRuntimeStart

  /**
   * The native owner is ready but a transport could not attach. The SDK keeps the
   * owner and its reopen input, and rejects the start request with [reason].
   */
  data class TransportFailed(val reason: String) : PrnsRuntimeStart

  /** No native owner is running. The SDK cleans up and resolves the request with [response]. */
  data class NotRunning(val response: Any?, val reason: String?) : PrnsRuntimeStart
}

/** How native shutdown settled. */
sealed interface PrnsRuntimeStop {
  /** Native work, including on reset, has fully drained. */
  data class Drained(val response: Any?) : PrnsRuntimeStop

  /** Native work is still draining; the SDK keeps the owner so Stop can be retried. */
  data object Draining : PrnsRuntimeStop
}

/** Lifecycle states reported through [PrnsForegroundRuntime]. */
enum class PrnsRuntimeState { Starting, Running, Stopping, Stopped, Failed }

/**
 * Native startup configuration, independent of React and its lifetime.
 * A service subclass constructs this delegate on process restoration. Keep
 * credentials in native storage, never in an Intent or persisted input bytes.
 *
 * Entry points must return promptly. Stop must fence an outstanding Start, and a
 * repeated Stop must observe its drain. The SDK delivers exactly one completion
 * per call on its lifecycle executor.
 */
interface PrnsRuntimeDelegate {
  val bluetoothEnabled: Boolean get() = true
  val notificationId: Int
  val foregroundServiceType: Int get() = ServiceInfo.FOREGROUND_SERVICE_TYPE_CONNECTED_DEVICE
  fun notification(service: Service, stop: PendingIntent): Notification
  fun savedInput(): ByteArray?
  fun saveInput(input: ByteArray)
  fun clearInput()
  fun start(input: ByteArray, completion: (Result<PrnsRuntimeStart>) -> Unit)
  fun stop(reset: Boolean, completion: (Result<PrnsRuntimeStop>) -> Unit)
}

/** Opt in to replace only the Bluetooth attachment, retaining every other host service. */
interface PrnsBluetoothRuntimeDelegate : PrnsRuntimeDelegate {
  fun detachBluetooth(completion: (Result<Unit>) -> Unit)
  fun attachBluetooth(completion: (Result<Unit>) -> Unit)
}

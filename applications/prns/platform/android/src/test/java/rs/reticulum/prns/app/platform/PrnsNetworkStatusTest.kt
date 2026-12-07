package rs.reticulum.prns.app.platform

import org.junit.Assert.*
import org.junit.Test
import rs.reticulum.prns.service.runtime.ServiceCleanupRetry
import rs.reticulum.prns.service.runtime.ServiceNetworkFailure
import rs.reticulum.prns.service.runtime.ServiceNetworkStatus

class PrnsNetworkStatusTest {
  private val failure = ServiceNetworkFailure.HostStop("test")
  private val statuses = listOf(
    ServiceNetworkStatus.Offline,
    ServiceNetworkStatus.Starting(3uL),
    ServiceNetworkStatus.Ready(3uL),
    ServiceNetworkStatus.Stopping(3uL),
    ServiceNetworkStatus.Failed(3uL, failure),
    ServiceNetworkStatus.Unresolved(3uL, failure, ServiceCleanupRetry.AVAILABLE),
  )

  @Test fun onlyAStartedHostHasAGeneration() {
    assertEquals(listOf(null, 3uL, 3uL, 3uL, 3uL, 3uL), statuses.map { it.generation() })
  }

  @Test fun onlyAReadyHostCanTakeABluetoothChange() {
    assertEquals(listOf(null, null, 3uL, null, null, null), statuses.map { it.readyGeneration() })
  }

  @Test fun transportsGoOnlyOnceNoHostIsRunning() {
    // A failed host has stopped; an unresolved one may still hold its transports.
    assertEquals(listOf(true, false, false, false, true, false), statuses.map { it.hostReleased() })
  }
}

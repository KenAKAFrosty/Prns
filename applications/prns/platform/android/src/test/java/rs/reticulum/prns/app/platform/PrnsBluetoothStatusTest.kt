package rs.reticulum.prns.app.platform

import org.junit.Assert.assertEquals
import org.junit.Test
import rs.reticulum.prns.expo.PrnsBluetoothAvailability

class PrnsBluetoothStatusTest {
  @Test fun everyAvailabilityHasTheNameTheTypeScriptStatusDeclares() {
    // src/types.ts: "unknown" | "unsupported" | "off" | "locationOff" | "ready"
    assertEquals(
      listOf("unknown", "unsupported", "off", "locationOff", "ready"),
      PrnsBluetoothAvailability.entries.map { it.statusName() },
    )
  }
}

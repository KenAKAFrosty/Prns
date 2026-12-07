package rs.reticulum.prns.app.platform

import rs.reticulum.prns.expo.PrnsBluetoothAvailability

/** The availability names `@prns/app-platform` reports to JavaScript. */
internal fun PrnsBluetoothAvailability.statusName(): String = when (this) {
  // The radio cannot be read without permission; the authorization field says why.
  PrnsBluetoothAvailability.PermissionMissing -> "unknown"
  PrnsBluetoothAvailability.Unsupported -> "unsupported"
  PrnsBluetoothAvailability.Off -> "off"
  PrnsBluetoothAvailability.LocationOff -> "locationOff"
  PrnsBluetoothAvailability.Ready -> "ready"
}

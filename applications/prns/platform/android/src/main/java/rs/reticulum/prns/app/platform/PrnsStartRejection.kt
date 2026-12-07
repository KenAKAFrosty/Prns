package rs.reticulum.prns.app.platform

import rs.reticulum.prns.chat.app.AppBootstrapException

/** The promise rejection for a failed start. Saved data written by another app
 * build gets its own code and a message with its format version, so the app can
 * offer a reset without parsing an exception message. */
internal data class PrnsStartRejection(val code: String, val message: String?) {
  companion object {
    const val UNSUPPORTED_INSTALLATION = "ERR_PRNS_UNSUPPORTED_INSTALLATION"
    const val START = "ERR_PRNS_START"

    fun of(error: Throwable): PrnsStartRejection =
      if (error is AppBootstrapException.UnsupportedInstallation) {
        PrnsStartRejection(UNSUPPORTED_INSTALLATION,
          "Saved data uses installation format ${error.version}, which this build cannot open")
      } else {
        PrnsStartRejection(START, error.message)
      }
  }
}

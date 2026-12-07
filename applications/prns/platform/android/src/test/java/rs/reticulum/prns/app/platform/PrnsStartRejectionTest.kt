package rs.reticulum.prns.app.platform

import org.junit.Assert.assertEquals
import org.junit.Test
import rs.reticulum.prns.chat.app.AppBootstrapException

class PrnsStartRejectionTest {
  @Test fun dataFromAnotherBuildHasItsOwnCodeAndVersion() {
    val rejection = PrnsStartRejection.of(AppBootstrapException.UnsupportedInstallation(2u))
    assertEquals(PrnsStartRejection.UNSUPPORTED_INSTALLATION, rejection.code)
    assertEquals("Saved data uses installation format 2, which this build cannot open", rejection.message)
  }

  @Test fun otherFailuresKeepTheStartCodeAndMessage() {
    val rejection = PrnsStartRejection.of(IllegalStateException("Start was cancelled by Stop"))
    assertEquals(PrnsStartRejection(PrnsStartRejection.START, "Start was cancelled by Stop"), rejection)
  }
}

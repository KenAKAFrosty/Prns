package rs.reticulum.prns.expo

import android.content.Context
import android.content.pm.PackageManager
import org.junit.Assert.assertEquals
import org.junit.Test
import org.mockito.Mockito.anyString
import org.mockito.Mockito.mock
import org.mockito.Mockito.`when`

class PrnsBluetoothEnvironmentTest {
  @Test
  fun missingPermissionIsReportedAsPermissionMissing() {
    val context = mock(Context::class.java)
    `when`(context.checkSelfPermission(anyString())).thenReturn(PackageManager.PERMISSION_DENIED)
    assertEquals(PrnsBluetoothAvailability.PermissionMissing, PrnsBluetoothEnvironment.availability(context))
  }
}

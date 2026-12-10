// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) 2026 The Prns Authors
//
// Fork of personal-hopspot/mobile/android/app/src/main/java/org/personal/hopspot/AndroidDiscoveryVersionMetadata.kt; fixes there apply here too.

package rs.reticulum.prns.expo

internal enum class AndroidDiscoveryVersionMetadata {
    ImplicitV1,
    ExplicitV1;

    companion object {
        private const val EXPLICIT_VERSION_MINIMUM_API = 21

        fun forApiLevel(apiLevel: Int): AndroidDiscoveryVersionMetadata =
            if (apiLevel >= EXPLICIT_VERSION_MINIMUM_API) ExplicitV1 else ImplicitV1
    }
}

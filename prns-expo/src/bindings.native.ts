import "@ubjs/react-native";
import { requireNativeModule } from "expo-modules-core";
import bindings, { bindingContract } from "./generated/prns_host_uniffi";
import nativeModule from "./generated/prns_host_uniffi-ffi";
import { NATIVE_IMAGE } from "./generated/native-image.generated";
import { HOST_SEMANTIC_FINGERPRINT } from "./generated/contract.generated";
import { REMOTE_CONTROL_SEMANTIC_FINGERPRINT } from "personal-rns/remote-control";
import { PrnsExpoError } from "./errors";

const platform = requireNativeModule<{ nativeImage: string }>("PrnsHostPlatform");
if (platform.nativeImage !== NATIVE_IMAGE) {
  throw new PrnsExpoError("NativeImageMismatch", `PRNS native image mismatch: JS requires ${NATIVE_IMAGE}, installed ${platform.nativeImage}`);
}
bindings.initialize();
// Without the runtime patch, native object and future cleanup can run on a
// garbage-collector thread or after a reload destroyed the JS runtime.
if (typeof nativeModule().$uniffiBlessPointer !== "function") {
  throw new PrnsExpoError("RuntimeUnpatched", "@ubjs/react-native lacks the personal-rns-expo runtime patch; apply patches/@ubjs+react-native+0.31.0-6.patch and rebuild the native application");
}
const contract = bindingContract();
if (contract.semanticFingerprint !== HOST_SEMANTIC_FINGERPRINT) {
  throw new PrnsExpoError("HostContractMismatch", "PRNS host contract mismatch; rebuild the native application");
}
if (contract.remoteControlFingerprint !== REMOTE_CONTROL_SEMANTIC_FINGERPRINT) {
  throw new PrnsExpoError("RemoteControlContractMismatch", "PRNS RemoteControl contract mismatch; rebuild the native application");
}
export * from "./generated/prns_host_uniffi";
export { default } from "./generated/prns_host_uniffi";

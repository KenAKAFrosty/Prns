# Expo host example

This app opens a persistent PRNS host, shows its state, connects to an editable
TCP peer and stops the host. It installs the SDK from this checkout. First follow
step 1 of the [SDK guide](../README.md#use-it-in-your-expo-app) to build the core
package, the native image and the SDK's `dist/`.

From this directory:

```sh
npm ci
npm run android -- --device
# Or, for an iOS simulator:
npm run ios
```

The app's `postinstall` applies the SDK's [runtime patch](../README.md#runtime-patch)
to `@ubjs/react-native` `0.31.0-6` with the dev-only `patch-package`. If install
scripts are disabled, run `npm run patch:runtime` before a native build; running
it again is safe. Rebuild the SDK with `./tools/prns run build.expo.package` after
changing its sources.

Expo Go cannot load the native image. Installing on an iPhone needs your own
signing configuration. Keep the Expo 58 template's `SceneDelegate` integration
when customizing the native iOS project.

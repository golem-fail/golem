### expo-updates
<!-- summary: Serve the checkout's JS to a reused Expo build as an update -->

`updates = "expo"` runs the checkout's JS on a reused Expo build. With `EAS_MATCH=fingerprint`, a build is reused while native code is unchanged, but it runs the JS it was built from. golem can give that build the checkout's JS the way a released app gets new JS: as an expo-updates update, served from your machine. The build stays as it is, and new images work too.

1. Add a test variant to your app config, chosen by an environment variable that a build profile sets (here `APP_VARIANT`, set in the profile's `env` in `eas.json`):

   ```js
   // app.config.js
   module.exports = ({ config }) => {
     if (process.env.APP_VARIANT !== 'test') return config;
     return {
       ...config,
       runtimeVersion: { policy: 'fingerprint' },
       updates: {
         url: 'http://localhost:8090/manifest',
         checkAutomatically: 'ON_LOAD',
         fallbackToCacheTimeout: 30000,
       },
       plugins: ['./plugins/golem-localhost-cleartext.js', ...(config.plugins || [])],
     };
   };
   ```

   The app needs `expo-updates`. The variant's config differs from your other profiles', so it has its own fingerprint and its own builds: one per platform each time native code changes. Don't sign its updates.

2. On Android, a release build refuses plain HTTP, even to `localhost`. golem has a config plugin that allows it to `localhost` and `127.0.0.1` only. Write it into the app's project directory, where step 1's config looks for it:

   ```bash
   golem install-script --expo-updates-plugin
   ```

   It writes `plugins/golem-localhost-cleartext.js` (pass a directory to write it elsewhere), and leaves a file that differs from it alone unless you add `--force`.

   Expo runs config plugins in reverse order, so list golem's first: it then runs last, after any plugin of yours that sets a network security config. It replaces that config in the test variant's build, so certificate pinning and user CAs (for a proxy such as Proxyman or Charles) don't apply there, and prebuild warns when it does.

   iOS needs nothing: Expo's generated `Info.plist` already allows local networking. An app whose config overrides `ios.infoPlist` must keep `NSAppTransportSecurity.NSAllowsLocalNetworking` set to `true`.

3. In golem.toml, give the app the profile and the port in `updates.url`:

   ```toml
   [[apps]]
   name = "app"
   profile = "test"
   bundle = "com.example.app"
   install_script = "scripts/install-app.sh"
   install_env = { EXPO_BUILD_MODE = "eas", EAS_PROFILE = "test", EAS_MATCH = "fingerprint" }
   updates = "expo"
   updates_port = 8090
   ```

`golem run --profile test` then installs the build as before, exports the checkout's JS with the environment the build had (the profile's `env`, and its EAS `environment` when it names one), and serves it on `updates_port`. golem checks every launch of the app, including a relaunch and a launch after `clear_data`. A launch that did not take the update fails with `A505`, which names the cause: the app never asked (check the port in `updates.url`, and the plugin on Android), its runtime version is not the export's (the export or the build used another environment), its config does not wait for the update on launch (`fallbackToCacheTimeout` must be above 0, or the app runs its own JS), or it did not download the update. If something else holds `updates_port`, the run fails with `H409` and names it: golem never serves on another port, because the app would run its own JS without any error.

**Local builds.** The steps above reuse an EAS build. A local build (`EXPO_BUILD_MODE=local`) builds again on every source change, JS included. Add `LOCAL_MATCH = "fingerprint"` to `install_env` and the script keeps the last local build while the app's runtime version (its native fingerprint) is unchanged: a JS-only change then installs that build again and serves it the new JS, in seconds instead of a build. This needs the fingerprint policy from step 1 (`runtimeVersion: { policy: 'fingerprint' }`): under another policy the runtime version stays the same when native code changes, so the script builds every time. `golem run --rebuild` builds anyway.

Good to know:

- Changing `updates_port`, or the plugin list, changes the fingerprint and needs a new build. A change to the plugin file alone does not, so rebuild with `golem run --rebuild` after one.
- `clear_data` removes the downloaded update, so the next launch downloads it again.
- `--no-build` serves the last export golem made, which can be older than the checkout.
- iOS simulators reach the server alike, so golem checks their launches one at a time: a launch waits while another simulator's is checked, a few seconds when it takes the update.
- Simulators and emulators only. `golem session` does not serve updates.

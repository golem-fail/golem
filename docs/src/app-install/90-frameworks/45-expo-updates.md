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
       plugins: [...(config.plugins || []), './plugins/golem-localhost-cleartext.js'],
     };
   };
   ```

   The app needs `expo-updates`. The variant's config differs from your other profiles', so it has its own fingerprint and its own builds: one per platform each time native code changes. Don't sign its updates.

2. On Android, a release build refuses plain HTTP, even to `localhost`. This plugin allows it to `localhost` and `127.0.0.1` only. Save it as `plugins/golem-localhost-cleartext.js`:

   ```js
   const { withAndroidManifest, withDangerousMod } = require('expo/config-plugins');
   const fs = require('fs');
   const path = require('path');

   const XML = `<?xml version="1.0" encoding="utf-8"?>
   <network-security-config>
     <domain-config cleartextTrafficPermitted="true">
       <domain includeSubdomains="false">localhost</domain>
       <domain includeSubdomains="false">127.0.0.1</domain>
     </domain-config>
   </network-security-config>
   `;

   module.exports = (config) => {
     config = withDangerousMod(config, ['android', async (c) => {
       const dir = path.join(c.modRequest.platformProjectRoot, 'app/src/main/res/xml');
       fs.mkdirSync(dir, { recursive: true });
       fs.writeFileSync(path.join(dir, 'golem_network_security_config.xml'), XML);
       return c;
     }]);
     return withAndroidManifest(config, (c) => {
       c.modResults.manifest.application[0].$['android:networkSecurityConfig'] =
         '@xml/golem_network_security_config';
       return c;
     });
   };
   ```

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

Good to know:

- Changing `updates_port`, or the plugin list, changes the fingerprint and needs a new build. A change to the plugin file alone does not, so rebuild with `golem run --rebuild` after one.
- `clear_data` removes the downloaded update, so the next launch downloads it again.
- `--no-build` serves the last export golem made, which can be older than the checkout.
- Simulators and emulators only. `golem session` does not serve updates.

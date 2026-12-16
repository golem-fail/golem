### expo
<!-- summary: Expo prebuild and a local Release build, or EAS; golem run --dev -->

Expo / React Native, one script for both platforms. `EXPO_BUILD_MODE` picks the build:

- `local` (default): `expo prebuild`, then a **Release** native build, then `simctl` or `adb` install. The build embeds the JS bundle, so the app runs without Metro. It needs no Expo account and no signing account on a simulator or emulator. `EXPO_BUILD_CONFIGURATION=Debug` builds Debug instead, which loads its JS from a dev server: for `golem run --dev`.
- `eas`: an EAS cloud build, downloaded and installed. See **EAS builds** below.

`golem install-script` picks the package manager from the nearest lockfile: in the app's folder, or a folder above it up to the repo root, where a workspace keeps it. It takes the bundle id from `app.json`, as a `{ ios, android }` table when `ios.bundleIdentifier` and `android.package` differ, and leaves `IOS_SCHEME` empty, so the script reads the scheme from the project that `expo prebuild` generates. The script reinstalls dependencies when any of those lockfiles changes.

With no `SENTRY_AUTH_TOKEN`, the script sets `SENTRY_DISABLE_AUTO_UPLOAD=true`, so a Release build of an app that uses `@sentry/react-native` doesn't fail trying to upload source maps. Set `SENTRY_DISABLE_AUTO_UPLOAD=false` to upload with a token from `sentry.properties`.

The template is for Expo only: it needs `expo prebuild`. A **bare React Native** project (no `expo` dependency) commits its own `ios/` and `android/`; use **native-ios** and **native-android** for it.

**EAS builds.** With `EXPO_BUILD_MODE=eas`, the script reuses a finished build of the code under test and starts a cloud build only when there is none. `EAS_MATCH` says which build counts:

- `commit` (default): a build of the commit checked out here. Reruns and other jobs on the same commit reuse it, and each new commit starts a build. With uncommitted changes, the script warns: the build does not have them.
- `fingerprint`: a build whose native fingerprint matches this code. `eas fingerprint:generate` computes it from the dependencies, the config and the native files, not from the JS. The build's JS bundle can therefore be older than the code under test, so use this only for an app that gets its JS from EAS Update. This mode reads the project's `node_modules`, so the script installs dependencies first.
- `latest`: the newest finished build on the profile, whatever code it came from. It is the fastest, and it can test other code.

`golem run --rebuild` skips the lookup and always starts a build. golem's own tests run this mode against a stand-in for `eas`, not a real EAS account, so try it on your project first.

`EAS_PROFILE` names the profile in `eas.json` (default `preview`). On a simulator or emulator, the app has to run on its own, so the profile must not be a dev client, which needs Metro. An iOS simulator also needs a simulator build, and an Android emulator an APK:

```json
{
  "build": {
    "preview": {
      "distribution": "internal",
      "developmentClient": false,
      "ios": { "simulator": true },
      "android": { "buildType": "apk" }
    }
  }
}
```

On a physical iPhone, use a profile without `ios.simulator`, with a device registered for internal distribution.

The script needs `eas-cli` on PATH and an Expo login. In CI, set `EXPO_TOKEN` to an Expo access token, for example through `install_env`. On your own machine, `eas login` is enough.

**Iterating on JS: `golem run --dev`.** A Release build embeds the bundle, so each JS change needs a native rebuild. Instead:

1. Build and install a Debug build once: `npx expo run:ios` or `npx expo run:android`.
2. Keep `npx expo start` running.
3. Run `golem run --dev`. golem skips the build. Each flow relaunches the app, which loads the current bundle from the dev server.

golem.toml can do the first two steps. Under `--dev`, golem runs the install script for an app that is missing from the device, and never replaces one that is there. An `[[apps]]` entry's `dev_server` is the command that starts the dev server, run from the project root with `dev_server_env` added to your environment:

```toml
[[apps]]
name = "app"
profile = "dev"
bundle = "com.example.app"
install_script = "scripts/install-app.sh"
install_env = { EXPO_BUILD_CONFIGURATION = "Debug" }  # or EAS: EXPO_BUILD_MODE = "eas", EAS_PROFILE = "development"
dev_server = "cd apps/mobile && npx expo start"
dev_server_env = { EXPO_PUBLIC_TARGET_ENV = "staging" }
```

`golem run --dev --profile dev` then installs the Debug build if it is missing, and runs `dev_server` (with `RCT_METRO_PORT` set to `--dev-port`) if no server answers there. A server already running is used and left running. One golem started is shared by every `--dev` run, and stopped after the last; its output goes to `.golem/dev-server-<port>.log`. If it exits, or does not answer within `--dev-wait`, the run fails with `H503` and the end of that log. A run without `--dev` replaces the dev build. golem does not rebuild it when native code changes: delete the app, and the next `--dev` run installs it.

**A dev client works too** (`expo-dev-client`, EAS development builds). It opens its own launcher at launch, not the app. golem knows one by its `exp+<slug>` URL scheme and its dev launcher: a release build has the scheme but not the launcher. Under `--dev`, each time golem starts the app (before each flow, or a `launch` of a stopped app, as after `stop` or `clear_data`), it opens the dev client's link to `http://localhost:<dev-port>` and waits until the dev server reports the bundle loaded. The link turns off the developer menu's onboarding, Tools button and menu at launch, which would cover the app. A `launch` of a running app only brings it to the front. So a flow needs no `open_link` for dev mode. If the bundle does not load, the launch fails and names the link.

If the dev server does not answer, golem fails with `H503`. Use `--dev` for local work only: a CI run should test the artifact that ships. It works on simulators and emulators; a physical device also needs `adb reverse tcp:8081 tcp:8081` or a LAN host that the device can reach.

**Broken JS fails with `A501`, not as a failing test:**

- Before any flow, `--dev` asks the dev server for the bundle. A build error stops the run and quotes it (`SyntaxError: App.tsx: Unexpected token (9:15)`). On iOS this is the only signal, because the error overlay shows nothing golem can read.
- A step that fails while React Native's error overlay shows reports `A501` with the overlay's message. This covers the native redbox (the bundle never ran; Android only, an iOS simulator stays blank) and the JS LogBox (the app threw after it mounted; both platforms, with the source position, `boom at App.tsx (35:43)`).

golem ignores a LogBox that is minimized to its badge, or that shows a console warning or error: the app under it still works.

To run the checkout's JS on a reused build, see [expo-updates](#expo-updates).

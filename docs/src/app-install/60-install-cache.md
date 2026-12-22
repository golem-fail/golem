## Install cache
<!-- summary: golem installs once per app and device, and when it installs again -->

**In one run,** golem runs an app's install script at most once per device. After a failed install, the other flows for that app and device skip, with the reason. The golem daemon carries this over to the next run only when the source fingerprint (below) is the same and the run is not `--rebuild`.

**Across runs,** `.golem/install-cache.json` remembers each install. A later `golem run` skips the build and the install when all three checks pass:

1. The app is on the device.
2. The app's install time on the device is the cached one. A reinstall by another tool (Xcode Run, `simctl install`) fails this check.
3. The source fingerprint is the cached one. It changes with a new commit, or with a change to any file that `.gitignore` does not exclude, tracked or not. Without git, only file changes count. golem's own `.golem/` folder and the `--output-dir` are left out, so a run's results never change the next run's fingerprint.

A hit prints `skipped (cache hit)`. A miss builds and installs, and prints why:

- `source fingerprint changed (git:abc → git:def)`: a commit or an edit. A dirty tree shows a suffix, `git:abc1234+0a1b`.
- `device install-time differs`: another tool reinstalled the app.
- `bundle no longer installed on device`: the simulator was reset, or the app was removed.
- `fingerprint unavailable`: golem could not compute one.

A first install, with no cache entry, prints no reason.

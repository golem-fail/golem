### Auto-Boot Behaviour
<!-- summary: golem boots a matching shut-down device; headless on Android -->

When no booted device matches a slot but a matching simulator/emulator is shut down, golem boots it and waits until it is ready.

Emulators that golem boots on Android run headless — no window. To watch a device, boot it yourself before the run (golem reuses a booted device instead of starting another), or on iOS open `Simulator.app` (Xcode 26) or DeviceHub (Xcode 27), which shows the simulators golem boots. Quitting DeviceHub shuts its simulators down, so keep it open for the run. golem is tested on Xcode 26; Xcode 27 support is tracked in [#538](https://github.com/golem-fail/golem/issues/538).

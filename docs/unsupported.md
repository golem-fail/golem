# Unsupported

*Cracks in the clay.*

← [Back to README](../README.md)

- **Device orientation control.** Programmatic device rotation is not supported on either platform: iOS allows it only from inside the app, and the Android emulator does not reliably honour it. The [`rotate`](actions-reference.md#rotate--rotate-gesture) action exists only as a multi-touch *gesture* (`{ action = "rotate", on = ..., rotation = 90.0 }`) — there is no device-orientation variant.

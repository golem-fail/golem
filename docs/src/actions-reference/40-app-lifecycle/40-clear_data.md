### `clear_data` — Clear app data

Clear the app's storage and cache. Without `app`, the flow's first app.

```toml
{ action = "clear_data", app = "app" }
```

iOS: simulator only; gate on `_hardware`. Android works on emulators and physical devices.

What it resets:

| | Android (`pm clear`) | iOS simulator |
|---|---|---|
| App files, cache, preferences | yes | yes: the data container, WebKit storage included |
| Runtime permissions | yes, notifications included | camera, photos, location, tracking and the other privacy grants (`simctl privacy reset all`) |
| Notification permission | yes | **no**: iOS keeps it outside the app's privacy grants |
| Keychain, app-group containers | n/a | no |

So after `clear_data` on iOS, the notification prompt does not show again. To see it, launch with `permissions = { notifications = "ask" }` (see [App permissions](#app-permissions)).

To reset state on a physical iOS device, either drive the app's own "sign out" / "reset" affordance, or reinstall it (the install script runs before every flow; `GOLEM_REBUILD` forces a fresh build). Gate the step on device class if one flow must cover both:

```toml
[[block.branch]]
if_var = "_hardware"
equals = "virtual"
goto = "wipe_via_clear_data"
[[block.branch]]
if_var = "_hardware"
equals = "real"
goto = "wipe_via_app_ui"
```

## The device's browser
<!-- summary: `browser` is Safari or Chrome, driven like any app; open_link app = "browser" -->

A flow can leave the app for the device's browser and come back: a web page that links into the app, or a page the app sends the user to. `browser` names the browser on every platform, Safari on iOS and Chrome on Android, with no `[[apps]]` entry:

```toml
steps = [
  { action = "open_link", url = "https://example.com/offer", app = "browser" },
  { action = "tap", on_text = "Open in the app" },
  # Safari asks before it opens another app; Chrome doesn't.
  { action = "accept_alert", if_fail = "ignore" },
  # Read the app again: it is already in front, so this doesn't restart it.
  { action = "launch", app = "app" },
  { action = "assert_visible", on_text = "Offer applied" },
]
```

- golem reads the page on screen, the active tab, as it reads an in-app WebView: the same selectors, the same visibility rules. Switching tabs through the browser's own UI is not supported.
- golem never installs, resets or clears the browser: its tabs, cookies and logins carry over between flows.
- `[[apps]]` or `[[flow.apps]]` can give `browser` a bundle, to use another browser.
- On Android, golem gets past Chrome's first-run screens the first time it opens Chrome.

A sign-in or browser sheet the app shows over itself is not the browser app. See [Sign-in and browser sheets](#sign-in-and-browser-sheets).

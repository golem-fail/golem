## Sign-in and browser sheets
<!-- summary: A sign-in or browser sheet over the app is driven as part of the app -->

An app often signs in, or shows a web page, in a browser sheet over itself: `ASWebAuthenticationSession` or `SFSafariViewController` on iOS, a Custom Tab on Android. A flow drives the sheet as part of the app, with the same steps and selectors and no `launch` to switch to it:

```toml
steps = [
  { action = "tap", on_text = "Sign in" },
  # iOS asks first: “App” Wants to Use “example.com” to Sign In
  { action = "accept_alert", if_fail = "ignore" },
  { action = "type", on_accessibility_label = "email", input = "${email}" },
  { action = "tap", on_text = "Continue" },
  { action = "assert_visible", on_text = "Welcome" },   # back in the app
]
```

- While the sheet shows, it covers the app: the app's elements leave the visible tree, as they do under an alert.
- On iOS, golem reads the sheet's page as it reads an in-app WebView.
- On Android, Chrome reports a page's form field by its `id`, not its label or placeholder. `on_accessibility_label = "<id>"` selects it on both platforms when the field has no `aria-label`.
- The accessibility audit skips the sheet: its controls are the OS's, and its page may be the sign-in provider's.
- A fresh emulator's Chrome shows a first-run screen the first time it opens. A flow on CI can tap past it: `{ action = "tap", on_text = "Stay signed out", if_fail = "ignore", timeout = 3000 }`.

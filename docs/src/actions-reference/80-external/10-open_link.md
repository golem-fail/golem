### `open_link` — Open URL or deep link

Open a URL or deep link on the device.

```toml
{ action = "open_link", url = "https://example.com" }
{ action = "open_link", url = "myapp://profile/123" }
```

On iOS, the first time a custom URL scheme is opened from outside the app, the system asks
"Open in <App>?". It remembers once Open is tapped, so whether the prompt shows depends on the
simulator's history. Answer it after the link, and let the step pass when it doesn't show:

```toml
{ action = "open_link", url = "myapp://profile/123" },
{ action = "accept_alert", if_fail = "ignore" },
```

A prompt left unanswered stays up after the flow ends, over every app. The next flow's steps then
fail with EF423, naming the alert as left by an earlier flow.


### Step Options
<!-- summary: timeout, auto_scroll, if_fail, retry, save_to and other step fields -->

| Field | Default | Description |
|-------|---------|-------------|
| `timeout` | per-action | Max wait in ms. Overrides computed default. A tap, `type` or other action already sent when the timeout ends is not cut off: golem waits for the companion to confirm it. |
| `auto_scroll` | `false` | Scroll page to find element |
| `scroll_timeout` | — | With `scroll` or `auto_scroll`: stop scrolling after this many ms. The step `timeout` still applies. |
| `within` | — | With `scroll` or `auto_scroll`: scroll only inside the element this selector matches — see [`within`](selectors.md#within-scoping-a-scroll) |
| `keep_keyboard` | `false` | Leave the soft keyboard up: golem does not dismiss it before a tap or when it hides the target |
| `if_fail` | `"error"` | `"error"` (fail flow), `"warn"` (log + continue), `"ignore"` (silent continue) |
| `retry` | `0` | Retry count on failure. A step whose tap, `type` or other action may have landed is not retried, so the action is never repeated. |
| `retry_delay` | `1000` | Delay between retries (ms) |
| `save_to` | — | Save result to a variable |
| `secret` | — | With `save_to`: `true` masks the whole saved value in all output, and a list of paths, such as `["token"]`, masks only those — see [Secrets](#secrets) |
| `app` | — | Target a specific app (for multi-app flows) |

### `tap` — Tap an element

Find an element matching the selectors and tap its center.

```toml
{ action = "tap", on_text = "Submit" }
{ action = "tap", on_text = "+", timeout = 5000 }
{ action = "tap", on = { text = "OK", below = "Confirm?" } }
{ action = "tap", on_accessibility_label = "Increment" }
```

A tap on a disabled element still taps, with a warning: a flow may mean to
check that nothing happens. To wait until a button is enabled, say so in the
selector; the step then waits up to its timeout:

```toml
{ action = "tap", on = { text = "Submit", enabled = true } }
```

On iOS a tap holds for about 50 ms. If the app reads that as a long press,
use [`long_press`](#long_press--long-press-an-element) instead.

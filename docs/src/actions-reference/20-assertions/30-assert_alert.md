### `assert_alert` — Assert alert is displayed

Verify an alert or dialog shows. With `on_text`, its title or its message must match the glob, ignoring case; button labels do not count.

```toml
{ action = "assert_alert" }
{ action = "assert_alert", on_text = "Are you sure*" }
```

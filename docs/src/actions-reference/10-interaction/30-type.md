### `type` — Type text into an element

With a selector, taps the element to focus it, then types the `input`
string. No selector = type into the focused field.

If the tap leaves another field focused, for example because the keyboard
covers most of the target, golem dismisses the keyboard and taps again. If
another field still has focus, the step fails with `EF421` and types nothing.

```toml
{ action = "type", on_text = "Email", input = "user@example.com" }
{ action = "type", on_text = "Search", input = "${query}" }
{ action = "type", input = " and more" }   # append to the focused field
```

| Field | Description |
|-------|-------------|
| `input` | Required. Text to type. Supports `${variable}` interpolation. |

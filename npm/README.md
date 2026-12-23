# Golem: mobile E2E testing for iOS and Android

[![GitHub release](https://img.shields.io/github/v/release/golem-fail/golem?logo=github)](https://github.com/golem-fail/golem/releases/latest)
[![GitHub stars](https://img.shields.io/github/stars/golem-fail/golem?logo=github)](https://github.com/golem-fail/golem/stargazers)
[![license](https://img.shields.io/badge/license-AGPL--3.0--only%20OR%20FSL--1.1--ALv2-blue)](https://github.com/golem-fail/golem/blob/main/LICENSE)

Golem is a mobile testing framework. Write one flow in TOML and run it on iOS
simulators, Android emulators and physical devices. It works with React Native,
Expo, Flutter, Tauri, Capacitor, NativeScript, Kotlin Multiplatform and native
apps.

```toml
[[block]]
name = "login"
steps = [
  { action = "type", on_text = "Email", input = "${fake:email}" },
  { action = "type", on_text = "Password", input = "secret" },
  { action = "tap", on_text = "Sign In" },
  { action = "assert_visible", on_text = "Dashboard", timeout = 10000 },
]
```

## Install

```sh
npm install -D @golem-fail/golem
# or
pnpm add -D @golem-fail/golem
yarn add -D @golem-fail/golem
bun add -d @golem-fail/golem
```

There is no install script to allow. The binary for your platform is an optional
dependency, so your lockfile pins it and every machine and CI job runs the same
version.

## First run

```sh
npx golem doctor         # check adb, Xcode and devices
npx golem init           # scaffold a project
npx golem create login   # create flows/login.test.toml
npx golem run flows/
```

Golem drives devices through `adb` (Android) and Xcode (iOS), which you install
yourself. `golem doctor` prints a fix for each one that is missing.

## Features

- **Selectors that survive redesigns**: find elements by visible text, accessibility label or relative position, not XPath.
- **Gestures and device control**: swipe, pinch, permissions, GPS location, dark mode, push notifications.
- **WebView testing** inside native apps.
- **Accessibility audit** on every run: touch targets, missing labels, contrast and text size.
- **MCP server**: Claude Code, Codex, Cursor and other LLM clients can drive a device and export the steps as a flow.
- **Test data**: fake names, addresses, phone numbers and cards, locale-aware and seedable.
- **CI output**: JUnit XML, JSON and an error code on every failure.

## Platforms

| Host | iOS | Android |
|---|---|---|
| macOS arm64 | ✓ | ✓ |
| Linux x86_64, arm64 | – | ✓ |

## Documentation

- [Set up a project](https://github.com/golem-fail/golem/blob/main/docs/setup.md)
- [Test structure](https://github.com/golem-fail/golem/blob/main/docs/test-structure.md)
- [Selectors](https://github.com/golem-fail/golem/blob/main/docs/selectors.md)
- [Actions](https://github.com/golem-fail/golem/blob/main/docs/actions-reference.md)
- [MCP server](https://github.com/golem-fail/golem/blob/main/docs/mcp.md)
- [Install channels and CI](https://github.com/golem-fail/golem/blob/main/docs/distribution.md)

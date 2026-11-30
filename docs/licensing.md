# Licensing

A plain-language guide to golem's licences. The legal terms are in [LICENSE](../LICENSE) and the full licence texts it points to. Where this page and those texts differ, the texts win.

## golem itself: AGPL-3.0-only or FSL-1.1-ALv2

golem is dual-licensed (SPDX `AGPL-3.0-only OR FSL-1.1-ALv2`). You choose one licence and follow only that one. Commercial and internal use is welcome under either.

- **[AGPL-3.0-only](../LICENSES/AGPL-3.0-only.txt)** is an OSI-approved open-source licence. It allows any use, including in a competing commercial product or service. If you distribute golem, modified or not, you must pass its source on under the AGPL. If you modify golem and let people use your modified version over a network, you must offer them its source too. Running unmodified golem in-house carries neither obligation.
- **[FSL-1.1-ALv2](../LICENSES/FSL-1.1-ALv2.txt)** allows any use, including private modification, except a *Competing Use*. Broadly, that means offering golem, or something built from it, in a commercial product or service that substitutes for golem or offers substantially similar functionality. The licence text has the exact definition. The FSL has no source-sharing obligation.
- **Apache-2.0 after two years.** Under the FSL, each version also becomes available under Apache-2.0 two years after it was first published. From then on, that version has no Competing Use restriction and no copyleft obligations.

## Earlier versions

The licence choice covers every version published before it was introduced: every commit, tag and release, and the packages built from them. Those versions keep their original Apache-2.0 dates; adding the AGPL option did not reset the two-year clock. Old copies of the LICENSE file name only the FSL, and [LICENSE](../LICENSE) supplements them.

## What golem's licences don't reach

Using golem does not, by itself, apply either licence's obligations to:

- your TOML test definitions and configuration files;
- the apps and source code you test;
- your CI/CD pipelines and automation scripts;
- integrations you build independently on golem's CLI, MCP server or other public interfaces;
- test reports, screenshots, logs and other results golem produces.

These can stay proprietary and be used commercially under their own licences, provided they don't incorporate golem's code or otherwise form a work derived from golem. This describes the scope of the two standard licences; it is not an exception to or change of either.

## Device companions: Apache-2.0

The small Android and iOS apps golem installs on a device to drive it, in [`companions/`](../companions/), are licensed separately under [Apache-2.0](../companions/LICENSE). This includes the copies embedded in golem's binaries.

## Templates and examples: MIT-0

Some material exists to be copied into your own projects, so it is licensed under [MIT No Attribution](licenses/MIT-0.txt). You can keep, change and ship it under any terms without a notice:

- the install scripts golem generates, and the templates they come from;
- the `golem.toml` and flow files golem writes into a project;
- code examples in the README, these docs, `--help` output and `golem mcp` tool descriptions;
- the e2e flows in [`e2e/`](../e2e/).

[LICENSE](../LICENSE) has the exact list.

## Third-party components

golem depends on third-party components, such as Rust crates and Android libraries. Each keeps its own licence. Every release archive includes golem's licence files and a `THIRD-PARTY-NOTICES.md` listing the components compiled into the binary, with their licence texts; the npm package installs it next to the binary.

## Contributing

Contributions are made under the licence of the files they change. See [Contributing](contributing.md#developer-certificate-of-origin).

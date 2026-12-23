#!/usr/bin/env node
// Thin launcher: run the native `golem` binary from the platform package that
// the package manager installed, forwarding argv, stdio and the exit code.

'use strict';

const path = require('path');
const { spawnSync } = require('child_process');

const SUPPORTED = ['darwin-arm64', 'linux-x64', 'linux-arm64'];

function fail(msg) {
  console.error(`@golem-fail/golem: ${msg}`);
  process.exit(1);
}

const platform = `${process.platform}-${process.arch}`;
if (!SUPPORTED.includes(platform)) {
  fail(
    `unsupported platform ${platform}: golem ships binaries for macOS arm64 ` +
      'and Linux x64/arm64 (build from source: cargo install --path golem-cli)'
  );
}

const pkg = `@golem-fail/golem-${platform}`;
let manifest;
try {
  manifest = require.resolve(`${pkg}/package.json`);
} catch {
  fail(
    `the native binary package ${pkg} is not installed. It is an optional ` +
      'dependency: reinstall without --omit=optional / --no-optional. If your ' +
      'lockfile was made on another platform, delete node_modules and the ' +
      'lockfile entry for @golem-fail/golem, then install again.'
  );
}

const bin = path.join(path.dirname(manifest), 'golem');
const result = spawnSync(bin, process.argv.slice(2), { stdio: 'inherit' });
if (result.error) fail(`failed to run golem: ${result.error.message}`);
process.exit(result.status === null ? 1 : result.status);

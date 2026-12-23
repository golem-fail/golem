#!/usr/bin/env node
// Build the npm packages of a release from its tarballs.
//
//   node scripts/package-npm.mjs <tarball-dir> <out-dir>
//
// <out-dir> gets one directory per platform (the binary and its licences) and
// `main` (npm/, plus optionalDependencies on the platforms). Publish `main`
// last: it must never point at a version that is not on the registry.
//
// The platforms are versions of @golem-fail/golem itself (`1.2.3-linux-x64`),
// installed under an alias. Not packages of their own: npm Trusted Publishing
// can't create a package, so each new name would need a manual first publish.

import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const PLATFORMS = {
  'darwin-arm64': 'aarch64-apple-darwin',
  'linux-x64': 'x86_64-unknown-linux-musl',
  'linux-arm64': 'aarch64-unknown-linux-musl',
};

function fail(msg) {
  console.error(`package-npm: ${msg}`);
  process.exit(1);
}

const [tarballs, out] = process.argv.slice(2);
if (!tarballs || !out) fail('usage: package-npm.mjs <tarball-dir> <out-dir>');

const source = JSON.parse(fs.readFileSync(path.join(ROOT, 'npm/package.json'), 'utf8'));
const { name, version, repository, license, homepage, bugs, publishConfig, engines } = source;

const writeJson = (dir, value) =>
  fs.writeFileSync(path.join(dir, 'package.json'), `${JSON.stringify(value, null, 2)}\n`);

function emptyDir(dir) {
  fs.rmSync(dir, { recursive: true, force: true });
  fs.mkdirSync(dir, { recursive: true });
  return dir;
}

const optionalDependencies = {};
for (const [platform, triple] of Object.entries(PLATFORMS)) {
  const tarball = path.join(tarballs, `golem-${version}-${triple}.tar.gz`);
  if (!fs.existsSync(tarball)) fail(`missing ${tarball}`);
  if (!fs.existsSync(`${tarball}.sha256`)) fail(`missing ${tarball}.sha256`);
  const expected = fs.readFileSync(`${tarball}.sha256`, 'utf8').trim().split(/\s+/)[0];
  const actual = createHash('sha256').update(fs.readFileSync(tarball)).digest('hex');
  if (expected !== actual) fail(`checksum mismatch for ${tarball}`);

  const dir = emptyDir(path.join(out, platform));
  execFileSync('tar', ['xzf', path.resolve(tarball), '-C', dir]);
  if (!fs.existsSync(path.join(dir, 'golem'))) fail(`no golem binary in ${tarball}`);
  fs.chmodSync(path.join(dir, 'golem'), 0o755);

  const [os, cpu] = platform.split('-');
  writeJson(dir, {
    name,
    version: `${version}-${platform}`,
    description: `The ${platform} binary of ${name}`,
    homepage,
    repository,
    license,
    bugs,
    files: ['golem', 'LICENSES/', 'companions/', 'docs/', 'THIRD-PARTY-NOTICES.md'],
    // Yarn PnP keeps packages zipped, and a zipped binary can't be executed.
    preferUnplugged: true,
    publishConfig,
    os: [os],
    cpu: [cpu],
    engines,
  });
  fs.writeFileSync(
    path.join(dir, 'README.md'),
    `# ${name} (${platform})\n\nThe ${platform} binary of [${name}](https://www.npmjs.com/package/${name}). Install that package instead.\n`
  );
  optionalDependencies[`${name}-${platform}`] = `npm:${name}@${version}-${platform}`;
}

const main = emptyDir(path.join(out, 'main'));
fs.cpSync(path.join(ROOT, 'npm/bin'), path.join(main, 'bin'), { recursive: true });
fs.copyFileSync(path.join(ROOT, 'npm/README.md'), path.join(main, 'README.md'));
fs.copyFileSync(path.join(ROOT, 'LICENSE'), path.join(main, 'LICENSE'));
fs.cpSync(path.join(ROOT, 'LICENSES'), path.join(main, 'LICENSES'), { recursive: true });
const { private: _guard, ...manifest } = source;
writeJson(main, { ...manifest, optionalDependencies });

console.log(`✓ packaged ${name}@${version} for ${Object.keys(PLATFORMS).join(', ')} in ${out}`);

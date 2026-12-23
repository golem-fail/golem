#!/usr/bin/env node
// Copy the published docs/ pages into the site, as they are at the latest
// release tag, so the site never describes an unreleased feature.
//
//   DOCS_REF=<tag>      another release
//   DOCS_REF=worktree   the files on disk, to preview an edit

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { sections, published } from '../docs-pages.mjs';
import { convert } from './convert.mjs';

const SITE = path.join(path.dirname(fileURLToPath(import.meta.url)), '..');
const ROOT = path.join(SITE, '..');
const OUT = path.join(SITE, 'src/content/docs/docs');
const git = (...args) => execFileSync('git', args, { cwd: ROOT, maxBuffer: 1 << 28 });

const latest = git('tag', '--list', 'v*', '--sort=-v:refname')
  .toString()
  .split('\n')
  .find((t) => /^v\d+\.\d+\.\d+$/.test(t));
const ref = process.env.DOCS_REF || latest;
if (!ref) throw new Error('no release tag: fetch tags, or set DOCS_REF');
const worktree = ref === 'worktree';
const read = (file) => (worktree ? fs.readFileSync(path.join(ROOT, file)) : git('show', `${ref}:${file}`));
const list = (dir) =>
  (worktree ? git('ls-files', dir) : git('ls-tree', '-r', '--name-only', ref, dir)).toString().split('\n').filter(Boolean);

fs.rmSync(OUT, { recursive: true, force: true });
fs.mkdirSync(OUT, { recursive: true });
const linkRef = worktree ? 'main' : ref;
const labels = Object.assign({}, ...sections.map((s) => s.pages));
for (const page of published) {
  const text = convert(read(`docs/${page}.md`).toString(), { page, label: labels[page], published, ref: linkRef });
  fs.writeFileSync(path.join(OUT, `${page}.md`), text);
}
// The pages place images with <img>, which Astro leaves as it is: serve them.
const IMAGES = path.join(SITE, 'public/docs-images');
fs.rmSync(IMAGES, { recursive: true, force: true });
for (const file of list('docs/images')) {
  const to = path.join(IMAGES, path.relative('docs/images', file));
  fs.mkdirSync(path.dirname(to), { recursive: true });
  fs.writeFileSync(to, read(file));
}
fs.writeFileSync(path.join(SITE, 'src/release.json'), `${JSON.stringify({ ref: linkRef, latest })}\n`);
console.log(`docs: ${published.length} pages from ${ref}`);

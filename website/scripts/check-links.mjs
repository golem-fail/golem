#!/usr/bin/env node
// Fail the build on an internal link, anchor or media file that does not exist.
import fs from 'node:fs';
import path from 'node:path';

const DIST = path.join(import.meta.dirname, '../dist');
// 404.html names itself as its canonical page, which no server has.
const pages = fs.readdirSync(DIST, { recursive: true }).filter((f) => f.endsWith('.html') && f !== '404.html');
const html = new Map(pages.map((f) => [`/${f}`.replace(/index\.html$/, ''), fs.readFileSync(path.join(DIST, f), 'utf8')]));
const ids = new Map([...html].map(([url, text]) => [url, new Set([...text.matchAll(/\sid="([^"]+)"/g)].map((m) => m[1]))]));

const broken = new Set();
for (const [url, text] of html) {
  for (const [, raw] of text.matchAll(/\s(?:href|src|poster)="([^"]+)"/g)) {
    const to = new URL(raw.replaceAll('&amp;', '&'), `https://golem.fail${url}`);
    if (to.origin !== 'https://golem.fail') continue;
    const file = decodeURIComponent(to.pathname);
    const anchor = decodeURIComponent(to.hash.slice(1));
    if (!html.has(file) && !fs.existsSync(path.join(DIST, file))) broken.add(`${url} → ${raw}`);
    else if (anchor && html.has(file) && anchor !== '_top' && !ids.get(file).has(anchor)) broken.add(`${url} → ${raw} (no such heading)`);
  }
}
if (broken.size) {
  console.error(`broken links:\n  ${[...broken].join('\n  ')}`);
  process.exit(1);
}
console.log(`links: ${html.size} pages OK`);

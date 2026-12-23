#!/usr/bin/env node
// Turn a golem run's recordings and audit screenshot into the site's media.
//
//   node scripts/collect-media.mjs <golem-output-dir> <ios|android>
//
// Writes public/media/<platform>/<block>.{mp4,jpg} and a11y.jpg. A still
// stretch (golem waits for the screen to settle, the CI device is slow) is cut
// to PAUSE seconds. Everything that moves keeps the speed it was recorded at.

import { execFileSync, spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';

const [results, platform] = process.argv.slice(2);
if (!results || !['ios', 'android'].includes(platform)) {
  console.error('usage: collect-media.mjs <golem-output-dir> <ios|android>');
  process.exit(1);
}

const out = path.join(import.meta.dirname, '../public/media', platform);
fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });
const ffmpeg = (...args) => execFileSync('ffmpeg', ['-v', 'error', '-y', ...args], { stdio: 'inherit' });

const PAUSE = 1.2;
const BASE = 'fps=30,scale=480:-2';

// An ffmpeg `select` expression for the spans to keep. The thresholds are low
// because a switch or a touch marker changes a very small part of the screen.
function moving(file) {
  const { stderr } = spawnSync(
    'ffmpeg',
    ['-hide_banner', '-i', file, '-an', '-vf', `${BASE},mpdecimate=hi=512:lo=256:frac=0.002,showinfo`, '-f', 'null', '-'],
    { encoding: 'utf8', maxBuffer: 1 << 28 }
  );
  const spans = [];
  for (const [, t] of stderr.matchAll(/showinfo.* pts_time:([\d.]+)/g)) {
    const at = Number(t);
    const last = spans.at(-1);
    if (last && at <= last[1]) last[1] = at + PAUSE;
    else spans.push([at, at + PAUSE]);
  }
  if (!spans.length) throw new Error(`ffmpeg read no frames from ${file}\n${stderr}`);
  return spans.map(([a, b]) => `between(t,${a.toFixed(3)},${b.toFixed(3)})`).join('+');
}

const files = fs.readdirSync(results, { recursive: true });
const audit = files.find((f) => /^\d+_a11y_0_a11y\.png$/.test(path.basename(f)));
if (!audit) {
  console.error(`no annotated screenshot of the block "a11y" in ${results}`);
  process.exit(1);
}
ffmpeg('-i', path.join(results, audit), '-vf', 'scale=720:-2', '-q:v', '3', path.join(out, 'a11y.jpg'));

const recordings = files.filter(
  (f) => path.basename(path.dirname(f)) === 'recordings' && f.endsWith('_0.mp4')
);
if (!recordings.length) {
  console.error(`no recordings in ${results}`);
  process.exit(1);
}
for (const file of recordings) {
  const clip = path.join(out, path.basename(file, '_0.mp4'));
  ffmpeg(
    '-i', path.join(results, file), '-an',
    '-vf', `${BASE},select='${moving(path.join(results, file))}',setpts=N/30/TB`,
    '-c:v', 'libx264', '-preset', 'slow', '-crf', '26', '-pix_fmt', 'yuv420p', '-movflags', '+faststart',
    `${clip}.mp4`
  );
  ffmpeg('-i', `${clip}.mp4`, '-frames:v', '1', '-q:v', '4', `${clip}.jpg`);
  console.log(`${platform}/${path.basename(clip)}: ${Math.round(fs.statSync(`${clip}.mp4`).size / 1024)} KiB`);
}

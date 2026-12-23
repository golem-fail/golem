#!/usr/bin/env node
// Turn a golem run's recordings and audit screenshot into the site's media.
//
//   node scripts/collect-media.mjs <golem-output-dir> <ios|android>
//
// Writes public/media/<platform>/<block>.{mp4,jpg} and a11y.jpg. Still stretches (golem
// waiting for the screen to settle, a slow CI device) are cut to about half a
// second; everything that moves plays at the speed it was recorded.

import { execFileSync } from 'node:child_process';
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
    '-vf', 'fps=30,scale=480:-2,mpdecimate=keep=15:hi=1500:lo=640:frac=0.02,setpts=N/30/TB,tpad=stop_mode=clone:stop_duration=1',
    '-c:v', 'libx264', '-preset', 'slow', '-crf', '26', '-pix_fmt', 'yuv420p', '-movflags', '+faststart',
    `${clip}.mp4`
  );
  ffmpeg('-i', `${clip}.mp4`, '-frames:v', '1', '-q:v', '4', `${clip}.jpg`);
  console.log(`${platform}/${path.basename(clip)}: ${Math.round(fs.statSync(`${clip}.mp4`).size / 1024)} KiB`);
}

import source from '../../../e2e/site/showcase.test.toml?raw';

/** A block of the recorded flow as example code, without its `record` line. */
export function block(name: string): string {
  const found = source
    .split(/^(?=\[\[block\]\]$)/m)
    .find((b) => b.includes(`\nname = "${name}"\n`));
  if (!found) throw new Error(`showcase.test.toml has no block "${name}"`);
  return found.replace(/^record = true\n/m, '').trim();
}

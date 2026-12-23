// Turn a docs/ page, written for GitHub, into a Starlight page.

const REPO = 'https://github.com/golem-fail/golem';

// A link target relative to docs/, as a site or GitHub URL.
function target(href, published, ref) {
  if (/^(#|[a-z]+:)/.test(href)) return href;
  const [file, anchor] = href.split('#');
  const hash = anchor ? `#${anchor}` : '';
  const page = file.match(/^([\w-]+)\.md$/)?.[1];
  if (published.includes(page)) return `/docs/${page}/${hash}`;
  if (file === '../README.md') return '/';
  const file_ = new URL(file, 'x://r/docs/').pathname.slice(1);
  return `${REPO}/blob/${ref}/${file_}${hash}`;
}

// Apply `fn` to the text outside fenced code blocks.
function outsideCode(text, fn) {
  let fence = null;
  const out = [];
  let prose = [];
  const flush = () => {
    if (prose.length) out.push(fn(prose.join('\n')));
    prose = [];
  };
  for (const line of text.split('\n')) {
    const mark = line.match(/^\s*(`{3,}|~{3,})/)?.[1];
    if (!fence && mark) {
      flush();
      fence = mark;
      out.push(line);
    } else if (fence) {
      out.push(line);
      if (mark && mark[0] === fence[0] && mark.length >= fence.length && line.trim() === mark) fence = null;
    } else prose.push(line);
  }
  flush();
  return out.join('\n');
}

export function convert(source, { page, label, published, ref }) {
  let title = label;
  let description = '';
  let body = outsideCode(source, (text) =>
    text
      .replace(/<!--[\s\S]*?-->\n?/g, '')
      .replace(/^# (.+)\n/m, (_, h1) => ((title = h1), ''))
      .replace(/^\*([^*\n]+)\*\n/, '')
      .replace(/^← \[Back to .*\n/m, '')
      // Starlight has its own table of contents.
      .replace(/^## Contents\n[\s\S]*?(?=^## )/m, '')
      .replace(/\]\(([^)\s]+)\)/g, (_, href) => `](${target(href, published, ref)})`)
      .replace(/(<img [^>]*src=")images\//g, '$1/docs-images/')
  );
  body = body.trimStart().replace(/^\*([^*\n]+)\*\n+/, (_, tagline) => ((description = tagline), ''));
  const front = { title, description: `${label} for golem, the mobile E2E testing tool for iOS and Android. ${description}`.trim() };
  front.editUrl = `${REPO}/blob/${ref}/docs/${page}.md`;
  return `---\n${Object.entries(front).map(([k, v]) => `${k}: ${JSON.stringify(v)}`).join('\n')}\n---\n\n${body}`;
}

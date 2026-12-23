import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import { sections } from './docs-pages.mjs';

export default defineConfig({
  site: 'https://golem.fail',
  integrations: [
    starlight({
      title: 'golem',
      logo: { src: './src/assets/logo.png', alt: '' },
      favicon: '/favicon.png',
      social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/golem-fail/golem' }],
      head: [
        { tag: 'meta', attrs: { property: 'og:image', content: 'https://golem.fail/og.png' } },
        { tag: 'meta', attrs: { name: 'twitter:card', content: 'summary_large_image' } },
      ],
      customCss: ['./src/styles/site.css'],
      components: { Footer: './src/components/Footer.astro' },
      sidebar: sections.map(({ label, pages }) => ({
        label,
        items: Object.entries(pages).map(([slug, label]) => ({ label, slug: `docs/${slug}` })),
      })),
    }),
  ],
});

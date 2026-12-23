# golem.fail

The website: a home page, the user docs and clips that golem records. It is an
[Astro Starlight](https://github.com/withastro/starlight) site, deployed to GitHub
Pages by [`website.yml`](../.github/workflows/website.yml).

```sh
npm ci
npm run dev                       # docs of the latest release tag
DOCS_REF=worktree npm run dev     # docs as they are on disk
npm run build                     # also checks every internal link and anchor
```

## Where the text lives

- **Docs** come from [`docs/`](../docs) at the latest release tag. Edit them there, never here: `scripts/sync-docs.mjs` writes `src/content/docs/docs/`. `docs-pages.mjs` lists the pages to show and their order in the sidebar. A link to any other page goes to GitHub.
- **Text for the site only**, such as the home page, lives in `src/content/docs/`. Don't add it to `docs/src`: golem embeds those parts in its `help`.

## Clips

`e2e/site/showcase.test.toml` is both the recording and the sample code. Each block with `record = true` becomes a clip per platform, and `<Show block="…" />` puts the block's TOML beside it, highlighted at build time. To add one, add a block and a `<Show>`.

CI records with the latest released golem when the release, the test app or the flow changed, and reuses the clips otherwise. To make them on your machine (needs `ffmpeg`):

```sh
golem run e2e/site/showcase.test.toml --platform ios --output-dir /tmp/site-ios
node website/scripts/collect-media.mjs /tmp/site-ios ios
```

Without clips, a local build shows a note in their place. CI sets `REQUIRE_MEDIA`, which makes that an error.

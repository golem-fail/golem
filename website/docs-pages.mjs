// The docs/ pages the site shows, in sidebar order. A page not listed here is
// for golem's developers: links to it go to GitHub.
export const sections = [
  { label: 'Start', pages: { distribution: 'Install golem', setup: 'Set up a project' } },
  {
    label: 'Write tests',
    pages: {
      'test-structure': 'Test structure',
      selectors: 'Selectors',
      'actions-reference': 'Actions',
      'fake-data': 'Fake data',
      'app-install': 'App install and frameworks',
    },
  },
  {
    label: 'Run and report',
    pages: {
      'cli-reference': 'CLI reference',
      'output-formats': 'Output formats',
      accessibility: 'Accessibility audit',
      'error-codes': 'Error codes',
    },
  },
  { label: 'AI agents', pages: { mcp: 'MCP server' } },
  {
    label: 'About',
    pages: { 'how-golem-sees': 'How golem sees the screen', unsupported: 'Unsupported', licensing: 'Licensing' },
  },
];

export const published = sections.flatMap((s) => Object.keys(s.pages));
